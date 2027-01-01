use crate::audio_bridge::{AudioBridge, AudioEvent, MusicRequest};
use crate::bt::{self, BluetoothCommand};
use crate::config::Config;
use crate::gui_bridge::{GuiBridge, GuiEvent};
use crate::led;
use crate::net_link::{NetCommand, NetEvent};
use crate::protocol::ServerMessage;
use crate::state_machine::SystemState;
use crate::timer::{self, TimerCommand};
use crate::volume;
use crate::wakeword::WakeEvent;
use serde_json;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::process::Command;
use std::process::Stdio;
use tokio::sync::broadcast;

/// 连续对话等待期间保留的预录音频包数（20ms/包，75 包 = 1.5s）。
const FOLLOWUP_PREROLL_PACKETS: usize = 75;
/// 连续对话等待用户说话的超时时间（届时回到 Idle，不向云端上传任何音频）。
const FOLLOWUP_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
/// realtime 聆听兜底：本地开流后若云端长时间没有任何文本/音频响应（例如 MQTT 连接半断），
/// 自动停止上传并熄灭指示灯，避免永久停在 Listening、灯常亮。
const REALTIME_LISTEN_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
struct ScheduledTimer {
    due: Instant,
    label: String,
}

pub struct CoreController {
    state: SystemState,
    current_session_id: Option<String>,
    should_mute_mic: bool,
    /// True only after a wake event / local speech triggered a listen session.
    listening_active: bool,
    /// True from TTS start until TTS stop (server sends sentence_end per sentence).
    tts_playing: bool,
    /// Set when a wake-verification attempt was rejected; suppress server TTS.
    rejected_reply: bool,
    /// Safety timeout so a missing TTS stop (e.g. after abort) never wedges state.
    rejected_until: Option<Instant>,
    /// TTS stop 之后置位：丢弃在 stop 之后才到的尾包 TTS 音频，直到下一轮 tts start/sentence_start。
    /// 否则 UDP 乱序到达的最后一个音频包会把状态重新拉回 Speaking 并永久静音麦克风。
    drop_tts_audio_until_start: bool,
    /// True while waiting for STT to verify a locally-detected wake utterance.
    wake_verifying: bool,
    /// 旧式“本地能量 VAD 触发上传再由云端 STT 校验”的门控；接入原厂 wku 后恒为 false，
    /// 确保未本地命中唤醒词前一个音频包都不上传。
    wake_gate_enabled: bool,
    /// Ignore local VAD briefly after TTS stops (speaker tail / echo).
    vad_cooldown_until: Option<Instant>,
    /// 当前聆听窗口（初次唤醒或连续对话已开流）的本地超时时间。
    followup_until: Option<Instant>,
    /// 播报结束后延迟一小段再进入连续对话预录/VAD 等待状态（不立即向云端开流）。
    followup_arm_at: Option<Instant>,
    /// 连续对话已布防：本地 VAD 等待用户开口，超过该时间回到 Idle。
    followup_wait_until: Option<Instant>,
    /// 连续对话等待期间的环形预录缓存（最近 1.5s 的 Opus 包）。
    preroll: VecDeque<Vec<u8>>,
    /// 连续对话超时回到 Idle 后，忽略服务器随后主动下发的“拜拜”TTS，直到下次本地唤醒。
    ignore_server_tts: bool,
    upload_sent_count: u64,
    upload_drop_count: u64,
    /// 播报中被唤醒打断后置位：丢弃旧回复还在路上的 TTS 消息/音频，
    /// 直到新一轮用户语音的 STT 结果到达才解除。
    barge_in_pending: bool,
    /// 音乐 MCP 选歌下发的 URL 播放请求；等本轮 TTS 播完再开始，避免叠音。
    pending_music: Option<(MusicRequest, Instant)>,
    /// 本地音乐正在播放：期间不向云端上传，唤醒词可随时打断并回到聆听。
    music_playing: bool,
    /// 本地定时器（“定时X分钟 / 定时到X点”），到点播放提醒音。
    timers: Vec<ScheduledTimer>,
    /// 最近一次收到云端文本/音频消息的时间，用于 realtime 聆听无响应兜底。
    last_server_activity: Instant,
    config: Config,
    net_tx: mpsc::Sender<NetCommand>,
    audio_bridge: Arc<AudioBridge>,
    gui_bridge: Arc<GuiBridge>,
    state_tx: broadcast::Sender<SystemState>,
}

impl CoreController {
    pub fn new(
        config: Config,
        net_tx: mpsc::Sender<NetCommand>,
        audio_bridge: Arc<AudioBridge>,
        gui_bridge: Arc<GuiBridge>,
    ) -> Self {
        led::off();
        let (state_tx, _) = broadcast::channel(100);
        Self {
            state: SystemState::Idle,
            current_session_id: None,
            should_mute_mic: false,
            listening_active: false,
            tts_playing: false,
            rejected_reply: false,
            rejected_until: None,
            drop_tts_audio_until_start: false,
            wake_verifying: false,
            // 原厂 wku 是严格本地唤醒：未命中前一个音频包都不上传，旧 VAD 门控完全关闭。
            wake_gate_enabled: false,
            vad_cooldown_until: None,
            followup_until: None,
            followup_arm_at: None,
            followup_wait_until: None,
            preroll: VecDeque::new(),
            ignore_server_tts: false,
            upload_sent_count: 0,
            upload_drop_count: 0,
            barge_in_pending: false,
            pending_music: None,
            music_playing: false,
            timers: Vec::new(),
            last_server_activity: Instant::now(),
            config,
            net_tx,
            audio_bridge,
            gui_bridge,
            state_tx,
        }
    }

    /// 订阅 SystemState 广播
    #[allow(dead_code)]
    pub fn subscribe(&self) -> broadcast::Receiver<SystemState> {
        self.state_tx.subscribe()
    }

    /// 广播状态变化
    fn is_realtime(&self) -> bool {
        self.config.wakeword.listen_mode == "realtime"
    }

    fn broadcast_state(&self) {
        log::info!("[State Broadcast] State changed to: {:?}", self.state);
        let _ = self.state_tx.send(self.state);
    }

    /// 同步硬件麦克风模拟增益：仅在聆听/连续对话采集窗口使用 PGA=80 高增益；
    /// 待机唤醒和提示音/TTS 播放期保持原厂默认 PGA=52（保持唤醒灵敏度及播放参考 AEC 标定）。
    fn sync_mic_gain(&self) {
        let capture_window = self.listening_active
            || self.followup_wait_until.is_some()
            || self.followup_arm_at.is_some();
        let busy = self.tts_playing
            || self.music_playing
            || self.should_mute_mic
            || self.rejected_reply
            || crate::buttons::is_mic_muted()
            || crate::wku::is_hardware_playing();
        crate::wku::set_capture_high_gain(capture_window && !busy);
    }

    // 处理来自 NetLink 的事件
    pub async fn handle_net_event(&mut self, event: NetEvent) {
        match event {
            NetEvent::Text(text) => {
                self.last_server_activity = Instant::now();
                self.process_server_text(text).await
            }
            NetEvent::Binary(data) => {
                self.last_server_activity = Instant::now();
                self.process_server_audio(data).await
            }
            NetEvent::Connected => {
                log::info!("Network Connected (MQTT)");
                if let Err(e) = self.gui_bridge.send_message(r#"{"state": 3}"#).await {
                    log::error!("Failed to send to GUI: {}", e);
                }
            }
            NetEvent::Disconnected => {
                log::info!("Network Disconnected (MQTT)");
                self.should_mute_mic = false;
                self.listening_active = false;
                self.tts_playing = false;
                self.rejected_reply = false;
                self.rejected_until = None;
                self.drop_tts_audio_until_start = false;
                self.wake_verifying = false;
                self.followup_until = None;
                self.followup_arm_at = None;
                self.followup_wait_until = None;
                self.preroll.clear();
                self.audio_bridge.set_local_vad(false);
                self.ignore_server_tts = false;
                self.barge_in_pending = false;
                led::off();
                self.state = SystemState::NetworkError;
                self.broadcast_state();
                if let Err(e) = self.gui_bridge.send_message(r#"{"state": 4}"#).await {
                    log::error!("Failed to send to GUI: {}", e);
                }
            }
        }
    }

    /// 处理原厂 wku 本地命中事件：
    /// - “天猫精灵 / 你好天猫”（以及本地“打开”）进入唤醒/打断流程；
    /// - “声音大一点 / 声音小一点”直接本地调节 ALSA 音量；
    /// - “精灵退出 / 精灵暂停 / 关闭”停止播报并回到 Idle；
    /// - “下一首 / 下一个”等原厂生态指令暂不实现，仅记录日志。
    pub async fn handle_wake_event(&mut self, event: WakeEvent) {
        if crate::buttons::is_mic_muted() {
            log::info!("Mic muted; ignoring wake/control word: {}", event.phrase);
            return;
        }
        match event.pinyin.as_str() {
            "tian mao jing ling" | "ni hao tian mao" | "da kai" => {
                log::info!(
                    "Active wake/local open: {} ({}) score={:.3}",
                    event.phrase,
                    event.pinyin,
                    event.score
                );
                self.handle_active_wake().await;
            }
            "sheng yin da yi dian" | "sheng yin xiao yi dian" => {
                let delta = if event.pinyin == "sheng yin da yi dian" { 10 } else { -10 };
                let new_vol = volume::adjust_volume(delta);
                log::info!(
                    "Local volume shortcut: {} ({}) -> {}%",
                    event.phrase,
                    event.pinyin,
                    new_vol
                );
            }
            "guan bi" | "jing ling tui chu" | "jing ling zan ting" | "jing ling ting zhi" => {
                log::info!(
                    "Local exit/suspend shortcut: {} ({})",
                    event.phrase,
                    event.pinyin
                );
                self.handle_close_command(&event.phrase).await;
            }
            "xia yi shou" | "xia yi ge" | "shang yi shou" | "shang yi ge"
            | "quan ping bo fang" | "ji xv bo fang" => {
                log::info!(
                    "Local shortcut '{}' ({}) is not implemented yet; ignored",
                    event.phrase,
                    event.pinyin
                );
            }
            other => {
                log::info!(
                    "Ignoring unknown local wku word: {} ({}) score={:.3}",
                    event.phrase,
                    other,
                    event.score
                );
            }
        }
    }

    /// 收到设备端音乐工具 `self.music.play_url` 请求：
    /// TTS 还在播“这首《xx》来啦”时先挂起，等 tts stop 再放，避免叠音。
    pub async fn handle_music_request(&mut self, request: MusicRequest) {
        log::info!(
            "Music MCP request: title=\"{}\" artist=\"{}\" url={}",
            request.title,
            request.artist,
            request.url
        );
        if self.tts_playing
            || self.state == SystemState::Speaking
            || self.audio_bridge.is_playback_busy()
        {
            log::info!("Music queued until current TTS and local playback tail finish");
            self.pending_music = Some((request, Instant::now()));
        } else {
            self.start_music_playback(request);
        }
    }

    fn start_music_playback(&mut self, request: MusicRequest) {
        self.pending_music = None;
        self.music_playing = true;
        self.tts_playing = false;
        self.should_mute_mic = false;
        self.listening_active = false;
        self.followup_until = None;
        self.followup_arm_at = None;
        self.followup_wait_until = None;
        self.preroll.clear();
        self.audio_bridge.set_barge_in_mode(false);
        self.audio_bridge.set_local_vad(false);
        self.audio_bridge.play_music_url(request);
        self.ignore_server_tts = true;
        led::off();
        self.state = SystemState::Idle;
        self.broadcast_state();
        log::info!("Starting local music playback; uploads paused until next wake");
    }

    /// 主动唤醒（“天猫精灵 / 你好天猫 / 打开”）流程：
    /// - Idle：开启聆听并播放“我在，你说”应答；
    /// - 正在播报 TTS：立刻打断当前播报（含清空本地播放缓冲），开启新一轮聆听并应答；
    /// - 已在聆听 / 等待 STT 时忽略重复命中。
    async fn handle_active_wake(&mut self) {
        self.clear_expired_rejection();
        let was_speaking = self.state == SystemState::Speaking || self.tts_playing;
        if self.music_playing {
            log::info!("Wake word during music playback; stopping music playback");
            self.audio_bridge.flush_playback();
            self.music_playing = false;
        }
        if was_speaking {
            log::info!("Wake word during TTS playback; interrupting and opening listening session");
            let session_id = self.current_session_id.as_deref().unwrap_or("");
            let abort_cmd = format!(
                r#"{{"session_id":"{}","type":"abort","reason":"wake_word_detected"}}"#,
                session_id
            );
            if let Err(e) = self.net_tx.send(NetCommand::SendText(abort_cmd)).await {
                log::error!("Failed to send abort command: {}", e);
            }
            self.barge_in_pending = true;
            self.audio_bridge.flush_playback();
            self.tts_playing = false;
            self.should_mute_mic = false;
            self.audio_bridge.set_barge_in_mode(false);
            self.audio_bridge.set_local_vad(false);
        } else if self.state != SystemState::Idle
            || self.listening_active
            || self.wake_verifying
            || self.rejected_reply
        {
            log::info!(
                "Ignoring wake event in state {:?} (listening={}, tts={}, verifying={})",
                self.state,
                self.listening_active,
                self.tts_playing,
                self.wake_verifying
            );
            return;
        }
        // 注意：普通 Idle 唤醒不要清掉 barge_in_pending。上一轮“退下”/蓝牙本地
        // 命令已经把旧回合 abort，云端可能在我们再次唤醒、提示音正在播放时
        // 才把旧回复的 tts start/音频送下来；必须一直拦到新一轮 STT 文本到达
        // （STT 非本地命令分支里才清），否则旧 TTS 会和新提示音叠在一起卡顿。
        log::info!("Wake event received; opening listening session");
        self.ignore_server_tts = false;
        self.should_mute_mic = false;
        self.listening_active = true;
        self.last_server_activity = Instant::now();
        // 本地应答即将出声：先按播放窗口留在 PGA=52，避免应答开头被高增益档破坏 AEC 标定。
        crate::wku::mark_playback_now();
        self.sync_mic_gain();
        // 原厂行为：唤醒瞬间就开流上传，“我在，你说”只并行播放，不屏蔽上传。
        // 回声由采集前级 AEC 用播放参考抵消；VAD/EOU 收尾由云端/本地状态机处理。
        self.followup_until = if self.is_realtime() { None } else { Some(Instant::now() + Duration::from_secs(15)) };
        self.followup_arm_at = None;
        self.followup_wait_until = None;
        self.preroll.clear();
        self.audio_bridge.set_barge_in_mode(false);
        self.audio_bridge.set_local_vad(false);
        self.wake_verifying = false;
        self.rejected_reply = false;
        self.rejected_until = None;
        self.drop_tts_audio_until_start = false;
        log::info!(
            "Wake prompt tone {} ms; uploading starts immediately without suppression",
            self.audio_bridge.wake_ack_duration_ms()
        );
        self.upload_sent_count = 0;
        self.upload_drop_count = 0;
        self.state = SystemState::Listening;
        led::on();
        self.broadcast_state();
        if let Err(e) = self.gui_bridge.send_message(r#"{"state": 5}"#).await {
            log::error!("Failed to send to GUI: {}", e);
        }
        // 本地语音应答“我在，你说”，让用户知道已唤醒；不用等云端 TTS。
        self.audio_bridge.play_wake_ack().await;
        let mode = self.config.wakeword.listen_mode.clone();
        self.send_listen_command(&mode).await;
    }

    fn clear_expired_rejection(&mut self) {
        if self.rejected_reply {
            if let Some(t) = self.rejected_until {
                if Instant::now() >= t {
                    log::info!("Rejected reply timeout elapsed; returning to Idle");
                    self.rejected_reply = false;
                    self.rejected_until = None;
                    self.should_mute_mic = false;
                    self.tts_playing = false;
                    self.listening_active = false;
                    self.followup_arm_at = None;
                    self.followup_wait_until = None;
                    self.preroll.clear();
                    self.audio_bridge.set_local_vad(false);
                    led::off();
                    self.state = SystemState::Idle;
                    self.broadcast_state();
                }
            }
        }
    }

    /// 唤醒词校验未通过（或未等到 STT 就直接收到 TTS）：静默丢弃回复并 abort。
    async fn reject_current_reply(&mut self, reason: &str) {
        log::info!("Suppressing reply: {}", reason);
        self.wake_verifying = false;
        self.listening_active = false;
        self.tts_playing = false;
        self.rejected_reply = true;
        self.rejected_until = Some(Instant::now() + Duration::from_secs(3));
        self.should_mute_mic = true;
        self.followup_arm_at = None;
        self.followup_wait_until = None;
        self.preroll.clear();
        self.audio_bridge.set_local_vad(false);
        led::off();
        self.state = SystemState::Idle;
        self.broadcast_state();
        if let Err(e) = self.gui_bridge.send_message(r#"{"state": 3}"#).await {
            log::error!("Failed to send to GUI: {}", e);
        }
        let session_id = self.current_session_id.as_deref().unwrap_or("");
        let abort_cmd = format!(
            r#"{{"session_id":"{}","type":"abort"}}"#,
            session_id
        );
        if let Err(e) = self.net_tx.send(NetCommand::SendText(abort_cmd)).await {
            log::error!("Failed to send abort command: {}", e);
        }
    }

    /// 用户说出明确的关闭词：立即中止本轮回复/播报并回到 Idle，等待下一次唤醒。
    async fn handle_close_command(&mut self, text: &str) {
        self.complete_local_command(text, "Close command").await;
    }

    /// 本地拦截“打开蓝牙 / 打开蓝牙配对 / 关闭蓝牙”等云端 STT 文本，
    /// 直接调用原厂 MTK 蓝牙 RPC 接口，不走云端大模型/MCP。
    async fn handle_bluetooth_command(&mut self, cmd: BluetoothCommand, text: &str) {
        log::info!(
            "Bluetooth local command detected: \"{}\" -> {}",
            text,
            cmd.label()
        );
        std::thread::spawn(move || match bt::execute(cmd) {
            Ok(()) => log::info!("Bluetooth command '{}' succeeded", cmd.label()),
            Err(e) => log::error!("Bluetooth command '{}' failed: {}", cmd.label(), e),
        });
        self.complete_local_command(text, "Bluetooth command").await;
    }

    /// 本地拦截“定时X分钟 / 定时到几点 / 取消定时”等云端 STT 文本。
    async fn handle_timer_command(&mut self, cmd: TimerCommand, text: &str) {
        match cmd {
            TimerCommand::Set { duration, label } => {
                let due = Instant::now() + duration;
                let secs = duration.as_secs();
                self.timers.push(ScheduledTimer { due, label: label.clone() });
                log::info!(
                    "Timer command detected: \"{}\" -> set {}s ({} min), active timers={}",
                    text,
                    secs,
                    secs / 60,
                    self.timers.len()
                );
            }
            TimerCommand::CancelAll => {
                let count = self.timers.len();
                self.timers.clear();
                log::info!(
                    "Timer cancel command detected: \"{}\" -> cleared {} timer(s)",
                    text,
                    count
                );
            }
        }
        self.complete_local_command(text, "Timer command").await;
        self.audio_bridge.play_timer_confirm();
    }

    /// 主循环 tick 调用：到点的定时器触发本地提醒音。
    async fn fire_due_timers(&mut self) {
        let now = Instant::now();
        let mut fired: Vec<String> = Vec::new();
        let mut i = 0usize;
        while i < self.timers.len() {
            if now >= self.timers[i].due {
                let timer = self.timers.remove(i);
                fired.push(timer.label);
            } else {
                i += 1;
            }
        }
        if fired.is_empty() {
            return;
        }
        log::info!(
            "Timer due: {} timer(s) fired: {:?}; playing alert chime",
            fired.len(),
            fired
        );
        self.complete_local_command("timer_due", "Timer due").await;
        self.audio_bridge.play_timer_alert();
    }

    /// 本地控制命令收尾：中止当前云端会话、停止本地播放并回到 Idle。
    async fn complete_local_command(&mut self, text: &str, kind: &str) {
        log::info!(
            "{} detected: \"{}\"; stopping playback and returning to Idle",
            kind,
            text
        );
        self.audio_bridge.flush_playback();
        let session_id = self.current_session_id.as_deref().unwrap_or("");
        let abort_cmd = format!(r#"{{"session_id":"{}","type":"abort"}}"#, session_id);
        if let Err(e) = self.net_tx.send(NetCommand::SendText(abort_cmd)).await {
            log::error!("Failed to send abort command: {}", e);
        }
        // 丢弃这条关闭指令触发的云端回复（TTS 文本和音频），直到下一次 STT 解封。
        self.barge_in_pending = true;
        self.pending_music = None;
        self.music_playing = false;
        self.wake_verifying = false;
        self.listening_active = false;
        self.tts_playing = false;
        self.rejected_reply = false;
        self.rejected_until = None;
        self.followup_until = None;
        self.followup_arm_at = None;
        self.followup_wait_until = None;
        self.preroll.clear();
        self.audio_bridge.set_local_vad(false);
        self.should_mute_mic = true;
        self.vad_cooldown_until = Some(Instant::now() + Duration::from_millis(700));
        led::off();
        self.state = SystemState::Idle;
        self.broadcast_state();
        if let Err(e) = self.gui_bridge.send_message(r#"{"state": 3}"#).await {
            log::error!("Failed to send to GUI: {}", e);
        }
    }

    /// 本地能量 VAD 检测到说话：如果处于 Idle，就开启一轮“唤醒词校验”聆听。
    /// 后续由云端 STT 文本判断是否包含唤醒词，不匹配则直接 abort 且不播放回复。
    async fn handle_local_speech_start(&mut self) {
        self.clear_expired_rejection();
        if !self.wake_gate_enabled {
            self.handle_followup_speech_start().await;
            return;
        }
        if self.listening_active || self.tts_playing || self.should_mute_mic || self.rejected_reply {
            return;
        }
        if self.state == SystemState::Speaking {
            return;
        }
        let now = Instant::now();
        if let Some(t) = self.vad_cooldown_until {
            if now < t {
                return;
            }
        }
        let is_followup = self.followup_until.map(|t| now < t).unwrap_or(false);
        if is_followup {
            log::info!("Local speech detected in follow-up window; listening without wake-word check");
            self.wake_verifying = false;
        } else {
            log::info!("Local speech detected; opening listen session for wake-word check");
            self.wake_verifying = true;
        }
        self.listening_active = true;
        self.state = SystemState::Listening;
        led::on();
        self.broadcast_state();
        if let Err(e) = self.gui_bridge.send_message(r#"{"state": 5}"#).await {
            log::error!("Failed to send to GUI: {}", e);
        }
        let mode = self.config.wakeword.listen_mode.clone();
        self.send_listen_command(&mode).await;
    }

    /// TTS 播报期间本地打断检测命中近端人声：中止当前回复、清空播放缓冲、
    /// 立刻转入监听并把刚才缓存的预录音频补发给云端。
    async fn handle_tts_barge_in(&mut self) {
        if self.listening_active
            || self.rejected_reply
            || self.wake_verifying
            || crate::buttons::is_mic_muted()
        {
            return;
        }
        if !self.tts_playing && !self.should_mute_mic {
            return;
        }
        log::info!("TTS barge-in: local speech detected during playback; interrupting and opening listening");
        let session_id = self.current_session_id.as_deref().unwrap_or("");
        let abort_cmd = format!(r#"{{"session_id":"{}","type":"abort"}}"#, session_id);
        if let Err(e) = self.net_tx.send(NetCommand::SendText(abort_cmd)).await {
            log::error!("Failed to send abort command: {}", e);
        }
        self.barge_in_pending = true;
        self.audio_bridge.flush_playback();
        self.tts_playing = false;
        self.should_mute_mic = false;
        self.audio_bridge.set_barge_in_mode(false);
        self.audio_bridge.set_local_vad(false);
        self.listening_active = true;
        self.followup_arm_at = None;
        self.followup_wait_until = None;
        self.last_server_activity = Instant::now();
        self.upload_sent_count = 0;
        self.upload_drop_count = 0;
        let now = Instant::now();
        self.followup_until = Some(now + Duration::from_secs(12));
        self.state = SystemState::Listening;
        led::on();
        self.broadcast_state();
        if let Err(e) = self.gui_bridge.send_message(r#"{"state": 5}"#).await {
            log::error!("Failed to send state 5 to GUI: {}", e);
        }
        let mode = self.config.wakeword.listen_mode.clone();
        self.send_listen_command(&mode).await;

        let preroll = std::mem::take(&mut self.preroll);
        log::info!(
            "TTS barge-in: flushing pre-roll ({} packets, {} ms)",
            preroll.len(),
            preroll.len() * 20
        );
        for pkt in preroll {
            self.upload_sent_count += 1;
            if let Err(e) = self.net_tx.send(NetCommand::SendBinary(pkt)).await {
                log::error!("Failed to send barge-in pre-roll audio to NetLink: {}", e);
                break;
            }
        }
    }

    /// 连续对话：本地 VAD 在布防等待期间检出说话，才向云端开流并补发预录缓存。
    /// 对应原厂 `CloudASRManager` 的继续对话逻辑：等待期间缓存最近一小段音频，
    /// VAD 检出 speech start 后才请求网关并发送 `send cache`。
    async fn handle_followup_speech_start(&mut self) {
        if self.listening_active
            || self.tts_playing
            || self.should_mute_mic
            || self.rejected_reply
            || self.barge_in_pending
            || crate::buttons::is_mic_muted()
        {
            return;
        }
        let now = Instant::now();
        if let Some(arm_at) = self.followup_arm_at {
            if now < arm_at {
                return;
            }
        }
        let Some(wait_until) = self.followup_wait_until else {
            return;
        };
        if now >= wait_until || self.state != SystemState::Idle {
            return;
        }
        self.followup_arm_at = None;
        self.followup_wait_until = None;
        self.audio_bridge.set_barge_in_mode(false);
        self.audio_bridge.set_local_vad(false);
        self.listening_active = true;
        self.should_mute_mic = false;
        self.upload_sent_count = 0;
        self.upload_drop_count = 0;
        self.state = SystemState::Listening;
        self.followup_until = Some(now + Duration::from_secs(12));
        self.last_server_activity = now;
        led::on();
        self.broadcast_state();
        if let Err(e) = self.gui_bridge.send_message(r#"{"state": 5}"#).await {
            log::error!("Failed to send state 5 to GUI: {}", e);
        }
        let mode = self.config.wakeword.listen_mode.clone();
        self.send_listen_command(&mode).await;

        // listen start 已入队后再补发预录缓存，随后到达的 AudioData 作为实时流继续上传。
        let preroll = std::mem::take(&mut self.preroll);
        let preroll_ms = preroll.len() * 20;
        log::info!(
            "Continuous dialog: local VAD speech detected; opened listening and flushing pre-roll ({} packets, {} ms)",
            preroll.len(),
            preroll_ms
        );
        for pkt in preroll {
            self.upload_sent_count += 1;
            if let Err(e) = self.net_tx.send(NetCommand::SendBinary(pkt)).await {
                log::error!("Failed to send pre-roll audio to NetLink: {}", e);
                break;
            }
        }
    }

    // 处理来自服务器的文本消息
    async fn process_server_text(&mut self, text: String) {
        log::info!("Received Text from Server: {}", text);

        let msg: ServerMessage = match serde_json::from_str(&text) {
            Ok(msg) => msg,
            Err(_) => {
                // 可能不是JSON，忽略
                return;
            }
        };

        if let Some(sid) = &msg.session_id {
            if self.current_session_id.as_deref() != Some(sid) {
                log::info!("New Session ID: {}", sid);
                self.current_session_id = Some(sid.clone());
            }
        }

        match msg.msg_type.as_str() {
            "hello" => {
                log::info!("Server Hello received. Starting listen mode...");
                self.ignore_server_tts = false;
                self.drop_tts_audio_until_start = false;
                self.followup_arm_at = None;
                self.followup_wait_until = None;
                self.preroll.clear();
                self.audio_bridge.set_local_vad(false);
                if self.config.auto_listen && !self.wake_gate_enabled {
                    log::info!("Auto listen enabled; opening listening session");
                    self.listening_active = true;
                    self.state = SystemState::Listening;
                    led::on();
                    self.broadcast_state();
                    self.send_auto_listen_command().await;
                } else {
                    self.listening_active = false;
                    led::off();
                    self.state = SystemState::Idle;
                    self.broadcast_state();
                    if let Err(e) = self.gui_bridge.send_message(r#"{"state": 3}"#).await {
                        log::error!("Failed to send to GUI: {}", e);
                    }
                    log::info!("Waiting for local wake word / speech trigger (Idle)");
                }
            }
            "iot" => {
                if let Some(cmd) = &msg.command {
                    log::info!("Processing IoT Command: {}", cmd);
                }
                
                // Fallback: 把接收到的完整 JSON 传递给外部脚本执行
                let fallback_script = "./scripts/mcp_iot_fallback.sh";
                let text_clone = text.clone();
                tokio::spawn(async move {
                    let mut child = match Command::new(fallback_script)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                    {
                        Ok(c) => c,
                        Err(e) => {
                            log::error!("Failed to spawn IoT fallback script {}: {}", fallback_script, e);
                            return;
                        }
                    };
                    
                    if let Some(mut stdin) = child.stdin.take() {
                        use tokio::io::AsyncWriteExt;
                        if let Err(e) = stdin.write_all(text_clone.as_bytes()).await {
                            log::error!("Failed to write to IoT fallback script stdin: {}", e);
                        }
                    }
                    
                    match child.wait_with_output().await {
                        Ok(output) => {
                            if !output.status.success() {
                                let err_str = String::from_utf8_lossy(&output.stderr);
                                log::error!("IoT fallback script failed: {}", err_str);
                            } else {
                                let out_str = String::from_utf8_lossy(&output.stdout);
                                if !out_str.trim().is_empty() {
                                    log::info!("IoT fallback script output: {}", out_str);
                                }
                            }
                        }
                        Err(e) => {
                            log::error!("Failed to wait for IoT fallback script: {}", e);
                        }
                    }
                });
            }
            "tts" => {
                if self.ignore_server_tts {
                    log::debug!("Ignoring idle server TTS: {:?}", msg.state);
                    return;
                }
                // 播报被打断后，旧回复可能还有 tts stop / sentence 消息在路上，全部丢弃。
                if self.barge_in_pending {
                    log::debug!("Ignoring stale TTS after barge-in: {:?}", msg.state);
                    return;
                }
                // If this reply belongs to a rejected (non-wake) utterance,
                // swallow all TTS messages/audio and return to Idle on stop.
                if self.rejected_reply {
                    if let Some(st) = &msg.state {
                        if st == "stop" {
                            log::info!("Rejected reply finished; returning to Idle");
                            self.rejected_reply = false;
                            self.rejected_until = None;
                            self.should_mute_mic = false;
                            self.tts_playing = false;
                            self.listening_active = false;
                            led::off();
                            self.state = SystemState::Idle;
                            self.broadcast_state();
                            self.vad_cooldown_until = Some(Instant::now() + Duration::from_millis(600));
                        }
                    }
                    return;
                }
                if let Some(state) = &msg.state {
                    if state == "start" || state == "sentence_start" {
                        self.drop_tts_audio_until_start = false;
                        if self.wake_verifying {
                            self.reject_current_reply("TTS arrived before wake-word STT confirmation").await;
                            return;
                        }
                        if self.music_playing {
                            log::info!("Cloud TTS started; stopping local music playback");
                            self.audio_bridge.flush_playback();
                            self.music_playing = false;
                        }
                        self.should_mute_mic = false;
                        self.tts_playing = true;
                        if self.is_realtime() {
                            // 官方 ESP32 做法：realtime 模式 TTS 播放期间保持 AEC 上行，
                            // 由云端 VAD/STT 判断插话并打断，不做本地 RMS 打断。
                            self.listening_active = true;
                            self.followup_until = None;
                            self.last_server_activity = Instant::now();
                        } else {
                            self.listening_active = false;
                            self.followup_until = None;
                        }
                        self.followup_arm_at = None;
                        self.followup_wait_until = None;
                        self.preroll.clear();
                        self.audio_bridge.set_barge_in_mode(false);
                        self.audio_bridge.set_local_vad(false);
                        led::off();
                        if self.state != SystemState::Speaking {
                            self.state = SystemState::Speaking;
                            self.broadcast_state();
                        }
                        log::info!("TTS Started (state={}), realtime_upload={}", state, self.is_realtime());
                        if let Err(e) = self.gui_bridge.send_message(r#"{"state": 6}"#).await {
                            log::error!("Failed to send state 6 to GUI: {}", e);
                        }
                    } else if state == "stop" {
                        self.drop_tts_audio_until_start = true;
                        self.should_mute_mic = false;
                        self.tts_playing = false;
                        self.followup_until = None;
                        self.followup_wait_until = None;
                        self.preroll.clear();
                        self.audio_bridge.set_barge_in_mode(false);
                        self.audio_bridge.set_local_vad(false);
                        if self.pending_music.is_some() {
                            // 云端 tts stop 只表示音频已下发完毕，ALSA 里可能还排着数百毫秒
                            // 尾音；不能在这里切 epoch 起播音乐，否则会把最后一句直接截断。
                            log::info!(
                                "TTS stopped; waiting for local playback tail to drain before music"
                            );
                        } else if self.is_realtime() {
                            // realtime 流不关闭：继续上传 AEC clean，云端等下一句话或超时关闭会话。
                            self.listening_active = true;
                            self.last_server_activity = Instant::now();
                            led::on();
                            self.state = SystemState::Listening;
                            self.broadcast_state();
                            log::info!("TTS Stopped (state=stop); realtime listening stays open");
                            if let Err(e) = self.gui_bridge.send_message(r#"{"state": 5}"#).await {
                                log::error!("Failed to send state 5 to GUI: {}", e);
                            }
                        } else {
                            self.listening_active = false;
                            led::off();
                            self.state = SystemState::Idle;
                            self.broadcast_state();
                            log::info!("TTS Stopped (state=stop); arming continuous-dialog VAD after tail cooldown");
                            if let Err(e) = self.gui_bridge.send_message(r#"{"state": 3}"#).await {
                                log::error!("Failed to send state 3 to GUI: {}", e);
                            }
                            self.vad_cooldown_until = Some(Instant::now() + Duration::from_millis(300));
                            if !self.barge_in_pending && !crate::buttons::is_mic_muted() {
                                self.preroll.clear();
                                self.followup_arm_at = Some(Instant::now() + Duration::from_millis(300));
                                log::info!("Continuous dialog: waiting for playback reference to drain before arming VAD (preroll starts now)");
                            }
                        }
                    } else if state == "sentence_end" {
                        // Server sends sentence_end between sentences while
                        // audio is still being played: keep mic muted until stop.
                        log::debug!("TTS sentence_end; keeping mic muted until stop");
                    }
                }

                if let Some(t) = msg.text {
                    log::info!("TTS: {}", t);
                    if self.config.enable_tts_display {
                        if let Err(e) = self.gui_bridge.send_message(&text).await {
                            log::error!("Failed to send TTS text to GUI: {}", e);
                        }
                    }
                }
            }
            "stt" => {
                if let Some(text_content) = msg.text {
                    log::info!("STT Result: {}", text_content);
                    if self.ignore_server_tts
                        && !self.listening_active
                        && self.state == SystemState::Idle
                    {
                        log::info!("Ignoring stale STT while idle/ignored: {}", text_content);
                        return;
                    }
                    if is_close_command(&text_content) {
                        self.handle_close_command(&text_content).await;
                        return;
                    }
                    if let Some(cmd) = parse_bluetooth_command(&text_content) {
                        self.handle_bluetooth_command(cmd, &text_content).await;
                        return;
                    }
                    let now_tod = if text_content.contains('点') {
                        timer::local_time_secs()
                    } else {
                        None
                    };
                    if let Some(cmd) = timer::parse_timer_command(&text_content, now_tod) {
                        self.handle_timer_command(cmd, &text_content).await;
                        return;
                    }
                    // 新一轮用户语音已经到达，旧播报的拦截解除，后面的 TTS 属于新回复。
                    self.barge_in_pending = false;
                    self.drop_tts_audio_until_start = false;
                    self.followup_arm_at = None;
                    self.followup_wait_until = None;
                    self.preroll.clear();
                    self.audio_bridge.set_local_vad(false);
                    if self.is_realtime() {
                        // realtime：如果这句是在旧 TTS 播放中识别出来的插话，立刻停掉旧播放，
                        // 丢弃旧回复后续音频，等待新回复的 tts start；保持连续上行。
                        if self.tts_playing {
                            self.audio_bridge.flush_playback();
                            self.tts_playing = false;
                            self.drop_tts_audio_until_start = true;
                            log::info!("Realtime barge-in detected by cloud STT; flushed local playback");
                        }
                        self.listening_active = true;
                        self.should_mute_mic = false;
                    } else {
                        led::off();
                    }
                    if self.wake_verifying {
                        self.listening_active = false;
                        let matched = is_wake_text(&text_content, &self.config.wakeword.wake_word);
                        if matched {
                            log::info!("Wake word confirmed: \"{}\"", text_content);
                            self.wake_verifying = false;
                            self.followup_until = Some(Instant::now() + Duration::from_secs(8));
                        } else {
                            let reason = format!("wake word not matched in \"{}\"", text_content);
                            self.reject_current_reply(&reason).await;
                        }
                    } else if !self.is_realtime() {
                        self.listening_active = false;
                        self.followup_until = None;
                    }
                }
            }
            other => {
                log::warn!("Unhandled message type: {}", other);
            }
        }
    }

    // 处理来自服务器的音频数据
    async fn process_server_audio(&mut self, data: Vec<u8>) {
        if self.ignore_server_tts {
            log::debug!("Dropping idle server TTS audio");
            return;
        }
        if self.barge_in_pending {
            log::debug!("Dropping stale TTS audio after barge-in");
            return;
        }
        if self.wake_verifying {
            self.reject_current_reply("audio arrived before wake-word STT confirmation").await;
            return;
        }
        if self.rejected_reply {
            return;
        }
        if self.drop_tts_audio_until_start {
            log::debug!("Dropping late TTS audio after tts stop");
            return;
        }
        if !self.tts_playing {
            self.tts_playing = true;
            if self.is_realtime() {
                // realtime：保持 listening_active 与上行不断流。
                self.should_mute_mic = false;
                self.listening_active = true;
            } else {
                self.should_mute_mic = true;
                self.listening_active = false;
                self.audio_bridge.set_barge_in_mode(true);
                self.audio_bridge.set_local_vad(true);
            }
            self.followup_until = None;
            self.followup_arm_at = None;
            self.followup_wait_until = None;
            self.preroll.clear();
            // TTS 首包即将播放：立即标记播放窗口并把 PGA 切回 52，抢在出声前完成，
            // 避免第一包被 PGA=80 放大后送进云端。
            crate::wku::mark_playback_now();
            self.sync_mic_gain();
        }
        if self.state != SystemState::Speaking {
            led::off();
            self.state = SystemState::Speaking;
            self.broadcast_state();
            if let Err(e) = self.gui_bridge.send_message(r#"{"state": 6}"#).await {
                log::error!("Failed to send to GUI: {}", e);
            }
        }
        if let Err(e) = self.audio_bridge.send_audio(&data).await {
            log::error!("Failed to send to Audio: {}", e);
        }
    }

    // 发送指定模式的监听开始命令（auto: 服务端 VAD 判定；manual: 手动按键式）
    async fn send_listen_command(&self, mode: &str) {
        let session_id = self.current_session_id.as_deref().unwrap_or("");
        let listen_cmd = format!(
            r#"{{"session_id":"{}","type":"listen","state":"start","mode":"{}"}}"#,
            session_id, mode
        );
        if let Err(e) = self.net_tx.send(NetCommand::SendText(listen_cmd)).await {
            log::error!("Failed to send listen start command: {}", e);
        }
    }

    // 发送自动监听命令
    async fn send_auto_listen_command(&self) {
        self.send_listen_command("auto").await;
    }

    // 处理来自 AudioBridge 的事件
    pub async fn handle_audio_event(&mut self, event: AudioEvent) {
        self.clear_expired_rejection();
        self.sync_mic_gain();
        match event {
            AudioEvent::SpeechStart => {
                if self.is_realtime() {
                    log::debug!("Ignoring local VAD in realtime mode");
                } else if self.tts_playing || self.should_mute_mic {
                    self.handle_tts_barge_in().await;
                } else {
                    self.handle_local_speech_start().await;
                }
            }
            AudioEvent::SpeechEnd => {
                log::debug!("Local VAD: speech ended");
            }
            AudioEvent::AudioData(data) => {
                // 连续对话已布防：只在本地缓存环形预录，不向云端上传，等本地 VAD 检出说话。
                // TTS 播放期间同样缓存最近 1.5s：若本地打断检测识别到近端人声，
                // 打断播报后可以直接补发这段预录，避免吞掉用户开口的前半句。
                let realtime = self.is_realtime();
                if !realtime && !self.listening_active && !self.rejected_reply && !crate::buttons::is_mic_muted() {
                    if self.tts_playing {
                        self.preroll.push_back(data.clone());
                        while self.preroll.len() > FOLLOWUP_PREROLL_PACKETS {
                            self.preroll.pop_front();
                        }
                    } else if self.followup_wait_until.is_some() || self.followup_arm_at.is_some() {
                        let active = self
                            .followup_wait_until
                            .map(|until| Instant::now() < until)
                            .unwrap_or(true);
                        if active {
                            self.preroll.push_back(data);
                            while self.preroll.len() > FOLLOWUP_PREROLL_PACKETS {
                                self.preroll.pop_front();
                            }
                            return;
                        }
                    }
                }
                // Idle 时不向云端上传任何音频；realtime 模式 TTS 播放期间仍然连续上传 AEC clean。
                if !self.listening_active || self.rejected_reply || crate::buttons::is_mic_muted()
                    || (!realtime && (self.should_mute_mic || self.tts_playing)) {
                    if self.upload_drop_count % 500 == 0 {
                        log::info!(
                            "[upload] drop audio: listening={} mute={} tts={} rejected={} mic_muted={}",
                            self.listening_active, self.should_mute_mic, self.tts_playing, self.rejected_reply,
                            crate::buttons::is_mic_muted()
                        );
                    }
                    self.upload_drop_count += 1;
                    return;
                }
                self.upload_sent_count += 1;
                if self.upload_sent_count == 1 || self.upload_sent_count % 250 == 0 {
                    log::info!("[upload] sent {} opus packets ({} bytes last)", self.upload_sent_count, data.len());
                }
                if self.state != SystemState::Listening && !(realtime && self.tts_playing) {
                    self.state = SystemState::Listening;
                    led::on();
                    self.broadcast_state();
                    if let Err(e) = self.gui_bridge.send_message(r#"{"state": 5}"#).await {
                        log::error!("Failed to send to GUI: {}", e);
                    }
                }
                if let Err(e) = self.net_tx.send(NetCommand::SendBinary(data)).await {
                    log::error!("Failed to send audio to NetLink: {}", e);
                }
            }
        }
        self.sync_mic_gain();
    }

    /// 主循环 100ms 周期 tick：处理连续对话的延迟开窗与超时关窗。
    pub async fn tick(&mut self) {
        let now = Instant::now();
        self.fire_due_timers().await;
        self.clear_expired_rejection();
        if !self.tts_playing {
            let playback_busy = self.audio_bridge.is_playback_busy();
            let pending = self.pending_music.as_ref().map(|(_, at)| now.duration_since(*at));
            if let Some(age) = pending {
                if !playback_busy {
                    if let Some((request, _)) = self.pending_music.take() {
                        log::info!("TTS tail drained; starting queued music playback");
                        self.start_music_playback(request);
                    }
                } else if age >= Duration::from_secs(4) {
                    if let Some((request, _)) = self.pending_music.take() {
                        log::warn!("Queued music request timed out waiting for playback drain; starting now");
                        self.start_music_playback(request);
                    }
                }
            }
        }
        self.sync_mic_gain();
        // 本地音乐自然播完：清掉 music_playing 和旧回合的 TTS 拦截状态，
        // 避免下次唤醒仍走“音乐播放中唤醒”分支。
        if self.music_playing
            && !self.audio_bridge.is_music_active()
            && !self.audio_bridge.is_playback_busy()
        {
            log::info!("Local music playback ended naturally; clearing music state");
            self.music_playing = false;
            self.ignore_server_tts = false;
            self.sync_mic_gain();
        }
        if self.is_realtime() {
            // realtime 模式没有本地预录/本地 VAD/定时回 Idle，但必须有聆听无响应兜底：
            // 云端/网络长时间无任何消息时停止上传并回 Idle，避免永久 Listening、灯常亮。
            if self.listening_active
                && self.state == SystemState::Listening
                && !self.tts_playing
                && !self.should_mute_mic
                && self.last_server_activity.elapsed() >= REALTIME_LISTEN_IDLE_TIMEOUT
            {
                log::warn!(
                    "Realtime listen timeout ({:?} without server response); stopping upload and returning to Idle",
                    self.last_server_activity.elapsed()
                );
                self.listening_active = false;
                self.should_mute_mic = false;
                self.followup_until = None;
                self.followup_arm_at = None;
                self.followup_wait_until = None;
                self.preroll.clear();
                self.audio_bridge.set_local_vad(false);
                // 丢弃本次已放弃回合可能迟到的云端 TTS，直到下次本地唤醒。
                self.ignore_server_tts = true;
                led::off();
                self.state = SystemState::Idle;
                self.broadcast_state();
                if let Err(e) = self.gui_bridge.send_message(r#"{"state": 3}"#).await {
                    log::error!("Failed to send state 3 to GUI: {}", e);
                }
            }
            return;
        }
        if crate::buttons::is_mic_muted() {
            self.followup_arm_at = None;
            self.followup_wait_until = None;
            self.preroll.clear();
            self.audio_bridge.set_local_vad(false);
            if self.listening_active && self.followup_until.is_some() {
                self.listening_active = false;
                self.followup_until = None;
                led::off();
                self.state = SystemState::Idle;
                self.broadcast_state();
            }
            return;
        }
        if let Some(arm_at) = self.followup_arm_at {
            if now >= arm_at {
                // 不能只按服务端 tts stop 计时：ALSA 队列、XRUN 恢复和残余回声
                // 都可能让扬声器实际播放继续 0.5~1 秒。必须等采集线程读到的
                // 播放参考真正安静下来，否则连续对话 VAD 会被残余回声误触发。
                if !crate::audio::echo_ref::ref_quiet_for_ms(350) {
                    self.followup_arm_at = Some(now + Duration::from_millis(100));
                    self.preroll.clear();
                    return;
                }
                self.followup_arm_at = None;
                if !self.listening_active
                    && !self.tts_playing
                    && !self.barge_in_pending
                    && !self.wake_verifying
                    && !self.rejected_reply
                    && self.state == SystemState::Idle
                    && !crate::buttons::is_mic_muted()
                {
                    // 不立即向云端开流；先布防本地 VAD，并持续缓存最近 1.5s Opus 预录。
                    self.should_mute_mic = false;
                    self.followup_until = None;
                    self.followup_wait_until = Some(now + FOLLOWUP_WAIT_TIMEOUT);
                    // 保留参考安静后的预录，不在这里清空。
                    self.audio_bridge.set_barge_in_mode(false);
                    self.audio_bridge.set_local_vad(true);
                    log::info!(
                        "Continuous dialog: follow-up VAD armed; waiting for speech (pre-roll={} packets, timeout={}s)",
                        FOLLOWUP_PREROLL_PACKETS,
                        FOLLOWUP_WAIT_TIMEOUT.as_secs()
                    );
                }
            }
        }
        if let Some(until) = self.followup_wait_until {
            if now >= until && !self.listening_active {
                self.followup_wait_until = None;
                self.followup_arm_at = None;
                self.preroll.clear();
                self.audio_bridge.set_local_vad(false);
                self.ignore_server_tts = true;
                self.should_mute_mic = false;
                led::off();
                self.state = SystemState::Idle;
                self.broadcast_state();
                log::info!("Continuous dialog: follow-up wait timed out with no speech; back to Idle");
                if let Err(e) = self.gui_bridge.send_message(r#"{"state": 3}"#).await {
                    log::error!("Failed to send state 3 to GUI: {}", e);
                }
            }
        }
        if self.listening_active && !self.tts_playing {
            if let Some(until) = self.followup_until {
                if now >= until {
                    self.listening_active = false;
                    self.followup_until = None;
                    self.followup_arm_at = None;
                    self.followup_wait_until = None;
                    self.preroll.clear();
                    self.audio_bridge.set_local_vad(false);
                    self.ignore_server_tts = true;
                    self.should_mute_mic = false;
                    self.state = SystemState::Idle;
                    led::off();
                    self.broadcast_state();
                    if let Err(e) = self.gui_bridge.send_message(r#"{"state": 3}"#).await {
                        log::error!("Failed to send state 3 to GUI: {}", e);
                    }
                    log::info!("Continuous dialog: follow-up window timed out; back to Idle");
                }
            }
        }
    }

    // 处理来自 GuiBridge 的事件
    pub async fn handle_gui_event(&mut self, event: GuiEvent) {
        let GuiEvent::Message(msg) = event;
        log::info!("Received Message from GUI: {}", msg);
        if let Err(e) = self.net_tx.send(NetCommand::SendText(msg)).await {
            log::error!("Failed to send text to NetLink: {}", e);
        }
    }
}


/// 云端 STT 文本是否包含本地唤醒词（兼容常见同音识别结果）。
fn is_wake_text(text: &str, wake_word: &str) -> bool {
    let strip = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace() && !"，。,.！!？?、：:；;".contains(*c))
            .collect()
    };
    let norm = strip(text);
    if norm.is_empty() {
        return false;
    }
    let configured = strip(wake_word);
    if !configured.is_empty() && norm.contains(&configured) {
        return true;
    }
    const VARIANTS: [&str; 14] = [
        "小智", "小志", "小至", "小治", "小知", "小之", "晓智", "晓志", "晓知",
        "小吃", "小池", "小驰", "小迟", "肖智",
    ];
    if VARIANTS.iter().any(|v| norm.contains(v)) {
        return true;
    }
    // 兜底：说了“你好 + 小...”但被 ASR 识别成其它同音字
    norm.contains("你好") && norm.contains("小")
}

/// 识别本地蓝牙控制指令。只匹配短句，避免把“蓝牙怎么打开”这类提问误判成控制命令。
fn parse_bluetooth_command(text: &str) -> Option<BluetoothCommand> {
    let norm: String = text
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !"，。,.！!？?、：:；;\"'“”‘’~～".contains(*c)
        })
        .collect();
    if norm.is_empty() || norm.chars().count() > 16 || !norm.contains("蓝牙") {
        return None;
    }
    const QUESTION_WORDS: &[&str] = &[
        "怎么", "为什么", "什么", "如何", "吗", "能不能", "可不可以", "可以吗",
        "是否", "哪个", "介绍", "是什么", "在哪",
    ];
    if QUESTION_WORDS.iter().any(|w| norm.contains(w)) {
        return None;
    }
    if ["关闭", "关掉", "关上", "关了", "关一下"]
        .iter()
        .any(|w| norm.contains(w))
    {
        return Some(BluetoothCommand::Off);
    }
    // STT 常把“打开蓝牙配网”识别成“打开蓝牙配网/打开蓝牙网”，
    // 这些说法都应按配对（可发现）模式处理。
    if norm.contains("配对") || norm.contains("配网") || norm.contains("蓝牙网") {
        return Some(BluetoothCommand::Pairing);
    }
    if ["打开", "开启", "开一下", "开蓝牙", "把蓝牙开", "蓝牙开"]
        .iter()
        .any(|w| norm.contains(w))
    {
        return Some(BluetoothCommand::On);
    }
    None
}

/// 是否为明确的“结束对话/闭嘴”指令。只匹配短句，避免把“闭嘴英语怎么说”
/// 这类正常提问误判成关闭指令。
fn is_close_command(text: &str) -> bool {
    let norm: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && !"，。,.！!？?、：:；;\"'“”‘’~～".contains(*c))
        .collect();
    if norm.is_empty() || norm.chars().count() > 8 {
        return false;
    }
    const EXACT: &[&str] = &[
        "退下", "退下吧", "退下吧你", "下去吧", "闭嘴", "闭嘴吧", "别说了",
        "不要说了", "住口", "安静", "安静点", "停止", "停下", "停", "退出",
        "结束", "结束对话", "再见", "拜拜", "不聊了", "没事了", "不用了",
    ];
    if EXACT.contains(&norm.as_str()) {
        return true;
    }
    const PHRASES: &[&str] = &[
        "退下", "闭嘴", "别说了", "不要说了", "住口", "停止", "停下",
        "结束对话", "不聊了", "再见", "拜拜",
    ];
    PHRASES.iter().any(|p| norm.contains(p))
}

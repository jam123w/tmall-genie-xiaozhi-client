use crate::audio_bridge::{AudioBridge, AudioEvent};
use crate::config::Config;
use crate::gui_bridge::{GuiBridge, GuiEvent};
use crate::led;
use crate::net_link::{NetCommand, NetEvent};
use crate::protocol::ServerMessage;
use crate::state_machine::SystemState;
use crate::wakeword::WakeEvent;
use serde_json;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::process::Command;
use std::process::Stdio;
use tokio::sync::broadcast;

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
    /// True while waiting for STT to verify a locally-detected wake utterance.
    wake_verifying: bool,
    /// 旧式“本地能量 VAD 触发一轮上传，再由云端 STT 文本校验唤醒词”的门控；
    /// 仅在 wakeword.enabled=true 且 external_cmd 为空时启用。
    /// 配置了本地 KWS 进程时完全关闭该路径，确保未命中唤醒词前一个音频包都不上传。
    wake_gate_enabled: bool,
    /// Ignore local VAD briefly after TTS stops (speaker tail / echo).
    vad_cooldown_until: Option<Instant>,
    /// After a successful wake, allow one follow-up utterance without wake word.
    followup_until: Option<Instant>,
    /// 唤醒命中后短暂丢弃尾音，避免把“你好小智”本身当成用户问题上传。
    upload_suppress_until: Option<Instant>,
    /// 播报中被唤醒打断后置位：丢弃旧回复还在路上的 TTS 消息/音频，
    /// 直到新一轮用户语音的 STT 结果到达才解除。
    barge_in_pending: bool,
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
            wake_verifying: false,
            wake_gate_enabled: config.wakeword.enabled
                && config.wakeword.external_cmd.trim().is_empty(),
            vad_cooldown_until: None,
            followup_until: None,
            upload_suppress_until: None,
            barge_in_pending: false,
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
    fn broadcast_state(&self) {
        log::info!("[State Broadcast] State changed to: {:?}", self.state);
        let _ = self.state_tx.send(self.state);
    }

    // 处理来自 NetLink 的事件
    pub async fn handle_net_event(&mut self, event: NetEvent) {
        match event {
            NetEvent::Text(text) => self.process_server_text(text).await,
            NetEvent::Binary(data) => self.process_server_audio(data).await,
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
                self.wake_verifying = false;
                self.followup_until = None;
                self.upload_suppress_until = None;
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

    /// 处理本地语音唤醒事件（外部 KWS 或按键触发）：
    /// - Idle：开启聆听并播放“我在，你说”应答；
    /// - 正在播报 TTS：立刻打断当前播报（含清空本地播放缓冲），开启新一轮聆听并应答；
    /// - 已在聆听 / 等待 STT 时忽略重复命中。
    pub async fn handle_wake_event(&mut self, _event: WakeEvent) {
        self.clear_expired_rejection();
        let was_speaking = self.state == SystemState::Speaking || self.tts_playing;
        if was_speaking {
            log::info!("Wake word during TTS playback; interrupting and opening listening session");
            let session_id = self.current_session_id.as_deref().unwrap_or("");
            let abort_cmd = format!(
                r#"{{"session_id":"{}","type":"abort"}}"#,
                session_id
            );
            if let Err(e) = self.net_tx.send(NetCommand::SendText(abort_cmd)).await {
                log::error!("Failed to send abort command: {}", e);
            }
            self.barge_in_pending = true;
            self.audio_bridge.flush_playback();
            self.tts_playing = false;
            self.should_mute_mic = false;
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
        } else {
            self.barge_in_pending = false;
        }
        log::info!("Wake event received; opening listening session");
        self.should_mute_mic = false;
        self.listening_active = true;
        self.followup_until = None;
        self.wake_verifying = false;
        self.rejected_reply = false;
        self.rejected_until = None;
        // 唤醒应答“我在，你说”播放期间屏蔽本机声音，避免把应答本身当成用户说话上传。
        let ack_ms = AudioBridge::wake_ack_duration_ms() + 120;
        self.upload_suppress_until = Some(Instant::now() + Duration::from_millis(ack_ms));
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
        log::info!("Close command detected: \"{}\"; stopping playback and returning to Idle", text);
        self.audio_bridge.flush_playback();
        let session_id = self.current_session_id.as_deref().unwrap_or("");
        let abort_cmd = format!(r#"{{"session_id":"{}","type":"abort"}}"#, session_id);
        if let Err(e) = self.net_tx.send(NetCommand::SendText(abort_cmd)).await {
            log::error!("Failed to send abort command: {}", e);
        }
        // 丢弃这条关闭指令触发的云端回复（TTS 文本和音频），直到下一次 STT 解封。
        self.barge_in_pending = true;
        self.wake_verifying = false;
        self.listening_active = false;
        self.tts_playing = false;
        self.rejected_reply = false;
        self.rejected_until = None;
        self.upload_suppress_until = None;
        self.followup_until = None;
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
                        if self.wake_verifying {
                            self.reject_current_reply("TTS arrived before wake-word STT confirmation").await;
                            return;
                        }
                        self.should_mute_mic = true;
                        self.tts_playing = true;
                        self.listening_active = false;
                        self.upload_suppress_until = None;
                        led::off();
                        if self.state != SystemState::Speaking {
                            self.state = SystemState::Speaking;
                            self.broadcast_state();
                        }
                        log::info!("TTS Started (state={}), muting mic until tts stop", state);
                        if let Err(e) = self.gui_bridge.send_message(r#"{"state": 6}"#).await {
                            log::error!("Failed to send state 6 to GUI: {}", e);
                        }
                    } else if state == "stop" {
                        self.should_mute_mic = false;
                        self.tts_playing = false;
                        self.listening_active = false;
                        self.upload_suppress_until = None;
                        led::off();
                        self.state = SystemState::Idle;
                        self.broadcast_state();
                        log::info!("TTS Stopped (state=stop), returning to Idle");
                        if let Err(e) = self.gui_bridge.send_message(r#"{"state": 3}"#).await {
                            log::error!("Failed to send state 3 to GUI: {}", e);
                        }
                        self.vad_cooldown_until = Some(Instant::now() + Duration::from_millis(700));
                        if self.wake_gate_enabled {
                            self.followup_until = Some(Instant::now() + Duration::from_secs(8));
                            log::info!("Follow-up window open for 8s (no wake word needed)");
                        } else if self.config.auto_listen {
                            self.listening_active = true;
                            self.state = SystemState::Listening;
                            led::on();
                            self.broadcast_state();
                            self.send_auto_listen_command().await;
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
                    if is_close_command(&text_content) {
                        self.handle_close_command(&text_content).await;
                        return;
                    }
                    // 新一轮用户语音已经到达，旧播报的拦截解除，后面的 TTS 属于新回复。
                    self.barge_in_pending = false;
                    led::off();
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
                    } else {
                        self.listening_active = false;
                        self.upload_suppress_until = None;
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
        if !self.tts_playing {
            self.tts_playing = true;
            self.should_mute_mic = true;
            self.listening_active = false;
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
        match event {
            AudioEvent::SpeechStart => {
                self.handle_local_speech_start().await;
            }
            AudioEvent::SpeechEnd => {
                log::debug!("Local VAD: speech ended");
            }
            AudioEvent::AudioData(data) => {
                // Idle 时不向云端上传任何音频，避免云端把静音/环境声当成对话。
                if !self.listening_active || self.should_mute_mic || self.tts_playing || self.rejected_reply {
                    return;
                }
                // 丢弃唤醒词尾音，避免“你好小智”本身被云端 STT 当成用户问题。
                if let Some(until) = self.upload_suppress_until {
                    if Instant::now() < until {
                        return;
                    }
                    self.upload_suppress_until = None;
                }
                if self.state != SystemState::Listening {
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

use crate::config::Config;
use crate::wakeword::WakeEvent;
use tokio::sync::mpsc;
use crate::audio::{AudioCaptureEvent, AudioConfig, AudioSystem, OpusEncoder, PlayPacket, PlayPayload};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// 本地唤醒提示音（48kHz / 立体声 / s16le PCM）：
/// 每次唤醒在“我在，你说”和“你好主人”两句之间轮流切换。
/// 直接使用 ALSA 目标格式，避免提示音走 Opus 编解码和实时分帧编码引入额外延迟。
const WAKE_ACK_1_PCM: &[u8] = include_bytes!("../assets/wake_ack_1_48k.pcm");
const WAKE_ACK_2_PCM: &[u8] = include_bytes!("../assets/wake_ack_2_48k.pcm");
const TIMER_CONFIRM_PCM: &[u8] = include_bytes!("../assets/timer_confirm_48k.pcm");
const TIMER_ALERT_PCM: &[u8] = include_bytes!("../assets/timer_alert_48k.pcm");
const WAKE_ACK_SAMPLE_RATE: u32 = 48000;
const WAKE_ACK_CHANNELS: u16 = 2;
const WAKE_ACK_CHUNK_MS: u64 = 20;
// 提示音不再按实时节拍慢慢喂：直接把最多 56 个 20ms 分片全部塞进队列，
// 播放线程写入 682ms 的 ALSA 环形缓冲并自然阻塞限速，队列全程保持高水位，
// 不会再因为 keepalive 在分片之间补静音造成“卡卡着”。

/// 云端音乐 MCP 通过 `self.music.play_url` 下发的播放请求。
#[derive(Debug, Clone)]
pub struct MusicRequest {
    pub url: String,
    pub title: String,
    pub artist: String,
}
/// 云端 TTS 与本地唤醒提示音实际都是 24kHz Opus；不能跟随 hello 上行改成 16kHz，
/// 否则播放会先被降到 16kHz 再升到 48kHz，音色发闷/发卡。
const PLAYBACK_OPUS_SAMPLE_RATE: u32 = 24_000;

pub enum AudioEvent {
    AudioData(Vec<u8>),
    SpeechStart,
    SpeechEnd,
}

/// 连续对话用的轻量本地语音活动检测，输入为原厂 wku cb_sgp 输出的
/// 16k 单声道 PCM 的 20ms 帧 RMS（已含原厂 AEC/降噪，无额外上行增益）。
/// 阈值为自适应底噪倍数加绝对下限：底噪 ~100~150 RMS 时约 500 触发；
/// 播放期间 AEC 残余 32ms 块 RMS 的 p99≈405，600 门限可避免被残余回声误打断。
struct LocalSpeechVad {
    noise_floor: f32,
    speaking: bool,
    above_count: u8,
    below_count: u8,
}

impl LocalSpeechVad {
    fn new() -> Self {
        Self {
            noise_floor: 120.0,
            speaking: false,
            above_count: 0,
            below_count: 0,
        }
    }

    fn reset(&mut self) {
        *self = Self::new();
    }

    /// 返回 Some(true) 表示语音开始，Some(false) 表示语音结束。
    /// `barge_in=true` 时输入是增益前的原始 clean RMS：TTS 播放期间 AEC 残余回声
    /// 约 150~300，而近端人声约 600+，用 420 下限区分，避免回声误打断。
    fn feed(&mut self, rms: f32, barge_in: bool) -> Option<bool> {
        if !barge_in {
            if !self.speaking {
                if rms < 1000.0 {
                    self.noise_floor = self.noise_floor * 0.97 + rms * 0.03;
                    self.noise_floor = self.noise_floor.clamp(30.0, 900.0);
                }
                // 上行链路带增益后，安静底噪约 250~400，正常说话约 800~1500；
                // 用底噪 1.8 倍（下限 500）即可可靠检出低音量说话，又不被底噪波动误触发。
                let threshold = (self.noise_floor * 1.8).max(500.0);
                if rms > threshold {
                    self.above_count = self.above_count.saturating_add(1);
                    if self.above_count >= 3 {
                        self.speaking = true;
                        self.above_count = 0;
                        self.below_count = 0;
                        return Some(true);
                    }
                } else {
                    self.above_count = 0;
                }
            } else {
                let threshold = (self.noise_floor * 1.35).max(320.0);
                if rms < threshold {
                    self.below_count = self.below_count.saturating_add(1);
                    if self.below_count >= 25 {
                        self.speaking = false;
                        self.above_count = 0;
                        self.below_count = 0;
                        return Some(false);
                    }
                } else {
                    self.below_count = 0;
                }
            }
        } else if !self.speaking {
            if rms < 700.0 {
                self.noise_floor = self.noise_floor * 0.95 + rms * 0.05;
                self.noise_floor = self.noise_floor.clamp(20.0, 380.0);
            }
            let threshold = (self.noise_floor * 2.0).max(600.0);
            if rms > threshold {
                self.above_count = self.above_count.saturating_add(1);
                if self.above_count >= 5 {
                    self.speaking = true;
                    self.above_count = 0;
                    self.below_count = 0;
                    return Some(true);
                }
            } else {
                self.above_count = 0;
            }
        } else {
            let threshold = (self.noise_floor * 1.5).max(300.0);
            if rms < threshold {
                self.below_count = self.below_count.saturating_add(1);
                if self.below_count >= 15 {
                    self.speaking = false;
                    self.above_count = 0;
                    self.below_count = 0;
                    return Some(false);
                }
            } else {
                self.below_count = 0;
            }
        }
        None
    }
}

pub struct AudioBridge {
    _audio_system: AudioSystem,
    play_tx: mpsc::Sender<PlayPacket>,
    play_epoch: Arc<AtomicU64>,
    playback_end_ms: Arc<AtomicU64>,
    /// 音乐下载/解码线程仍在运行（或尚未开始播放）：controller 用它在音乐自然结束时清理状态。
    music_active: Arc<AtomicBool>,
    local_vad_enabled: Arc<AtomicBool>,
    barge_in_mode: Arc<AtomicBool>,
    wake_ack_index: AtomicU64,
}

impl AudioBridge {
    /// Start the integrated audio system (replaces the external sound_app process).
    ///
    /// Recording data is forwarded as `AudioEvent::AudioData` via `tx`.
    /// Call `send_audio()` to send Opus packets for playback.
    pub fn start(
        config: &Config,
        tx: mpsc::Sender<AudioEvent>,
        wake_tx: mpsc::UnboundedSender<WakeEvent>,
    ) -> anyhow::Result<Self> {
        cleanup_stale_music_temps();
        let audio_config = AudioConfig {
            capture_device: config.capture_device.to_string(),
            playback_device: config.playback_device.to_string(),
            sample_rate: config.hello_sample_rate,
            channels: 2, // ALSA device typically 2 channels
            opus_sample_rate: config.hello_sample_rate,
            playback_opus_sample_rate: PLAYBACK_OPUS_SAMPLE_RATE,
            opus_channels: config.hello_channels as u32,
            opus_bitrate: 64000,
            encode_frame_duration_ms: config.hello_frame_duration,
            stream_format: config.stream_format.as_str().to_string(),
            playback_sample_rate: config.playback_sample_rate,
            playback_channels: config.playback_channels,
            playback_period_size: config.playback_period_size,
        };

        let (cap_tx, mut cap_rx) = mpsc::channel::<AudioCaptureEvent>(200);
        let (play_tx, play_rx) = mpsc::channel::<PlayPacket>(100);
        let play_epoch = Arc::new(AtomicU64::new(0));
        let playback_end_ms = Arc::new(AtomicU64::new(0));
        let music_active = Arc::new(AtomicBool::new(false));
        let local_vad_enabled = Arc::new(AtomicBool::new(false));
        let barge_in_mode = Arc::new(AtomicBool::new(false));

        log::info!(
            "AudioBridge: capture_device=\"{}\", playback_device=\"{}\", wakeword_enabled={}",
            audio_config.capture_device, audio_config.playback_device, config.wakeword.enabled,
        );

        // 原厂 wku 回调出口：唤醒/本地控制词走 wake_tx，实时 SGP PCM 走编码线程。
        if config.wakeword.enabled {
            let (sgp_tx, sgp_rx) = std::sync::mpsc::sync_channel::<crate::wku::SgpChunk>(256);
            crate::wku::install_channels(wake_tx, sgp_tx);
            let sgp_cap_tx = cap_tx.clone();
            let opus_rate = audio_config.opus_sample_rate;
            let opus_ch = audio_config.opus_channels;
            let opus_bitrate = audio_config.opus_bitrate;
            let frame_ms = audio_config.encode_frame_duration_ms;
            let vad_enabled = local_vad_enabled.clone();
            let barge_mode = barge_in_mode.clone();
            let _sgp_handle = std::thread::Builder::new()
                .name("wku-sgp-opus".into())
                .spawn(move || {
                    let mut encoder = match OpusEncoder::new(
                        16_000,
                        1,
                        frame_ms,
                        opus_rate,
                        opus_ch,
                        opus_bitrate,
                    ) {
                        Ok(e) => e,
                        Err(e) => {
                            log::error!("WKU SGP Opus 编码器初始化失败: {:#}", e);
                            return;
                        }
                    };
                    let frame_samples = encoder.input_frame_samples().max(1);
                    let mut pending: Vec<i16> = Vec::with_capacity(frame_samples * 3);
                    let mut local_vad = LocalSpeechVad::new();
                    let mut last_barge_mode = false;
                    // 进入打断监听后先屏蔽一小段：TTS 开始瞬间队列里还可能有用户上一句话的尾音，
                    // 且刚开播时播放参考尚未稳定，立即判打断会导致每次播报刚开头就被自己掐断。
                    let mut barge_arm_at: Option<std::time::Instant> = None;
                    // 诊断：把进编码器的 16k SGP PCM 落盘（最多 6MB≈3 分钟），用于排查识别不准。
                    let mut dump = std::fs::File::create("/tmp/sgp_app.pcm").ok();
                    let mut dumped: usize = 0;
                    let mut sgp_msgs: u64 = 0;
                    let mut sgp_sq: f64 = 0.0;
                    let mut sgp_n: u64 = 0;
                    let mut sgp_raw_sq: f64 = 0.0;
                    let mut sgp_raw_n: u64 = 0;
                    while let Ok(chunk) = sgp_rx.recv() {
                        let bytes = chunk.bytes;
                        let raw_rms = chunk.raw_rms;
                        let vad_on = vad_enabled.load(Ordering::Relaxed);
                        let barge_now = barge_mode.load(Ordering::Relaxed);
                        if barge_now != last_barge_mode {
                            local_vad.reset();
                            last_barge_mode = barge_now;
                            if barge_now {
                                // 丢弃进入打断模式前积压在队列里的旧音频（用户上一句话的尾音），
                                // 否则这些 raw_rms 很高的旧块会在播报刚开始时立刻误触发打断。
                                pending.clear();
                                while sgp_rx.try_iter().next().is_some() {}
                                barge_arm_at = Some(std::time::Instant::now());
                                sgp_sq = 0.0;
                                sgp_n = 0;
                                continue;
                            } else {
                                barge_arm_at = None;
                            }
                        }
                        if let Some(f) = dump.as_mut() {
                            if dumped + bytes.len() <= 24_000_000 {
                                use std::io::Write;
                                let _ = f.write_all(&bytes);
                                dumped += bytes.len();
                            } else {
                                dump = None;
                            }
                        }
                        let chunk_n = (bytes.len() / 2) as u64;
                        sgp_raw_sq += (raw_rms as f64) * (raw_rms as f64) * chunk_n as f64;
                        sgp_raw_n += chunk_n;
                        pending.reserve(bytes.len() / 2);
                        for pair in bytes.chunks_exact(2) {
                            let v = i16::from_le_bytes([pair[0], pair[1]]);
                            let dv = v as f64;
                            sgp_sq += dv * dv;
                            sgp_n += 1;
                            pending.push(v);
                        }
                        sgp_msgs += 1;
                        if sgp_msgs % 32 == 0 && sgp_n > 0 {
                            let rms = (sgp_sq / sgp_n as f64).sqrt();
                            let raw = if sgp_raw_n > 0 {
                                (sgp_raw_sq / sgp_raw_n as f64).sqrt()
                            } else {
                                0.0
                            };
                            log::info!("[sgp] rms={:.0} raw_rms={:.0}", rms, raw);
                            sgp_sq = 0.0;
                            sgp_n = 0;
                            sgp_raw_sq = 0.0;
                            sgp_raw_n = 0;
                        }
                        if !vad_on {
                            local_vad.reset();
                        } else if barge_now {
                            // 打断检测：每个 32ms 块用与这块 PCM 对齐的原始 clean RMS。
                            let armed = barge_arm_at
                                .map(|t| t.elapsed() >= std::time::Duration::from_millis(350))
                                .unwrap_or(false);
                            if armed {
                                if let Some(is_start) = local_vad.feed(raw_rms, true) {
                                let ev = if is_start {
                                    AudioCaptureEvent::SpeechStart
                                } else {
                                    AudioCaptureEvent::SpeechEnd
                                };
                                if sgp_cap_tx.blocking_send(ev).is_err() {
                                    log::warn!("WKU SGP 本地 VAD 接收端已关闭");
                                    return;
                                }
                                log::info!(
                                    "[local-vad] {} raw_rms={:.0}",
                                    if is_start { "SpeechStart" } else { "SpeechEnd" },
                                    raw_rms
                                );
                                }
                            }
                        }
                        while pending.len() >= frame_samples {
                            let frame: Vec<i16> = pending.drain(..frame_samples).collect();
                            let sq: f64 = frame.iter().map(|&v| (v as f64) * (v as f64)).sum();
                            let frame_rms = (sq / frame.len().max(1) as f64).sqrt() as f32;
                            if vad_on && !barge_now {
                                if let Some(is_start) = local_vad.feed(frame_rms, false) {
                                    let ev = if is_start {
                                        AudioCaptureEvent::SpeechStart
                                    } else {
                                        AudioCaptureEvent::SpeechEnd
                                    };
                                    if sgp_cap_tx.blocking_send(ev).is_err() {
                                        log::warn!("WKU SGP 本地 VAD 接收端已关闭");
                                        return;
                                    }
                                    log::info!(
                                        "[local-vad] {} rms={:.0}",
                                        if is_start { "SpeechStart" } else { "SpeechEnd" },
                                        frame_rms
                                    );
                                }
                            }
                            match encoder.encode(&frame) {
                                Ok(data) if !data.is_empty() => {
                                    if sgp_cap_tx
                                        .blocking_send(AudioCaptureEvent::Audio(data))
                                        .is_err()
                                    {
                                        log::warn!("WKU SGP Opus 接收端已关闭");
                                        return;
                                    }
                                }
                                Ok(_) => {}
                                Err(e) => log::error!("WKU SGP Opus 编码失败: {}", e),
                            }
                        }
                        // 防止异常情况下积压过多 PCM
                        if pending.len() > frame_samples * 16 {
                            pending.clear();
                        }
                    }
                })?;
        }

        let audio_system = AudioSystem::start(
            audio_config.clone(),
            cap_tx,
            play_rx,
            play_epoch.clone(),
            playback_end_ms.clone(),
            config.wakeword.clone(),
        )?;

        // Forward recording Opus data and local VAD events as AudioEvent
        tokio::spawn(async move {
            while let Some(ev) = cap_rx.recv().await {
                let mapped = match ev {
                    AudioCaptureEvent::Audio(data) => AudioEvent::AudioData(data),
                    AudioCaptureEvent::SpeechStart => AudioEvent::SpeechStart,
                    AudioCaptureEvent::SpeechEnd => AudioEvent::SpeechEnd,
                };
                if tx.send(mapped).await.is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            _audio_system: audio_system,
            play_tx,
            play_epoch,
            playback_end_ms,
            music_active,
            local_vad_enabled,
            barge_in_mode,
            wake_ack_index: AtomicU64::new(0),
        })
    }

    /// 开关连续对话用的本地语音活动检测（SGP 编码线程内按 20ms 帧 RMS 判定）。
    pub fn set_local_vad(&self, enabled: bool) {
        let prev = self.local_vad_enabled.swap(enabled, Ordering::SeqCst);
        if prev != enabled {
            log::info!("Local follow-up VAD {}", if enabled { "enabled" } else { "disabled" });
        }
    }

    /// 设置本地 VAD 是否处于 TTS 播放期间的“打断检测”模式（输入改为原始 clean RMS）。
    pub fn set_barge_in_mode(&self, enabled: bool) {
        self.barge_in_mode.store(enabled, Ordering::SeqCst);
    }

    /// 下一次唤醒提示音的时长（毫秒），用于日志与诊断。
    pub fn wake_ack_duration_ms(&self) -> u64 {
        let pcm = if self.wake_ack_index.load(Ordering::SeqCst) % 2 == 0 {
            WAKE_ACK_1_PCM
        } else {
            WAKE_ACK_2_PCM
        };
        let frames = (pcm.len() / (2 * WAKE_ACK_CHANNELS as usize)) as u64;
        (frames * 1000 + WAKE_ACK_SAMPLE_RATE as u64 - 1) / WAKE_ACK_SAMPLE_RATE as u64
    }

    /// 打断当前正在播放的 TTS：递增播放 epoch，播放线程会立刻丢弃旧队列包并清空 ALSA 缓冲。
    pub fn flush_playback(&self) {
        let epoch = self.play_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        log::info!("Local playback flushed for barge-in (epoch={})", epoch);
    }

    /// 本地音乐是否仍在下载/解码/输出（结束时由解码线程清零）。
    pub fn is_music_active(&self) -> bool {
        self.music_active.load(Ordering::SeqCst)
    }

    /// 本地 ALSA 里是否仍有尚未播完的音频（含 TTS 尾音/提示音/音乐）。
    pub fn is_playback_busy(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        now < self.playback_end_ms.load(Ordering::SeqCst)
    }

    /// 播放本地唤醒提示音（“我在，你说”/“你好主人”轮播），不依赖云端 TTS。
    ///
    /// 直接发送 48kHz 立体声 PCM 分片，不在实时线程里做 Opus 编码或重采样。
    /// 全部分片一次性入队，ALSA 大缓冲 + 阻塞写自然限速，避免任何定时器抖动
    /// 或 keepalive 静音插入到提示音中间。
    pub async fn play_wake_ack(&self) {
        let slot = self.wake_ack_index.fetch_add(1, Ordering::SeqCst);
        let pcm = if slot % 2 == 0 { WAKE_ACK_1_PCM } else { WAKE_ACK_2_PCM };
        log::info!("Wake prompt voice #{} ({} bytes)", slot % 2 + 1, pcm.len());
        self.play_local_pcm(pcm, "wake-ack", false);
    }

    /// 定时器设置/取消成功后的短提示音（不抢占当前 epoch）。
    pub fn play_timer_confirm(&self) {
        log::info!("Playing timer confirmation tone ({} bytes)", TIMER_CONFIRM_PCM.len());
        self.play_local_pcm(TIMER_CONFIRM_PCM, "timer-confirm", false);
    }

    /// 定时时间到：接管当前播放并播放三连提醒音。
    pub fn play_timer_alert(&self) {
        log::info!("Playing timer alert chime ({} bytes)", TIMER_ALERT_PCM.len());
        self.play_local_pcm(TIMER_ALERT_PCM, "timer-alert", true);
    }

    fn play_local_pcm(&self, pcm: &'static [u8], thread_name: &str, take_over: bool) {
        let play_tx = self.play_tx.clone();
        let play_epoch = self.play_epoch.clone();
        let epoch = if take_over {
            play_epoch.fetch_add(1, Ordering::SeqCst) + 1
        } else {
            play_epoch.load(Ordering::SeqCst)
        };
        let spawned = std::thread::Builder::new()
            .name(format!("{}-sender", thread_name))
            .spawn(move || {
                let frames_per_chunk =
                    (WAKE_ACK_SAMPLE_RATE as usize * WAKE_ACK_CHUNK_MS as usize / 1000).max(1);
                let bytes_per_chunk = frames_per_chunk * WAKE_ACK_CHANNELS as usize * 2;
                for chunk in pcm.chunks(bytes_per_chunk) {
                    if play_epoch.load(Ordering::SeqCst) != epoch {
                        log::info!("Local PCM playback interrupted by newer epoch");
                        return;
                    }
                    let mut samples = Vec::with_capacity(chunk.len() / 2);
                    for pair in chunk.chunks_exact(2) {
                        samples.push(i16::from_le_bytes([pair[0], pair[1]]));
                    }
                    let packet = PlayPacket {
                        epoch,
                        payload: PlayPayload::Pcm {
                            samples,
                            sample_rate: WAKE_ACK_SAMPLE_RATE,
                            channels: WAKE_ACK_CHANNELS,
                        },
                    };
                    if play_tx.blocking_send(packet).is_err() {
                        log::warn!("播放本地 PCM 失败: 播放队列已关闭");
                        return;
                    }
                }
            });
        if let Err(e) = spawned {
            log::warn!("本地 PCM 播放线程创建失败: {}", e);
        }
    }

    /// Send an Opus packet for playback.
    pub async fn send_audio(&self, data: &[u8]) -> anyhow::Result<()> {
        let packet = PlayPacket {
            epoch: self.play_epoch.load(Ordering::SeqCst),
            payload: PlayPayload::Opus(data.to_vec()),
        };
        self.play_tx
            .send(packet)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to send audio for playback: {}", e))
    }

    /// 从音乐 MCP 返回的 URL 下载 MP3 并直接解码成 PCM 推入播放队列。
    /// 递增播放 epoch，先停掉可能还在收尾的云端 TTS/旧音乐，再异步下载与解码。
    pub fn play_music_url(&self, request: MusicRequest) {
        let play_tx = self.play_tx.clone();
        let play_epoch = self.play_epoch.clone();
        let music_active = self.music_active.clone();
        let music_active_async = music_active.clone();
        let epoch = play_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        music_active.store(true, Ordering::SeqCst);
        log::info!(
            "Music playback requested: title=\"{}\" artist=\"{}\" url={} (epoch={})",
            request.title,
            request.artist,
            request.url,
            epoch
        );
        tokio::spawn(async move {
            let temp_path = music_temp_path(epoch);
            let file = match tokio::fs::File::create(&temp_path).await {
                Ok(f) => f,
                Err(e) => {
                    music_active_async.store(false, Ordering::SeqCst);
                    log::error!(
                        "Create music temp file failed: {} err={}",
                        temp_path.display(),
                        e
                    );
                    return;
                }
            };
            log::info!(
                "Music prebuffer started: title=\"{}\" temp={}",
                request.title,
                temp_path.display()
            );
            let shared: Arc<(Mutex<MusicDownloadState>, Condvar)> =
                Arc::new((Mutex::new(MusicDownloadState::default()), Condvar::new()));
            let shared_decode = shared.clone();
            let title = request.title.clone();
            let music_active_thread = music_active.clone();
            let decode_path = temp_path.clone();
            let play_epoch_thread = play_epoch.clone();
            // 先把解码线程拉起来，它从 GrowingFile 边等边读；下载写入第一块数据后
            // 立刻开始解码播放，不再整首下完才出声。
            let spawn_res = std::thread::Builder::new()
                .name("music-decode".into())
                .spawn(move || {
                    match decode_mp3_file_and_stream(
                        &decode_path,
                        epoch,
                        play_tx,
                        play_epoch_thread,
                        shared_decode,
                    ) {
                        Ok(()) => log::info!(
                            "Music playback finished: title=\"{}\"",
                            title
                        ),
                        Err(e) => log::error!(
                            "Music playback failed: title=\"{}\" err={:#}",
                            title,
                            e
                        ),
                    }
                    let _ = std::fs::remove_file(&decode_path);
                    music_active_thread.store(false, Ordering::SeqCst);
                });
            if let Err(e) = spawn_res {
                drop(file);
                let _ = std::fs::remove_file(&temp_path);
                music_active_async.store(false, Ordering::SeqCst);
                log::error!("Failed to spawn music decode thread: {}", e);
                return;
            }
            let download_result = download_music_to_file(
                &request.url,
                file,
                epoch,
                play_epoch.clone(),
                shared.clone(),
            )
            .await;
            match download_result {
                Ok(total) => {
                    finish_music_download(&shared, None);
                    log::info!(
                        "Music download complete: title=\"{}\" bytes={}",
                        request.title,
                        total
                    );
                }
                Err(e) => {
                    let err_text = format!("{:#}", e);
                    finish_music_download(&shared, Some(err_text.clone()));
                    log::error!(
                        "Music download failed: title=\"{}\" url={} err={}",
                        request.title,
                        request.url,
                        err_text
                    );
                }
            }
        });
    }
}

const MAX_MUSIC_BYTES: usize = 24 * 1024 * 1024;
const MUSIC_TEMP_PREFIX: &str = "xiaozhi_music_tmp_";

fn music_temp_dir() -> std::path::PathBuf {
    // /tmp 在设备上是 58MB tmpfs 且常被占用到 90% 以上，不能放大文件；
    // /data 有约 20MB 可用，同时声卡/库文件也在 /data，放这里最稳妥。
    let data_dir = std::path::PathBuf::from("/data/xiaozhi");
    if data_dir.is_dir() {
        data_dir
    } else {
        std::env::temp_dir()
    }
}

fn music_temp_path(epoch: u64) -> std::path::PathBuf {
    music_temp_dir().join(format!("{}{}.mp3", MUSIC_TEMP_PREFIX, epoch))
}

fn cleanup_stale_music_temps() {
    let dir = music_temp_dir();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(MUSIC_TEMP_PREFIX) {
                let path = entry.path();
                if std::fs::remove_file(&path).is_ok() {
                    log::info!("Removed stale music temp file: {}", path.display());
                }
            }
        }
    }
}

#[derive(Default)]
struct MusicDownloadState {
    downloaded: u64,
    done: bool,
    error: Option<String>,
}

/// 边下载边解码用的“增长中的文件”：解码线程读到这里时，如果数据还没写入，
/// 阻塞等待下载线程 condvar 通知；下载完成/失败后自然返回 EOF 或错误。
struct GrowingFile {
    file: std::fs::File,
    pos: u64,
    state: Arc<(Mutex<MusicDownloadState>, Condvar)>,
    epoch: u64,
    play_epoch: Arc<AtomicU64>,
}

impl std::io::Read for GrowingFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap();
        let to_read: usize;
        loop {
            if self.play_epoch.load(Ordering::SeqCst) != self.epoch {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "music superseded",
                ));
            }
            let available = st.downloaded.saturating_sub(self.pos);
            if available >= buf.len() as u64 {
                to_read = buf.len();
                break;
            }
            if st.done {
                if let Some(err) = &st.error {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        err.clone(),
                    ));
                }
                if available == 0 {
                    return Ok(0);
                }
                // 下载已结束：把剩余尾巴一次性交给 symphonia，哪怕不足整块。
                to_read = available as usize;
                break;
            }
            let (guard, _) = cv
                .wait_timeout(st, std::time::Duration::from_millis(500))
                .map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::Other,
                        format!("music wait failed: {}", e),
                    )
                })?;
            st = guard;
        }
        drop(st);
        use std::io::{Read, Seek, SeekFrom};
        let mut filled = 0usize;
        while filled < to_read {
            self.file.seek(SeekFrom::Start(self.pos + filled as u64))?;
            let n = self.file.read(&mut buf[filled..to_read])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "music temp file short read",
            ));
        }
        self.pos += filled as u64;
        Ok(filled)
    }
}

impl symphonia::core::io::MediaSource for GrowingFile {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        // 下载长度未知（文件仍在增长），不能提前返回当前部分长度误导探测。
        None
    }
}

impl std::io::Seek for GrowingFile {
    fn seek(&mut self, style: std::io::SeekFrom) -> std::io::Result<u64> {
        let (lock, _) = &*self.state;
        let downloaded = lock.lock().unwrap().downloaded;
        let new_pos: i128 = match style {
            std::io::SeekFrom::Start(pos) => {
                self.pos = pos;
                return Ok(pos);
            }
            std::io::SeekFrom::Current(delta) => self.pos as i128 + delta as i128,
            std::io::SeekFrom::End(delta) => downloaded as i128 + delta as i128,
        };
        if new_pos < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "negative seek in music stream",
            ));
        }
        self.pos = new_pos as u64;
        Ok(self.pos)
    }
}

fn finish_music_download(shared: &Arc<(Mutex<MusicDownloadState>, Condvar)>, error: Option<String>) {
    let (lock, cv) = &**shared;
    let mut st = lock.lock().unwrap();
    st.done = true;
    if let Some(err) = error {
        st.error = Some(err);
    }
    cv.notify_all();
}

/// 把音乐流式下载到磁盘临时文件，每写入一块就唤醒解码线程边下边播；
/// 这样既不会把 320kbps 整首 10MB+ MP3 同时驻留内存触发 lowmemorykiller，
/// 也不用等整首下载完才出声。
async fn download_music_to_file(
    url: &str,
    mut file: tokio::fs::File,
    epoch: u64,
    play_epoch: Arc<AtomicU64>,
    shared: Arc<(Mutex<MusicDownloadState>, Condvar)>,
) -> anyhow::Result<u64> {
    use tokio::io::AsyncWriteExt;

    if !url.starts_with("https://") && !url.starts_with("http://") {
        anyhow::bail!("Unsupported music URL scheme: {}", url);
    }
    // 音乐 MCP 的 meting 链接会按 UA 返回 302 到真实 mp3，缺少浏览器 UA 时实测返回空 body。
    let client = reqwest::Client::builder()
        .user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
        )
        .redirect(reqwest::redirect::Policy::limited(10))
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(120))
        .build()?;
    let mut resp = client
        .get(url)
        .header("Accept", "*/*")
        .header("Referer", "https://music.163.com/")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("HTTP {}", status);
    }
    if let Some(len) = resp.content_length() {
        log::info!("Music response: status={} content_length={}", status, len);
        if len == 0 {
            anyhow::bail!("Empty music response body");
        }
        if len as usize > MAX_MUSIC_BYTES {
            anyhow::bail!("Music file too large: {} bytes", len);
        }
    }
    let mut total: usize = 0;
    let mut last_progress: usize = 0;
    while let Some(chunk) = resp.chunk().await? {
        if play_epoch.load(Ordering::SeqCst) != epoch {
            anyhow::bail!("Music download superseded by newer epoch");
        }
        total += chunk.len();
        if total > MAX_MUSIC_BYTES {
            anyhow::bail!("Music file too large: {} bytes", total);
        }
        file.write_all(&chunk).await?;
        {
            let (lock, cv) = &*shared;
            let mut st = lock.lock().unwrap();
            st.downloaded = total as u64;
            cv.notify_all();
        }
        if total - last_progress >= 2 * 1024 * 1024 {
            last_progress = total;
            log::info!("Music download progress: {} bytes", total);
        }
    }
    file.flush().await?;
    if total == 0 {
        anyhow::bail!("Empty music response body (missing User-Agent or redirect?)");
    }
    Ok(total as u64)
}

fn decode_mp3_file_and_stream(
    path: &std::path::Path,
    epoch: u64,
    play_tx: mpsc::Sender<PlayPacket>,
    play_epoch: Arc<AtomicU64>,
    shared: Arc<(Mutex<MusicDownloadState>, Condvar)>,
) -> anyhow::Result<()> {
    use symphonia::core::audio::{SampleBuffer, Signal};
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::errors::Error as SymphoniaError;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path)
        .map_err(|e| anyhow::anyhow!("open music temp file {}: {}", path.display(), e))?;
    let growing = GrowingFile {
        file,
        pos: 0,
        state: shared,
        epoch,
        play_epoch: play_epoch.clone(),
    };
    let mss = MediaSourceStream::new(Box::new(growing), MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    hint.with_extension("mp3");
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| anyhow::anyhow!("probe mp3 failed: {}", e))?;
    let mut format = probed.format;
    let (track_id, codec_params) = {
        let track = format
            .default_track()
            .ok_or_else(|| anyhow::anyhow!("no audio track in mp3"))?;
        (track.id, track.codec_params.clone())
    };
    let mut decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())?;

    let mut packets: u64 = 0;
    let mut frames: u64 = 0;
    let mut sample_rate = 0u32;
    let mut channels = 0u16;

    loop {
        if play_epoch.load(Ordering::SeqCst) != epoch {
            log::info!("Music decode stopped by epoch change (epoch={})", epoch);
            break;
        }
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => break,
            Err(e) => return Err(anyhow::anyhow!("mp3 read error: {}", e)),
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = *decoded.spec();
                let capacity = decoded.capacity() as u64;
                let ch = spec.channels.count();
                if capacity == 0 || ch == 0 {
                    continue;
                }
                sample_rate = spec.rate;
                channels = ch as u16;
                let mut sample_buf = SampleBuffer::<i16>::new(capacity, spec);
                sample_buf.copy_interleaved_ref(decoded);
                let samples = sample_buf.samples();
                if samples.is_empty() {
                    continue;
                }
                frames += (samples.len() / ch) as u64;
                packets += 1;
                let payload = PlayPayload::Pcm {
                    samples: samples.to_vec(),
                    sample_rate,
                    channels,
                };
                if play_tx
                    .blocking_send(PlayPacket { epoch, payload })
                    .is_err()
                {
                    log::warn!("Music playback queue closed; stopping decode");
                    break;
                }
                if packets == 1 {
                    log::info!(
                        "Music playback started (first audio packet sent, epoch={}, rate={}, ch={})",
                        epoch,
                        sample_rate,
                        channels
                    );
                }
            }
            Err(SymphoniaError::DecodeError(e)) => {
                log::warn!("MP3 decode warning: {}", e);
                continue;
            }
            Err(e) => return Err(anyhow::anyhow!("mp3 decode error: {}", e)),
        }
    }
    log::info!(
        "Music decoded: packets={} frames={} rate={} ch={}",
        packets,
        frames,
        sample_rate,
        channels
    );
    Ok(())
}

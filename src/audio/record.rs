use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;
use anyhow::{bail, Result};

use super::alsa_device;
use super::audio_system::AudioConfig;
use super::echo_ref::EchoReference;
use super::frontend::AudioFrontEnd;
use super::opus_codec::OpusEncoder;
use super::AudioCaptureEvent;

/// Lightweight energy VAD used only by the legacy fallback wake gate when
/// `wakeword.external_cmd` is empty (local speech -> cloud STT verification).
/// With a real local KWS process configured, CoreController ignores these
/// events completely and uploads nothing until a local wake event arrives.
struct SimpleVad {
    noise_floor: f32,
    speaking: bool,
    above_count: u32,
    below_count: u32,
}

impl SimpleVad {
    fn new() -> Self {
        Self {
            noise_floor: 120.0,
            speaking: false,
            above_count: 0,
            below_count: 0,
        }
    }

    /// Returns Some(true) on speech start, Some(false) on speech end.
    fn feed(&mut self, rms: f32) -> Option<bool> {
        if !self.speaking {
            if rms < 1200.0 {
                self.noise_floor = self.noise_floor * 0.995 + rms * 0.005;
                self.noise_floor = self.noise_floor.clamp(40.0, 1200.0);
            }
            let threshold = (self.noise_floor * 3.0).max(450.0);
            if rms > threshold {
                self.above_count += 1;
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
            let threshold = (self.noise_floor * 2.0).max(300.0);
            if rms < threshold {
                self.below_count += 1;
                // ~320ms hangover at 5.3ms periods
                if self.below_count >= 60 {
                    self.speaking = false;
                    self.below_count = 0;
                    self.above_count = 0;
                    return Some(false);
                }
            } else {
                self.below_count = 0;
            }
        }
        None
    }
}

pub fn record_thread(
    config: &AudioConfig,
    cap_tx: mpsc::Sender<AudioCaptureEvent>,
    running: &AtomicBool,
    echo_ref: EchoReference,
) -> Result<()> {
    // 1. Open ALSA capture device
    let (pcm, params) =
        alsa_device::open_capture(&config.capture_device, config.sample_rate, config.channels)?;

    let actual_rate = params.sample_rate;
    let actual_channels = params.channels.max(1);
    let period_size = params.period_size.max(1);

    // 2. Initialize Opus encoder. The front-end produces mono PCM.
    let mut encoder = OpusEncoder::new(
        actual_rate,
        1,
        config.encode_frame_duration_ms,
        config.opus_sample_rate,
        config.opus_channels,
        config.opus_bitrate,
    )?;
    let input_frame_samples = encoder.input_frame_samples();

    // 3. Initialize dual-mic front-end (beamforming + AEC + NS/AGC) with a
    //    proper 20ms frame size. Speex AEC/NS expect ~20ms frames; feeding
    //    tiny 128-sample ALSA periods directly degrades speech.
    let frontend_frame = input_frame_samples.max(1);
    let mut frontend =
        AudioFrontEnd::new(frontend_frame, actual_rate, actual_channels, echo_ref)?;

    let mut accum_buf: Vec<i16> = Vec::with_capacity(input_frame_samples * 2);

    // Per-channel buffer for one ALSA period
    let mut channel_buffers: Vec<Vec<i16>> =
        (0..actual_channels as usize).map(|_| vec![0i16; period_size]).collect();

    // Per-channel accumulation buffers for building frontend_frame blocks
    let mut frame_buffers: Vec<Vec<i16>> =
        (0..actual_channels as usize).map(|_| vec![0i16; frontend_frame]).collect();
    let mut frame_fill: usize = 0;

    let mut read_buf = vec![0i16; period_size * actual_channels as usize];
    let mut mono_frame: Vec<i16> = Vec::with_capacity(frontend_frame);
    let mut vad = SimpleVad::new();

    let io = pcm.io_i16()?;

    log::info!(
        "Recording started: rate={}, ch={}, period={}, opus_frame_samples={}, frontend=2mic-beamform+aec+ns+agc",
        actual_rate,
        actual_channels,
        period_size,
        input_frame_samples,
    );

    while running.load(Ordering::Relaxed) {
        match io.readi(&mut read_buf) {
            Ok(frames) => {
                let frames = frames.min(period_size);
                if frames == 0 {
                    continue;
                }
                // Split interleaved → per-channel
                for i in 0..frames {
                    for ch in 0..actual_channels as usize {
                        channel_buffers[ch][i] =
                            read_buf[i * actual_channels as usize + ch];
                    }
                }

                // Local energy VAD on raw mic channel 0 (pre-AGC)
                let mut energy = 0.0f64;
                for &x in &channel_buffers[0][..frames] {
                    let xf = x as f64;
                    energy += xf * xf;
                }
                let rms = (energy / frames as f64).sqrt() as f32;
                if let Some(is_start) = vad.feed(rms) {
                    let ev = if is_start {
                        AudioCaptureEvent::SpeechStart
                    } else {
                        AudioCaptureEvent::SpeechEnd
                    };
                    let _ = cap_tx.blocking_send(ev);
                }

                // Accumulate into frontend_frame blocks (20ms)
                let mut src_off = 0usize;
                while src_off < frames {
                    let space = frontend_frame - frame_fill;
                    let take = space.min(frames - src_off);
                    for ch in 0..actual_channels as usize {
                        frame_buffers[ch][frame_fill..frame_fill + take]
                            .copy_from_slice(&channel_buffers[ch][src_off..src_off + take]);
                    }
                    frame_fill += take;
                    src_off += take;
                    if frame_fill == frontend_frame {
                        // Dual-mic beamforming → AEC → NS/AGC → mono PCM
                        frontend.process(&frame_buffers, frontend_frame, &mut mono_frame);
                        accum_buf.extend_from_slice(&mono_frame);
                        frame_fill = 0;

                        while accum_buf.len() >= input_frame_samples {
                            let frame = accum_buf[..input_frame_samples].to_vec();
                            match encoder.encode(&frame) {
                                Ok(opus_data) => {
                                    if !opus_data.is_empty() {
                                        if cap_tx
                                            .blocking_send(AudioCaptureEvent::Audio(opus_data))
                                            .is_err()
                                        {
                                            log::warn!(
                                                "Failed to send opus data, receiver dropped"
                                            );
                                            return Ok(());
                                        }
                                    }
                                }
                                Err(e) => {
                                    log::error!("Opus encode error: {}", e);
                                }
                            }
                            accum_buf.drain(..input_frame_samples);
                        }
                    }
                }
            }
            Err(e) => {
                log::warn!("ALSA capture error: {}, recovering...", e);
                frontend.reset_echo();
                if let Err(e2) = pcm.prepare() {
                    log::error!("Failed to recover PCM capture: {}", e2);
                    break;
                }
            }
        }
    }

    log::info!("Recording stopped");
    Ok(())
}


/// 原厂 wku 本地唤醒/前端采集线程（方糖 C1 MT8516）。
///
/// 直接独占 `hw:0,1` 以 48kHz/4ch/S16_LE 读取 TDM：
///   - 硬件每个 24k 样本重复两次，ch0/ch2 是两路麦克风，ch1/ch3 为无效数据；
///   - 取每对重复样本中的第一个得到 24k 有效帧，再 3:2 线性重采样到 16k；
///   - 每 512 帧（32ms）组成 `[mic0, mic1, 0, playback_ref]` 喂给原厂 wku 引擎；
///   - 唤醒/本地控制词由 cb_wku 回调，实时降噪后的 SGP PCM 由 cb_sgp 回调，
///     再经独立编码线程 Opus(16k->24k/20ms) 上传给云端（未唤醒时控制器直接丢弃）。
pub fn record_thread_wku(
    _config: &AudioConfig,
    wake_cfg: &crate::wakeword::WakeWordConfig,
    cap_tx: mpsc::Sender<AudioCaptureEvent>,
    running: &AtomicBool,
    echo_ref: EchoReference,
) -> Result<()> {
    const CAP_RATE: u32 = 48_000;
    const CAP_CH: usize = 4;
    const RAW_FRAMES: usize = 1536; // 48k 32ms -> 24k 768 -> 16k 512
    const OUT_FRAMES: usize = 512;

    // 硬件只接受 2 的幂周期；请求 1024 帧(21.3ms)并按实际周期读，避免 1536 缓冲在
    // 2048 周期上被拆成不规则的 1536/512 短读导致喂帧抖动。
    let (pcm, params) = alsa_device::open_capture_with_period(
        &wake_cfg.wku_capture_device,
        CAP_RATE,
        CAP_CH as u32,
        1024,
    )?;
    if params.sample_rate != CAP_RATE || params.channels as usize != CAP_CH {
        bail!(
            "WKU 采集要求 {}Hz/{}ch，但设备 {} 协商结果为 {}Hz/{}ch",
            CAP_RATE,
            CAP_CH,
            wake_cfg.wku_capture_device,
            params.sample_rate,
            params.channels
        );
    }

    // 先启动原厂 wku 引擎，再进入采集循环
    if let Err(e) = crate::wku::start_engine(wake_cfg) {
        log::error!("WKU 引擎启动失败: {:#}", e);
        return Err(e);
    }

    let io = pcm.io_i16()?;
    let read_frames = (params.period_size as usize).clamp(256, 4096);
    let mut read_buf = vec![0i16; read_frames * CAP_CH];
    let mut stage: Vec<i16> = Vec::with_capacity(RAW_FRAMES * CAP_CH * 2);
    let mut out = vec![0i16; OUT_FRAMES * CAP_CH];
    let mut ref_buf = vec![0i16; OUT_FRAMES];

    log::info!(
        "WKU 采集已启动: device={} rate={} ch={} period={} read_frames={} -> 24k->16k / 512帧喂入 (ref=playback)",
        wake_cfg.wku_capture_device,
        params.sample_rate,
        params.channels,
        params.period_size,
        read_frames
    );

    let mut total_out_frames: u64 = 0;
    let mut feed_errors: u64 = 0;
    let mut diag_tick: u64 = 0;
    let mut last_diag = std::time::Instant::now();
    let mut acc_mic0 = 0f64;
    let mut acc_ref = 0f64;
    let mut acc_n = 0u64;

    while running.load(Ordering::Relaxed) {
        match io.readi(&mut read_buf) {
            Ok(n) if n > 0 => {
                let n = n.min(read_frames);
                stage.extend_from_slice(&read_buf[..n * CAP_CH]);

                while stage.len() >= RAW_FRAMES * CAP_CH {
                    // 每 32ms 消费一帧播放参考（16kHz 单声道）
                    echo_ref.read(&mut ref_buf);
                    {
                        let src = &stage[..RAW_FRAMES * CAP_CH];
                        let uniq = RAW_FRAMES / 2; // 768 个 24k 唯一帧
                        for ff in 0..OUT_FRAMES {
                            let pos = ff as f64 * 1.5; // 24k -> 16k
                            let mut i0 = pos as usize;
                            let frac = (pos - i0 as f64) as f32;
                            let mut i1 = i0 + 1;
                            if i0 >= uniq {
                                i0 = uniq - 1;
                            }
                            if i1 >= uniq {
                                i1 = uniq - 1;
                            }
                            let s0 = (i0 * 2) * CAP_CH;
                            let s1 = (i1 * 2) * CAP_CH;
                            let m0a = src[s0] as f32;
                            let m0b = src[s1] as f32;
                            let m1a = src[s0 + 2] as f32;
                            let m1b = src[s1 + 2] as f32;
                            out[ff * CAP_CH] = (m0a + (m0b - m0a) * frac) as i16;
                            out[ff * CAP_CH + 1] = (m1a + (m1b - m1a) * frac) as i16;
                            out[ff * CAP_CH + 2] = 0;
                            out[ff * CAP_CH + 3] = ref_buf[ff];
                        }
                    }
                    let rc = crate::wku::feed(&out);
                    if rc != 0 {
                        feed_errors += 1;
                        if feed_errors <= 5 || feed_errors % 200 == 0 {
                            log::warn!("wku_feed 返回 {} (累计 {})", rc, feed_errors);
                        }
                    }
                    total_out_frames += OUT_FRAMES as u64;
                    diag_tick += 1;
                    stage.drain(..RAW_FRAMES * CAP_CH);
                    for ff in 0..OUT_FRAMES {
                        let a = out[ff * CAP_CH] as f64;
                        let r = out[ff * CAP_CH + 3] as f64;
                        acc_mic0 += a * a;
                        acc_ref += r * r;
                        acc_n += 1;
                    }
                    if last_diag.elapsed() >= std::time::Duration::from_secs(2) && acc_n > 0 {
                        last_diag = std::time::Instant::now();
                        let r0 = (acc_mic0 / acc_n as f64).sqrt();
                        let rr = (acc_ref / acc_n as f64).sqrt();
                        log::info!("[wku-feed] mic0_rms={:.0} ref_rms={:.0} out_frames={}", r0, rr, total_out_frames);
                        acc_mic0 = 0.0;
                        acc_ref = 0.0;
                        acc_n = 0;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                log::warn!("WKU ALSA 采集错误: {}，尝试恢复...", e);
                if let Err(e2) = pcm.prepare() {
                    log::error!("WKU ALSA 恢复失败: {}", e2);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    if !running.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }
        }
    }

    crate::wku::stop_engine();
    log::info!(
        "WKU 采集已停止: 处理 16k 帧 {} ({}ms), feed_errors={}, cap_tx_closed={}",
        total_out_frames,
        total_out_frames * 1000 / 16_000,
        feed_errors,
        cap_tx.is_closed()
    );
    Ok(())
}

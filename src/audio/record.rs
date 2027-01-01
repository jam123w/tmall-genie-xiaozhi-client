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


/// 原厂 2.16 录音/唤醒采集封装：`dsnoop_16`（系统 alsa.conf 定义）
/// 原生 16 kHz / 4ch / S32_LE，每周期 800 帧（50ms）。
mod wku_alsa {
    use anyhow::{bail, Result};
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_void};

    const SND_PCM_STREAM_CAPTURE: c_int = 1;
    const SND_PCM_FORMAT_S32_LE: c_int = 10;
    const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;

    unsafe extern "C" {
        fn snd_pcm_open(
            pcm: *mut *mut c_void,
            name: *const c_char,
            stream: c_int,
            mode: c_int,
        ) -> c_int;
        fn snd_pcm_set_params(
            pcm: *mut c_void,
            format: c_int,
            access: c_int,
            channels: c_uint,
            rate: c_uint,
            soft_resample: c_int,
            latency: c_uint,
        ) -> c_int;
        fn snd_pcm_readi(pcm: *mut c_void, buffer: *mut c_void, size: c_ulong) -> isize;
        fn snd_pcm_recover(pcm: *mut c_void, err: c_int, silent: c_int) -> c_int;
        fn snd_pcm_prepare(pcm: *mut c_void) -> c_int;
        fn snd_pcm_close(pcm: *mut c_void) -> c_int;
        fn snd_strerror(errnum: c_int) -> *const c_char;
    }

    fn err_str(rc: c_int) -> String {
        unsafe {
            let p = snd_strerror(rc);
            if p.is_null() {
                format!("rc={}", rc)
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    pub struct WkuPcmCapture {
        pcm: *mut c_void,
        pub device: String,
    }

    impl WkuPcmCapture {
        pub fn open(device: &str, rate: u32, channels: u32) -> Result<Self> {
            let name = CString::new(device)
                .map_err(|_| anyhow::anyhow!("WKU 采集设备名包含 NUL 字节"))?;
            let mut pcm: *mut c_void = std::ptr::null_mut();
            let rc = unsafe { snd_pcm_open(&mut pcm, name.as_ptr(), SND_PCM_STREAM_CAPTURE, 0) };
            if rc < 0 || pcm.is_null() {
                bail!("snd_pcm_open({}) 失败: {}", device, err_str(rc));
            }
            let rc = unsafe {
                snd_pcm_set_params(
                    pcm,
                    SND_PCM_FORMAT_S32_LE,
                    SND_PCM_ACCESS_RW_INTERLEAVED,
                    channels as c_uint,
                    rate as c_uint,
                    1,
                    200_000,
                )
            };
            if rc < 0 {
                unsafe { snd_pcm_close(pcm) };
                bail!(
                    "snd_pcm_set_params({} {}Hz {}ch S32_LE) 失败: {}",
                    device,
                    rate,
                    channels,
                    err_str(rc)
                );
            }
            Ok(Self {
                pcm,
                device: device.to_string(),
            })
        }

        /// 阻塞读取恰好 `frames` 个 16k/4ch/S32_LE 原始帧（每个样本 4 字节）。
        pub fn read_exact(&self, buf: &mut [u8], frames: usize, channels: usize) -> Result<()> {
            let frame_bytes = channels * 4;
            let mut got = 0usize;
            while got < frames {
                let rc = unsafe {
                    snd_pcm_readi(
                        self.pcm,
                        buf.as_mut_ptr().add(got * frame_bytes) as *mut c_void,
                        (frames - got) as c_ulong,
                    )
                };
                if rc < 0 {
                    let err = rc as c_int;
                    log::warn!("WKU ALSA 采集错误: {}，尝试 recover...", err_str(err));
                    let r = unsafe { snd_pcm_recover(self.pcm, err, 1) };
                    if r < 0 {
                        let p = unsafe { snd_pcm_prepare(self.pcm) };
                        if p < 0 {
                            bail!(
                                "WKU ALSA recover={} prepare={} 失败: {}",
                                r,
                                p,
                                err_str(p)
                            );
                        }
                    }
                    continue;
                }
                if rc == 0 {
                    continue;
                }
                got += (rc as usize).min(frames - got);
            }
            Ok(())
        }
    }

    impl Drop for WkuPcmCapture {
        fn drop(&mut self) {
            unsafe {
                snd_pcm_close(self.pcm);
            }
        }
    }
}

/// 原厂 wku 本地唤醒/前端采集线程（方糖 C1 MT8516）。
///
/// 与原厂 2.16 完全一致：
///   - 从 `dsnoop_16` 以 16kHz / 4ch / S32_LE 原生采样（周期 800 帧 = 50ms）；
///   - 每个 S32 样本取高 16 位得到 S16，通道布局保持不变：
///       ch0=mic0, ch1=mic1, ch2=备用(近静音), ch3=硬件播放回环参考；
///   - 4ch/800 帧**原样**送入原厂 wku（内部 libace 完成双麦波束形成 + 硬件参考 AEC +
///     降噪/AGC），不再做 48k→16k 重采样、不再用软件时间线 echo_ref 做参考、
///     也不再叠加 libaiengine 的二次 AEC；
///   - 唤醒/本地控制词由 cb_wku 回调；上传给云端的 PCM 直接使用 wku `cb_sgp`
///     （status==0）的连续 16k 单声道处理后音频（libwakeup_sync_api 已实测在播放
///     提示音期间相对原始双麦有约 31dB 回声抑制，残余 RMS≈125，低于近端人声）。
pub fn record_thread_wku(
    _config: &AudioConfig,
    wake_cfg: &crate::wakeword::WakeWordConfig,
    cap_tx: mpsc::Sender<AudioCaptureEvent>,
    running: &AtomicBool,
    _echo_ref: EchoReference,
) -> Result<()> {
    const CAP_RATE: u32 = 16_000;
    const CAP_CH: usize = 4;
    const FRAMES: usize = 800; // dsnoop_16 原生周期 800 帧 = 50ms

    // 原厂设备是 dsnoop_16（hw:0,1 的 16k/4ch/S32 视图）。
    // 兼容旧配置里的 hw:0,1 / genie_tdm / genie_cap，统一改用原厂设备。
    let configured = wake_cfg.wku_capture_device.as_str();
    let device = match configured {
        "" | "hw:0,1" | "genie_tdm" | "genie_cap" => "dsnoop_16",
        other => other,
    };
    let capture = match wku_alsa::WkuPcmCapture::open(device, CAP_RATE, CAP_CH as u32) {
        Ok(c) => c,
        Err(e) => bail!(
            "无法打开原厂 WKU 采集设备 {}（configured={}）: {:#}",
            device,
            configured,
            e
        ),
    };
    log::info!(
        "WKU 采集设备已打开: {} (configured={}) rate={} ch={} S32_LE -> S16(高16位), 每块 {} 帧({}ms)",
        capture.device,
        configured,
        CAP_RATE,
        CAP_CH,
        FRAMES,
        FRAMES * 1000 / CAP_RATE as usize
    );

    if let Err(e) = crate::wku::start_engine(wake_cfg) {
        log::error!("WKU 引擎启动失败: {:#}", e);
        return Err(e);
    }

    let mut raw_s32 = vec![0u8; FRAMES * CAP_CH * 4];
    let mut out = vec![0i16; FRAMES * CAP_CH];
    let mut total_in_frames: u64 = 0;
    let mut feed_errors: u64 = 0;
    let mut last_log = std::time::Instant::now();
    let mut acc_sq = [0f64; 4];
    let mut acc_ref_peak = 0i32;
    let mut acc_n: u64 = 0;

    log::info!(
        "WKU 原厂前端已启动: 4ch=[mic0,mic1,aux,hw_ref(ch3)] 原样喂 wku_feed；上行直接用 cb_sgp 连续处理后 PCM(16k mono)"
    );

    while running.load(Ordering::Relaxed) {
        if let Err(e) = capture.read_exact(&mut raw_s32, FRAMES, CAP_CH) {
            log::warn!("WKU 采集读取失败: {:#}，稍后重试", e);
            std::thread::sleep(std::time::Duration::from_millis(50));
            continue;
        }

        // S32_LE -> S16_LE：直接取每个样本的高 16 位（字节 2,3），
        // 保持原厂 4ch 布局，不做重采样与通道重排。
        let n_samples = FRAMES * CAP_CH;
        for i in 0..n_samples {
            let b = i * 4;
            out[i] = i16::from_le_bytes([raw_s32[b + 2], raw_s32[b + 3]]);
        }

        // 每块统计 4 个硬件通道，用于 1s 日志和硬件参考活跃时间戳。
        let mut block_sq = [0f64; 4];
        let mut block_ref_peak = 0i32;
        for ff in 0..FRAMES {
            let base = ff * CAP_CH;
            for c in 0..4 {
                let v = out[base + c] as f64;
                block_sq[c] += v * v;
            }
            let rp = (out[base + 3] as i32).abs();
            if rp > block_ref_peak {
                block_ref_peak = rp;
            }
        }
        let hw_ref_rms = (block_sq[3] / FRAMES as f64).sqrt() as f32;
        // ch3 静默底噪约 20~30 RMS、播放时约 600~1000 RMS；>40 视为扬声器正在出声。
        // 用实际硬件回环参考（含 ALSA 排队/余音）驱动连续对话的 ref_quiet_for_ms。
        crate::wku::note_hw_ref_rms(hw_ref_rms);
        if hw_ref_rms > 40.0 {
            super::echo_ref::mark_ref_level(hw_ref_rms);
        }
        for c in 0..4 {
            acc_sq[c] += block_sq[c];
        }
        if block_ref_peak > acc_ref_peak {
            acc_ref_peak = block_ref_peak;
        }
        acc_n += FRAMES as u64;

        let rc = crate::wku::feed(&out);
        if rc != 0 {
            feed_errors += 1;
            if feed_errors <= 5 || feed_errors % 200 == 0 {
                log::warn!("wku_feed 返回 {} (累计 {})", rc, feed_errors);
            }
        }
        total_in_frames += FRAMES as u64;

        if last_log.elapsed() >= std::time::Duration::from_secs(1) && acc_n > 0 {
            last_log = std::time::Instant::now();
            let rms = [
                (acc_sq[0] / acc_n as f64).sqrt(),
                (acc_sq[1] / acc_n as f64).sqrt(),
                (acc_sq[2] / acc_n as f64).sqrt(),
                (acc_sq[3] / acc_n as f64).sqrt(),
            ];
            log::info!(
                "[wku-feed] mic0_rms={:.0} mic1_rms={:.0} aux_rms={:.0} hw_ref_rms={:.0} ref_peak={} out_frames={}",
                rms[0],
                rms[1],
                rms[2],
                rms[3],
                acc_ref_peak,
                total_in_frames
            );
            acc_sq = [0f64; 4];
            acc_ref_peak = 0;
            acc_n = 0;
        }
    }

    crate::wku::stop_engine();
    log::info!(
        "WKU 采集已停止: 处理 16k 帧 {} ({}ms), feed_errors={}, cap_tx_closed={}",
        total_in_frames,
        total_in_frames * 1000 / CAP_RATE as u64,
        feed_errors,
        cap_tx.is_closed()
    );
    Ok(())
}

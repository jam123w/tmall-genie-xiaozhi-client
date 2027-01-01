use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;
use anyhow::{bail, Result};

use super::alsa_device;
use super::audio_system::AudioConfig;
use super::aec::AdaptiveEchoCanceller;
use super::echo_ref::EchoReference;
use super::frontend::AudioFrontEnd;
use super::opus_codec::OpusEncoder;
use super::echo_supp::SpectralEchoSuppressor;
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


/// 与已经真机验证过的 wku_probe 完全一致的原厂采样打开方式：
/// `snd_pcm_open` + `snd_pcm_set_params(S16_LE, RW_INTERLEAVED, 48k, 4ch, resample=1, latency=200ms)`。
/// 走 `/home/root/.asoundrc` 的 `genie_tdm` dsnoop，避免直接独占 `hw:0,1` 时周期/缓冲不同
/// 导致 libace 降噪状态异常（应用内 SGP 底噪 250~300 RMS，而探针只有 ~65 RMS）。
mod wku_alsa {
    use anyhow::{bail, Result};
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_void};

    const SND_PCM_STREAM_CAPTURE: c_int = 1;
    const SND_PCM_FORMAT_S16_LE: c_int = 2;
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
                    SND_PCM_FORMAT_S16_LE,
                    SND_PCM_ACCESS_RW_INTERLEAVED,
                    channels as c_uint,
                    rate as c_uint,
                    1,
                    200_000,
                )
            };
            if rc < 0 {
                unsafe { snd_pcm_close(pcm) };
                bail!("snd_pcm_set_params({} {}Hz {}ch) 失败: {}", device, rate, channels, err_str(rc));
            }
            Ok(Self { pcm, device: device.to_string() })
        }

        /// 阻塞读取恰好 `frames` 个 48k/4ch 原始帧；出错时按 probe 的方式 recover。
        pub fn read_exact(&self, buf: &mut [i16], frames: usize, channels: usize) -> Result<()> {
            let mut got = 0usize;
            while got < frames {
                let rc = unsafe {
                    snd_pcm_readi(
                        self.pcm,
                        buf.as_mut_ptr().add(got * channels) as *mut c_void,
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
                            bail!("WKU ALSA recover={} prepare={} 失败: {}", r, p, err_str(p));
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
/// 优先走原厂 `.asoundrc` 的 `genie_tdm`（dsnoop hw:0,1），以 48kHz/4ch/S16_LE 读取 TDM：
///   - 硬件每个 24k 样本重复两次，ch0/ch2 是两路麦克风，ch1/ch3 为无效数据；
///   - 取每对重复样本中的第一个得到 24k 有效帧，再 3:2 线性重采样到 16k；
///   - 每 512 帧（32ms）组成 `[mic0, mic1, playback_ref, playback_ref]` 喂给原厂 wku 引擎；
///   - 唤醒/本地控制词由 cb_wku 回调，实时降噪后的 SGP PCM 由 cb_sgp 回调，
///     再经独立编码线程 Opus(16k->24k/20ms) 上传给云端（未唤醒时控制器直接丢弃）。
/// 粗略估计 mic 相对 ref 的延迟（互相关峰值，16k 采样，8x 下采样到 2k，
/// 搜索 -1s..+1s，分辨率 0.5ms）。正值表示 mic 里的回声比 ref 晚。
fn estimate_echo_lag(mic: &[i16], reference: &[i16]) -> (i32, f64, f64) {
    const DS: usize = 16;
    let n = mic.len().min(reference.len()) / DS;
    let mut md = Vec::with_capacity(n);
    let mut rd = Vec::with_capacity(n);
    for k in 0..n {
        let mut sm = 0i64;
        let mut sr = 0i64;
        for j in 0..DS {
            sm += mic[k * DS + j] as i64;
            sr += reference[k * DS + j] as i64;
        }
        md.push(sm as f64);
        rd.push(sr as f64);
    }
    let norm = |a: &[f64], b: &[f64], lag: isize| -> f64 {
        let mut num = 0.0f64;
        let mut ea = 0.0f64;
        let mut eb = 0.0f64;
        let len = a.len() as isize;
        for i in 0..a.len() {
            let j = i as isize - lag;
            if j < 0 || j >= len {
                continue;
            }
            let x = a[i];
            let y = b[j as usize];
            num += x * y;
            ea += x * x;
            eb += y * y;
        }
        if ea <= 1e-9 || eb <= 1e-9 { 0.0 } else { num / (ea.sqrt() * eb.sqrt()) }
    };
    // 下采样后采样率 1kHz，搜索 ±1s 共 ±1000 点。
    let max_lag = 1000isize;
    let mut best_lag = 0isize;
    let mut best_corr = f64::NEG_INFINITY;
    for lag in -max_lag..=max_lag {
        let c = norm(&md, &rd, lag);
        if c > best_corr {
            best_corr = c;
            best_lag = lag;
        }
    }
    let corr0 = norm(&md, &rd, 0);
    // lag 的单位是 1k 采样点 -> 转成 16k 采样点。
    ((best_lag * 16) as i32, best_corr, corr0)
}

struct AdaptiveEchoPath {
    aec_l: AdaptiveEchoCanceller,
    aec_r: AdaptiveEchoCanceller,
    supp_l: SpectralEchoSuppressor,
    supp_r: SpectralEchoSuppressor,
    echo_l: Vec<i16>,
    echo_r: Vec<i16>,
    supp_out_l: Vec<i16>,
    supp_out_r: Vec<i16>,
}

impl AdaptiveEchoPath {
    fn new() -> Self {
        Self {
            aec_l: AdaptiveEchoCanceller::new_left(Some(
                "/data/xiaozhi/aec_model_l.bin".to_string(),
            )),
            aec_r: AdaptiveEchoCanceller::new_right(Some(
                "/data/xiaozhi/aec_model_r.bin".to_string(),
            )),
            supp_l: SpectralEchoSuppressor::new(),
            supp_r: SpectralEchoSuppressor::new(),
            echo_l: vec![0i16; 512],
            echo_r: vec![0i16; 512],
            supp_out_l: vec![0i16; 512],
            supp_out_r: vec![0i16; 512],
        }
    }

    fn process(
        &mut self,
        mic_l: &[i16],
        mic_r: &[i16],
        reference: &[i16],
        clean_l: &mut [i16],
        clean_r: &mut [i16],
    ) {
        self.aec_l
            .process(mic_l, reference, clean_l, &mut self.echo_l);
        self.supp_l
            .process(&*clean_l, &self.echo_l, &mut self.supp_out_l);
        clean_l.copy_from_slice(&self.supp_out_l[..clean_l.len()]);

        self.aec_r
            .process(mic_r, reference, clean_r, &mut self.echo_r);
        self.supp_r
            .process(&*clean_r, &self.echo_r, &mut self.supp_out_r);
        clean_r.copy_from_slice(&self.supp_out_r[..clean_r.len()]);
    }
}

enum EchoProcessor {
    Factory(super::factory_aec::FactoryAec),
    Adaptive(AdaptiveEchoPath),
}

impl EchoProcessor {
    fn new() -> Self {
        match super::factory_aec::FactoryAec::new() {
            Ok(aec) => Self::Factory(aec),
            Err(e) => {
                log::warn!("[aec-factory] 原厂 AEC 初始化失败，回退自研 NLMS: {:#}", e);
                Self::Adaptive(AdaptiveEchoPath::new())
            }
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Factory(_) => "factory-libaiengine",
            Self::Adaptive(_) => "adaptive-nlms",
        }
    }

    fn process(
        &mut self,
        mic_l: &[i16],
        mic_r: &[i16],
        reference: &[i16],
        clean_l: &mut [i16],
        clean_r: &mut [i16],
    ) {
        match self {
            Self::Factory(aec) => aec.process(mic_l, mic_r, reference, clean_l, clean_r),
            Self::Adaptive(p) => p.process(mic_l, mic_r, reference, clean_l, clean_r),
        }
    }

    fn log_periodic(&mut self, mic_rms: f64, clean_rms: f64) {
        match self {
            Self::Factory(_) => {
                let erle = if clean_rms > 1e-6 {
                    20.0 * (mic_rms.max(1.0) / clean_rms).log10()
                } else {
                    99.0
                };
                log::info!(
                    "[aec-factory] mic_rms={:.0} clean_rms={:.0} erle={:.1}dB",
                    mic_rms,
                    clean_rms,
                    erle
                );
            }
            Self::Adaptive(p) => {
                log::info!(
                    "[aec-nlms] lag={:.1}ms locked={} corr={:.3} wnorm={:.2} erle={:.1}dB",
                    p.aec_l.lag_ms(),
                    p.aec_l.lag_locked(),
                    p.aec_l.last_corr(),
                    p.aec_l.weight_norm(),
                    p.aec_l.last_erle_db()
                );
                p.aec_l.save_if_dirty();
                p.aec_r.save_if_dirty();
            }
        }
    }
}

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

    // 与探针一致：老配置 hw:0,1 时优先改走 .asoundrc 的 genie_tdm dsnoop，
    // 打开失败再回退到配置值；其他配置值按用户配置打开。
    let configured = wake_cfg.wku_capture_device.as_str();
    let mut candidates: Vec<&str> = Vec::new();
    if configured == "hw:0,1" {
        candidates.push("genie_tdm");
        candidates.push(configured);
    } else {
        candidates.push(configured);
    }
    let mut capture = None;
    for dev in candidates {
        match wku_alsa::WkuPcmCapture::open(dev, CAP_RATE, CAP_CH as u32) {
            Ok(c) => {
                log::info!(
                    "WKU 采集设备已打开: {} (configured={}) rate={} ch={} S16_LE latency=200ms",
                    c.device,
                    configured,
                    CAP_RATE,
                    CAP_CH
                );
                capture = Some(c);
                break;
            }
            Err(e) => log::warn!("WKU 采集设备 {} 打开失败: {}", dev, e),
        }
    }
    let Some(capture) = capture else {
        bail!("无法打开 WKU 采集设备（configured={}）", configured);
    };

    // 先启动原厂 wku 引擎，再进入采集循环
    if let Err(e) = crate::wku::start_engine(wake_cfg) {
        log::error!("WKU 引擎启动失败: {:#}", e);
        return Err(e);
    }

    let mut raw_buf = vec![0i16; RAW_FRAMES * CAP_CH];
    let mut out = vec![0i16; OUT_FRAMES * CAP_CH];
    let mut ref_buf = vec![0i16; OUT_FRAMES];
    let mut mic_l = vec![0i16; OUT_FRAMES];
    let mut mic_r = vec![0i16; OUT_FRAMES];
    let mut ch1_buf = vec![0i16; OUT_FRAMES];
    let mut ch3_buf = vec![0i16; OUT_FRAMES];
    let mut clean_l = vec![0i16; OUT_FRAMES];
    let mut clean_r = vec![0i16; OUT_FRAMES];
    let mut aec_raw_l = vec![0i16; OUT_FRAMES];
    let mut aec_raw_r = vec![0i16; OUT_FRAMES];
    // 原厂唤醒引擎本身不做回声消除。先尝试原厂 libaiengine AEC：
    // input 4ch=[mic_l, mic_r, 0, ref]，输出两路消除后的麦克风信号。
    // 如果原厂库/配置初始化失败，再回退到自研 NLMS + 残余谱抑制。
    let mut echo = EchoProcessor::new();

    log::info!(
        "WKU 采集已启动: device={} 严格每{}帧喂入 -> 24k->16k / 512帧 (echo_backend={}, ref=playback)",
        capture.device,
        RAW_FRAMES,
        echo.name(),
    );

    let mut total_out_frames: u64 = 0;
    let mut feed_errors: u64 = 0;
    // 诊断录音：检测到播放参考后，把“前 1 秒 + 后续 8 秒”的
    // [mic_l, ref, aec_raw_l, aec_raw_r] 写到 /data/xiaozhi/aec_diag.raw，用于离线分析。
    let mut diag_ring: std::collections::VecDeque<[i16; 7]> =
        std::collections::VecDeque::with_capacity(16_512);
    let mut diag_file: Option<std::fs::File> = None;
    let mut diag_remaining: usize = 0;
    let mut diag_done = false;
    let mut last_diag = std::time::Instant::now();
    let mut acc_mic0 = 0f64;
    let mut acc_clean = 0f64;
    let mut acc_raw = 0f64;
    let mut acc_ref = 0f64;
    let mut acc_ref_peak = 0i32;
    let mut acc_n = 0u64;
    // 诊断用：保留最近 2 秒 mic_l / ref（16k），计算互相关峰值延迟。
    const HIST_LEN: usize = 32_000;
    let mut hist_mic: Vec<i16> = Vec::with_capacity(HIST_LEN + OUT_FRAMES);
    let mut hist_ref: Vec<i16> = Vec::with_capacity(HIST_LEN + OUT_FRAMES);

    while running.load(Ordering::Relaxed) {
        // 和验证过的 wku_probe 完全一致：阻塞凑满 1536 个 48k 原始帧(32ms)再喂一次，
        // 不再按 1024 周期拆成 21ms/43ms 抖动，否则 libace 的降噪/波束状态会失锁。
        if !running.load(Ordering::Relaxed) {
            break;
        }
        if let Err(e) = capture.read_exact(&mut raw_buf, RAW_FRAMES, CAP_CH) {
            log::warn!("WKU 采集读取失败: {:#}，稍后重试", e);
            std::thread::sleep(std::time::Duration::from_millis(50));
            continue;
        }
        echo_ref.read(total_out_frames, &mut ref_buf);
        {
            let ref_e: f64 = ref_buf.iter().map(|&v| (v as f64) * (v as f64)).sum();
            super::echo_ref::mark_ref_level((ref_e / OUT_FRAMES as f64).sqrt() as f32);
        }
        {
            let src = &raw_buf[..RAW_FRAMES * CAP_CH];
            let uniq = RAW_FRAMES / 2; // 768 个 24k 唯一帧
            for ff in 0..OUT_FRAMES {
                let pos = ff as f64 * 1.5; // 24k -> 16k
                let mut i0 = pos as usize;
                let frac = (pos - i0 as f64) as f32;
                let mut i1 = i0 + 1;
                if i0 >= uniq { i0 = uniq - 1; }
                if i1 >= uniq { i1 = uniq - 1; }
                let s0 = (i0 * 2) * CAP_CH;
                let s1 = (i1 * 2) * CAP_CH;
                let m0a = src[s0] as f32;
                let m0b = src[s1] as f32;
                let m1a = src[s0 + 2] as f32;
                let m1b = src[s1 + 2] as f32;
                mic_l[ff] = (m0a + (m0b - m0a) * frac) as i16;
                mic_r[ff] = (m1a + (m1b - m1a) * frac) as i16;
                let c1a = src[s0 + 1] as f32;
                let c1b = src[s1 + 1] as f32;
                let c3a = src[s0 + 3] as f32;
                let c3b = src[s1 + 3] as f32;
                ch1_buf[ff] = (c1a + (c1b - c1a) * frac) as i16;
                ch3_buf[ff] = (c3a + (c3b - c3a) * frac) as i16;
            }
        }
        // 声学回声消除：默认使用原厂 AEC；初始化失败时回退自研 NLMS。
        echo.process(&mic_l, &mic_r, &ref_buf, &mut clean_l, &mut clean_r);
        aec_raw_l.copy_from_slice(&clean_l);
        aec_raw_r.copy_from_slice(&clean_r);
        // 诊断落盘（仅在首次出现明显播放参考时触发一次）
        if !diag_done {
            for ff in 0..OUT_FRAMES {
                diag_ring.push_back([mic_l[ff], mic_r[ff], ch1_buf[ff], ch3_buf[ff], ref_buf[ff], aec_raw_l[ff], aec_raw_r[ff]]);
                if diag_ring.len() > 16_000 {
                    diag_ring.pop_front();
                }
            }
            if diag_file.is_none() {
                let ref_energy: f64 = ref_buf.iter().map(|&x| (x as f64) * (x as f64)).sum();
                if (ref_energy / OUT_FRAMES as f64).sqrt() > 150.0 {
                    match std::fs::File::create("/data/xiaozhi/aec_diag.raw") {
                        Ok(mut f) => {
                            use std::io::Write;
                            let mut bytes = Vec::with_capacity(diag_ring.len() * 14);
                            for ch in diag_ring.iter() {
                                for &v in ch.iter() {
                                    bytes.extend_from_slice(&v.to_le_bytes());
                                }
                            }
                            let _ = f.write_all(&bytes);
                            log::info!("[aec-dump] start /data/xiaozhi/aec_diag.raw pre_roll_frames={}", diag_ring.len());
                            diag_file = Some(f);
                            diag_remaining = 16_000 * 8;
                        }
                        Err(e) => {
                            log::warn!("[aec-dump] create failed: {}", e);
                            diag_done = true;
                        }
                    }
                }
            } else if let Some(f) = diag_file.as_mut() {
                use std::io::Write;
                let mut bytes = Vec::with_capacity(OUT_FRAMES * 14);
                for ff in 0..OUT_FRAMES {
                    for &v in &[mic_l[ff], mic_r[ff], ch1_buf[ff], ch3_buf[ff], ref_buf[ff], aec_raw_l[ff], aec_raw_r[ff]] {
                        bytes.extend_from_slice(&v.to_le_bytes());
                    }
                }
                let _ = f.write_all(&bytes);
                if diag_remaining > OUT_FRAMES {
                    diag_remaining -= OUT_FRAMES;
                } else {
                    let _ = f.flush();
                    log::info!("[aec-dump] done /data/xiaozhi/aec_diag.raw");
                    diag_file = None;
                    diag_done = true;
                }
            }
        }
        for ff in 0..OUT_FRAMES {
            // 原厂 merge 输出布局是 [mic0, mic1, refL, refR]；这里 ch0/ch1 用 AEC 后的
            // 干净双麦，ch2/ch3 仍带参考以保持 4ch 输入布局。
            out[ff * CAP_CH] = clean_l[ff];
            out[ff * CAP_CH + 1] = clean_r[ff];
            out[ff * CAP_CH + 2] = ref_buf[ff];
            out[ff * CAP_CH + 3] = ref_buf[ff];
        }
        let rc = crate::wku::feed(&out);
        if rc != 0 {
            feed_errors += 1;
            if feed_errors <= 5 || feed_errors % 200 == 0 {
                log::warn!("wku_feed 返回 {} (累计 {})", rc, feed_errors);
            }
        }
        // 云端上行不再取 wku 的 SGP 输出：wku 内部还会做二次 AEC/波束处理，
        // 会把已由 libaiengine 消过回声的 clean 再减一次，既漏提示音又吃人声。
        // 上传窗口由 wku 的 status=0 SGP 回调计时打开，窗内直接上行 AEC clean。
        // 始终把 AEC clean 送给上行编码线程：realtime 模式需要连续流，
        // 且由控制器按状态决定是否上传，不再依赖 wku 的 SGP 窗口。
        // 把当前播放参考能量一并传入，播放期间采用更严格的增益门限，避免放大残余回声。
        let ref_chunk_rms = (ref_buf.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>()
            / OUT_FRAMES as f64)
            .sqrt() as f32;
        crate::wku::send_clean_pcm(&clean_l, &clean_r, ref_chunk_rms);
        total_out_frames += OUT_FRAMES as u64;
        hist_mic.extend_from_slice(&mic_l);
        hist_ref.extend_from_slice(&ref_buf);
        if hist_mic.len() > HIST_LEN + OUT_FRAMES {
            let drop_n = hist_mic.len() - HIST_LEN;
            hist_mic.drain(..drop_n);
            hist_ref.drain(..drop_n);
        }
        for ff in 0..OUT_FRAMES {
            let m = mic_l[ff] as f64;
            let a = out[ff * CAP_CH] as f64;
            let raw = aec_raw_l[ff] as f64;
            let r = ref_buf[ff] as f64;
            acc_mic0 += m * m;
            acc_clean += a * a;
            acc_raw += raw * raw;
            acc_ref += r * r;
            let rp = (ref_buf[ff] as i32).abs();
            if rp > acc_ref_peak { acc_ref_peak = rp; }
            acc_n += 1;
        }
        if last_diag.elapsed() >= std::time::Duration::from_secs(1) && acc_n > 0 {
            last_diag = std::time::Instant::now();
            let r0 = (acc_mic0 / acc_n as f64).sqrt();
            let ra = (acc_clean / acc_n as f64).sqrt();
            let raw_rms = (acc_raw / acc_n as f64).sqrt();
            let rr = (acc_ref / acc_n as f64).sqrt();
            log::info!(
                "[wku-feed] mic0_rms={:.0} aec_raw_rms={:.0} aec_rms={:.0} ref_rms={:.0} ref_peak={} out_frames={}",
                r0,
                raw_rms,
                ra,
                rr,
                acc_ref_peak,
                total_out_frames
            );
            echo.log_periodic(r0, raw_rms);
            if rr > 200.0 && r0 > 200.0 && hist_mic.len() >= 16_000 {
                let (lag, corr, corr0) = estimate_echo_lag(&hist_mic, &hist_ref);
                log::info!(
                    "[aec-lag] best_lag_ms={:.1} corr={:.3} corr0={:.3}",
                    lag as f32 * 1000.0 / 16_000.0,
                    corr,
                    corr0
                );
            }
            acc_mic0 = 0.0;
            acc_clean = 0.0;
            acc_raw = 0.0;
            acc_ref = 0.0;
            acc_ref_peak = 0;
            acc_n = 0;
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

//! Shared playback reference for acoustic echo cancellation (AEC).
//!
//! The playback thread downmixes decoded audio to mono, resamples it to the
//! capture sample rate and pushes it into a bounded ring buffer. The capture
//! thread consumes exactly one capture period per AEC step. The ring buffer
//! naturally absorbs the ALSA playback buffer latency: samples pushed early
//! are consumed when they are actually played back.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use super::speex::Resampler;

/// 播放参考最近一次有明显能量的单调时间戳（毫秒）。
/// 连续对话 VAD 用它等待播放尾音和 ALSA 缓冲真正排空后再布防。
static REF_LAST_ACTIVE_MS: AtomicU64 = AtomicU64::new(0);
static MONO_START: OnceLock<Instant> = OnceLock::new();

fn mono_ms() -> u64 {
    MONO_START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis() as u64
}

/// 采集线程每帧调用：参考信号还有能量时刷新时间戳。
pub fn mark_ref_level(rms: f32) {
    if rms > 25.0 {
        REF_LAST_ACTIVE_MS.store(mono_ms(), Ordering::Relaxed);
    }
}

/// 参考信号（实际播放的扬声器信号，不是网络 TTS 停止消息）是否已经安静了 `quiet_ms`。
pub fn ref_quiet_for_ms(quiet_ms: u64) -> bool {
    mono_ms().saturating_sub(REF_LAST_ACTIVE_MS.load(Ordering::Relaxed)) >= quiet_ms
}

#[derive(Clone)]
pub struct EchoReference {
    inner: Arc<Mutex<RefState>>,
}

struct RefState {
    /// 当前播放段从绝对索引 base_index 开始的连续参考样本。
    samples: VecDeque<i16>,
    base_index: u64,
    /// 当前播放段已经追加的样本总数（绝对索引上界）。
    next_index: u64,
    rate: u32,
    max_len: usize,
    /// 捕获线程侧的时间基准：最近一次 read 结束时的墙钟与累计捕获样本数。
    last_wall: Option<Instant>,
    last_cap_pos: i64,
    /// 当前播放段样本 0 对应的捕获样本位置（小数）。每包都会用 ALSA delay 校准，
    /// 并做平滑，避免网络抖动/欠载造成参考时间线与实际播放漂移。
    run_cap_start: Option<f64>,
    /// 极少数尚未开始捕获就读到播放包的情况：待第一次 read 时换算。
    pending_due: Option<Instant>,
}

impl RefState {
    fn cap_pos_at(&self, when: Instant) -> Option<f64> {
        self.last_wall.map(|lw| {
            let delta = match when.checked_duration_since(lw) {
                Some(d) => d.as_secs_f64(),
                None => -lw.duration_since(when).as_secs_f64(),
            };
            self.last_cap_pos as f64 + delta * self.rate as f64
        })
    }
}

impl EchoReference {
    pub fn new(capture_sample_rate: u32) -> Self {
        let max_len = (capture_sample_rate as usize * 2).max(4800);
        Self {
            inner: Arc::new(Mutex::new(RefState {
                samples: VecDeque::with_capacity(max_len),
                base_index: 0,
                next_index: 0,
                rate: capture_sample_rate.max(1),
                max_len,
                last_wall: None,
                last_cap_pos: 0,
                run_cap_start: None,
                pending_due: None,
            })),
        }
    }

    /// 开始一条新的连续播放时间线：`due` 是样本 0 预计到达扬声器的墙钟时刻。
    /// 这里把 `due` 一次性换算到捕获样本计数轴上；之后捕获线程严格按自己的样本节拍
    /// 读取参考，完全不受捕获线程唤醒抖动影响，播放线程也按样本序号无缝追加。
    pub fn start_run(&self, due: Instant, mono: &[i16]) {
        if mono.is_empty() {
            return;
        }
        let mut buf = match self.inner.lock() {
            Ok(b) => b,
            Err(_) => return,
        };
        buf.samples.clear();
        buf.base_index = 0;
        buf.next_index = 0;
        buf.run_cap_start = buf.cap_pos_at(due);
        if buf.run_cap_start.is_none() {
            buf.pending_due = Some(due);
        } else {
            buf.pending_due = None;
        }
        append_samples(&mut buf, mono);
    }

    /// 向当前连续播放段追加参考样本。
    ///
    /// 同一次连续播放内**不再用每包墙钟反复校准时间线**：ALSA `pcm.delay()`
    /// 本身有 1~3ms 抖动，之前按包做 EMA 重锚会把参考波形不断重采样/跳变，
    /// 导致 AEC 自适应滤波器无法稳定收敛（实测麦克风/参考互相关延迟在
    /// 12.75ms / 15.0ms 之间频繁跳变）。这里只做一次锚定，之后严格按样本
    /// 计数推进；只有当检测到明显偏移（欠载、重新缓冲等 >6ms 的真实不连续）
    /// 才丢弃旧参考并重新锚定到新的播放起点。
    pub fn append_at(&self, due: Instant, mono: &[i16]) {
        const REANCHOR_THRESHOLD_SAMPLES: f64 = 96.0; // 6ms @16k
        if mono.is_empty() {
            return;
        }
        let mut buf = match self.inner.lock() {
            Ok(b) => b,
            Err(_) => return,
        };
        if let Some(cap_due) = buf.cap_pos_at(due) {
            let stream_offset = buf.next_index as f64;
            let target = cap_due - stream_offset;
            match buf.run_cap_start {
                Some(current) if (target - current).abs() <= REANCHOR_THRESHOLD_SAMPLES => {
                    // 正常的小抖动直接忽略，保持参考时间线连续。
                }
                Some(current) => {
                    log::info!(
                        "[echo-ref] 参考时间线检测到不连续，重新锚定: diff={:.1}ms",
                        (target - current) * 1000.0 / buf.rate as f64
                    );
                    buf.samples.clear();
                    buf.base_index = buf.next_index;
                    buf.run_cap_start = Some(target);
                }
                None => {
                    buf.run_cap_start = Some(target);
                }
            }
        }
        append_samples(&mut buf, mono);
    }

    /// 丢弃当前参考段（打断/清空播放时调用）。
    pub fn reset(&self) {
        if let Ok(mut buf) = self.inner.lock() {
            buf.samples.clear();
            buf.base_index = 0;
            buf.next_index = 0;
            buf.run_cap_start = None;
            buf.pending_due = None;
        }
    }

    /// 捕获线程每读满一个周期调用一次，`cap_pos_start` 是本周期的起始捕获样本序号。
    /// 返回的 512 个样本严格按捕获节拍从连续参考流中取出，不依赖墙钟。
    pub fn read(&self, cap_pos_start: u64, out: &mut [i16]) {
        let mut buf = match self.inner.lock() {
            Ok(b) => b,
            Err(_) => {
                out.fill(0);
                return;
            }
        };
        let now = Instant::now();
        if let Some(due) = buf.pending_due.take() {
            let delta = match due.checked_duration_since(now) {
                Some(d) => d.as_secs_f64(),
                None => -now.duration_since(due).as_secs_f64(),
            };
            buf.run_cap_start = Some(cap_pos_start as f64 + delta * buf.rate as f64);
        }
        out.fill(0);
        if let Some(run_start) = buf.run_cap_start {
            let last_idx = buf.next_index as f64 - 1.0;
            for (i, slot) in out.iter_mut().enumerate() {
                let run_idx = cap_pos_start as f64 + i as f64 - run_start;
                if run_idx < buf.base_index as f64 || run_idx > last_idx {
                    continue;
                }
                let idx0 = run_idx.floor();
                let frac = (run_idx - idx0) as f32;
                let mut v = 0.0f32;
                let u0 = idx0 as u64;
                if let Some(&s0) = buf.samples.get((u0 - buf.base_index) as usize) {
                    if frac > 0.001 {
                        if let Some(&s1) = buf.samples.get((u0 + 1 - buf.base_index) as usize) {
                            v = s0 as f32 * (1.0 - frac) + s1 as f32 * frac;
                        } else {
                            v = s0 as f32;
                        }
                    } else {
                        v = s0 as f32;
                    }
                }
                *slot = v.round().clamp(-32768.0, 32767.0) as i16;
            }
        }
        buf.last_wall = Some(now);
        buf.last_cap_pos = cap_pos_start as i64 + out.len() as i64;
    }
}

fn append_samples(buf: &mut RefState, mono: &[i16]) {
    buf.samples.extend(mono.iter().copied());
    buf.next_index += mono.len() as u64;
    while buf.samples.len() > buf.max_len {
        buf.samples.pop_front();
        buf.base_index += 1;
    }
}

/// Playback-side helper: downmix + resample decoded playback PCM into the
/// shared [`EchoReference`] buffer.
pub struct ReferenceTap {
    echo_ref: EchoReference,
    resampler: Resampler,
    input_rate: u32,
    output_rate: u32,
    playback_rate: u32,
    mono: Vec<i16>,
    resampled: Vec<i16>,
    run_end: Option<Instant>,
}

impl ReferenceTap {
    pub fn new(
        echo_ref: EchoReference,
        playback_rate: u32,
        capture_rate: u32,
    ) -> anyhow::Result<Self> {
        let resampler = Resampler::new(1, playback_rate, capture_rate)?;
        Ok(Self {
            echo_ref,
            resampler,
            input_rate: playback_rate.max(1),
            output_rate: capture_rate.max(1),
            playback_rate: playback_rate.max(1),
            mono: Vec::new(),
            resampled: Vec::new(),
            run_end: None,
        })
    }

    pub fn reset(&mut self) {
        self.echo_ref.reset();
        self.run_end = None;
    }

    /// Downmix interleaved playback PCM to mono, resample to capture rate and
    /// schedule it for the estimated actual speaker playback time.
    /// `delay_frames` is the ALSA playback delay minus the current packet's
    /// frames (frames still queued before this packet starts playing).
    pub fn push_interleaved(&mut self, pcm: &[i16], channels: u32, delay_frames: usize) {
        if pcm.is_empty() {
            return;
        }
        let ch = channels.max(1) as usize;
        let frames = pcm.len() / ch;
        if frames == 0 {
            return;
        }
        self.mono.clear();
        if ch == 1 {
            self.mono.extend_from_slice(&pcm[..frames]);
        } else {
            self.mono.reserve(frames);
            for i in 0..frames {
                let mut sum: i32 = 0;
                for c in 0..ch {
                    sum += pcm[i * ch + c] as i32;
                }
                self.mono.push((sum / ch as i32) as i16);
            }
        }

        let expected = ((frames as f64 * self.output_rate as f64 / self.input_rate as f64)
            .ceil() as usize)
            .max(1)
            + 64;
        if self.resampled.len() < expected {
            self.resampled.resize(expected, 0);
        }
        match self
            .resampler
            .process_int(0, &self.mono, &mut self.resampled[..expected])
        {
            Ok((_consumed, produced)) => {
                let n = produced as usize;
                if n > 0 {
                    let delay_secs = delay_frames as f64 / self.playback_rate as f64;
                    let now = Instant::now();
                    let due = now + std::time::Duration::from_secs_f64(delay_secs);
                    let dur = std::time::Duration::from_secs_f64(n as f64 / self.output_rate as f64);
                    let same_run = match self.run_end {
                        Some(end) => {
                            if now <= end + std::time::Duration::from_millis(80) {
                                Some(end)
                            } else {
                                None
                            }
                        }
                        None => None,
                    };
                    if let Some(end) = same_run {
                        self.echo_ref.append_at(due, &self.resampled[..n]);
                        self.run_end = Some(end + dur);
                    } else {
                        self.echo_ref.start_run(due, &self.resampled[..n]);
                        self.run_end = Some(due + dur);
                    }
                }
            }
            Err(e) => log::warn!("Echo reference resample failed: {}", e),
        }
    }
}

//! Shared playback reference for acoustic echo cancellation (AEC).
//!
//! The playback thread downmixes decoded audio to mono, resamples it to the
//! capture sample rate and pushes it into a bounded ring buffer. The capture
//! thread consumes exactly one capture period per AEC step. The ring buffer
//! naturally absorbs the ALSA playback buffer latency: samples pushed early
//! are consumed when they are actually played back.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::speex::Resampler;

#[derive(Clone)]
pub struct EchoReference {
    inner: Arc<Mutex<RefState>>,
}

struct RefState {
    /// 当前播放段从绝对索引 base_index 开始的连续参考样本。
    samples: VecDeque<i16>,
    base_index: u64,
    /// 当前播放段第一个样本预计真正到达扬声器的时刻。
    start: Option<Instant>,
    /// 当前播放段已经追加的样本总数（绝对索引上界）。
    next_index: u64,
    rate: u32,
    max_len: usize,
}

impl EchoReference {
    pub fn new(capture_sample_rate: u32) -> Self {
        let max_len = (capture_sample_rate as usize * 2).max(4800);
        Self {
            inner: Arc::new(Mutex::new(RefState {
                samples: VecDeque::with_capacity(max_len),
                base_index: 0,
                start: None,
                next_index: 0,
                rate: capture_sample_rate.max(1),
                max_len,
            })),
        }
    }

    /// 开始一条新的连续播放时间线，第一个样本在 `due` 时刻到达扬声器。
    /// 后续同一段连续播放的包一律按样本序号紧接追加，不再逐个包用墙钟/ALSA delay 调度，
    /// 避免 pcm.delay() 抖动导致参考时间轴出现毫秒级漂移或插零。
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
        buf.start = Some(due);
        append_samples(&mut buf, mono);
    }

    /// 向当前连续播放段追加参考样本。
    pub fn append(&self, mono: &[i16]) {
        if mono.is_empty() {
            return;
        }
        let mut buf = match self.inner.lock() {
            Ok(b) => b,
            Err(_) => return,
        };
        if buf.start.is_none() {
            let now = Instant::now();
            buf.start = Some(now);
        }
        append_samples(&mut buf, mono);
    }

    /// 丢弃当前参考段（打断/清空播放时调用）。
    pub fn reset(&self) {
        if let Ok(mut buf) = self.inner.lock() {
            buf.samples.clear();
            buf.base_index = 0;
            buf.next_index = 0;
            buf.start = None;
        }
    }

    /// 根据墙钟计算当前应当到达扬声器的参考样本，填充 `out`；超出范围补零。
    pub fn read(&self, out: &mut [i16]) {
        let buf = match self.inner.lock() {
            Ok(b) => b,
            Err(_) => {
                out.fill(0);
                return;
            }
        };
        let Some(start) = buf.start else {
            out.fill(0);
            return;
        };
        out.fill(0);
        let now = Instant::now();
        if now < start {
            return;
        }
        let elapsed_samples =
            (now.saturating_duration_since(start).as_secs_f64() * buf.rate as f64) as i64;
        for (i, slot) in out.iter_mut().enumerate() {
            let abs = elapsed_samples + i as i64;
            if abs < 0 || abs >= buf.next_index as i64 {
                continue;
            }
            let abs_u = abs as u64;
            if abs_u < buf.base_index {
                continue;
            }
            let off = (abs_u - buf.base_index) as usize;
            if let Some(&v) = buf.samples.get(off) {
                *slot = v;
            }
        }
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
                        self.echo_ref.append(&self.resampled[..n]);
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

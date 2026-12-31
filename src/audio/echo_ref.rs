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
    inner: Arc<Mutex<RefBuffer>>,
}

struct ScheduledChunk {
    due: Instant,
    samples: Vec<i16>,
}

struct RefBuffer {
    /// 已到出声时刻、等待捕获线程按 16k 节拍取走的参考样本。
    samples: VecDeque<i16>,
    /// 已写入 ALSA、但还没真正播出的参考样本（按预计出声时间排序）。
    pending: VecDeque<ScheduledChunk>,
    max_len: usize,
}

impl EchoReference {
    pub fn new(capture_sample_rate: u32) -> Self {
        // At most ~2 seconds of reference audio.
        let max_len = (capture_sample_rate as usize * 2).max(4800);
        Self {
            inner: Arc::new(Mutex::new(RefBuffer {
                samples: VecDeque::with_capacity(max_len),
                pending: VecDeque::new(),
                max_len,
            })),
        }
    }

    /// Schedule mono reference samples (already at capture sample rate) to be
    /// consumed when they are actually expected at the speaker.
    pub fn schedule_mono(&self, due: Instant, mono: &[i16]) {
        if mono.is_empty() {
            return;
        }
        let mut buf = match self.inner.lock() {
            Ok(b) => b,
            Err(_) => return,
        };
        let mut samples = mono.to_vec();
        if samples.len() > buf.max_len {
            let start = samples.len() - buf.max_len;
            samples.drain(..start);
        }
        buf.pending.push_back(ScheduledChunk { due, samples });
        // Bound total queued reference (ready + pending) to ~2 seconds.
        let mut total: usize = buf.samples.len() + buf.pending.iter().map(|c| c.samples.len()).sum::<usize>();
        let max_len = buf.max_len;
        while total > max_len {
            if !buf.samples.is_empty() {
                let drop_n = (total - max_len).min(buf.samples.len());
                buf.samples.drain(..drop_n);
                total -= drop_n;
            } else if let Some(front) = buf.pending.front_mut() {
                let drop_n = (total - max_len).min(front.samples.len());
                front.samples.drain(..drop_n);
                total -= drop_n;
                if front.samples.is_empty() {
                    buf.pending.pop_front();
                }
            } else {
                break;
            }
        }
    }

    /// Push mono reference samples immediately (legacy/fallback path).
    pub fn push_mono(&self, mono: &[i16]) {
        self.schedule_mono(Instant::now(), mono);
    }

    /// Fill `out` with reference samples whose estimated playback time has
    /// arrived; pad with silence if the queue is empty.
    pub fn read(&self, out: &mut [i16]) {
        let mut buf = match self.inner.lock() {
            Ok(b) => b,
            Err(_) => {
                out.fill(0);
                return;
            }
        };
        let now = Instant::now();
        loop {
            let ready = match buf.pending.front() {
                Some(front) if front.due <= now => true,
                _ => false,
            };
            if !ready {
                break;
            }
            let chunk = buf.pending.pop_front().unwrap();
            let room = buf.max_len.saturating_sub(buf.samples.len());
            if room > 0 {
                let keep = chunk.samples.len().min(room);
                let start = chunk.samples.len() - keep;
                buf.samples.extend(chunk.samples[start..].iter().copied());
            }
        }
        let take = out.len().min(buf.samples.len());
        for slot in out.iter_mut().take(take) {
            *slot = buf.samples.pop_front().unwrap_or(0);
        }
        for slot in out.iter_mut().skip(take) {
            *slot = 0;
        }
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
        })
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
                    let due = Instant::now() + std::time::Duration::from_secs_f64(delay_secs);
                    self.echo_ref.schedule_mono(due, &self.resampled[..n]);
                }
            }
            Err(e) => log::warn!("Echo reference resample failed: {}", e),
        }
    }
}

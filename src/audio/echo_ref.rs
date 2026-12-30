//! Shared playback reference for acoustic echo cancellation (AEC).
//!
//! The playback thread downmixes decoded audio to mono, resamples it to the
//! capture sample rate and pushes it into a bounded ring buffer. The capture
//! thread consumes exactly one capture period per AEC step. The ring buffer
//! naturally absorbs the ALSA playback buffer latency: samples pushed early
//! are consumed when they are actually played back.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::speex::Resampler;

#[derive(Clone)]
pub struct EchoReference {
    inner: Arc<Mutex<RefBuffer>>,
}

struct RefBuffer {
    samples: VecDeque<i16>,
    max_len: usize,
}

impl EchoReference {
    pub fn new(capture_sample_rate: u32) -> Self {
        // At most ~2 seconds of reference audio.
        let max_len = (capture_sample_rate as usize * 2).max(4800);
        Self {
            inner: Arc::new(Mutex::new(RefBuffer {
                samples: VecDeque::with_capacity(max_len),
                max_len,
            })),
        }
    }

    /// Push mono reference samples (already at capture sample rate).
    pub fn push_mono(&self, mono: &[i16]) {
        if mono.is_empty() {
            return;
        }
        let mut buf = match self.inner.lock() {
            Ok(b) => b,
            Err(_) => return,
        };
        if mono.len() >= buf.max_len {
            buf.samples.clear();
            let start = mono.len() - buf.max_len;
            buf.samples.extend(mono[start..].iter().copied());
            return;
        }
        while buf.samples.len() + mono.len() > buf.max_len {
            buf.samples.pop_front();
        }
        buf.samples.extend(mono.iter().copied());
    }

    /// Fill `out` with the next reference samples; pad with silence if empty.
    pub fn read(&self, out: &mut [i16]) {
        let mut buf = match self.inner.lock() {
            Ok(b) => b,
            Err(_) => {
                out.fill(0);
                return;
            }
        };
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
            mono: Vec::new(),
            resampled: Vec::new(),
        })
    }

    /// Downmix interleaved playback PCM to mono, resample to capture rate and
    /// append to the shared reference ring buffer.
    pub fn push_interleaved(&mut self, pcm: &[i16], channels: u32) {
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
                    self.echo_ref.push_mono(&self.resampled[..n]);
                }
            }
            Err(e) => log::warn!("Echo reference resample failed: {}", e),
        }
    }
}

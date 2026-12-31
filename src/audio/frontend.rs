//! Dual-microphone capture front-end for Tmall Genie MT8516.
//!
//! Mirrors the original smartbox audio signal chain:
//!   dual-mic delay-and-sum beamforming -> Speex AEC -> Speex NS/AGC
//!
//! The original firmware uses a dual-mic array (`DMIC_Capture`, 2 channels)
//! together with WPE dereverberation, adaptive beamforming and a Speex-based
//! echo canceller (`aecCfg` / `beamformingCfg` / `wpe_*` in libaiengine).
//! On the resource-constrained MT8516 we implement the core pieces that give
//! the largest speech-recognition gain with bounded CPU cost:
//!   * adaptive delay alignment + delay-and-sum beamforming across the two mics
//!   * acoustic echo cancellation using the decoder playback as far-end reference
//!   * residual noise suppression + AGC via SpeexDSP
//!
//! This avoids the old behaviour of running independent denoisers per channel
//! and then averaging the two channels, which both lowered SNR and introduced
//! comb filtering when the mics had a phase/time offset.

use anyhow::Result;

use super::echo_ref::EchoReference;
use super::speex::{EchoCanceller, Preprocessor};

/// Maximum inter-microphone delay searched by the beamformer.
/// Mic spacing on the C1 is only a few centimetres (< 1 ms acoustic delay).
struct DualMicBeamformer {
    enabled: bool,
    max_lag: usize,
    lag: i32,
    hist0: Vec<i16>,
    hist1: Vec<i16>,
}

impl DualMicBeamformer {
    fn new(sample_rate: u32, enabled: bool) -> Self {
        // ±1.5 ms search window, clamped to a small fixed range.
        let max_lag = ((sample_rate as f32 * 0.0015) as usize).clamp(8, 48);
        Self {
            enabled,
            max_lag,
            lag: 0,
            hist0: vec![0i16; max_lag],
            hist1: vec![0i16; max_lag],
        }
    }

    fn update_history(hist: &mut Vec<i16>, src: &[i16], max_lag: usize) {
        let n = src.len();
        let take = n.min(max_lag);
        if take == 0 {
            return;
        }
        if hist.len() != max_lag {
            hist.resize(max_lag, 0);
        }
        if take == max_lag {
            hist.copy_from_slice(&src[n - take..]);
        } else {
            hist.drain(..take);
            hist.extend_from_slice(&src[n - take..]);
        }
    }

    /// Estimate inter-mic delay and produce one mono beamformed frame.
    fn process(&mut self, ch0: &[i16], ch1: &[i16], out: &mut [i16]) {
        let n = out.len().min(ch0.len()).min(ch1.len());
        if n == 0 {
            return;
        }
        if !self.enabled {
            out[..n].copy_from_slice(&ch0[..n]);
            return;
        }

        let max_lag = self.max_lag;
        if n >= max_lag * 2 {
            let mut energy = 0f64;
            for &x in &ch0[..n] {
                let xf = x as f64;
                energy += xf * xf;
            }
            let rms = (energy / n as f64).sqrt();

            // Only update delay estimate on frames with enough speech energy.
            if rms > 80.0 {
                let mut best_lag = self.lag;
                let mut best_corr = -2.0f64;
                for lag in -(max_lag as i32)..=(max_lag as i32) {
                    let start = if lag < 0 { (-lag) as usize } else { 0 };
                    let end = if lag > 0 {
                        n.saturating_sub(lag as usize)
                    } else {
                        n
                    };
                    if end <= start + 16 {
                        continue;
                    }
                    let mut dot = 0f64;
                    let mut e0 = 0f64;
                    let mut e1 = 0f64;
                    for i in start..end {
                        let j = (i as i32 + lag) as usize;
                        let x = ch0[i] as f64;
                        let y = ch1[j] as f64;
                        dot += x * y;
                        e0 += x * x;
                        e1 += y * y;
                    }
                    if e0 <= 1.0 || e1 <= 1.0 {
                        continue;
                    }
                    let corr = dot / (e0.sqrt() * e1.sqrt());
                    if corr > best_corr {
                        best_corr = corr;
                        best_lag = lag;
                    }
                }
                if best_corr >= 0.25 {
                    self.lag = best_lag;
                }
            }
        }

        let lag = self.lag.clamp(-(max_lag as i32), max_lag as i32);
        if lag > 0 {
            let d = lag as usize;
            for i in 0..n {
                let x0 = if i >= d {
                    ch0[i - d]
                } else {
                    self.hist0[max_lag + i - d]
                };
                out[i] = ((x0 as i32 + ch1[i] as i32) / 2) as i16;
            }
        } else if lag < 0 {
            let d = (-lag) as usize;
            for i in 0..n {
                let x1 = if i >= d {
                    ch1[i - d]
                } else {
                    self.hist1[max_lag + i - d]
                };
                out[i] = ((ch0[i] as i32 + x1 as i32) / 2) as i16;
            }
        } else {
            for i in 0..n {
                out[i] = ((ch0[i] as i32 + ch1[i] as i32) / 2) as i16;
            }
        }

        Self::update_history(&mut self.hist0, &ch0[..n], max_lag);
        Self::update_history(&mut self.hist1, &ch1[..n], max_lag);
    }
}

/// Complete capture front-end: beamforming + AEC + NS/AGC.
pub struct AudioFrontEnd {
    beamformer: DualMicBeamformer,
    echo: Option<EchoCanceller>,
    preprocessor: Preprocessor,
    echo_ref: EchoReference,
    channels: u32,
    frame_size: usize,
    mono: Vec<i16>,
    reference: Vec<i16>,
    echo_out: Vec<i16>,
    cap_pos: u64,
}

impl AudioFrontEnd {
    pub fn new(
        frame_size: usize,
        sample_rate: u32,
        channels: u32,
        echo_ref: EchoReference,
    ) -> Result<Self> {
        let echo = match EchoCanceller::new(frame_size, sample_rate, 160) {
            Ok(e) => Some(e),
            Err(e) => {
                log::warn!("Speex AEC init failed, continuing without AEC: {}", e);
                None
            }
        };

        let mut preprocessor = Preprocessor::new(frame_size, sample_rate)?;
        preprocessor.set_denoise(true);
        preprocessor.set_noise_suppress(-25);
        preprocessor.set_agc(true);
        preprocessor.set_agc_level(24000.0);

        Ok(Self {
            beamformer: DualMicBeamformer::new(sample_rate, channels >= 2),
            echo,
            preprocessor,
            echo_ref,
            channels,
            frame_size,
            mono: vec![0i16; frame_size],
            reference: vec![0i16; frame_size],
            echo_out: vec![0i16; frame_size],
            cap_pos: 0,
        })
    }

    /// Process one capture period. `channel_buffers[c][0..frames]` contains
    /// per-channel samples; `out` receives mono, AEC/NS/AGC-processed samples.
    pub fn process(&mut self, channel_buffers: &[Vec<i16>], frames: usize, out: &mut Vec<i16>) {
        out.clear();
        if frames == 0 || channel_buffers.is_empty() {
            return;
        }
        let n = frames.min(self.frame_size).min(channel_buffers[0].len());
        if n == 0 {
            return;
        }

        let ch0 = &channel_buffers[0][..n];
        let ch1 = if self.channels >= 2 && channel_buffers.len() >= 2 {
            &channel_buffers[1][..n]
        } else {
            ch0
        };
        self.beamformer.process(ch0, ch1, &mut self.mono[..n]);
        if n < self.frame_size {
            self.mono[n..].fill(0);
        }

        self.echo_ref
            .read(self.cap_pos, &mut self.reference[..self.frame_size]);
        self.cap_pos = self.cap_pos.wrapping_add(self.frame_size as u64);
        if self.echo.is_some() {
            if let Some(echo) = self.echo.as_mut() {
                echo.process(&self.mono, &self.reference, &mut self.echo_out);
            }
        }

        let processed: &mut [i16] = if self.echo.is_some() {
            &mut self.echo_out[..self.frame_size]
        } else {
            &mut self.mono[..self.frame_size]
        };
        self.preprocessor.process(processed);
        out.extend_from_slice(&processed[..n]);
    }

    pub fn reset_echo(&mut self) {
        if let Some(echo) = self.echo.as_mut() {
            echo.reset();
        }
    }
}

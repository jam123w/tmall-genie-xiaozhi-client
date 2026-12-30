use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;
use anyhow::Result;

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

use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;
use anyhow::Result;

use super::alsa_device;
use super::audio_system::AudioConfig;
use super::echo_ref::EchoReference;
use super::frontend::AudioFrontEnd;
use super::opus_codec::OpusEncoder;

pub fn record_thread(
    config: &AudioConfig,
    opus_tx: mpsc::Sender<Vec<u8>>,
    running: &AtomicBool,
    echo_ref: EchoReference,
) -> Result<()> {
    // 1. Open ALSA capture device
    let (pcm, params) =
        alsa_device::open_capture(&config.capture_device, config.sample_rate, config.channels)?;

    let actual_rate = params.sample_rate;
    let actual_channels = params.channels.max(1);
    let period_size = params.period_size.max(1);

    // 2. Initialize dual-mic front-end (beamforming + AEC + NS/AGC)
    let mut frontend =
        AudioFrontEnd::new(period_size, actual_rate, actual_channels, echo_ref)?;

    // 3. Initialize Opus encoder. The front-end already produces mono PCM, so
    //    input_channels=1 regardless of the ALSA capture channel count.
    let mut encoder = OpusEncoder::new(
        actual_rate,
        1,
        config.encode_frame_duration_ms,
        config.opus_sample_rate,
        config.opus_channels,
        config.opus_bitrate,
    )?;

    let input_frame_samples = encoder.input_frame_samples();

    // Accumulation buffer for processed mono PCM samples (i16)
    let mut accum_buf: Vec<i16> = Vec::with_capacity(input_frame_samples * 2);

    // Per-channel buffers for splitting interleaved ALSA data
    let mut channel_buffers: Vec<Vec<i16>> =
        (0..actual_channels as usize).map(|_| vec![0i16; period_size]).collect();

    // ALSA read buffer (interleaved i16, one period)
    let mut read_buf = vec![0i16; period_size * actual_channels as usize];
    let mut mono_frame: Vec<i16> = Vec::with_capacity(period_size);

    let io = pcm.io_i16()?;

    log::info!(
        "Recording started: rate={}, ch={}, period={}, opus_frame_samples={}, frontend=2mic-beamform+aec+ns+agc",
        actual_rate,
        actual_channels,
        period_size,
        input_frame_samples,
    );

    while running.load(Ordering::Relaxed) {
        // Read one period from ALSA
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

                // Dual-mic beamforming → AEC → NS/AGC → mono PCM
                frontend.process(&channel_buffers, frames, &mut mono_frame);

                // Accumulate processed PCM samples
                accum_buf.extend_from_slice(&mono_frame);

                // Encode complete frames
                while accum_buf.len() >= input_frame_samples {
                    let frame = &accum_buf[..input_frame_samples];
                    match encoder.encode(frame) {
                        Ok(opus_data) => {
                            if !opus_data.is_empty() {
                                if opus_tx.blocking_send(opus_data).is_err() {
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
                    // Remove the consumed frame from the accumulation buffer
                    accum_buf.drain(..input_frame_samples);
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

//! The main AudioSystem that manages recording and playback threads.
//!
//! Uses std::thread (NOT tokio tasks) for real-time audio I/O to avoid
//! contention with async network tasks.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use tokio::sync::mpsc;

use anyhow::Result;

use super::echo_ref::EchoReference;
use super::play::play_thread;
use super::record::{record_thread, record_thread_wku};
use crate::wakeword::WakeWordConfig;
use super::{AudioCaptureEvent, PlayPacket};

/// Audio system configuration.
#[derive(Debug, Clone)]
pub struct AudioConfig {
    /// ALSA capture device name (e.g. "default", "plughw:0,0")
    pub capture_device: String,
    /// ALSA playback device name
    pub playback_device: String,
    /// Desired ALSA sample rate for capture (may be negotiated by hardware)
    pub sample_rate: u32,
    /// Desired ALSA channel count for capture
    pub channels: u32,
    /// Opus codec sample rate for uplink (hello sample rate, typically 16000)
    pub opus_sample_rate: u32,
    /// Opus sample rate used for playback decode (server TTS / local prompt, typically 24000)
    pub playback_opus_sample_rate: u32,
    /// Opus codec channel count (typically 1 for mono)
    pub opus_channels: u32,
    /// Opus bitrate in bits/s (e.g. 64000)
    pub opus_bitrate: i32,
    /// Frame duration for Opus encoding in ms (e.g. 60)
    pub encode_frame_duration_ms: u32,
    /// 网络下发流的编码格式: "opus", "mp3", "pcm"
    pub stream_format: String,
    /// Desired ALSA playback sample rate
    pub playback_sample_rate: u32,
    /// Desired ALSA playback channel count
    pub playback_channels: u32,
    /// Desired ALSA playback period size (0 = let ALSA decide)
    pub playback_period_size: usize,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            capture_device: "default".to_string(),
            playback_device: "default".to_string(),
            sample_rate: 24000,
            channels: 2,
            opus_sample_rate: 24000,
            playback_opus_sample_rate: 24000,
            opus_channels: 1,
            opus_bitrate: 64000,
            encode_frame_duration_ms: 60,
            stream_format: "opus".to_string(),
            playback_sample_rate: 48000,
            playback_channels: 2,
            playback_period_size: 1024,
        }
    }
}

/// The audio system manages recording and playback in dedicated OS threads.
///
/// - Recording thread: ALSA capture → dual-mic beamforming → Speex AEC/NS/AGC → Opus encode → `opus_tx`
/// - Playback thread: `opus_rx` → Opus decode → ALSA playback (also feeds the AEC reference buffer)
pub struct AudioSystem {
    running: Arc<AtomicBool>,
    record_handle: Option<JoinHandle<()>>,
    play_handle: Option<JoinHandle<()>>,
}

impl AudioSystem {
    /// Start the audio system.
    ///
    /// * `config`  - Audio configuration
    /// * `opus_tx` - Sender for encoded Opus packets from recording
    /// * `opus_rx` - Receiver for Opus packets to decode and play
    pub fn start(
        mut config: AudioConfig,
        cap_tx: mpsc::Sender<AudioCaptureEvent>,
        opus_rx: mpsc::Receiver<PlayPacket>,
        play_epoch: Arc<AtomicU64>,
        playback_end_ms: Arc<AtomicU64>,
        wakeword: WakeWordConfig,
    ) -> Result<Self> {
        let running = Arc::new(AtomicBool::new(true));
        // 原厂 wku 输入固定 16k，播放侧回灌的 AEC 参考也必须重采样到 16k；
        // 旧回退前端仍按 config.sample_rate（hello 采样率 24k）。
        if wakeword.enabled {
            config.sample_rate = 16_000;
        }
        let echo_ref = EchoReference::new(config.sample_rate);

        log::info!(
            "AudioSystem starting — capture: \"{}\", playback: \"{}\", rate: {}Hz, ch: {}, opus: {}Hz/{}ch, wake_engine={}",
            config.capture_device,
            config.playback_device,
            config.sample_rate,
            config.channels,
            config.opus_sample_rate,
            config.opus_channels,
            if wakeword.enabled {
                format!("wku({})", wakeword.wku_capture_device)
            } else {
                "legacy-vad".to_string()
            },
        );

        let record_handle = {
            let running = running.clone();
            let config = config.clone();
            let record_ref = echo_ref.clone();
            let wakeword = wakeword.clone();
            thread::Builder::new()
                .name("audio-record".into())
                .spawn(move || {
                    let result = if wakeword.enabled {
                        record_thread_wku(&config, &wakeword, cap_tx, &running, record_ref)
                    } else {
                        record_thread(&config, cap_tx, &running, record_ref)
                    };
                    if let Err(e) = result {
                        log::error!("Recording thread error: {}", e);
                    }
                })?
        };

        let play_handle = {
            let running = running.clone();
            let config = config.clone();
            let play_ref = echo_ref.clone();
            let play_epoch = play_epoch.clone();
            let playback_end_ms = playback_end_ms.clone();
            thread::Builder::new()
                .name("audio-play".into())
                .spawn(move || {
                    // Small delay to let capture device initialize first
                    thread::sleep(std::time::Duration::from_secs(1));
                    if let Err(e) =
                        play_thread(&config, opus_rx, &running, play_ref, play_epoch, playback_end_ms)
                    {
                        log::error!("Playback thread error: {}", e);
                    }
                })?
        };

        Ok(Self {
            running,
            record_handle: Some(record_handle),
            play_handle: Some(play_handle),
        })
    }

    /// Signal threads to stop and wait for them to finish.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(h) = self.record_handle.take() {
            let _ = h.join();
        }
        // Playback thread will exit when the channel sender is dropped.
        // We detach it here to avoid blocking.
        self.play_handle.take();
    }
}

impl Drop for AudioSystem {
    fn drop(&mut self) {
        self.stop();
    }
}

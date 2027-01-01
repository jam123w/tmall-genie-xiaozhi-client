//! audio - Audio capture, playback, and codec library
//!
//! Replaces the external C++ sound_app process with an integrated Rust library.
//! Uses ALSA for audio I/O, Opus for encoding/decoding, and SpeexDSP
//! for noise suppression, AGC, and resampling.

mod aec;
mod alsa_device;
mod audio_system;
pub(crate) mod echo_ref;
mod echo_supp;
mod factory_aec;
mod frontend;
mod opus_codec;
mod play;
mod record;
mod speex;
pub mod stream_decoder;

pub use audio_system::{AudioConfig, AudioSystem};
pub use opus_codec::OpusEncoder;

/// Packet sent to the playback thread. `epoch` allows interrupting/flushing
/// queued TTS audio immediately without waiting for the queue to drain.
#[derive(Debug, Clone)]
pub enum PlayPayload {
    /// Opus packet (cloud TTS or local prompt tone).
    Opus(Vec<u8>),
    /// Decoded interleaved PCM (local URL/music playback).
    Pcm {
        samples: Vec<i16>,
        sample_rate: u32,
        channels: u16,
    },
}

#[derive(Debug, Clone)]
pub struct PlayPacket {
    pub epoch: u64,
    pub payload: PlayPayload,
}

/// Events emitted by the capture thread.
/// Keeping Audio and VAD events on the same channel preserves their order
/// (SpeechStart always arrives before the first Opus packet of that utterance).
#[derive(Debug, Clone)]
pub enum AudioCaptureEvent {
    Audio(Vec<u8>),
    SpeechStart,
    SpeechEnd,
}

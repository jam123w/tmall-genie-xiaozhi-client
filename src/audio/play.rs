use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use anyhow::Result;

use super::alsa_device;
use super::audio_system::AudioConfig;
use super::echo_ref::{EchoReference, ReferenceTap};
use super::opus_codec::OpusDecoder;
use super::stream_decoder::StreamDecoder;
use super::PlayPacket;

/// 全局播放数字余量：播放链路（功放 +4dB、tas5751 75）下麦克风 ADC 已出现
/// 削波，削波产生的非线性失真无法被线性 AEC 消除。这里对全部播放内容统一
/// 乘 0.5（-6dB），写入 ALSA 的 PCM 与送 AEC 的参考同步衰减，不按提示音做
/// 门控或压低，只保证扬声器/麦克风链路工作在线性区。
const PLAYBACK_HEADROOM_GAIN: f32 = 0.5;

/// Factory function: create a decoder based on the configured playback format.
fn create_decoder(
    config: &AudioConfig,
    alsa_rate: u32,
    alsa_channels: u32,
) -> Result<Box<dyn StreamDecoder>> {
    match config.stream_format.as_str() {
        "opus" => {
            let decoder = OpusDecoder::new(
                config.opus_sample_rate,
                config.opus_channels,
                alsa_rate,
                alsa_channels,
            )?;
            Ok(Box::new(decoder))
        }
        other => anyhow::bail!("Unsupported stream format: {}", other),
    }
}

pub fn play_thread(
    config: &AudioConfig,
    mut opus_rx: mpsc::Receiver<PlayPacket>,
    running: &AtomicBool,
    echo_ref: EchoReference,
    play_epoch: Arc<AtomicU64>,
) -> Result<()> {
    // 1. Open ALSA playback device with configurable sample rate, channels, and period size
    let period_size_opt = if config.playback_period_size > 0 {
        Some(config.playback_period_size)
    } else {
        None
    };
    let (pcm, params) = alsa_device::open_playback(
        &config.playback_device,
        config.playback_sample_rate,
        config.playback_channels,
        period_size_opt,
    )?;

    let actual_rate = params.sample_rate;
    let actual_channels = params.channels;
    let _period_size = params.period_size;

    // 2. Initialize decoder via factory pattern
    let mut decoder = create_decoder(config, actual_rate, actual_channels)?;

    // 3. Tap decoded playback as far-end reference for capture-side AEC
    let mut reference_tap = ReferenceTap::new(echo_ref, actual_rate, config.sample_rate)?;

    let io = pcm.io_i16()?;

    log::info!(
        "Playback started: stream_format={}, rate={}, ch={}, period={}",
        config.stream_format,
        actual_rate,
        actual_channels,
        _period_size,
    );

    let mut last_epoch: u64 = u64::MAX;
    let mut ref_packets: u64 = 0;
    let mut ref_frames: u64 = 0;
    // 播放保持器：网络 TTS 包迟到或句间停顿时，用 20ms 静音帧填满 ALSA 缓冲，
    // 避免硬件欠载进入 XRUN（EPIPE）后 prepare 清空队列导致回答断断续续。
    // 只维持约 30ms 水位：既要防止 ALSA 欠载，又不能把队列堆到 >100ms，
    // 否则会被“异常 delay”判断误钳制为 60ms，导致 AEC 参考整体提前 40ms+ 失效。
    let silence_frames = (actual_rate / 100).max(1) as usize; // 10ms
    let silence_pcm: Vec<i16> = vec![0i16; silence_frames * actual_channels as usize];
    let keepalive_target = (actual_rate as usize * 3 / 100).max(silence_frames); // 30ms 水位
    // 静音帧只用于喂 ALSA 防止欠载，不写入 AEC 参考时间线；真正有 TTS 音频到达时
    // 以该包的真实 ALSA delay 重新锚定参考，避免长时间补静音造成参考漂移/错位。
    let mut silence_since_audio = false;

    loop {
        if !running.load(Ordering::Relaxed) {
            break;
        }
        let packet_opt = match opus_rx.try_recv() {
            Ok(p) => Some(p),
            Err(mpsc::error::TryRecvError::Empty) => None,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                log::info!("Playback channel closed");
                break;
            }
        };
        let Some(packet) = packet_opt else {
            let delay = pcm.delay().unwrap_or(0).max(0) as usize;
            if delay < keepalive_target {
                let frames = silence_frames;
                let ch = actual_channels as usize;
                let mut written = 0usize;
                let mut retries = 0u32;
                while written < frames {
                    let off = written * ch;
                    match io.writei(&silence_pcm[off..]) {
                        Ok(n) => {
                            written += n;
                            retries = 0;
                        }
                        Err(e) => {
                            log::warn!("ALSA silence write error: {}, recovering...", e);
                            retries += 1;
                            if pcm.prepare().is_err() || retries >= 3 {
                                break;
                            }
                            reference_tap.reset();
                        }
                    }
                }
                if written > 0 {
                    silence_since_audio = true;
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            continue;
        };
        {
            {
                let packet = packet;
                let current_epoch = play_epoch.load(Ordering::SeqCst);
                // 丢弃已经被 flush 掉的旧 TTS 队列包，迅速停止旧播报。
                if packet.epoch != current_epoch {
                    continue;
                }
                if packet.epoch != last_epoch {
                    if last_epoch != u64::MAX {
                        reference_tap.reset();
                        silence_since_audio = false;
                        // 清空 ALSA 里已写入但还没播完的旧缓冲，然后从新音频开始。
                        if let Err(e) = pcm.prepare() {
                            log::warn!("Playback flush prepare failed: {}", e);
                        }
                        log::info!(
                            "Playback flushed; switching to epoch {}",
                            current_epoch
                        );
                    }
                    last_epoch = packet.epoch;
                }
                match decoder.decode(&packet.data) {
                    Ok(mut pcm_data) => {
                        if pcm_data.is_empty() {
                            continue;
                        }
                        if (PLAYBACK_HEADROOM_GAIN - 1.0).abs() > f32::EPSILON {
                            for sample in pcm_data.iter_mut() {
                                *sample = (*sample as f32 * PLAYBACK_HEADROOM_GAIN)
                                    .round()
                                    .clamp(i16::MIN as f32, i16::MAX as f32)
                                    as i16;
                            }
                        }
                        let total_frames = pcm_data.len() / actual_channels as usize;
                        // Write decoded PCM to ALSA with retry loop to handle
                        // short writes and XRUN recovery without losing frames.
                        let mut frames_written = 0;
                        let mut retry_count = 0u32;
                        // XRUN 触发 pcm.prepare() 会清空 ALSA 已排队但未播放的帧；
                        // 这些帧不能继续进入 AEC 参考，只推送恢复后真正写入的部分。
                        let mut ref_from_frame = 0usize;

                        while frames_written < total_frames {
                            let offset = frames_written * actual_channels as usize;
                            match io.writei(&pcm_data[offset..]) {
                                Ok(n) => {
                                    frames_written += n;
                                    retry_count = 0; // 成功写入，重置重试计数
                                }
                                Err(e) => {
                                    log::warn!("ALSA XRUN or error: {}, recovering...", e);
                                    retry_count += 1;

                                    // 触发 ALSA 硬件恢复状态机
                                    if let Err(e2) = pcm.prepare() {
                                        log::error!(
                                            "Failed to recover PCM playback: {}",
                                            e2
                                        );
                                        ref_from_frame = frames_written;
                                        break;
                                    }
                                    // prepare 已清空播放队列，旧参考时间线同步作废。
                                    reference_tap.reset();
                                    ref_from_frame = frames_written;

                                    // 熔断器：底层持续跟不上写入速度时，丢弃剩余帧防止死循环
                                    if retry_count >= 3 {
                                        log::error!(
                                            "Max recovery retries ({}) reached. Dropping {} unwritten frames to break dead-loop.",
                                            retry_count,
                                            total_frames - frames_written
                                        );
                                        break;
                                    }
                                }
                            }
                        }
                        // Schedule AEC reference only after writing to ALSA, using
                        // snd_pcm_delay() to account for the queued playback buffer.
                        // Pushing at decode time put the reference ~170ms ahead of
                        // the actual speaker output, so libace AEC could not cancel it.
                        if frames_written > ref_from_frame {
                            if silence_since_audio {
                                // 播放队列前面可能垫着静音；丢弃旧参考段，从本包真实起始时刻重锚。
                                reference_tap.reset();
                                silence_since_audio = false;
                            }
                            let raw_delay = pcm.delay().unwrap_or(0).max(0) as usize;
                            // ALSA 在 xrun 恢复后的首包有时会把整个硬件缓冲（实测 32401 帧≈675ms）
                            // 当作 delay 返回，若直接用于参考排期，AEC 参考会晚 0.6 秒才出现，
                            // 唤醒提示音前 300ms 的“我在”就完全没被抵消，被云端 STT 识别并抢答。
                            // 正常播放时 delay 约 2700~3100 帧（~60ms），超过 100ms 一律视为异常，
                            // 回退到实测正常的 60ms 名义延迟。
                            let nominal_delay = actual_rate as usize * 60 / 1000;
                            let delay_frames = if raw_delay > actual_rate as usize * 200 / 1000 {
                                if ref_packets == 0 || ref_packets % 100 == 0 {
                                    log::warn!(
                                        "异常 ALSA delay_frames={}（>200ms），按名义延迟 {} 帧排期 AEC 参考",
                                        raw_delay,
                                        nominal_delay
                                    );
                                }
                                nominal_delay
                            } else {
                                raw_delay
                            };
                            let ahead_frames = delay_frames.saturating_sub(frames_written - ref_from_frame);
                            let played_frames = frames_written - ref_from_frame;
                            let from_sample = ref_from_frame * actual_channels as usize;
                            let to_sample = frames_written * actual_channels as usize;
                            reference_tap.push_interleaved(
                                &pcm_data[from_sample..to_sample],
                                actual_channels,
                                ahead_frames,
                            );
                            ref_packets += 1;
                            ref_frames += played_frames as u64;
                            if ref_packets == 1 || ref_packets % 50 == 0 {
                                log::info!(
                                    "[play] ref tap packets={} pcm_frames={} delay_frames={}",
                                    ref_packets,
                                    ref_frames,
                                    delay_frames
                                );
                            }
                        }
                    }
                    Err(e) => {
                        log::error!("Audio decode error: {}", e);
                    }
                }
            }
        }
    }

    log::info!("Playback stopped");
    Ok(())
}

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::sync::Arc;
use tokio::sync::mpsc;
use anyhow::Result;

use super::alsa_device;
use super::audio_system::AudioConfig;
use super::echo_ref::{EchoReference, ReferenceTap};
use super::opus_codec::OpusDecoder;
use super::speex::Resampler;
use super::stream_decoder::StreamDecoder;
use super::{PlayPacket, PlayPayload};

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
                config.playback_opus_sample_rate,
                config.opus_channels,
                alsa_rate,
                alsa_channels,
            )?;
            Ok(Box::new(decoder))
        }
        other => anyhow::bail!("Unsupported stream format: {}", other),
    }
}

/// Converts decoded PCM (e.g. MP3 at 44.1k stereo) to the ALSA playback format.
/// One Speex resampler state per input channel keeps music at full 48k stereo quality
/// without routing it through the 24k mono Opus TTS decoder.
struct PcmToAlsaConverter {
    in_rate: u32,
    in_channels: u32,
    out_rate: u32,
    out_channels: u32,
    resamplers: Vec<Resampler>,
}

impl PcmToAlsaConverter {
    fn new(in_rate: u32, in_channels: u32, out_rate: u32, out_channels: u32) -> Result<Self> {
        if in_channels == 0 || out_channels == 0 {
            anyhow::bail!("invalid PCM channel count in={} out={}", in_channels, out_channels);
        }
        let mut resamplers = Vec::new();
        if in_rate != out_rate {
            for _ in 0..in_channels {
                resamplers.push(Resampler::new(1, in_rate, out_rate)?);
            }
        }
        Ok(Self {
            in_rate,
            in_channels,
            out_rate,
            out_channels,
            resamplers,
        })
    }

    fn convert(&mut self, samples: &[i16]) -> Result<Vec<i16>> {
        let in_ch = self.in_channels as usize;
        let out_ch = self.out_channels as usize;
        let frames = samples.len() / in_ch;
        if frames == 0 {
            return Ok(Vec::new());
        }
        let mut channels: Vec<Vec<i16>> = Vec::with_capacity(in_ch);
        for c in 0..in_ch {
            let mut ch_in = Vec::with_capacity(frames);
            for i in 0..frames {
                ch_in.push(samples[i * in_ch + c]);
            }
            if self.in_rate == self.out_rate {
                channels.push(ch_in);
            } else {
                let max_out = ((frames as u64 * self.out_rate as u64) / self.in_rate as u64) as usize + 64;
                let mut ch_out = vec![0i16; max_out];
                let (_consumed, produced) =
                    self.resamplers[c].process_int(0, &ch_in, &mut ch_out)?;
                ch_out.truncate(produced as usize);
                channels.push(ch_out);
            }
        }
        let out_frames = channels.iter().map(|v| v.len()).min().unwrap_or(0);
        let mut out = Vec::with_capacity(out_frames * out_ch);
        for i in 0..out_frames {
            if out_ch == 1 {
                if in_ch == 1 {
                    out.push(channels[0][i]);
                } else {
                    let sum: i32 = (0..in_ch).map(|c| channels[c][i] as i32).sum();
                    out.push((sum / in_ch as i32) as i16);
                }
            } else if in_ch == 1 {
                for _ in 0..out_ch {
                    out.push(channels[0][i]);
                }
            } else {
                for c in 0..out_ch {
                    out.push(channels[c % in_ch][i]);
                }
            }
        }
        Ok(out)
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn play_thread(
    config: &AudioConfig,
    mut opus_rx: mpsc::Receiver<PlayPacket>,
    running: &AtomicBool,
    echo_ref: EchoReference,
    play_epoch: Arc<AtomicU64>,
    playback_end_ms: Arc<AtomicU64>,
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
    let mut pcm_converter: Option<PcmToAlsaConverter> = None;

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

    let mut last_epoch: u64 = play_epoch.load(Ordering::SeqCst);
    let mut ref_packets: u64 = 0;
    let mut ref_frames: u64 = 0;
    // 防欠载保持器：只在真的空闲/尾音将尽时补极少量静音，不能把水位维持在
    // 帧长度附近。旧实现维持 60ms 水位，而云端 Opus 恰好是 60ms/帧、本地提示音
    // 是 20ms/片，结果每一帧播放队列降到阈值以下就被塞入 10ms 静音，听感就是
    // 整段怪异的“卡卡着”。现在阈值降到 20ms，仅在真正将要欠载时垫一下。
    let silence_frames = (actual_rate / 100).max(1) as usize; // 10ms
    let silence_pcm: Vec<i16> = vec![0i16; silence_frames * actual_channels as usize];
    let keepalive_target = (actual_rate as usize * 2 / 100).max(silence_frames); // 20ms 水位
    // Opus TTS 首包前预灌 120ms 静音作为抖动缓冲：之后每 60ms 到达一帧时 ALSA
    // 队列仍有一百余毫秒余量，正常网络抖动不会再触发静音插入；首包解码后按
    // 真实 snd_pcm_delay() 重锚 AEC 参考，120ms 的排队延迟会被正确计入。
    let opus_prefill_target = (actual_rate as usize * 12 / 100).max(silence_frames); // 120ms
    // 静音帧只用于喂 ALSA 防止欠载，不写入 AEC 参考时间线；真正有 TTS 音频到达时
    // 以该包的真实 ALSA delay 重新锚定参考，避免长时间补静音造成参考漂移/错位。
    let mut silence_since_audio = false;

    loop {
        if !running.load(Ordering::Relaxed) {
            break;
        }
        let current_epoch = play_epoch.load(Ordering::SeqCst);
        // 打断/唤醒会让 epoch 递增；即使此刻没有新包到来，也要立刻停掉并清空
        // ALSA 里已排队的旧 TTS，不能等下一包到达才处理（否则旧播报尾音会继续播出，
        // 唤醒提示音也会排在旧缓冲后面发卡）。
        if current_epoch != last_epoch {
            reference_tap.reset();
            silence_since_audio = false;
            // 旧 epoch 的本地排队音频已被丢弃，不能再用旧的预计播完时间阻塞音乐起播。
            playback_end_ms.store(0, Ordering::SeqCst);
            if let Err(e) = pcm.drop() {
                log::warn!("Playback flush drop failed: {}", e);
            }
            if let Err(e) = pcm.prepare() {
                log::warn!("Playback flush prepare failed: {}", e);
            }
            last_epoch = current_epoch;
            log::info!("Playback flushed; switching to epoch {}", current_epoch);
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
                // 丢弃已经被 flush 掉的旧 TTS 队列包，迅速停止旧播报。
                if packet.epoch != current_epoch {
                    continue;
                }
                let is_opus = matches!(&packet.payload, PlayPayload::Opus(_));
                let decode_result = match packet.payload {
                    PlayPayload::Opus(data) => decoder.decode(&data),
                    PlayPayload::Pcm {
                        samples,
                        sample_rate,
                        channels,
                    } => {
                        if channels == 0 {
                            log::warn!("Ignoring PCM packet with zero channels");
                            continue;
                        }
                        let need_new = pcm_converter
                            .as_ref()
                            .map(|c| {
                                c.in_rate != sample_rate || c.in_channels != channels as u32
                            })
                            .unwrap_or(true);
                        if need_new {
                            match PcmToAlsaConverter::new(
                                sample_rate,
                                channels as u32,
                                actual_rate as u32,
                                actual_channels as u32,
                            ) {
                                Ok(c) => pcm_converter = Some(c),
                                Err(e) => {
                                    log::error!("PCM converter init failed: {}", e);
                                    continue;
                                }
                            }
                        }
                        pcm_converter.as_mut().unwrap().convert(&samples)
                    }
                };
                match decode_result {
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
                        // 新的 Opus 播放段开始前预灌抖动缓冲，避免 60ms 帧间等待期间
                        // 被 keepalive 插入静音造成卡顿。PCM 提示音/音乐自身成串入队，
                        // 不需要也不能加这个预灌（否则会增加提示音起播延迟）。
                        if is_opus && silence_since_audio {
                            let mut delay_now = pcm.delay().unwrap_or(0).max(0) as usize;
                            let ch = actual_channels as usize;
                            let mut guard = 0usize;
                            while delay_now < opus_prefill_target && guard < 64 {
                                guard += 1;
                                let mut written = 0usize;
                                let mut retries = 0u32;
                                while written < silence_frames {
                                    let off = written * ch;
                                    match io.writei(&silence_pcm[off..]) {
                                        Ok(n) => {
                                            written += n;
                                            retries = 0;
                                        }
                                        Err(e) => {
                                            log::warn!(
                                                "ALSA prefill silence error: {}, recovering...",
                                                e
                                            );
                                            retries += 1;
                                            if pcm.prepare().is_err() || retries >= 3 {
                                                break;
                                            }
                                            reference_tap.reset();
                                        }
                                    }
                                }
                                if written == 0 {
                                    break;
                                }
                                delay_now = pcm.delay().unwrap_or(0).max(0) as usize;
                            }
                            silence_since_audio = true;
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
                            // snd_pcm_delay() 包含整句 TTS 已写入 ALSA 但尚未播放的排队量；
                            // 实测会从 2223 一路增长到 32761 帧（约 682ms），这是真实延迟，
                            // 不能当异常钳小，否则 AEC 参考会提前几百毫秒、回声完全对不上。
                            let delay_frames = raw_delay;
                            // 记录本地 ALSA 真正播完当前已写入音频的时间点（留 40ms 余量）。
                            // controller 用它判断 TTS 尾音是否已经播完，避免 tts stop 一到就切音乐。
                            let tail_ms = (delay_frames as u64 * 1000
                                + actual_rate as u64
                                - 1)
                                / actual_rate as u64;
                            let end_ms = unix_ms().saturating_add(tail_ms + 40);
                            playback_end_ms.fetch_max(end_ms, Ordering::SeqCst);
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

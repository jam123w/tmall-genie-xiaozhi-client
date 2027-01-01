//! 原厂 alispeech wku 本地唤醒引擎接入（armhf 设备内置 libwakeup_sync_api.so）。
//!
//! 数据链路（与原厂 2.16 一致）：
//!   ALSA dsnoop_16 (16k/4ch/S32_LE) -> 取高 16 位得 S16 4ch
//!   [mic0, mic1, aux, hw_playback_ref(ch3)] 原样 800 帧/块 -> wku_shim_feed
//!   -> cb_wku (唤醒/本地控制词 JSON)
//!   -> cb_sgp status==0 (原厂 libace 处理后的 16k 单声道 PCM) -> Opus 上传云端
//!
//! 词表为原厂固定 14 词模型，不支持任意自定义唤醒词；已验证“天猫精灵 / 你好天猫”
//! 及本地控制词“打开/关闭/精灵退出/精灵暂停/声音大一点/声音小一点/下一首/下一个”。

use std::ffi::{c_char, c_int, CString};
use std::sync::mpsc::SyncSender;
use std::sync::{Mutex, OnceLock};

use anyhow::{bail, Result};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::wakeword::{WakeEvent, WakeWordConfig};

unsafe extern "C" {
    fn wku_shim_start(
        res_path: *const c_char,
        init_json: *const c_char,
        wake_json: *const c_char,
        wake_cb: extern "C" fn(*const c_char, c_int, c_int),
        sgp_cb: extern "C" fn(*const c_char, c_int, c_int),
    ) -> c_int;
    fn wku_shim_feed(data: *const i16, frames: c_int) -> c_int;
    fn wku_shim_stop();
}

/// 一帧约 32ms 的原厂 wku cb_sgp 上行 PCM 块（16k 单声道 S16_LE），
/// 附带该块原始 RMS，用于本地 VAD/打断门限判断。
pub struct SgpChunk {
    pub bytes: Vec<u8>,
    pub raw_rms: f32,
}

struct WkuChannels {
    wake_tx: UnboundedSender<WakeEvent>,
    sgp_tx: SyncSender<SgpChunk>,
}

static CHANNELS: OnceLock<Mutex<Option<WkuChannels>>> = OnceLock::new();

fn channels_cell() -> &'static Mutex<Option<WkuChannels>> {
    CHANNELS.get_or_init(|| Mutex::new(None))
}

/// 在启动 wku 引擎前注册事件出口（全进程只调用一次）。
pub fn install_channels(wake_tx: UnboundedSender<WakeEvent>, sgp_tx: SyncSender<SgpChunk>) {
    if let Ok(mut guard) = channels_cell().lock() {
        *guard = Some(WkuChannels { wake_tx, sgp_tx });
    }
}

/// 规范化 wku 回调里的拼音串，并映射为中文显示名。
fn normalize_pinyin(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn phrase_for_pinyin(pinyin: &str) -> String {
    match pinyin {
        "tian mao jing ling" => "天猫精灵".to_string(),
        "ni hao tian mao" => "你好天猫".to_string(),
        "da kai" => "打开".to_string(),
        "guan bi" => "关闭".to_string(),
        "jing ling tui chu" => "精灵退出".to_string(),
        "jing ling zan ting" | "jing ling ting zhi" => "精灵暂停".to_string(),
        "sheng yin da yi dian" => "声音大一点".to_string(),
        "sheng yin xiao yi dian" => "声音小一点".to_string(),
        "xia yi shou" => "下一首".to_string(),
        "xia yi ge" => "下一个".to_string(),
        "shang yi shou" => "上一首".to_string(),
        "shang yi ge" => "上一个".to_string(),
        "quan ping bo fang" => "全屏播放".to_string(),
        "ji xv bo fang" => "继续播放".to_string(),
        other => other.to_string(),
    }
}

/// wku 唤醒回调：data 为唤醒结果 JSON 字符串（可能带结尾 NUL）。
extern "C" fn on_wku(data: *const c_char, len: c_int, status: c_int) {
    if data.is_null() || len <= 0 {
        return;
    }
    let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) };
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_matches('\0').trim();
    log::debug!("[wku] cb_wku status={} data={}", status, trimmed);

    let value: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("[wku] 无法解析唤醒回调 JSON: {} ({:?})", e, trimmed);
            return;
        }
    };
    let result = value.get("result").unwrap_or(&value);

    let raw_pinyin = result
        .get("wakeup_words")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let pinyin = normalize_pinyin(raw_pinyin);
    let score = result
        .get("score")
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<f32>().ok())
                .or_else(|| v.as_f64().map(|f| f as f32))
        })
        .unwrap_or(0.0);
    let verified = match result.pointer("/recheck/is_wakeup") {
        Some(Value::String(s)) => s == "1",
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        _ => false,
    };
    if !verified {
        log::warn!(
            "[wku] 忽略未通过 recheck 的候选唤醒: pinyin=\"{}\", score={:.3}",
            pinyin,
            score
        );
        return;
    }
    if pinyin.is_empty() {
        log::warn!("[wku] 唤醒回调缺少 wakeup_words 字段: {}", trimmed);
        return;
    }
    let phrase = phrase_for_pinyin(&pinyin);
    log::info!(
        "🔔 WKU 本地命中: {} ({}) score={:.3}",
        phrase,
        pinyin,
        score
    );
    if let Ok(guard) = channels_cell().lock() {
        if let Some(ch) = guard.as_ref() {
            let _ = ch.wake_tx.send(WakeEvent {
                pinyin,
                phrase,
                score,
            });
        }
    }
}

/// 记录线程把硬件回环参考 ch3 的每 50ms RMS 上报到这里；
/// 静默底噪约 20~30，TTS 播放时约 600~1300，刚停播的功放/尾音残留约 56~87。
/// 上行增益用它判断播放窗口：播放期间不放大，只保留明显高于 AEC 残余的人声（插话）。
const HW_REF_PLAY_THRESHOLD: f32 = 150.0;
/// 硬件参考静音后仍按“播放中”保持的时长：覆盖功放/扬声器余音和 ALSA 尾帧，
/// 避免 TTS 停止后立刻切回 PGA=80，把播放尾音放大成近端语音送进云端 STT。
const PLAYBACK_HOLD_MS: u64 = 600;
static PLAYBACK_LAST_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 软件侧已知即将/正在出声时（本地应答、TTS 首包）立即标记播放窗口，
/// 保证播放前先把主麦 PGA 留在原厂 52，避免播放开头出现一次 80→52 的增益跳变。
pub fn mark_playback_now() {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    PLAYBACK_LAST_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
}

pub fn note_hw_ref_rms(hw_ref_rms: f32) {
    // 扬声器实际播放时 ch3 回环约 600~1300 RMS；播放停止后功放/尾音残留约 56~87 RMS。
    // 门限过低（40）会把 TTS 结束后的 1~2 秒尾音也判成播放中，导致后续对话语音增益被压成 1x。
    if hw_ref_rms > HW_REF_PLAY_THRESHOLD {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        PLAYBACK_LAST_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
    }
}

pub fn is_hardware_playing() -> bool {
    playback_active()
}

fn playback_active() -> bool {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = PLAYBACK_LAST_MS.load(std::sync::atomic::Ordering::Relaxed);
    last != 0 && now_ms.saturating_sub(last) <= PLAYBACK_HOLD_MS
}

/// 上行固定数字增益（ESP32 小智客户端模式：连续 Opus 推流，不做噪声门/逐句 AGC）。
/// 硬件 PGA 始终保持原厂 52（audio_init.sh 设定），绝不能切到 80：
/// 实测 PGA=80 时本机底噪会从 raw≈65 抬到 300~800，云端 VAD 会把整段环境底噪当成一句话，
/// 从而既不返回 STT 又无法断句。原厂 52 档 + 固定 24x 数字增益后：
///   - 安静底噪 raw 60~90  -> 约 1440~2160（低于云端 VAD 触发线）
///   - 正常说话 raw 160~570 -> 约 3840~13680（落在历史已验证可识别区间）
/// 软限幅只压缩超过 24000 的个别峰值，不改变正常语音波形。
const UPLOAD_FIXED_GAIN: f32 = 24.0;
/// 播放期间（TTS/提示音）仍沿用已经验证过的 AEC 残余门控：
/// libace AEC 后 raw 残余约 60~130，直接乘 24 会被放大到云端 VAD 触发线附近；
/// 这里只压低明显残余，真正高于门限的近端插话仍走语音增益并允许云端打断。
const UPLOAD_TARGET_RMS: f32 = 5000.0;
const UPLOAD_MAX_GAIN: f32 = 12.0;
static UPLOAD_LEVEL_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(450);
static UPLOAD_AGC_GAIN_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(10);
static PLAY_ECHO_FLOOR_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(900);

/// 保留函数签名供 controller 调用，但不再切换模拟 PGA：
/// ESP32 客户端全程使用固定输入增益，采集增益不应随聆听/播放状态来回跳变。
pub fn set_capture_high_gain(_enabled: bool) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        log::info!("[mic-gain] ESP32-style fixed capture gain: keeping factory PGA1/PGA2=52");
    }
}

/// SGP 回调：status==0 是原厂 wku + libace 已完成波束形成/AEC/降噪后的
/// 连续 16k 单声道 SGP PCM（每块约 1024 字节 = 512 样本 = 32ms）。
///
/// 2.16 原厂链路里回声消除由 wku/libace 使用硬件回环参考 ch3 完成：
/// 实测播放中文 TTS 提示音期间，原始双麦 RMS≈4700，而 cb_sgp 输出 RMS≈125
/// （ERLE≈31dB），且与麦克风回声相关系数接近 0。因此这里直接把 SGP PCM
/// 送入 Opus 上行编码线程，不再叠加软件参考的 libaiengine AEC 或额外增益。
///
/// status==1/2/3 是唤醒/VAD 事件附带的预缓存片段（status==1 只给长度、data 为空；
/// 随后 status==2/3 会重新下发同一段缓冲，同时 status==0 连续流不中断），
/// 为避免向云端重复注入旧音频，只转发 status==0。
extern "C" fn on_sgp(data: *const c_char, len: c_int, status: c_int) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let n = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 5 || n % 2000 == 0 {
        log::info!("[wku] cb_sgp call={} len={} status={}", n, len, status);
    }
    if data.is_null() || len <= 0 {
        return;
    }
    if status != 0 {
        log::debug!("[wku] 忽略非连续 SGP 片段: status={} len={}", status, len);
        return;
    }
    let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) };
    let mut sum = 0f64;
    let mut count = 0usize;
    for pair in bytes.chunks_exact(2) {
        let v = i16::from_le_bytes([pair[0], pair[1]]) as f64;
        sum += v * v;
        count += 1;
    }
    if count == 0 {
        return;
    }
    let rms = (sum / count as f64).sqrt() as f32;

    let playing = playback_active();

    // 播放期外：固定数字增益连续上行，无噪声门、无包络门限、无逐句 AGC。
    // 唤醒后不断流，句首/句尾/静音全部交给云端 VAD/ASR 判断，与 ESP32 客户端一致。
    let mut level = UPLOAD_LEVEL_X10.load(Ordering::Relaxed) as f32 / 10.0;
    level = level * 0.70 + rms * 0.30;
    UPLOAD_LEVEL_X10.store((level * 10.0) as u32, Ordering::Relaxed);
    let gain = if !playing {
        UPLOAD_FIXED_GAIN
    } else {
        let mut pf = PLAY_ECHO_FLOOR_X10.load(Ordering::Relaxed) as f32 / 10.0;
        if rms < 160.0 {
            pf = pf * 0.98 + rms * 0.02;
        }
        pf = pf.clamp(55.0, 140.0);
        PLAY_ECHO_FLOOR_X10.store((pf * 10.0) as u32, Ordering::Relaxed);
        let play_gate = (pf * 1.45).max(155.0);
        if rms < play_gate {
            UPLOAD_AGC_GAIN_X10.store(10, Ordering::Relaxed);
            0.03
        } else {
            let sig = level.max(rms * 0.85);
            let agc = (UPLOAD_TARGET_RMS / sig.max(1.0)).clamp(1.0, UPLOAD_MAX_GAIN);
            let t = ((rms - play_gate) / 40.0).clamp(0.0, 1.0);
            let gate_factor = t * t * (3.0 - 2.0 * t);
            let desired = 1.0 + (agc - 1.0) * gate_factor;
            let cur = UPLOAD_AGC_GAIN_X10.load(Ordering::Relaxed) as f32 / 10.0;
            let next = (cur * 0.40 + desired * 0.60).clamp(1.0, UPLOAD_MAX_GAIN);
            UPLOAD_AGC_GAIN_X10.store((next * 10.0) as u32, Ordering::Relaxed);
            next
        }
    };
    // 软限幅：AGC 后超过 24000 的部分按 4:1 压缩，绝对峰值不超过 32767。
    let mut out_bytes = Vec::with_capacity(bytes.len());
    for pair in bytes.chunks_exact(2) {
        let v = i16::from_le_bytes([pair[0], pair[1]]) as f32;
        let ax = (v * gain).abs();
        let y = if ax <= 24000.0 {
            ax
        } else {
            (24000.0 + (ax - 24000.0) * 0.25).min(32767.0)
        };
        let out = (if v >= 0.0 { y } else { -y }) as i16;
        out_bytes.extend_from_slice(&out.to_le_bytes());
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    LAST_SGP_AT.store(now_ms, Ordering::Relaxed);

    if let Ok(guard) = channels_cell().lock() {
        if let Some(ch) = guard.as_ref() {
            match ch.sgp_tx.try_send(SgpChunk {
                bytes: out_bytes,
                raw_rms: rms,
            }) {
                Ok(_) => {}
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    static DROPS: AtomicU64 = AtomicU64::new(0);
                    let n = DROPS.fetch_add(1, Ordering::Relaxed) + 1;
                    if n <= 3 || n % 100 == 0 {
                        log::warn!("[sgp] 上行队列满，丢弃新帧 (累计 {})", n);
                    }
                }
                Err(_) => {}
            }
        }
    }
}

/// 当前是否处于 wku 的 SGP 连续上传窗口（最近 300ms 内收到过 status==0 的 SGP）。
pub fn upload_window_open() -> bool {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_SGP_AT.load(std::sync::atomic::Ordering::Relaxed);
    last != 0 && now_ms.saturating_sub(last) <= 300
}

static LAST_SGP_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 启动 wku 引擎（调用前必须先 install_channels）。
pub fn start_engine(cfg: &WakeWordConfig) -> Result<()> {
    let res_path = CString::new(cfg.wku_res_path.as_str())
        .map_err(|_| anyhow::anyhow!("wku_res_path 包含 NUL 字节"))?;
    let init_json_str = format!(
        r#"{{"libace_path":"{}"}}"#,
        cfg.wku_libace_path.replace('\\', "\\\\").replace('"', "\\\"")
    );
    let init_json = CString::new(init_json_str)
        .map_err(|_| anyhow::anyhow!("wku_libace_path 生成 init_json 失败"))?;
    let wake_json = CString::new(cfg.wku_wake_json.as_str())
        .map_err(|_| anyhow::anyhow!("wku_wake_json 包含 NUL 字节"))?;

    let rc = unsafe {
        wku_shim_start(
            res_path.as_ptr(),
            init_json.as_ptr(),
            wake_json.as_ptr(),
            on_wku,
            on_sgp,
        )
    };
    if rc != 0 {
        bail!("wku_shim_start 失败 (rc={})", rc);
    }
    log::info!(
        "WKU 引擎已启动: model={}, libace={}, wake_words={}",
        cfg.wku_res_path,
        cfg.wku_libace_path,
        cfg.wake_word
    );
    Ok(())
}

/// 喂入一帧 16k/4ch/S16_LE 数据（通常 800 帧 = 3200 个 i16）。
pub fn feed(frame_i16: &[i16]) -> i32 {
    let frames = (frame_i16.len() / 4) as c_int;
    unsafe { wku_shim_feed(frame_i16.as_ptr(), frames) }
}

/// 停止 wku 引擎（进程退出/录音线程结束时调用）。
pub fn stop_engine() {
    unsafe { wku_shim_stop() };
}

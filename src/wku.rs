//! 原厂 alispeech wku 本地唤醒引擎接入（armhf 设备内置 libwakeup_sync_api.so）。
//!
//! 数据链路：
//!   ALSA hw:0,1 (48k/4ch) -> 取重复对中的 24k 有效帧 -> 3:2 线性重采样到 16k
//!   -> [mic0, mic1, playback_ref, playback_ref] 4ch/512 帧 -> wku_shim_feed
//!   -> cb_wku (唤醒/本地控制词 JSON) / cb_sgp (实时 16k 单声道 SGP PCM，用于云端 ASR 上行)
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

/// 一帧 32ms 的 SGP 上行 PCM 块，附带该块在增益前的 AEC clean 原始 RMS。
/// 打断检测必须用与这帧对齐的原始 RMS，不能用全局「最近值」代替，
/// 否则编码线程稍有排队就会拿旧帧（甚至上一句话）的 RMS 误判。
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

/// SGP 回调：status==0 是原厂引擎内部处理后的 16k 单声道 PCM。
///
/// 注意：原厂 wku + libace 内部还会再做一层波束/AEC。我们上游已经用原厂
/// libaiengine 做过双麦 AEC；把 clean 音频再塞进 wku 的 4ch 链路后，wku
/// 内部的二次处理会把 clean 当回声再次相减，导致 SGP 与 clean 严重不一致
/// （提示音漏出、用户语音被吃）。因此这里只把 SGP 回调当“上传窗口计时”
/// 信号，不再转发它的 PCM；真正上行音频由 record 线程直接送 AEC clean。
extern "C" fn on_sgp(data: *const c_char, len: c_int, status: c_int) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let n = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 5 || n % 2000 == 0 {
        log::info!("[wku] cb_sgp call={} len={} status={}", n, len, status);
    }
    if status != 0 || data.is_null() || len <= 0 {
        return;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    LAST_SGP_AT.store(now_ms, Ordering::Relaxed);

    // 完整原厂链路：status==0 的回调就是原厂前端（波束/AEC/NS/AGC）处理后的
    // 16k 单声道 S16_LE PCM（约 32ms/1024B）。这里原样转交给 Opus 上传线程，
    // 不再做自研选通道或自适应增益放大。
    let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) };
    let samples = bytes.len() / 2;
    if samples == 0 {
        return;
    }
    let mut sq = 0f64;
    for pair in bytes[..samples * 2].chunks_exact(2) {
        let v = i16::from_le_bytes([pair[0], pair[1]]) as f64;
        sq += v * v;
    }
    let rms = (sq / samples as f64).sqrt() as f32;
    if let Ok(guard) = channels_cell().lock() {
        if let Some(ch) = guard.as_ref() {
            match ch.sgp_tx.try_send(SgpChunk { bytes: bytes[..samples * 2].to_vec(), raw_rms: rms }) {
                Ok(_) => {}
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    static DROPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                    let d = DROPS.fetch_add(1, Ordering::Relaxed) + 1;
                    if d <= 3 || d % 100 == 0 {
                        log::warn!("[wku] cb_sgp 编码队列已满，丢弃一块 len={} (累计 {})", len, d);
                    }
                }
                Err(_) => {}
            }
        }
    }
}

/// 当前是否处于 wku 的 SGP 上传窗口（最近 300ms 内收到过 status=0 的 SGP）。
pub fn upload_window_open() -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    // 与 on_sgp 中同一个 static 需要通过函数暴露；用独立的静态时间戳避免跨函数 static 不可见。
    // 这里改为读取全局 ATOMIC 时钟（见 LAST_SGP_AT）。
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_SGP_AT.load(Ordering::Relaxed);
    last != 0 && now_ms.saturating_sub(last) <= 300
}

static LAST_SGP_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 上行自适应噪声门 + 语音提升。
/// 本机底噪约 110~160 RMS、正常说话约 260~400 RMS：
/// 底噪保持 1x（不再把环境噪声放大到 1800+ RMS 淹没云端 VAD），
/// 超过自适应噪声门限的语音才提升到 12x，并软限幅。
const UPLOAD_SPEECH_GAIN: f32 = 16.0;
/// 噪声底估计（RMS*10 存成整数），只在安静帧上缓慢更新。
static UPLOAD_NOISE_FLOOR_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1400);
/// 平滑后的信号电平（RMS*10）：单帧瞬态噪声不会触发语音增益，持续人声约 100ms 内拉满。
static UPLOAD_LEVEL_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1400);
/// 最近一个 32ms 块在增益前的 clean 能量（仅供诊断/兼容）。
static LAST_CLEAN_RAW_RMS_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn last_clean_raw_rms() -> f32 {
    LAST_CLEAN_RAW_RMS_X10.load(std::sync::atomic::Ordering::Relaxed) as f32 / 10.0
}

/// 把外部 AEC clean 的 16k 双麦 PCM（S16_LE）选优后送入 Opus 上行编码线程。
pub fn send_clean_pcm(left: &[i16], right: &[i16], ref_rms: f32) {
    let n = left.len().min(right.len());
    if n == 0 {
        return;
    }
    // 实测 libaiengine 的 left(clean_l) 通道 ERLE 最优（唤醒应答期间 clean_l≈96，
    // clean_r≈459）；之前按“能量大者优先”会在播放时选到残余回声更大的 clean_r，
    // 再被语音增益放大，导致云端把音箱自己的 TTS 当成用户说话而自问自答。
    // 固定使用 left 通道，保证 AEC 输出最干净且通道特性稳定。
    let chosen = &left[..n];
    let mut energy = 0f64;
    for i in 0..n {
        let l = chosen[i] as f64;
        energy += l * l;
    }
    let rms = ((energy / n as f64).sqrt()) as f32;
    use std::sync::atomic::Ordering;
    LAST_CLEAN_RAW_RMS_X10.store((rms * 10.0) as u32, Ordering::Relaxed);

    // 平滑电平：偶尔一帧 280 的噪声脉冲只会让平滑值到 ~184，不会直接 12x 放大；
    // 持续说话 3~5 帧后才进入高增益。
    let mut level = UPLOAD_LEVEL_X10.load(Ordering::Relaxed) as f32 / 10.0;
    level = level * 0.70 + rms * 0.30;
    UPLOAD_LEVEL_X10.store((level * 10.0) as u32, Ordering::Relaxed);

    // 自适应噪声底：只在平滑电平接近底噪时缓慢跟随，人声不拉高底噪。
    let mut floor = UPLOAD_NOISE_FLOOR_X10.load(Ordering::Relaxed) as f32 / 10.0;
    if level < floor * 1.40 {
        floor = floor * 0.98 + level * 0.02;
    } else if level < floor * 1.80 {
        floor = floor * 0.997 + level * 0.003;
    }
    floor = floor.clamp(60.0, 240.0);
    UPLOAD_NOISE_FLOOR_X10.store((floor * 10.0) as u32, Ordering::Relaxed);

    let playing = ref_rms > 60.0;
    // 播放期间：只用当前块原始 RMS 决策，并把门限抬高，残余回声（通常 90~180）
    // 保持 1x 不放大；用户真正插话（raw > 350~400）仍会拉满增益送云端打断。
    // 非播放期间：用平滑电平 + 正常门限，提升正常说话的可识别度。
    let gain_level = if playing { rms } else { level };
    let (gate_low, gate_high) = if playing {
        ((floor * 2.0).max(260.0), (floor * 2.7).max(380.0))
    } else {
        // 实测夜间底噪 ~70~95 RMS：门限压低到 140/210，安静说话的 160~250 也能拉满增益。
        ((floor * 1.50).max(140.0), (floor * 2.00).max(210.0))
    };
    // 播放期间不再放大 AEC 残余：即使 ERLE 27dB，TTS 残余仍有 ~200 RMS，
    // 乘 16 倍会变成 3000+ RMS，和用户说话一样响，云端 ASR 就会识别成用户插话。
    // 保持原始电平（1x），真插话时用户 raw clean 本身就有几百~几千 RMS。
    let gain = if playing {
        1.0
    } else if gain_level <= gate_low {
        1.0
    } else if gain_level >= gate_high {
        UPLOAD_SPEECH_GAIN
    } else {
        let t = (gain_level - gate_low) / (gate_high - gate_low);
        1.0 + (UPLOAD_SPEECH_GAIN - 1.0) * t
    };
    let mut bytes = Vec::with_capacity(n * 2);
    for &v in &chosen[..n] {
        let ax = (v as f32 * gain).abs();
        let y = if ax <= 24000.0 {
            ax
        } else {
            (24000.0 + (ax - 24000.0) * 0.25).min(32767.0)
        };
        let out = (if v >= 0 { y } else { -y }) as i16;
        bytes.extend_from_slice(&out.to_le_bytes());
    }
    if let Ok(guard) = channels_cell().lock() {
        if let Some(ch) = guard.as_ref() {
            match ch.sgp_tx.try_send(SgpChunk { bytes, raw_rms: rms }) {
                Ok(_) => {}
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    static DROPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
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

/// 喂入一帧 16k/4ch/S16_LE 512 帧（2048 个 i16）数据。
pub fn feed(frame_i16: &[i16]) -> i32 {
    let frames = (frame_i16.len() / 4) as c_int;
    unsafe { wku_shim_feed(frame_i16.as_ptr(), frames) }
}

/// 停止 wku 引擎（进程退出/录音线程结束时调用）。
pub fn stop_engine() {
    unsafe { wku_shim_stop() };
}

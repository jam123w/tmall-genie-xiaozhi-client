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

/// 上行自适应噪声门 + 语音提升（与 v1.4.29 之前经过验证的上行增益逻辑一致，
/// 但现在输入换成原厂 libace 处理后的 SGP PCM，且用硬件 ch3 回环判断播放状态）：
/// v1.4.31 实测：固定 16x 在安静语音（1s RMS 120~130）时输出仅约 1350~1500，
/// 云端 VAD 收不到；而在正常/偏大语音（1s RMS 500~1600）时输出 8000~15000
/// 撞上软限幅，ASR 反而识别成“有永波/小宝/孙5款门”等错句。
/// 改为目标电平 AGC：把非播放期的语音块拉到约 2500 RMS，小声明音也够云端 VAD，
/// 大声自动降增益避免削波失真；非语音段衰减到 0.30，避免底噪被放大成连续“语音”。
/// 依据历史日志反推：云端真正返回 STT 时上传 RMS 最低约 3087（误识别），正确识别“今天天气”
/// 时为 4456~7606；v1.4.37 上传 RMS 只有 1750~2380，全部低于云端 VAD 触发线，因此不回答。
/// 目标定在 5000，落在历史已验证可识别的 4000~6000 区间。
const UPLOAD_TARGET_RMS: f32 = 5000.0;
const UPLOAD_MAX_GAIN: f32 = 12.0;
/// 非语音段压低上传电平，让云端 VAD 明确看到静音；否则高增益档环境底噪被当成连续语音，
/// 云端既不触发识别/不返回 STT，还会在长时间噪声里偶尔幻觉出“还我。”这种词导致自己出声。
const UPLOAD_IDLE_GAIN: f32 = 0.02;
/// 噪声底估计（RMS*10 存成整数），只在安静帧上缓慢更新。
static UPLOAD_NOISE_FLOOR_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(450);
/// 平滑后的信号电平（RMS*10）。
static UPLOAD_LEVEL_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(450);
/// 当前 AGC 增益（*10），平滑攻防避免逐块跳变。
static UPLOAD_AGC_GAIN_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(10);
/// 播放期间 AEC 残余回声底噪（RMS*10），用于区分残余回声和真人插话/唤醒应答期间开口。
static PLAY_ECHO_FLOOR_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(900);
/// 语音门控状态：hang 句内保持块数（24 块≈768ms），armed 是否处于一句话中。
static VOICE_HANG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static VOICE_ARMED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// 慢速平滑包络（0.9/0.1，等效约 160~320ms 窗口，RMS*10），用于区分持续语音与环境噪声瞬时尖峰。
static UPLOAD_SLOW_X10: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(2400);
/// 连续满足起始门限的块数（要求 4 块≈128ms 持续超门限，抑制瞬时噪声尖峰误触发）。
static VOICE_START_HITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 硬件麦克风增益模式：1=待机/播放/唤醒（PGA1/PGA2=52），2=聆听采集（PGA1/PGA2=80）。
/// 注意不能直接写 mic_gain_set：驱动的 mic_gain_set 会把回声通道 PGA4 一并改成 24，
/// 破坏原厂 AEC 参考增益；这里只写主麦 PGA1_setting / PGA2_setting，保持 PGA4=6 不变。
/// 初始必须视为低增益：进程刚启动时 codec 尚未完成 I2C 初始化，此时不能调用 amixer
/// 写 PGA（会与内核 tlv320_i2c_init_work 竞争/打断初始化导致麦克风数据全 0），
/// 只有进入聆听窗口后才首次写 80，退出时再写回 52。
static CAPTURE_GAIN_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);

/// 切换主麦模拟 PGA 增益。52 是原厂默认值（保证唤醒灵敏度与播放期 AEC 标定不变），
/// 80 是实测正常说话 SGP 电平约放大 4 倍（约 +12dB）的采样增益，仅在聆听/连续对话窗口启用。
pub fn set_capture_high_gain(enabled: bool) {
    use std::sync::atomic::Ordering;
    let desired: u8 = if enabled { 2 } else { 1 };
    if CAPTURE_GAIN_MODE.load(Ordering::Relaxed) == desired {
        return;
    }
    let value = if enabled { "80" } else { "52" };
    let mut ok = true;
    for name in ["PGA1_setting", "PGA2_setting"] {
        let arg = format!("name={}", name);
        match std::process::Command::new("amixer")
            .args(["-c", "0", "cset", &arg, value])
            .output()
        {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                ok = false;
                log::warn!(
                    "[mic-gain] {} -> {} 失败: {}",
                    name,
                    value,
                    String::from_utf8_lossy(&o.stderr).trim()
                );
            }
            Err(e) => {
                ok = false;
                log::warn!("[mic-gain] 调用 amixer 设置 {} -> {} 失败: {}", name, value, e);
            }
        }
    }
    CAPTURE_GAIN_MODE.store(desired, Ordering::Relaxed);
    // 输入增益切换后重置噪声底/AGC，避免沿用另一档位下的底噪导致把环境噪声拉满。
    // 高增益档唤醒后实测底噪约 200~340 RMS（1s 平均）。初值 240，门限随实际底噪跟踪。
    let floor = if enabled { 2400 } else { 450 };
    UPLOAD_NOISE_FLOOR_X10.store(floor, Ordering::Relaxed);
    UPLOAD_LEVEL_X10.store(floor, Ordering::Relaxed);
    UPLOAD_AGC_GAIN_X10.store(10, Ordering::Relaxed);
    PLAY_ECHO_FLOOR_X10.store(900, Ordering::Relaxed);
    VOICE_HANG.store(0, Ordering::Relaxed);
    VOICE_ARMED.store(0, Ordering::Relaxed);
    UPLOAD_SLOW_X10.store(floor, Ordering::Relaxed);
    VOICE_START_HITS.store(0, Ordering::Relaxed);
    log::info!(
        "[mic-gain] PGA1/PGA2_setting -> {} (high={}, ok={})",
        value,
        enabled,
        ok
    );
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

    // 平滑电平与噪声底（块级 32ms），用于非播放窗口的语音增益门限。
    let mut level = UPLOAD_LEVEL_X10.load(Ordering::Relaxed) as f32 / 10.0;
    level = level * 0.70 + rms * 0.30;
    UPLOAD_LEVEL_X10.store((level * 10.0) as u32, Ordering::Relaxed);
    let mut slow = UPLOAD_SLOW_X10.load(Ordering::Relaxed) as f32 / 10.0;
    slow = slow * 0.90 + rms * 0.10;
    UPLOAD_SLOW_X10.store((slow * 10.0) as u32, Ordering::Relaxed);
    let mut floor = UPLOAD_NOISE_FLOOR_X10.load(Ordering::Relaxed) as f32 / 10.0;
    let gain = if playing {
        // 播放期间 libace 后 AEC 残余约 60~130 RMS，远低于真人正常说话（实测唤醒应答期间
        // 正常音量说话约 180~400 RMS）。v1.4.32 把 180~420 几乎压掉，导致用户按正常习惯
        // 在“我在，你说”/TTS 播放期间接着说指令时被当成残余回声静音，只有大声喊才通过。
        // 这里只在残余底噪水平静音，越过动态门限后的真人语音走与普通说话相同的 AGC，
        // 既保留提示音/播报期间插话，又不放大残余回声。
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
    } else {
        // 非播放期：慢包络整句门控 + 句内平滑包络 AGC。
        // v1.4.42 实测教训：用 0.5/0.5 快包络 + 低门限会把 1~2 个块的噪声尖峰当成语音，
        // 空闲时每隔几秒误开一次门并放大底噪到 1500~2000，云端 VAD 长时间得不到静音，
        // 整段会话既不返回 STT，最后只回一句“好像没人理我了”。
        // 改为 0.9/0.1 慢包络（约 160~320ms 窗）：环境底噪 170~200 时慢包络稳定在 180~210，
        // 单/双块 300~450 的噪声尖峰拉不动慢包络；正常语音（块 350~700 连续 0.5s 以上）
        // 可在 3 块≈96ms 内把慢包络推过 1.45×底噪并起始。
        // 句内保持门限 1.20×底噪（或单块 >1.75×底噪），拖尾 24 块≈768ms；
        // 加上慢包络自身衰减，句末总拖尾约 0.9~1.3s 后回到 0.02 近静音，
        // 足以跨过词间停顿不切碎整句，同时随后给云端 VAD 明确断句静音。
        let hang0 = VOICE_HANG.load(Ordering::Relaxed);
        let mut floor_now = floor;
        if hang0 == 0 && rms < floor_now * 1.35 {
            floor_now = (floor_now * 0.95 + rms * 0.05).clamp(120.0, 360.0);
            floor = floor_now;
            UPLOAD_NOISE_FLOOR_X10.store((floor * 10.0) as u32, Ordering::Relaxed);
        }
        let start_gate = (floor_now * 1.45).max(240.0);
        let hold_gate = (floor_now * 1.20).max(205.0);
        let hold_peak = (floor_now * 1.75).max(300.0);
        let mut hang = hang0;
        let mut armed = VOICE_ARMED.load(Ordering::Relaxed) != 0;
        if armed {
            if slow >= hold_gate || rms >= hold_peak {
                hang = 24;
            } else if hang > 0 {
                hang -= 1;
            }
            if hang == 0 {
                armed = false;
                VOICE_ARMED.store(0, Ordering::Relaxed);
                VOICE_START_HITS.store(0, Ordering::Relaxed);
                log::info!(
                    "[gate] end rms={:.0} slow={:.0} floor={:.0}",
                    rms, slow, floor_now
                );
            }
        } else {
            if slow >= start_gate {
                let hits = VOICE_START_HITS.load(Ordering::Relaxed) + 1;
                VOICE_START_HITS.store(hits, Ordering::Relaxed);
                if hits >= 3 {
                    armed = true;
                    hang = 24;
                    VOICE_ARMED.store(1, Ordering::Relaxed);
                    VOICE_START_HITS.store(0, Ordering::Relaxed);
                    log::info!(
                        "[gate] start rms={:.0} slow={:.0} floor={:.0}",
                        rms, slow, floor_now
                    );
                }
            } else {
                VOICE_START_HITS.store(0, Ordering::Relaxed);
            }
        }
        VOICE_HANG.store(hang, Ordering::Relaxed);
        if armed && hang > 0 {
            // level 是 0.7/0.3 平滑后的包络，用它算增益避免逐块瞬变造成调制失真。
            let agc = (UPLOAD_TARGET_RMS / level.max(1.0)).clamp(1.0, UPLOAD_MAX_GAIN);
            let cur = UPLOAD_AGC_GAIN_X10.load(Ordering::Relaxed) as f32 / 10.0;
            let next = if agc > cur {
                cur * 0.50 + agc * 0.50
            } else {
                cur * 0.80 + agc * 0.20
            }
            .clamp(1.0, UPLOAD_MAX_GAIN);
            UPLOAD_AGC_GAIN_X10.store((next * 10.0) as u32, Ordering::Relaxed);
            // 连续软衰减：句内按慢包络相对底噪的比例平滑输出（音节间隙只衰减几 dB，不切零），
            // 句末慢包络回落到约 1.05×底噪时平滑压到 0.02，约 0.6s 内给云端干净静音。
            let vf = ((slow - floor_now * 1.05) / (floor_now * 0.55)).clamp(0.02, 1.0);
            next * vf
        } else {
            UPLOAD_AGC_GAIN_X10.store(10, Ordering::Relaxed);
            UPLOAD_IDLE_GAIN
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

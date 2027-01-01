//! 原厂 alispeech wku 本地唤醒配置与事件定义。
//!
//! 方糖 C1（MT8516，固件 2.16.0）自带原厂 `libwakeup_sync_api.so` + wku 模型，
//! 由 [`crate::wku`] 通过 C shim 加载，本地直接识别原厂唤醒词“天猫精灵 / 你好天猫”
//! 以及同模型的本地控制词（音量、退出、暂停、打开/关闭等），不再启动外置
//! sherpa_kws 进程，也不再依赖 dsnoop 共享采集。

use serde::{Deserialize, Serialize};

fn default_wake_json() -> String {
    // 与真机验证过的 /tmp/wake10.json 一致：原厂 wku 固定词表，拼音需使用带同音变体
    // 的规范串（`x|y` 形式），阈值来自 wku_get_threshhold 实测。
    r#"{"wakeup_words_arr":["ni|li hao tian|ting mao","tian|ting mao jing|jin|jian ling|lin|ning|lian|nian","da kai","guan|gun bi","jing|jin|jian ling|lin|ning|lian|nian tui chu|cu","jing|jin|jian ling|lin|ning|lian|nian zan|zhan ting","sheng|shen yin|ying da yi dian","sheng|shen yin|ying xiao yi dian","xia yi shou","xia yi ge"],"thresh_arr":[0.85,0.85,0.6,0.6,0.53,0.53,0.47,0.47,0.8,0.8]}"#
        .to_string()
}
fn default_res_path() -> String {
    "/usr/lib/smartbox/alispeech/wku.v6.0.3.0723.c1.bin".to_string()
}
fn default_libace_path() -> String {
    "/data/smartbox/alispeech/libace.so".to_string()
}
fn default_capture_device() -> String {
    "dsnoop_16".to_string()
}
fn default_listen_mode() -> String {
    "auto".to_string()
}
fn default_wake_word() -> String {
    "天猫精灵".to_string()
}

/// 语音唤醒配置（对应 config.toml / xiaozhi_config.json 的 [wakeword] 段）。
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct WakeWordConfig {
    /// 是否启用原厂 wku 本地唤醒（等价于严格门控：未命中不上传音频）
    pub enabled: bool,
    /// 唤醒词显示名（仅日志/兼容字段）
    pub wake_word: String,
    /// 唤醒后发给小智服务端的 listen mode：auto 或 manual
    pub listen_mode: String,
    /// 原厂 wku 模型路径
    pub wku_res_path: String,
    /// 原厂 libace 路径（传给 wku_new 的 init_json.libace_path）
    pub wku_libace_path: String,
    /// WKU 采集设备：原厂 2.16 的 `dsnoop_16`（系统 alsa.conf 定义，16kHz/4ch/S32_LE）。
    /// 旧配置的 `hw:0,1` / `genie_tdm` / `genie_cap` 会在录音线程中自动改用 `dsnoop_16`。
    pub wku_capture_device: String,
    /// 传给 wku_start 的词表/阈值 JSON
    pub wku_wake_json: String,
}

impl Default for WakeWordConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            wake_word: default_wake_word(),
            listen_mode: default_listen_mode(),
            wku_res_path: default_res_path(),
            wku_libace_path: default_libace_path(),
            wku_capture_device: default_capture_device(),
            wku_wake_json: default_wake_json(),
        }
    }
}

/// 唤醒/本地控制事件（由 wku.rs 回调解析，主循环收到后交给 CoreController）。
#[derive(Debug, Clone)]
pub struct WakeEvent {
    /// 规范化拼音，如 "tian mao jing ling" / "sheng yin da yi dian"
    pub pinyin: String,
    /// 中文显示名，如 "天猫精灵" / "声音大一点"
    pub phrase: String,
    /// wku 打分
    pub score: f32,
}

impl WakeEvent {
    /// 是否为开启聆听的主动唤醒词（或本地“打开”指令）
    pub fn is_active_wake(&self) -> bool {
        matches!(
            self.pinyin.as_str(),
            "tian mao jing ling" | "ni hao tian mao" | "da kai"
        )
    }
}

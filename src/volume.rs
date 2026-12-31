//! 外放音量控制（Tmall Genie C1: tas5751 Master Volume 0-100）。
//!
//! 实体按键和语音 MCP 工具共用这里的逻辑，避免两边各自维护音量状态。

use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};

const DEFAULT_VOLUME: i32 = 40;

/// 最近一次非零音量，用于静音后恢复。
static LAST_NONZERO: AtomicI32 = AtomicI32::new(0);

/// 读取当前音量；amixer 失败或输出无法解析时返回 None。
pub fn try_get_volume() -> Option<i32> {
    let out = Command::new("amixer")
        .args(["-c", "0", "cget", "name=tas5751 Master Volume"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    // 注意：能力行里也有 ",values=1,min=..."，必须取最后一处（实际值行 ": values=N"）
    let pos = s.rfind("values=")?;
    let rest = &s[pos + 7..];
    let digits: String = rest.chars().skip_while(|c| c.is_whitespace()).take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<i32>().ok().map(|v| v.clamp(0, 100))
}

pub fn get_volume() -> i32 {
    try_get_volume().unwrap_or(DEFAULT_VOLUME)
}

pub fn set_volume(vol: i32) -> bool {
    let vol = vol.clamp(0, 100);
    if vol > 0 {
        LAST_NONZERO.store(vol, Ordering::Relaxed);
    }
    let vol_str = vol.to_string();
    let ok = Command::new("amixer")
        .args(["-c", "0", "cset", "name=tas5751 Master Volume", vol_str.as_str()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        log::info!("Volume -> {}%", vol);
    } else {
        log::warn!("Failed to set tas5751 Master Volume -> {}%", vol);
    }
    ok
}

/// 在当前音量基础上增减（自动 0-100 截断）。
pub fn adjust_volume(delta: i32) -> i32 {
    let cur = get_volume();
    if cur > 0 {
        LAST_NONZERO.store(cur, Ordering::Relaxed);
    }
    let target = (cur + delta).clamp(0, 100);
    set_volume(target);
    target
}

pub fn mute() -> i32 {
    let cur = get_volume();
    if cur > 0 {
        LAST_NONZERO.store(cur, Ordering::Relaxed);
    }
    set_volume(0);
    0
}

pub fn unmute() -> i32 {
    let last = LAST_NONZERO.load(Ordering::Relaxed);
    let target = if last > 0 { last } else { DEFAULT_VOLUME };
    set_volume(target);
    target
}

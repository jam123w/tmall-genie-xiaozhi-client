//! 实体按键支持（MT8516 方糖 C1）。
//!
//! 实测按键事件来自 `/dev/input/event1`（as9050），共 3 个键：
//!   - code 110: 音量+
//!   - code 111: 音量-
//!   - code 112: 麦克风静音键（隐私静音，不是外放静音）
//! `/dev/input/event0`（mtk-kpd）保留 115/114/113 兜底。

use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use crate::volume;

const INPUT_EVENT_SIZE: usize = 16;
const KEY_MUTE_DEFAULT: u16 = 113;
const KEY_VOLUMEDOWN_DEFAULT: u16 = 114;
const KEY_VOLUMEUP_DEFAULT: u16 = 115;
// 原厂 as9050 按键驱动（event1）上报的自定义键值
const KEY_VOLUMEUP_AS9050: u16 = 110;
const KEY_VOLUMEDOWN_AS9050: u16 = 111;
const KEY_MUTE_AS9050: u16 = 112;

/// 麦克风隐私静音状态（物理静音键切换）。
static MIC_MUTED: AtomicBool = AtomicBool::new(false);

pub fn is_mic_muted() -> bool {
    MIC_MUTED.load(Ordering::Relaxed)
}

fn toggle_mic_mute() {
    let muted = !MIC_MUTED.load(Ordering::Relaxed);
    MIC_MUTED.store(muted, Ordering::Relaxed);
    crate::led::set_mic_muted(muted);
    log::info!(
        "Mute button: microphone {}",
        if muted { "MUTED" } else { "unmuted" }
    );
}

fn handle_key(code: u16) {
    log::info!("Button raw code={}", code);
    match code {
        KEY_VOLUMEUP_AS9050 | KEY_VOLUMEUP_DEFAULT => {
            let v = volume::adjust_volume(5);
            log::info!("Button VOL+ -> {}%", v);
        }
        KEY_VOLUMEDOWN_AS9050 | KEY_VOLUMEDOWN_DEFAULT => {
            let v = volume::adjust_volume(-5);
            log::info!("Button VOL- -> {}%", v);
        }
        KEY_MUTE_AS9050 | KEY_MUTE_DEFAULT => toggle_mic_mute(),
        _ => {}
    }
}

fn listen(dev: &str) -> std::io::Result<()> {
    let mut file = File::open(dev)?;
    log::info!("Buttons: listening on {} (vol+/vol-/mute)", dev);
    let mut buf = [0u8; INPUT_EVENT_SIZE];
    loop {
        file.read_exact(&mut buf)?;
        // struct input_event (32-bit ARM, little-endian):
        // timeval(8 bytes) + type(u16 @8) + code(u16 @10) + value(i32 @12)
        let ev_type = u16::from_le_bytes([buf[8], buf[9]]);
        let code = u16::from_le_bytes([buf[10], buf[11]]);
        let value = i32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        if ev_type != 1 || value != 1 {
            continue; // EV_KEY press only（重复/抬起不重复调音量）
        }
        handle_key(code);
    }
}

pub fn start() {
    std::thread::Builder::new()
        .name("buttons".into())
        .spawn(|| {
            for dev in ["/dev/input/event1", "/dev/input/event0"] {
                match listen(dev) {
                    Ok(()) => {}
                    Err(e) => {
                        log::warn!("Buttons: {} unavailable: {}", dev, e);
                    }
                }
            }
        })
        .ok();
}

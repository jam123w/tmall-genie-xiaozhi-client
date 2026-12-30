//! 实体音量键支持（MT8516 方糖: /dev/input/event0 = mtk-kpd）
//!
//! KEY_VOLUMEUP(115) / KEY_VOLUMEDOWN(114) 调整 tas5751 Master Volume，
//! KEY_MUTE(113) 在静音与上次音量之间切换。

use std::fs::File;
use std::io::Read;
use std::process::Command;

const INPUT_EVENT_SIZE: usize = 16;
const KEY_MUTE: u16 = 113;
const KEY_VOLUMEDOWN: u16 = 114;
const KEY_VOLUMEUP: u16 = 115;

fn set_volume(vol: i32) -> bool {
    let vol = vol.clamp(0, 100);
    // 部分 amixer 版本接受 cset name='...' 写法，BusyBox 环境同样可用
    let vol_str = vol.to_string();
    let ok = Command::new("amixer")
        .args([
            "-c",
            "0",
            "cset",
            "name=tas5751 Master Volume",
            vol_str.as_str(),
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        log::info!("Volume key: tas5751 Master Volume -> {}", vol);
    } else {
        log::warn!("Volume key: failed to set tas5751 Master Volume -> {}", vol);
    }
    ok
}

fn get_volume() -> i32 {
    let out = Command::new("amixer")
        .args(["-c", "0", "cget", "name=tas5751 Master Volume"])
        .output();
    if let Ok(o) = out {
        let s = String::from_utf8_lossy(&o.stdout);
        if let Some(pos) = s.find("values=") {
            let rest = &s[pos + 7..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(v) = digits.parse::<i32>() {
                return v.clamp(0, 100);
            }
        }
    }
    40
}

pub fn start() {
    std::thread::Builder::new()
        .name("buttons".into())
        .spawn(|| {
            let mut file = match File::open("/dev/input/event0") {
                Ok(f) => f,
                Err(e) => {
                    log::warn!("Buttons: cannot open /dev/input/event0: {}", e);
                    return;
                }
            };
            log::info!("Buttons: listening on /dev/input/event0 (vol+/vol-/mute)");
            let mut vol = get_volume();
            let mut last_nonzero = if vol > 0 { vol } else { 40 };
            let mut buf = [0u8; INPUT_EVENT_SIZE];
            loop {
                if let Err(e) = file.read_exact(&mut buf) {
                    log::warn!("Buttons: read error: {}", e);
                    break;
                }
                // struct input_event (32-bit ARM, little-endian):
                // timeval(8 bytes) + type(u16 @8) + code(u16 @10) + value(i32 @12)
                let ev_type = u16::from_le_bytes([buf[8], buf[9]]);
                let code = u16::from_le_bytes([buf[10], buf[11]]);
                let value = i32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
                if ev_type != 1 || (value != 1 && value != 2) {
                    continue; // EV_KEY press or repeat only
                }
                match code {
                    KEY_VOLUMEUP => {
                        vol = (vol + 5).min(100);
                        if vol > 0 {
                            last_nonzero = vol;
                        }
                        set_volume(vol);
                    }
                    KEY_VOLUMEDOWN => {
                        vol = (vol - 5).max(0);
                        if vol > 0 {
                            last_nonzero = vol;
                        }
                        set_volume(vol);
                    }
                    KEY_MUTE => {
                        if vol > 0 {
                            last_nonzero = vol;
                            vol = 0;
                        } else {
                            vol = last_nonzero.max(5);
                        }
                        set_volume(vol);
                    }
                    _ => {}
                }
            }
        })
        .ok();
}

//! 实体音量键支持（MT8516 方糖: /dev/input/event0 = mtk-kpd）
//!
//! KEY_VOLUMEUP(115) / KEY_VOLUMEDOWN(114) 调整 tas5751 Master Volume，
//! KEY_MUTE(113) 在静音与上次音量之间切换。

use std::fs::File;
use std::io::Read;
use crate::volume;

const INPUT_EVENT_SIZE: usize = 16;
const KEY_MUTE: u16 = 113;
const KEY_VOLUMEDOWN: u16 = 114;
const KEY_VOLUMEUP: u16 = 115;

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
                        volume::adjust_volume(5);
                    }
                    KEY_VOLUMEDOWN => {
                        volume::adjust_volume(-5);
                    }
                    KEY_MUTE => {
                        if volume::get_volume() > 0 {
                            volume::mute();
                        } else {
                            volume::unmute();
                        }
                    }
                    _ => {}
                }
            }
        })
        .ok();
}

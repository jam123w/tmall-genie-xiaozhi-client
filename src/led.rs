//! 机身状态灯控制。
//!
//! 原厂方糖 C1（MT8516）的状态灯由 PWM 驱动通过
//! `/sys/devices/platform/soc/11008000.pwm/ali_pwm` 控制：
//! 每次向该节点写入 3 个字节（RGB 0-255）即可设置颜色。
//! 全 0 熄灭；这里用白色作为“唤醒/聆听中”的提示，颜色通道顺序
//! 与具体硬件无关。

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

const ALI_PWM_PATH: &str = "/sys/devices/platform/soc/11008000.pwm/ali_pwm";
/// 唤醒/聆听时的灯色（三通道同值，RGB 顺序不影响观感）。
const LED_COLOR_ON: [u8; 3] = [180, 180, 180];
/// 麦克风静音时的指示灯颜色（红）。
// 实测该 PWM 节点通道顺序为 B-R-G：
//   [255,0,0] -> 蓝；[0,0,255] -> 绿；所以红色是 [0,255,0]。
const LED_COLOR_MUTE: [u8; 3] = [0, 255, 0];
const LED_COLOR_OFF: [u8; 3] = [0, 0, 0];

static LAST_ON: AtomicBool = AtomicBool::new(false);
/// 麦克风隐私静音时强制点亮状态灯（与原厂静音指示灯一致）。
static MIC_MUTED: AtomicBool = AtomicBool::new(false);
static STATUS_ON: AtomicBool = AtomicBool::new(false);

/// 设置状态灯。失败只记录日志，不影响主流程。
pub fn set(on: bool) {
    STATUS_ON.store(on, Ordering::Relaxed);
    apply();
}

/// 物理静音键切换时更新静音指示灯。
pub fn set_mic_muted(muted: bool) {
    MIC_MUTED.store(muted, Ordering::Relaxed);
    apply();
}

fn apply() {
    let muted = MIC_MUTED.load(Ordering::Relaxed);
    let on = STATUS_ON.load(Ordering::Relaxed) || muted;
    let color = if muted {
        LED_COLOR_MUTE
    } else if STATUS_ON.load(Ordering::Relaxed) {
        LED_COLOR_ON
    } else {
        LED_COLOR_OFF
    };
    let result = OpenOptions::new()
        .write(true)
        .open(ALI_PWM_PATH)
        .and_then(|mut file| file.write_all(&color));

    let changed = LAST_ON.swap(on, Ordering::Relaxed) != on;
    match result {
        Ok(()) => {
            if changed {
                log::info!(
                    "Status LED -> {}",
                    if muted { "red (mic muted)" } else if on { "on" } else { "off" }
                );
            }
        }
        Err(e) => {
            log::warn!("Failed to set status LED ({}): {}", if on { "on" } else { "off" }, e);
        }
    }
}

pub fn on() {
    set(true);
}

pub fn off() {
    set(false);
}

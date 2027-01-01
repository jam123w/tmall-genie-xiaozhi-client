//! 原厂 MTK 蓝牙栈控制（通过 libmtk_bt_service_client.so 的 RPC 接口）。
//!
//! 设备不是 BlueZ，而是原厂 6627_btservice + MTK bluedroid/middleware 私有栈；
//! 这里只封装“打开蓝牙 / 进入蓝牙配对（可发现）/ 关闭蓝牙”三个本地动作。

use std::ffi::c_int;

unsafe extern "C" {
    fn bt_shim_init() -> c_int;
    fn bt_shim_set_enabled(on: c_int) -> c_int;
    fn bt_shim_enter_pairing_mode() -> c_int;
    fn bt_shim_get_power_status(out: *mut u8) -> c_int;
    fn bt_shim_query_power() -> c_int;
    fn bt_shim_query_mode() -> c_int;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BluetoothCommand {
    On,
    Off,
    Pairing,
}

impl BluetoothCommand {
    pub fn label(self) -> &'static str {
        match self {
            Self::On => "打开蓝牙",
            Self::Off => "关闭蓝牙",
            Self::Pairing => "打开蓝牙配对",
        }
    }
}

fn rc_message(name: &str, rc: c_int) -> String {
    format!("{} failed (rc={})", name, rc)
}

/// 在后台线程启动时预热 MTK RPC 客户端，避免第一次语音命令卡顿。
pub fn prewarm() {
    let rc = unsafe { bt_shim_init() };
    if rc != 0 {
        log::warn!(
            "Bluetooth prewarm failed (rc={}); check 6627_btservice and MTK BT libs",
            rc
        );
    } else {
        log::info!("Bluetooth MTK client prewarmed");
    }
}

/// 执行一个蓝牙控制命令（阻塞式 RPC，调用方应放在独立线程）。
pub fn execute(cmd: BluetoothCommand) -> Result<(), String> {
    // 预热尚未完成时也可在这里补齐初始化。
    let _ = unsafe { bt_shim_init() };
    let before_power = unsafe { bt_shim_query_power() };
    let before_mode = unsafe { bt_shim_query_mode() };
    log::info!(
        "Bluetooth state before '{}': power={}, mode={}",
        cmd.label(),
        before_power,
        before_mode
    );
    let result = match cmd {
        BluetoothCommand::On => {
            let rc = unsafe { bt_shim_set_enabled(1) };
            if rc != 0 {
                Err(rc_message("bluetooth on", rc))
            } else {
                Ok(())
            }
        }
        BluetoothCommand::Off => {
            let rc = unsafe { bt_shim_set_enabled(0) };
            if rc != 0 {
                Err(rc_message("bluetooth off", rc))
            } else {
                Ok(())
            }
        }
        BluetoothCommand::Pairing => {
            let rc = unsafe { bt_shim_enter_pairing_mode() };
            if rc != 0 {
                Err(rc_message("bluetooth pairing mode", rc))
            } else {
                Ok(())
            }
        }
    };
    let after_power = unsafe { bt_shim_query_power() };
    let after_mode = unsafe { bt_shim_query_mode() };
    log::info!(
        "Bluetooth state after '{}': power={}, mode={}, result={:?}",
        cmd.label(),
        after_power,
        after_mode,
        result
    );
    result
}

/// 查询当前电源状态（0/1），用于调试日志或后续 MCP 工具。
#[allow(dead_code)]
pub fn power_status() -> Result<u8, String> {
    let mut st = 0xffu8;
    let rc = unsafe { bt_shim_get_power_status(&mut st) };
    if rc != 0 {
        return Err(rc_message("bluetooth power status", rc));
    }
    Ok(st)
}

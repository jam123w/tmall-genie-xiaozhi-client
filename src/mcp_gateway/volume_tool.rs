//! 内置语音音量工具：让云端大模型可以通过 MCP 调用调节本机外放音量。

use async_trait::async_trait;
use serde_json::{json, Value};

use super::tool::McpTool;
use crate::volume;

pub struct SetVolumeTool;

#[async_trait]
impl McpTool for SetVolumeTool {
    fn name(&self) -> &str {
        "set_volume"
    }

    fn description(&self) -> &str {
        "调节音箱外放音量。用户说“音量大一点/小一点”“音量调到50”“静音/取消静音”时调用。"
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "volume": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 100,
                    "description": "目标音量百分比 0-100"
                },
                "delta": {
                    "type": "integer",
                    "description": "相对当前音量增减，例如 10 或 -10"
                },
                "action": {
                    "type": "string",
                    "enum": ["up", "down", "mute", "unmute", "max", "min", "set"],
                    "description": "up 调大一点、down 调小一点、mute 静音、unmute 取消静音、max 最大、min 最小、set 设为 volume"
                },
                "mute": {
                    "type": "boolean",
                    "description": "true 静音，false 取消静音"
                }
            }
        })
    }

    async fn call(&self, params: Value) -> Result<Value, String> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let volume_param = params.get("volume").and_then(|v| v.as_i64());
        let delta_param = params.get("delta").and_then(|v| v.as_i64());
        let mute_param = params.get("mute").and_then(|v| v.as_bool());

        let message = tokio::task::spawn_blocking(move || -> Result<String, String> {
            // 优先处理静音/取消静音
            if let Some(true) = mute_param {
                volume::mute();
                return Ok("已静音".to_string());
            }
            if let Some(false) = mute_param {
                let v = volume::unmute();
                return Ok(format!("已取消静音，当前音量 {}%", v));
            }

            if let Some(v) = volume_param {
                let target = v.clamp(0, 100) as i32;
                if !volume::set_volume(target) {
                    return Err("amixer 设置音量失败".to_string());
                }
                return Ok(format!("音量已设置为 {}%", target));
            }

            if let Some(d) = delta_param {
                let target = volume::adjust_volume(d.clamp(-100, 100) as i32);
                return Ok(format!("音量已调整为 {}%", target));
            }

            match action.as_str() {
                "mute" => {
                    volume::mute();
                    Ok("已静音".to_string())
                }
                "unmute" => {
                    let v = volume::unmute();
                    Ok(format!("已取消静音，当前音量 {}%", v))
                }
                "up" | "louder" | "increase" => {
                    let v = volume::adjust_volume(10);
                    Ok(format!("音量已调大到 {}%", v))
                }
                "down" | "quieter" | "decrease" => {
                    let v = volume::adjust_volume(-10);
                    Ok(format!("音量已调小到 {}%", v))
                }
                "max" => {
                    volume::set_volume(100);
                    Ok("音量已调到最大 100%".to_string())
                }
                "min" => {
                    volume::set_volume(0);
                    Ok("音量已调到最小 0%".to_string())
                }
                "set" => Err("action=set 时需要同时提供 volume 参数".to_string()),
                _ => Err("缺少音量参数，请提供 volume、delta、action 或 mute".to_string()),
            }
        })
        .await
        .map_err(|e| format!("音量任务执行失败: {}", e))??;

        Ok(json!(message))
    }
}

/// 查询当前外放音量，供语音提问“现在音量多少”时使用。
pub struct GetVolumeTool;

#[async_trait]
impl McpTool for GetVolumeTool {
    fn name(&self) -> &str {
        "get_volume"
    }

    fn description(&self) -> &str {
        "获取音箱当前外放音量百分比。用户问“现在音量多少”“音量多大”“是不是静音了”时调用。"
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    async fn call(&self, _params: Value) -> Result<Value, String> {
        let current = tokio::task::spawn_blocking(volume::try_get_volume)
            .await
            .map_err(|e| format!("读取音量任务失败: {}", e))?;
        match current {
            Some(v) => Ok(json!(v.to_string())),
            None => Err("读取失败".to_string()),
        }
    }
}

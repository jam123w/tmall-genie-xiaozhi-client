use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::audio_bridge::MusicRequest;

/// 设备端播放工具：云端音乐 MCP 选歌后会让大模型调用
/// `self.music.play_url(url, title, artist)`，这里把播放请求送回控制主循环，
/// 等本轮云端 TTS（“这首《xx》来啦”）结束后再开始放歌，避免两路声音叠加。
pub struct MusicPlayUrlTool {
    tx: UnboundedSender<MusicRequest>,
}

impl MusicPlayUrlTool {
    pub fn new(tx: UnboundedSender<MusicRequest>) -> Self {
        Self { tx }
    }
}

#[async_trait]
impl super::tool::McpTool for MusicPlayUrlTool {
    fn name(&self) -> &str {
        "self.music.play_url"
    }

    fn description(&self) -> &str {
        "播放网络音乐。用户点歌或从歌单选择歌曲后调用，传入音乐 MCP 返回的 url、title、artist。"
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "音乐 MCP 返回的歌曲播放 URL"
                },
                "title": {
                    "type": "string",
                    "description": "歌曲标题（可包含歌手）"
                },
                "artist": {
                    "type": "string",
                    "description": "歌手名"
                }
            },
            "required": ["url"]
        })
    }

    async fn call(&self, params: Value) -> Result<Value, String> {
        let url = params
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if url.is_empty() {
            return Err("缺少 url 参数".to_string());
        }
        let title = params
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("未知歌曲")
            .to_string();
        let artist = params
            .get("artist")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        let request = MusicRequest {
            url: url.to_string(),
            title: title.clone(),
            artist,
        };
        self.tx
            .send(request)
            .map_err(|e| format!("音乐播放请求无法送达主循环: {}", e))?;
        Ok(json!(format!("正在准备播放《{}》", title)))
    }
}

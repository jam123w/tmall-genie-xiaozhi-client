pub mod config;
pub mod music_tool;
pub mod protocol;
pub mod server;
pub mod tool;
pub mod volume_tool;

pub use config::ExternalToolConfig;
pub use server::McpServer;

use crate::audio_bridge::MusicRequest;
use music_tool::MusicPlayUrlTool;
use tool::DynamicTool;
use tokio::sync::mpsc::UnboundedSender;
use volume_tool::{GetVolumeTool, SetVolumeTool};

pub fn init_mcp_gateway(
    configs: Vec<ExternalToolConfig>,
    music_tx: UnboundedSender<MusicRequest>,
) -> McpServer {
    let mut server = McpServer::new();
    // 内置语音音量工具，直接控制 tas5751 外放音量。
    server.register_tool(Box::new(SetVolumeTool));
    server.register_tool(Box::new(GetVolumeTool));
    // 音乐 MCP 选歌后由云端调用此设备工具播放 URL。
    server.register_tool(Box::new(MusicPlayUrlTool::new(music_tx)));
    for config in configs {
        let tool_name = config.name.clone();
        let tool = DynamicTool::new(config);
        server.register_tool(Box::new(tool));
        log::info!("Registered MCP Tool: {}", tool_name);
    }
    server
}

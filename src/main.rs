mod activation;
mod audio;
mod audio_bridge;
mod bt;
mod buttons;
mod config;
mod controller;
mod gui_bridge;
mod led;
mod mcp_gateway;
mod mqtt_transport;
mod orig_fespl;
mod net_link;
mod protocol;
mod state_machine;
mod timer;
mod volume;
mod wakeword;
mod wifi_provision;
mod wku;

use audio_bridge::{AudioBridge, AudioEvent, MusicRequest};
use config::Config;
use controller::CoreController;
use gui_bridge::{GuiBridge, GuiEvent};

use mac_address::get_mac_address;
use net_link::{NetCommand, NetEvent, NetLink};
use wakeword::WakeEvent;
use std::sync::Arc;
use tokio::signal;
use tokio::sync::mpsc;
use uuid::Uuid;
use crate::mcp_gateway::init_mcp_gateway;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 原厂前端探测模式：不进入正常语音链路，仅用于验证 libaiengine/core_fespl。
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("--probe-orig-fespl") {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
        return orig_fespl::probe_cli(&args[2..]);
    }

    // 初始化日志
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format(|buf, record| {
            use std::io::Write;
            writeln!(
                buf,
                "[{} {:<5}] {}",
                buf.timestamp(),
                record.level(),
                record.args()
            )
        })
        .init();

    // 启动先确保状态灯熄灭，避免沿用原厂程序留下/上次异常退出时的亮灯状态。
    led::off();

    // 后台预热原厂 MTK 蓝牙 RPC 客户端，供“打开蓝牙 / 打开蓝牙配对 / 关闭蓝牙”本地指令使用。
    std::thread::spawn(|| {
        crate::bt::prewarm();
    });

    // 加载配置（若不存在则根据编译时默认生成并持久化）
    let mut config = Config::load_or_create()?;

    // 立即进行严格校验 (Fail Fast)
    if let Err(e) = config.validate() {
        log::error!("🛑 程序启动失败：{}", e);
        std::process::exit(1);
    }

    // 设备id和客户端id的处理
    let mut config_dirty = false;
    if config.device_id == "unknown-device" {
        config.device_id = match get_mac_address() {
            Ok(Some(mac)) => mac.to_string().to_lowercase(),
            _ => Uuid::new_v4().to_string(),
        };
        config_dirty = true;
    }

    if config.client_id == "unknown-client" {
        config.client_id = Uuid::new_v4().to_string();
        log::info!("Generated new Client ID: {}", config.client_id);
        config_dirty = true;
    }

    if config_dirty {
        if let Err(e) = config.save() {
            log::error!("Failed to persist updated config: {}", e);
        }
    }

    // WiFi 配网：未连接时启动本地配网门户（需 wifi.enabled = true）
    if let Err(e) = wifi_provision::ensure_connected(&config.wifi).await {
        log::error!("WiFi 配网未完成: {:#}", e);
    }

    // 初始化 MCP Gateway 工具箱
    let mcp_configs = if config.mcp.enabled {
        log::info!("MCP Gateway is enabled. Loaded {} tools from configuration.", config.mcp.tools.len());
        config.mcp.tools.clone()
    } else {
        log::info!("MCP Gateway is disabled.");
        vec![]
    };

    // 设备侧音乐播放工具 -> 控制主循环（与云端 TTS 状态协同，避免重叠出声）
    let (tx_music, mut rx_music) = mpsc::unbounded_channel::<MusicRequest>();

    let mcp_server = Arc::new(init_mcp_gateway(mcp_configs, tx_music));

    // 创建通道，用于组件间通信
    // 事件通道
    let (tx_net_event, mut rx_net_event) = mpsc::channel::<NetEvent>(100);

    // 命令通道
    let (tx_net_cmd, rx_net_cmd) = mpsc::channel::<NetCommand>(100);

    // 音频进程通道
    let (tx_audio_event, mut rx_audio_event) = mpsc::channel::<AudioEvent>(100);

    // GUI进程通道
    let (tx_gui_event, mut rx_gui_event) = mpsc::channel::<GuiEvent>(100);

    // 启动GUI桥，与GUI进程通信，优先启动，用于播报激活状态或者激活码
    let gui_bridge = Arc::new(GuiBridge::new(&config, tx_gui_event).await?);
    // clone一份，用于异步任务，还要用原始的gui_bridge在主循环中发送消息
    let gui_bridge_clone = gui_bridge.clone();
    tokio::spawn(async move {
        if let Err(e) = gui_bridge_clone.run().await {
            log::error!("GuiBridge error: {}", e);
        }
    });

    // 在启动 NetLink 前检查激活
    loop {
        match activation::check_device_activation(&config).await {
            activation::ActivationResult::Activated => {
                log::info!("Device is activated. Starting WebSocket...");
                if let Err(e) = gui_bridge
                    .send_message(r#"{"type":"toast", "text":"设备已激活"}"#)
                    .await
                {
                    log::error!("Failed to send GUI message: {}", e);
                }
                break; // 跳出循环，继续下面的 NetLink 启动
            }
            activation::ActivationResult::NeedActivation(code) => {
                log::info!("Device NOT activated. Code: {}", code);

                // GUI 显示验证码
                let gui_msg = format!(r#"{{"type":"activation", "code":"{}"}}"#, code);
                if let Err(e) = gui_bridge.send_message(&gui_msg).await {
                    log::error!("Failed to send GUI message: {}", e);
                }

                // TTS 播报
                // 如果支持的话，可以设置在这里
                // audio_bridge.speak_text(format!("请在手机输入验证码 {}", code)).await;

                // 等待几秒再轮询
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
            }
            activation::ActivationResult::Error(e) => {
                log::error!("Activation check error: {}. Retrying in 5s...", e);
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
            }
        }
    }

    // 启动网络链接，与小智服务器通信
    let net_link = NetLink::new(config.clone(), tx_net_event, rx_net_cmd, mcp_server);
    tokio::spawn(async move {
        net_link.run().await;
    });

    // 语音唤醒/本地控制词：原厂 wku 引擎在音频采集线程内回调，通过该 channel 通知主循环
    let (tx_wake_event, mut rx_wake_event) = mpsc::unbounded_channel::<WakeEvent>();

    // 实体音量键线程（/dev/input/event0）
    buttons::start();

    // 启动音频桥（内置音频系统 + 原厂 wku 双麦前端，无需外部 KWS 进程）
    let audio_bridge = Arc::new(AudioBridge::start(&config, tx_audio_event, tx_wake_event.clone())?);

    // 初始化控制器
    let mut controller = CoreController::new(
        config.clone(),
        tx_net_cmd,
        audio_bridge,
        gui_bridge,
    );

    log::info!("Xiaozhi Core Started. Entering Event Loop...");

    let mut tick_timer = tokio::time::interval(tokio::time::Duration::from_millis(100));
    tick_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = signal::ctrl_c() => {
                log::info!("Received Ctrl+C, shutting down...");
                break;
            }
            _ = tick_timer.tick() => controller.tick().await,
            Some(event) = rx_net_event.recv() => controller.handle_net_event(event).await,
            Some(event) = rx_audio_event.recv() => controller.handle_audio_event(event).await,
            Some(event) = rx_gui_event.recv() => controller.handle_gui_event(event).await,
            Some(event) = rx_wake_event.recv() => controller.handle_wake_event(event).await,
            Some(req) = rx_music.recv() => controller.handle_music_request(req).await,
        }
    }
    // 退出时关灯，避免服务停止后状态灯常亮。
    led::off();
    Ok(())
}

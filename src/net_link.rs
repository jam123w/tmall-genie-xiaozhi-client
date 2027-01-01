use crate::config::Config;
use crate::mcp_gateway::McpServer;
use crate::mqtt_transport::{
    connect_mqtt, fetch_mqtt_config, MqttPacket, MqttReader, MqttWriter, UdpCrypto,
};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Debug)]
pub enum NetEvent {
    Text(String),
    Binary(Vec<u8>),
    Connected,
    Disconnected,
}

#[derive(Debug)]
pub enum NetCommand {
    SendText(String),
    SendBinary(Vec<u8>),
}

struct AbortTask(JoinHandle<()>);

impl Drop for AbortTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct NetLink {
    config: Config,
    tx: mpsc::Sender<NetEvent>,
    rx_cmd: mpsc::Receiver<NetCommand>,
    mcp_server: Arc<McpServer>,
}

impl NetLink {
    pub fn new(
        config: Config,
        tx: mpsc::Sender<NetEvent>,
        rx_cmd: mpsc::Receiver<NetCommand>,
        mcp_server: Arc<McpServer>,
    ) -> Self {
        Self { config, tx, rx_cmd, mcp_server }
    }

    /// Persistent MQTT control connection + encrypted UDP audio channel.
    /// The MQTT connection is kept alive with MQTT PINGREQ/PINGRESP so the
    /// XiaoZhi console keeps showing the device as online.
    pub async fn run(mut self) {
        let mut retry_delay = 1u64;
        loop {
            let started = Instant::now();
            if let Err(e) = self.connect_and_loop().await {
                log::error!("Connection error: {}. Retrying in {}s...", e, retry_delay);
                let _ = self.tx.send(NetEvent::Disconnected).await;
                tokio::time::sleep(Duration::from_secs(retry_delay)).await;
                if started.elapsed() > Duration::from_secs(30) {
                    retry_delay = 1;
                } else {
                    retry_delay = std::cmp::min(retry_delay * 2, 60);
                }
            } else {
                break;
            }
        }
    }

    async fn connect_and_loop(&mut self) -> anyhow::Result<()> {
        log::info!("Fetching OTA MQTT config from {}...", self.config.ota_url);
        let mqtt_cfg = fetch_mqtt_config(&self.config).await?;
        let device_topic = self.config.device_id.replace(':', "_");
        let subscribe_topic = format!("devices/p2p/{}", device_topic);

        log::info!(
            "Connecting MQTT endpoint {} as {} (subscribe {}, keepalive {}s)...",
            mqtt_cfg.endpoint,
            mqtt_cfg.client_id,
            subscribe_topic,
            mqtt_cfg.keepalive
        );
        let (mut reader, mut writer) = connect_mqtt(&mqtt_cfg, &subscribe_topic).await?;
        log::info!("MQTT Connected");
        self.tx.send(NetEvent::Connected).await?;

        // Send hello over MQTT to open the UDP audio channel.
        let features = if self.config.mcp.enabled {
            json!({"mcp": true})
        } else {
            json!({})
        };
        let hello = json!({
            "type": "hello",
            "version": 3,
            "transport": "udp",
            "features": features,
            "audio_params": {
                "format": self.config.hello_format.as_ref(),
                "sample_rate": self.config.hello_sample_rate,
                "channels": self.config.hello_channels,
                "frame_duration": self.config.hello_frame_duration
            }
        });
        let hello_text = serde_json::to_string(&hello)?;
        log::info!("Sending MQTT Hello: {}", hello_text);
        writer
            .publish(&mqtt_cfg.publish_topic, hello_text.as_bytes())
            .await?;

        let (udp_tx, mut udp_rx) = mpsc::channel::<Vec<u8>>(128);
        let mut udp_socket: Option<Arc<UdpSocket>> = None;
        let mut udp_crypto: Option<UdpCrypto> = None;
        let mut udp_task: Option<AbortTask> = None;
        let mut session_id = String::new();

        // MQTT keepalive is 240s. Send PINGREQ frequently and use a short
        // watchdog on any incoming MQTT packet (including PINGRESP) to detect
        // half-open Wi-Fi/TCP links within ~1 minute instead of several minutes.
        let mut ping_interval = tokio::time::interval(Duration::from_secs(20));
        ping_interval.tick().await; // consume the immediate first tick
        let mut last_rx = Instant::now();

        loop {
            tokio::select! {
                pkt = reader.read_packet() => {
                    let pkt = pkt?;
                    last_rx = Instant::now();
                    match pkt {
                        MqttPacket::Publish { topic: _, payload } => {
                            let text = String::from_utf8_lossy(&payload).to_string();
                            let value: Value = match serde_json::from_str(&text) {
                                Ok(v) => v,
                                Err(e) => {
                                    log::warn!("MQTT non-JSON payload: {} ({})", text, e);
                                    continue;
                                }
                            };
                            let msg_type = value
                                .get("type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");

                            if msg_type == "hello" {
                                if let Some(sid) = value.get("session_id").and_then(|v| v.as_str()) {
                                    session_id = sid.to_string();
                                }
                                if let Some(udp) = value.get("udp") {
                                    if let Err(e) = Self::setup_udp(
                                        udp,
                                        &udp_tx,
                                        &mut udp_socket,
                                        &mut udp_crypto,
                                        &mut udp_task,
                                    ).await {
                                        log::error!("Failed to setup UDP audio channel: {:#}", e);
                                    }
                                }
                                log::info!("Received Text: {}", text);
                                self.tx.send(NetEvent::Text(text)).await?;
                            } else if msg_type == "mcp" {
                                if let Some(payload_value) = value.get("payload") {
                                    let payload_str = payload_value.to_string();
                                    log::info!("MCP Request: {}", payload_str);
                                    if let Some(mcp_response) =
                                        self.mcp_server.handle_message(&payload_str).await
                                    {
                                        if !mcp_response.is_empty() {
                                            let response_value: Value =
                                                serde_json::from_str(&mcp_response)
                                                    .unwrap_or(Value::Null);
                                            let envelope = json!({
                                                "session_id": session_id,
                                                "type": "mcp",
                                                "payload": response_value
                                            });
                                            let response_text = serde_json::to_string(&envelope)?;
                                            log::info!("MCP Response: {}", response_text);
                                            writer
                                                .publish(&mqtt_cfg.publish_topic, response_text.as_bytes())
                                                .await?;
                                        }
                                    }
                                }
                            } else if msg_type == "goodbye" {
                                log::info!("Server closed session: {}", text);
                                return Err(anyhow::anyhow!("server goodbye"));
                            } else {
                                log::info!("Received Text: {}", text);
                                self.tx.send(NetEvent::Text(text)).await?;
                            }
                        }
                        MqttPacket::PingResp => {
                            log::debug!("MQTT PINGRESP");
                        }
                        MqttPacket::Other => {}
                    }
                }
                Some(cmd) = self.rx_cmd.recv() => {
                    match cmd {
                        NetCommand::SendText(text) => {
                            log::info!("MQTT publish text: {}", text);
                            writer
                                .publish(&mqtt_cfg.publish_topic, text.as_bytes())
                                .await?;
                        }
                        NetCommand::SendBinary(data) => {
                            if let (Some(socket), Some(crypto)) =
                                (udp_socket.as_ref(), udp_crypto.as_mut())
                            {
                                match crypto.encrypt_audio(&data) {
                                    Ok(packet) => {
                                        if let Err(e) = socket.send(&packet).await {
                                            log::warn!("UDP audio send error: {}", e);
                                        }
                                    }
                                    Err(e) => log::warn!("UDP audio encrypt error: {}", e),
                                }
                            } else {
                                log::debug!(
                                    "UDP audio channel not ready, dropping {} bytes",
                                    data.len()
                                );
                            }
                        }
                    }
                }
                Some(datagram) = udp_rx.recv() => {
                    if datagram.first() != Some(&0x01) {
                        continue;
                    }
                    if let Some(crypto) = udp_crypto.as_mut() {
                        match crypto.decrypt_audio(&datagram) {
                            Ok(plain) => {
                                if !plain.is_empty() {
                                    self.tx.send(NetEvent::Binary(plain)).await?;
                                }
                            }
                            Err(e) => log::warn!("UDP audio decrypt error: {}", e),
                        }
                    }
                }
                _ = ping_interval.tick() => {
                    if last_rx.elapsed() > Duration::from_secs(70) {
                        return Err(anyhow::anyhow!(
                            "MQTT heartbeat timeout (no packet for {:?})",
                            last_rx.elapsed()
                        ));
                    }
                    writer.ping().await?;
                }
            }
        }
    }

    async fn setup_udp(
        udp: &Value,
        udp_tx: &mpsc::Sender<Vec<u8>>,
        udp_socket: &mut Option<Arc<UdpSocket>>,
        udp_crypto: &mut Option<UdpCrypto>,
        udp_task: &mut Option<AbortTask>,
    ) -> anyhow::Result<()> {
        let server = udp
            .get("server")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("missing udp.server"))?;
        let port = udp
            .get("port")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| anyhow::anyhow!("missing udp.port"))? as u16;
        let key = udp
            .get("key")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("missing udp.key"))?;
        let nonce = udp
            .get("nonce")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("missing udp.nonce"))?;

        let crypto = UdpCrypto::new(key, nonce)?;
        let addr = tokio::net::lookup_host((server, port))
            .await?
            .next()
            .ok_or_else(|| anyhow::anyhow!("failed to resolve UDP server {}:{}", server, port))?;
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        socket.connect(addr).await?;
        let socket = Arc::new(socket);

        if let Some(old) = udp_task.take() {
            drop(old);
        }

        let recv_socket = socket.clone();
        let recv_tx = udp_tx.clone();
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            loop {
                match recv_socket.recv(&mut buf).await {
                    Ok(n) => {
                        if recv_tx.send(buf[..n].to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        log::warn!("UDP recv error: {}", e);
                        break;
                    }
                }
            }
        });

        *udp_socket = Some(socket);
        *udp_crypto = Some(crypto);
        *udp_task = Some(AbortTask(task));
        log::info!("UDP audio channel ready: {}:{}", server, port);
        Ok(())
    }
}

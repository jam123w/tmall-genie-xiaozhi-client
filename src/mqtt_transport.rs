//! Lightweight MQTT 3.1.1 + UDP AES-CTR transport for the XiaoZhi server.
//!
//! XiaoZhi keeps a device "online" on the console through a persistent MQTT
//! connection. JSON control messages (hello/listen/tts/mcp/...) travel over
//! MQTT, while real-time Opus audio travels over an encrypted UDP channel that
//! is negotiated by the MQTT `hello` exchange.

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use anyhow::{anyhow, bail, Context, Result};
use rustls::RootCertStore;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::config::Config;

#[derive(Debug, Clone)]
pub struct MqttConfig {
    pub endpoint: String,
    pub client_id: String,
    pub username: String,
    pub password: String,
    pub publish_topic: String,
    pub keepalive: u16,
}

#[derive(Debug, Deserialize)]
struct OtaResponse {
    mqtt: Option<OtaMqtt>,
}

#[derive(Debug, Deserialize)]
struct OtaMqtt {
    endpoint: String,
    client_id: String,
    username: String,
    password: String,
    #[serde(default)]
    publish_topic: Option<String>,
    #[serde(default)]
    keepalive: Option<u16>,
}

/// Query the OTA endpoint and return fresh MQTT credentials.
pub async fn fetch_mqtt_config(config: &Config) -> Result<MqttConfig> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("build OTA HTTP client")?;

    let body = json!({
        "uuid": config.client_id,
        "application": {
            "name": env!("APP_NAME"),
            "version": env!("APP_VERSION")
        },
        "ota": {},
        "board": {
            "type": env!("BOARD_TYPE"),
            "name": env!("BOARD_NAME")
        }
    });

    let resp = client
        .post(config.ota_url.as_ref())
        .header("Device-Id", &config.device_id)
        .header("Client-Id", &config.client_id)
        .header("Content-Type", "application/json")
        .header("User-Agent", "weidongshan1")
        .header("Accept-Language", "zh-CN")
        .json(&body)
        .send()
        .await
        .context("request OTA config")?;

    if !resp.status().is_success() {
        bail!("OTA HTTP error: {}", resp.status());
    }

    let data: OtaResponse = resp.json().await.context("parse OTA JSON")?;
    let mqtt = data
        .mqtt
        .ok_or_else(|| anyhow!("OTA response has no mqtt section"))?;

    Ok(MqttConfig {
        endpoint: mqtt.endpoint,
        client_id: mqtt.client_id,
        username: mqtt.username,
        password: mqtt.password,
        publish_topic: mqtt.publish_topic.unwrap_or_else(|| "device-server".to_string()),
        keepalive: mqtt.keepalive.unwrap_or(240).max(30),
    })
}

#[derive(Debug)]
pub enum MqttPacket {
    Publish { topic: String, payload: Vec<u8> },
    PingResp,
    Other,
}

pub struct MqttReader {
    r: ReadHalf<TlsStream<TcpStream>>,
}

pub struct MqttWriter {
    w: WriteHalf<TlsStream<TcpStream>>,
}

impl MqttReader {
    pub async fn read_packet(&mut self) -> Result<MqttPacket> {
        let (header, body) = read_raw_packet(&mut self.r).await?;
        match header >> 4 {
            3 => {
                // PUBLISH
                if body.len() < 2 {
                    bail!("short MQTT PUBLISH packet");
                }
                let topic_len = u16::from_be_bytes([body[0], body[1]]) as usize;
                if body.len() < 2 + topic_len {
                    bail!("invalid MQTT PUBLISH topic length");
                }
                let topic = String::from_utf8_lossy(&body[2..2 + topic_len]).to_string();
                let qos = (header >> 1) & 0x03;
                let mut idx = 2 + topic_len;
                if qos > 0 {
                    idx += 2;
                }
                if idx > body.len() {
                    bail!("invalid MQTT PUBLISH payload offset");
                }
                Ok(MqttPacket::Publish {
                    topic,
                    payload: body[idx..].to_vec(),
                })
            }
            13 => Ok(MqttPacket::PingResp),
            _ => Ok(MqttPacket::Other),
        }
    }
}

impl MqttWriter {
    pub async fn publish(&mut self, topic: &str, payload: &[u8]) -> Result<()> {
        let mut body = Vec::with_capacity(topic.len() + payload.len() + 4);
        push_mqtt_string(&mut body, topic);
        body.extend_from_slice(payload);
        let packet = encode_packet(0x30, &body);
        self.w.write_all(&packet).await.context("write MQTT PUBLISH")?;
        self.w.flush().await.context("flush MQTT PUBLISH")?;
        Ok(())
    }

    pub async fn ping(&mut self) -> Result<()> {
        self.w.write_all(&[0xC0, 0x00]).await.context("write MQTT PINGREQ")?;
        self.w.flush().await.context("flush MQTT PINGREQ")?;
        Ok(())
    }
}

pub async fn connect_mqtt(
    cfg: &MqttConfig,
    subscribe_topic: &str,
) -> Result<(MqttReader, MqttWriter)> {
    let (host, port) = parse_endpoint(&cfg.endpoint);

    let _ = rustls::crypto::ring::default_provider().install_default();

    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(tls_config));

    let tcp = tokio::time::timeout(
        Duration::from_secs(20),
        TcpStream::connect((host.as_str(), port)),
    )
    .await
    .context("MQTT TCP connect timeout")?
    .context("MQTT TCP connect")?;
    let _ = tcp.set_nodelay(true);

    let server_name = rustls::pki_types::ServerName::try_from(host.clone())
        .map_err(|e| anyhow!("invalid MQTT hostname {}: {}", host, e))?;
    let tls = tokio::time::timeout(Duration::from_secs(20), connector.connect(server_name, tcp))
        .await
        .context("MQTT TLS handshake timeout")?
        .context("MQTT TLS handshake")?;

    let (mut rd, mut wr) = tokio::io::split(tls);

    // MQTT CONNECT (3.1.1, clean session, username + password)
    let mut body = Vec::new();
    push_mqtt_string(&mut body, "MQTT");
    body.push(4); // protocol level 3.1.1
    body.push(0xC2); // clean session + username + password
    body.extend_from_slice(&cfg.keepalive.to_be_bytes());
    push_mqtt_string(&mut body, &cfg.client_id);
    push_mqtt_string(&mut body, &cfg.username);
    push_mqtt_string(&mut body, &cfg.password);
    let connect_packet = encode_packet(0x10, &body);
    wr.write_all(&connect_packet).await.context("write MQTT CONNECT")?;
    wr.flush().await.context("flush MQTT CONNECT")?;

    let (header, payload) = read_raw_packet(&mut rd).await.context("read MQTT CONNACK")?;
    if header >> 4 != 2 {
        bail!("expected MQTT CONNACK, got header {:#04x}", header);
    }
    if payload.len() < 2 || payload[1] != 0 {
        bail!("MQTT CONNECT refused: {:?}", payload);
    }

    // Subscribe to the server->device p2p topic (QoS 0).
    let mut sub_body = Vec::new();
    sub_body.extend_from_slice(&1u16.to_be_bytes());
    push_mqtt_string(&mut sub_body, subscribe_topic);
    sub_body.push(0); // requested QoS 0
    let sub_packet = encode_packet(0x82, &sub_body);
    wr.write_all(&sub_packet).await.context("write MQTT SUBSCRIBE")?;
    wr.flush().await.context("flush MQTT SUBSCRIBE")?;

    Ok((MqttReader { r: rd }, MqttWriter { w: wr }))
}

fn parse_endpoint(endpoint: &str) -> (String, u16) {
    if let Some((host, port)) = endpoint.rsplit_once(':') {
        if let Ok(port) = port.parse::<u16>() {
            return (host.to_string(), port);
        }
    }
    (endpoint.to_string(), 8883)
}

fn encode_packet(header: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 5);
    out.push(header);
    let mut len = body.len();
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
    out.extend_from_slice(body);
    out
}

fn push_mqtt_string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

async fn read_raw_packet<R: AsyncRead + Unpin>(r: &mut R) -> Result<(u8, Vec<u8>)> {
    let mut one = [0u8; 1];
    r.read_exact(&mut one).await.context("read MQTT header")?;
    let header = one[0];

    let mut remaining = 0usize;
    let mut multiplier = 1usize;
    loop {
        r.read_exact(&mut one).await.context("read MQTT remaining length")?;
        remaining += ((one[0] & 0x7F) as usize) * multiplier;
        if one[0] & 0x80 == 0 {
            break;
        }
        multiplier = multiplier.saturating_mul(128);
        if multiplier > 128usize.pow(4) {
            bail!("MQTT remaining length too large");
        }
    }
    if remaining > 4 * 1024 * 1024 {
        bail!("MQTT packet too large: {}", remaining);
    }

    let mut payload = vec![0u8; remaining];
    if remaining > 0 {
        r.read_exact(&mut payload).await.context("read MQTT payload")?;
    }
    Ok((header, payload))
}

/// AES-CTR state for one negotiated UDP audio channel.
pub struct UdpCrypto {
    key: [u8; 16],
    nonce: [u8; 16],
    local_sequence: u32,
    local_timestamp: u32,
    remote_sequence: u32,
}

impl UdpCrypto {
    pub fn new(key_hex: &str, nonce_hex: &str) -> Result<Self> {
        let key = hex_decode(key_hex)?;
        let nonce = hex_decode(nonce_hex)?;
        if key.len() != 16 || nonce.len() != 16 {
            bail!(
                "invalid UDP key/nonce length: key={} nonce={}",
                key.len(),
                nonce.len()
            );
        }
        let mut key_arr = [0u8; 16];
        let mut nonce_arr = [0u8; 16];
        key_arr.copy_from_slice(&key);
        nonce_arr.copy_from_slice(&nonce);
        Ok(Self {
            key: key_arr,
            nonce: nonce_arr,
            local_sequence: 0,
            local_timestamp: 0,
            remote_sequence: 0,
        })
    }

    pub fn encrypt_audio(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        if payload.len() > u16::MAX as usize {
            bail!("UDP audio payload too large: {}", payload.len());
        }
        self.local_sequence = self.local_sequence.wrapping_add(1);
        // 20ms Opus frame at 24kHz.
        self.local_timestamp = self.local_timestamp.wrapping_add(480);

        let mut header = self.nonce;
        header[0] = 0x01;
        header[1] = 0x00;
        header[2..4].copy_from_slice(&(payload.len() as u16).to_be_bytes());
        // header[4..8] keeps the SSRC from nonce[4..8]
        header[8..12].copy_from_slice(&self.local_timestamp.to_be_bytes());
        header[12..16].copy_from_slice(&self.local_sequence.to_be_bytes());

        let ciphertext = aes_ctr_xor(&self.key, &header, payload);
        let mut packet = Vec::with_capacity(16 + ciphertext.len());
        packet.extend_from_slice(&header);
        packet.extend_from_slice(&ciphertext);
        Ok(packet)
    }

    pub fn decrypt_audio(&mut self, datagram: &[u8]) -> Result<Vec<u8>> {
        if datagram.len() < 16 {
            bail!("UDP packet too short: {}", datagram.len());
        }
        if datagram[0] != 0x01 {
            bail!("unexpected UDP packet type: {:#04x}", datagram[0]);
        }
        let payload_len = u16::from_be_bytes([datagram[2], datagram[3]]) as usize;
        if datagram.len() != 16 + payload_len {
            bail!(
                "UDP payload length mismatch: header={}, datagram={}",
                payload_len,
                datagram.len() - 16
            );
        }
        let sequence = u32::from_be_bytes([
            datagram[12],
            datagram[13],
            datagram[14],
            datagram[15],
        ]);
        if self.remote_sequence != 0 && sequence <= self.remote_sequence {
            bail!("old UDP sequence {}", sequence);
        }
        self.remote_sequence = sequence;

        let header = &datagram[..16];
        Ok(aes_ctr_xor(&self.key, header, &datagram[16..]))
    }
}

fn aes_ctr_xor(key: &[u8; 16], nonce: &[u8], input: &[u8]) -> Vec<u8> {
    let cipher = Aes128::new_from_slice(key).expect("valid AES-128 key");
    let mut counter = [0u8; 16];
    let copy_len = nonce.len().min(16);
    counter[..copy_len].copy_from_slice(&nonce[..copy_len]);

    let mut out = Vec::with_capacity(input.len());
    let mut offset = 0usize;
    while offset < input.len() {
        let mut block = GenericArray::clone_from_slice(&counter);
        cipher.encrypt_block(&mut block);
        let n = std::cmp::min(16, input.len() - offset);
        for i in 0..n {
            out.push(input[offset + i] ^ block[i]);
        }
        offset += n;

        // AES-CTR counter increments as a 128-bit big-endian integer.
        for b in counter.iter_mut().rev() {
            let (value, overflow) = b.overflowing_add(1);
            *b = value;
            if !overflow {
                break;
            }
        }
    }
    out
}

fn hex_decode(s: &str) -> Result<Vec<u8>> {
    if s.len() % 2 != 0 {
        bail!("odd-length hex string");
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = hex_val(bytes[i])?;
        let lo = hex_val(bytes[i + 1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_val(c: u8) -> Result<u8> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => bail!("invalid hex character: {}", c as char),
    }
}

//! 语音唤醒模块
//!
//! 设计思路：
//! - 唤醒引擎做成“外部进程”适配：任何能持续监听麦克风、检测到唤醒词后往 stdout
//!   打印一行文本的程序都可以接进来（推荐 sherpa-onnx KWS，见 scripts/wakeword_sherpa_kws.sh）；
//! - 本模块通过 tokio 读取子进程 stdout，命中唤醒词后通过 channel 通知主循环，
//!   由 CoreController 发送小智协议的 `listen start` 指令开始一轮对话；
//! - 子进程异常退出后自动重启（间隔 1 秒）。
//!
//! 为什么不在 Rust 里直接链接 sherpa-onnx：
//! - 方便先用现成 CLI 跑通，也方便换成 porcupine / 自研 KWS 等其他引擎；
//! - 后续如果需要单进程，可以把外部命令换成内置 C API 实现，接口保持不变。

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

fn default_external_cmd() -> String {
    "./scripts/wakeword_sherpa_kws.sh".to_string()
}
fn default_wake_word() -> String {
    "你好，小智".to_string()
}
fn default_cooldown_ms() -> u64 {
    1500
}
fn default_listen_mode() -> String {
    "auto".to_string()
}

/// 语音唤醒配置（对应 config.toml 的 [wakeword] 段）
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct WakeWordConfig {
    /// 是否启用语音唤醒
    pub enabled: bool,
    /// 唤醒引擎命令（由 `sh -c` 执行），持续往 stdout 输出检测结果
    pub external_cmd: String,
    /// 唤醒词（命中外部进程输出中的该字符串、`"keyword"` JSON 字段，或输出 "WAKE" / "DETECTED" 也算命中）
    pub wake_word: String,
    /// 两次唤醒之间的最小间隔（毫秒）
    pub cooldown_ms: u64,
    /// 唤醒后发给小智服务端的 listen mode：auto（服务端 VAD 判定）或 manual（按键式）
    pub listen_mode: String,
}

impl Default for WakeWordConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            external_cmd: default_external_cmd(),
            wake_word: default_wake_word(),
            cooldown_ms: default_cooldown_ms(),
            listen_mode: default_listen_mode(),
        }
    }
}

/// 唤醒事件（主循环收到后交给 CoreController）
#[derive(Debug, Clone)]
pub struct WakeEvent {
    pub phrase: String,
}

/// 外部进程是否输出“命中”信号
fn is_hit_line(line: &str, wake_word: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.eq_ignore_ascii_case("wake")
        || trimmed.eq_ignore_ascii_case("detected")
        || trimmed.contains("DETECTED")
        // sherpa-onnx KWS 命中时输出 JSON：0:{"start_time":..., "keyword": "你好小智", ...}
        || trimmed.contains("\"keyword\"")
        || (!wake_word.is_empty() && trimmed.contains(wake_word))
}

pub struct WakeWordDetector {
    config: WakeWordConfig,
    tx: mpsc::Sender<WakeEvent>,
}

impl WakeWordDetector {
    pub fn new(config: WakeWordConfig, tx: mpsc::Sender<WakeEvent>) -> Self {
        Self { config, tx }
    }

    /// 后台运行：循环拉起唤醒引擎子进程并读取输出
    pub async fn run(self) {
        if !self.config.enabled {
            log::info!("语音唤醒未启用（wakeword.enabled=false），等待外部触发 listen");
            return;
        }
        if self.config.external_cmd.trim().is_empty() {
            log::info!(
                "本地唤醒门控已启用：wake_word=\"{}\"，无外部 KWS 进程，使用本地能量 VAD + 云端 STT 唤醒词校验",
                self.config.wake_word
            );
            return;
        }
        log::info!(
            "语音唤醒已启用: wake_word=\"{}\", cmd=\"{}\"",
            self.config.wake_word,
            self.config.external_cmd
        );
        loop {
            if let Err(e) = self.run_once().await {
                log::warn!("唤醒引擎不可用: {:#}; 1 秒后重启", e);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn run_once(&self) -> Result<()> {
        if self.config.external_cmd.trim().is_empty() {
            bail!("wakeword.external_cmd 为空");
        }
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(&self.config.external_cmd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("启动唤醒引擎失败")?;

        let stdout = child.stdout.take().context("唤醒引擎没有 stdout 管道")?;
        let mut lines = BufReader::new(stdout).lines();
        let mut last_hit: Option<Instant> = None;
        let cooldown = Duration::from_millis(self.config.cooldown_ms);

        while let Some(line) = lines.next_line().await? {
            log::debug!("[wakeword] {}", line);
            if is_hit_line(&line, &self.config.wake_word) {
                let ready = last_hit.map(|t| t.elapsed() >= cooldown).unwrap_or(true);
                if ready {
                    last_hit = Some(Instant::now());
                    log::info!("🔔 唤醒词命中: {}", line.trim());
                    if self
                        .tx
                        .send(WakeEvent {
                            phrase: self.config.wake_word.clone(),
                        })
                        .await
                        .is_err()
                    {
                        bail!("唤醒事件通道已关闭");
                    }
                }
            }
        }
        let status = child.wait().await?;
        bail!("唤醒引擎退出: {}", status)
    }
}
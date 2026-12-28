//! WiFi 配网模块
//!
//! 目标环境：天猫精灵方糖（初代 MT8516，Linux，wpa_supplicant/wpa_cli）
//!
//! 流程：
//! 1. 启动时调用 [`ensure_connected`]：若尚未连上 WiFi，则在本地启动一个极简 HTTP 配网门户
//!    （手机连上设备热点或用同网段浏览器打开 `http://<设备IP>:<portal_bind 端口>/`），
//!    提交 SSID / 密码后通过 `wpa_cli` 写入并连接；
//! 2. 也可以直接把 `auto_provision = false`，由外部脚本/镜像预置 WiFi，本模块只做检测。
//!
//! 说明：方糖没有屏幕，配网页面是纯文本 HTML；若设备要先开热点（AP 模式），
//! 请在系统层先用 hostapd + dnsmasq 起热点，再运行本程序（见 docs/TMALL_GENIE_ADAPT.md）。

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::time::{Duration, Instant};

fn default_iface() -> String {
    "wlan0".to_string()
}
fn default_portal_bind() -> String {
    "0.0.0.0:80".to_string()
}
fn default_portal_timeout() -> u64 {
    300
}
fn default_true() -> bool {
    true
}
fn default_wpa_cli_bin() -> String {
    "wpa_cli".to_string()
}

/// WiFi 配网配置（对应 config.toml 的 [wifi] 段）
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct WifiConfig {
    /// 是否启用 WiFi 配网检测/门户
    pub enabled: bool,
    /// 无线网卡接口名
    pub interface: String,
    /// true: 未连接时自动启动网页配网门户；false: 只检测，不自动配网
    pub auto_provision: bool,
    /// 配网门户监听地址（0.0.0.0:80 表示监听所有网卡的 80 端口）
    pub portal_bind: String,
    /// 门户等待超时（秒），超时后返回错误
    pub portal_timeout_secs: u64,
    /// wpa_cli 可执行文件（默认在 PATH 中查找；方糖固件里通常是 /usr/sbin/wpa_cli）
    pub wpa_cli_bin: String,
    /// wpa_supplicant 控制目录（对应 wpa_cli -p）。
    /// 留空自动探测：/tmp/wpa_supplicant、/run/wpa_supplicant、/var/run/wpa_supplicant。
    /// 方糖原厂固件（/etc/wpa_supplicant.conf 中 ctrl_interface=/tmp/wpa_supplicant）会自动命中 /tmp/wpa_supplicant。
    pub wpa_ctrl_dir: String,
}

impl Default for WifiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interface: default_iface(),
            auto_provision: true,
            portal_bind: default_portal_bind(),
            portal_timeout_secs: default_portal_timeout(),
            wpa_cli_bin: default_wpa_cli_bin(),
            wpa_ctrl_dir: String::new(),
        }
    }
}

/// 解析 wpa_supplicant 控制目录：显式配置优先，否则按常见路径自动探测
fn resolve_ctrl_dir(cfg: &WifiConfig) -> String {
    if !cfg.wpa_ctrl_dir.trim().is_empty() {
        return cfg.wpa_ctrl_dir.trim().to_string();
    }
    for cand in [
        "/tmp/wpa_supplicant",
        "/run/wpa_supplicant",
        "/var/run/wpa_supplicant",
    ] {
        if std::path::Path::new(cand).exists() {
            return cand.to_string();
        }
    }
    "/var/run/wpa_supplicant".to_string()
}

/// 执行一条 wpa_cli 命令，返回 stdout；命令失败或输出以 FAIL 开头则报错
fn wpa_cli(cfg: &WifiConfig, args: &[&str]) -> Result<String> {
    let ctrl_dir = resolve_ctrl_dir(cfg);
    let mut full_args = vec!["-i", cfg.interface.as_str(), "-p", ctrl_dir.as_str()];
    full_args.extend_from_slice(args);
    let output = Command::new(&cfg.wpa_cli_bin)
        .args(&full_args)
        .output()
        .with_context(|| format!("无法执行 {} {:?}", cfg.wpa_cli_bin, full_args))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        bail!("wpa_cli {:?} 退出码 {:?}: {}", args, output.status.code(), stderr);
    }
    if stdout.starts_with("FAIL") {
        bail!("wpa_cli {:?} 返回 {}", args, stdout);
    }
    Ok(stdout)
}

/// 当前是否已连上某个 WiFi（wpa_state=COMPLETED）
pub fn is_connected(cfg: &WifiConfig) -> bool {
    match wpa_cli(cfg, &["status"]) {
        Ok(out) => out.contains("wpa_state=COMPLETED"),
        Err(_) => false,
    }
}

/// 扫描附近 WiFi，返回 SSID 列表（去重、去掉隐藏网络空名）
pub fn scan(cfg: &WifiConfig) -> Result<Vec<String>> {
    let _ = wpa_cli(cfg, &["scan"])?;
    std::thread::sleep(Duration::from_secs(2));
    let out = wpa_cli(cfg, &["scan_results"])?;
    let mut ssids = Vec::new();
    for line in out.lines().skip(1) {
        // 格式: bssid \t frequency \t signal \t flags \t ssid
        if let Some(ssid) = line.split('\t').last() {
            let ssid = ssid.trim();
            if !ssid.is_empty() && !ssids.iter().any(|s: &String| s == ssid) {
                ssids.push(ssid.to_string());
            }
        }
    }
    Ok(ssids)
}

/// 使用 wpa_cli 添加并选择一个网络，成功后保存配置
pub fn connect(cfg: &WifiConfig, ssid: &str, password: &str) -> Result<()> {
    if ssid.trim().is_empty() {
        bail!("SSID 不能为空");
    }

    let net_id = wpa_cli(cfg, &["add_network"])?;
    let net_id = net_id.as_str();

    // wpa_cli 的参数里 SSID / PSK 需要带双引号（引号内特殊字符用反斜杠转义）
    let escape = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let ssid_arg = format!("\"{}\"", escape(ssid));
    wpa_cli(cfg, &["set_network", net_id, "ssid", ssid_arg.as_str()])?;

    if password.is_empty() {
        wpa_cli(cfg, &["set_network", net_id, "key_mgmt", "NONE"])?;
    } else {
        let psk_arg = format!("\"{}\"", escape(password));
        wpa_cli(cfg, &["set_network", net_id, "psk", psk_arg.as_str()])?;
    }

    wpa_cli(cfg, &["enable_network", net_id])?;
    wpa_cli(cfg, &["select_network", net_id])?;
    // 尽量保存，避免重启后丢失；只读文件系统下失败不影响本次连接
    if let Err(e) = wpa_cli(cfg, &["save_config"]) {
        log::warn!("wpa_cli save_config 失败（不影响当前连接）: {}", e);
    }

    log::info!("已提交 WiFi 配置: ssid={} (network id={})", ssid, net_id);

    // 等待最多 20 秒确认连接结果
    for _ in 0..20 {
        std::thread::sleep(Duration::from_secs(1));
        if is_connected(cfg) {
            log::info!("WiFi 连接成功: {}", ssid);
            return Ok(());
        }
    }
    bail!("提交配置后 20 秒内未连上 {}（请检查密码/信号）", ssid);
}

/// 简单的 application/x-www-form-urlencoded 解码
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_form(body: &str, key: &str) -> Option<String> {
    for pair in body.split('&') {
        let mut it = pair.splitn(2, '=');
        let k = it.next()?;
        let v = it.next().unwrap_or("");
        if k == key {
            return Some(url_decode(v));
        }
    }
    None
}

fn send_http(stream: &mut std::net::TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        body.as_bytes().len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn portal_page(cfg: &WifiConfig) -> String {
    let scan_list = match scan(cfg) {
        Ok(list) if !list.is_empty() => list
            .iter()
            .map(|s| {
                format!(
                    "<option value=\"{}\">{}</option>",
                    s.replace('"', "&quot;"),
                    s
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => "<option value=\"\">(扫描失败，请手动输入)</option>".to_string(),
    };
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>天猫精灵方糖 · WiFi 配网</title></head><body style="font-family:sans-serif;max-width:420px;margin:24px auto;padding:0 16px">
<h2>方糖 · WiFi 配网</h2>
<form method="post" action="/connect">
<p>选择 WiFi：<br><select name="ssid" style="width:100%;padding:8px">{}</select></p>
<p>或手动输入 SSID：<br><input name="ssid_manual" style="width:100%;padding:8px" placeholder="手机热点/路由器名称"></p>
<p>密码：<br><input name="password" type="password" style="width:100%;padding:8px"></p>
<p><button type="submit" style="padding:10px 24px">连接</button></p>
</form></body></html>"#,
        scan_list
    )
}

/// 处理一个 HTTP 连接
fn handle_client(mut stream: std::net::TcpStream, cfg: &WifiConfig) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut buf = [0u8; 8192];
    let n = match stream.read(&mut buf) {
        Ok(0) | Err(_) => return,
        Ok(n) => n,
    };
    let req = String::from_utf8_lossy(&buf[..n]).to_string();
    let mut lines = req.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");

    log::info!("[wifi-portal] {} {}", method, path);

    if method == "GET" && (path == "/" || path == "/index.html") {
        send_http(&mut stream, "200 OK", &portal_page(cfg));
        return;
    }

    if method == "POST" && path == "/connect" {
        // 请求体在空行之后
        let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
        let ssid_manual = parse_form(body, "ssid_manual").unwrap_or_default();
        let ssid_sel = parse_form(body, "ssid").unwrap_or_default();
        let ssid = if !ssid_manual.trim().is_empty() {
            ssid_manual.trim().to_string()
        } else {
            ssid_sel.trim().to_string()
        };
        let password = parse_form(body, "password").unwrap_or_default();

        let html = match connect(cfg, &ssid, &password) {
            Ok(()) => format!(
                "<h3>✅ 已连接：{}</h3><p>设备将自动继续启动，可以关闭本页面。</p>",
                ssid
            ),
            Err(e) => format!(
                "<h3>❌ 连接失败</h3><pre>{}</pre><p><a href=\"/\">返回重试</a></p>",
                e
            ),
        };
        send_http(&mut stream, "200 OK", &html);
        return;
    }

    send_http(&mut stream, "404 Not Found", "<h3>404</h3>");
}

/// 启动网页配网门户（阻塞直到连接成功或超时）
pub fn run_portal(cfg: &WifiConfig) -> Result<()> {
    let listener = TcpListener::bind(&cfg.portal_bind)
        .with_context(|| format!("配网门户绑定失败: {}", cfg.portal_bind))?;
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_secs(cfg.portal_timeout_secs.max(1));
    log::info!(
        "📶 WiFi 未连接，配网门户已启动: http://{} (网卡 {})",
        cfg.portal_bind,
        cfg.interface
    );

    while Instant::now() < deadline {
        if is_connected(cfg) {
            log::info!("WiFi 已连接，关闭配网门户");
            return Ok(());
        }
        match listener.accept() {
            Ok((stream, _addr)) => handle_client(stream, cfg),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(e).context("配网门户 accept 失败"),
        }
    }
    bail!(
        "WiFi 配网超时（{} 秒内未连接成功）",
        cfg.portal_timeout_secs
    )
}

/// 主程序启动时调用：确保设备已连上 WiFi（未连接时启动配网门户）
pub async fn ensure_connected(cfg: &WifiConfig) -> Result<()> {
    if !cfg.enabled {
        log::info!("WiFi 配网未启用（wifi.enabled=false），跳过检测");
        return Ok(());
    }
    let cfg_clone = cfg.clone();
    let already = tokio::task::spawn_blocking(move || is_connected(&cfg_clone)).await?;
    if already {
        log::info!(
            "WiFi 已连接（{}，wpa_cli 控制目录 {}），无需配网",
            cfg.interface,
            resolve_ctrl_dir(cfg)
        );
        return Ok(());
    }
    if !cfg.auto_provision {
        bail!("WiFi 未连接且 auto_provision=false，请先手动配置网络");
    }
    let cfg_clone = cfg.clone();
    tokio::task::spawn_blocking(move || run_portal(&cfg_clone)).await?
}
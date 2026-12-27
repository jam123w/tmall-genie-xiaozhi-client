# 天猫精灵方糖 · 小智 Linux 客户端适配说明

本文档记录把本仓库（基于 [haoyn231/xiaozhi_linux_rs](https://github.com/haoyn231/xiaozhi_linux_rs)）跑在天猫精灵方糖上的硬件前提、系统改造要点，以及本仓库新增的 **WiFi 配网** 与 **语音唤醒** 两个模块的设计与用法。

> 当前状态：代码已实现 WiFi 配网（wpa_cli + 网页门户）与语音唤醒（外部 KWS 进程适配），但尚未在真实方糖硬件上验证（需要先完成 root / 串口 / 音频设备确认）。欢迎按“待验证清单”逐项打勾反馈。

---

## 1. 目标硬件与版本

| 版本 | 底部 CMIIT ID | 主控 | 结论 |
| --- | --- | --- | --- |
| 初代方糖（2018，TG_C1，正面横条纹） | 2018DP1614 | 联发科 **MT8516**（4×Cortex-A35，aarch64，Linux） | ✅ 本项目目标硬件 |
| 2018 双十一后改版 / 早期方糖 R | 2018DP4027 | 推断仍为 MT8516 | ⚠️ 需拆机确认主控丝印 |
| 白色方糖 R（支付宝版） | 2019DP1537 | 全志 R328-S2（armv7） | ❌ 非本项目目标 |
| 方糖 R 后期改版 | — | 阿里猫芯 TG6000A | ❌ 无公开 SDK，不建议折腾 |

初代方糖公开拆解信息（仅供定位参考，以实物为准）：

- MT8516（丝印如 `MT8516AAAA 1812-BZASH`），128MB RAM，128MB NAND，aarch64 Linux（AliGenie 定制系统，**不是 Android**，没有包管理器）；
- 音频：ADC 如 TI TLV320ADC3101，功放如 ESMT AM82884F / TAS5751M（不同批次有差异），双 MEMS 麦；
- 有独立 WiFi 模组；屏蔽罩通常焊死，需要风枪；
- 系统里通常有 `wpa_supplicant` / `wpa_cli`（若没有需自行交叉编译或用 udhcpc + wpa_ctrl）。

## 2. 先决条件（root 之后要做的事）

1. **拿到 root shell（串口或已 root 的固件）**：UART 通常 115200 8N1，3.3V TTL；TX/RX 对 GND 有几十 kΩ 级阻值属正常（芯片引脚保护/上下拉），不要用万用表“阻值”判断是不是串口。
2. **停掉原厂语音链路**：
   - 找到占用麦克风/喇叭的守护进程（阿里 AliGenie 相关进程名以 `ps` 实机为准），`systemctl disable --now` 或改名/移走启动脚本；
   - 断开 OTA 升级（否则重启/联网后可能被覆盖回原厂，甚至变砖风险）；
   - 原厂可能有多处看门狗，需确认不会因守护进程退出而重启。
3. **确认音频设备**：
   - 用 `arecord -l` / `aplay -l` 查看 card/device；
   - `arecord -D plughw:X,Y -f S16_LE -r 16000 -c 1 -d 5 t.wav` 录音回放测试；
   - 把对应的 `capture_device` / `playback_device` 写进 `xiaozhi_config.json`。
4. **确认网络**：`wpa_cli -i wlan0 status` 能正常返回；`ip addr` / `udhcpc` 能拿到 IP。
5. **确认时间**：TLS 连接需要正确系统时间，无 RTC 的板子需 `ntpd`/`chronyd` 或启动脚本 `date -s`。

## 3. WiFi 配网模块（`src/wifi_provision.rs`）

### 设计

- 启动时在进入激活流程之前调用 `wifi_provision::ensure_connected(&config.wifi)`；
- 若 `wpa_cli -i <interface> status` 显示 `wpa_state=COMPLETED` 则直接继续；
- 否则启动一个极简 HTTP 门户（默认 `0.0.0.0:80`），页面自动扫描附近 WiFi，选择或手输 SSID + 密码后 POST 到 `/connect`，调用 `wpa_cli` 的 `add_network / set_network / enable_network / select_network` 完成连接并 `save_config`；
- 连接成功（或超时 `portal_timeout_secs`）后返回，程序继续启动流程。

### 使用

1. 在 `config.toml` 的 `[wifi]` 段设置 `enabled = true`，然后编译（或直接改设备上的 `xiaozhi_config.json` 的 `"wifi"` 段）；
2. 设备开机后，用手机/电脑访问 `http://<设备IP>/` 提交 WiFi；
3. 如果设备要先自己开热点才能被访问，请在系统层先起 `hostapd + dnsmasq`（例如 `wlan0` 开 AP，`portal_bind = "0.0.0.0:80"`），再把手机连到该热点打开网关地址即可。

> 注意：`wpa_cli` 依赖 `wpa_supplicant` 的控制接口（`/var/run/wpa_supplicant/wlan0`），若你的固件没有，可换成 `wpa_passphrase + wpa_supplicant.conf` 方式，或给 `wpa_cli` 加 `-p` 指定控制目录。

## 4. 语音唤醒模块（`src/wakeword.rs`）

### 设计

- 把唤醒引擎抽象为“外部进程 + stdout 信号”：
  - 命令由 `wakeword.external_cmd` 指定（`sh -c` 执行），例如 `./scripts/wakeword_sherpa_kws.sh`；
  - 程序逐行读取其 stdout，任意一行包含 `wakeword.wake_word`（默认「小智」）或等于 `WAKE` / `DETECTED`（不区分大小写）即视为命中；
  - 命中后通过 `mpsc` 通知主循环 `CoreController::handle_wake_event`，由它向服务端发送 `listen start`（mode 取 `wakeword.listen_mode`，默认 `auto`）；若当前正在播报 TTS，会先发 `abort` 打断；
  - 唤醒子进程退出后 1 秒自动重启，并做了 `cooldown_ms` 去抖。
- 推荐引擎：**sherpa-onnx Keyword Spotter**（中文模型 `sherpa-onnx-kws-zipformer-wenetspeech-3.3M-2024-01-01`，约 3.3MB 参数量）。
  - 仓库提供 `scripts/wakeword_sherpa_kws.sh` 作为适配脚本，按注释设置 `KWS_BIN`、`KWS_MODEL_DIR`、`KWS_KEYWORDS_FILE`（不同版本 CLI 参数以 `--help` 为准）；
  - 需要按 sherpa-onnx 文档把「小智」转成关键词文件（tokens + 音素序列）。

### 使用

1. 在 `config.toml` 的 `[wakeword]` 段设置 `enabled = true`，并把 `[features] auto_listen` 设为 `false`（否则连上服务器就自动聆听，唤醒词失去意义）；
2. 编译并把 `sherpa-onnx-keyword-spotter`（或你自编的 KWS 程序）与模型放到设备上，配置脚本路径；
3. 启动后说「小智」，日志出现 `Wake word detected`，然后说出你的问题即可。

> 资源提示：MT8516 四核 A35 + 128MB RAM，KWS 模型建议用 3.3M 版本并限制 1 线程；同时只保留一个进程占用麦克风（KWS 与客户端录音不能同时打开设备，KWS 只做监听时，主程序在唤醒前不应打开录音流——**这是实机联调重点**，必要时把唤醒词检测与录音切换做成互斥：KWS 检测到唤醒后先暂停/关闭 KWS 的麦克风，客户端录音结束一轮对话后再恢复 KWS，见第 6 节待办）。

## 5. 在方糖上部署

```bash
# 1) 交叉编译（与上游一致，产物 target/aarch64-unknown-linux-gnu/release/xiaozhi_linux_rs）
bash scripts/aarch64-unknown-linux-gnu/build.sh

# 2) 拷贝到设备（示例）
scp target/aarch64-unknown-linux-gnu/release/xiaozhi_linux_rs root@<方糖IP>:/opt/xiaozhi/
scp config.toml root@<方糖IP>:/opt/xiaozhi/
# scripts/ 下需要的脚本（如 wakeword_sherpa_kws.sh）

# 3) 设备上首次运行（在 /opt/xiaozhi 目录，会生成 xiaozhi_config.json）
cd /opt/xiaozhi && ./xiaozhi_linux_rs
```

`xiaozhi_config.json` 中新增字段示例：

```json
{
  "wifi": {
    "enabled": true,
    "interface": "wlan0",
    "auto_provision": true,
    "portal_bind": "0.0.0.0:80",
    "portal_timeout_secs": 300
  },
  "wakeword": {
    "enabled": true,
    "external_cmd": "./scripts/wakeword_sherpa_kws.sh",
    "wake_word": "小智",
    "cooldown_ms": 1500,
    "listen_mode": "auto"
  }
}
```

systemd 示例（路径按实际修改）：

```ini
[Unit]
Description=Tmall Genie Xiaozhi Client
After=network-online.target sound.target
Wants=network-online.target

[Service]
WorkingDirectory=/opt/xiaozhi
ExecStart=/opt/xiaozhi/xiaozhi_linux_rs
Restart=always
RestartSec=3
Environment=RUST_LOG=info

[Install]
WantedBy=multi-user.target
```

## 6. 待实机验证清单

- [ ] 方糖初代主控确认为 MT8516，系统为 aarch64 Linux，GLIBC ≥ 2.28（或静态链接/自带库）；
- [ ] `wpa_cli -i wlan0 status` 可用，配网门户可从手机访问并成功连接；
- [ ] `arecord/aplay` 找到正确的麦克风与喇叭设备，录音/放音正常；
- [ ] 停掉原厂语音守护进程与 OTA 后，系统不重启、不抢音频设备；
- [ ] sherpa-onnx KWS 在 MT8516 上实时性可接受，唤醒后与主程序录音的设备占用互斥（当前版本需手动/脚本协调，后续可改为唤醒模块与音频桥共享 PCM 或由 KWS 进程独占释放）；
- [ ] 小智服务端（自建 `xiaozhi-esp32-server`）激活、对话、TTS 全链路通过。
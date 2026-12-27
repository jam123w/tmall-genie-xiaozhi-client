# tmall-genie-xiaozhi-client（天猫精灵方糖 · 小智客户端）

把本地部署的 AI 语音助手（小智 / xiaozhi，LLM 后端可接豆包等）塞进**天猫精灵方糖（初代，MT8516，aarch64 Linux）**的客户端项目。

本项目基于 [haoyn231/xiaozhi_linux_rs](https://github.com/haoyn231/xiaozhi_linux_rs)（MIT，Rust 编写的 Linux 小智客户端，提交 `3f5db0b`）二次开发，在其基础上补充了：

- **WiFi 配网**（`src/wifi_provision.rs`）：开机检测 WiFi，未连接时起本地网页配网门户，通过 `wpa_cli` 提交 SSID/密码；
- **语音唤醒**（`src/wakeword.rs`）：外部 KWS 进程适配（推荐 sherpa-onnx），命中唤醒词后自动向小智服务端发起 `listen start`，播报中唤醒会先 `abort` 打断；
- **方糖适配文档**（[docs/TMALL_GENIE_ADAPT.md](docs/TMALL_GENIE_ADAPT.md)）：硬件版本对照、root 后要做的事、部署与实机验证清单。

## 功能特性

- 继承上游全部能力：ALSA 录音/播放、Opus 编解码、SpeexDSP 处理、WebSocket/OTA 协议、设备激活、MCP 工具调用、UDP GUI 桥（可选）、无头运行；
- 新增 **WiFi 配网门户**：手机浏览器打开 `http://<设备IP>/`，自动扫描附近 WiFi，提交后连接并保存；
- 新增 **语音唤醒**：唤醒词（默认「小智」）→ `listen start`，支持 `auto` / `manual` 两种 listen 模式；
- 配置向后兼容：旧版 `xiaozhi_config.json` 缺少 `wifi` / `wakeword` 字段时自动使用默认值（均不启用）。

## 目录结构（新增/改动）

```
src/
  wifi_provision.rs   # 新增：WiFi 检测 + wpa_cli 连接 + 网页配网门户
  wakeword.rs         # 新增：外部 KWS 进程适配、唤醒事件通道
  main.rs             # 启动流程接入 WiFi 配网与唤醒通道
  controller.rs       # 新增 handle_wake_event / send_listen_command
  config.rs           # Config 增加 wifi / wakeword 字段（serde default 兼容旧配置）
build.rs              # 把 config.toml 的 [wifi] [wakeword] 序列化注入编译期环境变量
config.toml           # 新增 [wifi] [wakeword] 配置段
scripts/
  wakeword_sherpa_kws.sh  # 新增：sherpa-onnx KWS 适配脚本
docs/
  TMALL_GENIE_ADAPT.md    # 新增：方糖硬件/部署/验证说明
```

> 可执行产物名保持上游不变（`xiaozhi_linux_rs`），以兼容上游交叉编译脚本。

## 快速开始

### 1. 编译依赖与构建（与上游一致）

```bash
sudo apt-get install -y build-essential pkg-config libasound2-dev libopus-dev libspeexdsp-dev
# 需要 Rust 1.85+（edition 2024）

# x86_64 本机调试
cargo build --release

# 方糖（aarch64-unknown-linux-gnu）交叉编译
bash scripts/aarch64-unknown-linux-gnu/build.sh
# 产物：target/aarch64-unknown-linux-gnu/release/xiaozhi_linux_rs
```

### 2. 配置

编辑 `config.toml`（编译期默认值）或设备上首次运行生成的 `xiaozhi_config.json`（运行期配置，优先级更高）。

新增配置段：

```toml
[wifi]
enabled = false               # 开启后启动时检测 WiFi，未连接则启动配网门户
interface = "wlan0"
auto_provision = true
portal_bind = "0.0.0.0:80"
portal_timeout_secs = 300

[wakeword]
enabled = false               # 开启语音唤醒后建议把 [features] auto_listen 设为 false
external_cmd = "./scripts/wakeword_sherpa_kws.sh"
wake_word = "小智"
cooldown_ms = 1500
listen_mode = "auto"          # auto | manual
```

`network.ws_url / ota_url` 指向你自建的小智服务端（如 `xiaozhi-esp32-server`）；LLM 后端接豆包（火山引擎）API 在服务端配置，客户端无需改动。

### 3. 运行

```bash
./xiaozhi_linux_rs
```

- 首次运行会在当前目录生成 `xiaozhi_config.json`，并自动补全 `device_id` / `client_id`；
- 未在服务端注册的设备会进入激活流程（日志/GUI 输出激活码）；
- WiFi 未连接且 `wifi.enabled = true` 时，先访问配网页面提交 WiFi，再继续激活/连接流程；
- 开启 `wakeword.enabled = true` 后，说唤醒词即可开始一轮对话（需自行编译 sherpa-onnx 并准备中文 KWS 模型，详见 `docs/TMALL_GENIE_ADAPT.md`）。

## 方糖适配说明

见 [docs/TMALL_GENIE_ADAPT.md](docs/TMALL_GENIE_ADAPT.md)，包括：

- 初代方糖（2018DP1614，MT8516）与方糖 R（2019DP1537，全志 R328-S2）/ 后期 TG6000A 的版本区分；
- root 后停原厂守护进程、断 OTA、确认 ALSA 音频设备的方法；
- WiFi 配网门户（含 AP 热点配网思路）用法；
- 语音唤醒方案与 sherpa-onnx 模型接入；
- systemd 服务示例与**待实机验证清单**。

## 已知限制 / 待办

- 尚未在真实方糖硬件上验证（音频设备节点、老 GLIBC 兼容、KWS 与录音的麦克风互斥等需实机联调）；
- 语音唤醒依赖外部进程；KWS 与客户端录音同时占用麦克风的问题目前需在脚本/流程层协调，后续可改为共享 PCM 或唤醒期间暂停 KWS；
- WiFi 配网依赖系统自带 `wpa_supplicant`/`wpa_cli`，如固件没有需自行适配；
- 上游未实现 MP3 下行解码；MCP、GUI 等能力与上游相同。

## 致谢与许可

- 上游项目：[haoyn231/xiaozhi_linux_rs](https://github.com/haoyn231/xiaozhi_linux_rs)（MIT），本仓库保留其 LICENSE 与全部版权声明；
- 小智协议与生态：xiaozhi-esp32 / xiaozhi-esp32-server 等开源项目；
- 本项目同样以 MIT 许可发布，详见 [LICENSE](LICENSE)。
#!/bin/sh
# 天猫精灵方糖（MT8516 / armhf Yocto 原厂固件）部署脚本
#
# 用法（把整个仓库或本脚本连同二进制拷到设备后，用 root 执行）：
#   BIN_SRC=/data/xiaozhi/xiaozhi_linux_rs sh scripts/tmall_genie/install.sh
#   INSTALL_DIR=/data/xiaozhi sh scripts/tmall_genie/install.sh
#
# 脚本会做：
#   1. 把二进制/配置/唤醒脚本放到 /data/xiaozhi（/ 是只读的，/data 可写）
#   2. 停止并禁用原厂语音/OTA/蓝牙相关 systemd 服务：
#      appmainprog、smartbox、ota、upgrade_app、6627_btservice、launcher_6627、ims、wmtd、factory 等
#   3. 安装并启动 xiaozhi.service（/etc/systemd/system/xiaozhi.service）
#
# 注意：会改动原厂服务启停状态（可通过恢复原厂固件/镜像还原）。
set -u

SERVICE_NAME="xiaozhi"
INSTALL_DIR="${INSTALL_DIR:-/data/xiaozhi}"
if [ -n "${BIN_SRC:-}" ]; then
  :
elif [ -f "./xiaozhi_linux_rs" ]; then
  BIN_SRC="./xiaozhi_linux_rs"
elif [ -f "$(dirname "$0")/../../target/armv7-unknown-linux-gnueabihf/release/xiaozhi_linux_rs" ]; then
  BIN_SRC="$(cd "$(dirname "$0")/../.." && pwd)/target/armv7-unknown-linux-gnueabihf/release/xiaozhi_linux_rs"
else
  BIN_SRC="$(dirname "$0")/xiaozhi_linux_rs"
fi

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

if [ "$(id -u)" != "0" ]; then
  echo "请用 root 运行本脚本" >&2
  exit 1
fi
if [ ! -f "$BIN_SRC" ]; then
  echo "找不到二进制文件: $BIN_SRC" >&2
  echo "请用 BIN_SRC=/path/to/xiaozhi_linux_rs 指定" >&2
  exit 1
fi

echo "== 1. 准备安装目录 $INSTALL_DIR =="
mkdir -p "$INSTALL_DIR/scripts" "$INSTALL_DIR/logs"
cp -f "$BIN_SRC" "$INSTALL_DIR/xiaozhi_linux_rs"
chmod 755 "$INSTALL_DIR/xiaozhi_linux_rs"

if [ -f "$REPO_ROOT/scripts/wakeword_sherpa_kws.sh" ]; then
  cp -f "$REPO_ROOT/scripts/wakeword_sherpa_kws.sh" "$INSTALL_DIR/scripts/wakeword_sherpa_kws.sh"
  chmod 755 "$INSTALL_DIR/scripts/wakeword_sherpa_kws.sh"
fi
if [ -f "$REPO_ROOT/scripts/mcp_iot_fallback.sh" ]; then
  cp -f "$REPO_ROOT/scripts/mcp_iot_fallback.sh" "$INSTALL_DIR/scripts/mcp_iot_fallback.sh"
  chmod 755 "$INSTALL_DIR/scripts/mcp_iot_fallback.sh"
fi
if [ -f "$SCRIPT_DIR/audio_init.sh" ]; then
  cp -f "$SCRIPT_DIR/audio_init.sh" "$INSTALL_DIR/audio_init.sh"
  chmod 755 "$INSTALL_DIR/audio_init.sh"
fi

# 本地 KWS 资源（sherpa_kws + model + keywords.txt）：如果仓库根或脚本目录提供了 kws 目录就一并部署
for kws_src in "$REPO_ROOT/kws" "$SCRIPT_DIR/kws"; do
  if [ -d "$kws_src" ] && [ -f "$kws_src/sherpa_kws" ]; then
    mkdir -p "$INSTALL_DIR/kws"
    cp -a "$kws_src/." "$INSTALL_DIR/kws/"
    chmod 755 "$INSTALL_DIR/kws/sherpa_kws"
    echo "已部署本地 KWS 资源: $INSTALL_DIR/kws"
    break
  fi
done

if [ ! -f "$INSTALL_DIR/xiaozhi_config.json" ]; then
  cp -f "$SCRIPT_DIR/xiaozhi_config.json" "$INSTALL_DIR/xiaozhi_config.json"
  echo "已生成配置模板: $INSTALL_DIR/xiaozhi_config.json（请修改 ws_url / ota_url 为你的小智服务端地址）"
else
  echo "保留已有配置: $INSTALL_DIR/xiaozhi_config.json"
fi

# 方糖 C1 外放走 DL1 → 2ND I2S → TFA9895（见 audio_init.sh），systemd 启动客户端前配置混音器
if [ -x "$INSTALL_DIR/audio_init.sh" ]; then
  "$INSTALL_DIR/audio_init.sh" || true
fi

# 采集用 ALSA 插件：genie_tdm(dsnoop 共享 hw:0,1) + genie_cap(主程序) + genie_kws(本地 KWS)
if [ -f "$SCRIPT_DIR/asoundrc" ]; then
  if [ -f /home/root/.asoundrc ] && ! cmp -s "$SCRIPT_DIR/asoundrc" /home/root/.asoundrc 2>/dev/null; then
    cp -f /home/root/.asoundrc "/home/root/.asoundrc.bak-$(date +%Y%m%d-%H%M%S)" 2>/dev/null || true
  fi
  cp -f "$SCRIPT_DIR/asoundrc" /home/root/.asoundrc
  echo "已写入 /home/root/.asoundrc (genie_tdm dsnoop + genie_cap + genie_kws)"
fi

echo "== 2. 音频/串口环境自检 =="
command -v aplay >/dev/null 2>&1 && aplay -l 2>/dev/null | head -20 || true
command -v arecord >/dev/null 2>&1 && arecord -l 2>/dev/null | head -20 || true

echo "== 3. 停止并禁用原厂服务 =="
ORIG_SERVICES="appmainprog smartbox ota upgrade_app 6627_btservice launcher_6627 ims wmtd factory presmartbox preota"
for s in $ORIG_SERVICES; do
  systemctl stop "$s.service" 2>/dev/null || true
done
# 清理可能残留的进程，防止和 xiaozhi 抢麦克风/喇叭
pkill -f '/usr/bin/appmainprog' 2>/dev/null || true
pkill -f '/usr/lib/smartbox/smart_box' 2>/dev/null || true
pkill -f '/usr/lib/smartbox/ota' 2>/dev/null || true
pkill -f '6620_launcher' 2>/dev/null || true
pkill -f '/usr/bin/btservice' 2>/dev/null || true

# / 可能是只读挂载，尝试 remount rw 才能写 /etc/systemd/system
if ! touch /etc/.xiaozhi_rw_test 2>/dev/null; then
  echo "根文件系统只读，尝试 remount rw..."
  mount -o remount,rw / 2>/dev/null || true
fi
if ! touch /etc/.xiaozhi_rw_test 2>/dev/null; then
  echo "!! 无法写入 /etc（根文件系统仍为只读），无法安装 systemd 服务。" >&2
  echo "   可手动执行 mount -o remount,rw / 后重跑本脚本，或临时手动运行：" >&2
  echo "   cd $INSTALL_DIR && ./xiaozhi_linux_rs" >&2
else
  rm -f /etc/.xiaozhi_rw_test
  for s in $ORIG_SERVICES; do
    systemctl disable "$s.service" 2>/dev/null || true
  done
fi

echo "== 4. 安装 systemd 服务 =="
UNIT_PATH="/etc/systemd/system/${SERVICE_NAME}.service"
if [ -w /etc/systemd/system ] || [ -w /etc ]; then
  cat > "$UNIT_PATH" <<EOF
[Unit]
Description=Tmall Genie Xiaozhi Client
After=network-online.target sound.target
Wants=network-online.target

[Service]
WorkingDirectory=$INSTALL_DIR
ExecStartPre=$INSTALL_DIR/audio_init.sh
ExecStart=$INSTALL_DIR/xiaozhi_linux_rs
Restart=always
RestartSec=3
Environment=RUST_LOG=info
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
EOF
  systemctl daemon-reload
  systemctl enable "$SERVICE_NAME.service" 2>/dev/null || true
  systemctl restart "$SERVICE_NAME.service" 2>/dev/null || true
  echo "已启动 $SERVICE_NAME.service，状态："
  systemctl --no-pager --full status "$SERVICE_NAME.service" 2>/dev/null | head -20 || true
else
  echo "跳过 systemd 安装（/etc 不可写）"
fi

echo ""
echo "完成。日志查看: journalctl -u $SERVICE_NAME -f"
echo "配置路径: $INSTALL_DIR/xiaozhi_config.json"
echo "如音频设备号不同，请先用 arecord -l / aplay -l 确认后修改 capture_device / playback_device。"
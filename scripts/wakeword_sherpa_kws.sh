#!/bin/sh
# 方糖 C1 本地唤醒词引擎（sherpa-onnx KWS，CPU 软解码）
# 监听 genie_kws（由 /home/root/.asoundrc 的 dsnoop 从 4ch TDM 的 ch0 共享采集并转 16k mono）。
# 命中时 sherpa 会在 stdout 打印带 "keyword" 字段的 JSON 行，主程序 src/wakeword.rs 识别后触发 listen start。
set -u

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
INSTALL_BASE=$(dirname "$SCRIPT_DIR")
KWS_DIR="${KWS_DIR:-$INSTALL_BASE/kws}"
KWS_BIN="${KWS_BIN:-$KWS_DIR/sherpa_kws}"
KWS_MODEL_DIR="${KWS_MODEL_DIR:-$KWS_DIR/model}"
KWS_KEYWORDS_FILE="${KWS_KEYWORDS_FILE:-$KWS_DIR/keywords.txt}"
KWS_PROVIDER="${KWS_PROVIDER:-cpu}"
KWS_THREADS="${KWS_THREADS:-1}"
KWS_DEVICE="${KWS_DEVICE:-genie_kws}"
# 默认 0.25 对远场说话偏严格；降到 0.18 提升唤醒灵敏度（本地唤醒后再上传，误唤醒代价较低）
KWS_THRESHOLD="${KWS_THRESHOLD:-0.18}"

if [ ! -x "$KWS_BIN" ]; then
  echo "wakeword: 找不到 KWS 引擎 $KWS_BIN" >&2
  exit 127
fi
if [ ! -f "$KWS_MODEL_DIR/encoder.onnx" ] || [ ! -f "$KWS_MODEL_DIR/decoder.onnx" ] || [ ! -f "$KWS_MODEL_DIR/joiner.onnx" ] || [ ! -f "$KWS_MODEL_DIR/tokens.txt" ]; then
  echo "wakeword: 模型目录缺少 encoder/decoder/joiner/tokens.txt: $KWS_MODEL_DIR" >&2
  exit 127
fi
if [ ! -f "$KWS_KEYWORDS_FILE" ]; then
  echo "wakeword: 找不到关键词文件 $KWS_KEYWORDS_FILE" >&2
  exit 127
fi

exec "$KWS_BIN" \
  --tokens="$KWS_MODEL_DIR/tokens.txt" \
  --encoder="$KWS_MODEL_DIR/encoder.onnx" \
  --decoder="$KWS_MODEL_DIR/decoder.onnx" \
  --joiner="$KWS_MODEL_DIR/joiner.onnx" \
  --keywords-file="$KWS_KEYWORDS_FILE" \
  --model-type=zipformer2 \
  --provider="$KWS_PROVIDER" \
  --num-threads="$KWS_THREADS" \
  --keywords-threshold="$KWS_THRESHOLD" \
  "$KWS_DEVICE" 2>&1

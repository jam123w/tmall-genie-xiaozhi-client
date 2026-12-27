#!/usr/bin/env bash
# 语音唤醒引擎适配脚本（供 src/wakeword.rs 调用）
#
# 作用：持续监听麦克风，检测到唤醒词后往 stdout 打印一行包含唤醒词（或 WAKE）的文本。
# 默认对接 sherpa-onnx 的 Keyword Spotter（KWS），输出格式由模型/示例程序决定，
# 只要包含配置里的 wake_word（默认「小智」）或 "WAKE"/"DETECTED" 就会被主程序识别。
#
# 依赖：
#   1. 编译 sherpa-onnx（开启 KWS 示例）：https://github.com/k2-fsa/sherpa-onnx
#   2. 下载中文 KWS 模型，例如：
#      sherpa-onnx-kws-zipformer-wenetspeech-3.3M-2024-01-01
#      模型内含 tokens.txt / encoder-*.onnx / decoder-*.onnx / joiner-*.onnx
#   3. 按模型文档生成 keywords 文件（关键词 + 音素序列，例如「小智」对应的 tokens）
#
# 可通过环境变量覆盖路径：
#   KWS_BIN             KWS 可执行文件路径（默认 ./sherpa-onnx-keyword-spotter）
#   KWS_MODEL_DIR       模型目录
#   KWS_KEYWORDS_FILE   关键词文件
#   KWS_PROVIDER        cpu / cuda 等（默认 cpu）
#   KWS_THREADS         推理线程数（默认 1，方糖 CPU 弱，建议 1）
set -euo pipefail

KWS_BIN="${KWS_BIN:-./sherpa-onnx-keyword-spotter}"
KWS_MODEL_DIR="${KWS_MODEL_DIR:-./models/sherpa-onnx-kws-zipformer-wenetspeech-3.3M-2024-01-01}"
KWS_KEYWORDS_FILE="${KWS_KEYWORDS_FILE:-./models/keywords_xiaozhi.txt}"
KWS_PROVIDER="${KWS_PROVIDER:-cpu}"
KWS_THREADS="${KWS_THREADS:-1}"

if [ ! -x "$KWS_BIN" ]; then
  echo "wakeword: 找不到 KWS 引擎 $KWS_BIN（请编译 sherpa-onnx 并设置 KWS_BIN）" >&2
  exit 127
fi
if [ ! -d "$KWS_MODEL_DIR" ]; then
  echo "wakeword: 找不到模型目录 $KWS_MODEL_DIR（请设置 KWS_MODEL_DIR）" >&2
  exit 127
fi

# 自动定位模型文件（不同导出版本文件名带 epoch/chunk 后缀）
ENCODER=$(ls "$KWS_MODEL_DIR"/encoder*.onnx 2>/dev/null | head -n1 || true)
DECODER=$(ls "$KWS_MODEL_DIR"/decoder*.onnx 2>/dev/null | head -n1 || true)
JOINER=$(ls "$KWS_MODEL_DIR"/joiner*.onnx 2>/dev/null | head -n1 || true)
TOKENS="$KWS_MODEL_DIR/tokens.txt"

if [ -z "$ENCODER" ] || [ -z "$DECODER" ] || [ -z "$JOINER" ] || [ ! -f "$TOKENS" ]; then
  echo "wakeword: 模型目录缺少 encoder/decoder/joiner/tokens.txt: $KWS_MODEL_DIR" >&2
  exit 127
fi
if [ ! -f "$KWS_KEYWORDS_FILE" ]; then
  echo "wakeword: 找不到关键词文件 $KWS_KEYWORDS_FILE" >&2
  exit 127
fi

# 说明：不同版本 sherpa-onnx 的 KWS 示例参数可能略有差异，
# 请以 `sherpa-onnx-keyword-spotter --help` 为准；若参数不同在此调整。
exec "$KWS_BIN" \
  --tokens="$TOKENS" \
  --encoder="$ENCODER" \
  --decoder="$DECODER" \
  --joiner="$JOINER" \
  --keywords-file="$KWS_KEYWORDS_FILE" \
  --provider="$KWS_PROVIDER" \
  --num-threads="$KWS_THREADS"

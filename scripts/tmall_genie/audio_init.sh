#!/bin/sh
# Tmall Genie C1 (MT8516) 内部 codec ADDA 喇叭通路初始化
# 该机型外置 TFA9895 启动失败（tfa_start err 5），实际外放走 MT8516 内部
# Audio Amp -> HPOUT -> 外置 tas5751 功放，不经过 TFA 数字功放。
# 在启动 xiaozhi 客户端前执行（root），可重复执行。
CARD="${AUDIO_CARD:-0}"
VOL="${TAS5751_VOLUME:-75}"

cset() {
    amixer -c "$CARD" cset name="$1" "$2" >/dev/null 2>&1
}

# 关闭 I2S -> TFA 数字通路，改走内部 ADDA 模拟通路
cset 'I2S O03_O04 Switch' 0
cset 'INT ADDA O03_O04 Switch' 1
# 内部 Audio Amp 输出到 HPOUT (O03/O04) 和 LINEOUT (O05/O06) 的开关矩阵
cset 'O03 I05 Switch' 1
cset 'O04 I06 Switch' 1
cset 'O05 I05 Switch' 1
cset 'O06 I06 Switch' 1
# HPOUT 选择内部 Audio Amp 输出；LINEOUT 不选 Voice Amp
cset 'HPOUT Mux' AUDIO_AMP
cset 'LINEOUT Mux' OPEN
cset 'Codec_DL_Switch' Off
# 内部功放增益 (0..7) 与外置功放音量 (0..100)
cset 'Audio Amp Playback Volume' 4,4
cset 'tas5751 Master Volume' "$VOL"
cset 'Master Switch' on
cset 'Master Switch X' on
cset 'Master Volume' 100
cset 'Master Volume X' 100
cset 'tfa Stop' off
exit 0

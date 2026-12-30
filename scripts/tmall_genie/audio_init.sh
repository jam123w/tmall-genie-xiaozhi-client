#!/bin/sh
# Tmall Genie C1 (MT8516) speaker route: DL1 -> 2ND I2S (O00/O01) -> TFA9895
# Also detach DL1 from internal codec ADDA so capture channel is not saturated.
CARD="${AUDIO_CARD:-0}"
VOL="${TAS5751_VOLUME:-75}"

cset() {
    amixer -c "$CARD" cset name="$1" "$2" >/dev/null 2>&1
}

# Disconnect internal codec ADDA path (previous route caused capture feedback / buzzing)
cset 'O03 I05 Switch' 0
cset 'O04 I06 Switch' 0
cset 'O05 I05 Switch' 0
cset 'O06 I06 Switch' 0
cset 'INT ADDA O03_O04 Switch' 0
cset 'I2S O03_O04 Switch' 0
cset 'HPOUT Mux' OPEN
cset 'LINEOUT Mux' OPEN
cset 'Codec_DL_Switch' Off

# Route DL1 playback to 2ND I2S pins (O00/O01), which clock TFA9895 and make it cold-start normally
cset 'O00 I05 Switch' 1
cset 'O01 I06 Switch' 1

# External speaker volume
cset 'tas5751 Master Volume' "$VOL"
cset 'tfa Stop' off
exit 0

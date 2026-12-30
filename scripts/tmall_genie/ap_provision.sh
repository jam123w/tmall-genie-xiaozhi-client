#!/bin/sh
# 小智方糖热点配网：切到 MTK AP 模式 (ap0)，启动 hostapd + udhcpd + 配网门户，
# 一直保持 AP 等待手机提交 WiFi 账号；提交后切回 STA 模式并恢复 wifimanager。
# 无超时自动退出：portal/hostapd/udhcpd 意外退出会自动拉起。
PATH=/sbin:/bin:/usr/sbin:/usr/bin:/data/local/bin
LOG=/data/local/log/ap_provision.log
WPA_CLI=/usr/sbin/wpa_cli
CTRL=/tmp/wpa_supplicant
mkdir -p /data/local/log /data/xiaozhi

log() {
    echo "$(date '+%F %T') $*" >> "$LOG" 2>/dev/null
}

start_udhcpd() {
    : > /tmp/udhcpd.leases
    /usr/sbin/udhcpd -f /data/local/etc/udhcpd.conf >> /data/local/log/udhcpd.log 2>&1 &
    [ -z "$UDHCPD_PID" ] && UDHCPD_PID=$!
}

start_hostapd() {
    if ! pidof hostapd >/dev/null 2>&1; then
        /data/local/bin/hostapd -B -P /tmp/hap.pid /data/local/etc/hostapd.conf >> /tmp/hap.log 2>&1
        sleep 1
    fi
}

start_portal() {
    /data/local/bin/wifi-portal >> /data/local/log/wifi_portal.log 2>&1 &
    PORTAL_PID=$!
}

# 尽量在切 AP 之前扫描一次附近 WiFi，供配网页下拉列表使用。
"$WPA_CLI" -p "$CTRL" -i wlan0 scan >/dev/null 2>&1
sleep 2
"$WPA_CLI" -p "$CTRL" -i wlan0 scan_results 2>/dev/null | \
    awk -F '\t' 'NR>1 && $5 != "" {print $5}' | sort -u > /tmp/wifi_scan.txt
log "AP provisioning start; scan_count=$(wc -l < /tmp/wifi_scan.txt 2>/dev/null)"

# 停掉原厂 WiFi 管理器和 STA supplicant，避免与 AP 模式冲突。
systemctl stop wifimanager.service >/dev/null 2>&1
killall wpa_supplicant 2>/dev/null
sleep 1
ifconfig wlan0 down 2>/dev/null

# 通过 MTK 私有节点切到 AP 模式，驱动会创建 ap0 接口。
echo AP > /dev/wmtWifi
sleep 2
ifconfig ap0 up
ifconfig ap0 192.168.188.1 netmask 255.255.255.0

rm -f /tmp/provision_submitted /tmp/hap.log
UDHCPD_PID=""
start_udhcpd
start_hostapd
start_portal
log "portal started pid=$PORTAL_PID ssid=Xiaozhi-Setup ip=192.168.188.1 (waiting until submitted)"

i=0
while true; do
    if [ -f /tmp/provision_submitted ]; then
        log "credentials submitted after ${i}s"
        break
    fi
    if ! kill -0 "$UDHCPD_PID" 2>/dev/null; then
        log "udhcpd exited, restarting"
        UDHCPD_PID=""
        start_udhcpd
    fi
    if ! pidof hostapd >/dev/null 2>&1; then
        log "hostapd exited, restarting"
        start_hostapd
    fi
    if ! kill -0 "$PORTAL_PID" 2>/dev/null; then
        log "portal exited, restarting"
        start_portal
        log "portal restarted pid=$PORTAL_PID"
    fi
    i=$((i + 1))
    sleep 1
done

kill "$PORTAL_PID" 2>/dev/null
kill "$UDHCPD_PID" 2>/dev/null
killall udhcpd 2>/dev/null
killall hostapd 2>/dev/null
sleep 1
ifconfig ap0 down 2>/dev/null

# 切回 STA 模式。
echo 1 > /dev/wmtWifi
sleep 2
ifconfig wlan0 up 2>/dev/null
systemctl start wifimanager.service >/dev/null 2>&1

i=0
while [ "$i" -lt 10 ]; do
    "$WPA_CLI" -p "$CTRL" -i wlan0 status >/dev/null 2>&1 && break
    i=$((i + 1))
    sleep 1
done

if [ -f /tmp/provision_submitted ]; then
    rm -f /tmp/provision_submitted
    /data/xiaozhi/net_up.sh >/dev/null 2>&1
fi
log "AP provisioning exited"
exit 0

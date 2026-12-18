#!/usr/bin/env bash
# Saves the Wi-Fi networks the Pi should join, in order of preference:
# your phone hotspot first, the factory Wi-Fi second. Run once on the Pi:
#   sudo bash edge-rs/deploy/wifi-presets.sh "<hotspot name>" "<factory Wi-Fi name>"
# It asks for each password (nothing goes into shell history or the process
# list). Pass "" to skip one and run again later to add it.
set -euo pipefail

[[ $EUID -eq 0 ]] || { echo "Run with sudo." >&2; exit 1; }
command -v nmcli >/dev/null || { echo "NetworkManager (nmcli) not found." >&2; exit 1; }

dir=/etc/NetworkManager/system-connections

save() {
    local id=$1 ssid=$2 priority=$3 psk
    [[ -n $ssid ]] || return 0
    read -r -s -p "Password for \"$ssid\": " psk; echo
    if (( ${#psk} < 8 )); then echo "A WPA password has at least 8 characters." >&2; exit 1; fi
    if [[ $ssid == *$'\n'* || $psk == *$'\n'* ]]; then echo "Line breaks are not allowed." >&2; exit 1; fi
    nmcli connection delete "$id" >/dev/null 2>&1 || true
    install -m 600 -o root -g root /dev/null "$dir/$id.nmconnection"
    cat > "$dir/$id.nmconnection" <<KEYFILE
[connection]
id=$id
type=wifi
interface-name=wlan0
autoconnect=true
autoconnect-priority=$priority
autoconnect-retries=0

[wifi]
mode=infrastructure
ssid=$ssid

[wifi-security]
key-mgmt=wpa-psk
psk=$psk

[ipv4]
method=auto

[ipv6]
method=auto
KEYFILE
    echo "Saved \"$ssid\" as $id (priority $priority)."
}

save airthra-hotspot "${1:-}" 100
save airthra-factory "${2:-}" 50
nmcli connection reload
nmcli radio wifi on

if ! nmcli -t -f GENERAL.STATE device show wlan0 | grep -q '(connected)'; then
    nmcli --wait 30 connection up airthra-hotspot >/dev/null 2>&1 \
        || nmcli --wait 30 connection up airthra-factory >/dev/null 2>&1 \
        || echo "Neither network is in range now; the Pi joins when one is."
fi
nmcli -f NAME,DEVICE connection show --active
echo "Clock set from the internet: $(timedatectl show -p NTPSynchronized --value)"

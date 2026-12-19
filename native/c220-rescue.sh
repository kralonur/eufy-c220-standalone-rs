#!/bin/sh
# Shared rescue-network helper. Sourced by the button watcher and the boot
# recovery script so both agree on one definition of "the rescue network".
#
# The camera cannot host an access point - the factory rootfs ships no hostapd
# and no DHCP server - so rescue always means *joining* a known hotspot, which is
# also what the vendor firmware did. Defaults are the vendor's own rescue
# credentials so a phone hotspot created by the Eufy app works unchanged.
#
# This file defines functions only; sourcing it must have no side effects.

RESCUE_CONFIG=/home/nvram/system/standalone_rescue.conf
RESCUE_SSID_DEFAULT=RescueAP
RESCUE_PSK_DEFAULT=12345678
# The stored copy the Wi-Fi bootstrap reads on the next boot.
RESCUE_STORED=/home/nvram/fs_config/wpa_supplicant.conf
# A rescue profile for this boot only. The Wi-Fi bootstrap prefers it over the
# stored one while it exists; /tmp is RAM, so a reboot drops it.
RESCUE_BOOT_PROFILE=/tmp/c220-rescue-wpa_supplicant.conf

# Read one key from the override file. The file is parsed, never sourced: a
# writable NVRAM file must not be able to run commands as root.
rescue_value_of() {
    key=$1
    [ -r "$RESCUE_CONFIG" ] || return 1
    grep -E "^[[:space:]]*${key}[[:space:]]*=" "$RESCUE_CONFIG" 2>/dev/null \
        | head -n 1 \
        | sed -e 's/^[^=]*=//' -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' \
            -e 's/^"//' -e 's/"$//'
}

# Reject anything that could break out of the quoted wpa_supplicant fields.
rescue_value_is_safe() {
    case "$1" in
        *'"'*|*\\*) return 1 ;;
    esac
    control_bytes=$(printf '%s' "$1" | LC_ALL=C tr -dc '\000-\037\177' | wc -c | tr -d ' ')
    [ "$control_bytes" -eq 0 ]
}

rescue_ssid() {
    ssid=$(rescue_value_of SSID) || ssid=
    if [ -z "$ssid" ] || ! rescue_value_is_safe "$ssid"; then
        ssid=$RESCUE_SSID_DEFAULT
    fi
    printf '%s' "$ssid"
}

rescue_psk() {
    psk=$(rescue_value_of PSK) || psk=
    if [ -z "$psk" ] || ! rescue_value_is_safe "$psk"; then
        psk=$RESCUE_PSK_DEFAULT
    fi
    printf '%s' "$psk"
}

# Publish a complete profile directly. Only the Wi-Fi loop writes the running
# supplicant's configuration; using that file as scratch races a reconnect.
rescue_write_profile() {
    persist=${1:-0}
    ssid=$(rescue_ssid)
    psk=$(rescue_psk)
    if [ "$persist" = 1 ]; then
        mkdir -p /home/nvram/fs_config || return 1
        target=$RESCUE_STORED
    else
        target=$RESCUE_BOOT_PROFILE
    fi
    (umask 077; cat >"$target.tmp" <<EOF
ctrl_interface=/var/run/wpa_supplicant
update_config=1
network={
id_str="c220-rescue"
ssid="$ssid"
key_mgmt=WPA-PSK
psk="$psk"
pairwise=CCMP TKIP
group=CCMP TKIP WEP104 WEP40
scan_ssid=1
}
EOF
    ) || return 1
    mv -f "$target.tmp" "$target"
}

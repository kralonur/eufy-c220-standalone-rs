#!/bin/sh
# Keep wlan0 associated with the saved network.
#
# The standalone image removes the factory vendor application, which used to be
# the component that started the supplicant and the DHCP client. Without this
# wrapper the camera boots with the Wi-Fi driver loaded and no client, so it
# never joins the LAN and cannot be reached or repaired over the network.
#
# This script supplies the stored profile, starts the supplicant and the DHCP
# client, and retries until an address exists. One failed attempt must never be
# final, because the driver loads asynchronously and the access point can be slow
# or briefly absent at boot.
#
# It does what the preserved vendor /home/script/wificonnect_c.sh does, except
# for that script's last step: copying the runtime profile back over the stored
# one in NVRAM. Run on every retry while the access point is down, that rewrote
# the jffs2 profile every few seconds, so a power cut could leave it truncated;
# it also persisted a rescue profile meant for one boot.

PROFILE=/home/nvram/fs_config/wpa_supplicant.conf
# A one-boot rescue profile written by the button; preferred while it exists.
RESCUE_BOOT_PROFILE=/tmp/c220-rescue-wpa_supplicant.conf
RUNTIME=/var/run/wpa_supplicant/wpa_supplicant.conf
MODULE_DIR=/oem/usr/ko
LOG_FILE=/tmp/c220-wifi.log
MAX_LOG_BYTES=65536
# Longest we wait for the asynchronously loaded driver to create wlan0.
MODULE_WAIT_SECONDS=90
# Delay between association attempts and between health checks.
RETRY_SECONDS=15
# Delay before retrying while no Wi-Fi profile exists at all.
UNCONFIGURED_SECONDS=30

log_message() {
    printf '%s %s\n' "$(date '+%H:%M:%S')" "$*" >>"$LOG_FILE"
}

trim_log() {
    if [ -f "$LOG_FILE" ] && [ "$(wc -c <"$LOG_FILE" 2>/dev/null || echo 0)" -gt "$MAX_LOG_BYTES" ]; then
        tail -n 200 "$LOG_FILE" >"$LOG_FILE.tmp" 2>/dev/null &&
            mv -f "$LOG_FILE.tmp" "$LOG_FILE" 2>/dev/null || true
    fi
}

# Bringing up Wi-Fi deliberately does not depend on the service configuration.
# This camera is headless: the network is the only management path, so a
# missing or invalid standalone_auth.conf must not also remove the ability to
# repair it. Nothing listens on that network until the firmware accepts its own
# configuration, so there is no exposure in starting the link first.

wait_for_interface() {
    waited=0
    while [ ! -e /sys/class/net/wlan0 ]; do
        [ "$waited" -ge "$MODULE_WAIT_SECONDS" ] && return 1
        sleep 3
        waited=$((waited + 3))
    done
    return 0
}

wlan0_has_address() {
    ifconfig wlan0 2>/dev/null | grep -q 'inet addr'
}

supplicant_running() {
    ps 2>/dev/null | grep -q '[w]pa_supplicant'
}

# The vendor connect sequence, without its copy back into NVRAM.
connect() {
    ifconfig wlan0 0.0.0.0
    ifconfig wlan0 down
    sleep 0.5
    ifconfig wlan0 up
    sleep 1
    # By full command line, as the vendor script does: the process name is
    # truncated, and only the wlan0 DHCP client is ours to stop.
    for pid in $(ps | awk '/[w]pa_supplicant/ || /[u]dhcpc -i wlan0/ {print $1}'); do
        kill -9 "$pid" 2>/dev/null
    done
    rm -f /tmp/resolv.conf
    /usr/bin/wpa_supplicant_nl80211 -Dnl80211 -iwlan0 -c "$RUNTIME" |
        awk '/reason=WRONG_KEY/ {print $0; fflush() }' >/tmp/wpa.log &
    sleep 4
    udhcpc -i wlan0 &
}

# An address alone can be left over from the owner's LAN. The supplicant
# must report a completed association with the tagged rescue network.
rescue_connected() {
    status=$(/usr/bin/wpa_cli -p /var/run/wpa_supplicant -i wlan0 status 2>/dev/null) || return 1
    printf '%s\n' "$status" | grep -qx 'wpa_state=COMPLETED' &&
        printf '%s\n' "$status" | grep -qx 'id_str=c220-rescue'
}

trim_log
log_message "Wi-Fi bootstrap started"
active_profile=$PROFILE
rescue_shell_started=0

while :; do
    if [ -e /home/nvram/system/.c220-reset-pending ] ||
        [ -e /home/nvram/system/.c220-provision-pending ]; then
        log_message 'NVRAM recovery pending; stopping Wi-Fi bootstrap'
        exit 1
    fi
    if ! wait_for_interface; then
        log_message "wlan0 missing after ${MODULE_WAIT_SECONDS}s; reloading the driver"
        (cd "$MODULE_DIR" && ./insmod_wifi.sh) >>"$LOG_FILE" 2>&1
        trim_log
        sleep "$RETRY_SECONDS"
        continue
    fi

    if [ -s "$RESCUE_BOOT_PROFILE" ]; then
        source_profile=$RESCUE_BOOT_PROFILE
    elif [ "$rescue_shell_started" = 1 ]; then
        # telnetd outlives this loop. Never reconnect it to the owner LAN
        # if a failed reset or manual cleanup removed the rescue profile.
        log_message 'rescue profile removed; reboot required to leave rescue'
        exit 1
    elif [ -s "$PROFILE" ]; then
        source_profile=$PROFILE
    else
        log_message "no saved Wi-Fi profile at $PROFILE; waiting for provisioning"
        sleep "$UNCONFIGURED_SECONDS"
        continue
    fi

    if [ "$active_profile" = "$source_profile" ] && wlan0_has_address && supplicant_running; then
        if [ "$source_profile" != "$RESCUE_BOOT_PROFILE" ] || [ "$rescue_shell_started" = 1 ]; then
            sleep "$RETRY_SECONDS"
            continue
        fi
        if rescue_connected && [ -x /usr/sbin/telnetd ]; then
            /usr/sbin/telnetd -p 23 -l /bin/sh >/dev/null 2>&1 &
            rescue_shell_started=1
            log_message "rescue associated: maintenance shell started for this boot"
            continue
        fi
    fi

    if ! (umask 077; mkdir -p /var/run/wpa_supplicant &&
        cat "$source_profile" >"$RUNTIME.tmp" && mv -f "$RUNTIME.tmp" "$RUNTIME"); then
        log_message "could not install $source_profile; retrying"
        sleep "$RETRY_SECONDS"
        continue
    fi
    active_profile=$source_profile
    log_message "connecting with $source_profile"
    connect >>"$LOG_FILE" 2>&1
    if wlan0_has_address; then
        log_message "wlan0 up: $(ifconfig wlan0 | awk '/inet addr/ {print $2, $4}')"
    else
        log_message "no address yet after this attempt; DHCP may still be settling"
    fi
    trim_log
    sleep "$RETRY_SECONDS"
done

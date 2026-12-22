#!/bin/sh
# Return the camera to an unprovisioned state, as if it had never been set up.
#
# For a community build the camera changes hands, so the reset has to leave
# nothing of the previous owner behind: no Wi-Fi credentials, no TLS key or
# certificate, no Digest passwords, no MQTT or ONVIF settings, no opt-in markers.
# What it deliberately keeps is the vendor's own NVRAM identity - the board
# serial, country, the factory database and logs - because those identify the
# hardware rather than the deployment, and nothing here can regenerate them.
#
# After a reset the camera has no Wi-Fi profile and no security config, so the
# boot recovery starts the provisioning shell and the Wi-Fi bootstrap joins the
# rescue network. That is the vendor's out-of-the-box state: a new owner connects
# to the rescue hotspot, reaches the shell and provisions the camera.
#
# DRY_RUN=1 lists what would be removed and changes nothing.
set -u

NV=/home/nvram/system
DRY_RUN=${DRY_RUN:-0}
RESET=$NV/.c220-reset-pending
JOURNAL=$NV/.c220-provision

# Everything this deployment provisioned. Glob-free and explicit so the list can
# be reviewed, with the MQTT backups handled separately below.
PROVISIONED_FILES="
/home/nvram/fs_config/wpa_supplicant.conf
/home/nvram/config/eufy_wifi.conf
/home/nvram/config/eufy_wifi_configured
/var/run/wpa_supplicant/wpa_supplicant.conf
/tmp/c220-rescue-wpa_supplicant.conf
$NV/.standalone_rtsp_cert.pem.tmp
$NV/.standalone_rtsp_key.pem.tmp
$NV/standalone_rtsp_cert.pem
$NV/standalone_rtsp_key.pem
$NV/standalone_rtsp_password
$NV/standalone_http_password
$NV/standalone_onvif_password
$NV/standalone_onvif.conf
$NV/standalone_mqtt.conf
$NV/standalone_mqtt_password
$NV/standalone_mqtt_ca.pem
$NV/standalone_rescue.conf
$NV/.standalone_audio_enable
$NV/.standalone_speaker_enable
$NV/.standalone_insecure_bringup
$NV/.maintenance_enable
$NV/.last_known_time
"

if [ "$DRY_RUN" = 1 ]; then
    printf 'factory reset dry run; would remove:\n'
elif ! grep -qs ' /home/nvram jffs2 rw,' /proc/mounts; then
    echo 'factory reset failed: NVRAM is not mounted read-write' >&2
    exit 1
fi

remove_file() {
    if [ "$DRY_RUN" = 1 ]; then
        if [ -e "$1" ] || [ -L "$1" ]; then printf '  %s\n' "$1"; fi
    elif ! rm -f "$1"; then
        echo "factory reset failed: cannot remove $1; not rebooting" >&2
        exit 1
    fi
}

# Persist intent before removing even one file. Replaying a reset never
# restores a previous owner's backups, even if provisioning was interrupted.
if [ "$DRY_RUN" = 1 ]; then
    printf '  %s (including provisioning backups)\n' "$JOURNAL"
else
    if [ "${1:-}" = --resume ]; then
        [ -f "$RESET" ] || exit 1
    else
        mkdir -p "$NV" && touch "$RESET" && sync || exit 1
    fi
    rm -rf "$JOURNAL" || exit 1
fi
remove_file "$NV/.c220-provision-pending"

# Recovery writes sibling .tmp files; the firmware stages TLS in hidden
# siblings (listed explicitly above). Both can survive interrupted writes.
for file in $PROVISIONED_FILES; do
    remove_file "$file.tmp"
    remove_file "$file"
done
for file in "$NV"/standalone_mqtt.conf.bak-*; do
    remove_file "$file"
done
# Keep auth until the old owner's network and opt-ins are durably gone.
if [ "$DRY_RUN" != 1 ]; then sync || exit 1; fi
remove_file "$NV/standalone_auth.conf.tmp"
remove_file "$NV/standalone_auth.conf"
[ "$DRY_RUN" = 1 ] && exit 0

# Leave the marker across reboot to fence off reconnects and repeat cleanup
# after running services have stopped. Only early boot may finish the reset.
sync || exit 1
if [ "${1:-}" = --resume ]; then
    rm -f "$RESET" && sync || exit 1
    exit 0
fi

# The card recovery and the button watcher live in the read-only image, so they
# survive this: a reset camera can still be provisioned from a card or by holding
# the button again.
reboot -f

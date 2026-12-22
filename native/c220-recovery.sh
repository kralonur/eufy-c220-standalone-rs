#!/bin/sh
# Bounded SD-card recovery for a camera that cannot be reached any other way.
#
# Why this exists: this camera is headless and its only management path is the
# network. Physical access is slow and was the cause of two lockouts, so the
# device keeps one narrow, card-based path that works with no network, no valid
# configuration, and no running service. It deliberately does NOT look at
# anything else on the card: no scripts are executed, no NVRAM scripts are
# sourced, and there are no vendor factory/SD script hooks.
#
# The card is read-only and the recognised files are data:
#
#   wifi.txt         SSID=... PSK=... MODE=WPA|WEP|NONE
#                    Writes the supplicant profile the Wi-Fi bootstrap uses, so
#                    the camera can be moved to a new network with no console.
#   provision.txt    SSID=... PSK=... MODE=... plus RTSP_USER, RTSP_PASSWORD,
#                    HTTP_USER, HTTP_PASSWORD and optionally RTSPS_PORT,
#                    NTP_HOST and HOST_NAME (the camera's own name, for mDNS and
#                    for its certificate). Writes the network and the credentials,
#                    which is the whole setup for a new owner and needs no shell
#                    at all.
#   cert.pem,        Optional certificate and key to install instead of letting
#   key.pem          the firmware generate a self-signed pair.
#   maintenance.txt  Starts the root shell on port 23 for this boot only.
#
# Security: whoever can insert a card can open a root shell or point the camera
# at another network. That is the same physical access this device already
# cannot defend against, so the card slot is a credential - keep it somewhere
# the camera's credentials deserve.
set -u
umask 077
export LC_ALL=C

# The mount point is overridable so the provisioning path can be exercised with a
# directory of card files and no card slot, the same way the button script allows
# its shared library to be replaced.
card_directory=${SD_MOUNT:-}
SD_MOUNT=${SD_MOUNT:-/tmp/sd}
# A card may be a partitioned volume (mmcblk1p1) or a bare filesystem on the
# whole device (mmcblk1), and the slot it lands on is not guaranteed, so every
# plausible name is tried instead of assuming one.
SD_DEVICES="/dev/mmcblk1p1 /dev/mmcblk1 /dev/mmcblk0p1 /dev/mmcblk0"
# The MMC controller publishes a card during kernel probe, which is well before
# this hook runs, and this slot has no card-detect GPIO, so a card that will be
# found is normally already there. The grace therefore only covers a controller
# still bringing the card up, and the mount retry covers a card that is present
# but not ready to mount yet. Both are short on purpose: this hook runs before
# the services, so every second waited here is a second the camera is not
# watching. A card must be inserted before the camera is powered on.
CARD_NODE_GRACE_SECONDS=${CARD_NODE_GRACE_SECONDS:-2}
CARD_MOUNT_RETRY_SECONDS=${CARD_MOUNT_RETRY_SECONDS:-4}
# Longest one mount attempt may take. A failing card can hang a vfat mount in
# the kernel, and this hook runs before the services, so an unbounded mount
# would stall the whole boot.
CARD_MOUNT_TIMEOUT_SECONDS=${CARD_MOUNT_TIMEOUT_SECONDS:-10}
CARD_READ_TIMEOUT_SECONDS=${CARD_READ_TIMEOUT_SECONDS:-10}
work=/tmp/c220-card.$$
PROVISION_TXT="$work/provision"
WIFI_TXT="$work/wifi"
MAINTENANCE_TXT="$work/maintenance"
CARD_CERT="$work/cert"
CARD_KEY="$work/key"
PROFILE=/home/nvram/fs_config/wpa_supplicant.conf
SYSTEM_DIR=/home/nvram/system
SECURITY_CONFIG=$SYSTEM_DIR/standalone_auth.conf
RTSP_PASSWORD_FILE=$SYSTEM_DIR/standalone_rtsp_password
HTTP_PASSWORD_FILE=$SYSTEM_DIR/standalone_http_password
CERT_FILE=$SYSTEM_DIR/standalone_rtsp_cert.pem
KEY_FILE=$SYSTEM_DIR/standalone_rtsp_key.pem
LOG_FILE=/tmp/c220-recovery.log
JOURNAL=$SYSTEM_DIR/.c220-provision
PENDING=$SYSTEM_DIR/.c220-provision-pending
RESET=$SYSTEM_DIR/.c220-reset-pending
TARGETS="$RTSP_PASSWORD_FILE $HTTP_PASSWORD_FILE $KEY_FILE $CERT_FILE $PROFILE $SECURITY_CONFIG"

# Bounds for values accepted from the card. They are generous for real use and
# small enough that a malformed file cannot fill NVRAM or hide in a log line.
MAX_USERNAME_LENGTH=32
MAX_SECRET_LENGTH=128
MAX_HOST_LENGTH=64
DEFAULT_RTSPS_PORT=322

# Shared definition of the rescue network, used for the unprovisioned state below.
RESCUE_LIB=${RESCUE_LIB:-/home/script/c220-rescue.sh}
. "$RESCUE_LIB"

log_message() {
    printf '%s %s\n' "$(date '+%H:%M:%S')" "$*" >>"$LOG_FILE"
}

# Read one key from a data file. Files are parsed, never sourced: sourcing one
# would let a card run arbitrary commands as root.
value_of() {
    key=$1
    file=$2
    grep -E "^[[:space:]]*${key}[[:space:]]*=" "$file" 2>/dev/null \
        | head -n 1 \
        | sed -e 's/^[^=]*=//' -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' \
            -e 's/^"//' -e 's/"$//'
}

# Reject values that could break out of the quoted wpa_supplicant fields or
# inject another directive. Quotes and backslashes are refused outright; control
# characters are refused by counting them. The count is compared as a number
# because command substitution strips trailing newlines, which would otherwise
# make a value ending in a newline look empty. Bytes above ASCII are allowed so
# a legitimate non-ASCII SSID still works.
value_is_safe() {
    case "$1" in
        *'"'*|*\\*) return 1 ;;
    esac
    # Count the control characters; the value is safe when there are none.
    control_bytes=$(printf '%s' "$1" | LC_ALL=C tr -dc '\000-\037\177' | wc -c | tr -d ' ')
    [ "$control_bytes" -eq 0 ]
}

# Snapshot regular files once. Check the advertised size as well as the bounded
# copy so a short read cannot turn a damaged card into a valid prefix.
snapshot() {
    [ -f "$1" ] && [ ! -L "$1" ] || return 1
    size=$(ls -ln "$1" | awk 'NR == 1 {print $5}')
    [ "$size" -gt 0 ] && [ "$size" -le "$(($3 * 1024))" ] || return 1
    dd if="$1" of="$2" bs=1024 count="$(($3 + 1))" 2>/dev/null || return 1
    [ "$(wc -c <"$2")" -eq "$size" ] &&
        [ "$(tr -d '\000' <"$2" | wc -c)" -eq "$size" ]
}

# Nothing live is changed until all new files and undo records are durable.
# The marker lives outside the work directory: deleting stale work must never
# lose a pending undo. Consumed backups are already restored on a retry.
rollback() {
    [ -d "$JOURNAL" ] || return 1
    for dest in $TARGETS; do
        base=${dest##*/}
        if [ -f "$JOURNAL/$base.old" ]; then
            [ ! -d "$dest" ] && mv -f "$JOURNAL/$base.old" "$dest" || return 1
        elif [ -f "$JOURNAL/$base.absent" ]; then
            rm -f "$dest" || return 1
        fi
    done
    sync && rm -f "$PENDING" && sync
}

commit_card() {
    for dest in $TARGETS; do
        base=${dest##*/}
        [ -f "$JOURNAL/$base" ] || continue
        [ ! -L "$dest" ] || return 1
        if [ -e "$dest" ]; then
            [ -f "$dest" ] && cp -p "$dest" "$JOURNAL/$base.old" || return 1
        else
            touch "$JOURNAL/$base.absent" || return 1
        fi
    done
    sync && touch "$PENDING" && sync || return 1
    for dest in $TARGETS; do
        staged=$JOURNAL/${dest##*/}
        [ -f "$staged" ] || continue
        mv -f "$staged" "$dest" || return 1
    done
    sync && rm -f "$PENDING" && sync
}

write_profile() {
    mode=$1
    ssid=$2
    psk=$3
    mkdir -p /home/nvram/fs_config || return 1
    {
        echo 'ctrl_interface=/var/run/wpa_supplicant'
        echo 'update_config=1'
        echo 'network={'
        printf 'ssid="%s"\n' "$ssid"
        case "$mode" in
            WPA)
                printf 'key_mgmt=WPA-PSK\npsk="%s"\n' "$psk"
                echo 'pairwise=CCMP TKIP'
                echo 'group=CCMP TKIP WEP104 WEP40'
                ;;
            WEP)
                printf 'key_mgmt=NONE\nwep_key0="%s"\nwep_tx_keyidx=0\n' "$psk"
                ;;
            NONE)
                echo 'key_mgmt=NONE'
                ;;
        esac
        echo 'scan_ssid=1'
        echo '}'
    } | cat >"$JOURNAL/${PROFILE##*/}" || return 1
    return 0
}

# Validate a network description from either data file and write the profile the
# Wi-Fi bootstrap reads. The label names the source file so a rejection in the log
# says which card file to fix.
apply_network() {
    label=$1
    ssid=$2
    psk=$3
    mode=$4

    [ -n "$ssid" ] || { log_message "$label rejected: SSID is empty"; return 1; }
    [ "${#ssid}" -le 32 ] || { log_message "$label rejected: SSID is longer than 32 characters"; return 1; }
    if ! value_is_safe "$ssid" || ! value_is_safe "$psk"; then
        log_message "$label rejected: control characters, quotes and backslashes are not allowed"
        return 1
    fi
    if [ "$mode" != "NONE" ]; then
        [ -n "$psk" ] || { log_message "$label rejected: PSK is required for MODE=$mode"; return 1; }
        # The profile quotes the key, so it is a passphrase: 8 to 63 characters
        # for WPA, and 5 or 13 for WEP. A 64-character hex key would need to be
        # written unquoted, and is not accepted here.
        case "$mode:${#psk}" in
            WPA:[89]|WPA:[1-5][0-9]|WPA:6[0-3]) ;;
            WPA:*) log_message "$label rejected: a WPA PSK is 8 to 63 characters"; return 1 ;;
            WEP:5|WEP:13) ;;
            WEP:*) log_message "$label rejected: a WEP key is 5 or 13 characters"; return 1 ;;
        esac
    fi

    if write_profile "$mode" "$ssid" "$psk"; then
        log_message "$label staged: SSID=$ssid MODE=$mode"
    else
        log_message "$label could not be written to $PROFILE"
        return 1
    fi
    return 0
}

# Read the SSID, PSK and MODE keys from one card file and apply them.
apply_network_file() {
    label=$1
    file=$2
    ssid=$(value_of SSID "$file")
    psk=$(value_of PSK "$file")
    mode=$(value_of MODE "$file")
    [ -n "$mode" ] || mode=WPA
    mode=$(printf '%s' "$mode" | tr 'a-z' 'A-Z')
    case "$mode" in
        WPA|WEP|NONE) ;;
        *) log_message "$label rejected: MODE must be WPA, WEP or NONE"; return 1 ;;
    esac
    apply_network "$label" "$ssid" "$psk" "$mode"
}

# Digest usernames are compared as strings by the firmware, but they are also
# written into a file the boot script sources, so only characters that cannot
# start an expansion or a new statement are accepted.
username_is_valid() {
    [ -n "$1" ] || return 1
    [ "${#1}" -le "$MAX_USERNAME_LENGTH" ] || return 1
    case "$1" in
        *[!A-Za-z0-9._@-]*) return 1 ;;
    esac
    return 0
}

# A password is written to a file the firmware reads, never to the sourced config,
# so it only has to survive being one line of text.
secret_is_valid() {
    # The firmware trims the password file, including quoted spaces.
    case "$1" in *[![:space:]]*) ;; *) return 1 ;; esac
    [ "${#1}" -le "$MAX_SECRET_LENGTH" ] || return 1
    value_is_safe "$1"
}

port_is_valid() {
    [ "${#1}" -le 5 ] || return 1
    case "$1" in
        *[!0-9]*) return 1 ;;
    esac
    [ "$1" -ge 1 ] 2>/dev/null || return 1
    [ "$1" -le 65535 ] 2>/dev/null || return 1
    # Leave the maintenance shell and HTTPS control ports available.
    [ "$1" -ne 23 ] && [ "$1" -ne 8080 ]
}

# An address or host name for the LAN time server: enough for IPv4, a zone id or a
# DNS name, and nothing that could add a second config line.
host_is_valid() {
    [ "${#1}" -le "$MAX_HOST_LENGTH" ] || return 1
    case "$1" in
        *[!A-Za-z0-9.:-]*) return 1 ;;
    esac
    return 0
}

# The camera's own name: a single DNS label, so it can be an mDNS host name and
# the subject of a certificate. A trailing .local is accepted and stripped.
host_label_is_valid() {
    [ -n "$1" ] || return 1
    [ "${#1}" -le 63 ] || return 1
    case "$1" in
        -*|*-) return 1 ;;
        *[!a-z0-9-]*) return 1 ;;
    esac
    return 0
}

write_secret() {
    printf '%s\n' "$2" | cat >"$JOURNAL/${1##*/}"
}

# Use the same TLS loader as startup, including DER and key matching.
install_card_certificate() {
    if [ -f "$CARD_CERT" ]; then
        cert=$JOURNAL/${CERT_FILE##*/}
        private_key=$JOURNAL/${KEY_FILE##*/}
        cp "$CARD_CERT" "$cert" && cp "$CARD_KEY" "$private_key" &&
            chmod 600 "$private_key" && chmod 644 "$cert" &&
            /home/c220-firmware --check-tls "$cert" "$private_key" || return 1
    fi
}

# Provision the camera from the card: network, credentials and optionally a
# certificate. Everything is written before the firmware starts, so this takes
# effect on this boot without a second reboot.
apply_provision_file() {
    rtsp_user=$(value_of RTSP_USER "$PROVISION_TXT")
    rtsp_password=$(value_of RTSP_PASSWORD "$PROVISION_TXT")
    http_user=$(value_of HTTP_USER "$PROVISION_TXT")
    http_password=$(value_of HTTP_PASSWORD "$PROVISION_TXT")
    rtsps_port=$(value_of RTSPS_PORT "$PROVISION_TXT")
    ntp_host=$(value_of NTP_HOST "$PROVISION_TXT")
    host_name=$(value_of HOST_NAME "$PROVISION_TXT" | tr 'A-Z' 'a-z')
    host_name=${host_name%.local}

    # Both credential pairs are required: secure mode refuses to start without
    # either, so writing only half of a configuration would leave a camera that
    # serves nothing while looking provisioned.
    username_is_valid "$rtsp_user" || { log_message "provision.txt rejected: RTSP_USER must be 1 to $MAX_USERNAME_LENGTH characters of A-Z a-z 0-9 . _ @ -"; return 1; }
    username_is_valid "$http_user" || { log_message "provision.txt rejected: HTTP_USER must be 1 to $MAX_USERNAME_LENGTH characters of A-Z a-z 0-9 . _ @ -"; return 1; }
    secret_is_valid "$rtsp_password" || { log_message "provision.txt rejected: RTSP_PASSWORD must be 1 to $MAX_SECRET_LENGTH characters with no control characters, quotes or backslashes"; return 1; }
    secret_is_valid "$http_password" || { log_message "provision.txt rejected: HTTP_PASSWORD must be 1 to $MAX_SECRET_LENGTH characters with no control characters, quotes or backslashes"; return 1; }
    if [ -z "$rtsps_port" ]; then
        rtsps_port=$DEFAULT_RTSPS_PORT
    elif ! port_is_valid "$rtsps_port"; then
        log_message "provision.txt rejected: RTSPS_PORT must be between 1 and 65535, except 23 and 8080"
        return 1
    fi
    if [ -n "$ntp_host" ] && ! host_is_valid "$ntp_host"; then
        log_message "provision.txt rejected: NTP_HOST is not a valid address or host name"
        return 1
    fi
    if [ -n "$host_name" ] && ! host_label_is_valid "$host_name"; then
        log_message "provision.txt rejected: HOST_NAME must be a DNS name like c220 or front-door"
        return 1
    fi

    if ! write_secret "$RTSP_PASSWORD_FILE" "$rtsp_password" \
        || ! write_secret "$HTTP_PASSWORD_FILE" "$http_password"; then
        log_message "provision.txt rejected: password files could not be written"
        return 1
    fi
    install_card_certificate || return 1

    # The config is written last: it is what makes the firmware accept the files
    # above, so it never points at a password file that does not exist yet.
    if ! {
        printf 'STANDALONE_RTSP_USERNAME=%s\n' "$rtsp_user"
        printf 'STANDALONE_RTSP_PASSWORD_FILE=%s\n' "$RTSP_PASSWORD_FILE"
        printf 'STANDALONE_HTTP_USERNAME=%s\n' "$http_user"
        printf 'STANDALONE_HTTP_PASSWORD_FILE=%s\n' "$HTTP_PASSWORD_FILE"
        printf 'STANDALONE_RTSPS_PORT=%s\n' "$rtsps_port"
        printf 'STANDALONE_RTSP_CERT_FILE=%s\n' "$CERT_FILE"
        printf 'STANDALONE_RTSP_KEY_FILE=%s\n' "$KEY_FILE"
        if [ -n "$ntp_host" ]; then
            printf 'STANDALONE_NTP_HOST=%s\n' "$ntp_host"
        fi
        if [ -n "$host_name" ]; then
            printf 'STANDALONE_HOST_NAME=%s\n' "$host_name"
        fi
    } | cat >"$JOURNAL/${SECURITY_CONFIG##*/}"; then
        log_message "provision.txt rejected: $SECURITY_CONFIG could not be written"
        return 1
    fi
    if grep -Eq '^[[:space:]]*(SSID|PSK|MODE)[[:space:]]*=' "$PROVISION_TXT"; then
        apply_network_file "provision.txt" "$PROVISION_TXT" || return 1
    fi
    return 0
}

# Only this worker touches the mounted files. It can write to the private
# RAM directory, never to NVRAM, even if a blocked read finishes after timeout.
read_card() {
    if [ -e "$SD_MOUNT/provision.txt" ] || [ -L "$SD_MOUNT/provision.txt" ]; then
        snapshot "$SD_MOUNT/provision.txt" "$PROVISION_TXT" 8 || return 1
        if [ -e "$SD_MOUNT/cert.pem" ] || [ -e "$SD_MOUNT/key.pem" ] ||
            [ -L "$SD_MOUNT/cert.pem" ] || [ -L "$SD_MOUNT/key.pem" ]; then
            snapshot "$SD_MOUNT/cert.pem" "$CARD_CERT" 64 &&
                snapshot "$SD_MOUNT/key.pem" "$CARD_KEY" 16 || return 1
        fi
    fi
    if [ -e "$SD_MOUNT/wifi.txt" ] || [ -L "$SD_MOUNT/wifi.txt" ]; then
        snapshot "$SD_MOUNT/wifi.txt" "$WIFI_TXT" 8 || return 1
    fi
    if [ -f "$SD_MOUNT/maintenance.txt" ] && [ ! -L "$SD_MOUNT/maintenance.txt" ]; then
        touch "$MAINTENANCE_TXT" || return 1
    fi
}

# A separate wifi.txt still wins, but neither file can commit on its own
# when the other one fails validation.
stage_card() {
    if [ -f "$PROVISION_TXT" ]; then apply_provision_file || return 1; fi
    if [ -f "$WIFI_TXT" ]; then apply_network_file wifi.txt "$WIFI_TXT" || return 1; fi
}

# Reset always wins over a pending provisioning rollback. The vendor boot
# hook ignores our exit status; startup independently checks both markers.
if [ -e "$RESET" ]; then
    DRY_RUN=0 /home/script/c220-factory-reset.sh --resume || exit 1
    card_ready=0
elif [ -e "$PENDING" ]; then
    rollback || exit 1
    log_message 'interrupted provisioning rolled back'
    card_ready=0
else
    card_ready=1
fi
rm -rf "$JOURNAL" || exit 1
# BusyBox may lack timeout. Do not wait for a task stuck in kernel I/O.
wait_for_card_job() {
    job_pid=$1
    deadline=$2
    # A healthy mount finishes in well under a second; look before the first
    # full-second wait so the common case does not pay for it.
    sleep 0.1 2>/dev/null || true
    waited=0
    while kill -0 "$job_pid" 2>/dev/null; do
        if [ "$waited" -ge "$deadline" ]; then
            kill "$job_pid" 2>/dev/null
            log_message "$3 did not finish in ${deadline}s; continuing without the card"
            return 2
        fi
        sleep 1
        waited=$((waited + 1))
    done
    wait "$job_pid"
}

# Read-only, noexec, nosuid: the card supplies data and nothing else.
# /proc/mounts is used instead of `mountpoint`, which this BusyBox may not ship.
mount_card() {
    # Phase one: wait briefly for the controller to publish a block device.
    waited=0
    while :; do
        for device in $SD_DEVICES; do
            if [ -b "$device" ]; then
                break 2
            fi
        done
        if [ "$waited" -ge "$CARD_NODE_GRACE_SECONDS" ]; then
            # Record what the kernel actually offered, so a card problem can be
            # diagnosed without another lockout.
            log_message "no card: no block device after ${CARD_NODE_GRACE_SECONDS}s (looked for: $SD_DEVICES)"
            log_message "partitions: $(grep -c mmcblk /proc/partitions 2>/dev/null) mmc entries; block devices: $(ls /dev/mmcblk* 2>/dev/null | tr '\n' ' ')"
            return 1
        fi
        sleep 1
        waited=$((waited + 1))
    done

    # Phase two: mount it, retrying while the card finishes coming up.
    waited=0
    attempt=0
    while :; do
        for device in $SD_DEVICES; do
            [ -b "$device" ] || continue
            mount -t vfat -o ro,nosuid,nodev,noexec "$device" "$SD_MOUNT" 2>>"$LOG_FILE" &
            wait_for_card_job "$!" "$CARD_MOUNT_TIMEOUT_SECONDS" "mount of $device"
            case $? in
                0)
                    log_message "card mounted read-only from $device"
                    return 0
                    ;;
                2) return 1 ;;
            esac
            log_message "could not mount $device"
        done
        if [ "$attempt" -ge "$CARD_MOUNT_RETRY_SECONDS" ]; then
            log_message "card present but no candidate device could be mounted"
            return 1
        fi
        attempt=$((attempt + 1))
        sleep 1
    done
}

if [ "$card_ready" = 0 ]; then
    log_message 'recovered interrupted operation; skipping card this boot'
elif [ -z "$card_directory" ] && ! grep -qs " $SD_MOUNT " /proc/mounts; then
    # A timed-out kernel mount can finish after TERM. Never probe it again.
    mkdir -p "$SD_MOUNT" && mount_card || card_ready=0
fi

if [ "$card_ready" = 1 ]; then
    mkdir "$work" || exit 1
    trap 'rm -rf "$work"' EXIT
    read_card </dev/null >>"$LOG_FILE" 2>&1 &
    if ! wait_for_card_job "$!" "$CARD_READ_TIMEOUT_SECONDS" "card read"; then
        log_message 'card snapshot failed; ignoring all card requests'
        card_ready=0
    fi
fi

if [ "$card_ready" = 1 ] && { [ -f "$PROVISION_TXT" ] || [ -f "$WIFI_TXT" ]; }; then
    if mkdir -p "$JOURNAL" && stage_card && commit_card; then
        log_message 'card provisioning applied'
    else
        log_message 'card provisioning rejected or interrupted'
        if [ -e "$PENDING" ]; then rollback || exit 1; fi
        card_ready=0
    fi
    rm -rf "$JOURNAL" || exit 1
fi

# Only the explicit physical maintenance request may open a shell on a
# stored network. Never honor it after a failed or interrupted transaction.
if [ "$card_ready" = 1 ] && [ -f "$MAINTENANCE_TXT" ]; then
    if [ -x /usr/sbin/telnetd ]; then
        /usr/sbin/telnetd -p 23 -l /bin/sh &
        log_message "maintenance.txt present: root shell started on port 23 for this boot"
    else
        log_message "maintenance.txt present but /usr/sbin/telnetd is missing"
    fi
fi

# Missing auth is not proof of a reset. On a fresh board (or one with a
# legacy stored rescue profile), request the same runtime profile as the
# button. Only the Wi-Fi loop can confirm association and start the shell.
if [ ! -e "$SECURITY_CONFIG" ]; then
    if [ ! -s "$PROFILE" ] || grep -qx 'id_str="c220-rescue"' "$PROFILE"; then
        if rescue_write_profile 0; then
            log_message "unprovisioned: joining the rescue network $(rescue_ssid)"
        else
            log_message "unprovisioned: could not write the rescue profile"
        fi
    else
        log_message "unprovisioned: keeping the stored network, no security config yet"
    fi
fi

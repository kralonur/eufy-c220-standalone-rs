#!/bin/sh
# Camera-side worker for native/c220-home-update.py. The host prepends the guard
# values (ROOT, BOOT, the expected hashes, sizes, block counts and the firmware
# PID) as plain assignments; only home/mtd6 is ever written.
#
# `--preflight` runs every guard and stops before anything is stopped or written.
# Without it the worker stops the media services, writes the image with one
# extra sacrificial erase block (this board's write path drops the last block of
# every write), reads it back from the character device and stops at
# READBACK_VERIFIED_DO_NOT_REBOOT_YET. Rebooting is the host's separate decision.
set -eu
umask 077
trap '' HUP
state() { echo "$1" >"$ROOT/state"; echo "C220 home update: $1"; }
md5() { value=$(md5sum "$1"); printf '%s\n' "${value%% *}"; }
media_pids() {
    for directory in /proc/[0-9]*; do
        command=$(tr '\000' ' ' <"$directory/cmdline" 2>/dev/null || true)
        case "$command" in
            /home/c220-firmware*|/home/c220-media-engine*) echo "${directory##*/}" ;;
        esac
    done
}
trap 'state FAILED_DO_NOT_REBOOT' EXIT
if [ "${1:-}" != --preflight ]; then mkdir "$ROOT/worker.lock"; fi
state PREFLIGHT
[ "$(cat /proc/sys/kernel/random/boot_id)" = "$BOOT" ]
grep -q '^mtd6: 004b0000 00010000 "home"$' /proc/mtd
grep -q '^mtd7: 00160000 00010000 "nvram"$' /proc/mtd
[ "$(readlink -f /dev/block/by-name/home)" = /dev/mtdblock6 ]
grep -q '^/dev/block/by-name/home /home squashfs ro,' /proc/mounts
grep -q '^/dev/block/by-name/nvram /home/nvram jffs2 rw,' /proc/mounts
[ "$(md5 /dev/mtd6)" = "$OLD_HOME_MD5" ]
[ "$(md5 /home/c220-firmware)" = "$OLD_FIRMWARE_MD5" ]
[ "$(md5 /home/c220-media-engine)" = "$ENGINE_MD5" ]
[ "$(md5 "$ROOT/write.img")" = "$WRITE_MD5" ]
[ "$(wc -c <"$ROOT/write.img")" -eq "$WRITE_BYTES" ]
[ "$WRITE_BYTES" -le 4915200 ]
[ "$VERIFY_BLOCKS" -gt 0 ]
[ "$VERIFY_BYTES" -eq "$((VERIFY_BLOCKS * 65536))" ]
[ "$WRITE_BLOCKS" -eq "$((VERIFY_BLOCKS + 1))" ]
[ "$WRITE_BYTES" -eq "$((WRITE_BLOCKS * 65536))" ]
[ "$(df -k /tmp | awk 'END{print $4}')" -ge 8192 ]
md5sum -c "$ROOT/owner.before.md5" >"$ROOT/owner.preflight.log"
md5sum -c "$ROOT/protected.before.md5" >"$ROOT/protected.preflight.log"
while read -r pid started; do
    [ "$(awk '{print $22}' "/proc/$pid/stat")" = "$started" ]
done <"$ROOT/processes.before"
if [ "${1:-}" = --preflight ]; then trap - EXIT; state PREFLIGHT_PASSED; exit 0; fi
cd /tmp
# Stop the restart loop first; supplicant/DHCP and rootfs Telnet stay alive.
while read -r pid; do kill -TERM "$pid"; done <"$ROOT/helpers.before"
kill -TERM "$FIRMWARE_PID"
waited=0
while [ -n "$(media_pids)" ] && [ "$waited" -lt 25 ]; do
    sleep 1; waited=$((waited + 1))
done
[ -z "$(media_pids)" ]
# `!` would not trip `set -e`, so a helper that survived must fail explicitly.
while read -r pid; do if kill -0 "$pid" 2>/dev/null; then exit 1; fi; done <"$ROOT/helpers.before"
md5sum -c "$ROOT/owner.before.md5" >"$ROOT/owner.withdrawn.log"
state MEDIA_STOPPED
# Reference board requires one extra sacrificial 64-KiB block. Never exceed home.
dd if="$ROOT/write.img" of=/dev/block/by-name/home bs=65536 count="$WRITE_BLOCKS" conv=notrunc >"$ROOT/write.log" 2>&1
sync
dd if=/dev/mtd6 of="$ROOT/readback.img" bs=65536 count="$VERIFY_BLOCKS" >"$ROOT/readback.log" 2>&1
[ "$(wc -c <"$ROOT/readback.img")" -eq "$VERIFY_BYTES" ]
[ "$(md5 "$ROOT/readback.img")" = "$READBACK_MD5" ]
md5sum -c "$ROOT/owner.before.md5" >"$ROOT/owner.preserved.log"
md5sum -c "$ROOT/protected.before.md5" >"$ROOT/protected.preserved.log"
trap - EXIT
state READBACK_VERIFIED_DO_NOT_REBOOT_YET

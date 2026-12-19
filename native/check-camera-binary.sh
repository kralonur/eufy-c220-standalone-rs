#!/bin/sh
# Check staged executables without running them. A host build or the ARM
# mock can otherwise survive stripping and every image checksum check.
set -eu
export LC_ALL=C
binary=${1:?expected a staged c220-firmware or c220-media-engine}
elf=$(readelf -Whld -- "$binary")
has() { printf '%s\n' "$elf" | grep -Eq "$1"; }
reject() { echo "$binary: $1" >&2; exit 1; }

has 'Class: +ELF32$' && has 'Data: .*little endian$' && has 'Type: +EXEC ' &&
    has 'Machine: +ARM$' && has 'Flags: .*hard-float ABI' ||
    reject "expected a 32-bit ARM hard-float executable"

case "${binary##*/}" in
    c220-firmware)
        if has '^ +INTERP |\(NEEDED\)'; then
            reject "expected a statically linked firmware"
        fi
        ;;
    c220-media-engine)
        has 'Requesting program interpreter: /lib/ld-uClibc\.so\.0\]' &&
            has '\(NEEDED\).*\[librockit\.so\]' ||
            reject "expected the hardware engine linked against camera uClibc and Rockchip"
        if has '^ +TLS '; then
            reject "the camera loader cannot load a PT_TLS engine"
        fi
        ;;
    *) reject "unknown camera executable" ;;
esac

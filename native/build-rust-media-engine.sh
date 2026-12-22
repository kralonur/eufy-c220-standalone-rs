#!/bin/sh
set -eu

# Build the Rust media engine for the camera.
#
# The engine links the board's own uClibc instead of musl's static CRT, because
# the Rockchip and FDK libraries that own the hardware must run in its process.
# An extracted camera rootfs supplies the libc, the loader and (once the vendor
# bindings land) the vendor libraries, so CAMERA_ROOT is a build input even
# before the hardware code exists.
#
# See docs/media-engine.md for the platform constraints this build encodes.

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
CAMERA_ROOT=${CAMERA_ROOT:-"$REPO_ROOT/native/camera-rootfs"}
TARGET=armv7-unknown-linux-musleabihf
OUT=${1:-"${OUT:-$REPO_ROOT/dist/c220-media-engine-rust}"}
SHIM_DIR=${SHIM_DIR:-"${CARGO_TARGET_DIR:-$REPO_ROOT/target}/native/c220-media-engine/shim"}
# The device paths are linked by default. `ENGINE_FEATURES=` builds the
# hardware-free binary, which is the one an emulator can run: it links no vendor
# libraries, so nothing faults before its first statement.
FEATURES=${ENGINE_FEATURES-hardware}
ROOTFS_LIB="$CAMERA_ROOT/rootfs/lib"

for required in "$ROOTFS_LIB/libc.so.0" "$ROOTFS_LIB/libgcc_s.so.1"; do
    if [ ! -e "$required" ]; then
        echo "missing native build input: $required" >&2
        echo "set CAMERA_ROOT to an extracted C220 rootfs" >&2
        exit 1
    fi
done

# rustc links `-lc` and `-lgcc_s` for this target. These symlinks make those
# names resolve to the camera's own uClibc objects, whose SONAMEs are what ends
# up in the binary's NEEDED entries (libc.so.0, libgcc_s.so.1).
mkdir -p "$SHIM_DIR" "$(dirname -- "$OUT")"
ln -sf "$ROOTFS_LIB/libc.so.0" "$SHIM_DIR/libc.so"
ln -sf "$ROOTFS_LIB/libgcc_s.so.1" "$SHIM_DIR/libgcc_s.so"

# The Nix shell's host -rpath (including the checkout path) must not be
# appended to the camera library search path set by arm-engine-linker.sh.
NIX_LDFLAGS= \
RUSTFLAGS="-C target-feature=-crt-static" \
CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER="$SCRIPT_DIR/arm-engine-linker.sh" \
C220_UCLIBC_SHIM="$SHIM_DIR" \
CAMERA_ROOT="$CAMERA_ROOT" \
    cargo build --release --locked --target "$TARGET" -p c220-media-engine \
        --bin c220-media-engine ${FEATURES:+--features "$FEATURES"}

cp "${CARGO_TARGET_DIR:-$REPO_ROOT/target}/$TARGET/release/c220-media-engine" "$OUT"
file "$OUT"
ls -la "$OUT"

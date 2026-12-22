#!/bin/sh
# Host-side gate for a change: formatting, lints, tests, the ARM release build and
# the size budget. Run it before sending a change.
#
# It checks nothing about the camera. Hardware behaviour - flashing, the media
# engine against the vendor libraries, the button, Wi-Fi - cannot be verified from
# here, and a change that claims any of it needs a device test described in the
# change itself.
set -eu

REPO_ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$REPO_ROOT"

TARGET=armv7-unknown-linux-musleabihf
target_dir=${CARGO_TARGET_DIR:-target}
ARTIFACT="$target_dir/$TARGET/release/c220-firmware"

# Size of the release firmware when this gate was written: 1,999,360 bytes built
# with the pinned devshell, 2,002,796 with the distribution toolchain. The budget
# is the smaller figure plus 10%, which leaves room for a dependency bump and
# still catches what this is for: the tracing-subscriber `env-filter` feature cost
# 253 KB, 11%, before it was removed.
#
# The recorded figure is the size as last reviewed, so the printed difference is
# what changed since then: 2,143,512 bytes with the pinned devshell. Of that,
# +134 KB arrived with PTZ homing, the shared RTSP/RTSPS consumer and the
# dependency-feature change that followed them (those commits do not build
# separately, so the split between them is unknown), and +10 KB with the
# hardening fixes. The budget stays where it was; that leaves about 56 KB, so the next
# feature of that size is a deliberate decision rather than a silent one.
REFERENCE_SIZE=2143512
SIZE_BUDGET=${SIZE_BUDGET:-2200000}

failed=0

step() {
    printf '\n== %s\n' "$1"
}

check() {
    label=$1
    shift
    if "$@"; then
        printf '%s: ok\n' "$label"
    else
        printf '%s: FAILED\n' "$label"
        failed=$((failed + 1))
    fi
}

step "formatting"
check "cargo fmt" cargo fmt --all -- --check

step "lints"
check "cargo clippy" cargo clippy --workspace --all-targets -- -D warnings
# The vendor bindings only compile for ARM with the hardware feature, so the host
# run above never sees them. The binary is linted in release because its no_std
# panic handler needs panic=abort.
check "cargo clippy (engine, $TARGET hardware)" cargo clippy -p c220-media-engine \
    --target "$TARGET" --release --lib --bins --examples --features hardware -- -D warnings

# Compile the ARM-only test paths too, without linking vendor libraries.
check "cargo check (engine, $TARGET hardware tests)" cargo check -p c220-media-engine \
    --target "$TARGET" --release --tests --features hardware

step "shell scripts"
# The camera scripts run under BusyBox ash and are the recovery path, so they are
# checked as POSIX sh. Excluded on purpose: SC1007 is the `CDPATH= cd` idiom,
# SC1090 the deliberate sourcing of a runtime path, SC3045 `ulimit -c`, which
# BusyBox supports.
if command -v shellcheck >/dev/null 2>&1; then
    check "shellcheck" shellcheck -s sh -S warning -e SC1007,SC1090,SC3045 \
        native/*.sh native/factory-bootstrap/*.sh
else
    printf 'shellcheck: FAILED (not installed; nix develop provides it)\n'
    failed=$((failed + 1))
fi

step "dependencies"
if command -v cargo-deny >/dev/null 2>&1; then
    if [ "${CARGO_NET_OFFLINE:-}" = true ]; then
        check "cargo deny (cached advisories)" cargo deny --log-level error --frozen check
    else
        check "cargo deny" cargo deny --log-level error check
    fi
else
    printf 'cargo deny: FAILED (not installed; nix develop provides it)\n'
    failed=$((failed + 1))
fi

step "tests"
check "cargo test" cargo test --workspace
check "updater and recovery simulations" python3 -B -m unittest discover -s native/tests

step "release build for $TARGET"
check "cargo build" cargo build --release -p c220-firmware --target "$TARGET"

step "size"
# Cargo fingerprints the compiler by its version string, and rustup's rustc 1.98.1
# and the pinned one this repository builds with report the same string. Switching
# between a host build and `nix develop`/`nix run` in one target directory
# therefore reuses objects built by the other toolchain: the binary becomes a mix
# of two compilers and the number below stops meaning anything. Record which
# toolchain built here, and say so when it changes.
stamp="$target_dir/.check-sysroot"
sysroot=$(rustc --print sysroot)
if [ -f "$stamp" ] && [ "$(cat "$stamp")" != "$sysroot" ]; then
    printf 'warning: a different toolchain built in this target directory last time\n'
    printf '  was %s\n  now %s\n' "$(cat "$stamp")" "$sysroot"
    printf '  cargo cannot tell those apart, so this size may be a mix of both.\n'
    printf '  Build releases in one environment, or `cargo clean` before measuring.\n'
fi
mkdir -p "$target_dir"
printf '%s\n' "$sysroot" >"$stamp"

if [ ! -f "$ARTIFACT" ]; then
    printf 'no artifact at %s: the build above did not produce one\n' "$ARTIFACT"
    failed=$((failed + 1))
else
    check "firmware ELF" ./native/check-camera-binary.sh "$ARTIFACT"
    size=$(stat -c %s "$ARTIFACT")
    printf '%s bytes, %+d against the recorded %s\n' \
        "$size" "$((size - REFERENCE_SIZE))" "$REFERENCE_SIZE"
    if [ "$size" -gt "$SIZE_BUDGET" ]; then
        printf 'over the %s budget; the /home partition holds 4,915,200 bytes\n' "$SIZE_BUDGET"
        printf 'find what grew with: cargo bloat --release --target %s --crates\n' "$TARGET"
        failed=$((failed + 1))
    else
        printf 'size: ok\n'
    fi
fi

printf '\n'
if [ "$failed" -eq 0 ]; then
    printf 'CHECK OK - nothing here was verified on a camera\n'
else
    printf 'CHECK FAILED: %s step(s)\n' "$failed"
fi
exit "$failed"

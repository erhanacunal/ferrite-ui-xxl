#!/bin/sh
# The lang tests built for ARM Linux and run by qemu-arm (an A15), each program compiled
# too (docs/aot.md). In WSL (Debian: qemu-user, gcc-arm-linux-gnueabihf,
# libc6-dev-armhf-cross; rustup): wsl -e sh tools/qemu-lang.sh [test name]
. ~/.cargo/env
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR=~/xxl-target
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_RUNNER="qemu-arm -cpu cortex-a15 -L /usr/arm-linux-gnueabihf"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_RUSTFLAGS="-Ctarget-cpu=cortex-a15"
export CC_armv7_unknown_linux_gnueabihf=arm-linux-gnueabihf-gcc
export AR_armv7_unknown_linux_gnueabihf=arm-linux-gnueabihf-ar
rustup target add armv7-unknown-linux-gnueabihf >/dev/null 2>&1
cargo test -p ferrite-cc --features aot --test lang --target armv7-unknown-linux-gnueabihf "$@" 2>&1

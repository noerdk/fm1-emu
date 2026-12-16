#!/bin/sh
# brick-build.sh [workspace dir, default .] [target dir]: the engine's binaries for the Brick
# (aarch64 Linux, glibc 2.34, cortex-a53), linked with zig as the port is (tools/zig-link).
set -e
cd "$(dirname "$0")/.."
T=$PWD/tools
cd "${1:-.}"
RUSTC=$(rustup which --toolchain stable rustc) CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$T/zig-link" \
  RUSTFLAGS="-Ctarget-cpu=cortex-a53" \
  rustup run stable cargo build --offline --release --target aarch64-unknown-linux-gnu --target-dir "${2:-target}" --bins

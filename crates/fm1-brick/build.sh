#!/bin/sh
# build.sh [extra RUSTFLAGS] [target dir]: fm1-brick for the TrimUI Brick (aarch64 Linux, glibc
# 2.34, Cortex-A53), cross-linked with zig (`zig-link`). Run from anywhere.
#
# SDL2 is linked against Debian's arm64 libSDL2 for its link metadata only (KNULLI supplies SDL at
# run time): SDL_ARM64_LIB names the directory with libSDL2-2.0.so.0, else sdl-arm64/ here is
# used, fetched once from Debian when it is missing.
#
# A PGO build: build.sh "-Cprofile-use=<file>.profdata -Wno-backend-plugin" <target dir>. An
# instrumented one (-Cprofile-generate=...) needs ZL=zig-link-gen.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cd "$here"
lib=${SDL_ARM64_LIB:-}
if [ -z "$lib" ]; then
    lib="$here/sdl-arm64/usr/lib/aarch64-linux-gnu"
    if [ ! -f "$lib/libSDL2-2.0.so.0" ]; then
        mkdir -p "$here/sdl-arm64"
        (
            cd "$here/sdl-arm64"
            curl -fLsS 'https://deb.debian.org/debian/pool/main/libs/libsdl2/libsdl2-2.0-0_2.26.5+dfsg-1_arm64.deb' -o sdl.deb
            ar p sdl.deb data.tar.xz | tar xJf -
        )
        ln -sfn libSDL2-2.0.so.0 "$lib/libSDL2.so"
    fi
fi
lib=$(CDPATH= cd -- "$lib" && pwd)
RUSTC=$(rustup which --toolchain stable rustc) CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$here/${ZL:-zig-link}" \
  RUSTFLAGS="-Ctarget-cpu=cortex-a53 -Lnative=$lib ${1:-}" \
  rustup run stable cargo build --locked --release --target aarch64-unknown-linux-gnu --target-dir "${2:-target}"

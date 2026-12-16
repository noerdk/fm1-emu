# Building

This repository has three Cargo workspaces:

| Workspace | What | Builds on |
|---|---|---|
| repository root | fm1-emu's crates (`fm1-isa`, `fm1-core`, `fm1-soc`, `fm1-emu`, `fm1-live`, `fm1-map`, `fm1-web`) with this fork's core changes | everything fm1-emu builds on; see [fm1-emu's README](../README.md#fm-1-emulator) |
| `crates/fm1-eng` | the engine and its test tools | AArch64 macOS and AArch64 Linux only |
| `crates/fm1-brick` | the Brick port (SDL2, the engine) | cross-built on a Mac for the Brick; also builds on an Apple silicon Mac for testing |

`fm1-plugin` stays a workspace of its own, as in fm1-emu. `fm1-eng` and `fm1-brick` use the core
crates by path (`../fm1-core`, `../fm1-soc`), so a change to the core reaches them directly.

The commands below were checked on an Apple silicon Mac in December 2026: the engine's build and
tests, the port's Mac build, and the port's cross-build for the Brick.

## Tools

- Rust stable through rustup, with the Linux target:
  `rustup target add --toolchain stable aarch64-unknown-linux-gnu`
- [Zig](https://ziglang.org), used as the C linker for the Brick (`zig cc -target
  aarch64-linux-gnu.2.34`). The Brick's KNULLI has glibc 2.34; zig links against exactly that.
- For the Mac build of the port: SDL2 from Homebrew (`brew install sdl2`).
- Optional: LLVM (Homebrew `llvm`) for `llvm-mc` (the encoder check) and `llvm-profdata` (PGO).
  The `llvm-profdata` must understand the profile format of your rustc's LLVM; the rustup
  component `llvm-tools` matches it exactly.

## The port for the Brick

```sh
crates/fm1-brick/build.sh [extra RUSTFLAGS] [target dir]
```

It runs `cargo build --locked --release --target aarch64-unknown-linux-gnu` with
`-Ctarget-cpu=cortex-a53`, in `crates/fm1-brick`, from wherever you call it. The binary is
`<target dir>/aarch64-unknown-linux-gnu/release/fm1-brick` (default target dir: `target`).

**SDL2.** The port links against SDL2, which KNULLI provides at run time. For linking, `build.sh`
needs an arm64 `libSDL2-2.0.so.0`:

- `SDL_ARM64_LIB=<dir>` names a directory that holds `libSDL2-2.0.so.0` (and a `libSDL2.so`
  link to it).
- Without it, `build.sh` uses `crates/fm1-brick/sdl-arm64/usr/lib/aarch64-linux-gnu`. If that is
  missing, it downloads Debian's `libsdl2-2.0-0_2.26.5+dfsg-1_arm64.deb` once from deb.debian.org,
  unpacks it there and makes the `libSDL2.so` link. Only the link metadata is used; the library is
  not shipped.

**Linker wrappers.** Rust passes `-Wl,--fix-cortex-a53-843419` for AArch64 Linux by default, and
`zig cc` does not accept it.

- `zig-link` drops that flag and calls `zig cc -target aarch64-linux-gnu.2.34
  -Wl,--allow-shlib-undefined`.
- `zig-link-gen` does the same and also rewrites `-u sym` as `-Wl,-u,sym`, which an instrumented
  (profile-generate) build needs. Select it with `ZL=zig-link-gen`.

`--locked` builds from the committed `Cargo.lock`. The first build needs the network to fill
Cargo's cache; after that `CARGO_NET_OFFLINE=true` works.

Crates the port uses: `sdl2`, `sha2`, `font8x8`, `png` and `zune-jpeg` (the hub's card pictures),
and through the engine `libc`. All pure Rust except the SDL2 binding.

**Fonts.** The picker's fonts are a prebuilt atlas, `crates/fm1-brick/font/fonts.atlas`, included
in the binary. It was made from Barlow and Press Start 2P (both SIL OFL 1.1) by
`font/atlasgen.rs`, which uses `ab_glyph`. You only need to run it to change the fonts; see its
header comment.

### Profile-guided optimisation (optional)

PGO made the port 5–24 % faster per firmware in the lab (Brick, December 2026). No profile ships
with this repository: a profile is trained on firmware runs, so it is made from firmware. Make your
own:

1. Build an instrumented binary. The path is where the binary will write its raw profiles **on
   the Brick**:

   ```sh
   ZL=zig-link-gen crates/fm1-brick/build.sh \
     "-Cprofile-generate=/userdata/roms/ports/fm1/pgo" target-gen
   ```

2. Install `target-gen/aarch64-unknown-linux-gnu/release/fm1-brick` on the Brick in place of the
   normal binary ([installing.md](installing.md)). Run the firmwares you care about, with the kind
   of playing you want to be fast, and spend some time in the picker too. Leave each session
   normally (F1, or Quit in the port menu): the profile is written when the process exits. A
   killed process writes nothing.
3. Copy the `.profraw` files from `fm1/pgo/` on the Brick to the Mac and merge them:

   ```sh
   llvm-profdata merge -o port.profdata <dir with the .profraw files>
   ```

4. Build with the profile:

   ```sh
   crates/fm1-brick/build.sh \
     "-Cprofile-use=$PWD/port.profdata -Wno-backend-plugin" target-pgo
   ```

5. Put the normal binary back if you stop here: the instrumented one is slower.

Train on the same kind of load you will measure or play. A profile from one build does not fit a
build from changed sources well; make a new one after changes. Do not publish a profile or the
`.profraw` files.

## The port on the Mac

The port also builds and runs on an Apple silicon Mac, with Homebrew's SDL2. This is useful for
the picker, the menus, the hub client and the controls logic:

```sh
cd crates/fm1-brick
LIBRARY_PATH=/opt/homebrew/lib cargo build --release --target-dir target-mac
target-mac/release/fm1-brick <data dir>
```

`<data dir>` plays the part of `fm1/` on the Brick: put your packages in `<data dir>/firmware/`.
`FM1_WINDOWED=1` gives a window instead of full screen. `SDL_VIDEODRIVER=dummy
SDL_AUDIODRIVER=dummy` runs it without a screen or sound. The desktop keys are listed in
[controls.md](controls.md#on-a-computer). Speed on a Mac says little about speed on the Brick.

## The engine and its tools

```sh
cd crates/fm1-eng
cargo build --release
cargo test --release                       # FM1_CORPUS=<dir of .fwsc> adds a short lockstep per package
tools/asmcheck.sh                          # the encoder against llvm-mc (LLVM_MC names it)
tools/l1-corpus.sh <dir of .fwsc> 3000     # lockstep, 3 guest s per package
```

`tools/brick-build.sh [workspace dir] [target dir]` cross-builds the engine's binaries for the
Brick with `tools/zig-link`, for running `lockstep` or `bench` on the device. It passes
`--offline`, so build once online first. What the tools do: [testing.md](testing.md).

## The main workspace

At the repository root, `cargo build --release` and `cargo test` work as in fm1-emu. The fork's
diagnostic examples are in `fm1-soc`:

```sh
cargo run --release -p fm1-soc --example corpus-prof -- <package.fwsc>
```

The other examples are listed in [testing.md](testing.md). fm1-emu's web build, plugin and
desktop front ends are unchanged; see [fm1-emu's README](../README.md#fm-1-emulator).

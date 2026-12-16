# fm1-brick

The FM-1 emulator as a port for the TrimUI Brick and Brick Pro under KNULLI (SDL2), running every
firmware on the `fm1-eng` engine (`FM1_ENGINE=upstream` uses fm1-core's JIT instead). It has a
firmware picker with LOCAL and HUB tabs, a client for The Firmware Hub, controls in layers with
per-firmware layouts, the Brick Pro's LEDs, flash saves per package, USB MIDI keyboards, and the
Brick as a USB MIDI and audio device for a computer.

| File | What |
|---|---|
| `src/main.rs` | The port |
| `FM-1.sh` | The KNULLI launcher: logs, CPU cap, pinning, the USB gadget |
| `build.sh` | Cross-build for the Brick (aarch64 Linux, glibc 2.34, Cortex-A53) |
| `zig-link`, `zig-link-gen` | Linker wrappers around `zig cc` (normal and instrumented builds) |
| `font/` | The picker's font atlas, its generator, and the fonts' SIL OFL 1.1 licences |

A workspace of its own, outside the main one. No firmware ships with it; you bring your own
`.fwsc` packages.

- Building: [docs/building.md](../../docs/building.md)
- Installing on a Brick: [docs/installing.md](../../docs/installing.md)
- Controls: [docs/controls.md](../../docs/controls.md)
- Settings and files: [docs/configuration.md](../../docs/configuration.md)
- The hub client: [docs/hub.md](../../docs/hub.md)
- How it fits together: [docs/architecture.md](../../docs/architecture.md)

MIT, © 2026 Allan Noer ([LICENSE-FORK](../../LICENSE-FORK)). Built on fm1-emu by Joakim Eriksson
(MIT, [LICENSE](../../LICENSE)). Fonts: Barlow and Press Start 2P, SIL OFL 1.1 (`font/OFL-*.txt`).

# Architecture

How the parts fit, from fm1-emu's crates to the port on the Brick. What changed in fm1-emu's own
crates is in [changes-from-upstream.md](changes-from-upstream.md); the engine's design is in
[engine.md](engine.md).

```mermaid
flowchart TB
    subgraph main["main workspace (fm1-emu, with this fork's core changes)"]
        isa["fm1-isa<br/>instruction tables, indexed decode"]
        core["fm1-core<br/>decoder, micro-ops, interpreter, JIT"]
        soc["fm1-soc<br/>package loader, LCD, flash, peripherals,<br/>HLE, Machine, core 1 worker (par)"]
        fe["fm1-emu, fm1-live, fm1-web, fm1-map<br/>(fm1-emu's front ends, unchanged)"]
    end
    subgraph eng["crates/fm1-eng (own workspace)"]
        tr["translator: fm1-core blocks to AArch64"]
        rt["dispatcher, linking, event stub, fault handler"]
        c1["core 1 on a second Engine (worker thread)"]
    end
    subgraph brick["crates/fm1-brick (own workspace)"]
        ui["SDL2: picker, LCD, side column, menus, editor"]
        au["audio queue and pacing"]
        hub["hub client (curl)"]
        io["MIDI, USB audio, LEDs, input devices"]
    end
    isa --> core --> soc
    soc --> fe
    core --> eng
    soc --> eng
    soc --> brick
    eng --> brick
```

## The crates

| Crate | From | Role here |
|---|---|---|
| `fm1-isa` | fm1-emu, changed | Instruction tables and decoding. The fork adds an indexed decode. |
| `fm1-core` | fm1-emu, changed | Fetch, decode, micro-ops (`Fast`), block building. Its interpreter runs the rare instructions the engine does not translate and is the reference in tests. Its JIT runs the upstream path. |
| `fm1-soc` | fm1-emu, changed | The SoC model: package loader, LCD, SPI flash and saves, peripherals, `Machine`, core 1's worker (`par`), the HLE pieces. The engine calls it for every device access it does not handle itself. |
| `fm1-emu`, `fm1-live`, `fm1-web`, `fm1-map`, `fm1-plugin` | fm1-emu | fm1-emu's front ends and tools, unchanged. The port does not use them. |
| `fm1-eng` | new | The translating engine. AArch64 only, a workspace of its own. |
| `fm1-brick` | new | The Brick port. A workspace of its own (SDL2, the engine). |

`fm1-eng` and `fm1-brick` are excluded from the main workspace (`Cargo.toml`), so the main
workspace still builds everywhere fm1-emu builds. Both use the core crates by path.

## Two ways to run a firmware

The port has one machine type, fm1-soc's `Machine`, and two ways to run it:

| | Engine (default) | Upstream path (`FM1_ENGINE=upstream`) |
|---|---|---|
| Core 0 | `fm1-eng`, perf mode | fm1-core's JIT |
| Core 1 | a second `fm1-eng` engine on fm1-soc's worker thread | fm1-core's JIT on the worker thread |
| Run loop | `fm1_eng::run::Attached::run`: fm1-soc's `Machine::run` re-expressed around the engine | fm1-soc's `Machine::run` |
| Devices | fm1-soc's `Soc`; hot registers inline in translated code | fm1-soc's `Soc`; some registers inline in compiled code |
| Wait-loop skip | off | on by default (`FM1_WAIT_IDLE`, follows `FM1_HLE_WAIT`) |
| Warm lists | not used | applied and written |

Both run every firmware with the same settings. The port attaches the engine to the machine when a
session starts (`eng::attach`) and detaches it before the machine is dropped; detaching gives the
`Soc` its own memory buffers back.

## Data flow in the port

```
   input devices ─┐        ┌─ /dev/snd/midiC*D* (USB keyboards, the computer over USB)
   SDL controller ┤        │
                  ▼        ▼
            main thread ── key and knob events ──▶ fm1-emu thread
            (SDL: picker,                           │  Machine + engine
             drawing,                               │  core 0 in steps of 100,000 instructions
             audio queue) ◀── LCD frames (≤ FM1_FPS)┤
                  │      ◀── audio halves ──────────┘
                  │                                  core 1 worker thread
                  ▼                                  (second engine, ≤ 16,384 cycles behind)
            SDL audio device ──▶ speaker / headphones
                  └── copy ──▶ fm1-usbaudio ──▶ aplay ──▶ USB audio to a computer
```

The emulator thread paces guest time against the audio queue: it keeps the audio a lead of
`FM1_AUDIO_LEAD_MS` (40 ms) ahead of the device. The lead grows by 5 ms each time the queue runs
empty, up to `FM1_AUDIO_LEAD_MAX_MS` (80 ms).

## The port's threads

| Thread | Does |
|---|---|
| main (SDL) | Input, picker, drawing, the side column, help and menus, the audio queue (SDL queue mode, 1024 frames by default) |
| `fm1-emu` | One per machine. Builds the machine, attaches the engine, runs core 0 in steps of 100,000 instructions, paces against the audio queue, sends LCD frames |
| core 1 worker | fm1-soc's `par` worker, running core 1 on its own engine. Pinned by `FM1_CORE1_CPU` |
| `fm1-reap` | Joins a dropped preboot session's threads |
| `fm1-hub`, `fm1-get`, `fm1-pics` | Reading the hub's list, downloading packages, fetching card pictures (at most two), each through a `curl` or `wget` process |
| `fm1-midi`, `fm1-midi-in` | Finds MIDI devices every 2 s and reads each one |
| `fm1-usbaudio` | Feeds a copy of the audio to `aplay` on the USB gadget's sound card, from a ring of about 120 ms |
| `fm1-evin` | Reads F1, F2 and the slider from the Brick's input devices |
| `fm1-leds` | Writes the Brick Pro's LEDs, at most 30 times a second |

## The port's features

- **Picker** with two tabs. LOCAL lists the packages in `fm1/firmware/` as cards per firmware
  family, the one used last first, with save date, last speed and hub status. HUB lists the hub's
  FM-1 firmwares ([hub.md](hub.md)).
- **Preboot.** While the picker is shown, up to two firmwares boot behind it, muted, undrawn and
  without input. The one chosen last uses the emulator's CPUs, the other the remaining CPUs at a
  lower priority. Each parks once its boot is over (at least 7 s of guest time) and it has stayed
  ahead of real time for two steady guest seconds. The chosen one resumes warm; the other is
  dropped unsaved.
- **Run records and a watchdog.** `fm1.runs` remembers how each firmware ran. A firmware that has
  drawn nothing and played nothing 20 s after its start is stopped and marked "does not run".
- **Saves.** One 1 MiB flash image per package, named by the package's SHA-256, written when you
  leave the firmware and only if the flash changed. A new version of a firmware can take an older
  version's save.
- **Controls in layers**, per-firmware layouts and an editor ([controls.md](controls.md)).
- **MIDI and USB.** USB MIDI keyboards play the panel's keys; `FM-1.sh` makes the Brick a USB MIDI
  and audio device for a computer.
- **LEDs** on the Brick Pro show the layer, latches, REC and knob turns.
- **Logs.** `fm1.log` gets a report line every 5 s: speed, busy share, missed audio, the audio
  queue, the longest stall, an `Engine:` line and an audio level line.

## Platform specifics

- The engine needs an AArch64 host: macOS (development) or Linux with glibc (the Brick, glibc 2.34,
  Cortex-A53).
- On Linux the engine moves the SoC's RAMs into memfd mappings shared between the `Soc`, core 1 and
  translated code, makes code writable only while it writes it (`mprotect`), and handles faults with
  `sigaction` handlers chained to Rust's own.
- The port is built for KNULLI's SDL2 (`mali` video backend) and reads the Brick's input devices
  and LEDs through Linux's evdev and sysfs. It also builds on an Apple silicon Mac with Homebrew's
  SDL2, for testing ([building.md](building.md#the-port-on-the-mac)).

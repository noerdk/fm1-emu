# Configuration

The port and the libraries are configured with environment variables, and the port also reads two
small files in its data folder. Set variables in `FM-1.sh` or in the environment that starts it.
Every launch writes a `Switches:` line to `fm1.log` with what took effect.

Conventions below: **on** means on when unset or set to anything but `0`; **off** means on only
when set (to anything but `0` or empty, unless the entry says otherwise). Defaults were read from
the code.

## FM-1.sh

| Variable | Default | Effect |
|---|---|---|
| `FM1_SDL_VIDEODRIVER` | `mali` | Exported as `SDL_VIDEODRIVER`. KNULLI's SDL2 build for the Brick calls its backend `mali`. |
| `FM1_CPU_MAX` | on | Raises each CPU policy's `scaling_max_freq` to `cpuinfo_max_freq` for the session and puts the old value back on exit. KNULLI caps the Brick below its maximum. `0` leaves it alone. |
| `FM1_USB_MIDI` | on | Sets up the USB gadget "FM-1 Brick" (MIDI) while FM-1 runs, if the USB port is in device mode and no other gadget uses it. `0`: never. |
| `FM1_USB_AUDIO` | on | Adds a USB audio input (UAC2, 44.1 kHz, 16 bit, stereo, Brick to computer only) to the same gadget. Also read by the port: `0` starts no audio feeder. |

`FM-1.sh` also sets `FM1_KNULLI_LAYOUT=1`, and these unless already set: `FM1_THREADED_CORE1=1`,
`FM1_EMU_CPU=2`, `FM1_CORE1_CPU=3`, `FM1_PREBOOT=1`, `FM1_PREBOOT_WARM=0`. It keeps the last five
logs (`fm1.log`, `fm1.log.1` … `fm1.log.4`), creates `fm1/firmware/`, continues KNULLI's LED daemon
on exit in any case, and takes the USB gadget down on exit.

## The port (fm1-brick)

### Engine and guest

| Variable | Default | Effect |
|---|---|---|
| `FM1_ENGINE` | the engine | `upstream` or `0`: fm1-soc's `Machine::run` with fm1-core's JIT (the old path). Anything else: the engine, for every firmware. |
| `FM1_MHZ` | `240` | Guest clock in MHz (40–480), the same for every firmware. |
| `FM1_NO_JIT` | off | Upstream path: fm1-core's interpreter instead of its JIT. |
| `FM1_ENG_PROF` | off | Sample whether the emulator thread is in translated code; reported in the `Engine:` log line. |

### Threads, CPUs and pacing

| Variable | Default | Effect |
|---|---|---|
| `FM1_EMU_CPU`, `FM1_CORE1_CPU` | unpinned (`FM-1.sh`: `2`, `3`) | CPU for the emulator thread and for core 1's worker. |
| `FM1_PIN` | on | `0`: no pinning, no priority changes, SDL's threads not moved. |
| `FM1_NICE` | `-10` | Nice value of the emulator and core 1 threads. |
| `FM1_RT` | unset | `1`–`99`: `SCHED_FIFO` at that priority instead of nice. Only with threads pinned to CPUs of their own. |
| `FM1_SDL_CPUS` | unset | `auto`, or a CPU list: keep SDL's and the audio client's threads on those CPUs (or off the emulator's). No gain was measured. |
| `FM1_AUDIO_SAMPLES` | `1024` | SDL audio buffer in frames (64–8192). |
| `FM1_AUDIO_LEAD_MS` | `40` | How far ahead of the audio device the emulator keeps (10–500). |
| `FM1_AUDIO_LEAD_MAX_MS` | `80` | The lead grows by 5 ms each time the queue runs empty, up to this (at most 500), and shrinks again after 5 s without. |
| `FM1_FPS` | `30` | Most LCD frames drawn a second (1–60). |
| `FM1_SDL_SLEEP_US` | `4000` | The SDL loop's sleep (100–20000 µs). |
| `FM1_WINDOWED` | off | A window instead of full screen (desktop testing). |

### Preboot and boot

| Variable | Default | Effect |
|---|---|---|
| `FM1_PREBOOT` | on (`FM-1.sh`: `1`) | Up to two firmwares boot behind the picker, muted, undrawn and without input. `seq`: one after the other. `0`: a firmware boots only when chosen. |
| `FM1_PREBOOT_MIN_MS` | `7000` | Earliest guest time at which a prebooted firmware counts as ready. The same for every firmware. |
| `FM1_PREBOOT_CAP_MS` | `40000` | Guest time at which it counts as ready regardless. |
| `FM1_PREBOOT_NICE` | `10` | Nice value of the second firmware booting behind the picker. |
| `FM1_PREBOOT_WARM` | `0` | `1`–`64`: once ready, play that many muted notes so their code is compiled too. Off, because the firmware has then heard keys nobody pressed. |
| `FM1_BOOT_AHEAD` | off | Only `1` turns it on: a firmware's boot runs unpaced and muted until it keeps ahead of real time. |

### Features

| Variable | Default | Effect |
|---|---|---|
| `FM1_CONTROLS` | layers | `classic`: the button mapping from before the layers. |
| `FM1_KNULLI_LAYOUT` | off (`FM-1.sh`: `1`) | Swaps A/B and X/Y back to the labels printed on the Brick. KNULLI maps them by position. |
| `FM1_WATCHDOG_SECS` | `20` | A firmware that has drawn nothing and played nothing this long after its start is stopped and marked "does not run". `0`: off. |
| `FM1_MIDI` | on | USB MIDI keyboards: notes play the panel's keys, everything else goes to the firmware's MIDI IN. `midi`: notes go to MIDI IN as well. `0`: off. |
| `FM1_MIDI_DEV` | auto | A fixed device path instead of every `/dev/snd/midiC*D*` (testing, for example a FIFO). |
| `FM1_HUB_NET` | on | `0`: no network use at all. The HUB tab shows the list kept on the device. |
| `FM1_HUB_URL` | the hub's `catalog.json` | Another address for the list (testing; `file://` works). |
| `FM1_WARM_CAP` | `60000` | Entries kept in a warm list (upstream path only). |
| `FM1_DIAG` | on | `0`: leave the "where the time went" lines out of the log. |

### Testing and profiling

`FM1_AUTOSTART=<index>[,<index>…]` (play packages by name order, then quit),
`FM1_AUTOSTART_DELAY_MS`, `FM1_RUN_SECS`, `FM1_TEST_KEYS` (`play`, `slow`, `use`, `seq:<key>@<ms>,…`,
`none`, or any other value for three held notes; each optionally `+<key>` to tap a key first),
`FM1_TEST_PAD`, `FM1_TEST_SCRIPT`, `FM1_TEST_BACK_SECS`, `FM1_TEST_DEAD`, `FM1_TEST_PRO`,
`FM1_UNPACED`, `FM1_NO_LCD`, `FM1_LCD_FULL`, `FM1_LCD_TEST` (`copy` or `present`), `FM1_PMU` (a hex
list of counters, Linux), `FM1_PREBOOT_TRACE`. Each is described where `crates/fm1-brick/src/main.rs`
reads it.

## The engine (fm1-eng)

| Variable | Default | Effect |
|---|---|---|
| `FM1_ENG_CORE1` | on | Core 1 runs on its own engine on the worker thread. `0`: core 1 on the interpreter there. |
| `FM1_ENG_REP` | on | `rep` loop bodies translated. `0`: through the interpreter. |
| `FM1_ENG_XIPMAP` | on | The flash past the firmware image is mapped read-only too. `0`: only the image. |
| `ENG_INLINE_IO` | on | Device registers handled in translated code ([engine.md](engine.md#inline-device-handling)). `0`: all through the helper. |
| `ENG_PF` | `0` | Bitmask: perf-mode piece *i* behaves as in precise mode (for diagnosis). |
| `ENG_NO_INCODE_EVENT`, `ENG_ESC_PC`, `ENG_INTERP_HIST`, `ENG_IO_HIST`, `ENG_REP_DBG`, `ENG_WHY` | off | Diagnosis output. |

Core 1's lag behind core 0 on the engine is a constant, `run::CORE1_LAG` = 16,384 guest cycles.

Tool switches: `FM1_CORPUS` (a directory of `.fwsc` packages for the tools and tests),
`ENG_FLUSH_EVERY` and `ENG_WALL_S` (`lockstep`), `ENG_PASSES` and `ENG_SOC_COST` (`bench`),
`FM1_L0_PERF` and `FM1_L0_KINDS` (`l0fuzz`), `HLERUN_*`, `ENG`, `FM1_HLE_PER_S` (`hlerun`),
`PD_BLOCKS` (`perfdiff`), `WW_FINE_FROM` and `WW_TRACE_FROM` (`watchw`).

## The core (fm1-core, fm1-isa)

All of these are new in this fork. See [changes-from-upstream.md](changes-from-upstream.md) for
what each change does.

| Variable | Default | Effect |
|---|---|---|
| `FM1_ISA_SCAN` | off | Decode by scanning the whole ISA table, as before (slower, same result). |
| `FM1_JIT_REP` | on | `rep` loops compiled. |
| `FM1_JIT_REP_MIN` | `1` | Smallest `rep` count compiled. |
| `FM1_REP_LAPS` | on | One-instruction `rep` bodies loop on their own in core 1's stretches. |
| `FM1_JIT_LOOP` | on | A unit that branches to its own start loops in its code. |
| `FM1_LOOP_BUDGET` | off (the Brick port: on) | `1`: the JIT checks its limit at loop edges only. Not exact: an event can come one forward path late. |
| `FM1_RAM_GUARD` | off | Each compiled RAM body checks its code at entry. |
| `FM1_JIT_PIN` | `1` (r0–r7) | Guest registers pinned between blocks on AArch64. `0` or empty: none. A comma list pins those registers. |
| `FM1_JIT_SPLIT` | on for Linux/Android, off elsewhere | Hot/cold code layout. |
| `FM1_EXT` | `3,1048576` | How far a compiled unit runs on past its first block (parts, instructions). |
| `FM1_TIER2` | off | Second JIT tier (needs the Cargo feature `tier2`). |
| `FM1_T2_PARTIAL`, `FM1_T2_DEBUG`, `FM1_T2_STATS`, `FM1_EXIT_HIST`, `FM1_JIT_MAP=<file>` | off | Diagnosis and profiling. |

## The SoC (fm1-soc)

### High-level emulation

| Variable | Default | Effect |
|---|---|---|
| `FM1_HLE` | off (the Brick port: on) | Master switch. `1`: every HLE piece on unless its own switch is `0`. Off: the exact model, and the pieces below are off unless set to `1`. |
| `FM1_HLE_LCD` | on | An LCD transfer with its interrupt on ends `FM1_HLE_LCD_CYC` cycles after it starts. |
| `FM1_HLE_LCD_CYC` | `256` | |
| `FM1_HLE_LCD_DIV` | `0` | If set, the transfer takes its wire time divided by this instead. |
| `FM1_HLE_SCAN` | on | The key scan's sweeps are held to `FM1_HLE_SCAN_HZ` while the panel is quiet. |
| `FM1_HLE_SCAN_HZ` | `1000` | |
| `FM1_HLE_SCAN_HOLD_MS` | `16` | Hardware pace this long after the input last changed. |
| `FM1_HLE_SCAN_REARM` | `4` | Core 1's idle-probe allowance multiplier while the scan is held. |
| `FM1_HLE_TIMER` | on | Compiled code computes TIMER4's count and reads GPIO port A's output word itself. |
| `FM1_HLE_T4_CLOSE` | `64` | |
| `FM1_T4_SKIP_US` | `20` | |
| `FM1_HLE_WAIT` | on | Turns on core 0's wait rounds and core 1's spin hold by default. |
| `FM1_HLE_C1SPIN` | on (with `FM1_HLE_WAIT`) | Core 1's spin hold by default. |
| `FM1_WAIT_IDLE` | follows `FM1_HLE_WAIT` | `1` or `all`: core 0's remembered wait rounds for every firmware. `0`: off. Not exact. Upstream path only: the engine turns fm1-soc's loop skip off. |
| `FM1_C1_SPIN` | follows `FM1_HLE_C1SPIN` | `1`: core 1's spin hold on. Not exact. |
| `FM1_C1_SPIN_CAP` | `65536` | Cycles per hold before core 1 runs for real. |

### Core 1 and slices

| Variable | Default | Effect |
|---|---|---|
| `FM1_THREADED_CORE1` | off (`FM-1.sh`: `1`) | Core 1 on a worker thread. |
| `FM1_SLICE` | `1024` | Core 0's slice in instructions once core 1 runs (values below 64 are ignored). |
| `FM1_CORE1_CHUNK` | `256` | Core 1's busy chunk (at least 64). |
| `FM1_ENG_C1_CHUNK` | `2048` | Core 1's chunk on the engine (at least 64). |
| `FM1_CORE1_REARM` | `64` | How many idle probes a core 1 run may start. `0`: off. |
| `FM1_CORE1_THROUGH` | off | `1` or `all`: core 1's worker runs longer stretches, for every firmware. |
| `FM1_CORE1_LAZY_IO` | on | With `FM1_CORE1_THROUGH` only. |
| `FM1_CORE1_SLEEP_US` | `300` | The worker spins this long between jobs, then parks. `0`: always spins. |
| `FM1_PAR_LAG` | derived | How far core 1 may fall behind: `FM1_PAR_LAG_SHORT` for slices under 8,192, else four slices. |
| `FM1_PAR_LAG_SHORT` | `131072` | The engine sets 16,384. |
| `FM1_PAR_PROBE` | `512` | |
| `FM1_PAR_SPIN` | off | The emulator thread spins instead of yielding while it waits for core 1. No gain measured. |
| `FM1_PAR_STATS` | off | Worker statistics. |

### Inline device access

`FM1_JIT_MMIO`, `FM1_JIT_GPIO`, `FM1_JIT_P33`, `FM1_JIT_SFR`, `FM1_JIT_ADC`, `FM1_SRAM2_INLINE`:
all on; `0` turns one off. They let compiled code (fm1-core's JIT and the engine) handle those
registers itself.

### Other

| Variable | Default | Effect |
|---|---|---|
| `FM1_RTI_SERVICE` | off | `rti` the old way, through `service()`. |
| `FM1_WARM` | on | Warm lists (upstream path only). `0`: none applied, recorded or written. |
| `FM1_REFILL_LOG` | `0` | `1`: a log line per missed refill, `2`: per audio half. |
| `FM1_LCD_TIMED`, `FM1_LCD_INSTANT` | off | Timed LCD transfers when `FM1_STRICT` or `FM1_LCD_TIMED` is set, unless `FM1_LCD_INSTANT` is. |
| `FM1_IRQ_TRACE` | off | Interrupt trace. |

fm1-emu's own switches (`FM1_STRICT`, `FM1_TRACE`, `FM1_NO_LOOPSKIP`, `FM1_USB_SIE_NS`,
`FM1_ADC_QUIET`, `FM1_FLASH_TRACE`, the other `*_TRACE` switches and so on) are unchanged.

## build.sh

| Variable | Default | Effect |
|---|---|---|
| `SDL_ARM64_LIB` | `crates/fm1-brick/sdl-arm64/usr/lib/aarch64-linux-gnu`, fetched once from Debian | Directory with an arm64 `libSDL2-2.0.so.0` to link against. |
| `ZL` | `zig-link` | Linker wrapper; `zig-link-gen` for an instrumented (PGO) build. |

Arguments: `build.sh [extra RUSTFLAGS] [target dir]`. See [building.md](building.md).

## Files in the data folder

`FM-1.sh` passes `fm1/` next to it as the data folder (on KNULLI: `/userdata/roms/ports/fm1/`).

### `input.conf`

Optional. `key = value` lines; `;` or `#` starts a comment. A line the port does not understand is
logged.

| Key | Default | Meaning |
|---|---|---|
| `f1` | `59` | Input key code of F1 (the left button under the screen, Brick Pro). |
| `f2` | `60` | Input key code of F2 (the right one). |
| `slider` | `1` | Input switch code of the slider. |
| `slider_play` | `0` | The slider's value for PLAY (0: up). |
| `sdl_f1`, `sdl_f2` | `0`, `1` | SDL raw joystick buttons for F1 and F2, used where the input devices give none. |
| `leds` | `on` | `on`, `auto` or `off`; see [controls.md](controls.md#leds-brick-pro). |
| `led_f1`, `led_f2` | `9`, `8` | The `sunxi_led<n>` under F1 and F2. |

An unknown key or switch code from the input devices is logged as `unknown input code N`.

### `ui.ini`

One key, `coach = seen`, written once the one-time hint about L2, R2, MENU and F1 has been shown.

### Other files

| Path | What |
|---|---|
| `fm1-brick` | The port binary. |
| `firmware/*.fwsc` | Your packages. Hub downloads land here too, through a hidden `.part` file that is renamed only after the size and SHA-256 check. Files starting with a dot are not listed. |
| `saves/<sha256>.flash` | The flash save (1 MiB) of the package with that SHA-256. Written when you leave the firmware, only if the flash changed. |
| `saves/<sha256>.screen` | The LCD as you last left it (240 × 240 RGB565), shown on the picker card. |
| `saves/<sha256>.controls` | That firmware's button layout ([controls.md](controls.md#your-own-layout-per-firmware)). |
| `saves/<sha256>.name` | The package's file name and hub id, beside every save, so a save of a deleted package can still be offered to a later version. |
| `saves/<sha256>.carry` | The answer to "take presets from another version?", asked once per firmware. |
| `saves/<sha256>.warm`, `.warm-tmp` | Warm lists (upstream path only). |
| `hub/catalog.json`, `hub/catalog.fetched` | The hub's list as last read, and when (Unix time). `catalog.json.part` while it is read. |
| `hub/installed.tsv` | Packages known as the hub's: SHA-256, id, version, file, downloaded here or not. |
| `hub/pics/<id>-<sha>.png`, `<id>-<sha>.fail`, `pics/offline` | Cached card pictures (at most 320 × 320), failures, and the offline marker for the day. |
| `fm1.last` | File name of the firmware chosen last. |
| `fm1.runs` | One line per firmware: SHA-256, time, `ok`/`fail`, speed in hundredths of real time, note. |
| `fm1.log`, `fm1.log.1` … `fm1.log.4` | This launch's log and the four before it. |

Deleting a firmware in the picker removes its `.warm`, `.warm-tmp`, `.carry` and `.screen` files.
The save goes only if you confirm, and `.controls` only when no save is left.

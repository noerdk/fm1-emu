# Changes from fm1-emu 0.6.0

This page lists everything this fork changes or adds compared with
[fm1-emu](https://github.com/joakimeriksson/fm1-emu) 0.6.0 (commit `59842ca`). It is written for
two readers: someone who wants to know what the fork does differently, and fm1-emu's maintainer,
who may want some of it back as separate pull requests.

| Commit | What |
|---|---|
| `2af70e5` | Changes to fm1-emu's own crates: `fm1-isa`, `fm1-core`, `fm1-soc` |
| `c631d24` | Diagnostic and benchmark examples in `fm1-soc/examples` |
| `4c9048d` | New crate `fm1-eng`: the translating engine |
| `66103eb` | New crate `fm1-brick`: the TrimUI Brick port |
| `417558f` | `LICENSE-FORK` and a README note |

`git diff 59842ca 2af70e5 -- crates/` shows the whole core change (about 7,300 lines added, 440
removed, in 20 files). Nothing outside `crates/fm1-isa`, `crates/fm1-core` and `crates/fm1-soc`
of fm1-emu is changed, except the root `Cargo.toml`, which excludes the two new crates from the
main workspace.

**How to read the entries.** Each item says what it is, why it was made (the symptom or the
measured problem), what changed in the code, the effect, and whether it is a candidate for a
separate pull request to fm1-emu. Numbers come from the lab where this work was done (December
2026). Most of the core items were measured on the **old path**: fm1-emu's JIT with these patches,
in the Brick port, before the engine existed. Some of those runs also had firmware-specific
settings that this fork has removed; where that matters, the entry says so. "Exact" means the
lab compared traces or audio with the change off and found them byte-identical.

**PR candidate** means: a bug fix or a generic device-model or speed improvement that stands on its
own. Engine-only and Brick-only work is marked no.

## Summary

| # | Item | Area | Exact? | PR candidate |
|---|---|---|---|---|
| I1 | Indexed instruction decode | fm1-isa | yes | yes |
| C1 | Lean `rti` path | fm1-core, fm1-soc | yes | yes |
| C2 | Interrupt window only when an interrupt can be taken | fm1-core | yes | yes |
| C3 | More micro-ops (`idle`, sp moves, `rep`, `testset`, …), special registers by index | fm1-core | yes | yes |
| C4 | `rep` loops compiled | fm1-core | yes | yes |
| C5 | JIT speedups (pinning, hot/cold layout, cold paths, longer units, loops in code, …) | fm1-core | mostly; `FM1_LOOP_BUDGET` is not | yes, as small PRs; tier 2 no |
| C6 | AArch64 assembler additions; constants without literal pool | fm1-core | yes | yes |
| C7 | Inline TIMER4, P33 and SRAM2 in compiled code | fm1-core, fm1-soc | yes | yes |
| C8 | Stretch hooks for a threaded bus | fm1-core | yes | with S4 only |
| C9 | `testset` as one bus call | fm1-core | yes | with S4 only |
| C10 | Flag look-ahead remembered per pc | fm1-core | yes | yes |
| C11 | Pairs whose head's flags are read later glued, with exact flags | fm1-core | yes (tested) | yes |
| C12 | Warm lists: code built and compiled ahead | fm1-core, fm1-soc | yes | maybe (larger feature) |
| C13 | Counters and statistics for front ends | fm1-core, fm1-soc | yes | optional |
| C14 | Engine interface (visibility, layout functions, hooks) | fm1-core, fm1-soc | yes | no |
| S1 | High-level emulation (HLE) of LCD transfers, key scan, TIMER4 | fm1-soc | no, by design | yes, as opt-in |
| S2 | Core 0's remembered wait rounds | fm1-soc | no | yes, as opt-in |
| S3 | Core 1's spin hold | fm1-soc | no | yes, as opt-in |
| S4 | Core 1 on a worker thread | fm1-soc | no (threads) | maybe (large) |
| S5 | `FM1_SLICE`, `FM1_CORE1_CHUNK` | fm1-soc | timing changes when set | yes |
| S6 | Core 1 idle-probe rearms 16 → 64 | fm1-soc | yes | yes |
| S7 | Inline GPIO, P33, ADC, SFR and USB paths | fm1-soc | yes | partly |
| S8 | Flash window change tracking | fm1-soc | yes | no |
| S9 | LCD dirty rows | fm1-soc | yes | yes |
| S10 | Missed-refill detector: false positives fixed, true counts added | fm1-soc | diagnostic | yes |
| S11 | Diagnostics, warm-list files | fm1-soc | yes | optional |
| E | `fm1-soc` examples | fm1-soc | — | optional |
| N1 | `fm1-eng`, the engine | new crate | — | no |
| N2 | `fm1-brick`, the Brick port | new crate | — | no |

## Removed before publishing

The lab's version had code aimed at single firmwares. All of it is gone from this fork:

- shortcuts recognised by a firmware's code bytes or version (a SHRUB slice, a division-loop
  shortcut, an idle region, core-0 and main waits for one firmware, version checks for SHRUB v1.92
  and Baud Girl v102 and its key-scan divider);
- the matching switches `FM1_SHRUB_*`, `FM1_BG_SCANDIV` and `FM1_SHRUB_MHZ`, and the port's
  `universal_switches` that dropped them when the engine ran;
- `FM1_BOOT_AHEAD=auto`, which picked one firmware.

What took their place: `FM1_WAIT_IDLE` and `FM1_CORE1_THROUGH` act on every firmware the same way
when set (S2, S4); `FM1_SLICE` is a generic slice size (S5); the preboot floor is 7 s for every
firmware; `FM1_BOOT_AHEAD=1` is the only boot-ahead setting. The engine never needed the
shortcuts: every firmware runs on it at 240 MHz with the same settings.

A grep of `crates/` for the removed names finds nothing.

## fm1-isa

### I1. Indexed instruction decode

- **What.** `decode_win` scans only the ISA classes that can match an instruction's first one or
  two bytes, instead of the whole table. The candidate lists are built lazily and kept for the
  process.
- **Why.** Guest code met for the first time cost about 38 µs a decode on the Brick's Cortex-A53
  (code comment). A new note or screen of a few thousand instructions stalled the emulator by
  20–150 ms, heard as a glitch right after choosing a firmware.
- **Change.** Upstream code changed: `decode_win`. New: `candidates()`, `decode_among()`. The old
  path is kept as `decode_win_scan`, with a test that the two agree
  (`the_indexed_decode_is_the_table_scan`). `FM1_ISA_SCAN=1` uses the old scan.
- **Effect.** With C10, first-time decode about 5× faster. Old path, Brick port, first 5 s after
  choosing a firmware: SHRUB 0.93 → 0.99× real time; Baud Girl with hand-like input 0.87 → 0.95×.
  Exact.
- **PR candidate: yes.** Generic, exact, self-tested.

## fm1-core

### C1. Lean `rti` path

- **What.** A new `Bus::rti(core, depth)` hook. Its default calls `service()` as before. fm1-soc's
  `Soc` updates its "in an interrupt handler" state itself and stops the run only when an interrupt
  is pending.
- **Why.** Every `rti` went through `service()` and a trip through the run loop. One tested
  firmware returns from about 62,000 interrupts a guest second.
- **Change.** Upstream code changed: `rti` in the interpreter calls `bus.rti`; `Soc::rti` new.
  `FM1_RTI_SERVICE=1` restores the old behaviour.
- **Effect.** About 2.5 % for that firmware on the Mac, measured alone. Exact.
- **PR candidate: yes.**

### C2. Interrupt window only when an interrupt can be taken

- **What.** After `sti`, a special-register pop or an icfg write, the run loop is asked to look only
  if a pending interrupt could be taken now (`irq_window_if`, `Bus::pending_prio`).
- **Why.** Each such look was a return to the run loop; most found nothing.
- **Effect.** Part of the event-path work measured together with C1 and C3. Exact.
- **PR candidate: yes.**

### C3. More micro-ops, special registers by index

- **What.** New `Fast` micro-ops for `idle`, user/supervisor stack-pointer moves (`SpMove`), `rep`,
  `testset`, `IfZ`, the hardware lock and psr reads. Special-register push and pop by index
  (`sreg_get_idx`, `set_sreg_idx`) instead of by name.
- **Why.** These instructions went through `execute`'s decode and a string match each time.
- **Effect.** Old path, Brick, together with S6: Baud Girl 0.683 → 0.857× real time (guest
  10–30 s). Exact.
- **PR candidate: yes.**

### C4. `rep` loops compiled

- **What.** `rep` is a micro-op, and a `rep` body runs as compiled code that loops itself
  (`Jit::rep_entry`). In core 1's probing stretches the laps of a one-instruction `rep` body run in
  a loop of their own (`rep_laps`).
- **Change.** Upstream code changed (block builder, JIT). Switches: `FM1_JIT_REP` (on),
  `FM1_JIT_REP_MIN` (1), `FM1_REP_LAPS` (on).
- **Effect.** Neutral on the lab's benchmark by itself; the stretch part was one piece of the
  change that brought Baud Girl to real time on the old path (measured with firmware-specific
  settings this fork removed). Exact.
- **PR candidate: yes.**

### C5. JIT speedups

Upstream code changed in `jit.rs`; the experimental second tier is new (`jit/`).

| Change | Switch (default) | Measured | Exact |
|---|---|---|---|
| Guest r0–r7 pinned in host registers between blocks | `FM1_JIT_PIN` (on: `1` = r0–r7; `0` off; or a list) | not measured alone | yes |
| Hot/cold layout: unit bodies packed together, entries, out-of-line paths and exits in a cold stream | `FM1_JIT_SPLIT` (on for Linux/Android, off elsewhere) | Brick (32 KB L1I): SHRUB +16 %, Baud Girl +5 %; Apple silicon −13 % (code comment) | yes |
| Slow paths out of line, registers preloaded, sp cached, register-pair forwarding, XIP-first loads by hint | — | not measured alone | yes |
| Fall-through blocks compiled into one unit | `FM1_EXT` (`3,1048576`: parts, instructions) | not measured alone | yes |
| A unit that branches to its start loops in its own code, registers kept | `FM1_JIT_LOOP` (on) | not measured alone | yes |
| The run's limit checked at loop edges only | `FM1_LOOP_BUDGET` (on) | not measured alone | **no**: an event can come up to one forward path late |
| RAM guards optional: compiled RAM code dropped on a code-word write instead | `FM1_RAM_GUARD` (off) | see C6 | yes |
| C flag not computed when dead | — | not measured alone | yes |
| Second JIT tier, sampled | `FM1_TIER2` (off; Cargo feature `tier2`) | experimental | — |

- **Why.** On the Brick, fm1-emu's JIT ran SHRUB at 0.117× real time at the start of the work
  (an older fm1-emu commit). Profiles showed about half of the main thread's cycles waiting on
  instruction fetch, and much time in register traffic around unit entries and exits.
- **Note.** The doc comment on `FM1_JIT_PIN` still says the default is "none"; the code pins
  r0–r7 by default on AArch64.
- **PR candidate: yes, as separate small PRs.** `FM1_LOOP_BUDGET` changes timing and should be
  opt-in upstream. Tier 2 is experimental: no.

### C6. AArch64 assembler additions

- **What.** `finish_split` for the split layout, many new encodings, and `ldr_lit_x` builds a
  64-bit constant with `mov` sequences instead of a literal-pool load.
- **Why.** On the Brick's Cortex-A53 the RAM guard's literal load was 8 % of compiled code's time
  (code comment).
- **PR candidate: yes.**

### C7. Inline TIMER4, P33 and SRAM2 in compiled code

- **What.** New bus hooks let fm1-core's JIT access a few device words without a helper call:
  `jit_t4` (TIMER4's count computed from the clock), `jit_mmio` (P33 CON and DAT), `jit_mmio_ptr`
  (GPIO port A's output word). A second inline RAM for SRAM2 (`JitMem::ram2`). Route-27 pops
  inline in stretches.
- **Why.** Helper calls cost 100–150 Brick cycles each. One dual-core firmware read TIMER4 3.7 M
  times a guest second.
- **Change.** Upstream code changed (`Bus` trait, JIT). Switches: `FM1_HLE_TIMER`,
  `FM1_JIT_MMIO`, `FM1_SRAM2_INLINE`, all on.
- **Effect.** Old path, lab benchmark: Melodee 0.12 → 0.30× with the SRAM2 change; its helper
  TIMER4 reads 3.72 M → 6.4 k a second with the TIMER4 change. Exact.
- **PR candidate: yes.**

### C8. Stretch hooks for a threaded bus

- **What.** `Bus::stretch_looks`, `stretch_io`, `poll`. No-ops by default; core 1's worker bus
  (S4) uses them.
- **PR candidate: only together with S4.**

### C9. `testset` as one bus call

- **What.** `Bus::test_set8`: the byte test-and-set is one call, so a threaded bus can make it
  atomic.
- **PR candidate: only together with S4.**

### C10. Flag look-ahead remembered per pc

- **What.** The flag look-ahead (`flags_read_later`) is memoised per pc (`flag_look`).
- **Effect.** Part of I1's 5× faster first-time decode. Exact.
- **PR candidate: yes.**

### C11. Pairs with live flags glued, with exact flags

- **What.** fm1-emu's block builder did not glue a pair whose head's flags are read later, because
  "the JITs do not set them". The fork glues them when the JIT can compute the head's flags exactly
  (`jit::exact_flags`), and records that on the pair (`BOp::flags`).
- **Change.** Upstream code changed (block builder, JIT flag code). Test:
  `exact_flags_match_the_interpreter`.
- **Effect.** Fewer careful (interpreted) instructions. This change is also what exposed an
  engine bug (see [the engine's bugs](#bugs-found-in-the-engine)).
- **PR candidate: yes, with its test.**

### C12. Warm lists

- **What.** A session records which blocks it built and which units it compiled. The next session
  builds and compiles them ahead, behind the picker. A unit is installed only when the run would
  compile the same thing, so the run stays exact. The list is keyed to the build
  (`FM1_WARM_BUILD`, an FNV hash of the isa, core and soc sources, set by `build.rs`).
- **Change.** New: `fm1-core/src/warm.rs`, `fm1-soc/src/warm.rs`, `Cpu::warm_record`,
  `warm_take`, `warm_apply`, `Jit::precompile`, `take_pending`.
- **Effect.** Old path, Brick port, SHRUB, 60 s: compiles at first run 5,209 → 1,498, new-code
  time in the first 5 s 132 → 34 ms, the longest single run 42.9 → 18.0 ms. Speed unchanged.
  Exact.
- **Note.** Only fm1-core's JIT uses warm lists. The engine neither writes nor applies them.
- **PR candidate: maybe**, as one larger feature PR.

### C13. Counters and statistics

- **What.** `cnt.rs` (counters compiled in only with `--cfg fm1_count` or `fm1_state`),
  `jit_compile_stats`, `block_build_stats`, `warm_install_stats`, `FM1_EXIT_HIST`, `FM1_JIT_MAP`.
- **PR candidate: optional.**

### C14. Engine interface

What `fm1-eng` needs from the core. Visibility only, except a few hooks:

- `pub mod engine_api` re-exports `BOp`, `Base`, `Cond`, `Fast`, `Op`, `RmwOp`. Made public:
  `Cpu::block_at`, `Cpu::exec_fast`, `Cpu::bops`, `Cpu::swaps`, `Cpu::user_irq`, `Cpu::drop_jit`,
  `Fast::regs_rw`, `sets_flags`, `reads_flags`, `may_jump`, `Bus::jit_mem`, `PlainState`.
- In fm1-soc: `Ram::data` and `Ram::code` public, with `Ram::bytes()` (the engine moves RAM into
  shared memory), `XIP_FLASH_OFFSET`, `Soc::xip_gen` and `xip_dirty` (S8), the layout functions
  `jit_gpio_a`, `jit_p33`, `jit_sfr_plain`, `jit_usb`, `jit_adc` (S7), and the `par::Runner` hook
  with `ParBus`, through which core 1's worker runs an external engine.
- **PR candidate: no**, unless fm1-emu wants an API for external engines.

## fm1-soc

### S1. High-level emulation (HLE)

New `hle.rs`. Each piece is keyed to a hardware block, never to a firmware.

| Piece | What it does | Switch (default) |
|---|---|---|
| LCD transfer | An SPI1 transfer with its interrupt on ends `FM1_HLE_LCD_CYC` cycles (256) after it starts, not after its wire time. The LCD image still comes from the transferred bytes. | `FM1_HLE_LCD` (on), `FM1_HLE_LCD_CYC` (256), `FM1_HLE_LCD_DIV` (0: off) |
| Key scan | The SPI2 transfer that starts a new sweep of the key matrix's columns is held to `FM1_HLE_SCAN_HZ` while the panel is quiet. Columns within a sweep keep hardware pace, so a firmware's debounce counts sweeps as before. Hardware pace returns for `FM1_HLE_SCAN_HOLD_MS` after any input change. | `FM1_HLE_SCAN` (on), `_HZ` (1000), `_HOLD_MS` (16), `_REARM` (4) |
| TIMER4 | Compiled code computes TIMER4's count itself (C7). Exact. | `FM1_HLE_TIMER` (on), `FM1_HLE_T4_CLOSE` (64) |
| Waits | Core 0's remembered wait rounds (S2) and core 1's spin hold (S3) on by default. | `FM1_HLE_WAIT` (on), `FM1_HLE_C1SPIN` (on) |

- **Why.** Some peripherals cost far more to emulate cycle by cycle than what they do. Two of the
  tested firmwares drive the LCD by DMA with its interrupt and clock the key matrix through SPI2
  with an interrupt per transfer: about 49,300 interrupts a guest second for the key scan alone.
- **Effect.** Mac, unthreaded, a fixed workload: four SHRUB runs 49.3 → 28.9 s; Baud Girl
  21.9 → 14.2 s. Old path on the Brick: the new SHRUB +47 %; stock the same speed at 84 % instead
  of 92 % busy.
- **Not exact, by design.** With the LCD piece, one firmware's note onsets move by up to about
  ±20 ms. `FM1_HLE=0` turns every piece off and gives the exact model; `FM1_HLE_<NAME>=0` turns one
  off.
- **Note.** In this fork the HLE pieces are on by default wherever `fm1-soc` is used, including
  fm1-emu's own front ends.
- **PR candidate: yes, as an opt-in feature** (off by default upstream).

### S2. Core 0's remembered wait rounds

- **What.** A loop round that a probe has proved to read only registers and plain memory and
  write only registers is remembered with the values it loaded. When core 0 is at that round
  again with the same registers and the same memory words, its rounds up to the next event are
  skipped at once. The guest's instruction count and clock move as if they had run.
- **Change.** `LoopSkip` in `machine.rs` (`free` mode). `FM1_WAIT_IDLE=1` (or `all`) on,
  `0` off; unset, it follows `FM1_HLE_WAIT` (on). The same for every firmware; the lab's
  firmware-specific variant is removed.
- **Not exact**: the two cores interleave differently. The exit cycle is the same.
- **Note.** The engine turns fm1-soc's loop skip off and does not use this.
- **PR candidate: yes, as opt-in.**

### S3. Core 1's spin hold

- **What.** A core 1 that waits for work is held while every word its loop loads stays the same,
  capped at `FM1_C1_SPIN_CAP` cycles (65,536) per hold.
- **Why.** In several firmwares core 1 spins in an empty loop at full speed, which costs a host CPU.
- **Change.** New `spin.rs`. `FM1_C1_SPIN=1` on; unset, it follows `FM1_HLE_C1SPIN` (on).
- **Effect.** Old path, Brick port: the new SHRUB 0.329 → 0.801× at 240 MHz. Without the cap, one
  dual-core firmware missed audio refills after about 250 s of random input; the cap fixed that.
- **Not exact.**
- **PR candidate: yes, as opt-in.**

### S4. Core 1 on a worker thread

- **What.** With `FM1_THREADED_CORE1=1`, core 1 runs on a worker thread (`par.rs`,
  `machine::run_threaded`), at most a lag behind core 0. Core 1's peripheral accesses become
  requests that core 0's thread serves. The machine falls back to the sequential runner when the
  worker does not pay off (`Par::unprofitable`).
- **Switches.** `FM1_THREADED_CORE1` (off in the core; `FM-1.sh` sets 1), `FM1_PAR_LAG`,
  `FM1_PAR_LAG_SHORT` (131,072 cycles; the engine sets 16,384), `FM1_CORE1_SLEEP_US` (300 µs of
  spinning before the worker parks), `FM1_PAR_SPIN` (off), `FM1_PAR_PROBE` (512),
  `FM1_CORE1_THROUGH` (off; `1` or `all` gives core 1's worker longer stretches for every
  firmware), `FM1_CORE1_LAZY_IO` (on, with THROUGH only), `FM1_ENG_C1_CHUNK` (2,048, the engine's
  core 1 chunk).
- **Why.** The two emulated cores then use two host CPUs.
- **Effect.** Part of every old-path real-time result. Not measured alone.
- **Not exact**: threaded runs are not repeatable instruction for instruction.
- **PR candidate: maybe**, as one larger PR.

### S5. Slice sizes

- **What.** `FM1_SLICE` sets core 0's slice (default `SLICE`, 1,024 instructions; values below 64
  are ignored) and `FM1_CORE1_CHUNK` core 1's busy chunk (default 256). Larger values mean fewer
  switches between the cores and different timing.
- **PR candidate: yes** (trivial).

### S6. Core 1 idle-probe rearms

- **What.** `FM1_CORE1_REARM`: a core 1 run may start a new idle probe 64 times (was 16; `0` off).
  A core 1 that polls between jobs went on running its polling loop for real once 16 were spent.
- **Effect.** Part of C3's measurement. Exact (the probes are exact).
- **PR candidate: yes.**

### S7. Inline device paths

- **What.** Layout functions that let compiled code handle a few device registers itself: GPIO
  port A and H stores (in place unless they change the bits the SoC watches), P33 CON, SARADC CON
  and RES, plain SFR ranges, and USB CON1 while no cable is attached. LED timing is credited later
  (`led_credit`).
- **Change.** `lib.rs`, `p33.rs`, `usb.rs`, `periph.rs`. Switches `FM1_JIT_GPIO`, `FM1_JIT_P33`,
  `FM1_JIT_ADC`, `FM1_JIT_SFR`, all on. `FM1_GPIO_TRACE` disables the GPIO fast path.
- **Effect.** With the engine on the Brick: X0X's helper I/O calls 938 k → about 120 k a guest
  second; X0X 0.80 → 1.00×, OberVave 0.92 → 1.00×, Melodee 0.76 → 0.87×. These numbers include the
  engine's side of the work.
- **PR candidate: partly.** fm1-core's JIT uses only the P33 and TIMER4/SFR pieces; those could go
  upstream with C7. The rest serves the engine.

### S8. Flash window change tracking

- **What.** `Soc::xip_gen` and `xip_dirty` count and bound every change to the XIP window (flash
  erase and program, a re-read through the flash controller), so the engine can refresh its
  read-only copy.
- **PR candidate: no** (engine only).

### S9. LCD dirty rows

- **What.** `Lcd::dirty_lo` and `dirty_hi` bound the rows changed since a viewer last looked, so a
  front end copies only those.
- **PR candidate: yes.** Harmless, useful to any front end.

### S10. Missed-refill detector

- **What.** fm1-soc's `refill.rs` counted a "missed refill" when a half was identical to the one
  before, or when flat and sounding halves alternated. The fork splits out alternations in near
  silence (`starved_quiet`) and adds counts that look at the words: `replayed` (a non-constant half
  played again word for word: a true miss), `dropped` (a cleared half between two sounding ones),
  `partial` (a half that starts or ends with last time's words). `FM1_REFILL_LOG=1` logs each miss,
  `2` each half.
- **Why.** Stock firmware seemed to miss 75 refills in 60 s on the Brick. Most were the
  alternating rule counting the release tail of each note, some 70 dB down. By the word-level
  count, stock missed 2 on the engine and 2 on fm1-emu's own JIT.
- **PR candidate: yes.** An accuracy fix in fm1-emu's own diagnostic.

### S11. Diagnostics and warm-list files

- **What.** `FM1_IRQ_TRACE`, half hashes, HLE counters, `Machine::core1_waits`, `jit_churn`; the
  warm-list file format in `fm1-soc/src/warm.rs` (kept beside a save, see C12).
- **PR candidate: optional** (`warm.rs` goes with C12).

### E. Examples (`c631d24`)

New in `fm1-soc/examples`, for measuring and comparing builds on any firmware package:
`corpus-prof`, `brick-save-test`, `d5-clock`, `d5-listen`, `d6-trace`, `divergence-trace`,
`hle-runner`, `host-harness-warm`, `static-reach` (adds `fm1-isa` as a dev-dependency). Some header
comments refer to lab documents that are not part of this repository.
**PR candidate: optional**; `divergence-trace` and `hle-runner` are the most generally useful.

## New crates

### N1. fm1-eng

A translating engine for AArch64 hosts that runs core 0, and core 1 on its worker, on fm1-soc's
model. It replaces fm1-core's JIT and run loop on the port's default path. Design:
[engine.md](engine.md). Tools: [testing.md](testing.md).

- **Why.** The old path reached real time for two firmwares only with firmware-specific shortcuts;
  seven others stayed at 0.35–0.66× on the Brick, limited by how fast fm1-core's JIT runs core 0.
- **Effect.** Brick, PGO builds, one firmware (Hortator): 4.63 host cycles per guest instruction
  against 11.31 for fm1-core's JIT, which took it from 0.654× to 1.000× real time at 78 % CPU.
  Across the eleven tested firmwares, see the [status table](../README.md#status).
- **PR candidate: no.** AArch64 only and large. fm1-emu may still want to look at the ideas (pinned
  registers, one 4 GiB mapping, fault-and-patch I/O).

#### Bugs found in the engine

All of these were in the engine's own code, not in fm1-emu. They are listed because the symptoms
may help anyone writing a translator for this chip.

| Bug | Symptom | Fix |
|---|---|---|
| A jump's target was decoded when it was linked | In the fuzz test 192 of 86,240 runs differed: a decode error was raised before the interpreter would ever reach the target | A decode error at a target surfaces only when the target runs, as in the interpreter |
| A device store that made the next tick due stopped the block before the op's post-increment | One firmware diverged during boot in lockstep | Every op with work after its access is one fault site whose slow path runs the whole op |
| Native `sti` in perf mode left a pending interrupt to the next checkpoint | Three firmwares hung or went silent: an RTOS that raises a yield inside a critical section relies on it being taken at `sti` | After `sti` and icfg writes, check at once whether an interrupt is pending; a store or escape that makes one deliverable leaves translated code |
| Glued pairs whose head's flags are read later were translated without flags in perf mode | A difference in the perf-mode fuzz test (an add-with-carry pair) | Such heads set their flags exactly in translated code (`flags_now`). Exposed by C11. |
| An interrupt raised inside an interrupt handler was taken one block late when `rti` ended its block | Audio dropouts in one firmware, every 3.65 s | After `rti`, `sti` or an icfg pop with an interrupt deliverable, the entry is cut so the next checkpoint fires; plus a checkpoint before `cli`. Brick: 3 missed refills in 60 s, the same as fm1-core's JIT. |
| Core 1's worker could fall 131,072 cycles behind the much faster core 0 | One dual-core firmware missed hundreds of audio refills | Core 1's lag on the engine is 16,384 cycles (`CORE1_LAG`) |

### N2. fm1-brick

The TrimUI Brick and Brick Pro port under KNULLI: SDL2 front end, the firmware picker with LOCAL
and HUB tabs, The Firmware Hub client, controls in layers with per-firmware layouts, LEDs, saves,
USB MIDI in, and the Brick as a USB MIDI and audio device. It runs on the engine by default;
`FM1_ENGINE=upstream` runs fm1-soc's `Machine::run` with fm1-core's JIT. See
[architecture.md](architecture.md), [controls.md](controls.md), [hub.md](hub.md).

- **PR candidate: no.** Brick-specific.

## Found in fm1-emu, not changed

- **fm1-core's JIT is not state-identical to its interpreter for flags.** The JIT drops flags
  nobody reads in the block, but an interrupt handler's push of psr then stores stale ones. `upcmp`
  (an `fm1-eng` tool that runs the JIT against the interpreter) showed one firmware's state differ
  after 27.8 M instructions, psr 4 against 0. The lab did not see an audible effect. This fork does
  not change it; it would be an issue report rather than a PR.

## Default behaviour that differs for fm1-emu's own front ends

Because the core changes live in `fm1-core` and `fm1-soc`, fm1-emu's desktop, web and plugin
front ends built from this fork behave differently from 0.6.0 by default:

- the HLE pieces (S1), the wait rounds (S2) and the spin hold (S3) are on: not exact;
- `FM1_LOOP_BUDGET` is on: events can come up to one forward path late in compiled code;
- `FM1_JIT_PIN` pins r0–r7, `FM1_JIT_SPLIT` is on for Linux and Android, core 1's idle-probe
  rearms are 64.

Set `FM1_HLE=0` and `FM1_LOOP_BUDGET=0` for the exact model. These front ends were not re-tested
in this fork.

## Not verified

- Most per-change numbers for C5 are not isolated in the lab's notes; only the split layout and
  the literal-pool change have their own numbers.
- The old-path numbers (I1, C1–C4, C7, C12, S1–S4, S6) were measured before the firmware-specific
  code was removed. They were not re-measured on this fork.
- The M2d gains in S7 mix core-side layouts with the engine's translation; they cannot be credited
  to the core alone.

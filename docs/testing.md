# Testing

fm1-core's interpreter is the reference. The engine is correct when it does what the interpreter
does: exactly in precise mode, and by function (screens, notes, controls, saves) in perf mode,
which the port uses.

**You need your own firmware.** Every test runs real firmware packages. None ship with this
repository. Put your `.fwsc` files in a directory and point `FM1_CORPUS` at it, or pass the
packages on the command line.

## The tools

All of these are binaries of `crates/fm1-eng` (`cargo build --release` there; see
[building.md](building.md)). They run on AArch64 macOS and Linux.

| Tool | Command | What it compares |
|---|---|---|
| Unit tests | `cargo test --release` | Encoder forms, context offsets, the XIP window refresh. With `FM1_CORPUS` set, also a 300 guest ms lockstep of every package there (`tests/lockstep_short.rs`). |
| L0 op fuzz | `l0fuzz [trials] [sequences] [package ...]` | Every encoding found by a linear decode of the packages' images, placed alone in RAM and run from random register, flag and memory states; then random sequences of 2–6 non-jumping encodings, so that glued pairs, swaps and careful pairs form. The engine (precise mode) against the interpreter: return value, registers, sp, rets, pc, flags, construct state, the clock, all of RAM. `FM1_L0_PERF=1` runs the engine in perf mode (flags and clock then not compared). |
| L1 lockstep | `lockstep <package> <guest ms> [chunk] [ram every] [perf]` | fm1-soc's `Machine` interpreted against the same machine with core 0 on the engine in precise mode, same package, played notes. Both cores' full state and the clock after every chunk (default 10,000 instructions), RAM, SRAM2 and the overlay byte for byte every `ram every` chunks. A divergence is re-run and bisected to the first differing instruction. |
| L1 over a corpus | `tools/l1-corpus.sh <dir> [guest ms]` | `lockstep` for every package in the directory, one log each in `logs/`; the last line says SAME or DIVERGED. |
| Encoder | `tools/asmcheck.sh` | Every instruction form the encoder emits against llvm-mc (`LLVM_MC` names it). |
| Scripted run | `hlerun FIRMWARE SCRIPT OUTDIR TOTAL_MS SNAPS` | One run with an input script: audio, LCD snapshots, the flash image and a state file (missed refills: replayed, dropped). Run it with different switches, or compare with fm1-soc's `hle-runner` example (the same without the engine), by function. |

Diagnosis tools, for when perf and precise mode disagree:

| Tool | Use |
|---|---|
| `perfdiff <package> <max insns> [chunk]` | Perf mode against precise mode; the first state or RAM difference with interrupt levels and recent pcs. Interrupt timing differs by design, so a difference is a bug only if no interrupt was taken differently before it. |
| `slicediff <package> <max insns> <chunk a> <chunk b> [perf\|precise]` | The same mode in two slicings; RAM words that differ as they first appear. |
| `watchw <package> <perf\|precise> <max insns> <chunk> <addr,...>` | Every change of a watched RAM word, with both cores' pcs. |
| `divtrace <package> <chunk> <k>` | Both machines to chunk k−1, then chunk k traced on the engine and single-stepped on the interpreter. |
| `upcmp <package> <guest ms> <chunk>` | fm1-core's JIT against fm1-core's interpreter. Shows what "state-identical" can mean for flags. |
| `bench <package> <warm ms> <measured ms> [perf\|precise\|upstream]` | Density: host time, host instructions per guest instruction, a breakdown by micro-op class. |

Soak switches for `lockstep`: `ENG_FLUSH_EVERY=n` empties the code arena every n chunks, so that
every block is translated, linked and faulted again (W^X, icache maintenance and the fault handler
over and over). `ENG_WALL_S=s` stops after s host seconds.

fm1-soc's examples (`cargo run --release -p fm1-soc --example <name> -- ...` in the main
workspace) measure the old path: `corpus-prof` (cost per guest second), `brick-save-test` (a speed
test with a save), `d5-clock`, `d5-listen`, `d6-trace`, `divergence-trace` (the first step where
two builds part), `hle-runner`, `host-harness-warm` (warm lists) and `static-reach`. Each one's
header comment gives its arguments and switches.

## Results from the lab

These were measured in the lab repository on the lab's build of the same code, with the lab's
own eleven-firmware corpus (December 2026). The cleanup before publishing removed
firmware-specific code only; engine output on the Mac was identical before and after it.

| Check | Result |
|---|---|
| L1 lockstep, precise mode, 60 guest s each, three firmwares (M0/M1) | identical, flags included |
| L1 lockstep, precise mode, 20 guest s, all eleven (M2 to M2d) | identical |
| L0 fuzz against the plain interpreter (M2d) | 423,340 runs, 0 differences |
| L0 fuzz against the core with the HLE changes (M2d) | 424,020 runs, 3 differences, all in the "returns due" flag after stack-pointer-move sequences; the same 3 with every M2d switch off |
| Fault-handler soak on a Brick (M1) | 5 × 12 min with the arena flushed every 10 M guest instructions: 2,940 flushes, 247,040 faults handled, every segment identical |
| Perf mode by function, all eleven (M2c, M2d) | Screens, notes, input and flash equal to the interpreter's, or within the spread the interpreter itself shows at 241 instead of 240 MHz. 300 s soaks with core 1 threaded: missed refills equal to the interpreter's for the three firmwares that miss any. |

The function check in the lab was a script that compared LCD frames at fixed moments, note onsets
(within 5 ms) and their level (within 0.5 dB at the 90th percentile), the LCD after each input step,
the flash image at the end, and missed refills. It is not part of this repository. `hlerun` and
fm1-soc's `hle-runner` produce the same outputs, so the comparison can be rebuilt on top of them.

## What is and is not proven

- **Precise mode** is state-identical to fm1-core's interpreter on the tested firmwares and run
  lengths. That covers the translator's instruction semantics, the memory paths, the fault handler
  and self-modifying code handling.
- **Perf mode** is not state-identical, by design: interrupts are taken a few instructions later
  (at the next checkpoint) and flags that nobody reads are not computed. It is checked by function
  only. A firmware whose behaviour depends on interrupt timing at the instruction level could
  behave differently. Several such timing bugs were found and fixed this way
  ([changes-from-upstream.md](changes-from-upstream.md)).
- **The HLE pieces** change timing on purpose. Lockstep with them on (`FM1_HLE=1`, as the Brick
  port runs) was identical for 7 of the 11 firmwares; the other four differ in core 1 or interrupt timing, which was not
  isolated. Without them (the default) lockstep is identical for all eleven.
- **Core 1 threaded** is non-deterministic, as threads are. It is checked by function and by soaks.
- **Only eleven firmwares** were tested. Any other firmware is untested.
- **Speed** is measured on the Brick with the real port, 60 s of played notes, counted from 20 s
  after the firmware was chosen. "Missed" counts audio halves the firmware did not write in time:
  played again unchanged (`replayed`) or cleared between two sounding ones (`dropped`), from
  `fm1-soc/src/refill.rs`.

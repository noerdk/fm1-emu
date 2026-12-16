# History

A short timeline of how the fork came about. It was worked out in a separate lab repository first;
this fork holds the result as five commits on fm1-emu 0.6.0. Speeds are × real time on a TrimUI
Brick unless marked otherwise. "Played notes" means a scripted note every 250 ms.

| Date (2026) | Step | Result |
|---|---|---|
| Dec 8–9 | fm1-emu's ARM64 JIT built as a static benchmark for the Brick, and a first KNULLI port | SHRUB at 0.117× with fm1-emu's dual-core JIT (an older fm1-emu commit) |
| Dec 10–11 | Core 1 on a worker thread, the emulator on its own thread in the port, CPU cap raised to 1.8 GHz | First port test: SHRUB 0.52–0.96×, Baud Girl 0.30–0.52× |
| Dec 11–13 | A series of patches to fm1-emu's JIT and run loop: event paths, hot/cold code layout, compiled `rep` loops, 5× faster first-run decoding, preboot behind the picker, warm lists, core 1's stretches, the first HLE pieces | SHRUB about 1.0× and Baud Girl 0.99× in the port, but only with firmware-specific shortcuts. Seven other firmwares stayed at 0.35–0.66×, limited by core 0. |
| Dec 13 | Engine M0 (Mac): translator, pinned registers, fault-and-patch I/O, precise and perf modes | 2.77–4.23 host instructions per guest instruction on three firmwares. Precise mode state-identical to the interpreter over 60 guest s. |
| Dec 13 | M1: the Linux half (memfd, `mprotect` W^X, signal handlers), one firmware on the Brick | Hortator 1.000× (fm1-emu's JIT 0.67×). 4.63 host cycles per guest instruction against 11.31. One-hour fault-handler soak on the Brick: identical. |
| Dec 13 | M2: all eleven test firmwares on the engine, core 1 on fm1-soc's worker, no per-firmware switches | Faster than the old path for 7 of 11 |
| Dec 13 | M2b: core 1 on its own engine | SHRUB v1.92, new SHRUB, Hortator, Felucca and SLOOP at 1.000× at 240 MHz |
| Dec 13 | M2c: an interrupt raised in an interrupt handler was taken a block late; fixed. Speed work. | Baud Girl 0.991× with the old path's 3 missed refills. DX747 0.60 → 1.00× |
| Dec 13–14 | M2d: more I/O inside translated code, more native instructions, flash past the image mapped; a sample-based missed-audio check | X0X 0.78 → 1.00×, OberVave 0.93 → 1.00×, Melodee 0.76 → 0.87×. Stock's high miss count turned out to be the old counter. |
| Dec 14 | New controls and the graphical picker | No measurable cost to audio |
| Dec 16 | Hub-styled picker with the makers' pictures, LEDs on the Brick Pro | SHRUB 1.00×, 0 missed; Baud Girl 0.99–1.00×, 3 missed in 60 s |
| Dec 16 | The Brick as a USB MIDI and audio device for a computer | Tested with a Mac; the Brick stays at 1.00×, 0 missed |
| Dec 17 | This fork: the lab's changes rebased as five commits on fm1-emu 0.6.0, every firmware-specific shortcut removed | Engine output on the Mac identical before and after the cleanup. Brick re-check pending. |

The firmware-specific shortcuts from the old path (a lower guest clock for one firmware, a slower
key scan for another, wait-loop skips aimed at single firmwares) are not in this fork. See
[changes-from-upstream.md](changes-from-upstream.md#removed-before-publishing).

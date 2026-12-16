# The fm1-eng engine

`crates/fm1-eng` translates FM-1 guest code to AArch64 and runs it. It is written for readers who
know how dynamic translators work; this page explains the choices, not the basics. The engine runs
on AArch64 hosts only: macOS (development) and Linux with glibc (the Brick). It is a workspace of
its own, outside the main one.

The engine does not replace fm1-emu's device model or decoder. It takes from this repository's
`fm1-core` the fetch, decode and micro-ops (`Fast`, glued pairs, swaps, if-blocks, `rep`) and the
block boundaries (`Cpu::block_at`). It takes from `fm1-soc` the whole SoC (`Soc`, `Machine`,
core 1's worker in `par`). It writes all host code itself. fm1-core's interpreter is both the
fallback for rare instructions and the reference in the tests ([testing.md](testing.md)).

## Source map

| File | Role |
|---|---|
| `asm.rs` | AArch64 encoder written for the engine. `asmcheck` plus `tools/asmcheck.sh` compare every form with llvm-mc. |
| `code.rs` | Code arena (256 MB, bump-allocated, emptied as a whole). W^X: `MAP_JIT` with per-thread write protection on macOS, `mprotect` on Linux. Icache maintenance. |
| `mem.rs` | The 4 GiB guest mapping and the code-word flags. |
| `sys.rs` | Signal handlers, the faulting pc in a ucontext, W^X switching, icache flushes, thread counters. |
| `ctx.rs` | The context block translated code works on, the host register plan, exit reasons. |
| `trans.rs` | The translator: one fm1-core block to host code. |
| `engine.rs` | Dispatcher (`Engine::run_fast`), stubs and trampolines, helpers, linking, invalidation, fault handler, the `Host` trait over core 0's `Soc` and core 1's bus. |
| `run.rs` | `Machine::run` re-expressed with core 0 on the engine (`Attached`, `EngMachine`), core 1 threading, core 1's lag. Derived from fm1-soc's `machine.rs`. |
| `harness.rs`, `prof.rs`, `bin/*` | Test machines, SIGPROF sampling, and the test and diagnosis tools. |

## Registers

All 16 guest registers, the guest stack pointer and `rets` stay in host registers for the whole
run, across blocks and across calls into Rust.

| Host | Holds |
|---|---|
| x19–x28 (callee-saved) | guest r0–r9 |
| x9–x14 | guest r10–r15 |
| x15 | guest `rets` |
| x29 | guest sp (translated code keeps no frame pointer) |
| x7 | context pointer |
| x6 | guest memory base G |
| x5 | cycle budget |
| x8 | code-word flag base F |
| x0–x4, x16, x17 | scratch; only x4, x16 and x17 live across a memory site |

A call into Rust saves the caller-saved pinned registers with a few `stp`/`ldp` pairs. Rare
instructions that need the full guest state go through a trampoline that spills everything.

fm1-emu's own ARM64 JIT keeps up to 11 guest registers in a pool that it loads and stores each time
a compiled unit is entered and left. Removing that traffic is a large part of the engine's density.

## Memory: one 4 GiB mapping

The engine reserves 4 GiB of host address space, `PROT_NONE`. Guest address `a` is host `G + a`.

- **RAM, SRAM2 and the overlay RAM** are mapped read-write at their guest addresses and shared with
  the `Soc`, core 1 and translated code. They are one memory, not copies. On macOS the Soc's own
  bytes are remapped (`mach_vm_remap`). On Linux each RAM moves into a memfd mapped twice: at
  `G + base`, and at a host address that the Soc's `Ram` then uses. `release` swaps the original
  buffers back, with the current bytes, before the Soc can be dropped.
- **The XIP window** (the decrypted firmware image and, past it, the flash chip) is a read-only copy
  in whole pages. The Soc counts every change to the window
  (an erase, a program, a re-read through the flash controller) with a generation counter and a dirty range. The engine copies the changed pages again before
  translated code reads on. `FM1_ENG_XIPMAP=0` maps only the image.
- **Everything else** stays `PROT_NONE`.

A guest load or store is one host instruction (`ldr w, [x6, wA, uxtw]`), plus one `add` for an
offset. There is no range check. Halfword accesses round an odd address down, as the Soc does.

### Peripherals by fault and patch

A memory access always compiles as a plain load or store. When it hits a `PROT_NONE` page, the
SIGSEGV handler:

1. maps the host pc to the guest site through the block's side table;
2. rewrites the faulting instruction into a branch to that site's slow path;
3. resumes, and the slow path performs the access through the Soc.

Every site's slow path is generated with its block, so the handler never allocates. A site sees a
fault at most once per translation. An op with work after its access (post-increment,
read-modify-write, pops, table branches, pairs, pushes) is one site whose slow path runs the
whole op through fm1-core's `exec_fast`. So a stop or a code write is only ever seen at the end of
an op.

### Self-modifying code

fm1-core keeps one flag byte per RAM word that says "a translated block covers this word". The
engine maps those flags at `F + (a >> 2)`, so every store checks its word in three instructions
(`lsr`, `ldrb`, `cbnz`). A hit counts the write the way the RAM does, drops the translations whose
bytes changed and leaves after the op. Writes by anyone else (core 1, DMA, the interpreter) show up
as a changed write counter at the next dispatcher entry or helper return, and RAM translations are
checked against memory then.

## Two modes, one translator

| | Precise | Perf |
|---|---|---|
| Used by | tests (`lockstep`, `l0fuzz`, `tests/lockstep_short.rs`) | the Brick port |
| Timing | fm1-core's `run_fast` contract to the instruction: one tick an instruction, stop before the instruction whose tick is due | each block subtracts its length from the budget; a checkpoint only at loop edges, calls, returns and computed jumps |
| Interrupts | taken between calls by fm1-soc's `run_blocks` logic, at the same points as the interpreter | taken inside translated code through a shared event stub, at the next checkpoint |
| Flags | exact: before each flag-setting op a helper runs fm1-core's `exec_fast` on a copy of the registers | made only where something reads them |
| Result | state-identical to fm1-core's interpreter | same function (screens, notes, saves), slightly different interrupt timing |

Precise mode is about as slow as the interpreter. Its job is to turn translator bugs into
deterministic differences that `lockstep` can bisect to one instruction.

### Flags in perf mode

fm1-core already computes flags lazily inside a block (`exact_flags`, `flags_read_later`). The
engine keeps that rule across blocks: a flag producer whose flags are read later stays on the
careful path (below), and every other producer is translated without flags. Glued flag-live pair
heads are the exception: their flags are set exactly in translated code (`adds`/`subs` and `mrs`,
logic N and Z, add-with-carry through `msr` and `adcs`/`sbcs`). An early build left those stale;
see [changes-from-upstream.md](changes-from-upstream.md#bugs-found-in-the-engine).

## Blocks, linking and the dispatcher

- **The unit of translation is fm1-core's block** (`Cpu::block_at`). Block boundaries are the same
  as the interpreter's. There are no superblocks.
- **The prefix of a block** up to the first op that needs fm1-core's careful path is translated.
  Careful ops are: pair heads that do not glue, flag producers whose flags are read later,
  if-blocks whose then-part is not straight-line, swaps with a jumping tail or an escaping head.
  The dispatcher runs such an op through fm1-core's `run_fast` with a budget of one (two for a
  glued head), with `hold_irq` set where a call stops between a glued pair.
- **Escapes.** A plain op with no native form runs fm1-core's `exec_fast` for one instruction
  through a full-spill trampoline. Escapes are counted (`ENG_INTERP_HIST`, `ENG_ESC_PC`) so they can
  be made native when they matter.
- **Direct branches and calls** are patched into `b`, `b.cond` or `bl` to the target's translation
  once it exists. Until then they go through a stub that translates and patches.
- **Returns** use a return-address stack on the host stack: a call pushes the guest return pc and
  the host return address, a return pops, compares and branches (four instructions). A sentinel
  entry is the floor. The host stack is reset at every exit to Rust.
- **Computed jumps** use a direct-mapped lookup table of 65,536 entries (guest pc, host address),
  about seven instructions. A miss goes back to the dispatcher.
- **`rep` bodies** are translated whole, including bodies in RAM. The body counts its lap down in
  translated code and loops back, and leaves when the budget reaches zero. `FM1_ENG_REP=0` runs
  `rep` through the interpreter.
- **PC limits** (the SoC's code windows) are checked at the dispatcher's block lookups, as fm1-core
  checks them at its own. Translations are made for the limits in force.
- **Dispatcher maps** use an FxHash-style hash, not SipHash, which showed up in profiles.

Native from the start or added later: if-blocks without an else part, if-else blocks whose
then-part is straight-line, swapped pairs, the FPU ops with the FM-1's NaN rules (multiply-add
unfused), float compares, table branches, `cli`, `sti`, `rti`, special-register push and pop,
interrupt-config (icfg) reads and writes, block moves (non-zero mask, base not loaded), `fmin` and
`fmax`, and several of fm1-core's DSP routes (shifts, rotates, multiply-accumulate, saturating add
and subtract, min/max, a shifted-and-saturated pair).

## Interrupts and checkpoints (perf mode)

There is no run loop on the hot path.

1. A checkpoint finds the budget spent (or the worker's request flag set, see below) and branches
   to the shared event stub.
2. The stub saves the caller-saved guest registers and the checkpoint's guest pc, then calls into
   Rust. Rust does what `run_blocks` does between two calls: the next tick, the devices, interrupt
   entry with fm1-core's rules (nesting, user/supervisor stack, levels). It sets a new budget.
3. The stub continues at the returned pc through the return stack or the lookup table, or leaves to
   the dispatcher when the outer loop must act (the call's budget is spent, core 1 released, a lock
   to hand over, a reset).

Rules that keep interrupts where the chip takes them:

- After `sti`, and after an icfg write, a checkpoint is taken when the budget is spent or an
  interrupt is pending (`Ctx::pend`, kept by every helper).
- After `rti`, `sti` or an icfg pop, if an interrupt is deliverable, the entry is cut to the
  instructions already run, so the very next checkpoint fires. Without this, an interrupt raised
  inside an interrupt handler waited a whole block when `rti` ended its block.
- A checkpoint before `cli`, so an interrupt that came due after `sti` is not held through the next
  critical section.
- A store or escape that makes an interrupt deliverable leaves translated code after its op.
- Checkpoints sit only at block starts and edges, never between a glued pair, so fm1-core's
  `hold_irq` rule holds by construction.

`ENG_PF=<bits>` makes individual perf-mode pieces behave as in precise mode. It is a diagnosis
switch; see [configuration.md](configuration.md#the-engine-fm1-eng).

## Inline device handling

Most device registers go through the fault-and-patch path to the Soc. A few hot ones are handled
inside translated code, using layout functions the core exports for this (`jit_*` in `fm1-soc`),
and only call out when the device must react:

| Register | In translated code | Off switch |
|---|---|---|
| TIMER4 count | computed from the core clock, also inside interrupt handlers | `FM1_HLE_TIMER=0` (core) |
| GPIO port A and H stores | written in place unless they change bits the SoC watches (the key matrix's shift registers) | `FM1_JIT_GPIO=0` |
| P33 CON | read as not busy, written in place where the SoC need not react | `FM1_JIT_P33=0` |
| SARADC CON and RES | conversions, acks with the interrupt off, result reads | `FM1_JIT_ADC=0` |
| Plain SFR ranges | read straight from the SoC's register array | `FM1_JIT_SFR=0` |
| USB CON1 | read in place while no cable is attached | `FM1_JIT_SFR=0` |

Read-modify-write on those registers uses the same inline stores. `ENG_INLINE_IO=0` turns the
engine's inline I/O off as a whole.

## Core 1

The FM-1 has two cores. Core 1 runs on its own host thread, on fm1-soc's worker (`par`), as a second
`Engine` over core 0's guest mapping (`Engine::new_core1`, `run_core1`). Its helpers go through the
same `Host` trait as core 0's, over the worker's bus instead of the `Soc`: device accesses become
requests that core 0's thread serves.

- Core 1 may fall at most 16,384 guest cycles behind core 0 (`run::CORE1_LAG`, about 68 µs at
  240 MHz). Larger lags made one dual-core firmware miss audio refills.
- Perf-mode checkpoints poll the worker's request flag (three instructions, only once the machine
  has a worker), so a request from core 1 is served at core 0's next checkpoint instead of at the
  end of its slice.
- The worker spins for 300 µs between jobs, then parks (`FM1_CORE1_SLEEP_US`).
- `FM1_ENG_CORE1=0` runs core 1 on fm1-core's interpreter on the worker instead.
- Whether core 1 runs threaded at all is decided as `Machine::run` decides it
  (`FM1_THREADED_CORE1`, the worker's probation and its "unprofitable" check).

## What runs on the interpreter

- Careful ops and escapes, one instruction at a time (above).
- Whole runs in configurations the engine does not translate: fm1-core's cost model, a stop pc,
  fm1-soc's XIP cache model, strict alignment, or core 0 with fm1-core's JIT on. The dispatcher
  then calls fm1-core's `run_fast` unchanged. The port uses none of these.

## Limits

- AArch64 hosts only. The translator, the signal handling and the W^X code are written for macOS
  and glibc Linux on AArch64.
- One engine serves one `Soc`. An attached machine must be detached before it is dropped.
- Perf mode is checked by function, not by state ([testing.md](testing.md)).
- The engine does not write or apply warm lists. They belong to fm1-core's JIT on the upstream path.
- fm1-soc's audio DSP blocks (hwdsp, hweq, hwsrc) run on the Soc as before. None of the tested
  firmwares used them in steady state.
- The lab measured on the Brick: one of the eleven tested firmwares did not reach real time
  (0.867×), and one reached it at 97–98 % of the emulator thread's time
  ([README](../README.md#status)).
- The design notes also planned superblocks, a translation cache on disk and a lock-free audio
  path. None of those were built.

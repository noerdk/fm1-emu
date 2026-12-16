# fm1-eng

A translating execution engine for FM-1 firmwares: guest code to AArch64, on fm1-soc's model of
the FM-1. It runs core 0, and core 1 on its worker thread, with all guest registers pinned in host
registers, guest memory as one 4 GiB mapping, and device accesses found by fault and patched once.
Precise mode matches fm1-core's interpreter instruction for instruction (tests); perf mode is what
the Brick port uses.

AArch64 hosts only (macOS and glibc Linux). A workspace of its own, outside the main one; it uses
this repository's `fm1-core` and `fm1-soc` by path.

```sh
cargo build --release
cargo test --release      # FM1_CORPUS=<dir of .fwsc packages> adds a short lockstep per package
```

Tools in `src/bin/`: `lockstep`, `l0fuzz`, `hlerun`, `bench`, `perfdiff`, `slicediff`, `watchw`,
`divtrace`, `upcmp`, `asmcheck`; scripts in `tools/`. They all need your own firmware packages;
none ship with the repository.

- Design: [docs/engine.md](../../docs/engine.md)
- Tests and tools: [docs/testing.md](../../docs/testing.md)
- Building, including for the Brick: [docs/building.md](../../docs/building.md)
- Switches: [docs/configuration.md](../../docs/configuration.md#the-engine-fm1-eng)

MIT, © 2026 Allan Noer ([LICENSE-FORK](../../LICENSE-FORK)). Built on fm1-emu by Joakim Eriksson
(MIT, [LICENSE](../../LICENSE)); `run.rs` is derived from fm1-soc's `machine.rs`.

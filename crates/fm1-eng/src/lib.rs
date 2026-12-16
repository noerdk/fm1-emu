//! fm1-eng: a translating execution engine for FM-1 firmwares (ENGINE-DESIGN.md, milestone M0).
//! AArch64 hosts (macOS for M0). Upstream fm1-emu (MIT, (c) 2026 Joakim Eriksson) is the front end
//! (decoder, micro-ops), the device model (its Soc) and the oracle.
pub mod asm;
pub mod code;
pub mod ctx;
pub mod engine;
pub mod harness;
pub mod mem;
pub mod prof;
pub mod run;
pub mod sys;
pub mod trans;

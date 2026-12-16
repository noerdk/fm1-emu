//! The context translated code works on (pinned in x7), the host register plan, and the exit
//! reasons. Offsets are fixed by `#[repr(C)]` and used as immediates by the translator.

use crate::asm::R;

/// Guest r0..r15 → host registers (ENGINE-DESIGN.md 3.2): r0–r9 in callee-saved x19–x28 (they
/// survive calls into Rust), r10–r15 in x9–x14.
pub const GR: [R; 16] = [19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 9, 10, 11, 12, 13, 14];
pub const RETS: R = 15;
pub const GSP: R = 29;
pub const CTX: R = 7;
pub const MEM: R = 6;
pub const BUD: R = 5;
/// code-word flags base F (flag of guest word a at F + (a >> 2)); not in the design's table,
/// which leaves x8 unassigned
pub const FLG: R = 8;
/// scratch: live across a memory site only in these (the I/O trampoline keeps them)
pub const S0: R = 16;
pub const S1: R = 17;
pub const S2: R = 4;

#[inline]
pub fn gr(g: u8) -> R {
    GR[(g & 15) as usize]
}

pub const R_LINK: u32 = 1;
pub const R_LOOKUP: u32 = 2;
pub const R_NOFIT: u32 = 3;
pub const R_INTERP: u32 = 4;
pub const R_STOP: u32 = 5;
pub const R_CHECK: u32 = 6;
pub const R_EVENT_EXIT: u32 = 7;
/// (or'ed into a reason) it left between a glued pair's two instructions
pub const MID_GLUE: u32 = 0x100;
/// (or'ed) it left inside an if-else block's then-part: x2 = the construct (`Engine::preds`)
pub const PRED: u32 = 0x200;
/// (or'ed) it left right where an if-else block ended (an interrupt pending stops the call)
pub const ENDC: u32 = 0x400;
/// (or'ed, M2c) a rep body counted its loop down to 0 in line (`Glob::rep_loop`): the loop is over
pub const REP_DONE: u32 = 0x800;

#[repr(C)]
pub struct Ctx {
    pub regs: [u32; 16], // 0
    pub rets: u32,       // 64
    pub sp: u32,         // 68
    pub pc: u32,         // 72
    pub reason: u32,     // 76
    pub budget: i64,     // 80   x5 spill
    pub host_sp: u64,    // 88
    pub slot: u64,       // 96   exit: the slot to link (host address)
    pub flags: u32,      // 104
    pub hold: u32,       // 108
    pub r: i64,          // 112  instructions this entry may run (R)
    pub base: u64,       // 120  cycles of this entry's first instruction
    pub brem: u64,       // 128  budget left at entry
    pub eng: u64,        // 136  *mut Engine
    pub tab: u64,        // 144  lookup table
    pub g: u64,          // 152
    pub f: u64,          // 160
    pub fns: [u64; 8],   // 168..232 helper function pointers (by trampoline)
    pub cpu: u64,        // 232
    pub soc: u64,        // 240
    pub smc: u32,        // 248  a store hit a code word in this entry
    pub stop_extra: u32, // 252
    /// counting mode: host instructions spent in Rust helpers, and calls
    pub out_insns: u64,  // 256
    pub out_calls: u64,  // 264
    /// instructions the call had run before this entry (the event stub moves it on)
    pub n0: u64,         // 272
    /// the call's budget
    pub btot: u64,       // 280
    /// events handled in translated code
    pub events: u64,     // 288
    /// (M2) an interrupt is pending (`Periph::any_pending`) as Rust last left the Soc: native
    /// `sti` looks here (perf mode)
    pub pend: u64,       // 296
    /// (M2) the address of core 1's worker's request flag (a byte; 0: no worker): perf-mode
    /// checkpoints look at it when the engine translated with `Glob::poll`
    pub req: u64,        // 304
    /// (M2b, core 1's engine) the pc of the job's probe for a polling loop (`par::ParBus::probe`;
    /// u32::MAX: none): checkpoints whose target is it call the event stub
    pub probe_pc: u64,   // 312
}

pub const O_REGS: u32 = 0;
pub const O_RETS: u32 = 64;
pub const O_PC: u32 = 72;
pub const O_REASON: u32 = 76;
pub const O_BUDGET: u32 = 80;
pub const O_HOST_SP: u32 = 88;
pub const O_SLOT: u32 = 96;
pub const O_TAB: u32 = 144;
pub const O_G: u32 = 152;
pub const O_F: u32 = 160;
pub const O_FNS: u32 = 168;
pub const O_PEND: u32 = 296;
pub const O_REQ: u32 = 304;
pub const O_PROBE: u32 = 312;

impl Default for Ctx {
    fn default() -> Self {
        // SAFETY: all fields are integers
        unsafe { std::mem::zeroed() }
    }
}

/// A lookup-table entry: guest pc, host address (computed jumps, returns that miss the stack).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Entry {
    pub pc: u64,
    pub host: u64,
}
pub const TAB_BITS: u32 = 16;

/// What a Rust helper returns to the trampoline: x0, x1.
#[repr(C)]
pub struct Ret2 {
    pub v: u64,
    pub flag: u64,
}

#[test]
fn offsets() {
    let c = Ctx::default();
    let b = &c as *const _ as usize;
    assert_eq!(&c.rets as *const _ as usize - b, O_RETS as usize);
    assert_eq!(&c.budget as *const _ as usize - b, O_BUDGET as usize);
    assert_eq!(&c.slot as *const _ as usize - b, O_SLOT as usize);
    assert_eq!(&c.tab as *const _ as usize - b, O_TAB as usize);
    assert_eq!(&c.fns as *const _ as usize - b, O_FNS as usize);
    assert_eq!(&c.out_calls as *const _ as usize - b, 264);
    assert_eq!(&c.pend as *const _ as usize - b, O_PEND as usize);
    assert_eq!(&c.probe_pc as *const _ as usize - b, O_PROBE as usize);
}

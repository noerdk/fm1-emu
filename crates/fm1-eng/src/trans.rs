//! The translator: one upstream block (`Cpu::block_at`'s micro-ops) to AArch64 code
//! (ENGINE-DESIGN.md 3.2). The block's prefix up to the first op that needs upstream's careful
//! path (a pair head not glued, a predicated block, a swapped pair, a flag producer whose flags
//! are read later) is translated; the dispatcher runs that op through upstream's interpreter.
//!
//! Layout: entry (budget), the ops, the terminator, then the block's out-of-line stubs (memory
//! slow paths, exits, link stubs).
//!
//! Register use on the main path: guest registers pinned (ctx.rs); x16/x17/x4 the only scratch
//! live across a memory site (the I/O trampoline keeps them); x0–x3 temporaries between sites.

use crate::asm::{Asm, C, R, SP, ZR};
use crate::ctx::*;
use fm1_core::engine_api::{BOp, Base, Cond, Fast, Op, RmwOp};

/// Global stub positions (arena instruction indices).
#[derive(Clone, Copy, Default, Debug)]
pub struct Glob {
    pub exit: usize,
    pub io: usize,
    pub esc: usize,
    pub flags: usize,
    pub smc: usize,
    pub pend: usize,
    pub event: usize,
    /// the interrupt-window helper (after native sreg push/pop and rti)
    pub win: usize,
    /// offset of `Cpu::ie` in the Cpu struct (cli stores it)
    pub ie_off: u32,
    /// offsets of the Cpu fields native `rti` and sreg push/pop use
    pub cpu: CpuOff,
    /// the light read-modify-write helper (an I/O `MemA4` / `Rmw`)
    pub rmw: usize,
    /// peripheral words translated code may access itself (the bus says which: `InlineIo`)
    pub inl: Option<&'static InlineIo>,
    /// (M2, perf mode) checkpoints also look at core 1's worker's request flag (`Ctx::req`), so
    /// that its requests are served within an acyclic path, not at the slice's end
    pub poll: bool,    /// (M2b, core 1's engine) checkpoints also compare their target with the probe's pc
    /// (`Ctx::probe_pc`): a polling loop is found back at its head
    pub probe: bool,
    /// (M2b) a rep loop's body (`Engine::rep_way`): the ops end at the loop's end, where the code
    /// leaves (R_INTERP) for the dispatcher's count-down instead of linking on
    pub rep_exit: bool,
    /// (M2c, perf mode) with `rep_exit`, a body that starts at the loop's start and counts down
    /// in this guest register (16: in `Cpu::rep_count`): the code counts the laps itself, back to its start until the
    /// count is 0 (then it leaves with REP_DONE), leaving at the start when the budget is spent
    pub rep_loop: Option<u8>,
}

/// Peripheral words the bus lets compiled code access itself, by register, never by firmware
/// (the hle1 core's `Bus::jit_mmio`, `jit_mmio_ptr`, `jit_t4`; upstream's bus offers none). All
/// offsets are from the Soc (`Ctx::soc`).
#[derive(Debug, Default)]
pub struct InlineIo {
    /// plain words read through a pointer the bus keeps: (address, offset of the pointer)
    pub ptr: Vec<(u32, u32)>,
    /// words read in place: (address, offset, bits a read clears)
    pub ld: Vec<(u32, u32, u32)>,
    /// words written in place: (address, offset)
    pub st: Vec<(u32, u32)>,
    pub t4: Option<T4>,
    /// (M2d) stores to GPIO port A's output word made in code where they change nothing timed
    pub gpio: Option<GpioA>,
    /// (M2d) P33's CON written in code, but for a register write
    pub p33: Option<P33Port>,
    /// (M2d) the FM-1's SARADC: CON and RES read, CON written in code where nothing timed changes
    pub adc: Option<AdcPort>,
    /// (M2d) word ranges read plainly through a pointer the bus keeps: (offset of the pointer,
    /// [(lo, hi, a word that is not, 0 for none)])
    pub plain: Option<(u32, Vec<(u32, u32, u32)>)>,
    /// (M2d) USB CON1 read without a cable: (offset of the Usb, of its cable flag, of CON1)
    pub usb: Option<(u32, u32, u32)>,
}
pub const USB_CON1: u32 = 0x11804;

/// (M2d) The SARADC (the hle1 core's `JitAdc`: `fast`, `periph` from the Soc, the rest from the
/// Periph).
#[derive(Clone, Copy, Debug)]
pub struct AdcPort {
    pub fast: u32,
    pub periph: u32,
    pub con: u32,
    pub value: u32,
    pub done: u32,
    pub irq: u32,
    pub sample: u32,
}
pub const ADC_CON: u32 = 0x13100;
pub const ADC_RES: u32 = 0x13104;

/// (M2d) GPIO port A's output word, 0x50000 (the hle1 core's `JitGpioA`; offsets from the Soc
/// for `fast`, `periph`, `sfr_ptr`, from the Periph for `pa_out`, `sr_shift`).
#[derive(Clone, Copy, Debug)]
pub struct GpioA {
    pub fast: u32,
    pub periph: u32,
    pub pa_out: u32,
    pub sr_shift: u32,
    pub sfr_ptr: u32,
    pub ph_out: u32,
}
pub const GPIO_A: u32 = 0x50000;
/// (M2d) GPIO port H's output word (the FM-1's LED lines PH6, PH9)
pub const GPIO_H: u32 = 0x501c0;

/// (M2d) P33's port (the hle1 core's `JitP33`): `p33` from the Soc, the rest from the P33.
#[derive(Clone, Copy, Debug)]
pub struct P33Port {
    pub p33: u32,
    pub con: u32,
    pub dat: u32,
    pub step: u32,
    pub cmd: u32,
    pub addr: u32,
    pub regs: u32,
}
pub const P33_CON: u32 = 0x13e08;

/// TIMER4's count computed in code (the hle1 core's `JitT4`; offsets from the Periph, which is
/// at `block` in the Soc).
#[derive(Clone, Copy, Debug)]
pub struct T4 {
    pub addr: u32,
    pub block: u32,
    pub base: u32,
    pub last: u32,
    pub streak: u32,
    pub isr_last: u32,
    pub isr_streak: u32,
    pub watch: u32,
    pub isr_watch: u32,
    pub in_isr: u32,
    pub core1: u32,
    pub on: u32,
    pub hz: u32,
    pub rate: u64,
    /// a read this close after the last goes to the bus (a poll it watches)
    pub close: u64,
    /// (M2c) reads inside ISRs are plain where `isr_watch` is off (the core keeps no ISR books
    /// for them): computed in code
    pub isr_plain: bool,
}

/// The right-hand side of an I/O read-modify-write.
#[derive(Clone, Copy)]
enum RmwRhs {
    R(R),
    I(u32),
    /// 1 << (w`r` & 31)
    Bit(R),
}
/// `h_rmw`'s op codes (bits 0-3 of its info; bits 4-5 the width as 0 byte, 1 half, 2 word;
/// bits 8.. the block's instructions from this one on)
pub const RMW_MOV: u32 = 15;
pub fn rmw_code(op: Op) -> u32 {
    match op {
        Op::Add => 0,
        Op::Sub => 1,
        Op::RSub => 2,
        Op::And => 3,
        Op::AndNot => 4,
        Op::Or => 5,
        Op::Xor => 6,
        Op::Mul => 7,
        Op::Shl => 8,
        Op::Shr => 9,
        Op::Sar => 10,
    }
}
fn rmw_op(code: u32) -> Op {
    [Op::Add, Op::Sub, Op::RSub, Op::And, Op::AndNot, Op::Or, Op::Xor, Op::Mul, Op::Shl, Op::Shr, Op::Sar][code as usize]
}

/// Byte offsets in `Cpu` (worked out at run time from the struct, so either core's layout fits).
#[derive(Clone, Copy, Default, Debug)]
pub struct CpuOff {
    pub sreg: u32,
    pub ssp: u32,
    pub usp: u32,
    pub user: u32,
    pub user_irq: u32,
    pub nest_ok: u32,
    /// `irq_levels.len()` (a usize)
    pub levels_len: u32,
    /// (M2c) `rep_count`, a rep loop's laps left when no register counts them (a u32)
    pub rep_count: u32,
}

/// `h_window`'s kinds: after a sreg push or pop (`Bus::irq_window`), after `rti` (`Bus::service`).
pub const WIN_WINDOW: u32 = 0;
pub const WIN_RTI: u32 = 1;

/// The order of upstream's `SREG_LIST` (a `PushSregs` / `PopSregs` mask is over it).
const SR_SSP: u32 = 0;
const SR_USP: u32 = 1;
const SR_ICFG: u32 = 2;
const SR_PSR: u32 = 3;
const SR_RETS: u32 = 5;
const SR_RETI: u32 = 8;
const SR_SP: u32 = 9;
/// rets as an FM-1 keeps it (upstream's `RETS_MASK`)
const RETS_MASK: u32 = 0x07ff_fffe;
/// `Ctx::flags`
const O_FLAGS: u32 = 104;

/// An op run through upstream's `exec_fast` from translated code (escape, or a memory op's
/// slow path as a whole), or whose flags precise mode works out the same way.
#[derive(Clone, Copy, Debug)]
pub struct OpDesc {
    pub f: Fast,
    pub pc: u32,
    pub next: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Link {
    /// patchable `b` (block-relative index)
    pub slot: usize,
    pub target: u32,
    /// a `b.cond` / `cbz` that branches to the slot: patched straight to the target in range
    pub bcond: Option<usize>,
}

/// A memory site: [start, start + len) block-relative, and its slow stub.
#[derive(Clone, Copy, Debug)]
pub struct Site {
    pub start: usize,
    pub len: usize,
    pub stub: usize,
}

pub struct Out {
    pub words: Vec<u32>,
    pub sites: Vec<Site>,
    pub links: Vec<Link>,
    /// translated ops (= instructions: a glued pair is two ops)
    pub nops: u32,
    /// guest pc after the last translated op
    pub end_pc: u32,
    /// per op: (class, main-path host instructions)
    pub classes: Vec<(u8, u16)>,
    /// main-path instructions of the block's own (entry, terminator)
    pub overhead: u16,
    pub escapes: u32,
}

pub const CLASS_NAMES: [&str; 16] = [
    "alu", "mov/imm", "load", "store", "branch", "call", "return", "push/pop", "rmw", "escape", "post/pre-inc", "sp", "pair-mem",
    "ext/bits", "indirect", "other",
];
const CL_ALU: u8 = 0;
const CL_MOV: u8 = 1;
const CL_LD: u8 = 2;
const CL_ST: u8 = 3;
const CL_BR: u8 = 4;
const CL_CALL: u8 = 5;
const CL_RET: u8 = 6;
const CL_PUSH: u8 = 7;
const CL_RMW: u8 = 8;
const CL_ESC: u8 = 9;
const CL_INC: u8 = 10;
const CL_SP: u8 = 11;
const CL_PAIR: u8 = 12;
const CL_BITS: u8 = 13;
const CL_IND: u8 = 14;
const CL_OTHER: u8 = 15;

#[derive(Clone, Copy)]
enum Stub {
    Exit { pc: u32, reason: u32, adj: u32 },
    /// leave inside a then-part: the construct's index in x2
    ExitPred { pc: u32, reason: u32, adj: u32, pred: u32 },
    /// a swapped pair's tail stopped: run its head, then leave
    HeadExit { head: Fast, hpc: u32, hnext: u32, pc: u32, reason: u32, adj: u32 },
    ExitReg { r: R, reason: u32, adj: u32 },
    LinkTo { target: u32, slot: usize },
    /// one access: helper info, address register, value (store) / destination (load)
    Io { info: u32, addr: R, val: R, store: bool, back: usize, stop: usize },
    /// perf-mode checkpoint: the event stub, then on at the pc it gives (or leave)
    Event { target: Option<u32>, t: R, adj: u32 },
    /// an I/O read-modify-write through the light helper (`h_rmw`), or in place where the bus
    /// lets code read the word
    IoRmw { addr: R, rhs: RmwRhs, code: u32, w: u8, krem: u32, back: usize, stop: usize },
    /// a whole op through the escape helper; `jump`: its target to x4
    Whole { op: u32, krem: u32, back: usize, stop: usize, jump: bool },
    /// `win`: the op's bus side (`h_window`, its krem) before leaving (a native sreg push)
    Smc { addr: R, words: u32, exit: usize, win: Option<u32> },
    RetMiss { t: R },
    Lookup { t: R },
}

/// Can this op be translated natively? (Every other plain op goes through the escape.)
/// (M2 diagnosis) ENG_PF=<bits>: perf mode does piece i as precise mode does (0 flags, 1 sti,
/// 2 sreg-push windows)
pub fn dbg_sw(i: u32) -> bool {
    static V: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| std::env::var("ENG_PF").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
    *V >> i & 1 != 0
}

/// (M2c) `Raw` route 41 in its min / max form (fm1-core's `dsp_raw`, `Dsp::MinMax`): no flags.
pub fn dsp_minmax(raw: u32) -> bool {
    let b = (raw >> 8) & 0xff;
    let b1 = if matches!(b, 0xf0 | 0xf1 | 0xf4) { b ^ 0x10 } else { b };
    matches!(raw & 0xff, 0x34 | 0x35) && b1 == 0xe4 && (raw >> 17) & 7 == 0
}

pub fn native(f: &Fast) -> bool {
    match f {
        Fast::BrI { cond, .. } | Fast::BrR { cond, .. } => cond_c(*cond).is_some() || fcond_c(*cond).is_some(),
        Fast::DecBr { cond, .. } => cond_c(*cond).is_some(),
        Fast::Un { k, .. } => *k <= 4,
        // (M2d: fmin / fmax, 5 / 6, too; their flags as any op's, through the flags helper)
        Fast::FOp { op, .. } => *op != 4 && (*op <= 8 || *op & 0xf == 0xf),
        Fast::Raw { route, raw } => match route {
            22 => (raw >> 22) & 3 != 3,
            27 | 155 => true,
            21 => pair_native(*raw),
            // (M2c) the saturating add / subtract, and the DSP form min / max
            39 => true,
            41 => dsp_minmax(*raw),
            _ => false,
        },
        Fast::SetIe { .. } => true,
        // (a push of icfg needs the interrupt levels as a mask; sp in either list moves the stack
        // under the list itself: both rare, through the escape)
        Fast::PushSregs { mask } => *mask as u32 & (1 << SR_ICFG | 1 << SR_SP) == 0,
        Fast::PopSregs { mask } => *mask as u32 & (1 << SR_SP) == 0,
        Fast::Rti => true,
        // (M2d) icfg read (outside an interrupt: else the escape) and written in line
        Fast::IcfgRd { .. } | Fast::IcfgWr { .. } => !dbg_sw(13),
        // (M2d) ldm / stm with a register base, as a push or pop: one site, the whole op through
        // the escape where a word is not RAM. Not a load into its own base (a fault after that
        // word would rerun the op from the loaded base), nor an empty list.
        Fast::BlockMove { base, mask, store, .. } => *mask != 0 && (*store || *mask >> (*base & 15) & 1 == 0),
        // (M2b) addc / subc in line in perf mode (precise mode: the escape, `op`)
        Fast::AddC { .. } => true,
        // (the hle1 core's own micro-ops: through the escape, or careful)
        #[cfg(feature = "h1core")]
        Fast::PsrRd { .. } => true,
        #[cfg(feature = "h1core")]
        Fast::Idle | Fast::SpMove { .. } | Fast::TestSet { .. } | Fast::Rep { .. } | Fast::IfZ { .. } | Fast::HwLock { .. } => false,
        _ => true,
    }
}

/// (M2b) The register-pair ops (`Raw` route 21) translated in line: shifts and rotates of a pair
/// by an immediate or a register, and the 32x32→64 multiplies (plain, accumulate, subtract). The
/// saturating shift (op 1), the narrowing shifts (`de`/`df`) and the divide stay in the escape.
pub fn pair_native(raw: u32) -> bool {
    match raw & 0xff {
        0xd0 => (raw >> 26) & 3 != 1,
        0xd8 => (raw >> 16) & 3 != 1,
        0xf8 | 0xfc | 0xfe | 0xd4 | 0xdc => true,
        // (M2c) the pair shifted by an immediate and saturated into one register
        0xde => true,
        _ => false,
    }
}

/// A float condition after `fcmp` (NaN: ordered compares false, unordered true).
fn fcond_c(c: Cond) -> Option<C> {
    Some(match c {
        Cond::FEq => C::Eq,
        Cond::FUne => C::Ne,
        Cond::FLt => C::Mi,
        Cond::FUge => C::Pl,
        Cond::FLe => C::Ls,
        Cond::FUgt => C::Hi,
        Cond::FGe => C::Ge,
        Cond::FUlt => C::Lt,
        Cond::FGt => C::Gt,
        Cond::FUle => C::Le,
        _ => return None,
    })
}
/// `cond_of_fam` for the float families an if-block may test
fn fam_fcond(fam: u8, alt: bool) -> Option<C> {
    let c = match (fam, alt) {
        (8, false) => Cond::FEq,
        (8, true) => Cond::FUne,
        (9, false) => Cond::FUge,
        (9, true) => Cond::FLt,
        (12, false) => Cond::FUgt,
        (12, true) => Cond::FLe,
        (13, false) => Cond::FGe,
        (13, true) => Cond::FUlt,
        (14, false) => Cond::FGt,
        (14, true) => Cond::FUle,
        _ => return None,
    };
    fcond_c(c)
}

/// Does the block prefix stop before this op (upstream's careful path runs it)?
pub fn careful(op: &BOp, swaps: &[(Fast, Fast, u8)]) -> bool {
    match op.fast {
        // (exec_careful_op's fast path: translated code is never inside a construct, and its
        // budget check makes the second instruction's tick not due; a tail that jumps would
        // jump before its head ran)
        Fast::Swap { idx } => {
            let (head, tail, _) = swaps[idx as usize];
            tail.may_jump() || !native(&head)
        }
        // without an else part an if-block is a conditional jump over its then-part
        Fast::IfBlk { has_else: false, fam, alt, .. } => op.careful || (fam >= 8 && fam_fcond(fam, alt).is_none()),
        // (with an else part: only where `translate` was given its then-part)
        Fast::IfBlk { .. } => true,
        // upstream marks a sreg push or pop careful when the flags it sets (psr) are read later:
        // translated code keeps those flags exactly (the context's, which every reader sees)
        Fast::PushSregs { .. } | Fast::PopSregs { .. } if native(&op.fast) => op.pair_head && !op.glue,
        _ => op.careful || (op.pair_head && !op.glue),
    }
}

/// (M2b) Can perf mode set this op's flags in line exactly as the interpreter does (upstream's
/// `jit::exact_flags`: add / subtract with all four, the logic ops and multiply with N and Z, C
/// and V kept; addc / subc)?
pub fn exact_flags(f: &Fast) -> bool {
    let ok = |op: Op| matches!(op, Op::Add | Op::Sub | Op::RSub | Op::And | Op::AndNot | Op::Or | Op::Xor | Op::Mul);
    match *f {
        Fast::Alu3 { op, .. } | Fast::Alu3I { op, .. } | Fast::Alu2 { op, .. } | Fast::Alu2I { op, .. } | Fast::A4 { op, .. } => ok(op),
        Fast::AddRI { .. } | Fast::AddC { .. } => true,
        _ => false,
    }
}

/// (M2b) Perf mode's flags in line for this op: careful only because its flags are read later
/// (`BOp::flags`), or a glued head whose flags are read (upstream glues those only where they
/// can be set exactly).
pub fn exact_ok(o: &BOp) -> bool {
    bop_flags(o) && exact_flags(&o.fast) && (!o.pair_head || o.glue)
}

/// `BOp::flags` (its flags are read later): the hle1 core's; upstream fm1-emu's has no such
/// field and never glues or compiles such an op
fn bop_flags(o: &BOp) -> bool {
    #[cfg(feature = "h1core")]
    return o.flags;
    #[cfg(not(feature = "h1core"))]
    return { let _ = o; false };
}

/// `careful` as perf mode has it: an op careful only for its flags runs in line (`exact_ok`).
pub fn careful_perf(op: &BOp, swaps: &[(Fast, Fast, u8)]) -> bool {
    if exact_ok(op) && !op.pair_head {
        return false;
    }
    careful(op, swaps)
}

fn cond_c(c: Cond) -> Option<C> {
    Some(match c {
        Cond::Eq => C::Eq,
        Cond::Ne => C::Ne,
        Cond::LtU => C::Lo,
        Cond::GtU => C::Hi,
        Cond::LeU => C::Ls,
        Cond::GeU => C::Hs,
        Cond::LtS => C::Lt,
        Cond::GtS => C::Gt,
        Cond::LeS => C::Le,
        Cond::GeS => C::Ge,
        _ => return None,
    })
}

fn ld_kind(w: u8, signed: bool) -> (u32, u32) {
    match (w, signed) {
        (1, false) => (0, 1),
        (1, true) => (0, 3),
        (2, false) => (1, 1),
        (2, true) => (1, 3),
        _ => (2, 1),
    }
}
fn st_size(w: u8) -> u32 {
    match w {
        1 => 0,
        2 => 1,
        _ => 2,
    }
}
pub const IO_LD8: u32 = 0;
pub const IO_LD8S: u32 = 1;
pub const IO_LD16: u32 = 2;
pub const IO_LD16S: u32 = 3;
pub const IO_LD32: u32 = 4;
pub const IO_ST8: u32 = 8;
pub const IO_ST16: u32 = 9;
pub const IO_ST32: u32 = 10;
fn io_ld(w: u8, signed: bool) -> u32 {
    match (w, signed) {
        (1, false) => IO_LD8,
        (1, true) => IO_LD8S,
        (2, false) => IO_LD16,
        (2, true) => IO_LD16S,
        _ => IO_LD32,
    }
}
fn io_st(w: u8) -> u32 {
    match w {
        1 => IO_ST8,
        2 => IO_ST16,
        _ => IO_ST32,
    }
}

enum Rhs {
    R(R),
    I(u32),
}

/// The first instruction of a conditional exit.
enum CondBr {
    B(C),
    Cbz { nz: bool, r: R },
    Tbz { nz: bool, r: R, bit: u32 },
}

pub struct Tr<'a> {
    pub a: Asm,
    at: usize,
    g: Glob,
    precise: bool,
    ops: &'a mut Vec<OpDesc>,
    stubs: Vec<Stub>,
    fix: Vec<(usize, usize)>,
    sites: Vec<(usize, usize, usize)>,
    links: Vec<Link>,
    block_pc: u32,
    /// instructions this block subtracts (a swapped pair is two)
    nops: u32,
    /// instruction index of the op's first instruction, of the instruction running (a swap's
    /// tail is its second), and after the op
    k: u32,
    io_k: u32,
    op_end: u32,
    cur: OpDesc,
    glue_now: bool,
    /// (M2b) this op is a glued pair head whose flags are read later (upstream glues one where its
    /// JIT sets them exactly, `jit::exact_flags`): perf mode keeps its flags as precise mode does
    flags_now: bool,
    /// (M2b) the op before this one was a glued pair head (no leaving between the two)
    prev_glue: bool,
    /// (M2b, perf mode) this op's flags are read later: set in line, exactly (`exact_ok`)
    exact_now: bool,
    /// emitting a swapped pair's tail: its head, pc and next
    swap_head: Option<(Fast, u32, u32)>,
    /// emitting an if-else block's then-part: (construct index, then_end, else_end)
    pred: Option<(u32, u32, u32)>,
    preds: &'a mut Vec<(u32, u32, u32)>,
    then: Option<&'a [BOp]>,
    escapes: u32,
    swaps: &'a [(Fast, Fast, u8)],
    /// the code check being emitted is a native sreg push's (`Stub::Smc::win`)
    win_smc: bool,
}

impl<'a> Tr<'a> {
    fn new(at: usize, g: Glob, precise: bool, ops: &'a mut Vec<OpDesc>, swaps: &'a [(Fast, Fast, u8)], preds: &'a mut Vec<(u32, u32, u32)>, then: Option<&'a [BOp]>) -> Self {
        let cur = OpDesc { f: Fast::Nop, pc: 0, next: 0 };
        Tr {
            a: Asm::new(), at, g, precise, ops, stubs: vec![], fix: vec![], sites: vec![], links: vec![], block_pc: 0, nops: 0, k: 0,
            io_k: 0, op_end: 0, cur, glue_now: false, flags_now: false, prev_glue: false, exact_now: false, swap_head: None, escapes: 0, swaps, pred: None, preds, then,
            win_smc: false,
        }
    }

    fn rel(&self, to: usize) -> i32 {
        (to as i64 - (self.at + self.a.pos()) as i64) as i32
    }
    fn b_abs(&mut self, to: usize) {
        let d = self.rel(to);
        self.a.b(d);
    }
    fn bl_abs(&mut self, to: usize) {
        let d = self.rel(to);
        self.a.bl(d);
    }
    fn stub(&mut self, s: Stub) -> usize {
        self.stubs.push(s);
        self.stubs.len() - 1
    }
    /// the instruction just emitted at `p` branches to stub `s`
    fn to_stub(&mut self, p: usize, s: usize) {
        self.fix.push((p, s));
    }
    fn b_stub(&mut self, s: usize) {
        let p = self.a.pos();
        self.a.b(0);
        self.to_stub(p, s);
    }
    fn bcond_stub(&mut self, c: C, s: usize) {
        let p = self.a.pos();
        self.a.bcond(c, 0);
        self.to_stub(p, s);
    }
    fn cbnz_stub(&mut self, x: bool, r: R, s: usize) {
        let p = self.a.pos();
        self.a.cbz(x, true, r, 0);
        self.to_stub(p, s);
    }

    /// the block's instructions from the running one on (the helpers' clock)
    fn krem(&self) -> u32 {
        self.nops - self.io_k
    }
    /// instructions after the op (given back when leaving after it)
    fn after(&self) -> u32 {
        self.nops - self.op_end
    }
    /// a stub leaving after the current op (a swap's tail: after its head too)
    fn exit_after(&mut self) -> usize {
        let adj = self.after();
        let reason = R_STOP | if self.glue_now { MID_GLUE } else { 0 };
        let pc = self.cur.next;
        match (self.swap_head, self.pred) {
            (Some((head, hpc, hnext)), None) => self.stub(Stub::HeadExit { head, hpc, hnext, pc, reason, adj }),
            // (the then-part's last op: the construct ends there, on to the else part's end)
            (None, Some((_, te, ee))) if pc == te => self.stub(Stub::Exit { pc: ee, reason: reason | ENDC, adj }),
            (None, Some((idx, _, _))) => self.stub(Stub::ExitPred { pc, reason: reason | PRED, adj, pred: idx }),
            (None, None) => self.stub(Stub::Exit { pc, reason, adj }),
            (Some(_), Some(_)) => unreachable!("no swaps in then-parts"),
        }
    }
    fn desc(&mut self) -> u32 {
        self.ops.push(self.cur);
        (self.ops.len() - 1) as u32
    }

    // ---------------------------------------------------------------- memory
    /// The effective address base + off (a halfword's rounded down to even) in a register.
    fn ea(&mut self, base: R, off: u32, w: u8) -> R {
        let mut r = base;
        if off != 0 {
            self.a.add_imm32(S0, base, off, 3);
            r = S0;
        }
        if w == 2 {
            self.a.logic_imm(false, 0, S0, r, 0xffff_fffe);
            r = S0;
        }
        r
    }
    fn load(&mut self, w: u8, signed: bool, d: R, addr: R) {
        let (size, opc) = ld_kind(w, signed);
        let start = self.a.pos();
        self.a.ldst_reg(size, opc, d, MEM, addr, 2);
        let back = self.a.pos();
        let stop = self.exit_after();
        let info = io_ld(w, signed) | self.krem() << 8;
        let s = self.stub(Stub::Io { info, addr, val: d, store: false, back, stop });
        self.sites.push((start, 1, s));
    }
    fn store(&mut self, w: u8, v: R, addr: R) {
        let start = self.a.pos();
        self.a.ldst_reg(st_size(w), 0, v, MEM, addr, 2);
        let stop = self.exit_after();
        let info = io_st(w) | self.krem() << 8;
        let s = self.stub(Stub::Io { info, addr, val: v, store: true, back: 0, stop });
        self.sites.push((start, 1, s));
        self.code_check(addr, 1);
        let back = self.a.pos();
        if let Stub::Io { back: b, .. } = &mut self.stubs[s] {
            *b = back;
        }
    }
    /// The code-word flags of `words` words from w`addr`: any set → the SMC stub, which leaves
    /// after this op.
    fn code_check(&mut self, addr: R, words: u32) {
        let mut done = 0;
        while done < words {
            let n = (words - done).min(8);
            let mut a = addr;
            if done > 0 {
                self.a.add_imm32(3, addr, 4 * done, 2);
                a = 3;
            }
            let t = if a == S1 { S2 } else { S1 };
            self.a.lsr_imm(t, a, 2);
            match n {
                1 => self.a.ldst_reg(0, 1, t, FLG, t, 3),
                2 => self.a.ldst_reg(1, 1, t, FLG, t, 3),
                3 | 4 => {
                    self.a.ldst_reg(2, 1, t, FLG, t, 3);
                    if n == 3 {
                        self.a.logic_imm(false, 0, t, t, 0x00ff_ffff);
                    }
                }
                _ => {
                    self.a.ldst_reg(3, 1, t, FLG, t, 3);
                    if n < 8 {
                        self.a.logic_imm(true, 0, t, t, (1u64 << (8 * n)) - 1);
                    }
                }
            }
            let exit = self.exit_after();
            let win = self.win_smc.then(|| self.krem());
            let s = self.stub(Stub::Smc { addr, words, exit, win });
            self.cbnz_stub(true, t, s);
            done += n;
        }
    }
    /// The second half of a one-word code check whose index (addr >> 2) is in `t` already.
    fn code_test(&mut self, t: R) {
        self.a.ldst_reg(0, 1, t, FLG, t, 3);
        let exit = self.exit_after();
        let s = self.stub(Stub::Smc { addr: t, words: 1, exit, win: None });
        self.cbnz_stub(true, t, s);
    }

    /// The code from `start` to here is one site whose slow path is the whole op through the
    /// escape, coming back at `back`.
    fn whole_site(&mut self, start: usize, end: usize, back: usize, jump: bool) {
        let op = self.desc();
        let krem = self.krem();
        let stop = if jump {
            let reason = R_STOP | if self.glue_now { MID_GLUE } else { 0 };
            let adj = self.after();
            self.stub(Stub::ExitReg { r: 0, reason, adj })
        } else {
            self.exit_after()
        };
        let s = self.stub(Stub::Whole { op, krem, back, stop, jump });
        self.sites.push((start, end - start, s));
    }

    /// The code from `start` to here is a read-modify-write at w`addr` (a halfword's rounded
    /// down) whose slow path is the light helper `h_rmw` (the access through the Soc), coming
    /// back at `back`: the op writes no register, so nothing else needs to be spilled.
    fn rmw_site(&mut self, start: usize, end: usize, back: usize, addr: R, rhs: RmwRhs, code: u32, w: u8) {
        let krem = self.krem();
        let stop = self.exit_after();
        let s = self.stub(Stub::IoRmw { addr, rhs, code, w, krem, back, stop });
        self.sites.push((start, end - start, s));
    }

    /// In an I/O stub: the words the bus lets code access itself, compared with w`addr` in turn
    /// (`InlineIo`); a match does the access in place and goes back to `back`, else on to the
    /// helper after these. A word load into w`val`, or a store of w`val`.
    fn io_inline(&mut self, inl: &InlineIo, addr: R, val: R, store: bool, krem: u32, back: usize) {
        // (each entry: its compare's b.ne, and any other way out to the helper, go to the next)
        let mut pending: Vec<usize> = vec![];
        let mut ends: Vec<usize> = vec![];
        let entry = |t: &mut Self, pending: &mut Vec<usize>, a: u32| {
            let here = t.a.pos();
            for p in pending.drain(..) {
                t.a.fix(p, here);
            }
            t.a.movw(0, a);
            t.a.cmp(addr, 0);
            pending.push(t.a.pos());
            t.a.bcond(C::Ne, 0);
        };
        if store {
            for &(a, off) in &inl.st {
                entry(self, &mut pending, a);
                self.a.ldr_x(0, CTX, 240);
                self.a.movx(1, off as u64);
                self.a.ldst_reg(2, 0, val, 0, 1, 3);
                ends.push(self.a.pos());
                self.a.b(0);
            }
        } else {
            if let Some(t) = inl.t4 {
                entry(self, &mut pending, t.addr);
                self.t4_count(&t, krem, &mut pending);
                self.a.mov(false, val, 1);
                ends.push(self.a.pos());
                self.a.b(0);
            }
            if let Some((off, ranges)) = inl.plain.as_ref() {
                for &(lo, hi, ex) in ranges {
                    let here = self.a.pos();
                    for p in pending.drain(..) {
                        self.a.fix(p, here);
                    }
                    self.a.movw(0, lo);
                    self.a.addsub_reg(false, true, false, 0, addr, 0, 0, 0);
                    self.a.addsub_imm(false, true, true, ZR, 0, hi - lo, false);
                    pending.push(self.a.pos());
                    self.a.bcond(C::Hs, 0);
                    assert!(self.a.logic_imm(false, 3, ZR, addr, 3));
                    pending.push(self.a.pos());
                    self.a.bcond(C::Ne, 0);
                    if ex != 0 {
                        self.a.movw(0, ex);
                        self.a.cmp(addr, 0);
                        pending.push(self.a.pos());
                        self.a.bcond(C::Eq, 0);
                    }
                    // (x0 only: w`addr` may be any other)
                    self.a.ldr_x(0, CTX, 240);
                    self.a.ldr_x(0, 0, *off);
                    self.a.ldst_reg(2, 1, val, 0, addr, 2);
                    ends.push(self.a.pos());
                    self.a.b(0);
                }
            }
            if let Some((u, cable, con1)) = inl.usb {
                entry(self, &mut pending, USB_CON1);
                self.a.ldr_x(0, CTX, 240);
                self.a.movx(1, u as u64);
                self.a.add64(0, 0, 1);
                assert!(self.a.ldst_uimm(0, 1, 1, 0, cable));
                pending.push(self.a.pos());
                self.a.cbz(false, true, 1, 0);
                assert!(self.a.ldst_uimm(2, 1, val, 0, con1));
                self.a.movw(0, 0xff_7f00);
                self.a.logic_reg(false, 0, false, val, val, 0, 0, 0);
                ends.push(self.a.pos());
                self.a.b(0);
            }
            if let Some(adc) = inl.adc {
                for a in [ADC_CON, ADC_RES] {
                    entry(self, &mut pending, a);
                    self.adc_read(&adc, a, val, &mut pending);
                    ends.push(self.a.pos());
                    self.a.b(0);
                }
            }
            for &(a, off) in &inl.ptr {
                entry(self, &mut pending, a);
                self.a.ldr_x(0, CTX, 240);
                self.a.movx(1, off as u64);
                self.a.ldst_reg(3, 1, 0, 0, 1, 3);
                self.a.movw(1, a);
                self.a.ldst_reg(2, 1, val, 0, 1, 3);
                ends.push(self.a.pos());
                self.a.b(0);
            }
            for &(a, off, clear) in &inl.ld {
                entry(self, &mut pending, a);
                self.a.ldr_x(0, CTX, 240);
                self.a.movx(1, off as u64);
                self.a.ldst_reg(2, 1, val, 0, 1, 3);
                if clear != 0 {
                    self.a.movw(1, clear);
                    self.a.logic_reg(false, 0, true, val, val, 1, 0, 0);
                }
                ends.push(self.a.pos());
                self.a.b(0);
            }
        }
        let here = self.a.pos();
        for p in pending {
            self.a.fix(p, here);
        }
        for p in ends {
            self.a.fix(p, back);
        }
    }

    /// (M2d) In an I/O stub for a word store: w`addr` compared with GPIO port A's output word
    /// and P33's CON, whichever the bus lets code write (`InlineIo::gpio`, `p33`); a match does
    /// the store in place and goes back to `back`, or to `slow` (the helper); else on.
    fn special_stores(&mut self, inl: &InlineIo, addr: R, val: R, back: usize, slow: &mut Vec<usize>) {
        if let Some(g) = inl.gpio {
            self.a.movw(0, GPIO_A);
            self.a.cmp(addr, 0);
            let p = self.a.pos();
            self.a.bcond(C::Ne, 0);
            self.gpio_a_store(&g, val, back, slow);
            let here = self.a.pos();
            self.a.fix(p, here);
        }
        if let Some(g) = inl.gpio {
            self.a.movw(0, GPIO_H);
            self.a.cmp(addr, 0);
            let p = self.a.pos();
            self.a.bcond(C::Ne, 0);
            self.gpio_h_store(&g, val, back, slow);
            let here = self.a.pos();
            self.a.fix(p, here);
        }
        if let Some(q) = inl.p33 {
            self.a.movw(0, P33_CON);
            self.a.cmp(addr, 0);
            let p = self.a.pos();
            self.a.bcond(C::Ne, 0);
            self.p33_con_store(&q, val, back, slow);
            let here = self.a.pos();
            self.a.fix(p, here);
        }
        if let Some(d) = inl.adc {
            self.a.movw(0, ADC_CON);
            self.a.cmp(addr, 0);
            let p = self.a.pos();
            self.a.bcond(C::Ne, 0);
            self.adc_con_store(&d, val, back, slow);
            let here = self.a.pos();
            self.a.fix(p, here);
        }
    }

    /// (M2d) x0 = the Periph, when the Soc lets code at the SARADC (`AdcPort::fast`); else to a
    /// branch pushed on `slow`. x1.
    fn adc_base(&mut self, d: &AdcPort, slow: &mut Vec<usize>) {
        self.a.ldr_x(0, CTX, 240);
        self.a.movx(1, d.fast as u64);
        self.a.ldst_reg(2, 1, 1, 0, 1, 3);
        slow.push(self.a.pos());
        self.a.cbz(false, false, 1, 0);
        self.a.movx(1, d.periph as u64);
        self.a.add64(0, 0, 1);
    }

    /// (M2d) A word load of the SARADC's CON or RES (`a`) into w`val`, as `Periph::read`: CON
    /// without its done bit, then the done bit; RES the conversion's value. Not allowed: to a
    /// branch pushed on `slow`. x0, x1 or x3.
    fn adc_read(&mut self, d: &AdcPort, a: u32, val: R, slow: &mut Vec<usize>) {
        self.adc_base(d, slow);
        if a == ADC_RES {
            assert!(self.a.ldst_uimm(1, 1, val, 0, d.sample));
            return;
        }
        let t = if val == 1 { 3 } else { 1 };
        assert!(self.a.ldst_uimm(0, 1, t, 0, d.done));
        assert!(self.a.ldst_uimm(2, 1, val, 0, d.con));
        assert!(self.a.logic_imm(false, 0, val, val, !0x80u32 as u64));
        self.a.logic_reg(false, 1, false, val, val, t, 0, 7);
    }

    /// (M2d) The SARADC's CON written with w`val` in place, as `Periph::write` for the FM-1
    /// (conversions instant): no start bit (6), CON only; an acknowledge (6 without 4) while
    /// IRQ 24 is off: not done; a conversion of channel 2 and up that leaves IRQ 24's enable
    /// (bit 5) as it was: the channel's value, done. On to `back`; anything else (a matrix row's
    /// conversion, IRQ 24 changed) to the branches pushed on `slow` (the helper), the state
    /// untouched. x0, x1, x3.
    fn adc_con_store(&mut self, d: &AdcPort, val: R, back: usize, slow: &mut Vec<usize>) {
        assert!(![0, 1, 3].contains(&val));
        self.adc_base(d, slow);
        let p_plain = self.a.pos();
        self.a.tbz(false, val, 6, 0);
        let p_ack = self.a.pos();
        self.a.tbz(false, val, 4, 0);
        // a conversion: channel 2 and up, IRQ 24's enable unchanged
        self.a.bfx(false, 3, val, 8, 4);
        self.a.addsub_imm(false, true, true, ZR, 3, 2, false);
        slow.push(self.a.pos());
        self.a.bcond(C::Lo, 0);
        assert!(self.a.ldst_uimm(0, 1, 1, 0, d.irq));
        self.a.logic_reg(false, 2, false, 1, 1, val, 1, 5);
        assert!(self.a.logic_imm(false, 3, ZR, 1, 1));
        slow.push(self.a.pos());
        self.a.bcond(C::Ne, 0);
        self.a.addsub_reg(true, false, false, 3, 0, 3, 0, 1);
        assert!(self.a.ldst_uimm(1, 1, 1, 3, d.value));
        assert!(self.a.ldst_uimm(1, 0, 1, 0, d.sample));
        self.a.movz(false, 1, 1, 0);
        assert!(self.a.ldst_uimm(0, 0, 1, 0, d.done));
        let p_c = self.a.pos();
        self.a.b(0);
        // an acknowledge: IRQ 24 off, not done
        let here = self.a.pos();
        self.a.fix(p_ack, here);
        assert!(self.a.ldst_uimm(0, 1, 1, 0, d.irq));
        slow.push(self.a.pos());
        self.a.cbz(false, true, 1, 0);
        assert!(self.a.ldst_uimm(0, 0, ZR, 0, d.done));
        let here = self.a.pos();
        self.a.fix(p_plain, here);
        self.a.fix(p_c, here);
        assert!(self.a.ldst_uimm(2, 0, val, 0, d.con));
        let dd = back as i32 - self.a.pos() as i32;
        self.a.b(dd);
    }

    /// (M2d) A word store of w`val` to GPIO port A's output (0x50000) in place, as the hle1
    /// core's `Soc::jit_gpio_a` allows: on to `back` when done, to the branches pushed on `slow`
    /// (the helper) for a store that changes the LED lines or latches the shift register, or
    /// while the Soc does not allow it. x0, x1, x3.
    fn gpio_a_store(&mut self, g: &GpioA, val: R, back: usize, slow: &mut Vec<usize>) {
        assert!(![0, 1, 3].contains(&val));
        self.a.ldr_x(0, CTX, 240);
        self.a.movx(1, g.fast as u64);
        self.a.ldst_reg(2, 1, 1, 0, 1, 3);
        slow.push(self.a.pos());
        self.a.cbz(false, false, 1, 0);
        self.a.movx(1, g.periph as u64);
        self.a.add64(0, 0, 1);
        // w1 = the port as it was; LED lines (bits 9, 10) changed, or RCLK (bit 1) rising: helper
        assert!(self.a.ldst_uimm(2, 1, 1, 0, g.pa_out));
        self.a.logic_reg(false, 2, false, 3, 1, val, 0, 0);
        assert!(self.a.logic_imm(false, 3, ZR, 3, 0x600));
        slow.push(self.a.pos());
        self.a.bcond(C::Ne, 0);
        self.a.logic_reg(false, 0, true, 3, val, 1, 0, 0);
        slow.push(self.a.pos());
        self.a.tbz(true, 3, 1, 0);
        assert!(self.a.ldst_uimm(2, 0, val, 0, g.pa_out));
        // SRCLK (bit 3) rising: SER (bit 4) shifted in
        let p = self.a.pos();
        self.a.tbz(false, 3, 3, 0);
        assert!(self.a.ldst_uimm(1, 1, 1, 0, g.sr_shift));
        self.a.bfx(false, 3, val, 4, 1);
        self.a.logic_reg(false, 1, false, 1, 3, 1, 0, 1);
        assert!(self.a.ldst_uimm(1, 0, 1, 0, g.sr_shift));
        let here = self.a.pos();
        self.a.fix(p, here);
        // the SFR word, as the Soc keeps it
        self.a.ldr_x(0, CTX, 240);
        self.a.movx(1, g.sfr_ptr as u64);
        self.a.ldst_reg(3, 1, 0, 0, 1, 3);
        self.a.movw(1, GPIO_A);
        self.a.ldst_reg(2, 0, val, 0, 1, 3);
        let d = back as i32 - self.a.pos() as i32;
        self.a.b(d);
    }

    /// (M2d) A word store of w`val` to GPIO port H's output (0x501C0) in place, where its LED
    /// lines (bits 6, 9) stay as they were (`Periph::write`: the LED time credited, then the
    /// word; with the lines unchanged the credit can wait for the next store that changes one,
    /// as for port A): the port's word and the SFR word, on to `back`; else to the branches
    /// pushed on `slow`. x0, x1, x3.
    fn gpio_h_store(&mut self, g: &GpioA, val: R, back: usize, slow: &mut Vec<usize>) {
        assert!(![0, 1, 3].contains(&val));
        self.a.ldr_x(0, CTX, 240);
        self.a.movx(1, g.fast as u64);
        self.a.ldst_reg(2, 1, 1, 0, 1, 3);
        slow.push(self.a.pos());
        self.a.cbz(false, false, 1, 0);
        self.a.movx(1, g.periph as u64);
        self.a.add64(0, 0, 1);
        assert!(self.a.ldst_uimm(2, 1, 1, 0, g.ph_out));
        self.a.logic_reg(false, 2, false, 3, 1, val, 0, 0);
        self.a.movw(1, 0x240);
        self.a.logic_reg(false, 3, false, ZR, 3, 1, 0, 0);
        slow.push(self.a.pos());
        self.a.bcond(C::Ne, 0);
        assert!(self.a.ldst_uimm(2, 0, val, 0, g.ph_out));
        self.a.ldr_x(0, CTX, 240);
        self.a.movx(1, g.sfr_ptr as u64);
        self.a.ldst_reg(3, 1, 0, 0, 1, 3);
        self.a.movw(1, GPIO_H);
        self.a.ldst_reg(2, 0, val, 0, 1, 3);
        let d = back as i32 - self.a.pos() as i32;
        self.a.b(d);
    }

    /// (M2d) P33's CON written with w`val` in place (the hle1 core's `Soc::jit_p33`, `P33::write`
    /// and `transfer`): a deselect, a select without a transfer, a command or address byte, a
    /// register read, a byte past the third; on to `back`. A register write (step 2 of a write
    /// command) goes to the branches pushed on `slow` (the helper), the state untouched. x0, x1, x3.
    fn p33_con_store(&mut self, q: &P33Port, val: R, back: usize, slow: &mut Vec<usize>) {
        assert!(![0, 1, 3].contains(&val));
        self.a.ldr_x(0, CTX, 240);
        self.a.movx(1, q.p33 as u64);
        self.a.add64(0, 0, 1);
        let mut done: Vec<usize> = vec![];
        // deselected (bit 0 clear): step 0, CON
        let p_sel = self.a.pos();
        self.a.tbz(true, val, 0, 0);
        assert!(self.a.ldst_uimm(0, 0, ZR, 0, q.step));
        done.push(self.a.pos());
        self.a.b(0);
        let here = self.a.pos();
        self.a.fix(p_sel, here);
        // selected, no transfer (bit 4 clear): CON alone
        done.push(self.a.pos());
        self.a.tbz(false, val, 4, 0);
        assert!(self.a.ldst_uimm(0, 1, 1, 0, q.step));
        self.a.addsub_imm(false, true, true, ZR, 1, 2, false);
        let p_eq2 = self.a.pos();
        self.a.bcond(C::Eq, 0);
        let p_hi2 = self.a.pos();
        self.a.bcond(C::Hi, 0);
        // step 0 or 1: w3 = the byte (DAT's low byte)
        assert!(self.a.ldst_uimm(2, 1, 3, 0, q.dat));
        self.a.bfx(false, 3, 3, 0, 8);
        let p_s1 = self.a.pos();
        self.a.cbz(false, true, 1, 0);
        // step 0: the command, the address's top bits
        assert!(self.a.ldst_uimm(0, 0, 3, 0, q.cmd));
        self.a.bfx(false, 3, 3, 0, 2);
        self.a.lsl_imm(3, 3, 8);
        assert!(self.a.ldst_uimm(1, 0, 3, 0, q.addr));
        let p_c = self.a.pos();
        self.a.b(0);
        // step 1: the address's low byte
        let here = self.a.pos();
        self.a.fix(p_s1, here);
        assert!(self.a.ldst_uimm(1, 1, 1, 0, q.addr));
        self.a.logic_reg(false, 1, false, 1, 1, 3, 0, 0);
        assert!(self.a.ldst_uimm(1, 0, 1, 0, q.addr));
        assert!(self.a.ldst_uimm(0, 1, 1, 0, q.step));
        let here = self.a.pos();
        self.a.fix(p_c, here);
        // steps 0, 1: the next step, DAT 0
        self.a.addsub_imm(false, false, false, 1, 1, 1, false);
        assert!(self.a.ldst_uimm(0, 0, 1, 0, q.step));
        assert!(self.a.ldst_uimm(2, 0, ZR, 0, q.dat));
        done.push(self.a.pos());
        self.a.b(0);
        // step 2: a read command reads the register (the RTC bank with CON bit 8), a write: helper
        let here = self.a.pos();
        self.a.fix(p_eq2, here);
        assert!(self.a.ldst_uimm(0, 1, 3, 0, q.cmd));
        slow.push(self.a.pos());
        self.a.tbz(false, 3, 7, 0);
        assert!(self.a.ldst_uimm(1, 1, 3, 0, q.addr));
        self.a.bfx(false, 3, 3, 0, 10);
        self.a.bfx(false, 1, val, 8, 1);
        self.a.bfi(3, 1, 10, 1);
        self.a.ldr_x(1, 0, q.regs);
        self.a.ldst_reg(0, 1, 3, 1, 3, 2);
        assert!(self.a.ldst_uimm(2, 0, 3, 0, q.dat));
        self.a.movz(false, 1, 3, 0);
        assert!(self.a.ldst_uimm(0, 0, 1, 0, q.step));
        done.push(self.a.pos());
        self.a.b(0);
        // past step 2: DAT 0, the step on (saturating at 255)
        let here = self.a.pos();
        self.a.fix(p_hi2, here);
        self.a.addsub_imm(false, true, true, ZR, 1, 255, false);
        self.a.csel_k(false, 0, 1, 1, 1, 1, C::Eq);
        assert!(self.a.ldst_uimm(0, 0, 1, 0, q.step));
        assert!(self.a.ldst_uimm(2, 0, ZR, 0, q.dat));
        let here = self.a.pos();
        for p in done {
            self.a.fix(p, here);
        }
        assert!(self.a.ldst_uimm(2, 0, val, 0, q.con));
        let d = back as i32 - self.a.pos() as i32;
        self.a.b(d);
    }

    /// TIMER4's count into w1, as the bus's helper computes it (the hle1 core's compiled
    /// count, `Bus::jit_t4`): the clock at the running instruction (the entry's base + its
    /// instructions run, `sync_in`), (now - base) * rate / hz. A read close after the last one
    /// where the bus watches for polls, the timer off, the count not yet set up for code, or
    /// core 1's view: to `other` (the helper). x0-x3.
    fn t4_count(&mut self, t: &T4, krem: u32, other: &mut Vec<usize>) {
        let to_other = |_: &mut Self, p: usize| other.push(p);
        let mut to_other = to_other;
        self.a.ldr_x(0, CTX, 240);
        self.a.movx(1, t.block as u64);
        self.a.add64(0, 0, 1);
        assert!(self.a.ldst_uimm(0, 1, 1, 0, t.core1));
        let p = self.a.pos();
        self.a.cbz(false, true, 1, 0);
        to_other(self, p);
        assert!(self.a.ldst_uimm(2, 1, 1, 0, t.on));
        let p = self.a.pos();
        self.a.tbz(false, 1, 0, 0);
        to_other(self, p);
        assert!(self.a.ldst_uimm(3, 1, 2, 0, t.hz));
        let p = self.a.pos();
        self.a.cbz(true, false, 2, 0);
        to_other(self, p);
        // now = base + (r - budget - krem)
        self.a.ldr_x(1, CTX, 112);
        self.a.addsub_reg(true, true, false, 1, 1, BUD, 0, 0);
        if krem > 0 {
            self.a.movx(2, krem as u64);
            self.a.addsub_reg(true, true, false, 1, 1, 2, 0, 0);
        }
        self.a.ldr_x(2, CTX, 120);
        self.a.add64(1, 1, 2);
        // the polling watch: outside ISRs its own (last, streak), inside them the ISR's
        let close = t.close.max(64);
        let watched = |s: &mut Self, watch: u32, last: u32, done: &mut Vec<usize>| {
            assert!(s.a.ldst_uimm(0, 1, 3, 0, watch));
            let p = s.a.pos();
            s.a.cbz(false, false, 3, 0);
            done.push(p);
            assert!(s.a.ldst_uimm(3, 1, 3, 0, last));
            s.a.addsub_reg(true, true, false, 3, 1, 3, 0, 0);
            s.a.movx(2, close);
            s.a.addsub_reg(true, true, true, ZR, 3, 2, 0, 0);
            let p = s.a.pos();
            s.a.bcond(C::Lo, 0);
            p
        };
        let mut compute = vec![];
        assert!(self.a.ldst_uimm(0, 1, 3, 0, t.in_isr));
        let p_isr = self.a.pos();
        self.a.cbz(false, true, 3, 0);
        let p = watched(self, t.watch, t.last, &mut compute);
        to_other(self, p);
        assert!(self.a.ldst_uimm(3, 0, 1, 0, t.last));
        assert!(self.a.ldst_uimm(2, 0, ZR, 0, t.streak));
        compute.push(self.a.pos());
        self.a.b(0);
        // in an ISR: watched there, or nothing watched at all; else the helper
        let isr = self.a.pos();
        self.a.fix(p_isr, isr);
        assert!(self.a.ldst_uimm(0, 1, 3, 0, t.isr_watch));
        let p_w = self.a.pos();
        self.a.cbz(false, true, 3, 0);
        if t.isr_plain {
            // (M2c) the bus keeps no books on reads inside ISRs unless it watches them
            // (`isr_watch`): computed here (Melodee reads TIMER4 3.7 M times a guest second, nearly
            // all in its ISRs; each went to the helper)
            compute.push(self.a.pos());
            self.a.b(0);
        } else {
            assert!(self.a.ldst_uimm(0, 1, 3, 0, t.watch));
            compute.push(self.a.pos());
            self.a.cbz(false, false, 3, 0);
            let p = self.a.pos();
            self.a.b(0);
            to_other(self, p);
        }
        let w = self.a.pos();
        self.a.fix(p_w, w);
        let mut none = vec![];
        let p = watched(self, t.isr_watch, t.isr_last, &mut none);
        to_other(self, p);
        assert!(self.a.ldst_uimm(3, 0, 1, 0, t.isr_last));
        assert!(self.a.ldst_uimm(2, 0, ZR, 0, t.isr_streak));
        let c = self.a.pos();
        for p in compute.into_iter().chain(none) {
            self.a.fix(p, c);
        }
        // (now - base) * rate / hz, as q * rate + r * rate / hz (no overflow, the same quotient)
        assert!(self.a.ldst_uimm(3, 1, 3, 0, t.base));
        self.a.addsub_reg(true, true, false, 1, 1, 3, 0, 0);
        assert!(self.a.ldst_uimm(3, 1, 2, 0, t.hz));
        self.a.udiv_x(3, 1, 2);
        self.a.msub(true, 1, 3, 2, 1);
        self.a.movx(0, t.rate);
        self.a.madd(true, 3, 3, 0, ZR);
        self.a.madd(true, 1, 1, 0, ZR);
        self.a.udiv_x(1, 1, 2);
        self.a.add64(1, 3, 1);
    }

    // ---------------------------------------------------------------- exits
    fn link_slot(&mut self, target: u32, bcond: Option<usize>) {
        let slot = self.a.pos();
        self.a.b(0);
        let s = self.stub(Stub::LinkTo { target, slot });
        self.to_stub(slot, s);
        self.links.push(Link { slot, target, bcond });
    }
    /// perf mode: a checkpoint before an edge that may close a loop
    /// (M2) the worker's request flag: set → the event stub (which serves it)
    fn poll_req(&mut self, s: usize) {
        if self.g.poll {
            self.a.ldr_x(S0, CTX, O_REQ);
            assert!(self.a.ldst_uimm(0, 1, S0, S0, 0));
            let p = self.a.pos();
            self.a.cbz(false, true, S0, 0);
            self.to_stub(p, s);
        }
    }
    fn checkpoint(&mut self, target: u32) {
        if !self.precise {
            let s = self.stub(Stub::Event { target: Some(target), t: 0, adj: 0 });
            self.poll_req(s);
            let p = self.a.pos();
            self.a.tbz(true, BUD, 63, 0);
            self.to_stub(p, s);
            if self.g.probe {
                self.a.ldr_w(0, CTX, O_PROBE);
                self.a.cmp_imm32(0, target, 1);
                self.bcond_stub(C::Eq, s);
            }
        }
    }
    fn checkpoint_reg(&mut self, t: R) {
        if !self.precise {
            let s = self.stub(Stub::Event { target: None, t, adj: 0 });
            self.poll_req(s);
            let p = self.a.pos();
            self.a.tbz(true, BUD, 63, 0);
            self.to_stub(p, s);
            if self.g.probe {
                let x = [0, 1, 2, 3].into_iter().find(|&r| r != t).unwrap();
                self.a.ldr_w(x, CTX, O_PROBE);
                self.a.cmp(x, t);
                self.bcond_stub(C::Eq, s);
            }
        }
    }
    fn goto(&mut self, target: u32) {
        if target <= self.block_pc {
            self.checkpoint(target);
        }
        self.link_slot(target, None);
    }
    fn cond_exit(&mut self, br: CondBr, target: u32) {
        let bpos = self.a.pos();
        match br {
            CondBr::B(c) => self.a.bcond(c, 0),
            CondBr::Cbz { nz, r } => self.a.cbz(false, nz, r, 0),
            CondBr::Tbz { nz, r, bit } => self.a.tbz(nz, r, bit, 0),
        }
        let back = target <= self.block_pc;
        self.link_slot(self.cur.next, None);
        let taken = self.a.pos();
        self.a.fix(bpos, taken);
        if back && !self.precise {
            self.checkpoint(target);
            self.link_slot(target, None);
        } else {
            let direct = !matches!(br, CondBr::Tbz { .. });
            self.link_slot(target, direct.then_some(bpos));
        }
    }
    /// a computed jump to w`t` (not x16/x17): the lookup table
    fn lookup(&mut self, t: R) {
        self.a.ldr_x(S1, CTX, O_TAB);
        self.a.bfx(false, S0, t, 1, TAB_BITS);
        self.a.addsub_reg(true, false, false, S1, S1, S0, 0, 4);
        self.a.ldstp(true, true, 2, S0, S1, S1, 0);
        self.a.cmp(S0, t);
        let s = self.stub(Stub::ExitReg { r: t, reason: R_LOOKUP, adj: 0 });
        self.bcond_stub(C::Ne, s);
        self.a.br(S1);
    }
    fn indirect(&mut self, t: R) {
        self.checkpoint_reg(t);
        self.lookup(t);
    }
    /// a return to w`t`: the return-address stack on the host stack, else the table
    fn ret_to(&mut self, t: R) {
        self.checkpoint_reg(t);
        self.a.ldstp(true, true, 1, S0, S1, SP, 16);
        self.a.cmp(S0, t);
        let s = self.stub(Stub::RetMiss { t });
        self.bcond_stub(C::Ne, s);
        self.a.br(S1);
    }
    /// push (rets, host continuation) and return the position of the `adr` to fix
    fn ras_push(&mut self) -> usize {
        let p = self.a.pos();
        self.a.adr(S0, 0);
        self.a.ldstp(true, false, 3, RETS, S0, SP, -16);
        p
    }

    /// Compare for an if-block; the condition under which it is taken.
    fn ifblk_cond(&mut self, a: u8, rk: u8, fam: u8, alt: bool, rv: u32) -> C {
        let x = gr(a);
        let rhs = |t: &mut Self| -> R {
            match rk {
                0 => gr(rv as u8),
                1 => {
                    t.a.movw(2, rv);
                    2
                }
                _ => t.bit_of(gr(rv as u8)),
            }
        };
        if fam >= 8 {
            let y = rhs(self);
            self.a.fmov_sw(0, x);
            self.a.fmov_sw(1, y);
            self.a.fcmp(0, 1);
            fam_fcond(fam, alt).unwrap()
        } else if fam == 2 {
            let y = rhs(self);
            self.a.tst(x, y);
            // taken: ((x & y) != 0) == alt
            if alt { C::Ne } else { C::Eq }
        } else {
            let y = rhs(self);
            self.a.cmp(x, y);
            let c = match fam {
                0 => C::Eq,
                1 => C::Hs,
                4 => C::Hi,
                5 => C::Ge,
                _ => C::Gt,
            };
            if alt { c.inv() } else { c }
        }
    }

    // ---------------------------------------------------------------- ALU
    fn alu(&mut self, op: Op, d: R, a: R, rhs: Rhs) {
        match (op, rhs) {
            (Op::Add, Rhs::I(v)) => self.a.add_imm32(d, a, v, 2),
            (Op::Add, Rhs::R(m)) => self.a.add(d, a, m),
            (Op::Sub, Rhs::I(v)) => self.a.add_imm32(d, a, v.wrapping_neg(), 2),
            (Op::Sub, Rhs::R(m)) => self.a.sub(d, a, m),
            (Op::RSub, Rhs::I(v)) => {
                self.a.movw(2, v);
                self.a.sub(d, 2, a);
            }
            (Op::RSub, Rhs::R(m)) => self.a.sub(d, m, a),
            (Op::And | Op::Or | Op::Xor | Op::AndNot, Rhs::I(v)) => {
                let (opc, v) = match op {
                    Op::And => (0, v),
                    Op::Or => (1, v),
                    Op::Xor => (2, v),
                    _ => (0, !v),
                };
                if !self.a.logic_imm(false, opc, d, a, v as u64) {
                    self.a.movw(2, v);
                    self.a.logic_reg(false, opc, false, d, a, 2, 0, 0);
                }
            }
            (Op::And, Rhs::R(m)) => self.a.logic_reg(false, 0, false, d, a, m, 0, 0),
            (Op::Or, Rhs::R(m)) => self.a.logic_reg(false, 1, false, d, a, m, 0, 0),
            (Op::Xor, Rhs::R(m)) => self.a.logic_reg(false, 2, false, d, a, m, 0, 0),
            (Op::AndNot, Rhs::R(m)) => self.a.logic_reg(false, 0, true, d, a, m, 0, 0),
            (Op::Mul, Rhs::I(v)) => {
                self.a.movw(2, v);
                self.a.mul(d, a, 2);
            }
            (Op::Mul, Rhs::R(m)) => self.a.mul(d, a, m),
            (Op::Shl | Op::Shr, Rhs::I(v)) => {
                let n = v & 0xff;
                if n >= 32 {
                    self.a.movz(false, d, 0, 0);
                } else if n == 0 {
                    self.a.mov(false, d, a);
                } else if matches!(op, Op::Shl) {
                    self.a.lsl_imm(d, a, n);
                } else {
                    self.a.lsr_imm(d, a, n);
                }
            }
            (Op::Sar, Rhs::I(v)) => {
                let n = (v & 0xff).min(31);
                if n == 0 {
                    self.a.mov(false, d, a);
                } else {
                    self.a.asr_imm(d, a, n);
                }
            }
            (Op::Shl | Op::Shr, Rhs::R(m)) => {
                self.a.logic_imm(false, 0, 0, m, 0xff);
                self.a.shiftv(false, if matches!(op, Op::Shl) { 0 } else { 1 }, 1, a, 0);
                self.a.cmp_imm32(0, 32, 2);
                self.a.csel(d, 1, ZR, C::Lo);
            }
            (Op::Sar, Rhs::R(m)) => {
                self.a.logic_imm(false, 0, 0, m, 0xff);
                self.a.movz(false, 1, 31, 0);
                self.a.cmp_imm32(0, 31, 2);
                self.a.csel(0, 0, 1, C::Lo);
                self.a.shiftv(false, 2, d, a, 0);
            }
        }
    }
    /// `1 << (w`m` & 31)` into x3
    fn bit_of(&mut self, m: R) -> R {
        self.a.movz(false, 3, 1, 0);
        self.a.shiftv(false, 0, 3, 3, m);
        3
    }
    fn rhs4(&mut self, rk: u8, rv: u32) -> Rhs {
        match rk {
            0 => Rhs::R(gr(rv as u8)),
            1 => Rhs::I(rv),
            _ => Rhs::R(self.bit_of(gr(rv as u8))),
        }
    }

    // ---------------------------------------------------------------- push / pop
    /// Store `regs` (host registers, ascending addresses) below sp, sp moved down.
    fn push(&mut self, regs: &[R]) {
        let c = regs.len() as u32;
        self.a.add_imm32(S0, GSP, (4 * c).wrapping_neg(), 3);
        let start = self.a.pos();
        self.a.addsub_ext(true, false, false, S1, MEM, S0, 2, 0);
        self.stx(regs, false);
        self.a.mov(false, GSP, S0);
        let end = self.a.pos();
        self.code_check(S0, c);
        let back = self.a.pos();
        self.whole_site(start, end, back, false);
    }
    /// ld/st a run of words at [x17]: pairs, then a single
    fn stx(&mut self, regs: &[R], load: bool) {
        let mut i = 0;
        while i < regs.len() {
            if i + 1 < regs.len() {
                self.a.ldstp(false, load, 2, regs[i], regs[i + 1], S1, 4 * i as i32);
                i += 2;
            } else {
                assert!(self.a.ldst_uimm(2, load as u32, regs[i], S1, 4 * i as u32));
                i += 1;
            }
        }
    }
    /// Load `regs` (ascending addresses) from sp, sp moved up; `jump`: the last is the pc (x4).
    fn pop(&mut self, regs: &[R], jump: bool) {
        let c = regs.len() as u32;
        let start = self.a.pos();
        self.a.addsub_ext(true, false, false, S1, MEM, GSP, 2, 0);
        self.stx(regs, true);
        self.a.add_imm32(GSP, GSP, 4 * c, 3);
        let end = self.a.pos();
        self.whole_site(start, end, end, jump);
    }

    // ---------------------------------------------------------------- special registers, rti
    /// ld/st (size, opc as `ldst_uimm`) at [x`base` + off], x3 as the offset where it does not fit
    fn ldst_off(&mut self, size: u32, opc: u32, t: R, base: R, off: u32) {
        if !self.a.ldst_uimm(size, opc, t, base, off) {
            self.a.movw(3, off);
            self.a.ldst_reg(size, opc, t, base, 3, 3);
        }
    }
    /// The bus's side of an op that may open an interrupt window (`h_window`, a light helper):
    /// precise mode leaves after the op where the next tick came due (`sync_out`, as the escape
    /// did); perf mode's budget runs out with it, so the next checkpoint takes the interrupt.
    fn window(&mut self, kind: u32, stop: Option<usize>) {
        let krem = self.krem();
        self.a.movw(1, krem);
        self.a.movz(false, 2, kind, 0);
        let w = self.g.win;
        self.bl_abs(w);
        if self.precise {
            let s = stop.unwrap_or_else(|| self.exit_after());
            self.cbnz_stub(true, 1, s);
        }
    }

    /// `[--sp] = {sregs}` (upstream's `Fast::PushSregs`): the list in `SREG_LIST` order to
    /// descending addresses, psr = its stored bits | the live flags, then the flags cleared;
    /// pushing reti opens nesting. One site: a stack in I/O runs the whole op through the escape.
    fn push_sregs(&mut self, mask: u32) {
        let o = self.g.cpu;
        let bits: Vec<u32> = (0..10).filter(|i| mask >> i & 1 != 0).collect();
        let c = bits.len() as u32;
        if c == 0 {
            self.window(WIN_WINDOW, None);
            return;
        }
        self.a.ldr_x(0, CTX, 232);
        self.a.add_imm32(S0, GSP, (4 * c).wrapping_neg(), 3);
        let start = self.a.pos();
        self.a.addsub_ext(true, false, false, S1, MEM, S0, 2, 0);
        for (k, &i) in bits.iter().enumerate() {
            let off = 4 * (c - 1 - k as u32);
            let v = match i {
                SR_RETS => RETS,
                SR_SSP => {
                    self.ldst_off(2, 1, 1, 0, o.ssp);
                    1
                }
                SR_USP => {
                    self.ldst_off(2, 1, 1, 0, o.usp);
                    1
                }
                SR_PSR => {
                    self.ldst_off(2, 1, 1, 0, o.sreg + 20);
                    self.a.logic_imm(false, 0, 1, 1, !0xfu32 as u64);
                    self.a.ldr_w(2, CTX, O_FLAGS);
                    self.a.logic_reg(false, 1, false, 1, 1, 2, 0, 0);
                    1
                }
                // sr4, retx, rete, reti: stored (`sreg_index`)
                _ => {
                    let idx = match i {
                        4 => 6,
                        6 => 2,
                        7 => 3,
                        _ => 1,
                    };
                    self.ldst_off(2, 1, 1, 0, o.sreg + 4 * idx);
                    1
                }
            };
            assert!(self.a.ldst_uimm(2, 0, v, S1, off));
        }
        // (in the site, after its stores: only a store faults, and then the whole op runs again)
        if mask & 1 << SR_RETI != 0 {
            self.a.movz(false, 1, 1, 0);
            self.ldst_off(0, 0, 1, 0, o.nest_ok);
        }
        if mask & 1 << SR_PSR != 0 {
            // pushing psr clears its flags (an FM-1)
            self.a.str_w(ZR, CTX, O_FLAGS);
        }
        self.a.mov(false, GSP, S0);
        let end = self.a.pos();
        // (precise: the bus looks for a pending interrupt as upstream's op does; perf: only
        // pushing reti can open a window, nesting)
        let win = self.precise || dbg_sw(2) || mask & 1 << SR_RETI != 0;
        self.win_smc = win;
        self.code_check(S0, c);
        self.win_smc = false;
        let back = self.a.pos();
        self.whole_site(start, end, back, false);
        if win {
            self.window(WIN_WINDOW, None);
        }
    }

    /// `{sregs} = [sp++]` (upstream's `Fast::PopSregs`): the list in reverse `SREG_LIST` order from
    /// ascending addresses; psr sets the flags; icfg the global enable; popping reti closes
    /// nesting. One site, whose stores are idempotent: a load that faults half-way runs the whole
    /// op again through the escape, from the same sp.
    fn pop_sregs(&mut self, mask: u32) {
        let o = self.g.cpu;
        let bits: Vec<u32> = (0..10).rev().filter(|i| mask >> i & 1 != 0).collect();
        let c = bits.len() as u32;
        self.a.ldr_x(0, CTX, 232);
        if mask & 1 << SR_RETI != 0 {
            self.ldst_off(0, 0, ZR, 0, o.nest_ok);
        }
        if c > 0 {
            let start = self.a.pos();
            self.a.addsub_ext(true, false, false, S1, MEM, GSP, 2, 0);
            for (k, &i) in bits.iter().enumerate() {
                let t = if i == SR_RETS { RETS } else { 1 };
                assert!(self.a.ldst_uimm(2, 1, t, S1, 4 * k as u32));
                match i {
                    SR_RETS => {
                        self.a.logic_imm(false, 0, RETS, RETS, RETS_MASK as u64);
                    }
                    SR_SSP => self.ldst_off(2, 0, 1, 0, o.ssp),
                    SR_USP => self.ldst_off(2, 0, 1, 0, o.usp),
                    SR_ICFG => {
                        // `set_icfg`: stored, and bit 9 the global enable
                        self.ldst_off(2, 0, 1, 0, o.sreg);
                        self.a.bfx(false, 2, 1, 9, 1);
                        let ie = self.g.ie_off;
                        self.ldst_off(0, 0, 2, 0, ie);
                    }
                    SR_PSR => {
                        self.ldst_off(2, 0, 1, 0, o.sreg + 20);
                        self.a.logic_imm(false, 0, 2, 1, 0xf);
                        self.a.str_w(2, CTX, O_FLAGS);
                    }
                    _ => {
                        let idx = match i {
                            4 => 6,
                            6 => 2,
                            7 => 3,
                            _ => 1,
                        };
                        self.ldst_off(2, 0, 1, 0, o.sreg + 4 * idx);
                    }
                }
            }
            self.a.add_imm32(GSP, GSP, 4 * c, 3);
            let end = self.a.pos();
            self.whole_site(start, end, end, false);
        }
        // (perf: only icfg can open a window, by the global enable; the checkpoint right after
        // takes the interrupt then)
        if self.precise {
            self.window(WIN_WINDOW, None);
        } else if mask & 1 << SR_ICFG != 0 {
            self.window(WIN_WINDOW, None);
            let adj = self.after();
            let next = self.cur.next;
            let s = self.stub(Stub::Event { target: Some(next), t: 0, adj });
            let p = self.a.pos();
            self.a.tbz(true, BUD, 63, 0);
            self.to_stub(p, s);
        }
    }

    /// `rti` (upstream's `Fast::Rti`): the interrupt level ends; back to user mode when the
    /// interrupt came from there (or with none in progress); nesting open again only inside an
    /// outer ISR; on at reti through the lookup table (the interrupt was no call: the
    /// return-address stack has no entry for it). Then the bus's `service`.
    fn rti(&mut self) {
        let o = self.g.cpu;
        self.a.ldr_x(0, CTX, 232);
        self.ldst_off(3, 1, 1, 0, o.levels_len);
        let p_none = self.a.pos();
        self.a.cbz(true, false, 1, 0);
        self.a.addsub_imm(true, true, false, 1, 1, 1, false);
        self.ldst_off(3, 0, 1, 0, o.levels_len);
        // nest_ok = levels left
        self.a.addsub_imm(true, false, true, ZR, 1, 0, false);
        self.a.cset(2, C::Ne);
        self.ldst_off(0, 0, 2, 0, o.nest_ok);
        // to user mode: user_irq's bit for the depth left (31 at most)
        self.a.cmp_imm32(1, 31, 2);
        self.a.movz(false, 2, 31, 0);
        self.a.csel(2, 1, 2, C::Lo);
        self.ldst_off(2, 1, S0, 0, o.user_irq);
        self.a.shiftv(false, 1, S0, S0, 2);
        let p_sup = self.a.pos();
        self.a.tbz(false, S0, 0, 0);
        let p_user = self.a.pos();
        self.a.b(0);
        // no level in progress: user mode, nesting closed
        let none = self.a.pos();
        self.a.fix(p_none, none);
        self.ldst_off(0, 0, ZR, 0, o.nest_ok);
        let user = self.a.pos();
        self.a.fix(p_user, user);
        self.ldst_off(0, 1, 2, 0, o.user);
        let p_was = self.a.pos();
        self.a.cbz(false, true, 2, 0);
        self.ldst_off(2, 0, GSP, 0, o.ssp);
        self.ldst_off(2, 1, GSP, 0, o.usp);
        self.a.movz(false, 2, 1, 0);
        self.ldst_off(0, 0, 2, 0, o.user);
        let done = self.a.pos();
        self.a.fix(p_sup, done);
        self.a.fix(p_was, done);
        // reti (`sreg_index`)
        self.ldst_off(2, 1, S2, 0, o.sreg + 4);
        let reason = R_STOP | if self.glue_now { MID_GLUE } else { 0 };
        let adj = self.after();
        let s = self.stub(Stub::ExitReg { r: S2, reason, adj });
        self.window(WIN_RTI, Some(s));
        self.indirect(S2);
    }

    // ---------------------------------------------------------------- one op
    fn op(&mut self, f: Fast) -> u8 {
        if !native(&f) {
            return self.escape(f);
        }
        if self.swap_head.is_some() && matches!(f, Fast::PushSregs { .. } | Fast::PopSregs { .. }) {
            // (never a swap's tail in the corpus: the escape keeps it simple)
            return self.escape(f);
        }
        if self.exact_now {
            self.exact_op(f);
            return CL_ALU;
        }
        let exact = self.precise || dbg_sw(0) || self.flags_now;
        if exact && matches!(f, Fast::AddC { .. }) {
            // (the flags helper would run it first: the C it reads would be its own)
            return self.escape(f);
        }
        if exact && f.sets_flags() && !matches!(f, Fast::Swap { .. } | Fast::PushSregs { .. } | Fast::PopSregs { .. }) {
            // precise mode keeps the flags as upstream's interpreter has them (`exec_fast` on a
            // copy of the registers, in Rust)
            let d = self.desc();
            self.a.movw(1, d);
            let fl = self.g.flags;
            self.bl_abs(fl);
        }
        let next = self.cur.next;
        let base = |b: Base| match b {
            Base::Reg(r) => gr(r),
            Base::Sp => GSP,
        };
        match f {
            Fast::Nop => CL_OTHER,
            Fast::Mov { d, s } => {
                self.a.mov(false, gr(d), gr(s));
                CL_MOV
            }
            Fast::MovI { d, v } => {
                self.a.movw(gr(d), v);
                CL_MOV
            }
            Fast::Alu3 { d, a, b, op } => {
                self.alu(op, gr(d), gr(a), Rhs::R(gr(b)));
                CL_ALU
            }
            Fast::Alu3I { d, a, v, op } => {
                self.alu(op, gr(d), gr(a), Rhs::I(v));
                CL_ALU
            }
            Fast::Alu2 { d, b, op } => {
                self.alu(op, gr(d), gr(d), Rhs::R(gr(b)));
                CL_ALU
            }
            Fast::Alu2I { d, v, op } => {
                self.alu(op, gr(d), gr(d), Rhs::I(v));
                CL_ALU
            }
            Fast::A4 { d, s, op, rk, rv } => {
                let r = self.rhs4(rk, rv);
                self.alu(op, gr(d), gr(s), r);
                CL_ALU
            }
            Fast::AddRI { d, s, v } => {
                self.a.add_imm32(gr(d), gr(s), v, 2);
                CL_ALU
            }
            Fast::ShlI { d, s, n } => {
                self.alu(Op::Shl, gr(d), gr(s), Rhs::I((n & 31) as u32));
                CL_ALU
            }
            Fast::SarI { d, s, n } => {
                self.alu(Op::Sar, gr(d), gr(s), Rhs::I((n & 31) as u32));
                CL_ALU
            }
            Fast::MinMax { d, a, b, kind } => {
                self.a.cmp(gr(a), gr(b));
                let c = match kind {
                    0 => C::Lt,
                    1 => C::Gt,
                    2 => C::Lo,
                    _ => C::Hi,
                };
                self.a.csel(gr(d), gr(a), gr(b), c);
                CL_ALU
            }
            Fast::Div { d, a, b, k } => {
                let (ra, rb) = (gr(a), gr(b));
                match k {
                    0 => self.a.sdiv(gr(d), ra, rb),
                    1 => self.a.udiv(gr(d), ra, rb),
                    _ => {
                        if k == 2 { self.a.sdiv(0, ra, rb) } else { self.a.udiv(0, ra, rb) }
                        self.a.msub(false, 0, 0, rb, ra);
                        self.a.cmp_imm32(rb, 0, 2);
                        self.a.csel(gr(d), 0, ZR, C::Ne);
                    }
                }
                CL_ALU
            }
            Fast::Un { d, s, k } => {
                let (rd, rs) = (gr(d), gr(s));
                match k {
                    0 => self.a.mvn(rd, rs),
                    1 => self.a.sub(rd, ZR, rs),
                    2 => {
                        // saturating abs: abs(0x80000000) = 0x7fffffff
                        self.a.cmp_imm32(rs, 0, 2);
                        self.a.csel_k(false, 1, 1, 0, rs, rs, C::Ge);
                        self.a.movn(false, 1, 0x8000, 1);
                        self.a.cmp_imm32(0, 0, 2);
                        self.a.csel(rd, 0, 1, C::Ge);
                    }
                    3 => self.a.rev(rd, rs),
                    _ => self.a.clz(rd, rs),
                }
                CL_ALU
            }
            Fast::Ext { d, s, part, signed } => {
                match (part, signed) {
                    (0, sg) => self.a.bfx(sg, gr(d), gr(s), 0, 8),
                    (1, sg) => self.a.bfx(sg, gr(d), gr(s), 0, 16),
                    (_, false) => self.a.lsr_imm(gr(d), gr(s), 16),
                    (_, true) => self.a.asr_imm(gr(d), gr(s), 16),
                }
                CL_BITS
            }
            Fast::BitExt { d, s, p, l, signed } => {
                let (p, l) = (p as u32 & 31, l as u32 & 31);
                if l == 0 {
                    self.a.movz(false, gr(d), 0, 0);
                } else if p + l <= 32 {
                    self.a.bfx(signed, gr(d), gr(s), p, l);
                } else {
                    self.a.lsr_imm(gr(d), gr(s), p);
                }
                CL_BITS
            }
            Fast::BitIns { d, s, p, l } => {
                let (p, l) = (p as u32 & 31, l as u32 & 31);
                if l != 0 {
                    self.a.bfi(gr(d), gr(s), p, l.min(32 - p));
                }
                CL_BITS
            }
            Fast::Mov2 { dh, dl, sh, sl } => {
                if gr(dh) == gr(sl) {
                    self.a.mov(false, 0, gr(sl));
                    self.a.mov(false, gr(dh), gr(sh));
                    self.a.mov(false, gr(dl), 0);
                } else {
                    self.a.mov(false, gr(dh), gr(sh));
                    self.a.mov(false, gr(dl), gr(sl));
                }
                CL_MOV
            }
            Fast::Mov2I { dh, dl, v } => {
                self.a.movw(gr(dl), v);
                self.a.movw(gr(dh), ((v as i32) >> 31) as u32);
                CL_MOV
            }
            Fast::SpAdd { v } => {
                self.a.add_imm32(GSP, GSP, v, 2);
                CL_SP
            }
            Fast::SpFromR { s } => {
                self.a.mov(false, GSP, gr(s));
                CL_SP
            }
            Fast::RFromSp { d, v } => {
                self.a.add_imm32(gr(d), GSP, v, 2);
                CL_SP
            }
            // ---- memory
            Fast::Ld { d, b, off, w, signed } => {
                let a = self.ea(base(b), off, w);
                self.load(w, signed, gr(d), a);
                CL_LD
            }
            Fast::LdW { d, b, off } => {
                let a = self.ea(gr(b), off, 4);
                self.load(4, false, gr(d), a);
                CL_LD
            }
            Fast::LdWSp { d, off } => {
                let a = self.ea(GSP, off, 4);
                self.load(4, false, gr(d), a);
                CL_LD
            }
            Fast::LdBu { d, b, off } => {
                let a = self.ea(gr(b), off, 1);
                self.load(1, false, gr(d), a);
                CL_LD
            }
            Fast::St { s, b, off, w } => {
                let a = self.ea(base(b), off, w);
                self.store(w, gr(s), a);
                CL_ST
            }
            Fast::StW { s, b, off } => {
                let a = self.ea(gr(b), off, 4);
                self.store(4, gr(s), a);
                CL_ST
            }
            Fast::StWSp { s, off } => {
                let a = self.ea(GSP, off, 4);
                self.store(4, gr(s), a);
                CL_ST
            }
            Fast::LdIdx { d, b, i, sh, w, signed } => {
                self.a.addsub_reg(false, false, false, S0, gr(b), gr(i), 0, sh as u32 & 31);
                let a = self.ea(S0, 0, w);
                self.load(w, signed, gr(d), a);
                CL_LD
            }
            Fast::StIdx { s, b, i, sh, w } => {
                self.a.addsub_reg(false, false, false, S0, gr(b), gr(i), 0, sh as u32 & 31);
                let a = self.ea(S0, 0, w);
                self.store(w, gr(s), a);
                CL_ST
            }
            // (ops with instructions after their access: one site whose slow path is the whole op,
            // so a stop or a code write is seen at the op's end, never half-way)
            Fast::Rmw { b, w, op, off, v } => {
                let a = self.ea(gr(b), off, w);
                let (size, _) = ld_kind(w, false);
                if let RmwOp::Mov = op {
                    self.a.movw(S2, v);
                }
                let start = self.a.pos();
                if !matches!(op, RmwOp::Mov) {
                    self.a.ldst_reg(size, 1, S2, MEM, a, 2);
                    match op {
                        RmwOp::Or => self.alu(Op::Or, S2, S2, Rhs::I(v)),
                        RmwOp::And => self.alu(Op::And, S2, S2, Rhs::I(v)),
                        RmwOp::Xor => self.alu(Op::Xor, S2, S2, Rhs::I(v)),
                        RmwOp::Add => self.alu(Op::Add, S2, S2, Rhs::I(v)),
                        _ => self.alu(Op::Sub, S2, S2, Rhs::I(v)),
                    }
                }
                self.a.ldst_reg(st_size(w), 0, S2, MEM, a, 2);
                let end = self.a.pos();
                self.code_check(a, 1);
                let back = self.a.pos();
                let code = match op {
                    RmwOp::Mov => RMW_MOV,
                    RmwOp::Or => rmw_code(Op::Or),
                    RmwOp::And => rmw_code(Op::And),
                    RmwOp::Xor => rmw_code(Op::Xor),
                    RmwOp::Add => rmw_code(Op::Add),
                    RmwOp::Sub => rmw_code(Op::Sub),
                };
                self.rmw_site(start, end, back, a, RmwRhs::I(v), code, w);
                CL_RMW
            }
            Fast::MemA4 { b, off, op, rk, rv } => {
                let a = self.ea(gr(b), off as u32, 4);
                let start = self.a.pos();
                self.a.ldst_reg(2, 1, S2, MEM, a, 2);
                let r = self.rhs4(rk, rv);
                self.alu(op, S2, S2, r);
                self.a.ldst_reg(2, 0, S2, MEM, a, 2);
                let end = self.a.pos();
                self.code_check(a, 1);
                let back = self.a.pos();
                let rhs = match rk {
                    0 => RmwRhs::R(gr(rv as u8)),
                    1 => RmwRhs::I(rv),
                    _ => RmwRhs::Bit(gr(rv as u8)),
                };
                self.rmw_site(start, end, back, a, rhs, rmw_code(op), 4);
                CL_RMW
            }
            Fast::LdPost { d, b, w, signed, inc } => {
                let a = self.ea(gr(b), 0, w);
                let (size, opc) = ld_kind(w, signed);
                let start = self.a.pos();
                self.a.ldst_reg(size, opc, gr(d), MEM, a, 2);
                self.a.add_imm32(gr(b), gr(b), inc, 2);
                let end = self.a.pos();
                self.whole_site(start, end, end, false);
                CL_INC
            }
            Fast::StPost { s, b, w, inc } => {
                let a = self.ea(gr(b), 0, w);
                let start = self.a.pos();
                self.a.ldst_reg(st_size(w), 0, gr(s), MEM, a, 2);
                self.a.lsr_imm(S1, a, 2);
                self.a.add_imm32(gr(b), gr(b), inc, 2);
                let end = self.a.pos();
                self.code_test(S1);
                let back = self.a.pos();
                self.whole_site(start, end, back, false);
                CL_INC
            }
            Fast::LdPre { d, b, i, w, signed, inc } => {
                if i < 16 { self.a.add(gr(b), gr(b), gr(i)) } else { self.a.add_imm32(gr(b), gr(b), inc, 2) }
                let a = self.ea(gr(b), 0, w);
                self.load(w, signed, gr(d), a);
                CL_INC
            }
            Fast::StPre { s, b, i, w, inc } => {
                if i < 16 { self.a.add(gr(b), gr(b), gr(i)) } else { self.a.add_imm32(gr(b), gr(b), inc, 2) }
                let a = self.ea(gr(b), 0, w);
                self.store(w, gr(s), a);
                CL_INC
            }
            Fast::LdPostR { d, b, i, w, signed } => {
                self.a.mov(false, S2, gr(i));
                let a = self.ea(gr(b), 0, w);
                let (size, opc) = ld_kind(w, signed);
                let start = self.a.pos();
                self.a.ldst_reg(size, opc, gr(d), MEM, a, 2);
                self.a.add(gr(b), gr(b), S2);
                let end = self.a.pos();
                self.whole_site(start, end, end, false);
                CL_INC
            }
            Fast::StPostR { s, b, i, w } => {
                let a = self.ea(gr(b), 0, w);
                let start = self.a.pos();
                self.a.ldst_reg(st_size(w), 0, gr(s), MEM, a, 2);
                self.a.lsr_imm(S1, a, 2);
                self.a.add(gr(b), gr(b), gr(i));
                let end = self.a.pos();
                self.code_test(S1);
                let back = self.a.pos();
                self.whole_site(start, end, back, false);
                CL_INC
            }
            Fast::LdPair { p, b, off } => {
                let lo = 2 * (p & 7);
                self.a.add_imm32(S0, base(b), off, 3);
                if off == 0 {
                    self.a.mov(false, S0, base(b));
                }
                let start = self.a.pos();
                self.a.addsub_ext(true, false, false, S1, MEM, S0, 2, 0);
                self.a.ldstp(false, true, 2, gr(lo), gr(lo + 1), S1, 0);
                let end = self.a.pos();
                self.whole_site(start, end, end, false);
                CL_PAIR
            }
            Fast::StPair { p, b, off } => {
                let lo = 2 * (p & 7);
                self.a.add_imm32(S0, base(b), off, 3);
                if off == 0 {
                    self.a.mov(false, S0, base(b));
                }
                let start = self.a.pos();
                self.a.addsub_ext(true, false, false, S1, MEM, S0, 2, 0);
                self.a.ldstp(false, false, 2, gr(lo), gr(lo + 1), S1, 0);
                let end = self.a.pos();
                self.code_check(S0, 2);
                let back = self.a.pos();
                self.whole_site(start, end, back, false);
                CL_PAIR
            }
            Fast::PushRet => {
                self.a.add_imm32(GSP, GSP, 4u32.wrapping_neg(), 2);
                self.store(4, RETS, GSP);
                CL_PUSH
            }
            Fast::PopRets => {
                let start = self.a.pos();
                self.a.ldst_reg(2, 1, RETS, MEM, GSP, 2);
                self.a.logic_imm(false, 0, RETS, RETS, 0x07ff_fffe);
                self.a.add_imm32(GSP, GSP, 4, 2);
                let end = self.a.pos();
                self.whole_site(start, end, end, false);
                CL_PUSH
            }
            Fast::PushRets { n } => {
                let n = n as i32;
                let (top, bot) = (n.max(3), n.min(4));
                let mut regs: Vec<R> = (bot..=top).map(|r| gr(r as u8)).collect();
                regs.push(RETS);
                self.push(&regs);
                CL_PUSH
            }
            Fast::PushRegs { mask } => {
                let regs: Vec<R> = (0..16).filter(|r| mask >> r & 1 != 0).map(|r| gr(r as u8)).collect();
                if !regs.is_empty() {
                    self.push(&regs);
                }
                CL_PUSH
            }
            Fast::PushMask { mask } => {
                let mut regs: Vec<R> = (0..16).filter(|r| mask >> r & 1 != 0).map(|r| gr(r as u8)).collect();
                regs.push(RETS);
                self.push(&regs);
                CL_PUSH
            }
            Fast::PopRegs { mask } => {
                let regs: Vec<R> = (0..16).filter(|r| mask >> r & 1 != 0).map(|r| gr(r as u8)).collect();
                if !regs.is_empty() {
                    self.pop(&regs, false);
                }
                CL_PUSH
            }
            Fast::IcfgRd { d } => {
                // (M2d) `Cpu::icfg`: the stored word without bits 0-9, the levels in service as
                // a mask (none here: inside an interrupt, the escape), the global enable as bit 9
                let o = self.g.cpu;
                self.a.ldr_x(0, CTX, 232);
                self.ldst_off(3, 1, 1, 0, o.levels_len);
                let p_esc = self.a.pos();
                self.a.cbz(true, true, 1, 0);
                let rd = gr(d & 15);
                self.ldst_off(2, 1, 1, 0, o.sreg);
                let ie = self.g.ie_off;
                self.ldst_off(0, 1, 2, 0, ie);
                self.a.movw(0, 0x2ff);
                self.a.logic_reg(false, 0, true, 1, 1, 0, 0, 0);
                self.a.logic_reg(false, 1, false, rd, 1, 2, 0, 9);
                let p_done = self.a.pos();
                self.a.b(0);
                let here = self.a.pos();
                self.a.fix(p_esc, here);
                self.escape(f);
                let here = self.a.pos();
                self.a.fix(p_done, here);
                CL_OTHER
            }
            Fast::IcfgWr { s: rs } => {
                // (M2d) `set_icfg` (stored, bit 9 the global enable), then the bus's window as
                // upstream's op opens it (`irq_window_if`), as a popped icfg
                let o = self.g.cpu;
                let v = gr(rs & 15);
                self.a.ldr_x(0, CTX, 232);
                self.ldst_off(2, 0, v, 0, o.sreg);
                self.a.bfx(false, 2, v, 9, 1);
                let ie = self.g.ie_off;
                self.ldst_off(0, 0, 2, 0, ie);
                self.window(WIN_WINDOW, None);
                CL_OTHER
            }
            Fast::BlockMove { base: b, mask, store, post, down } => {
                // (M2d) the words from the first address up, the base after them (`native`: never
                // a load into the base)
                let regs: Vec<R> = (0..16).filter(|r| mask >> r & 1 != 0).map(|r| gr(r as u8)).collect();
                let n = regs.len() as u32;
                let rb = gr(b & 15);
                if down {
                    self.a.add_imm32(S0, rb, (4 * n).wrapping_neg(), 3);
                } else {
                    self.a.mov(false, S0, rb);
                }
                let start = self.a.pos();
                self.a.addsub_ext(true, false, false, S1, MEM, S0, 2, 0);
                self.stx(&regs, !store);
                if post {
                    if down {
                        self.a.mov(false, rb, S0);
                    } else {
                        self.a.add_imm32(rb, S0, 4 * n, 3);
                    }
                }
                let end = self.a.pos();
                if store {
                    self.code_check(S0, n);
                    let back = self.a.pos();
                    self.whole_site(start, end, back, false);
                } else {
                    self.whole_site(start, end, end, false);
                }
                CL_PUSH
            }
            // ---- control (the block's last op)
            Fast::PopRet => {
                let start = self.a.pos();
                self.a.ldst_reg(2, 1, S2, MEM, GSP, 2);
                self.a.add_imm32(GSP, GSP, 4, 2);
                let end = self.a.pos();
                self.whole_site(start, end, end, true);
                self.ret_to(S2);
                CL_RET
            }
            Fast::PopPc { n } => {
                let n = n as i32;
                let (top, bot) = (n.max(3), n.min(4));
                let mut regs: Vec<R> = (bot..=top).map(|r| gr(r as u8)).collect();
                regs.push(S2);
                self.pop(&regs, true);
                self.ret_to(S2);
                CL_RET
            }
            Fast::PopMask { mask } => {
                let mut regs: Vec<R> = (0..16).filter(|r| mask >> r & 1 != 0).map(|r| gr(r as u8)).collect();
                regs.push(S2);
                self.pop(&regs, true);
                self.ret_to(S2);
                CL_RET
            }
            Fast::Rts => {
                self.ret_to(RETS);
                CL_RET
            }
            Fast::Goto { target } => {
                self.goto(target);
                CL_BR
            }
            Fast::Call { target } => {
                self.a.movw(RETS, next);
                let adr = self.ras_push();
                self.checkpoint(target);
                self.link_slot(target, None);
                let cont = self.a.pos();
                self.a.code[adr] = adr_word(S0, (cont - adr) as i32 * 4);
                self.link_slot(next, None);
                CL_CALL
            }
            Fast::CallR { r } => {
                let t = gr(r);
                self.a.movw(RETS, next);
                let adr = self.ras_push();
                // (the lookup jumps: its miss stub and the table; then the continuation slot)
                self.checkpoint_reg(t);
                self.lookup(t);
                let cont = self.a.pos();
                self.a.code[adr] = adr_word(S0, (cont - adr) as i32 * 4);
                self.link_slot(next, None);
                CL_CALL
            }
            Fast::GotoR { r } => {
                self.indirect(gr(r));
                CL_IND
            }
            Fast::BrI { a, v, cond, target } if fcond_c(cond).is_some() => {
                self.a.fmov_sw(0, gr(a));
                self.a.movw(2, v);
                self.a.fmov_sw(1, 2);
                self.a.fcmp(0, 1);
                self.cond_exit(CondBr::B(fcond_c(cond).unwrap()), target);
                CL_BR
            }
            Fast::BrR { a, b, cond, target } if fcond_c(cond).is_some() => {
                self.a.fmov_sw(0, gr(a));
                self.a.fmov_sw(1, gr(b));
                self.a.fcmp(0, 1);
                self.cond_exit(CondBr::B(fcond_c(cond).unwrap()), target);
                CL_BR
            }
            Fast::BrI { a, v, cond, target } => {
                let c = cond_c(cond).unwrap();
                if v == 0 && matches!(cond, Cond::Eq | Cond::Ne) {
                    self.cond_exit(CondBr::Cbz { nz: matches!(cond, Cond::Ne), r: gr(a) }, target);
                } else {
                    self.a.cmp_imm32(gr(a), v, 2);
                    self.cond_exit(CondBr::B(c), target);
                }
                CL_BR
            }
            Fast::BrIEq { a, v, target } | Fast::BrINe { a, v, target } => {
                let ne = matches!(f, Fast::BrINe { .. });
                if v == 0 {
                    self.cond_exit(CondBr::Cbz { nz: ne, r: gr(a) }, target);
                } else {
                    self.a.cmp_imm32(gr(a), v, 2);
                    self.cond_exit(CondBr::B(if ne { C::Ne } else { C::Eq }), target);
                }
                CL_BR
            }
            Fast::BrR { a, b, cond, target } => {
                self.a.cmp(gr(a), gr(b));
                self.cond_exit(CondBr::B(cond_c(cond).unwrap()), target);
                CL_BR
            }
            Fast::DecBr { r, cond, v, target } => {
                self.a.add_imm32(gr(r), gr(r), u32::MAX, 2);
                if v == 0 && matches!(cond, Cond::Eq | Cond::Ne) {
                    self.cond_exit(CondBr::Cbz { nz: matches!(cond, Cond::Ne), r: gr(r) }, target);
                } else {
                    self.a.cmp_imm32(gr(r), v, 2);
                    self.cond_exit(CondBr::B(cond_c(cond).unwrap()), target);
                }
                CL_BR
            }
            Fast::BitBr { r, mk, ne, mv, target } => {
                let rr = gr(r);
                if mk == 1 && mv.count_ones() == 1 {
                    self.cond_exit(CondBr::Tbz { nz: ne, r: rr, bit: mv.trailing_zeros() }, target);
                } else if mk == 1 && mv == 0 {
                    // (r & 0) != 0 never: taken iff !ne
                    if !ne {
                        self.goto(target);
                    } else {
                        self.link_slot(next, None);
                    }
                } else {
                    match mk {
                        0 => self.a.tst(rr, gr(mv as u8)),
                        1 => {
                            if !self.a.logic_imm(false, 3, ZR, rr, mv as u64) {
                                self.a.movw(2, mv);
                                self.a.tst(rr, 2);
                            }
                        }
                        _ => {
                            let m = self.bit_of(gr(mv as u8));
                            self.a.tst(rr, m);
                        }
                    }
                    self.cond_exit(CondBr::B(if ne { C::Ne } else { C::Eq }), target);
                }
                CL_BR
            }
            Fast::FOp { d, a, b, op } => {
                let (rd, ra, rb) = (gr(d), gr(a), gr(b));
                match op {
                    5 | 6 => {
                        // (M2d) fmin / fmax as an FM-1 (upstream's `fminmax`): a NaN loses to a
                        // number, of two NaNs b; equal: a | b for fmin, a & b for fmax (the
                        // zeros' signs; equal numbers otherwise have the same bits)
                        let max = op == 6;
                        self.a.fmov_sw(0, ra);
                        self.a.fmov_sw(1, rb);
                        self.a.fcmp(0, 0);
                        self.a.csel(0, rb, ra, C::Vs);
                        self.a.fcmp(0, 1);
                        self.a.logic_reg(false, if max { 0 } else { 1 }, false, 1, ra, rb, 0, 0);
                        self.a.csel(1, if max { rb } else { ra }, 1, C::Mi);
                        self.a.csel(1, if max { ra } else { rb }, 1, C::Gt);
                        self.a.csel(rd, 0, 1, C::Vs);
                    }
                    0..=3 | 7 | 8 => {
                        self.a.fmov_sw(0, ra);
                        self.a.fmov_sw(1, rb);
                        match op {
                            7 | 8 => {
                                // acc ± x * y, rounded twice (not fused), as upstream's f32 code
                                self.a.fmov_sw(2, rd);
                                self.a.farith(2, 0, 0, 1);
                                self.a.farith(if op == 7 { 0 } else { 1 }, 0, 2, 0);
                            }
                            _ => self.a.farith(op as u32, 0, 0, 1),
                        }
                        // every NaN is 0x7f800001 (an FM-1)
                        self.a.fmov_ws(0, 0);
                        self.a.fcmp(0, 0);
                        self.a.movw(1, 0x7f80_0001);
                        self.a.csel(rd, 1, 0, C::Vs);
                    }
                    0x8f | 0x9f => {
                        self.a.cvtf(op == 0x9f, 0, ra);
                        self.a.fmov_ws(rd, 0);
                    }
                    _ => {
                        let k = (op >> 4) as u32;
                        self.a.fmov_sw(0, ra);
                        match k {
                            0..=7 => {
                                let uns = k >= 4;
                                self.a.fcvt(k & 3, uns, 0, 0);
                                // a NaN: the infinity of its sign, as the range's end
                                self.a.asr_imm(1, ra, 31);
                                if uns {
                                    self.a.mvn(1, 1);
                                } else {
                                    self.a.logic_imm(false, 2, 1, 1, 0x7fff_ffff);
                                }
                            }
                            _ => {
                                self.a.frint(k & 3, 1, 0);
                                self.a.fmov_ws(0, 1);
                                // a NaN: its sign | 0x7fc00000
                                self.a.logic_imm(false, 0, 1, ra, 0x8000_0000);
                                self.a.logic_imm(false, 1, 1, 1, 0x7fc0_0000);
                            }
                        }
                        self.a.fcmp(0, 0);
                        self.a.csel(rd, 1, 0, C::Vs);
                    }
                }
                CL_ALU
            }
            Fast::Raw { route: 22, raw } => {
                let (d, x) = (gr((raw >> 28) as u8), gr((raw >> 24) as u8));
                match (raw >> 22) & 3 {
                    0 => self.a.rev(d, x),
                    1 => self.a.rev16(d, x),
                    _ => {
                        self.a.rev16(0, x);
                        self.a.bfx(true, d, 0, 0, 16);
                    }
                }
                CL_ALU
            }
            Fast::Raw { route: 21, raw } => {
                self.pair_op(raw);
                CL_ALU
            }
            Fast::Raw { route: 39, raw } => {
                // (M2c) rD = rA +|- rB, saturated (signed; no flags): on overflow the result takes
                // the sign of rA, MIN or MAX
                let (d, a, b) = (gr((raw >> 28) as u8 & 15), gr((raw >> 20) as u8 & 15), gr((raw >> 24) as u8 & 15));
                self.a.addsub_reg(false, raw & 0x8_0000 != 0, true, 0, a, b, 0, 0);
                self.a.asr_imm(1, a, 31);
                assert!(self.a.logic_imm(false, 2, 1, 1, 0x7fff_ffff));
                self.a.csel(d, 1, 0, C::Vs);
                CL_ALU
            }
            Fast::Raw { route: 41, raw } => {
                // (M2c) the min / max form only (`native`): rD = min|max(rA, rB), signed or not
                debug_assert!(dsp_minmax(raw));
                let (d, a, b) = (gr((raw >> 28) as u8 & 15), gr((raw >> 20) as u8 & 15), gr((raw >> 24) as u8 & 15));
                let c = match (raw & 1 != 0, (raw >> 16) & 1 != 0) {
                    (false, true) => C::Gt,
                    (false, false) => C::Hi,
                    (true, true) => C::Lt,
                    (true, false) => C::Lo,
                };
                self.a.cmp(a, b);
                self.a.csel(d, a, b, c);
                CL_ALU
            }
            Fast::AddC { d, a, b, sub } => {
                // d = a + b + C, or a + ~b + C (perf mode: the flags it sets are never read, or
                // upstream had marked it careful)
                self.a.ldr_w(0, CTX, O_FLAGS);
                self.a.bfx(false, 0, 0, 1, 1);
                self.a.logic_reg(false, 1, sub, 1, ZR, gr(b), 0, 0);
                self.a.add(1, gr(a), 1);
                self.a.add(gr(d), 1, 0);
                CL_ALU
            }
            #[cfg(feature = "h1core")]
            Fast::PsrRd { d } => {
                // psr = its stored bits | the live flags (`Cpu::psr`)
                let o = self.g.cpu;
                self.a.ldr_x(0, CTX, 232);
                self.ldst_off(2, 1, 1, 0, o.sreg + 20);
                self.a.logic_imm(false, 0, 1, 1, !0xfu32 as u64);
                self.a.ldr_w(2, CTX, O_FLAGS);
                self.a.logic_reg(false, 1, false, gr(d), 1, 2, 0, 0);
                CL_ALU
            }
            Fast::Raw { route: 27, raw } => {
                // {rets, rN..rB} = [sp++]
                let n = (raw & 0xf) as i32;
                let mut regs: Vec<R> = (n.min(4)..=n.max(3)).map(|r| gr(r as u8)).collect();
                regs.push(RETS);
                self.pop(&regs, false);
                self.a.logic_imm(false, 0, RETS, RETS, 0x07ff_fffe);
                CL_PUSH
            }
            Fast::Raw { route: 155, raw } => {
                // {rets, registers of mask} = [sp++]
                let mask = (raw >> 16) & 0xffff;
                let mut regs: Vec<R> = (0..16).filter(|r| mask >> r & 1 != 0).map(|r| gr(r as u8)).collect();
                regs.push(RETS);
                self.pop(&regs, false);
                self.a.logic_imm(false, 0, RETS, RETS, 0x07ff_fffe);
                CL_PUSH
            }
            Fast::SetIe { on: false } => {
                if !self.precise && !self.prev_glue && self.swap_head.is_none() && self.pred.is_none() && !dbg_sw(5)
                    && self.nops - self.k < 4096
                {
                    // (M2c) an event due before a cli: the checkpoint first, so that an interrupt
                    // due by now is taken before the critical section, as upstream takes it at its
                    // cycle (left to the next checkpoint, it waited for the section's end). With
                    // `h_window`'s rti fix it brings Baud Girl's and stock's 300 s soaks to
                    // upstream's missed refills (ENGINE-DESIGN.md 14). ENG_PF bit 5 turns it off.
                    // (the budget as of this instruction, not the block's end: x5 + the
                    // instructions from here on. Tested at the end, an entry re-budgeted to one
                    // instruction at a cli never ran it: the event stub, again and again)
                    let adj = self.nops - self.k;
                    let pc = self.cur.pc;
                    let s = self.stub(Stub::Event { target: Some(pc), t: 0, adj });
                    self.a.addsub_imm(true, false, false, 0, BUD, adj, false);
                    let p = self.a.pos();
                    self.a.tbz(true, 0, 63, 0);
                    self.to_stub(p, s);
                }
                self.a.ldr_x(S0, CTX, 232);
                assert!(self.a.ldst_uimm(0, 0, ZR, S0, self.g.ie_off));
                CL_OTHER
            }
            // sti: precise mode keeps upstream's interrupt window (the escape); perf mode sets the
            // enable and leaves a pending interrupt to the next checkpoint (ENGINE-DESIGN.md 10)
            Fast::SetIe { on: true } if self.precise || dbg_sw(1) => self.escape(f),
            Fast::SetIe { on: true } => {
                self.a.ldr_x(S0, CTX, 232);
                self.a.movz(false, S1, 1, 0);
                assert!(self.a.ldst_uimm(0, 0, S1, S0, self.g.ie_off));
                // (M2) an interrupt pending is taken right after the sti, as the chip (and
                // upstream's `irq_window`) does: FreeRTOS SMP firmwares raise a yield inside a
                // critical section and rely on it at the sti (Baud Girl, stock, DX747 broke
                // their task lists when it waited for the next checkpoint). Rare: the helper
                // only when one is pending as Rust last left the Soc (`Ctx::pend`).
                self.pend_event();
                CL_OTHER
            }
            Fast::PushSregs { mask } => {
                self.push_sregs(mask as u32);
                CL_PUSH
            }
            Fast::PopSregs { mask } => {
                self.pop_sregs(mask as u32);
                CL_PUSH
            }
            Fast::Rti => {
                self.rti();
                CL_RET
            }
            Fast::Tb { r, half } => {
                // the table right after the instruction: a byte or halfword at next + R
                self.a.movw(0, next);
                self.a.add(S0, 0, gr(r));
                let w = if half { 2 } else { 1 };
                let a = self.ea(S0, 0, w);
                let start = self.a.pos();
                self.a.ldst_reg(if half { 1 } else { 0 }, 1, S2, MEM, a, 2);
                self.a.movw(1, next);
                self.a.addsub_reg(false, false, false, S2, 1, S2, 0, 1);
                let end = self.a.pos();
                self.whole_site(start, end, end, true);
                self.indirect(S2);
                CL_IND
            }
            Fast::IfBlk { a, rk, fam, alt, rv, then_d, has_else: true, else_d } => {
                let then_end = next.wrapping_add(then_d as u32);
                let else_end = then_end.wrapping_add(else_d as u32);
                // not taken: to the else part (nothing in progress); taken: the then-part in line
                // with the construct's rule, then to the else part's end
                let nt = self.ifblk_cond(a, rk, fam, alt, rv).inv();
                let bpos = self.a.pos();
                self.a.bcond(nt, 0);
                let then = self.then.expect("then-part");
                let tlen = then.len() as u32;
                let me = (self.nops, self.k, self.io_k, self.op_end, self.cur, self.glue_now);
                if self.precise {
                    self.a.addsub_imm(true, true, true, BUD, BUD, tlen, false);
                    // (it does not fit: the interpreter runs the if-block itself, from its start)
                    let s = self.stub(Stub::Exit { pc: self.cur.pc, reason: R_NOFIT, adj: tlen + 1 });
                    self.bcond_stub(C::Lt, s);
                } else {
                    self.a.addsub_imm(true, true, false, BUD, BUD, tlen, false);
                }
                self.preds.push((then_end, else_end, next));
                self.pred = Some(((self.preds.len() - 1) as u32, then_end, else_end));
                self.nops = tlen;
                let mut at = next;
                for (i, o) in then.iter().enumerate() {
                    self.k = i as u32;
                    self.io_k = i as u32;
                    self.op_end = i as u32 + 1;
                    self.cur = OpDesc { f: o.fast, pc: at, next: at.wrapping_add(o.len as u32) };
                    self.glue_now = false;
                    self.op(o.fast);
                    at = at.wrapping_add(o.len as u32);
                }
                self.pred = None;
                (self.nops, self.k, self.io_k, self.op_end, self.cur, self.glue_now) = me;
                if self.precise {
                    // (the careful path stops where a construct ends with an interrupt pending)
                    let p = self.g.pend;
                    self.bl_abs(p);
                    let s = self.stub(Stub::Exit { pc: else_end, reason: R_STOP, adj: 0 });
                    self.cbnz_stub(true, 1, s);
                }
                self.link_slot(else_end, None);
                let ntk = self.a.pos();
                self.a.fix(bpos, ntk);
                self.link_slot(then_end, Some(bpos));
                CL_BR
            }
            Fast::IfBlk { a, rk, fam, alt, rv, then_d, .. } => {
                let then_end = next.wrapping_add(then_d as u32);
                let x = gr(a);
                if fam >= 8 {
                    self.a.fmov_sw(0, x);
                    match rk {
                        0 => self.a.fmov_sw(1, gr(rv as u8)),
                        1 => {
                            self.a.movw(2, rv);
                            self.a.fmov_sw(1, 2);
                        }
                        _ => {
                            let m = self.bit_of(gr(rv as u8));
                            self.a.fmov_sw(1, m);
                        }
                    }
                    self.a.fcmp(0, 1);
                    let c = fam_fcond(fam, alt).unwrap();
                    self.cond_exit(CondBr::B(c.inv()), then_end);
                } else if fam == 2 {
                    // taken: ((x & y) != 0) == alt; not taken (to then_end): the other
                    match rk {
                        0 => self.a.tst(x, gr(rv as u8)),
                        1 if rv == 0 => {
                            // (x & 0) != 0 is false: taken iff !alt
                            if alt { self.goto(then_end) } else { self.link_slot(next, None) }
                            return CL_BR;
                        }
                        1 => {
                            if !self.a.logic_imm(false, 3, ZR, x, rv as u64) {
                                self.a.movw(2, rv);
                                self.a.tst(x, 2);
                            }
                        }
                        _ => {
                            let m = self.bit_of(gr(rv as u8));
                            self.a.tst(x, m);
                        }
                    }
                    self.cond_exit(CondBr::B(if alt { C::Eq } else { C::Ne }), then_end);
                } else {
                    match rk {
                        0 => self.a.cmp(x, gr(rv as u8)),
                        1 => self.a.cmp_imm32(x, rv, 2),
                        _ => {
                            let m = self.bit_of(gr(rv as u8));
                            self.a.cmp(x, m);
                        }
                    }
                    let c = match fam {
                        0 => C::Eq,
                        1 => C::Hs,
                        4 => C::Hi,
                        5 => C::Ge,
                        _ => C::Gt,
                    };
                    // taken: c != alt; not taken: c == alt
                    self.cond_exit(CondBr::B(if alt { c } else { c.inv() }), then_end);
                }
                CL_BR
            }
            Fast::Swap { idx } => {
                // the second instruction first (it reads what the head writes), then the head
                let (head, tail, hlen) = self.swaps[idx as usize];
                let (pc, next) = (self.cur.pc, self.cur.next);
                let hnext = pc.wrapping_add(hlen as u32);
                self.cur = OpDesc { f: tail, pc: hnext, next };
                self.io_k = self.k + 1;
                self.swap_head = Some((head, pc, hnext));
                self.op(tail);
                self.swap_head = None;
                self.cur = OpDesc { f: head, pc, next: hnext };
                self.io_k = self.k;
                self.op(head);
                self.cur = OpDesc { f, pc, next };
                if self.precise {
                    // (the careful path stops after a pair when an interrupt is pending)
                    let p = self.g.pend;
                    self.bl_abs(p);
                    let s = self.exit_after();
                    self.cbnz_stub(true, 1, s);
                }
                CL_PAIR
            }
            _ => unreachable!("native op not handled: {f:?}"),
        }
    }

    /// An op through upstream's `exec_fast` (spill, call, reload). A jumping one ends the block:
    /// to the target through the lookup table.
    /// (M2, perf mode) After an op that may let a pending interrupt in (sti, an icfg write): if
    /// one is pending (`Ctx::pend`, as Rust last left the Soc), the bus's window and a checkpoint
    /// right here, so it is taken before the next instruction, as on the chip. Waiting for the
    /// next checkpoint broke FreeRTOS SMP task lists (a yield raised in a critical section,
    /// taken at the sti) and let an `idle` right after an icfg write sleep past a pending
    /// interrupt (Baud Girl: an audio half every 3.65 s not refilled).
    fn pend_event(&mut self) {
        // (an event already due — the budget spent — may be an interrupt not yet raised: the
        // checkpoint now, which brings the devices to this instruction first)
        let adj0 = self.after();
        let next0 = self.cur.next;
        let s0 = self.stub(Stub::Event { target: Some(next0), t: 0, adj: adj0 });
        let p0 = self.a.pos();
        self.a.tbz(true, BUD, 63, 0);
        self.to_stub(p0, s0);
        self.a.ldr_w(1, CTX, O_PEND);
        let skip = self.a.pos();
        self.a.cbz(false, false, 1, 0);
        self.window(WIN_WINDOW, None);
        let adj = self.after();
        let next = self.cur.next;
        let s = self.stub(Stub::Event { target: Some(next), t: 0, adj });
        let p = self.a.pos();
        self.a.tbz(true, BUD, 63, 0);
        self.to_stub(p, s);
        let here = self.a.pos();
        self.a.fix(skip, here);
    }

    /// (M2b, perf mode) An add / subtract / logic op or addc whose flags are read later, with
    /// the flags set as the interpreter sets them (upstream's `emit_op_in` for `Gen::exact`):
    /// AArch64's NZCV >> 28 is the guest's N Z C V.
    fn exact_op(&mut self, f: Fast) {
        if let Fast::AddC { d, a, b, sub } = f {
            self.a.ldr_w(2, CTX, O_FLAGS);
            self.a.lsl_imm(2, 2, 28);
            self.a.emit(0xd51b_4200 | 2); // msr nzcv, x2
            // adcs / sbcs w0, wa, wb
            self.a.emit(if sub { 0x7a00_0000 } else { 0x3a00_0000 } | (gr(b) as u32) << 16 | (gr(a) as u32) << 5);
            self.a.mrs_nzcv(2);
            self.a.lsr_imm(2, 2, 28);
            self.a.str_w(2, CTX, O_FLAGS);
            self.a.mov(false, gr(d), 0);
            return;
        }
        let (d, x, rhs, op) = match f {
            Fast::Alu3 { d, a, b, op } => (d, gr(a), Rhs::R(gr(b)), op),
            Fast::Alu3I { d, a, v, op } => (d, gr(a), Rhs::I(v), op),
            Fast::Alu2 { d, b, op } => (d, gr(d), Rhs::R(gr(b)), op),
            Fast::Alu2I { d, v, op } => (d, gr(d), Rhs::I(v), op),
            Fast::AddRI { d, s, v } => (d, gr(s), Rhs::I(v), Op::Add),
            Fast::A4 { d, s, op, rk, rv } => {
                let r = self.rhs4(rk, rv);
                (d, gr(s), r, op)
            }
            _ => unreachable!("exact_op {f:?}"),
        };
        match op {
            Op::Add | Op::Sub | Op::RSub => {
                let y = match rhs {
                    Rhs::R(r) => r,
                    Rhs::I(v) => {
                        self.a.movw(1, v);
                        1
                    }
                };
                match op {
                    Op::Add => self.a.addsub_reg(false, false, true, 0, x, y, 0, 0),
                    Op::Sub => self.a.addsub_reg(false, true, true, 0, x, y, 0, 0),
                    _ => self.a.addsub_reg(false, true, true, 0, y, x, 0, 0),
                }
                self.a.mrs_nzcv(2);
                self.a.lsr_imm(2, 2, 28);
            }
            _ => {
                // N and Z from the result, C and V kept
                self.alu(op, 0, x, rhs);
                self.a.ldr_w(2, CTX, O_FLAGS);
                assert!(self.a.logic_imm(false, 0, 2, 2, 3));
                self.a.lsr_imm(3, 0, 31);
                self.a.bfi(2, 3, 3, 1);
                self.a.addsub_imm(false, true, true, ZR, 0, 0, false);
                self.a.cset(3, C::Eq);
                self.a.bfi(2, 3, 2, 1);
            }
        }
        self.a.str_w(2, CTX, O_FLAGS);
        self.a.mov(false, gr(d), 0);
    }

    /// (M2b) A register-pair op in line (`pair_native`), as upstream's `exec_raw` route 21 runs
    /// it; the C it writes only through precise mode's flags helper. x0 = the pair (hi:lo).
    fn pair_op(&mut self, raw: u32) {
        let p = ((raw >> 29) & 7) as u8;
        let (lo, hi) = (gr(2 * p), gr(2 * p + 1));
        let ld_pair = |a: &mut Asm| {
            a.logic_reg(false, 1, false, 0, ZR, lo, 0, 0);
            a.logic_reg(true, 1, false, 0, 0, hi, 0, 32);
        };
        let sh = (((raw >> 16) & 0xf) | (((raw >> 24) & 3) << 4)) as u32;
        let rn = gr((raw >> 24) as u8 & 0xf);
        if raw & 0xff == 0xde {
            // (M2c) rD = rQ >> n, saturated to 32 bits (signed with bit 27, else unsigned)
            let q = ((raw >> 21) & 7) as u8;
            let d = gr((raw >> 28) as u8 & 0xf);
            self.a.logic_reg(false, 1, false, 0, ZR, gr(2 * q), 0, 0);
            self.a.logic_reg(true, 1, false, 0, 0, gr(2 * q + 1), 0, 32);
            if raw & 0x0800_0000 != 0 {
                self.a.bfm(true, 0, 0, 0, sh, 63);
                // out of range: the sign's limit, MIN or MAX
                self.a.bfm(true, 0, 1, 0, 63, 63);
                assert!(self.a.logic_imm(false, 2, 1, 1, 0x7fff_ffff));
                self.a.addsub_ext(true, true, true, ZR, 0, 0, 6, 0);
                self.a.csel(d, 0, 1, C::Eq);
            } else {
                self.a.lsr_imm64(0, 0, sh);
                self.a.lsr_imm64(1, 0, 32);
                self.a.addsub_reg(true, true, true, ZR, 1, ZR, 0, 0);
                self.a.csel_k(false, 1, 0, d, 0, ZR, C::Eq);
            }
            return;
        }
        match raw & 0xff {
            0xd0 => {
                let n = if sh == 0 { 64 } else { sh };
                let op = (raw >> 26) & 3;
                if n >= 64 && op != 3 {
                    self.a.mov(false, lo, ZR);
                    self.a.mov(false, hi, ZR);
                    return;
                }
                ld_pair(&mut self.a);
                match op {
                    0 => self.a.bfm(true, 2, 0, 0, (64 - n) & 63, 63 - n),
                    2 => self.a.lsr_imm64(0, 0, n),
                    _ => self.a.bfm(true, 0, 0, 0, n.min(63), 63),
                }
            }
            0xd8 => {
                let op = (raw >> 16) & 3;
                ld_pair(&mut self.a);
                assert!(self.a.logic_imm(false, 0, 1, rn, 0xff));
                if op == 3 {
                    // >>> by 64 and up: the sign (a count of 63)
                    self.a.movz(false, 3, 63, 0);
                    self.a.addsub_imm(false, true, true, ZR, 1, 63, false);
                    self.a.csel_k(false, 0, 0, 1, 3, 1, C::Hi);
                    self.a.shiftv(true, 2, 0, 0, 1);
                } else {
                    // << and >> by 64 and up: 0
                    self.a.shiftv(true, if op == 0 { 0 } else { 1 }, 2, 0, 1);
                    self.a.addsub_imm(false, true, true, ZR, 1, 64, false);
                    self.a.csel_k(true, 0, 0, 0, ZR, 2, C::Hs);
                }
            }
            0xd4 => {
                ld_pair(&mut self.a);
                // ror x0, x0, #n (extr)
                self.a.emit(0x93c0_0000 | (0 << 16) | (sh & 63) << 10 | (0 << 5) | 0);
            }
            0xdc => {
                ld_pair(&mut self.a);
                assert!(self.a.logic_imm(false, 0, 1, rn, 63));
                self.a.shiftv(true, 3, 0, 0, 1);
            }
            _ => {
                // f8 rP = a * b; fc rP += a * b; fe rP -= a * b (u|s, bit 28)
                let (ra, rb) = (gr((raw >> 20) as u8 & 0xf), rn);
                let u = if (raw >> 28) & 1 != 0 { 0 } else { 1u32 << 23 };
                let (acc, o0) = match raw & 0xff {
                    0xf8 => (ZR, 0),
                    0xfc => (0, 0),
                    _ => (0, 1u32 << 15),
                };
                if acc == 0 {
                    ld_pair(&mut self.a);
                }
                // [su]m{add,sub}l x0, wa, wb, acc
                self.a.emit(0x9b20_0000 | u | (rb as u32) << 16 | o0 | (acc as u32) << 10 | (ra as u32) << 5);
            }
        }
        self.a.mov(false, lo, 0);
        self.a.lsr_imm64(hi, 0, 32);
    }

    fn escape(&mut self, f: Fast) -> u8 {
        self.escapes += 1;
        let d = self.desc();
        let krem = self.krem();
        self.a.movw(1, d);
        self.a.movw(2, krem);
        let e = self.g.esc;
        self.bl_abs(e);
        if f.may_jump() {
            let reason = R_STOP | if self.glue_now { MID_GLUE } else { 0 };
            let adj = self.after();
            let s = self.stub(Stub::ExitReg { r: 0, reason, adj });
            self.cbnz_stub(true, 1, s);
            self.a.mov(false, S2, 0);
            self.indirect(S2);
        } else {
            let s = self.exit_after();
            self.cbnz_stub(true, 1, s);
            if !self.precise && matches!(f, Fast::IcfgWr { .. }) {
                self.pend_event();
            }
        }
        CL_ESC
    }

    // ---------------------------------------------------------------- stubs
    fn emit_stubs(&mut self) {
        let mut pos: Vec<usize> = vec![];
        let mut i = 0;
        // (a RetMiss stub's lookup adds a stub: the loop takes it in turn)
        while i < self.stubs.len() {
            pos.push(self.a.pos());
            let s = self.stubs[i];
            i += 1;
            match s {
                Stub::Exit { pc, reason, adj } => {
                    if adj > 0 {
                        self.a.addsub_imm(true, false, false, BUD, BUD, adj, false);
                    }
                    self.a.movw(0, pc);
                    self.a.movz(false, 1, reason, 0);
                    let e = self.g.exit;
                    self.b_abs(e);
                }
                Stub::ExitPred { pc, reason, adj, pred } => {
                    if adj > 0 {
                        self.a.addsub_imm(true, false, false, BUD, BUD, adj, false);
                    }
                    self.a.movw(0, pc);
                    self.a.movz(false, 1, reason, 0);
                    self.a.movw(2, pred);
                    let e = self.g.exit;
                    self.b_abs(e);
                }
                Stub::HeadExit { head, hpc, hnext, pc, reason, adj } => {
                    // (a head is register-only: its code makes no stubs)
                    let n0 = self.stubs.len();
                    self.cur = OpDesc { f: head, pc: hpc, next: hnext };
                    self.op(head);
                    assert_eq!(self.stubs.len(), n0, "a swap's head made a stub");
                    if adj > 0 {
                        self.a.addsub_imm(true, false, false, BUD, BUD, adj, false);
                    }
                    self.a.movw(0, pc);
                    self.a.movz(false, 1, reason, 0);
                    let e = self.g.exit;
                    self.b_abs(e);
                }
                Stub::ExitReg { r, reason, adj } => {
                    if adj > 0 {
                        self.a.addsub_imm(true, false, false, BUD, BUD, adj, false);
                    }
                    self.a.mov(false, 0, r);
                    self.a.movz(false, 1, reason, 0);
                    let e = self.g.exit;
                    self.b_abs(e);
                }
                Stub::LinkTo { target, slot } => {
                    self.a.movw(0, target);
                    let here = self.a.pos();
                    self.a.adr(2, (slot as i32 - here as i32) * 4);
                    self.a.movz(false, 1, R_LINK, 0);
                    let e = self.g.exit;
                    self.b_abs(e);
                }
                Stub::Io { info, addr, val, store, back, stop } => {
                    if let Some(inl) = self.g.inl {
                        // (M2d) GPIO port A's output word and P33's CON, in place where they may be
                        let mut slow: Vec<usize> = vec![];
                        if store && info & 0xff == IO_ST32 && ![0, 1, 3].contains(&val) && ![0, 1, 3].contains(&addr) {
                            self.special_stores(inl, addr, val, back, &mut slow);
                        }
                        if matches!(info & 0xff, IO_LD32 | IO_ST32) {
                            self.io_inline(inl, addr, val, store, info >> 8, back);
                        }
                        let here = self.a.pos();
                        for p in slow {
                            self.a.fix(p, here);
                        }
                    }
                    if store {
                        self.a.mov(false, 2, val);
                    }
                    self.a.mov(false, 1, addr);
                    self.a.movw(3, info);
                    let io = self.g.io;
                    self.bl_abs(io);
                    if !store {
                        self.a.mov(false, val, 0);
                    }
                    let p = self.a.pos();
                    self.a.cbz(true, true, 1, 0);
                    self.fix.push((p, stop));
                    let d = back as i32 - self.a.pos() as i32;
                    self.a.b(d);
                }
                Stub::IoRmw { addr, rhs, code, w, krem, back, stop } => {
                    match rhs {
                        RmwRhs::R(r) => self.a.mov(false, 2, r),
                        RmwRhs::I(v) => self.a.movw(2, v),
                        RmwRhs::Bit(r) => {
                            self.a.movz(false, 2, 1, 0);
                            self.a.shiftv(false, 0, 2, 2, r);
                        }
                    }
                    // (M2d) a plain word store (`mov`) to a word code may write itself
                    let mut to_rmw: Vec<usize> = vec![];
                    if let Some(inl) = self.g.inl.filter(|_| w == 4 && code == RMW_MOV && ![0, 1, 3].contains(&addr)) {
                        self.special_stores(inl, addr, 2, back, &mut to_rmw);
                    }
                    if let Some(inl) = self.g.inl.filter(|_| w == 4 && code != RMW_MOV) {
                        // a word the bus lets code read: read in place, the new value written
                        // through the I/O helper (or in place too where the bus allows)
                        let mut reads: Vec<(u32, u32, u32, u8)> = inl.ptr.iter().map(|&(a, o)| (a, o, 0, 1)).chain(inl.ld.iter().map(|&(a, o, c)| (a, o, c, 0))).collect();
                        if inl.adc.is_some() {
                            reads.push((ADC_CON, 0, 0, 2));
                        }
                        if let Some((off, ranges)) = inl.plain.as_ref() {
                            for &(lo, hi, _) in ranges.iter().filter(|r| r.1 - r.0 == 4) {
                                let _ = hi;
                                reads.push((lo, *off, 0, 1));
                            }
                        }
                        for (a, off, clear, kind) in reads {
                            self.a.movw(0, a);
                            self.a.cmp(addr, 0);
                            let p_next = self.a.pos();
                            self.a.bcond(C::Ne, 0);
                            if let (2, Some(d)) = (kind, inl.adc) {
                                // (M2d) the SARADC's CON
                                self.adc_read(&d, a, 3, &mut to_rmw);
                            } else {
                            self.a.ldr_x(0, CTX, 240);
                            self.a.movx(1, off as u64);
                            if kind == 1 {
                                self.a.ldst_reg(3, 1, 0, 0, 1, 3);
                                self.a.movw(1, a);
                                self.a.ldst_reg(2, 1, 3, 0, 1, 3);
                            } else {
                                self.a.ldst_reg(2, 1, 3, 0, 1, 3);
                                if clear != 0 {
                                    self.a.movw(1, clear);
                                    self.a.logic_reg(false, 0, true, 3, 3, 1, 0, 0);
                                }
                            }
                            }
                            self.alu(rmw_op(code), 3, 3, Rhs::R(2));
                            if let Some(&(_, so)) = inl.st.iter().find(|x| x.0 == a) {
                                self.a.ldr_x(0, CTX, 240);
                                self.a.movx(1, so as u64);
                                self.a.ldst_reg(2, 0, 3, 0, 1, 3);
                            } else {
                                self.a.mov(false, 2, 3);
                                // (M2d) the new value stored in place where it may be
                                let mut slow: Vec<usize> = vec![];
                                if ![0, 1, 3].contains(&addr) {
                                    if a == GPIO_A {
                                        if let Some(g) = inl.gpio {
                                            self.gpio_a_store(&g, 2, back, &mut slow);
                                        }
                                    } else if a == P33_CON {
                                        if let Some(q) = inl.p33 {
                                            self.p33_con_store(&q, 2, back, &mut slow);
                                        }
                                    } else if a == ADC_CON {
                                        if let Some(d) = inl.adc {
                                            self.adc_con_store(&d, 2, back, &mut slow);
                                        }
                                    } else if a == GPIO_H {
                                        if let Some(g) = inl.gpio {
                                            self.gpio_h_store(&g, 2, back, &mut slow);
                                        }
                                    }
                                }
                                let here = self.a.pos();
                                for p in slow {
                                    self.a.fix(p, here);
                                }
                                self.a.mov(false, 1, addr);
                                self.a.movw(3, IO_ST32 | krem << 8);
                                let io = self.g.io;
                                self.bl_abs(io);
                                let p = self.a.pos();
                                self.a.cbz(true, true, 1, 0);
                                self.fix.push((p, stop));
                            }
                            let d = back as i32 - self.a.pos() as i32;
                            self.a.b(d);
                            let here = self.a.pos();
                            self.a.fix(p_next, here);
                        }
                    }
                    let here = self.a.pos();
                    for p in to_rmw {
                        self.a.fix(p, here);
                    }
                    let wc = match w {
                        1 => 0,
                        2 => 1,
                        _ => 2,
                    };
                    self.a.mov(false, 1, addr);
                    self.a.movw(3, code | wc << 4 | krem << 8);
                    let r = self.g.rmw;
                    self.bl_abs(r);
                    let p = self.a.pos();
                    self.a.cbz(true, true, 1, 0);
                    self.fix.push((p, stop));
                    let d = back as i32 - self.a.pos() as i32;
                    self.a.b(d);
                }
                Stub::Whole { op, krem, back, stop, jump } => {
                    self.a.movw(1, op);
                    self.a.movw(2, krem);
                    let e = self.g.esc;
                    self.bl_abs(e);
                    let p = self.a.pos();
                    self.a.cbz(true, true, 1, 0);
                    self.fix.push((p, stop));
                    if jump {
                        self.a.mov(false, S2, 0);
                    }
                    let d = back as i32 - self.a.pos() as i32;
                    self.a.b(d);
                }
                Stub::Smc { addr, words, exit, win } => {
                    self.a.mov(false, 1, addr);
                    self.a.movz(false, 2, words, 0);
                    let sm = self.g.smc;
                    self.bl_abs(sm);
                    if let Some(krem) = win {
                        self.a.movw(1, krem);
                        self.a.movz(false, 2, WIN_WINDOW, 0);
                        let w = self.g.win;
                        self.bl_abs(w);
                    }
                    let p = self.a.pos();
                    self.a.b(0);
                    self.fix.push((p, exit));
                }
                Stub::RetMiss { t } => {
                    // a popped sentinel goes back (the stack's floor), then the table
                    self.a.addsub_imm(false, false, true, ZR, S0, 1, false);
                    self.a.bcond(C::Ne, 2);
                    self.a.addsub_imm(true, true, false, SP, SP, 16, false);
                    self.lookup(t);
                }
                Stub::Lookup { t } => self.lookup(t),
                Stub::Event { target, t, adj } => {
                    // (a checkpoint inside a block: its instructions after it given back first)
                    if adj > 0 {
                        self.a.addsub_imm(true, false, false, BUD, BUD, adj, false);
                    }
                    match target {
                        Some(pc) => self.a.movw(1, pc),
                        None => self.a.mov(false, 1, t),
                    }
                    let ev = self.g.event;
                    self.bl_abs(ev);
                    let s = self.stub(Stub::ExitReg { r: 0, reason: R_CHECK, adj: 0 });
                    self.cbnz_stub(true, 1, s);
                    self.a.mov(false, S2, 0);
                    self.lookup(S2);
                }
            }
        }
        for &(p, s) in &self.fix.clone() {
            self.a.fix(p, pos[s]);
        }
        for site in self.sites.iter_mut() {
            site.2 = pos[site.2];
        }
    }
}

fn adr_word(d: R, off_bytes: i32) -> u32 {
    let v = off_bytes as u32;
    0x1000_0000 | (v & 3) << 29 | ((v >> 2) & 0x7ffff) << 5 | d
}

/// Translate the block at `pc` (`ops`: its micro-ops from upstream). None: its first op needs
/// the interpreter.
/// `counter`: the address of a u64 the block increments at its entry (breakdown runs only).
/// May an if-else block's then-part (`ops` from its start) be translated in line: plain ops,
/// none that jumps, a pair head or a swap, exactly up to `then_end`? Its ops then.
pub fn then_part(ops: &[BOp], start: u32, then_end: u32, swaps: &[(Fast, Fast, u8)]) -> Option<Vec<BOp>> {
    let mut at = start;
    let mut v = vec![];
    for o in ops {
        if at == then_end {
            break;
        }
        // (sreg pushes and pops: upstream's careful path runs them with its own stop rule)
        if careful(o, swaps) || o.pair_head || o.fast.may_jump() || matches!(o.fast, Fast::Swap { .. } | Fast::IfBlk { .. } | Fast::PushSregs { .. } | Fast::PopSregs { .. }) {
            return None;
        }
        v.push(*o);
        at = at.wrapping_add(o.len as u32);
    }
    (at == then_end && !v.is_empty()).then_some(v)
}

/// `then`: the then-part of an if-else block that ends `ops`, when it is straight-line plain code
/// (`then_part`).
pub fn translate(
    pc: u32, ops: &[BOp], swaps: &[(Fast, Fast, u8)], at: usize, g: Glob, precise: bool, descs: &mut Vec<OpDesc>, counter: Option<u64>,
    preds: &mut Vec<(u32, u32, u32)>, then: Option<&[BOp]>,
) -> Option<Out> {
    let cf = |o: &BOp| if precise { careful(o, swaps) } else { careful_perf(o, swaps) };
    let n = ops.iter().take_while(|o| !cf(o) || (then.is_some() && matches!(o.fast, Fast::IfBlk { has_else: true, .. }))).count();
    if n == 0 {
        return None;
    }
    let width = |o: &BOp| if matches!(o.fast, Fast::Swap { .. }) { 2 } else { 1 };
    let insns: u32 = ops[..n].iter().map(width).sum();
    let mut t = Tr::new(at, g, precise, descs, swaps, preds, then);
    t.block_pc = pc;
    t.nops = insns;
    if let Some(p) = counter {
        t.a.movx(S0, p);
        t.a.ldr_x(S1, S0, 0);
        t.a.addsub_imm(true, false, false, S1, S1, 1, false);
        t.a.str_x(S1, S0, 0);
    }
    let counted = t.a.pos();
    // entry: the budget
    if precise {
        t.a.addsub_imm(true, true, true, BUD, BUD, insns, false);
        let s = t.stub(Stub::Exit { pc, reason: R_NOFIT, adj: insns });
        t.bcond_stub(C::Lt, s);
    } else {
        t.a.addsub_imm(true, true, false, BUD, BUD, insns, false);
    }
    let mut overhead = (t.a.pos() - counted) as u16;
    let mut classes = vec![];
    let mut at_pc = pc;
    let mut ended = false;
    let mut k = 0;
    for o in ops[..n].iter() {
        t.k = k;
        t.io_k = k;
        k += width(o);
        t.op_end = k;
        t.cur = OpDesc { f: o.fast, pc: at_pc, next: at_pc.wrapping_add(o.len as u32) };
        t.prev_glue = t.glue_now;
        t.glue_now = o.glue;
        t.flags_now = bop_flags(o) && o.glue && !dbg_sw(4);
        t.exact_now = !precise && exact_ok(o) && !dbg_sw(4);
        let p0 = t.a.pos();
        let cl = t.op(o.fast);
        classes.push((cl, (t.a.pos() - p0) as u16));
        at_pc = at_pc.wrapping_add(o.len as u32);
        let jumps = match o.fast {
            Fast::Swap { idx } => swaps[idx as usize].1.may_jump(),
            f => f.may_jump(),
        };
        if jumps {
            ended = true;
            break;
        }
    }
    let p0 = t.a.pos();
    if !ended {
        if let (Some(r), true, false) = (g.rep_loop, n == ops.len(), precise) {
            // (M2c) the count-down in line: `Cpu::finish` at the loop's end, then the lap's
            // checkpoint (budget spent, or the worker asks: leave at the start, still in the loop)
            if r < 16 {
                let hr = gr(r);
                t.a.addsub_imm(false, true, true, hr, hr, 1, false);
            } else {
                // (16: `Cpu::rep_count`)
                let off = t.g.cpu.rep_count;
                t.a.ldr_x(0, CTX, 232);
                t.ldst_off(2, 1, 1, 0, off);
                t.a.addsub_imm(false, true, true, 1, 1, 1, false);
                t.ldst_off(2, 0, 1, 0, off);
            }
            let done = t.stub(Stub::Exit { pc: at_pc, reason: R_INTERP | REP_DONE, adj: 0 });
            t.bcond_stub(C::Eq, done);
            let back = t.stub(Stub::Exit { pc, reason: R_INTERP, adj: 0 });
            t.poll_req(back);
            // (leave once the budget is spent to 0, as the dispatcher's lap did: its next entry
            // had no room. A checkpoint's tbnz would run one more lap, which moved stock's
            // 300 s soak from 10 to 14 missed refills; budgeting every entry one short instead
            // made it worse, 19-44)
            t.a.addsub_imm(true, true, true, ZR, BUD, 0, false);
            t.bcond_stub(C::Le, back);
            let p = t.a.pos();
            t.a.b(0);
            t.a.fix(p, counted);
        } else if n < ops.len() || g.rep_exit {
            // the next op is the careful path's (or a rep body's end: the dispatcher counts down)
            let s = t.stub(Stub::Exit { pc: at_pc, reason: R_INTERP, adj: 0 });
            t.b_stub(s);
        } else {
            t.link_slot(at_pc, None);
        }
    }
    overhead += (t.a.pos() - p0) as u16;
    t.emit_stubs();
    let sites = t.sites.iter().map(|&(start, len, stub)| Site { start, len, stub }).collect();
    Some(Out { words: t.a.code, sites, links: t.links, nops: insns, end_pc: at_pc, classes, overhead, escapes: t.escapes })
}

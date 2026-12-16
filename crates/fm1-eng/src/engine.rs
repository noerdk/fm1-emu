//! The engine: code arena and stubs, the dispatcher (`Engine::run_fast`, a drop-in for upstream's
//! `Cpu::run_fast` on core 0), helpers called from translated code, linking, invalidation of
//! RAM code, and the fault handler that turns a memory site into a slow-path site.
//!
//! Timing contract (precise mode): exactly upstream's `run_fast` — one tick an instruction, the
//! first one's paid by the caller; a call stops after `budget` instructions, or before the
//! instruction whose tick is due (that tick spent, `due` true), or where upstream's interpreted
//! loop returns (an instruction that needs `step`, the end of a careful construct with an
//! interrupt pending). Interrupts are taken only between calls (`run_blocks`), so the same
//! return points give the same machine.

use crate::asm::{Asm, C, SP, ZR};
use crate::code::Arena;
use crate::ctx::*;
use crate::mem::{GuestMem, RAM_BASE, XIP_BASE};
use crate::trans::{self, Glob, OpDesc};
use fm1_core::{Bus, CoreError, Cpu};
use fm1_soc::Soc;
use std::collections::HashMap;

/// (M2c) The dispatcher's maps, keyed by pcs: a multiply-rotate hash (FxHash's) instead of
/// SipHash, which took a third of DX747's dispatcher time (2.2 M lookups a guest second).
#[derive(Default, Clone, Copy)]
pub struct FxHasher(u64);
const FX_K: u64 = 0x51_7c_c1_b7_27_22_0a_95;
impl std::hash::Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ b as u64).wrapping_mul(FX_K);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ i as u64).wrapping_mul(FX_K);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(FX_K);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}
pub type FxMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<FxHasher>>;

/// (M2b) What the dispatcher and the helpers need of the machine a core runs in: upstream's
/// `Soc` for core 0 (on the emulator thread), core 1's worker bus (`par::ParBus`, h1core) for
/// core 1 on its own thread. The clock is the host's: `Soc`'s cycle counter, or the worker's
/// ticks within its job.
pub trait Host: Bus {
    /// core 1 on the worker (no Soc: requests for everything outside RAM)
    const CORE1: bool;
    fn clk(&self) -> u64;
    fn set_clk(&mut self, c: u64);
    /// the clock at which the next tick is due (the run must look)
    fn due(&self) -> u64;
    /// one tick (the next instruction's), true when due (`Periph::tick` / `Bus::tick`)
    fn tick_due(&mut self) -> bool;
    /// an interrupt pending (for `Ctx::pend`: native `sti` looks)
    fn pending(&self) -> bool;
    /// an interrupt this core would take now (perf: a store or escape leaves for it)
    fn deliverable(&self, cpu: &Cpu) -> bool;
    /// the run must end for the outer loop (a lock to hand over; core 1: idle, reset, a poll)
    fn must_leave(&self) -> bool;
    /// writes to RAM code words so far (the RAM's counter)
    fn writes(&self) -> u64;
    /// (core 1) a probe for a polling loop is on: every checkpoint calls the event helper
    fn probing(&self) -> bool {
        false
    }
    /// (core 1) at a checkpoint to `target`, `n` instructions into the call: true when the
    /// probe found its loop (leave)
    fn probe_at(&mut self, _target: u32, _n: u64, _regs: &[u32; 16], _sp: u32) -> bool {
        false
    }
    /// (core 0) the XIP window changed (`Soc::xip_dirty`): the mapping's copy again
    fn sync_xip_map(&mut self, _mem: Option<&mut GuestMem>) {}
}

impl Host for Soc {
    const CORE1: bool = false;
    #[inline]
    fn clk(&self) -> u64 {
        self.periph.cycles
    }
    #[inline]
    fn set_clk(&mut self, c: u64) {
        self.periph.cycles = c;
    }
    #[inline]
    fn due(&self) -> u64 {
        self.periph.next_due
    }
    #[inline]
    fn tick_due(&mut self) -> bool {
        self.periph.tick()
    }
    #[inline]
    fn pending(&self) -> bool {
        self.periph.any_pending()
    }
    #[inline]
    fn deliverable(&self, cpu: &Cpu) -> bool {
        deliverable(self, cpu)
    }
    #[inline]
    fn must_leave(&self) -> bool {
        self.waits[0].is_some()
    }
    #[inline]
    fn writes(&self) -> u64 {
        self.ram.code_writes
    }
    #[cfg(feature = "h1core")]
    #[inline]
    fn sync_xip_map(&mut self, mem: Option<&mut GuestMem>) {
        if self.xip_dirty.is_some() {
            if let Some(m) = mem {
                m.refresh_xip(self);
            }
        }
    }
}

#[cfg(feature = "h1core")]
pub use fm1_soc::par::ParBus;

#[cfg(feature = "h1core")]
impl Host for ParBus<'_> {
    const CORE1: bool = true;
    #[inline]
    fn clk(&self) -> u64 {
        self.clk
    }
    #[inline]
    fn set_clk(&mut self, c: u64) {
        let b = self.budget();
        self.set_budget(if c >= self.clk { b.saturating_sub(c - self.clk) } else { b + (self.clk - c) });
        self.clk = c;
    }
    #[inline]
    fn due(&self) -> u64 {
        self.clk + self.budget()
    }
    #[inline]
    fn tick_due(&mut self) -> bool {
        Bus::tick(self)
    }
    #[inline]
    fn pending(&self) -> bool {
        self.irq1()
    }
    /// (conservative: outside an ISR only; a nested one waits for the job's next look)
    #[inline]
    fn deliverable(&self, cpu: &Cpu) -> bool {
        self.irq1() && cpu.irq_levels.is_empty() && cpu.irq_ready(0)
    }
    #[inline]
    fn must_leave(&self) -> bool {
        self.must_end()
    }
    #[inline]
    fn writes(&self) -> u64 {
        self.writes_now()
    }
    #[inline]
    fn probing(&self) -> bool {
        self.probe.is_some()
    }
    fn probe_at(&mut self, target: u32, _n: u64, regs: &[u32; 16], sp: u32) -> bool {
        let Some((pc, pr, psp, _)) = self.probe else { return false };
        if target == pc {
            self.probe = None;
            if pr == *regs && psp == sp {
                self.probe_end = fm1_soc::par::PROBE_FOUND;
                return true;
            }
            self.probe_end = fm1_soc::par::PROBE_FAILED;
        }
        false
    }
}

pub struct Blk {
    pub pc: u32,
    pub end: u32,
    pub host: usize,
    pub nops: u32,
    pub ram: bool,
    pub bytes: Option<Vec<u8>>,
    /// patched words pointing here: (arena index, the word to put back)
    pub incoming: Vec<(usize, u32)>,
    pub classes: Vec<(u8, u16)>,
    pub overhead: u16,
}

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub entries: u64,
    pub exits: [u64; 8],
    pub translated: u64,
    pub interp_insns: u64,
    pub interp_calls: u64,
    pub steps_returned: u64,
    pub trans_insns: u64,
    pub io_calls: u64,
    pub esc_calls: u64,
    pub flag_calls: u64,
    pub smc_calls: u64,
    /// `h_window` calls (after native sreg pushes / pops and rti)
    pub win_calls: u64,
    /// `h_rmw` calls (I/O read-modify-writes)
    pub rmw_calls: u64,
    /// counting mode, per helper (`HX_*`): (host instructions in Rust, calls)
    pub hx: [(u64, u64); 5],
    pub faults: u64,
    pub invalidated: u64,
    pub links: u64,
    pub fallback_calls: u64,
    pub trans_ns: u64,
    pub escapes_static: u64,
}

pub struct Engine {
    pub ctx: Box<Ctx>,
    pub arena: Arena,
    mem: Option<GuestMem>,
    mem_key: (usize, usize, usize, usize),
    glob: Glob,
    enter: usize,
    pub blocks: FxMap<u32, Blk>,
    /// pcs whose first op goes through the interpreter
    interp_pcs: FxMap<u32, bool>,
    /// (M2b) rep loop bodies translated to their end (`rep_way`): (start pc, loop end) → arena
    /// index, None where the body cannot be
    rep_tr: FxMap<(u32, u32), (Option<usize>, Option<u8>)>,
    /// the RAM bytes of the RAM ones
    rep_bytes: FxMap<(u32, u32), Vec<u8>>,
    /// (M2b) rep laps counted down by the dispatcher after a translated body
    pub rep_laps: u64,
    /// memory sites: (arena start, len, arena stub), ascending
    sites: Vec<(usize, usize, usize)>,
    /// link slot → its b.cond (arena indices)
    bconds: FxMap<usize, usize>,
    pub ops: Vec<OpDesc>,
    /// if-else constructs a then-part exit leaves inside: (then_end, else_end, then_start)
    pub preds: Vec<(u32, u32, u32)>,
    table: Vec<Entry>,
    fcpu: Cpu,
    pub precise: bool,
    seen_writes: u64,
    epoch: u64,
    win: Option<[(u32, u32); 2]>,
    pub stats: Stats,
    /// counting mode: host instructions in Rust helpers (thread counters)
    pub count: bool,
    /// counting mode: (instructions, cycles) between entering translated code and leaving it
    pub in_insns: u64,
    pub in_cycles: u64,
    /// breakdown mode: per-block execution counters (block pc, counter index)
    pub counters: Option<Vec<u64>>,
    pub counter_of: HashMap<u32, usize>,
    /// ENG_INTERP_HIST: what the interpreter ran for us, by op kind
    pub interp_hist: Option<HashMap<String, u64>>,
    /// escapes by op description index
    pub esc_count: Vec<u64>,
    /// ENG_IO_HIST (counting mode): I/O helper calls by (address, access kind): (calls, Rust
    /// host instructions)
    pub io_hist: Option<HashMap<(u32, u32), (u64, u64)>>,
    /// this engine's entry in the fault handler's table
    view: *mut FaultView,
    pub trace: bool,
    /// (M2b) core 1's engine on the worker (`new_core1`)
    pub core1: bool,
}

impl Drop for Engine {
    fn drop(&mut self) {
        for s in FAULT.iter() {
            if s.compare_exchange(self.view, std::ptr::null_mut(), std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire).is_ok() {
                drop(unsafe { Box::from_raw(self.view) });
            }
        }
    }
}

// ---------------------------------------------------------------- the fault handler's view
struct FaultView {
    base: usize,
    used: *const usize,
    sites: *const Vec<(usize, usize, usize)>,
    arena: *const Arena,
    faults: *mut u64,
}
/// one view per live engine (engines may run on several threads: tests)
static FAULT: [std::sync::atomic::AtomicPtr<FaultView>; 16] = [const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; 16];
static mut OLD_SEGV: Option<libc::sigaction> = None;
static mut OLD_BUS: Option<libc::sigaction> = None;

extern "C" fn on_fault(sig: i32, info: *mut libc::siginfo_t, uctx: *mut std::ffi::c_void) {
    unsafe {
        let pcp = crate::sys::uc_pc(uctx);
        let pc = *pcp as usize;
        for slot in FAULT.iter() {
            let v = slot.load(std::sync::atomic::Ordering::Acquire);
            if v.is_null() {
                continue;
            }
            let v = &*v;
            if pc >= v.base && pc < v.base + *v.used * 4 {
                let idx = (pc - v.base) / 4;
                let sites = &*v.sites;
                // the last site starting at or before idx
                let k = sites.partition_point(|s| s.0 <= idx);
                if k > 0 {
                    let (start, len, stub) = sites[k - 1];
                    if idx < start + len {
                        let w = Asm::patch_branch(0x1400_0000, start as i64, stub as i64).unwrap();
                        (*v.arena).patch(start, w);
                        *v.faults += 1;
                        *pcp = (v.base + stub * 4) as u64;
                        return;
                    }
                }
            }
        }
        // not ours: the previous handler, or the default action
        let old = if sig == libc::SIGSEGV { *std::ptr::addr_of!(OLD_SEGV) } else { *std::ptr::addr_of!(OLD_BUS) };
        match old {
            Some(o) => crate::sys::chain(&o, sig, info, uctx),
            None => crate::sys::chain(&std::mem::zeroed(), sig, info, uctx),
        }
    }
}

fn install_handler() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        OLD_SEGV = Some(crate::sys::install(libc::SIGSEGV, on_fault, 0));
        OLD_BUS = Some(crate::sys::install(libc::SIGBUS, on_fault, 0));
    });
}

// ---------------------------------------------------------------- a bus for the flags helper
struct NoBus;
impl Bus for NoBus {
    fn read8(&mut self, _: u32) -> u8 { 0 }
    fn read16(&mut self, _: u32) -> u16 { 0 }
    fn read32(&mut self, _: u32) -> u32 { 0 }
    fn write8(&mut self, _: u32, _: u8) {}
    fn write16(&mut self, _: u32, _: u16) {}
    fn write32(&mut self, _: u32, _: u32) {}
}

pub use crate::sys::counters;

/// (M2b) Only a rep loop in progress: no pair, then-part or held interrupt
#[inline]
fn rep_only(c: &Cpu) -> bool {
    c.rep_end != 0 && c.pair_pending.is_none() && c.pred_skips.is_empty() && c.hold_irq == 0
}

/// (M2b) FM1_ENG_REP=0: rep loop bodies through the interpreter, as before
fn rep_on() -> bool {
    static V: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_ENG_REP").map_or(true, |v| v != "0"));
    *V
}

/// (M2c, perf mode) Glue the pair heads upstream leaves careful only because their form has no
/// `Fast::regs_rw` (`Raw` routes 39, the saturating add / subtract, and 41's min / max, which
/// write rD from rA and rB and no flags), by upstream's own rule (`BlockCache` building the
/// block): the second instruction plain, in the same block, reading and writing no register
/// the head writes. Run one after the other they then give the pair's result, and translated
/// code runs both (DX747's voice loops, rep bodies of such pairs). ENG_PF bit 11 turns it off.
fn perf_glue(ops: &mut [fm1_core::engine_api::BOp]) {
    use fm1_core::engine_api::Fast;
    if trans::dbg_sw(11) {
        return;
    }
    for i in 0..ops.len().saturating_sub(1) {
        let (h, t) = (ops[i], ops[i + 1]);
        let d = match h.fast {
            Fast::Raw { route: 39, raw } => raw >> 28,
            Fast::Raw { route: 41, raw } if trans::dsp_minmax(raw) => raw >> 28,
            _ => continue,
        };
        if !h.pair_head || h.glue || t.pair_head || t.careful || matches!(t.fast, Fast::IfBlk { .. } | Fast::Swap { .. }) {
            continue;
        }
        if let Some((tr, tw)) = t.fast.regs_rw() {
            if (1u16 << (d & 15)) & (tr | tw) == 0 {
                ops[i].careful = false;
                ops[i].glue = true;
            }
        }
    }
}

#[inline]
fn careful_state(c: &Cpu) -> bool {
    c.pair_pending.is_some() || !c.pred_skips.is_empty() || c.rep_end != 0 || c.hold_irq != 0
}

enum Way {
    Trans(usize),
    Interp(bool),
    Step,
}

impl Engine {
    pub fn new(precise: bool) -> Box<Engine> {
        let mut e = Box::new(Engine {
            ctx: Box::default(),
            arena: Arena::new(256 << 20),
            mem: None,
            mem_key: (0, 0, 0, 0),
            glob: Glob::default(),
            enter: 0,
            blocks: FxMap::default(),
            interp_pcs: FxMap::default(),
            rep_tr: FxMap::default(),
            rep_bytes: FxMap::default(),
            rep_laps: 0,
            sites: vec![],
            bconds: FxMap::default(),
            ops: vec![],
            preds: vec![],
            table: vec![Entry { pc: u64::MAX, host: 0 }; 1 << TAB_BITS],
            fcpu: Cpu::new(0),
            precise,
            seen_writes: u64::MAX,
            epoch: 0,
            win: None,
            stats: Stats::default(),
            count: false,
            in_insns: 0,
            in_cycles: 0,
            counters: None,
            counter_of: HashMap::new(),
            interp_hist: std::env::var_os("ENG_INTERP_HIST").map(|_| HashMap::new()),
            esc_count: vec![],
            io_hist: std::env::var_os("ENG_IO_HIST").map(|_| HashMap::new()),
            view: std::ptr::null_mut(),
            trace: false,
            core1: false,
        });
        e.stubs();
        e.ctx.tab = e.table.as_ptr() as u64;
        e.set_fns::<Soc>();
        install_handler();
        let v = Box::into_raw(Box::new(FaultView {
            base: e.arena.base as usize,
            used: &e.arena.used,
            sites: &e.sites,
            arena: &e.arena,
            faults: &mut e.stats.faults,
        }));
        let free = FAULT.iter().find(|s| s.compare_exchange(std::ptr::null_mut(), v, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire).is_ok());
        assert!(free.is_some(), "at most 16 engines at a time");
        e.view = v;
        e
    }

    /// The helpers translated code calls (through `Ctx::fns`), for the host `H`.
    fn set_fns<H: Host>(&mut self) {
        let ev = if H::CORE1 { h_event_c1::<H> as *const () as u64 } else { h_event as *const () as u64 };
        self.ctx.fns = [h_io::<H> as *const () as u64, h_esc::<H> as *const () as u64, h_flags as *const () as u64, h_smc::<H> as *const () as u64, h_pending::<H> as *const () as u64, ev, h_window::<H> as *const () as u64, h_rmw::<H> as *const () as u64];
    }

    /// (M2b) An engine for core 1 on its worker thread, beside `core0`'s: the same guest mapping
    /// (RAM, SRAM2 and the overlay are one memory for both), its own arena, stubs, blocks and
    /// lookup table. Perf mode; no in-place peripheral words (they are core 0's Soc's) and no
    /// request polling (it is the worker). `core0` must have run (its mapping exists) and must
    /// outlive this engine's runs.
    pub fn new_core1(core0: &Engine) -> Box<Engine> {
        assert!(!core0.precise && core0.ctx.g != 0, "core 1's engine needs core 0's (perf mode, mapped)");
        let mut e = Engine::new(false);
        e.core1 = true;
        e.glob.inl = None;
        e.glob.poll = false;
        e.glob.probe = true;
        e.ctx.probe_pc = u32::MAX as u64;
        e.ctx.g = core0.ctx.g;
        e.ctx.f = core0.ctx.f;
        static NONE: u8 = 0;
        e.ctx.req = &NONE as *const u8 as u64;
        e
    }

    /// The shared stubs: enter, exit, and the helper trampolines.
    fn stubs(&mut self) {
        let mut a = Asm::new();
        // enter(ctx, target)
        let enter = 0;
        a.ldstp(true, false, 3, 29, 30, SP, -96);
        for (i, r) in [19, 21, 23, 25, 27].iter().enumerate() {
            a.ldstp(true, false, 2, *r, r + 1, SP, 16 * (i as i32 + 1));
        }
        a.movn(true, 16, 0, 0);
        a.ldstp(true, false, 3, 16, 16, SP, -16);
        a.mov(true, CTX, 0);
        a.mov_sp(16, SP);
        a.str_x(16, CTX, O_HOST_SP);
        a.ldr_x(MEM, CTX, O_G);
        a.ldr_x(FLG, CTX, O_F);
        a.ldr_x(BUD, CTX, O_BUDGET);
        load_regs(&mut a);
        a.br(1);
        // exit: w0 pc, w1 reason, x2 slot
        let exit = a.pos();
        store_regs(&mut a);
        a.ldstp(false, false, 2, 0, 1, CTX, O_PC as i32);
        a.str_x(BUD, CTX, O_BUDGET);
        a.str_x(2, CTX, O_SLOT);
        a.ldr_x(16, CTX, O_HOST_SP);
        a.mov_sp(SP, 16);
        a.addsub_imm(true, false, false, SP, SP, 16, false);
        for (i, r) in [19, 21, 23, 25, 27].iter().enumerate() {
            a.ldstp(true, true, 2, *r, r + 1, SP, 16 * (i as i32 + 1));
        }
        a.ldstp(true, true, 1, 29, 30, SP, 96);
        a.ret();
        // trampolines: k = helper index; full = spill/reload the guest registers
        let tramp = |a: &mut Asm, k: u32, full: bool| -> usize {
            let at = a.pos();
            if full {
                store_regs(a);
            }
            a.ldstp(true, false, 3, 6, 7, SP, -112);
            for (i, (x, y)) in [(8, 9), (10, 11), (12, 13), (14, 15), (16, 17), (4, 30)].iter().enumerate() {
                a.ldstp(true, false, 2, *x, *y, SP, 16 * (i as i32 + 1));
            }
            a.str_x(BUD, CTX, O_BUDGET);
            a.mov(true, 0, CTX);
            a.ldr_x(16, CTX, O_FNS + 8 * k);
            a.blr(16);
            for (i, (x, y)) in [(8, 9), (10, 11), (12, 13), (14, 15), (16, 17), (4, 30)].iter().enumerate().rev() {
                a.ldstp(true, true, 2, *x, *y, SP, 16 * (i as i32 + 1));
            }
            a.ldstp(true, true, 1, 6, 7, SP, 112);
            a.ldr_x(BUD, CTX, O_BUDGET);
            if full {
                load_regs(a);
            }
            a.ret();
            at
        };
        let io = tramp(&mut a, 0, false);
        let esc = tramp(&mut a, 1, true);
        let flags = tramp(&mut a, 2, true);
        let smc = tramp(&mut a, 3, false);
        let pend = tramp(&mut a, 4, false);
        let event = tramp(&mut a, 5, true);
        let win = tramp(&mut a, 6, false);
        let rmw = tramp(&mut a, 7, false);
        let base = self.arena.put(&a.code);
        self.enter = base + enter;
        let c = Cpu::new(0);
        let at = |p: *const u8| (p as usize - std::ptr::addr_of!(c) as usize) as u32;
        let ie_off = at(std::ptr::addr_of!(c.ie) as *const u8);
        let cpu = trans::CpuOff {
            sreg: at(std::ptr::addr_of!(c.sreg_store) as *const u8),
            ssp: at(std::ptr::addr_of!(c.ssp) as *const u8),
            usp: at(std::ptr::addr_of!(c.usp) as *const u8),
            user: at(std::ptr::addr_of!(c.user) as *const u8),
            user_irq: at(std::ptr::addr_of!(c.user_irq) as *const u8),
            nest_ok: at(std::ptr::addr_of!(c.nest_ok) as *const u8),
            levels_len: at(std::ptr::addr_of!(c.irq_levels) as *const u8) + vec_len_off(),
            rep_count: at(std::ptr::addr_of!(c.rep_count) as *const u8),
        };
        let poll = self.glob.poll;
        let inl = if self.core1 { None } else { inline_io() };
        self.glob = Glob { exit: base + exit, io: base + io, esc: base + esc, flags: base + flags, smc: base + smc, pend: base + pend, event: base + event, win: base + win, ie_off, cpu, rmw: base + rmw, inl, poll, probe: self.core1, rep_exit: false, rep_loop: None };
    }

    // ---------------------------------------------------------------- memory
    fn ensure_mem(&mut self, soc: &mut Soc) {
        let key = (soc.ram.data.as_ptr() as usize, soc.sram2.data.as_ptr() as usize, soc.ovl.data.as_ptr() as usize, soc.xip.as_ptr() as usize);
        if self.mem.is_some() && key == self.mem_key {
            return;
        }
        // (Linux: the mapping moved the Soc's buffers, so a changed key is another Soc)
        #[cfg(target_os = "linux")]
        assert!(self.mem.is_none(), "an engine serves one Soc (release it first)");
        self.mem = None;
        let m = GuestMem::new(soc);
        self.ctx.g = m.g as u64;
        self.ctx.f = m.f as u64;
        self.mem = Some(m);
        self.mem_key = (soc.ram.data.as_ptr() as usize, soc.sram2.data.as_ptr() as usize, soc.ovl.data.as_ptr() as usize, soc.xip.as_ptr() as usize);
        let _ = XIP_BASE;
    }

    /// Give the Soc its memory back (Linux: before the Soc is dropped or run without this engine).
    pub fn release(&mut self, soc: &mut Soc) {
        if let Some(m) = self.mem.take() {
            m.release(soc);
        }
        self.mem_key = (0, 0, 0, 0);
        self.flush();
    }

    // ---------------------------------------------------------------- blocks
    fn way<H: Host>(&mut self, cpu: &mut Cpu, soc: &mut H, pc: u32) -> Result<Way, CoreError> {
        if let Some(b) = self.blocks.get(&pc) {
            return Ok(Way::Trans(b.host));
        }
        if let Some(&glued) = self.interp_pcs.get(&pc) {
            return Ok(Way::Interp(glued));
        }
        let Some((_, start, len)) = cpu.block_at(soc, pc)? else { return Ok(Way::Step) };
        let mut ops: Vec<_> = cpu.bops[start as usize..(start + len) as usize].to_vec();
        let ops0_glue = ops[0].glue;
        if !self.precise {
            perf_glue(&mut ops);
        }
        let t0 = std::time::Instant::now();
        let at = self.arena.used;
        let counter = match self.counters.as_mut() {
            Some(c) => {
                let nxt = self.counter_of.len();
                let i = *self.counter_of.entry(pc).or_insert(nxt);
                assert!(i < c.len(), "breakdown counters full");
                Some(&mut c[i] as *mut u64 as u64)
            }
            None => None,
        };
        // an if-else block at the end: its then-part, when it can be translated in line
        let mut then = None;
        let mut span_end = 0;
        let mut at_pc = pc;
        for o in &ops {
            if let fm1_core::engine_api::Fast::IfBlk { has_else: true, then_d, else_d, .. } = o.fast {
                let next = at_pc.wrapping_add(o.len as u32);
                let te = next.wrapping_add(then_d as u32);
                if let Some((_, st, len)) = cpu.block_at(soc, next)? {
                    let tops: Vec<_> = cpu.bops[st as usize..(st + len) as usize].to_vec();
                    then = trans::then_part(&tops, next, te, &cpu.swaps);
                    span_end = te.wrapping_add(else_d as u32);
                }
            }
            at_pc = at_pc.wrapping_add(o.len as u32);
        }
        match trans::translate(pc, &ops, &cpu.swaps, at, self.glob, self.precise, &mut self.ops, counter, &mut self.preds, then.as_deref()) {
            None => {
                let glued = ops0_glue;
                // (a RAM pc's careful head may change with its code: not remembered)
                if (0x0200_0000..0x0400_0000).contains(&pc) {
                    self.interp_pcs.insert(pc, glued);
                }
                Ok(Way::Interp(glued))
            }
            Some(out) => {
                if !self.arena.room(out.words.len() + 64) {
                    self.flush();
                    return self.way(cpu, soc, pc);
                }
                let host = self.arena.put(&out.words);
                debug_assert_eq!(host, at);
                for s in &out.sites {
                    self.sites.push((host + s.start, s.len, host + s.stub));
                }
                for l in &out.links {
                    if let Some(b) = l.bcond {
                        self.bconds.insert(host + l.slot, host + b);
                    }
                }
                let ram = !(0x0200_0000..0x0400_0000).contains(&pc);
                let bytes = if ram {
                    let off = pc.wrapping_sub(RAM_BASE) as usize;
                    let r = ram_of(soc);
                    let end = out.end_pc.max(if then.is_some() { span_end } else { 0 });
                    Some(r[off..(off + (end - pc) as usize + 6).min(r.len())].to_vec())
                } else {
                    None
                };
                self.stats.translated += 1;
                self.stats.escapes_static += out.escapes as u64;
                self.stats.trans_ns += t0.elapsed().as_nanos() as u64;
                self.table_put(pc, host);
                self.blocks.insert(pc, Blk { pc, end: out.end_pc, host, nops: out.nops, ram, bytes, incoming: vec![], classes: out.classes, overhead: out.overhead });
                Ok(Way::Trans(host))
            }
        }
    }

    /// (M2b, perf mode) A rep loop in progress (and nothing else, `rep_only`), at pc in its body:
    /// the body from pc to the loop's end translated with an exit there (`Glob::rep_exit`), the
    /// dispatcher counting the laps down as `Cpu::finish` does. Only XIP code (never rewritten),
    /// and only bodies without a jump that the block at pc reaches exactly; None: the interpreter.
    fn rep_way<H: Host>(&mut self, cpu: &mut Cpu, soc: &mut H, pc: u32) -> Result<Option<usize>, CoreError> {
        let end = cpu.rep_end;
        // (M2c) the laps counted in line: from the loop's start, by a register (`Glob::rep_loop`)
        let lp = if pc == cpu.rep_start && !trans::dbg_sw(12) { Some(cpu.rep_reg.map_or(16, |r| r as u8)) } else { None };
        if let Some(&(h, l)) = self.rep_tr.get(&(pc, end)) {
            if l == lp {
                return Ok(h);
            }
        }
        // (RAM code: its bytes are kept, `revalidate` drops the entry when they change)
        if !(0x0200_0000..0x0400_0000).contains(&pc) {
            let off = pc.wrapping_sub(RAM_BASE) as usize;
            let r = ram_of(soc);
            let n = (end.wrapping_sub(pc) as usize + 6).min(r.len().saturating_sub(off));
            match r.get(off..off + n) {
                Some(b) => {
                    self.rep_bytes.insert((pc, end), b.to_vec());
                }
                None => return Ok(None),
            }
        }
        let Some((_, start, len)) = cpu.block_at(soc, pc)? else {
            self.rep_tr.insert((pc, end), (None, lp));
            return Ok(None);
        };
        let mut all: Vec<_> = cpu.bops[start as usize..(start + len) as usize].to_vec();
        if !self.precise {
            perf_glue(&mut all);
        }
        let mut at = pc;
        let mut ops = vec![];
        for o in &all {
            if at == end {
                break;
            }
            let jumps = match o.fast {
                fm1_core::engine_api::Fast::Swap { idx } => cpu.swaps[idx as usize].1.may_jump(),
                f => f.may_jump(),
            };
            if jumps || matches!(o.fast, fm1_core::engine_api::Fast::IfBlk { .. }) {
                break;
            }
            ops.push(*o);
            at = at.wrapping_add(o.len as u32);
        }
        // (a glued head's second instruction past the end, or the body not reached: not this way)
        if at != end || ops.last().is_some_and(|o| o.glue) {
            if std::env::var_os("ENG_REP_DBG").is_some() {
                eprintln!("rep {pc:#x}..{end:#x} not: at {at:#x}, ops {:?}", all.iter().map(|o| format!("{:?}{}{}", o.fast, if o.pair_head { "#" } else { "" }, if o.glue { "g" } else { "" })).collect::<Vec<_>>());
            }
            self.rep_tr.insert((pc, end), (None, lp));
            return Ok(None);
        }
        let at_idx = self.arena.used;
        let mut g = self.glob;
        g.rep_exit = true;
        g.rep_loop = lp;
        let h = match trans::translate(pc, &ops, &cpu.swaps, at_idx, g, self.precise, &mut self.ops, None, &mut self.preds, None) {
            None => None,
            Some(out) => {
                if !self.arena.room(out.words.len() + 64) {
                    self.flush();
                    return self.rep_way(cpu, soc, pc);
                }
                let host = self.arena.put(&out.words);
                for s in &out.sites {
                    self.sites.push((host + s.start, s.len, host + s.stub));
                }
                for l in &out.links {
                    if let Some(b) = l.bcond {
                        self.bconds.insert(host + l.slot, host + b);
                    }
                }
                self.stats.translated += 1;
                Some(host)
            }
        };
        if std::env::var_os("ENG_REP_DBG").is_some() {
            eprintln!("rep {pc:#x}..{end:#x} {}: ops {:?}", if h.is_some() { "translated" } else { "first op careful" }, ops.iter().map(|o| format!("{:?}{}{}", o.fast, if o.pair_head { "#" } else { "" }, if o.glue { "g" } else { "" })).collect::<Vec<_>>());
        }
        self.rep_tr.insert((pc, end), (h, lp));
        Ok(h)
    }

    fn table_put(&mut self, pc: u32, host: usize) {
        let i = ((pc >> 1) & ((1 << TAB_BITS) - 1)) as usize;
        self.table[i] = Entry { pc: pc as u64, host: self.arena.at(host) as u64 };
    }

    /// Link the exit slot at arena index `slot` to the translation of `target`.
    fn link(&mut self, slot: usize, target: u32, host: usize) {
        let orig = self.arena.word(slot);
        let w = Asm::patch_branch(0x1400_0000, slot as i64, host as i64).expect("code within reach");
        self.arena.patch(slot, w);
        let mut inc = vec![(slot, orig)];
        if let Some(&bc) = self.bconds.get(&slot) {
            let ow = self.arena.word(bc);
            if let Some(nw) = Asm::patch_branch(ow, bc as i64, host as i64) {
                self.arena.patch(bc, nw);
                inc.push((bc, ow));
            }
        }
        self.stats.links += 1;
        if let Some(b) = self.blocks.get_mut(&target) {
            b.incoming.extend(inc);
        }
    }

    fn invalidate(&mut self, pc: u32) {
        if let Some(b) = self.blocks.remove(&pc) {
            for (at, w) in b.incoming {
                self.arena.patch(at, w);
            }
            let i = ((pc >> 1) & ((1 << TAB_BITS) - 1)) as usize;
            if self.table[i].pc == pc as u64 {
                self.table[i] = Entry { pc: u64::MAX, host: 0 };
            }
            self.stats.invalidated += 1;
        }
    }

    /// RAM code may have changed (the bus counted writes to code words): every RAM translation
    /// whose bytes differ from memory goes.
    fn revalidate<H: Host>(&mut self, soc: &mut H) {
        let r = ram_of(soc);
        let stale: Vec<u32> = self
            .blocks
            .values()
            .filter(|b| b.ram)
            .filter(|b| {
                let off = b.pc.wrapping_sub(RAM_BASE) as usize;
                let by = b.bytes.as_ref().unwrap();
                r.get(off..off + by.len()) != Some(&by[..])
            })
            .map(|b| b.pc)
            .collect();
        for pc in stale {
            self.invalidate(pc);
        }
        // (M2b) rep bodies in RAM whose bytes changed (their code stays in the arena, unused)
        let gone: Vec<(u32, u32)> = self
            .rep_bytes
            .iter()
            .filter(|(&(pc, _), by)| {
                let off = pc.wrapping_sub(RAM_BASE) as usize;
                r.get(off..off + by.len()) != Some(&by[..])
            })
            .map(|(&k, _)| k)
            .collect();
        for k in gone {
            self.rep_bytes.remove(&k);
            self.rep_tr.remove(&k);
        }
        self.interp_pcs.retain(|pc, _| (0x0200_0000..0x0400_0000).contains(pc));
    }

    #[inline]
    fn check_writes<H: Host>(&mut self, soc: &mut H) -> bool {
        soc.sync_xip_map(self.mem.as_mut());
        let w = soc.writes();
        if w != self.seen_writes {
            self.seen_writes = w;
            self.revalidate(soc);
            return true;
        }
        false
    }

    /// Forget all translations (a full arena).
    pub fn flush(&mut self) {
        self.blocks.clear();
        self.interp_pcs.clear();
        self.rep_tr.clear();
        self.rep_bytes.clear();
        self.sites.clear();
        self.bconds.clear();
        self.ops.clear();
        self.preds.clear();
        self.table.iter_mut().for_each(|e| *e = Entry { pc: u64::MAX, host: 0 });
        self.arena.reset();
        self.epoch += 1;
        self.stubs();
    }

    // ---------------------------------------------------------------- the dispatcher
    /// `Cpu::run_fast` for core 0, translated. Returns (instructions run, due).
    pub fn run_fast(&mut self, cpu: &mut Cpu, soc: &mut Soc, budget: u32) -> Result<(u32, bool), CoreError> {
        if cpu.cost_model || cpu.stop_pc != 0 || soc.xip_cache.is_some() || soc.strict_align || cpu.jit_on {
            self.stats.fallback_calls += 1;
            if self.stats.fallback_calls == 1 && std::env::var_os("ENG_WHY").is_some() {
                eprintln!("fallback: pc_win {:?} cost {} stop_pc {} xip_cache {} strict {} jit {}", cpu.pc_win, cpu.cost_model, cpu.stop_pc, soc.xip_cache.is_some(), soc.strict_align, cpu.jit_on);
            }
            return cpu.run_fast(soc, budget);
        }
        self.ensure_mem(soc);
        self.check_writes(soc);
        if cpu.pc_win != self.win {
            // translations are made for the PC limits in force (code outside them is the
            // interpreter's): new limits, new translations
            self.win = cpu.pc_win;
            self.flush();
        }
        // (the hle1 core keeps the pointers code reads plain words through up to date here)
        #[cfg(feature = "h1core")]
        if self.glob.inl.is_some_and(|i| !i.ptr.is_empty() || i.gpio.is_some() || i.plain.is_some()) {
            let _ = fm1_core::Bus::jit_mem(soc);
        }
        // (M2) core 1's worker: checkpoints poll its request flag (translations made for it)
        #[cfg(feature = "h1core")]
        {
            static NONE: u8 = 0;
            let req = fm1_soc::par::req_flag(soc) as u64;
            self.ctx.req = if req != 0 { req } else { &NONE as *const u8 as u64 };
            // (once core 1 has a worker, for good: translations are made polling from then on)
            if !self.precise && soc.cpu1_threaded && !self.glob.poll {
                self.glob.poll = true;
                self.flush();
            }
        }
        self.set_fns::<Soc>();
        self.run_in(cpu, soc, budget)
    }

    /// (M2b) `run_fast` for core 1 on its worker thread (`par::Runner`): perf mode, the worker's
    /// bus as the host.
    #[cfg(feature = "h1core")]
    pub fn run_core1(&mut self, cpu: &mut Cpu, bus: &mut ParBus<'_>, budget: u32) -> Result<(u32, bool), CoreError> {
        debug_assert!(self.core1);
        if cpu.cost_model || cpu.stop_pc != 0 || cpu.jit_on {
            self.stats.fallback_calls += 1;
            return cpu.run_fast(bus, budget);
        }
        self.check_writes(bus);
        if cpu.pc_win != self.win {
            self.win = cpu.pc_win;
            self.flush();
        }
        self.set_fns::<ParBus<'_>>();
        self.ctx.probe_pc = bus.probe.map_or(u32::MAX, |p| p.0) as u64;
        let r = self.run_in(cpu, bus, budget);
        self.ctx.probe_pc = u32::MAX as u64;
        r
    }

    fn run_in<H: Host>(&mut self, cpu: &mut Cpu, soc: &mut H, budget: u32) -> Result<(u32, bool), CoreError> {
        self.ctx.cpu = cpu as *mut Cpu as u64;
        self.ctx.soc = soc as *mut H as u64;
        self.ctx.eng = self as *mut Engine as u64;
        let mut n = 0u32;
        let mut mid_glue = false;
        let mut interp_left = 0i64;
        loop {
            if n >= budget {
                if mid_glue {
                    cpu.hold_irq = 1;
                }
                return Ok((n, false));
            }
            let pc = cpu.pc;
            // (the PC limits: a block lookup is where upstream's loop checks them)
            let mut outside = false;
            if cpu.pc_win.is_some() {
                let (o, trip) = cpu.pc_enter(pc);
                if trip {
                    cpu.pc_trip = true;
                    if mid_glue {
                        cpu.hold_irq = 1;
                    }
                    return Ok((n, false));
                }
                outside = o;
            }
            let rep = !self.precise && interp_left <= 0 && !outside && rep_only(cpu) && pc >= cpu.rep_start && pc < cpu.rep_end && rep_on();
            let way = if rep {
                self.rep_way(cpu, soc, pc)?.map(Way::Trans)
            } else if careful_state(cpu) || interp_left > 0 || outside { None } else { Some(self.way(cpu, soc, pc)?) };
            match way {
                Some(Way::Step) => {
                    self.stats.steps_returned += 1;
                    return Ok((n, false));
                }
                Some(Way::Trans(host)) => {
                    let cyc = soc.clk();
                    let base = if n == 0 { cyc } else { cyc + 1 };
                    let room = soc.due() as i64 - base as i64;
                    let brem = (budget - n) as i64;
                    let r = brem.min(if n == 0 { room.max(1) } else { room.max(0) });
                    if r <= 0 {
                        soc.set_clk(base);
                        if mid_glue {
                            cpu.hold_irq = 1;
                        }
                        return Ok((n, true));
                    }
                    let c = &mut *self.ctx;
                    c.base = base;
                    c.r = r;
                    c.brem = brem as u64;
                    c.budget = r;
                    c.regs = cpu.regs;
                    c.rets = cpu.rets;
                    c.sp = cpu.sp;
                    c.flags = cpu.flags;
                    c.n0 = n as u64;
                    c.btot = budget as u64;
                    c.stop_extra = 0;
                    c.pend = soc.pending() as u64;
                    let f: extern "C" fn(*mut Ctx, u64) = unsafe { std::mem::transmute(self.arena.at(self.enter)) };
                    self.stats.entries += 1;
                    if self.trace {
                        eprintln!("  enter {pc:#x} n {n} r {r} base {base} next_due {}", soc.due());
                    }
                    if self.count {
                        let a = counters();
                        f(&mut *self.ctx, self.arena.at(host) as u64);
                        let b = counters();
                        self.in_insns += b.0 - a.0;
                        self.in_cycles += b.1 - a.1;
                    } else {
                        f(&mut *self.ctx, self.arena.at(host) as u64);
                    }
                    let c = &mut *self.ctx;
                    cpu.regs = c.regs;
                    cpu.rets = c.rets;
                    cpu.sp = c.sp;
                    cpu.flags = c.flags;
                    cpu.pc = c.pc;
                    let mut rep_done = false;
                    if rep && c.reason & REP_DONE != 0 {
                        // (M2c: the code counted the loop down to its end itself)
                        cpu.rep_end = 0;
                        rep_done = true;
                    } else if rep && cpu.pc == cpu.rep_end && c.reason & MID_GLUE == 0 {
                        // (a rep body ran to the loop's end: `Cpu::finish`'s count-down)
                        self.rep_laps += 1;
                        let left = match cpu.rep_reg {
                            Some(r) => {
                                cpu.regs[r] = cpu.regs[r].wrapping_sub(1);
                                cpu.regs[r]
                            }
                            None => {
                                cpu.rep_count -= 1;
                                cpu.rep_count
                            }
                        };
                        if left != 0 {
                            cpu.pc = cpu.rep_start;
                        } else {
                            cpu.rep_end = 0;
                            rep_done = true;
                        }
                    }
                    let j = c.r - c.budget;
                    // (the event stub may have moved the entry on: n0, base)
                    let ran = c.n0 as i64 - n as i64 + j;
                    if j > 0 {
                        soc.set_clk(c.base + j as u64 - 1);
                    }
                    if ran > 0 {
                        n += ran as u32;
                        cpu.insn_count += ran as u64;
                        self.stats.trans_insns += ran as u64;
                    }
                    let reason = c.reason;
                    // (the loop ended: an interrupt pending is taken now, as after the careful
                    // path's last lap)
                    if rep_done && soc.pending() {
                        self.stats.exits[(reason & 7) as usize] += 1;
                        return Ok((n, false));
                    }
                    if self.trace {
                        eprintln!("  exit pc {:#x} reason {reason:#x} j {j} ran {ran}", c.pc);
                    }
                    mid_glue = reason & MID_GLUE != 0;
                    if reason & PRED != 0 {
                        // (left inside a then-part: the construct is in progress, as the careful
                        // path would have it)
                        let (te, ee, ts) = self.preds[c.slot as usize];
                        cpu.pred_skips.retain(|&(t, _, _)| t != te);
                        cpu.pred_skips.push((te, ee, ts));
                    }
                    if reason & ENDC != 0 && soc.pending() {
                        return Ok((n, false));
                    }
                    // (perf: a store or escape left with an interrupt to take: `deliverable`)
                    if !self.precise && reason & 0xff == R_STOP && reason & (MID_GLUE | PRED) == 0 && (soc.must_leave() || soc.deliverable(cpu)) {
                        self.stats.exits[(reason & 7) as usize] += 1;
                        return Ok((n, false));
                    }
                    self.stats.exits[(reason & 7) as usize] += 1;
                    match reason & 0xff {
                        R_LINK => {
                            let (cs, target) = (c.slot, c.pc);
                            let slot = self.arena.index_of(cs as *const u32).expect("slot in the arena");
                            let epoch = self.epoch;
                            // (a target that does not decode is an error only once it runs: the
                            // loop's own lookup raises it then, as upstream's would)
                            if let Ok(Way::Trans(h)) = self.way(cpu, soc, target) {
                                // (translating may have flushed the arena: the slot is gone then)
                                if self.epoch == epoch {
                                    self.link(slot, target, h);
                                }
                            }
                        }
                        R_LOOKUP => {
                            let t = c.pc;
                            // (translated, or its table slot was another pc's: list it again)
                            if let Ok(Way::Trans(h)) = self.way(cpu, soc, t) {
                                self.table_put(t, h);
                            }
                        }
                        R_NOFIT => interp_left = self.ctx.budget,
                        R_CHECK => {
                            if c.stop_extra != 0 {
                                // (the event stub spent the next instruction's tick already)
                                return Ok((n, true));
                            }
                            let due = soc.clk() + 1 >= soc.due();
                            if due {
                                let c = soc.clk();
                                soc.set_clk(c + 1);
                            }
                            if mid_glue {
                                cpu.hold_irq = 1;
                            }
                            return Ok((n, due));
                        }
                        _ => {}
                    }
                    if self.check_writes(soc) {
                        continue;
                    }
                }
                None | Some(Way::Interp(_)) => {
                    let glued = match way {
                        Some(Way::Interp(g)) => g,
                        _ => {
                            // (careful state, or the rest of a block that did not fit)
                            let Some((_, start, _)) = cpu.block_at(soc, pc)? else {
                                self.stats.steps_returned += 1;
                                return Ok((n, false));
                            };
                            cpu.bops[start as usize].glue && !careful_state(cpu)
                        }
                    };
                    if n > 0 && soc.tick_due() {
                        if mid_glue {
                            cpu.hold_irq = 1;
                        }
                        return Ok((n, true));
                    }
                    mid_glue = false;
                    let m = if glued { 2.min(budget - n) } else { 1 };
                    if self.interp_hist.is_some() {
                        let key = match cpu.block_at(soc, pc)? {
                            Some((_, st, _)) => {
                                let o = cpu.bops[st as usize];
                                let f = format!("{:?}", o.fast);
                                let mut f = f.split([' ', '{']).next().unwrap_or("").to_string();
                                if let fm1_core::engine_api::Fast::Raw { route, raw } = o.fast {
                                    f = if matches!(route, 39 | 41) { format!("Raw route {route} {raw:08x}") } else { format!("Raw route {route}") };
                                }
                                if let fm1_core::engine_api::Fast::Swap { idx } = o.fast {
                                    let (h, t, _) = cpu.swaps[idx as usize];
                                    f = format!("Swap head {h:?} tail {t:?}");
                                }
                                if let fm1_core::engine_api::Fast::IfBlk { has_else, fam, .. } = o.fast {
                                    f = format!("IfBlk(else={has_else},fam={fam})");
                                }
                                format!("{f} careful={} head={} glue={} state={}{}", o.careful, o.pair_head, o.glue, careful_state(cpu),
                                    if careful_state(cpu) { format!("(pair {} pred {} rep {} hold {})", cpu.pair_pending.is_some() as u8, cpu.pred_skips.len(), (cpu.rep_end != 0) as u8, cpu.hold_irq) } else { String::new() })
                            }
                            None => "none".into(),
                        };
                        *self.interp_hist.as_mut().unwrap().entry(key).or_insert(0) += 1;
                    }
                    let was = careful_state(cpu);
                    let (k, due) = cpu.run_fast(soc, m)?;
                    if self.trace {
                        eprintln!("  interp {pc:#x} m {m} -> k {k} due {due} pc {:#x}", cpu.pc);
                    }
                    self.stats.interp_calls += 1;
                    self.stats.interp_insns += k as u64;
                    n += k;
                    interp_left -= k as i64;
                    if due {
                        return Ok((n, true));
                    }
                    if k == 0 {
                        self.stats.steps_returned += 1;
                        return Ok((n, false));
                    }
                    if was && !careful_state(cpu) && soc.pending() {
                        return Ok((n, false));
                    }
                    self.check_writes(soc);
                }
            }
        }
    }

    /// Host instructions per guest instruction of each translated block, statically, by op
    /// class (the density breakdown), weighted by `counts` (block pc → executions).
    pub fn breakdown(&self, counts: &HashMap<u32, u64>) -> (Vec<(u64, u64)>, u64, u64) {
        let mut cls = vec![(0u64, 0u64); 16];
        let (mut over, mut gi) = (0u64, 0u64);
        for (pc, &k) in counts {
            if let Some(b) = self.blocks.get(pc) {
                for &(c, h) in &b.classes {
                    cls[c as usize].0 += k * h as u64;
                    cls[c as usize].1 += k;
                }
                over += k * b.overhead as u64;
                gi += k * b.nops as u64;
            }
        }
        (cls, over, gi)
    }

    /// Escapes by op kind (ENG_INTERP_HIST runs).
    pub fn esc_hist(&self) -> Vec<(String, u64)> {
        let mut h: HashMap<String, u64> = HashMap::new();
        for (i, &n) in self.esc_count.iter().enumerate() {
            if n > 0 {
                let f = format!("{:?}", self.ops[i].f);
                let key = match self.ops[i].f {
                    fm1_core::engine_api::Fast::Raw { route, raw } => format!("Raw route {route} ({:#x})", raw & 0xffff),
                    _ => f.split([' ', '{']).next().unwrap_or("").to_string(),
                };
                // (ENG_ESC_PC: by pc too)
                let key = if std::env::var_os("ENG_ESC_PC").is_some() { format!("{key} {:#x} {:?}", self.ops[i].pc, self.ops[i].f) } else { key };
                *h.entry(key).or_insert(0) += n;
            }
        }
        let mut v: Vec<_> = h.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v
    }

    pub fn code_range(&self) -> (usize, usize) {
        (self.arena.base as usize, self.arena.base as usize + self.arena.used * 4)
    }
}

/// The peripheral words translated code may access itself, as the bus offers them (the hle1
/// core: `Bus::jit_mmio`, `jit_mmio_ptr`, `jit_t4`, by register). Every SFR word is asked once.
fn inline_io() -> Option<&'static trans::InlineIo> {
    static I: std::sync::OnceLock<Option<trans::InlineIo>> = std::sync::OnceLock::new();
    I.get_or_init(|| {
        if std::env::var("ENG_INLINE_IO").is_ok_and(|v| v == "0") {
            return None;
        }
        #[cfg(feature = "h1core")]
        {
            use fm1_core::Bus;
            let mut inl = trans::InlineIo::default();
            for a in (0x1_0000u32..0x6_0000).chain(0x1ee_0000..0x1f0_0000).step_by(4) {
                if let Some(off) = <Soc as Bus>::jit_mmio_ptr(a) {
                    inl.ptr.push((a, off));
                } else if let Some((off, clear)) = <Soc as Bus>::jit_mmio(a, false) {
                    inl.ld.push((a, off, clear));
                }
                if let Some((off, _)) = <Soc as Bus>::jit_mmio(a, true) {
                    inl.st.push((a, off));
                }
            }
            inl.t4 = <Soc as Bus>::jit_t4().and_then(|t| {
                // (the offsets the translator's immediate forms reach: as the core's own JIT checks)
                let ok = [t.in_isr, t.core1, t.watch, t.isr_watch].iter().all(|&o| o < 4096)
                    && [t.on, t.streak, t.isr_streak].iter().all(|&o| o % 4 == 0 && o < 16384)
                    && [t.base, t.last, t.isr_last, t.hz].iter().all(|&o| o % 8 == 0 && o < 32768);
                ok.then_some(trans::T4 {
                    addr: t.addr, block: t.block, base: t.base, last: t.last, streak: t.streak, isr_last: t.isr_last, isr_streak: t.isr_streak,
                    watch: t.watch, isr_watch: t.isr_watch, in_isr: t.in_isr, core1: t.core1, on: t.on, hz: t.hz, rate: t.rate, close: t.close,
                    isr_plain: !trans::dbg_sw(10),
                })
            });
            // (M2d) GPIO port A's output word and P33's CON written in code (the offsets the
            // emitters' immediate forms reach; else through the helper as before)
            inl.gpio = fm1_soc::Soc::jit_gpio_a().filter(|g| g.pa_out % 4 == 0 && g.pa_out < 16384 && g.sr_shift % 2 == 0 && g.sr_shift < 8192 && g.ph_out % 4 == 0 && g.ph_out < 16384).map(|g| trans::GpioA {
                fast: g.fast, periph: g.periph, pa_out: g.pa_out, sr_shift: g.sr_shift, sfr_ptr: g.sfr_ptr, ph_out: g.ph_out,
            });
            inl.p33 = fm1_soc::Soc::jit_p33().filter(|q| q.con % 4 == 0 && q.con < 16384 && q.dat % 4 == 0 && q.dat < 16384 && q.step < 4096 && q.cmd < 4096 && q.addr % 2 == 0 && q.addr < 8192 && q.regs % 8 == 0 && q.regs < 32768).map(|q| trans::P33Port {
                p33: q.p33, con: q.con, dat: q.dat, step: q.step, cmd: q.cmd, addr: q.addr, regs: q.regs,
            });
            inl.adc = fm1_soc::Soc::jit_adc()
                .filter(|d| d.con % 4 == 0 && d.con < 16384 && d.value % 2 == 0 && d.value < 8160 && d.done < 4096 && d.irq < 4096 && d.sample % 2 == 0 && d.sample < 8192)
                .map(|d| trans::AdcPort { fast: d.fast, periph: d.periph, con: d.con, value: d.value, done: d.done, irq: d.irq, sample: d.sample });
            inl.plain = fm1_soc::Soc::jit_sfr_plain().filter(|(off, r)| off % 8 == 0 && *off < 32768 && r.iter().all(|&(lo, hi, _)| lo < hi && lo % 4 == 0 && hi - lo < 4096));
            inl.usb = fm1_soc::Soc::jit_usb().filter(|&(_, cable, con1)| cable < 4096 && con1 % 4 == 0 && con1 < 16384);
            if std::env::var_os("ENG_WHY").is_some() {
                eprintln!("inline I/O: gpio {:?} p33 {:?} adc {:?} plain {:?} usb {:?}", inl.gpio, inl.p33, inl.adc, inl.plain, inl.usb);
            }
            if !inl.ptr.is_empty() || !inl.ld.is_empty() || !inl.st.is_empty() || inl.t4.is_some() || inl.gpio.is_some() || inl.p33.is_some() || inl.adc.is_some() || inl.plain.is_some() || inl.usb.is_some() {
                return Some(inl);
            }
        }
        None
    })
    .as_ref()
}

/// Where a `Vec<u8>` keeps its length (Rust does not fix the field order of `Vec`: this build's,
/// found from a vector of known length and capacity).
fn vec_len_off() -> u32 {
    assert_eq!(std::mem::size_of::<Vec<u8>>(), 3 * std::mem::size_of::<usize>());
    let mut v: Vec<u8> = Vec::with_capacity(64);
    v.extend_from_slice(&[1, 2, 3]);
    // SAFETY: a Vec is three usizes (asserted); the copy is only read
    let w: [usize; 3] = unsafe { std::mem::transmute_copy(&v) };
    let i = w.iter().position(|&x| x == 3).expect("a Vec's length field");
    assert!(w.iter().filter(|&&x| x == 3).count() == 1);
    (i * std::mem::size_of::<usize>()) as u32
}

/// store the pinned guest registers to the context
fn store_regs(a: &mut Asm) {
    for i in 0..5 {
        a.ldstp(false, false, 2, GR[2 * i], GR[2 * i + 1], CTX, 8 * i as i32);
    }
    for i in 5..8 {
        a.ldstp(false, false, 2, GR[2 * i], GR[2 * i + 1], CTX, 8 * i as i32);
    }
    a.ldstp(false, false, 2, RETS, GSP, CTX, O_RETS as i32);
}
fn load_regs(a: &mut Asm) {
    for i in 0..8 {
        a.ldstp(false, true, 2, GR[2 * i], GR[2 * i + 1], CTX, 8 * i as i32);
    }
    a.ldstp(false, true, 2, RETS, GSP, CTX, O_RETS as i32);
}

// ---------------------------------------------------------------- helpers (called from code)
/// The RAM's bytes, through the host's JIT memory view (both hosts have one).
fn ram_of<H: Bus>(h: &mut H) -> &'static [u8] {
    let j = h.jit_mem().expect("the host has a RAM view");
    // SAFETY: the RAM does not move while a machine runs (the guest mapping is over it)
    unsafe { std::slice::from_raw_parts(j.ram, j.ram_len as usize) }
}

#[inline]
unsafe fn parts<'a, H: Host>(c: *mut Ctx) -> (&'a mut Ctx, &'a mut Engine, &'a mut H, &'a mut Cpu) {
    let c = &mut *c;
    let e = &mut *(c.eng as *mut Engine);
    let s = &mut *(c.soc as *mut H);
    let p = &mut *(c.cpu as *mut Cpu);
    (c, e, s, p)
}

pub const HX_IO: usize = 0;
pub const HX_ESC: usize = 1;
pub const HX_WIN: usize = 2;
pub const HX_RMW: usize = 3;
/// (M0's counts had the event helper's instructions in the translated code's)
pub const HX_EVENT: usize = 4;
pub const HX_NAMES: [&str; 5] = ["io", "escape", "window", "io rmw", "event"];

/// Counting mode: a helper's own instructions (from `t0`), in all and by helper.
#[inline]
fn count_out(c: &mut Ctx, e: &mut Engine, k: usize, t0: u64) {
    let d = counters().0 - t0;
    c.out_insns += d;
    c.out_calls += 1;
    e.stats.hx[k].0 += d;
    e.stats.hx[k].1 += 1;
}

/// (M2, perf mode) An interrupt core 0 would take now: pending, and its level allowed. A store or
/// an escape that makes one so leaves translated code after its op (stop), and the dispatcher
/// returns for `run_blocks` to take it there, as the chip takes it at the next instruction (and
/// precise mode at upstream's point). Waiting for the next checkpoint let FreeRTOS firmwares run
/// on past a yield they had just raised (Baud Girl, stock).
#[inline]
fn deliverable(soc: &Soc, cpu: &Cpu) -> bool {
    soc.periph.any_pending() && soc.pending_irq().is_some_and(|(_, p)| cpu.irq_ready(p))
}

/// The clock to the running instruction's tick (k_rem: the block's ops from this one on).
#[inline]
fn sync_in<H: Host>(c: &Ctx, soc: &mut H, krem: i64) -> i64 {
    let i = c.r - c.budget - krem;
    soc.set_clk(c.base.wrapping_add(i as u64));
    i
}
/// After an access: the clock as the access left it (an idle skip moves it), and what the entry
/// may still run (a write may have brought the next event closer). True: stop after this op.
#[inline]
fn sync_out<H: Host>(c: &mut Ctx, soc: &mut H, i: i64, precise: bool) -> bool {
    let now = c.base.wrapping_add(i as u64);
    if soc.clk() != now {
        c.base = c.base.wrapping_add(soc.clk().wrapping_sub(now));
    }
    let room = soc.due() as i64 - c.base as i64;
    let r2 = (c.brem as i64).min((i + 1).max(room));
    c.budget += r2 - c.r;
    c.r = r2;
    precise && c.budget < 0
}

extern "C" fn h_io<H: Host>(cp: *mut Ctx, addr: u64, val: u64, info: u64) -> Ret2 {
    let t0 = if unsafe { (*((*cp).eng as *mut Engine)).count } { counters().0 } else { 0 };
    let (c, e, soc, cpu) = unsafe { parts::<H>(cp) };
    e.stats.io_calls += 1;
    let a = addr as u32;
    let i = sync_in(c, soc, ((info >> 8) & 0xff) as i64);
    let v = match (info & 0xff) as u32 {
        trans::IO_LD8 => soc.read8(a) as u32,
        trans::IO_LD8S => soc.read8(a) as i8 as i32 as u32,
        trans::IO_LD16 => soc.read16(a) as u32,
        trans::IO_LD16S => soc.read16(a) as i16 as i32 as u32,
        trans::IO_LD32 => soc.read32(a),
        trans::IO_ST8 => {
            soc.write8(a, val as u8);
            0
        }
        trans::IO_ST16 => {
            soc.write16(a, val as u16);
            0
        }
        _ => {
            soc.write32(a, val as u32);
            0
        }
    };
    let mut stop = sync_out(c, soc, i, e.precise);
    stop |= e.check_writes(soc);
    c.pend = soc.pending() as u64;
    if !e.precise && (c.pend != 0 && (info & 0xff) as u32 >= trans::IO_ST8 && soc.deliverable(cpu) || H::CORE1 && soc.must_leave()) {
        stop = true;
    }
    if e.count {
        if let Some(h) = e.io_hist.as_mut() {
            let x = h.entry((a, (info & 0xff) as u32)).or_insert((0, 0));
            x.0 += 1;
            x.1 += counters().0 - t0;
        }
        count_out(c, e, HX_IO, t0);
    }
    Ret2 { v: v as u64, flag: stop as u64 }
}

extern "C" fn h_esc<H: Host>(cp: *mut Ctx, op: u64, krem: u64) -> Ret2 {
    let t0 = if unsafe { (*((*cp).eng as *mut Engine)).count } { counters().0 } else { 0 };
    let (c, e, soc, cpu) = unsafe { parts::<H>(cp) };
    e.stats.esc_calls += 1;
    if e.interp_hist.is_some() {
        if e.esc_count.len() <= op as usize {
            e.esc_count.resize(op as usize + 1, 0);
        }
        e.esc_count[op as usize] += 1;
    }
    let d = e.ops[op as usize];
    let i = sync_in(c, soc, krem as i64);
    cpu.regs = c.regs;
    cpu.rets = c.rets;
    cpu.sp = c.sp;
    cpu.flags = c.flags;
    cpu.pc = d.pc;
    let j = cpu.exec_fast(soc, d.f, d.next);
    c.regs = cpu.regs;
    c.rets = cpu.rets;
    c.sp = cpu.sp;
    c.flags = cpu.flags;
    let mut stop = sync_out(c, soc, i, e.precise);
    stop |= careful_state(cpu);
    stop |= e.check_writes(soc);
    c.pend = soc.pending() as u64;
    if !e.precise && (soc.must_leave() || c.pend != 0 && soc.deliverable(cpu)) {
        // (perf: a lock or a byte core 1 holds: back to `run_dual` at once to hand over, as
        // precise mode and upstream do, instead of retrying to the next checkpoint)
        stop = true;
    }
    if e.count {
        count_out(c, e, HX_ESC, t0);
    }
    Ret2 { v: j.unwrap_or(d.next) as u64, flag: stop as u64 }
}

extern "C" fn h_flags(cp: *mut Ctx, op: u64) -> Ret2 {
    let (c, e, _, _) = unsafe { parts::<Soc>(cp) };
    e.stats.flag_calls += 1;
    let d = e.ops[op as usize];
    e.fcpu.regs = c.regs;
    e.fcpu.rets = c.rets;
    e.fcpu.sp = c.sp;
    e.fcpu.flags = c.flags;
    let _ = e.fcpu.exec_fast(&mut NoBus, d.f, d.next);
    c.flags = e.fcpu.flags;
    Ret2 { v: 0, flag: 0 }
}

/// A store from translated code hit a code word: count it as the RAM would have, and drop the
/// translations it changed.
extern "C" fn h_smc<H: Host>(cp: *mut Ctx, addr: u64, words: u64) -> Ret2 {
    let (_, e, soc, _) = unsafe { parts::<H>(cp) };
    e.stats.smc_calls += 1;
    if H::CORE1 {
        // (core 1: the RAM's counter is the main thread's; the same words written again through
        // the bus, a request, count there as the store would have)
        let r = ram_of(soc);
        let a0 = (addr as u32 & !3).wrapping_sub(RAM_BASE) as usize;
        for k in 0..words.max(1) as usize {
            let o = a0 + 4 * k;
            if o + 4 <= r.len() {
                let v = u32::from_le_bytes(r[o..o + 4].try_into().unwrap());
                soc.write32(RAM_BASE + o as u32, v);
            }
        }
    } else {
        bump_writes(soc);
    }
    e.check_writes(soc);
    let (c, _, soc, _) = unsafe { parts::<H>(cp) };
    c.pend = soc.pending() as u64;
    Ret2 { v: 0, flag: 1 }
}

/// Core 0's Soc: count a write to a RAM code word (translated code stored it itself).
fn bump_writes<H: Host>(h: &mut H) {
    // SAFETY: only called with H = Soc (`!H::CORE1`)
    let soc = unsafe { &mut *(h as *mut H as *mut Soc) };
    soc.ram.code_writes += 1;
}

/// Perf mode, a checkpoint found the budget spent: what `run_blocks` does between two calls
/// (the next instruction's tick, the devices, an interrupt), here, then on in translated code at
/// the pc it returns. Leaves (flag 1) where the outer loops must act: the call's budget spent,
/// core 1 released or a lock to hand over, a reset, the PC limits.
extern "C" fn h_event(cp: *mut Ctx, target: u64) -> Ret2 {
    let t0 = if unsafe { (*((*cp).eng as *mut Engine)).count } { counters().0 } else { 0 };
    let r = h_event_in(cp, target);
    let (c, e, _, _) = unsafe { parts::<Soc>(cp) };
    if e.count {
        count_out(c, e, HX_EVENT, t0);
    }
    r
}
fn h_event_in(cp: *mut Ctx, target: u64) -> Ret2 {
    let (c, _e, soc, cpu) = unsafe { parts::<Soc>(cp) };
    let leave = Ret2 { v: target, flag: 1 };
    let j = c.r - c.budget;
    let n = c.n0 as i64 + j;
    if j > 0 {
        soc.periph.cycles = c.base + j as u64 - 1;
    }
    static NO_INCODE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("ENG_NO_INCODE_EVENT").is_some());
    if *NO_INCODE || n >= c.btot as i64 || soc.cpu1_release || soc.waits[0].is_some() || soc.reset_due() || cpu.pc_win.is_some() && cpu.pc_trip {
        return leave;
    }
    // (core 1's worker, if it runs: its requests served here too)
    #[cfg(feature = "h1core")]
    fm1_soc::par::service(soc);
    // the next instruction's tick, and what came due
    if soc.periph.tick() {
        soc.advance(0);
    }
    if soc.reset_due() {
        c.stop_extra = 1;
        return leave;
    }
    cpu.regs = c.regs;
    cpu.rets = c.rets;
    cpu.sp = c.sp;
    cpu.flags = c.flags;
    cpu.pc = target as u32;
    let levels = cpu.irq_levels.len();
    fm1_soc::machine::cpu0_between(cpu, soc);
    if cpu.irq_levels.len() != levels {
        c.events += 1;
    }
    c.regs = cpu.regs;
    c.rets = cpu.rets;
    c.sp = cpu.sp;
    c.flags = cpu.flags;
    // a new entry from here: its first instruction's tick is paid
    let base = soc.periph.cycles;
    let room = soc.periph.next_due as i64 - base as i64;
    let brem = c.btot as i64 - n;
    let r = brem.min(room.max(1));
    c.n0 = n as u64;
    c.base = base;
    c.brem = brem as u64;
    c.r = r;
    c.budget = r;
    c.pend = soc.periph.any_pending() as u64;
    Ret2 { v: cpu.pc as u64, flag: 0 }
}

/// (M2b) The event stub for core 1 on its worker: the job's loop takes core 1's interrupts and
/// ends, so a checkpoint whose budget is spent leaves when the call's budget is spent, a request
/// ended the job, or an interrupt is pending that core 1 would take; else the entry is
/// re-budgeted (the worker's clock: its job's ticks) and the code goes on.
extern "C" fn h_event_c1<H: Host>(cp: *mut Ctx, target: u64) -> Ret2 {
    let t0 = if unsafe { (*((*cp).eng as *mut Engine)).count } { counters().0 } else { 0 };
    let (c, e, soc, cpu) = unsafe { parts::<H>(cp) };
    let j = c.r - c.budget;
    let n = c.n0 as i64 + j;
    if j > 0 {
        soc.set_clk(c.base + j as u64 - 1);
    }
    if soc.probing() && target as u32 as u64 == c.probe_pc {
        let found = soc.probe_at(target as u32, n.max(0) as u64, &c.regs, c.sp);
        c.probe_pc = u32::MAX as u64;
        if found {
            c.pend = soc.pending() as u64;
            return Ret2 { v: target, flag: 1 };
        }
    }
    let leave = n >= c.btot as i64 || soc.must_leave() || soc.deliverable(cpu) || soc.clk() + 1 >= soc.due() || cpu.pc_win.is_some() && cpu.pc_trip;
    let r = if leave {
        Ret2 { v: target, flag: 1 }
    } else {
        // the next instruction's tick, then a new entry from here
        let _ = soc.tick_due();
        let base = soc.clk();
        let room = soc.due() as i64 - base as i64;
        let brem = c.btot as i64 - n;
        let r = brem.min(room.max(1));
        c.n0 = n as u64;
        c.base = base;
        c.brem = brem as u64;
        c.r = r;
        c.budget = r;
        Ret2 { v: target, flag: 0 }
    };
    c.pend = soc.pending() as u64;
    if e.count {
        count_out(c, e, HX_EVENT, t0);
    }
    r
}

/// An I/O read-modify-write (`MemA4`, `Rmw`: the op writes no register) through the Soc, as
/// upstream's op does it: `info` bits 0-3 the op (`trans::rmw_code`, `RMW_MOV`: a plain store),
/// 4-5 the width, 8.. krem. Light: only the operands come in.
extern "C" fn h_rmw<H: Host>(cp: *mut Ctx, addr: u64, rhs: u64, info: u64) -> Ret2 {
    let t0 = if unsafe { (*((*cp).eng as *mut Engine)).count } { counters().0 } else { 0 };
    let (c, e, soc, cpu) = unsafe { parts::<H>(cp) };
    e.stats.rmw_calls += 1;
    let (a, b, info) = (addr as u32, rhs as u32, info as u32);
    let i = sync_in(c, soc, (info >> 8) as i64);
    let (code, w) = (info & 15, (info >> 4) & 3);
    let nv = if code == trans::RMW_MOV {
        b
    } else {
        let cur = match w {
            0 => soc.read8(a) as u32,
            1 => soc.read16(a) as u32,
            _ => soc.read32(a),
        };
        // (upstream's `alu`: shifts by the low byte, 32 and up 0, an arithmetic one 31 at most)
        let n = b & 0xff;
        match code {
            0 => cur.wrapping_add(b),
            1 => cur.wrapping_sub(b),
            2 => b.wrapping_sub(cur),
            3 => cur & b,
            4 => cur & !b,
            5 => cur | b,
            6 => cur ^ b,
            7 => cur.wrapping_mul(b),
            8 => if n >= 32 { 0 } else { cur << n },
            9 => if n >= 32 { 0 } else { cur >> n },
            _ => ((cur as i32) >> n.min(31)) as u32,
        }
    };
    match w {
        0 => soc.write8(a, nv as u8),
        1 => soc.write16(a, nv as u16),
        _ => soc.write32(a, nv),
    }
    let mut stop = sync_out(c, soc, i, e.precise);
    stop |= e.check_writes(soc);
    c.pend = soc.pending() as u64;
    if !e.precise && (c.pend != 0 && soc.deliverable(cpu) || H::CORE1 && soc.must_leave()) {
        stop = true;
    }
    if e.count {
        if let Some(h) = e.io_hist.as_mut() {
            // (kind 32 + the op's code: a read-modify-write)
            let x = h.entry((a, 32 + code)).or_insert((0, 0));
            x.0 += 1;
            x.1 += counters().0 - t0;
        }
        count_out(c, e, HX_RMW, t0);
    }
    Ret2 { v: 0, flag: stop as u64 }
}

/// After a native sreg push or pop (`kind` WIN_WINDOW) or `rti` (WIN_RTI), whose register
/// effects translated code has made: the bus's side, as upstream's op calls it (`irq_window`: an
/// interrupt pending makes the next tick due; `service`: the run loop looks), at the op's tick,
/// then the entry re-budgeted as after any helper (`sync_out`). Precise: stop after the op where
/// that made the next tick due (the same return point as upstream's loop). Perf: the budget runs
/// out instead, and the next checkpoint takes the interrupt.
extern "C" fn h_window<H: Host>(cp: *mut Ctx, krem: u64, kind: u64) -> Ret2 {
    let t0 = if unsafe { (*((*cp).eng as *mut Engine)).count } { counters().0 } else { 0 };
    let (c, e, soc, cpu) = unsafe { parts::<H>(cp) };
    e.stats.win_calls += 1;
    let i = sync_in(c, soc, krem as i64);
    if kind as u32 == trans::WIN_RTI {
        #[cfg(feature = "h1core")]
        {
            fm1_core::cnt::bump(fm1_core::cnt::RTI);
            fm1_core::cnt::ev("rti", 0);
            soc.rti(cpu.core_id, cpu.irq_levels.len());
        }
        #[cfg(not(feature = "h1core"))]
        soc.service();
    } else {
        // (the hle1 core asks the bus first whether the pending interrupt could be taken now:
        // its `irq_window_if`, with nothing in progress, as in translated code)
        #[cfg(feature = "h1core")]
        match soc.pending_prio() {
            Some(None) => {}
            Some(Some(p)) if !cpu.irq_ready(p) => {}
            _ => soc.irq_window(),
        }
        #[cfg(not(feature = "h1core"))]
        {
            let _ = &cpu;
            soc.irq_window();
        }
    }
    let stop = sync_out(c, soc, i, e.precise);
    c.pend = soc.pending() as u64;
    // (M2c, perf) an interrupt the op made deliverable (rti to a level that lets it in, sti,
    // an icfg pop): no further instruction allowed, so the checkpoint right after the op (the
    // rti's jump, `pend_event`) fires even when the op ends its block. With the budget left at
    // exactly 0 there it did not, and the interrupt waited for the next loop edge or call: Baud
    // Girl's RTOS yield, raised by an ISR and due at its rti, was taken only after the task's
    // next critical section, and the audio render ran a half late (ENGINE-DESIGN.md 14).
    if !e.precise && !trans::dbg_sw(9) && c.pend != 0 && soc.deliverable(cpu) && c.r > i {
        c.budget -= c.r - i;
        c.r = i;
    }
    if e.count {
        count_out(c, e, HX_WIN, t0);
    }
    Ret2 { v: 0, flag: stop as u64 }
}

/// Precise mode, after a swapped pair: an interrupt pending stops the call (upstream's careful
/// path returns there).
extern "C" fn h_pending<H: Host>(cp: *mut Ctx) -> Ret2 {
    let (_, _, soc, _) = unsafe { parts::<H>(cp) };
    Ret2 { v: 0, flag: soc.pending() as u64 }
}

#[allow(dead_code)]
fn _uses(_: C, _: u32) -> u32 {
    ZR
}

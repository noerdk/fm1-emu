//! Test-harness helpers shared by the binaries: a machine for a corpus package with the
//! harness's played-notes input (as fm1-soc's corpus-prof example), the corpus itself, and core
//! state snapshots.
use fm1_core::Cpu;
use fm1_soc::{machine::{Machine, Options}, stock_from_package, Action};

/// A machine for `pkg` (factory state), played notes from 1 s (a note every 250 ms, held 120 ms,
/// 12 keys) up to `ms` guest ms, upstream's polling-loop skip off (M0: the engine's run loop has
/// no probe; both sides of every comparison run without it).
pub fn machine(pkg: &[u8], jit: bool, ms: u64) -> Result<Machine, String> {
    let stock = stock_from_package(pkg, None)?;
    let mut m = Machine::from_stock(stock, &Options { jit, sfc: true, mhz: 240, ..Options::default() });
    m.soc.loop_skip.enabled = false;
    let mut i = 0u64;
    while 1000 + i * 250 < ms {
        let id = 21 + ((i * 5) % 12) as u8;
        let on = m.soc.periph.cycle_of_ms(1000 + i * 250);
        let off = m.soc.periph.cycle_of_ms(1000 + i * 250 + 120);
        m.soc.periph.script.push_back((on, Action::Key { id, down: true }));
        m.soc.periph.script.push_back((off, Action::Key { id, down: false }));
        i += 1;
    }
    Ok(m)
}

/// The test corpus: every `.fwsc` package in the directory FM1_CORPUS names, in name order
/// (empty when it is not set). No firmware ships with this repository: the corpus is your own.
pub fn corpus() -> Vec<std::path::PathBuf> {
    let Some(dir) = std::env::var_os("FM1_CORPUS") else { return Vec::new() };
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("fwsc"))).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// What the comparison looks at of a core (everything a guest instruction can see, and the
/// interpreter's construct state). `flags` separately: see `Snap::eq_noflags`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snap {
    pub pc: u32,
    pub regs: [u32; 16],
    pub sp: u32,
    pub ssp: u32,
    pub usp: u32,
    pub user: bool,
    pub user_irq: u32,
    pub rets: u32,
    pub insn: u64,
    pub rep: (u32, u32, u32),
    pub pred: Vec<(u32, u32, u32)>,
    pub flags: u32,
    pub sregs: [u32; 7],
    pub pair: bool,
    pub ie: bool,
    pub levels: Vec<u8>,
    pub nest_ok: bool,
    pub hold: u32,
}

impl Snap {
    pub fn of(c: &Cpu) -> Snap {
        Snap {
            pc: c.pc, regs: c.regs, sp: c.sp, ssp: c.ssp, usp: c.usp, user: c.user, user_irq: c.user_irq, rets: c.rets,
            insn: c.insn_count, rep: (c.rep_start, c.rep_end, c.rep_count), pred: c.pred_skips.clone(), flags: c.flags,
            sregs: c.sreg_store, pair: c.pair_pending.is_some(), ie: c.ie, levels: c.irq_levels.clone(), nest_ok: c.nest_ok,
            hold: c.hold_irq,
        }
    }
    pub fn eq_noflags(&self, o: &Snap) -> bool {
        let mut a = self.clone();
        a.flags = o.flags;
        // (psr in sreg_store holds no flags: `sregs` ors them in on read)
        a == *o
    }
}

/// FNV-1a over a byte slice, 8 bytes a step (a fingerprint for logs; comparisons compare bytes).
pub fn fnv(b: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for c in b.chunks(8) {
        let mut w = [0u8; 8];
        w[..c.len()].copy_from_slice(c);
        h = (h ^ u64::from_le_bytes(w)).wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// The RAM as bytes (through the bus's JIT memory view: Soc keeps its Ram's bytes private).
pub fn ram(m: &mut Machine) -> &[u8] {
    let j = fm1_core::Bus::jit_mem(&mut m.soc).expect("soc has a RAM view");
    unsafe { std::slice::from_raw_parts(j.ram, j.ram_len as usize) }
}

/// The Soc's RAM bytes.
pub fn ram_soc(soc: &mut fm1_soc::Soc) -> &'static [u8] {
    let j = fm1_core::Bus::jit_mem(soc).expect("soc has a RAM view");
    unsafe { std::slice::from_raw_parts(j.ram, j.ram_len as usize) }
}

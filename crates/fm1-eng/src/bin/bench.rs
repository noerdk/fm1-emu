//! bench <package> <warm guest ms> <measured guest ms> [perf|precise|upstream]
//!
//! Core 0 on the engine (perf mode: checkpoints at loop edges and calls only; precise: lockstep
//! timing) with upstream's Soc, core 1 on upstream's JIT, played notes; or upstream alone
//! (`upstream`: its own JIT on both cores). Three passes over the same deterministic run:
//!  1. plain: host time and the thread's cycles and instructions (macOS fixed counters,
//!     `thread_selfcounts`), with SIGPROF sampling (inside the code arena or not);
//!  2. counting: thread counters read around every entry into translated code and inside every
//!     helper call from it: host instructions executed in translated code (its own and the
//!     shared stubs/trampolines), Rust helpers apart;
//!  3. breakdown: per-block execution counters × each op's main-path host instructions, by
//!     micro-op class.
use fm1_eng::engine::counters;
use fm1_eng::harness::*;
use fm1_eng::run::EngMachine;
use std::collections::HashMap;

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().collect();
    let pkg = std::fs::read(&a[1]).map_err(|e| e.to_string())?;
    let warm: u64 = a[2].parse().unwrap();
    let meas: u64 = a[3].parse().unwrap();
    let mode = a.get(4).map_or("perf", |s| s.as_str());
    let end = warm + meas;
    let name = std::path::Path::new(&a[1]).file_stem().unwrap().to_string_lossy().to_string();
    if mode == "upstream" {
        let mut m = machine(&pkg, true, end)?;
        m.soc.loop_skip.enabled = false;
        while m.soc.periph.ms() < warm {
            m.run(100_000)?;
        }
        let (i0, t0, c0) = (m.cpu.insn_count, std::time::Instant::now(), counters());
        while m.soc.periph.ms() < end {
            m.run(100_000)?;
            m.soc.periph.audio.clear();
        }
        let (c1, dt, gi) = (counters(), t0.elapsed().as_secs_f64(), (m.cpu.insn_count - i0) as f64);
        println!("{name} upstream-jit: core0 {:.1} M insns/guest s, host {:.2} s for {meas} guest ms = {:.2}x real time; cyc/gi {:.2}, host insns/gi {:.2} (whole thread, both cores)",
            gi / meas as f64 / 1e3, dt, meas as f64 / 1e3 / dt, (c1.1 - c0.1) as f64 / gi, (c1.0 - c0.0) as f64 / gi);
        return Ok(());
    }
    let precise = mode == "precise";
    // ---- pass 1: plain
    let mut y = EngMachine::new(machine(&pkg, true, end)?, precise);
    while y.m.soc.periph.ms() < warm {
        y.run(100_000)?;
        y.m.soc.periph.audio.clear();
    }
    let (i0, j0, t0, c0) = (y.m.cpu.insn_count, y.eng.stats.trans_insns, std::time::Instant::now(), counters());
    fm1_eng::prof::start(250, y.eng.code_range());
    while y.m.soc.periph.ms() < end {
        y.run(100_000)?;
        fm1_eng::prof::set_range(y.eng.code_range());
        y.m.soc.periph.audio.clear();
    }
    fm1_eng::prof::stop();
    let (c1, dt) = (counters(), t0.elapsed().as_secs_f64());
    let gi = (y.m.cpu.insn_count - i0) as f64;
    let tgi = (y.eng.stats.trans_insns - j0) as f64;
    let (sin, sout) = (fm1_eng::prof::IN.load(std::sync::atomic::Ordering::Relaxed), fm1_eng::prof::OUT.load(std::sync::atomic::Ordering::Relaxed));
    println!("{name} {mode}: core0 {:.1} M insns/guest s ({:.1}% in translated code), core1 {} insns",
        gi / meas as f64 / 1e3, 100.0 * tgi / gi, y.m.cpu1.as_ref().map_or(0, |c| c.insn_count));
    println!("  host {:.2} s for {meas} guest ms = {:.2}x real time; whole thread: {:.2} cycles and {:.2} instructions per core-0 guest instruction",
        dt, meas as f64 / 1e3 / dt, (c1.1 - c0.1) as f64 / gi, (c1.0 - c0.0) as f64 / gi);
    println!("  SIGPROF samples: {sin} in translated code, {sout} outside ({:.1}% outside)", 100.0 * sout as f64 / (sin + sout).max(1) as f64);
    if let Some(h) = &y.eng.interp_hist {
        let mut v: Vec<_> = h.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        for (k, n) in v.iter().take(15) {
            println!("    interp {n:>10} {k}");
        }
    }
    if y.eng.interp_hist.is_some() {
        for (k, n) in y.eng.esc_hist().iter().take(12) {
            println!("    escape {n:>10} {k}");
        }
    }
    let s = y.eng.stats.clone();
    println!("  engine: {} blocks, {} entries, exits {:?}, io {} esc {} faults {} links {} static escapes {}", s.translated, s.entries, s.exits, s.io_calls, s.esc_calls, s.faults, s.links, s.escapes_static);
    let passes = std::env::var("ENG_PASSES").unwrap_or("123".into());
    if !passes.contains('2') && !passes.contains('3') {
        return Ok(());
    }
    // ---- pass 2: counting
    let mut y = EngMachine::new(machine(&pkg, true, end)?, precise);
    while y.m.soc.periph.ms() < warm {
        y.run(100_000)?;
        y.m.soc.periph.audio.clear();
    }
    // calibration: one counter read's own instructions
    let mut cal = u64::MAX;
    for _ in 0..1000 {
        let (p, q) = (counters(), counters());
        cal = cal.min(q.0 - p.0);
    }
    y.eng.count = true;
    let (j0, e0) = (y.eng.stats.trans_insns, y.eng.stats.entries);
    while y.m.soc.periph.ms() < end {
        y.run(100_000)?;
        y.m.soc.periph.audio.clear();
    }
    let tgi = (y.eng.stats.trans_insns - j0) as f64;
    let entries = y.eng.stats.entries - e0;
    let (hin, hcalls) = (y.eng.ctx.out_insns, y.eng.ctx.out_calls);
    let inside = y.eng.in_insns as f64 - hin as f64 - cal as f64 * (hcalls + entries) as f64;
    let helpers = hin as f64 - cal as f64 * hcalls as f64;
    println!("  counted: {:.0} M guest insns in translated code; host insns in translated code (stubs included) {:.3} per guest insn; with the Rust helpers they call {:.3}; ({} entries, {} helper calls, calibration {cal} a read)",
        tgi / 1e6, inside / tgi, (inside + helpers) / tgi, entries, hcalls);
    for (k, &(hi, hc)) in y.eng.stats.hx.iter().enumerate() {
        if hc > 0 {
            let h = hi as f64 - cal as f64 * hc as f64;
            println!("    helper {:<8} {:>9} calls/guest s, {:>6.1} host insns each (Rust), {:.3} per guest insn", fm1_eng::engine::HX_NAMES[k], hc * 1000 / (end - warm).max(1) as u64, h / hc as f64, h / tgi);
        }
    }
    if std::env::var_os("ENG_SOC_COST").is_some() {
        use fm1_core::Bus;
        let soc = &mut y.m.soc;
        for (a, st) in [(0x10804u32, false), (0x50000, false), (0x50000, true), (0x11804, false), (0x501c0, true), (0x13100, false), (0x13104, false), (0x11900, false), (0x13e08, false)] {
            let n = 100_000u64;
            let p = counters();
            let mut acc = 0u32;
            for i in 0..n {
                if st { soc.write32(a, std::hint::black_box(i as u32 & 0x10)) } else { acc = acc.wrapping_add(soc.read32(std::hint::black_box(a))) }
            }
            let q = counters();
            println!("    soc {} {a:#x}: {:.1} host insns a call ({acc})", if st { "write32" } else { "read32" }, (q.0 - p.0) as f64 / n as f64);
        }
    }
    if let Some(h) = y.eng.io_hist.as_ref() {
        let mut v: Vec<_> = h.iter().collect();
        // (by host instructions in all, the busiest first)
        v.sort_by(|a, b| b.1 .1.cmp(&a.1 .1));
        for ((a, k), (n, hi)) in v.iter().take(16) {
            println!("    io {a:#08x} kind {k:>2}: {:>9} calls/guest s, {:>6.1} host insns each (Rust, a counter read included)", n * 1000 / (end - warm).max(1) as u64, *hi as f64 / *n as f64 - cal as f64);
        }
    }
    if !passes.contains('3') {
        return Ok(());
    }
    // ---- pass 3: breakdown
    let mut y = EngMachine::new(machine(&pkg, true, end)?, precise);
    y.eng.counters = Some(vec![0u64; 1 << 20]);
    while y.m.soc.periph.ms() < warm {
        y.run(100_000)?;
        y.m.soc.periph.audio.clear();
    }
    let snap0 = y.eng.counters.clone().unwrap();
    while y.m.soc.periph.ms() < end {
        y.run(100_000)?;
        y.m.soc.periph.audio.clear();
    }
    let c = y.eng.counters.as_ref().unwrap();
    let counts: HashMap<u32, u64> = y.eng.counter_of.iter().map(|(&pc, &i)| (pc, c[i] - snap0.get(i).copied().unwrap_or(0))).collect();
    let (cls, over, gi) = y.eng.breakdown(&counts);
    let tot: u64 = cls.iter().map(|c| c.0).sum::<u64>() + over;
    println!("  breakdown (static main-path host insns x block executions; {:.0} M guest insns): {:.3} host insns per guest insn", gi as f64 / 1e6, tot as f64 / gi as f64);
    for (i, &(h, n)) in cls.iter().enumerate() {
        if n > 0 {
            println!("    {:<13} {:>6.2}% of guest insns, {:.2} host insns each, {:.3} per guest insn", fm1_eng::trans::CLASS_NAMES[i], 100.0 * n as f64 / gi as f64, h as f64 / n as f64, h as f64 / gi as f64);
        }
    }
    println!("    {:<13} {:.3} per guest insn (block entry budget, exit branches)", "block", over as f64 / gi as f64);
    Ok(())
}

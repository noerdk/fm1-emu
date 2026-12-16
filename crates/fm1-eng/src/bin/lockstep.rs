//! lockstep <package> <guest ms> [chunk 10000] [ram every 100 chunks] [perf]
//!
//! Soak switches (the Brick's fault-handler test): `ENG_FLUSH_EVERY=n` empties the engine's code
//! arena every n chunks (everything is translated, linked and faulted again: W^X, icache
//! maintenance and the fault handler over and over); `ENG_WALL_S=s` stops after s host seconds.
//!
//! L1: upstream's machine (interpreted, the oracle) and the same machine with core 0 on the
//! engine (precise mode), the same package and played-notes input, compared after every `chunk`
//! instructions of core 0: both cores' state (flags too), the clock, and every `ram every`
//! chunks RAM, SRAM2 and the overlay byte for byte. Core 1 runs on upstream's machinery in both.
//! At a divergence both are run again from the start to the last equal chunk, then one
//! instruction at a time to the first difference, which is printed with the block there.
use fm1_eng::harness::*;
use fm1_eng::run::EngMachine;

fn same(x: &mut fm1_soc::machine::Machine, y: &mut EngMachine) -> Option<String> {
    let (a, b) = (Snap::of(&x.cpu), Snap::of(&y.m.cpu));
    if a != b {
        return Some(format!("core 0:\n oracle {a:x?}\n engine {b:x?}"));
    }
    match (&x.cpu1, &y.m.cpu1) {
        (Some(p), Some(q)) if Snap::of(p) != Snap::of(q) => return Some(format!("core 1:\n oracle {:x?}\n engine {:x?}", Snap::of(p), Snap::of(q))),
        (Some(_), None) | (None, Some(_)) => return Some("core 1 released on one side only".into()),
        _ => {}
    }
    if x.soc.periph.cycles != y.m.soc.periph.cycles {
        return Some(format!("cycles {} vs {}", x.soc.periph.cycles, y.m.soc.periph.cycles));
    }
    None
}

fn mem_same(x: &mut fm1_soc::machine::Machine, y: &mut EngMachine) -> Option<String> {
    let (rx, ry) = (ram(x).to_vec(), ram(&mut y.m).to_vec());
    if rx != ry {
        let d: Vec<String> = (0..rx.len()).filter(|&i| rx[i] != ry[i]).take(8).map(|i| format!("{:#x}: {:02x} vs {:02x}", 0x01c0_0000 + i, rx[i], ry[i])).collect();
        return Some(format!("RAM differs: {d:?}"));
    }
    for (n, a, b) in [("sram2", &x.soc.sram2, &y.m.soc.sram2), ("ovl", &x.soc.ovl, &y.m.soc.ovl)] {
        let (pa, pb) = (unsafe { std::slice::from_raw_parts((a as *const fm1_soc::Ram as *mut fm1_soc::Ram).as_mut().unwrap().as_mut_ptr(), a.len()) }, unsafe { std::slice::from_raw_parts((b as *const fm1_soc::Ram as *mut fm1_soc::Ram).as_mut().unwrap().as_mut_ptr(), b.len()) });
        if pa != pb {
            return Some(format!("{n} differs"));
        }
    }
    None
}

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().collect();
    let pkg = std::fs::read(&a[1]).map_err(|e| e.to_string())?;
    let ms: u64 = a[2].parse().unwrap();
    let chunk: u32 = a.get(3).map_or(10000, |v| v.parse().unwrap());
    let every: u64 = a.get(4).map_or(100, |v| v.parse().unwrap());
    let mk = || -> Result<(fm1_soc::machine::Machine, EngMachine), String> {
        Ok((machine(&pkg, false, ms)?, EngMachine::new(machine(&pkg, false, ms)?, true)))
    };
    let (mut x, mut y) = mk()?;
    let t0 = std::time::Instant::now();
    let (mut tx, mut ty) = (0f64, 0f64);
    let mut k = 0u64;
    let mut bad: Option<String> = None;
    let flush_every: u64 = std::env::var("ENG_FLUSH_EVERY").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let wall: f64 = std::env::var("ENG_WALL_S").ok().and_then(|v| v.parse().ok()).unwrap_or(f64::MAX);
    let (mut flushes, mut faults) = (0u64, 0u64);
    while x.soc.periph.ms() < ms && t0.elapsed().as_secs_f64() < wall {
        let t = std::time::Instant::now();
        x.run(chunk)?;
        tx += t.elapsed().as_secs_f64();
        let t = std::time::Instant::now();
        y.run(chunk)?;
        ty += t.elapsed().as_secs_f64();
        k += 1;
        bad = same(&mut x, &mut y);
        if bad.is_none() && k % every == 0 {
            bad = mem_same(&mut x, &mut y);
        }
        if bad.is_some() {
            break;
        }
        if flush_every > 0 && k % flush_every == 0 {
            faults += y.eng.stats.faults;
            y.eng.stats.faults = 0;
            y.eng.flush();
            flushes += 1;
        }
        if k % 20000 == 0 {
            eprintln!("chunk {k}: guest {} ms, core 0 {} insns, host {:.0} s", x.soc.periph.ms(), x.cpu.insn_count, t0.elapsed().as_secs_f64());
        }
    }
    let s = &y.eng.stats;
    let tot = y.m.cpu.insn_count.max(1) as f64;
    if flushes > 0 {
        println!("soak: {flushes} arena flushes, {} faults handled before the last flush, {:.0} host s", faults, t0.elapsed().as_secs_f64());
    }
    println!("guest {} ms, core 0 {} insns ({} chunks of {chunk}), core 1 {} insns", x.soc.periph.ms(), x.cpu.insn_count, k, x.cpu1.as_ref().map_or(0, |c| c.insn_count));
    println!("host: oracle {tx:.1} s, engine {ty:.1} s ({:.0} M guest insns/s)", tot / ty / 1e6);
    println!("engine: {} blocks translated ({:.1} ms), {} entries, translated {:.2}% / interpreted {:.2}% of core 0's instructions, {} returned to step",
        s.translated, s.trans_ns as f64 / 1e6, s.entries, 100.0 * s.trans_insns as f64 / tot, 100.0 * s.interp_insns as f64 / tot, s.steps_returned);
    println!("  exits by reason {:?}; io {} esc {} flags {} smc {} faults {} invalidated {} links {} fallback {}",
        s.exits, s.io_calls, s.esc_calls, s.flag_calls, s.smc_calls, s.faults, s.invalidated, s.links, s.fallback_calls);
    let Some(why) = bad else {
        let m = mem_same(&mut x, &mut y);
        println!("{}", match m { None => "SAME (state every chunk, memory every {every} chunks and at the end)".replace("{every}", &every.to_string()), Some(m) => format!("MEMORY DIFFERS AT THE END: {m}") });
        return Ok(());
    };
    println!("DIVERGED after chunk {k}: {why}");
    // again, to the chunk before, then instruction by instruction
    let back = k.saturating_sub(every.max(1) + 1);
    let (mut x, mut y) = mk()?;
    for _ in 0..back {
        x.run(chunk)?;
        y.run(chunk)?;
    }
    if let Some(w) = same(&mut x, &mut y).or_else(|| mem_same(&mut x, &mut y)) {
        println!("(already different at chunk {back}: {w})");
        return Ok(());
    }
    for i in 0..(every + 2) * chunk as u64 {
        let pc = (x.cpu.pc, y.m.cpu.pc);
        x.run(1)?;
        y.run(1)?;
        if let Some(w) = same(&mut x, &mut y).or_else(|| mem_same(&mut x, &mut y)) {
            println!("first difference {i} instructions after chunk {back}, from pc {:#x} / {:#x}: {w}", pc.0, pc.1);
            if let Ok(Some((_, st, len))) = y.m.cpu.block_at(&mut y.m.soc, pc.1) {
                for o in &y.m.cpu.bops[st as usize..(st + len) as usize] {
                    println!("   {:?} len {} careful {} head {} glue {}", o.fast, o.len, o.careful, o.pair_head, o.glue);
                }
            }
            return Ok(());
        }
    }
    println!("(no single-step difference found)");
    Ok(())
}

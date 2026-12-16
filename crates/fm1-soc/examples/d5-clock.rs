// deep5 D (docs/changes-from-upstream.md): per guest second, core 0 and core 1 instructions, core 0's
// idle-skipped cycles, key-scan periods and missed refills, at FM1_MHZ (default 240). Held notes
// from 0.8 s as brick-save-test's FM1_TEST_KEYS. Build with RUSTFLAGS="--cfg fm1_count" (the
// counters). Threaded with FM1_THREADED_CORE1=1. FM1_BENCH_MS:
// guest ms (default 60000). FM1_NO_KEYS=1: no keys held.
use fm1_soc::{machine::{Machine, Options}, stock_from_package, Action};
fn main() -> Result<(), String> {
    let mut a = std::env::args_os().skip(1);
    let package = std::fs::read(a.next().unwrap()).map_err(|e| e.to_string())?;
    let save = a.next();
    let stock = stock_from_package(&package, None)?;
    let mhz = std::env::var("FM1_MHZ").ok().and_then(|v| v.parse().ok()).unwrap_or(240);
    let mut m = Machine::from_stock(stock, &Options { jit: true, sfc: true, mhz, ..Options::default() });
    if let Some(s) = save {
        m.soc.restore_flash(&std::fs::read(s).unwrap());
    }
    if std::env::var_os("FM1_VARIED").is_some() {
        // (soak, as the divergence-trace example's FM1_VARIED: pseudo-random presses and releases
        // over the whole matrix, and encoder turns, every 40-300 ms, for FM1_BENCH_MS)
        let secs: u64 = std::env::var("FM1_BENCH_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(60_000) / 1000;
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
        let (mut ms, mut held) = (800u64, Vec::new());
        while ms < secs * 1000 {
            let at = m.soc.periph.cycle_of_ms(ms);
            match rnd() % 8 {
                0 | 1 | 2 => { let id = (rnd() % 48) as u8; held.push(id); m.soc.periph.script.push_back((at, Action::Key { id, down: true })); }
                3 | 4 | 5 if !held.is_empty() => { let id = held.swap_remove((rnd() as usize) % held.len()); m.soc.periph.script.push_back((at, Action::Key { id, down: false })); }
                6 => { let clicks = (rnd() % 5) as i32 - 2; m.soc.periph.script.push_back((at, Action::Enc { enc: (rnd() % 7) as u8, clicks })); }
                _ => {}
            }
            ms += 40 + rnd() % 260;
        }
    } else if std::env::var_os("FM1_PLAY").is_some() {
        // (deep6: played single notes, as port/main.rs's FM1_TEST_KEYS=play: from 1 s, a note every
        // 250 ms, held 120 ms, stepping through 12 keys)
        let secs: u64 = std::env::var("FM1_BENCH_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(60_000) / 1000;
        let mut i = 0u64;
        while 1000 + i * 250 < secs * 1000 {
            let id = 21 + ((i * 5) % 12) as u8;
            let on = m.soc.periph.cycle_of_ms(1000 + i * 250);
            let off = m.soc.periph.cycle_of_ms(1000 + i * 250 + 120);
            m.soc.periph.script.push_back((on, Action::Key { id, down: true }));
            m.soc.periph.script.push_back((off, Action::Key { id, down: false }));
            i += 1;
        }
    }
    if std::env::var_os("FM1_USE").is_some() {
        // (deep6: FM1_PLAY plus the panel used, as port/main.rs's FM1_TEST_KEYS=use: an encoder
        // turned every 700 ms, EDIT and HOME pressed in turn every 3 s)
        let secs: u64 = std::env::var("FM1_BENCH_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(60_000) / 1000;
        for i in 0..(secs * 10 / 7) {
            let at = m.soc.periph.cycle_of_ms(1350 + i * 700);
            m.soc.periph.script.push_back((at, Action::Enc { enc: (i % 4) as u8, clicks: if i % 2 == 0 { 2 } else { -2 } }));
        }
        for i in 0..(secs / 3) {
            let id = if i % 2 == 0 { 6 } else { 8 };
            m.soc.periph.script.push_back((m.soc.periph.cycle_of_ms(2100 + i * 3000), Action::Key { id, down: true }));
            m.soc.periph.script.push_back((m.soc.periph.cycle_of_ms(2100 + i * 3000 + 100), Action::Key { id, down: false }));
        }
        m.soc.periph.script.make_contiguous().sort_by_key(|e| e.0);
    } else if std::env::var_os("FM1_PLAY").is_some() {
    } else if std::env::var_os("FM1_NO_KEYS").is_none() {
        for (ms, id) in [(800, 21), (900, 25), (1000, 28)] {
            let at = m.soc.periph.cycle_of_ms(ms);
            m.soc.periph.script.push_back((at, Action::Key { id, down: true }));
        }
    }
    if std::env::var_os("FM1_NO_LOOPSKIP").is_some() {
        m.soc.loop_skip.enabled = false; // (deep6: the wait-loop skip off, for A/B)
    }
    let secs: u64 = std::env::var("FM1_BENCH_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(60_000) / 1000;
    let mut last = (m.cpu.insn_count, m.cpu1.as_ref().map_or(0, |c| c.insn_count), m.soc.refill.starved);
    let _ = fm1_core::cnt::take();
    let hist_at = std::env::var("FM1_PCHIST").ok().and_then(|v| {
        let (a, b) = v.split_once('-')?;
        Some(a.parse::<u64>().ok()? + 1..=b.parse::<u64>().ok()?)
    }).unwrap_or(1..=0);
    let mut hist = std::collections::HashMap::<u32, u64>::new();
    println!("sec c0_Minsn c1_Minsn c0_busy_Mcyc periods takes missed lcd_revs | loopskip totals | c0_run_Minsn (c0 less the skipped) host_ms");
    let (mut skipped0, mut t0) = (m.soc.loop_skip.skipped, std::time::Instant::now());
    let all = std::env::var_os("FM1_CNT").is_some();
    let mut lcd0 = m.soc.lcd.revision;
    // FM1_EVTRACE=<s>:<n>: from guest second s, the main thread's next n events (cnt::ev), printed at the end
    let trace = std::env::var("FM1_EVTRACE").ok().and_then(|v| {
        let (a, b) = v.split_once(':')?;
        Some((a.parse::<u64>().ok()?, b.parse::<usize>().ok()?))
    });
    for s in 1..=secs {
        if let Some((at, n)) = trace {
            if s == at + 1 {
                fm1_core::cnt::trace_start(n);
            }
        }
        while m.soc.periph.ms() < s * 1000 {
            if hist_at.contains(&s) {
                // FM1_PCHIST=<from s>-<to s>: core 0's pc every 997 instructions, by pc
                m.run(997)?;
                *hist.entry(m.cpu.pc).or_insert(0u64) += 1;
            } else {
                m.run(100_000)?;
            }
            m.soc.periph.audio.clear();
        }
        let now = (m.cpu.insn_count, m.cpu1.as_ref().map_or(0, |c| c.insn_count), m.soc.refill.starved);
        let c = fm1_core::cnt::take();
        let skip: u64 = (0..3).map(|p| c[p][fm1_core::cnt::SKIPCYC]).sum();
        let takes: u64 = (0..3).map(|p| c[p][fm1_core::cnt::TAKE]).sum();
        let lcd_revs = m.soc.lcd.revision.wrapping_sub(lcd0);
        lcd0 = m.soc.lcd.revision;
        let ls = &m.soc.loop_skip;
        println!("{s} {:.2} {:.2} {:.1} {} {} {} {lcd_revs} | loopskip skipped {} probes {} hits {} fast {} | {:.2} {:.0}", (now.0 - last.0) as f64 / 1e6, (now.1 - last.1) as f64 / 1e6,
            (mhz as f64 * 1e6 - skip as f64) / 1e6, c[1][fm1_core::cnt::PERIODS], takes, now.2 - last.2, ls.skipped, ls.probes, ls.hits, ls.fast,
            ((now.0 - last.0) - (ls.skipped - skipped0)) as f64 / 1e6, t0.elapsed().as_secs_f64() * 1e3);
        (skipped0, t0) = (ls.skipped, std::time::Instant::now());
        if all {
            // FM1_CNT=1 (counting build): every counter of the main thread this second, the phases summed
            let line: Vec<String> = (0..fm1_core::cnt::N).filter(|&i| fm1_core::cnt::NAMES[i] != "-").map(|i| format!("{}={}", fm1_core::cnt::NAMES[i], (0..3).map(|p| c[p][i]).sum::<u64>())).collect();
            println!("cnt {s} {}", line.join(" "));
        }
        last = now;
    }
    for (p, tag, v) in fm1_core::cnt::trace_take() {
        println!("ev p{p} {tag} {v:#x}");
    }
    let mut h: Vec<_> = hist.into_iter().collect();
    h.sort_by(|a, b| b.1.cmp(&a.1));
    let tot: u64 = h.iter().map(|x| x.1).sum();
    for (pc, n) in h.iter().take(25) {
        println!("pc {pc:#010x} {:.1}%", 100.0 * *n as f64 / tot.max(1) as f64);
    }
    Ok(())
}

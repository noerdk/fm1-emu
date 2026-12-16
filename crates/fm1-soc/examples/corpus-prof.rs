// deep13 (docs/changes-from-upstream.md): one firmware's cost per guest second, for the corpus.
// corpus-prof <package> [flash save]. Input: FM1_PLAY-like played notes (a note every 250 ms from
// 1 s, held 120 ms, 12 keys) unless FM1_INPUT=held (3 held notes) or none. FM1_MHZ (default 240),
// FM1_BENCH_MS (guest ms, default 20000), FM1_STEADY_S (first steady second, default 5).
// Per guest second: core 0 and core 1 instructions, core 0's idle share, missed refills, host ms.
// FM1_PROF=1: also core 0's and core 1's pc every 997 instructions (core 1 only when it runs on
// this thread: FM1_THREADED_CORE1 unset), the 20 hottest of each, and with `--cfg fm1_count`
// interrupts taken a second. (deep14) With `--cfg fm1_count`: the steady seconds' event counters
// and op-kind / address histograms (`cnt::hist`) at the end, per guest second.
use fm1_soc::{machine::{Machine, Options}, stock_from_package, Action};
fn main() -> Result<(), String> {
    let mut a = std::env::args_os().skip(1);
    let package = std::fs::read(a.next().ok_or("usage: corpus-prof <package> [save]")?).map_err(|e| e.to_string())?;
    let save = a.next();
    let stock = stock_from_package(&package, None)?;
    let mhz: u64 = std::env::var("FM1_MHZ").ok().and_then(|v| v.parse().ok()).unwrap_or(240);
    let ms_total: u64 = std::env::var("FM1_BENCH_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000);
    let steady: u64 = std::env::var("FM1_STEADY_S").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    let prof = std::env::var_os("FM1_PROF").is_some();
    let mut m = Machine::from_stock(stock, &Options { jit: true, sfc: true, mhz, ..Options::default() });
    if let Some(s) = save {
        m.soc.restore_flash(&std::fs::read(s).map_err(|e| e.to_string())?);
    }
    match std::env::var("FM1_INPUT").as_deref() {
        Ok("none") => {}
        Ok("held") => {
            for (ms, id) in [(800, 21), (900, 25), (1000, 28)] {
                let at = m.soc.periph.cycle_of_ms(ms);
                m.soc.periph.script.push_back((at, Action::Key { id, down: true }));
            }
        }
        _ => {
            let mut i = 0u64;
            while 1000 + i * 250 < ms_total {
                let id = 21 + ((i * 5) % 12) as u8;
                let on = m.soc.periph.cycle_of_ms(1000 + i * 250);
                let off = m.soc.periph.cycle_of_ms(1000 + i * 250 + 120);
                m.soc.periph.script.push_back((on, Action::Key { id, down: true }));
                m.soc.periph.script.push_back((off, Action::Key { id, down: false }));
                i += 1;
            }
        }
    }
    let mut h0 = std::collections::HashMap::<u32, u64>::new();
    let mut h1 = std::collections::HashMap::<u32, u64>::new();
    let mut last = (m.cpu.insn_count, m.cpu1.as_ref().map_or(0, |c| c.insn_count), m.soc.refill.starved);
    let _ = fm1_core::cnt::take();
    let mut t0 = std::time::Instant::now();
    let (mut sum_ms, mut sum_c0, mut sum_c1, mut sum_miss, mut sum_take, mut n) = (0f64, 0f64, 0f64, 0u64, 0u64, 0u64);
    let mut worst_ms = 0f64;
    let mut hst0 = m.soc.periph.hst;
    let mut ctot = [0u64; fm1_core::cnt::N];
    println!("sec c0_Minsn c1_Minsn c0_idle% missed takes host_ms");
    for s in 1..=ms_total / 1000 {
        while m.soc.periph.ms() < s * 1000 {
            if prof && s > steady {
                m.run(997)?;
                *h0.entry(m.cpu.pc).or_insert(0) += 1;
                if let Some(c1) = m.cpu1.as_ref() {
                    *h1.entry(c1.pc).or_insert(0) += 1;
                }
            } else {
                m.run(100_000)?;
            }
            m.soc.periph.audio.clear();
        }
        let host = t0.elapsed().as_secs_f64() * 1e3;
        let now = (m.cpu.insn_count, m.cpu1.as_ref().map_or(last.1, |c| c.insn_count), m.soc.refill.starved);
        let c = fm1_core::cnt::take();
        let takes: u64 = (0..3).map(|p| c[p][fm1_core::cnt::TAKE]).sum();
        if s == steady {
            let _ = fm1_core::cnt::hist_take();
            hst0 = m.soc.periph.hst;
        }
        if s > steady {
            for (i, t) in ctot.iter_mut().enumerate() {
                *t += (0..3).map(|p| c[p][i]).sum::<u64>();
            }
        }
        let (c0, c1, miss) = ((now.0 - last.0) as f64 / 1e6, (now.1 - last.1) as f64 / 1e6, now.2 - last.2);
        let idle = 100.0 * (1.0 - c0 / mhz as f64);
        println!("{s} {c0:.1} {c1:.1} {idle:.1} {miss} {takes} {host:.0}");
        if s > steady {
            sum_ms += host;
            sum_c0 += c0;
            sum_c1 += c1;
            sum_miss += miss;
            sum_take += takes;
            n += 1;
            worst_ms = worst_ms.max(host);
        }
        last = now;
        t0 = std::time::Instant::now();
    }
    let nf = n.max(1) as f64;
    println!(
        "summary mhz {mhz} steady_s {n} host_ms_per_s {:.1} worst {:.0} c0_M {:.1} c1_M {:.1} c0_idle% {:.1} missed {} missed_per_s {:.2} takes_per_s {:.0} threaded {}",
        sum_ms / nf, worst_ms, sum_c0 / nf, sum_c1 / nf, 100.0 * (1.0 - sum_c0 / nf / mhz as f64), sum_miss, sum_miss as f64 / nf, sum_take as f64 / nf,
        std::env::var_os("FM1_THREADED_CORE1").is_some()
    );
    if fm1_core::cnt::enabled() {
        for (i, name) in fm1_core::cnt::NAMES.iter().enumerate() {
            if *name != "-" {
                println!("count {name} {:.0}", ctot[i] as f64 / nf);
            }
        }
        let mut h = fm1_core::cnt::hist_take();
        h.sort_by(|a, b| a.0.cmp(b.0).then(b.2.cmp(&a.2)));
        for (cat, name, k) in h {
            if k as f64 / nf >= 1000.0 {
                println!("hist {cat} {name} {:.0}", k as f64 / nf);
            }
        }
    }
    for (i, name) in fm1_soc::hle::ST_NAMES.iter().enumerate() {
        println!("hle {name} {:.0}", (m.soc.periph.hst[i] - hst0[i]) as f64 / nf);
    }
    let (held, sp, sh) = fm1_soc::spin::stats();
    println!("spin(main thread) held_M {:.1} probes {sp} hits {sh}", held as f64 / 1e6);
    let ls = &m.soc.loop_skip;
    println!("loopskip skipped_M {:.1} probes {} hits {} c0_skipped_share% {:.1}", ls.skipped as f64 / 1e6, ls.probes, ls.hits, 100.0 * ls.skipped as f64 / m.cpu.insn_count.max(1) as f64);
    for (tag, h) in [("c0", h0), ("c1", h1)] {
        let mut v: Vec<_> = h.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        let tot: u64 = v.iter().map(|x| x.1).sum();
        for (pc, k) in v.iter().take(20) {
            println!("pc {tag} {pc:#010x} {:.1}%", 100.0 * *k as f64 / tot.max(1) as f64);
        }
    }
    Ok(())
}

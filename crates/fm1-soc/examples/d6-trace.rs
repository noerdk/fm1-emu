// deep6: single-step trace around a guest time under the played-notes input (d5-clock's FM1_PLAY /
// FM1_USE). FM1_AT_MS (guest ms to start at), FM1_N (instructions), FM1_STEP (run size before, default
// 100000), FM1_WATCH=<hex,...> RAM words printed when they change. Unthreaded unless FM1_THREADED_CORE1.
use fm1_soc::{machine::{Machine, Options}, stock_from_package, Action};
fn main() -> Result<(), String> {
    let mut a = std::env::args_os().skip(1);
    let package = std::fs::read(a.next().unwrap()).map_err(|e| e.to_string())?;
    let save = a.next();
    let stock = stock_from_package(&package, None)?;
    let mut m = Machine::from_stock(stock, &Options { jit: true, sfc: true, ..Options::default() });
    if let Some(s) = save { m.soc.restore_flash(&std::fs::read(s).unwrap()); }
    let env = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let secs = 120u64;
    if std::env::var_os("FM1_PLAY").is_some() || std::env::var_os("FM1_USE").is_some() {
        let mut i = 0u64;
        while 1000 + i * 250 < secs * 1000 {
            let id = 21 + ((i * 5) % 12) as u8;
            let on = m.soc.periph.cycle_of_ms(1000 + i * 250);
            let off = m.soc.periph.cycle_of_ms(1000 + i * 250 + 120);
            m.soc.periph.script.push_back((on, Action::Key { id, down: true }));
            m.soc.periph.script.push_back((off, Action::Key { id, down: false }));
            i += 1;
        }
    } else if std::env::var_os("FM1_NO_KEYS").is_none() {
        for (ms, id) in [(800, 21), (900, 25), (1000, 28)] {
            let at = m.soc.periph.cycle_of_ms(ms);
            m.soc.periph.script.push_back((at, Action::Key { id, down: true }));
        }
    }
    if std::env::var_os("FM1_USE").is_some() {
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
    }
    let (at, n, step) = (env("FM1_AT_MS", 25_000), env("FM1_N", 20_000), env("FM1_STEP", 100_000) as u32);
    while m.soc.periph.ms() < at {
        m.run(step)?;
        m.soc.periph.audio.clear();
    }
    let watch: Vec<u32> = std::env::var("FM1_WATCH").ok().map(|v| v.split(',').map(|x| u32::from_str_radix(x.trim_start_matches("0x"), 16).unwrap()).collect()).unwrap_or_default();
    let mut wv: Vec<u32> = watch.iter().map(|&w| fm1_core::Bus::read32(&mut m.soc, w)).collect();
    let quiet = std::env::var_os("FM1_QUIET").is_some();
    for _ in 0..n {
        let c = &m.cpu;
        let (pc, cyc, depth) = (c.pc, m.soc.periph.cycles, c.irq_levels.len());
        let w = u64::from_le_bytes(std::array::from_fn(|i| fm1_core::Bus::read8(&mut m.soc, pc + i as u32)));
        let c = &m.cpu;
        if !quiet {
            println!("{cyc} d{depth} {pc:08x} {:<40} r0={:08x} r1={:08x} r2={:08x} r4={:08x} r5={:08x} sp={:08x} c1pc={:08x}", fm1_core::describe(w, pc).unwrap_or_default(),
                c.regs[0], c.regs[1], c.regs[2], c.regs[4], c.regs[5], c.sp, m.cpu1.as_ref().map_or(0, |c| c.pc));
        }
        m.run(1)?;
        m.soc.periph.audio.clear();
        for (i, &a) in watch.iter().enumerate() {
            let v = fm1_core::Bus::read32(&mut m.soc, a);
            if v != wv[i] {
                println!("WATCH {a:08x}: {:08x} -> {v:08x} (after pc {pc:08x} d{depth}, cyc {}, c1pc {:08x})", wv[i], m.soc.periph.cycles, m.cpu1.as_ref().map_or(0, |c| c.pc));
                wv[i] = v;
            }
        }
    }
    Ok(())
}

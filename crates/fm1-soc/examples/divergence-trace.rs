// Divergence finder (deep-analysis section 6): runs a firmware with its save and the benchmarks' held
// notes in fixed steps and prints, after each step, core 0's instruction count, the cycle count, pc, rep
// state and registers; diff two builds' output to find the first step where they part.
// FM1_STEP (instructions per Machine::run, default
// 100000), FM1_CALLS, FM1_FROM/FM1_TO (steps to print), FM1_DUMP_AT/FM1_DUMP_FILE (guest RAM after
// that step), FM1_DESCRIBE=<hex-hex,...> (disassemble after the run). Unthreaded unless
// FM1_THREADED_CORE1 is set. FM1_PLAY / FM1_USE (played notes, the panel used), FM1_NO_LOOPSKIP and
// FM1_HASH (output hashes per step) are deep6's (section 10.5). Warm lists (deep12, section 17):
// FM1_WARM_REC=<file> records one over the run and merges it into the file at the end;
// FM1_WARM=<file> applies the list in the file before step FM1_WARM_AT (default 100; several
// steps comma-separated apply it again at each); what was done goes to stderr.
use fm1_soc::{machine::{Machine, Options}, stock_from_package, Action};
fn main() -> Result<(), String> {
    let mut a = std::env::args_os().skip(1);
    let package = std::fs::read(a.next().unwrap()).map_err(|e| e.to_string())?;
    let save = a.next();
    let stock = stock_from_package(&package, None)?;
    let mut m = Machine::from_stock(stock, &Options { jit: true, sfc: true, ..Options::default() });
    let warm_key = format!("{:016x}", fm1_core::warm::fnv(fm1_core::warm::FNV0, &package));
    let warm_rec = std::env::var_os("FM1_WARM_REC");
    m.warm_record(warm_rec.is_some());
    let warm_list = std::env::var_os("FM1_WARM").map(|f| {
        let list = fm1_soc::warm::load(std::path::Path::new(&f), &warm_key).unwrap().expect("FM1_WARM: no list");
        list.entries()
    });
    let warm_at: Vec<u64> = std::env::var("FM1_WARM_AT").unwrap_or("100".into()).split(',').map(|v| v.parse().unwrap()).collect();
    if let Some(s) = save { m.soc.restore_flash(&std::fs::read(s).unwrap()); }
    if std::env::var_os("FM1_VARIED").is_some() {
        // (soak: pseudo-random presses and releases over the whole matrix, and encoder turns,
        // every 40-300 ms, for FM1_VARIED_S guest seconds)
        let secs: u64 = std::env::var("FM1_VARIED_S").ok().and_then(|v| v.parse().ok()).unwrap_or(600);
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
    } else if std::env::var_os("FM1_PLAY").is_some() || std::env::var_os("FM1_USE").is_some() {
        // (deep6, as the d5-clock example: FM1_PLAY, single notes from 1 s, one every 250 ms, held
        // 120 ms, over 12 keys; FM1_USE, the same plus an encoder turn every 700 ms and EDIT and
        // HOME in turn every 3 s; for FM1_VARIED_S guest seconds, default 600)
        let secs: u64 = std::env::var("FM1_VARIED_S").ok().and_then(|v| v.parse().ok()).unwrap_or(600);
        let mut i = 0u64;
        while 1000 + i * 250 < secs * 1000 {
            let id = 21 + ((i * 5) % 12) as u8;
            let on = m.soc.periph.cycle_of_ms(1000 + i * 250);
            let off = m.soc.periph.cycle_of_ms(1000 + i * 250 + 120);
            m.soc.periph.script.push_back((on, Action::Key { id, down: true }));
            m.soc.periph.script.push_back((off, Action::Key { id, down: false }));
            i += 1;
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
    } else if std::env::var_os("FM1_NO_KEYS").is_none() {
        for (ms, id) in [(800, 21), (900, 25), (1000, 28)] {
            let at = m.soc.periph.cycle_of_ms(ms);
            m.soc.periph.script.push_back((at, Action::Key { id, down: true }));
        }
    }
    if std::env::var_os("FM1_NO_LOOPSKIP").is_some() {
        m.soc.loop_skip.enabled = false; // (deep6: cpu0's loop skip off, the reference for it)
    }
    // FM1_HASH=1 (deep6): each printed step also carries FNV-1a hashes of the audio produced in the
    // step, of the LCD and of guest RAM, so two traces compare output as well as core 0's state
    let hashing = std::env::var_os("FM1_HASH").is_some();
    let fnv = |h: u64, b: &[u8]| b.iter().fold(h, |h, &x| (h ^ x as u64).wrapping_mul(0x100_0000_01b3));
    let mut pcm_h = 0xcbf2_9ce4_8422_2325u64;
    let env = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let (step, from, to, upto) = (env("FM1_STEP", 100_000) as u32, env("FM1_FROM", 0), env("FM1_TO", u64::MAX), env("FM1_CALLS", 1_000_000));
    for i in 0..upto {
        if let Some(list) = warm_list.as_ref().filter(|_| warm_at.contains(&i)) {
            let t0 = std::time::Instant::now();
            let (st, bus) = m.warm_apply(list);
            eprintln!("warm at step {i}: {st:?} core 1 for {bus}, {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
        }
        m.run(step)?;
        if hashing {
            for x in m.soc.periph.audio.iter() {
                pcm_h = fnv(pcm_h, &x.to_le_bytes());
            }
        }
        m.soc.periph.audio.clear();
        if i == env("FM1_DUMP_AT", u64::MAX) {
            std::fs::write(std::env::var("FM1_DUMP_FILE").unwrap(), m.soc.ram.bytes()).unwrap();
        }
        if i >= from && i <= to {
            let c = &m.cpu;
            if hashing {
                let ram_h = fnv(0xcbf2_9ce4_8422_2325, m.soc.ram.bytes());
                let lcd_h = m.soc.lcd.fb.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, v| fnv(h, &v.to_le_bytes()));
                println!("{i} {} {} {:08x} {:08x} {:08x} {} {:?} pcm {pcm_h:016x} lcd {} {lcd_h:016x} flash {} ram {ram_h:016x} c1 {}", c.insn_count, m.soc.periph.cycles, c.pc, c.rep_start, c.rep_end,
                    c.rep_count, c.regs, m.soc.lcd.revision, m.soc.flash.revision, m.cpu1.as_ref().map_or(0, |c| c.insn_count));
            } else {
                println!("{i} {} {} {:08x} {:08x} {:08x} {} {:?}", c.insn_count, m.soc.periph.cycles, c.pc, c.rep_start, c.rep_end, c.rep_count, c.regs);
            }
        }
    }
    if warm_list.is_some() {
        let [n, hint, inputs] = fm1_core::warm_install_stats();
        let c = fm1_core::jit_compile_stats();
        eprintln!("warm installed: {n} units compiled ahead taken by the run; compiled afresh: {hint} (hint registers differed), {inputs} (inputs differed); bodies compiled in all {}", c[0]);
    }
    if let Some(f) = warm_rec {
        let p = std::path::Path::new(&f);
        let old = fm1_soc::warm::load(p, &warm_key).unwrap_or(None);
        let new = m.warm_take();
        let saved = fm1_soc::warm::save(p, &warm_key, old.as_ref(), &new, 1 << 20)?;
        let count = |k| new.iter().filter(|e| e.kind == k).count();
        eprintln!("warm recorded: {} builds, {} compiles, {} rep loops ({} over RAM); file {saved:?}", count(fm1_core::warm::Kind::Build), count(fm1_core::warm::Kind::Code), count(fm1_core::warm::Kind::Rep), new.iter().filter(|e| e.ram.is_some()).count());
    }
    if let Ok(list) = std::env::var("FM1_DESCRIBE") {
        for item in list.split(',') {
            let (a, b) = item.split_once('-').unwrap_or((item, item));
            let parse = |v: &str| u32::from_str_radix(v.trim_start_matches("0x"), 16).unwrap();
            let (mut pc, end) = (parse(a), parse(b));
            while pc <= end {
                let w = u64::from_le_bytes(std::array::from_fn(|i| fm1_core::Bus::read8(&mut m.soc, pc + i as u32)));
                let (len, name) = fm1_core::decode_info(w, pc).unwrap_or((2, "?"));
                println!("DIS {pc:#010x}: {} [{name}] {:016x}", fm1_core::describe(w, pc).unwrap_or_default(), w & ((1u64 << (8 * len)) - 1));
                pc += len as u32;
            }
        }
        
    }
    Ok(())
}

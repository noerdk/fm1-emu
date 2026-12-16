// hlerun: fm1-soc's hle-runner example with the engine: one scripted run, for comparing the engine
// with the core's own machine by function. ENG=perf (or precise): core 0 on the engine, else the
// core's machine alone, as hle-runner.
// hlerun FIRMWARE SCRIPT OUTDIR TOTAL_MS SNAP_MS[,SNAP_MS..]
// Unthreaded unless FM1_THREADED_CORE1 is set; FM1_MHZ (240); HLE switches from the environment.
// Writes OUTDIR/audio.pcm (all of it, from guest 0), lcd_<ms>.rgb565 (240 x 240) at each snapshot,
// flash.bin at the end and state.txt (audio frames, missed refills, the guest ms reached, host s,
// the error if the run stopped, and the HLE counters).
use fm1_soc::{machine::{Machine, Options}, script, stock_from_package};
use std::{fs, path::Path, time::Instant};

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [fw, input, out, total, snaps] = a.as_slice() else {
        return Err("usage: hle-runner FIRMWARE SCRIPT OUTDIR TOTAL_MS SNAPS".into());
    };
    let total: u64 = total.parse().map_err(|_| "TOTAL_MS")?;
    let mut snaps: Vec<u64> = snaps.split(',').filter_map(|s| s.parse().ok()).collect();
    snaps.sort();
    let stock = stock_from_package(&fs::read(fw).map_err(|e| e.to_string())?, None)?;
    let mut m = Machine::from_stock(stock, &Options {
        jit: std::env::var_os("FM1_NO_JIT").is_none(),
        sfc: true,
        mhz: std::env::var("FM1_MHZ").ok().and_then(|v| v.parse().ok()).unwrap_or(240),
        ..Options::default()
    });
    script::queue(&mut m.soc, input);
    if std::env::var_os("HLERUN_NO_SKIP_IDLE").is_some() {
        m.soc.periph.skip_idle = false;
    }
    let mut at = match std::env::var("ENG").ok().as_deref() {
        Some("perf") => Some(fm1_eng::run::Attached::new(&mut m, false)),
        Some("precise") => Some(fm1_eng::run::Attached::new(&mut m, true)),
        _ => None,
    };
    let out = Path::new(out);
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let t0 = Instant::now();
    let mut audio: Vec<i16> = Vec::new();
    let mut err = String::new();
    let mut si = 0;
    // FM1_HLE_PER_S: one line a guest second to stderr (missed refills, the spin hold's totals)
    let per_s = std::env::var_os("FM1_HLE_PER_S").is_some();
    let mut last_s = 0;
    let watch: Vec<u32> = std::env::var("HLERUN_WATCH").unwrap_or_default().split(',').filter_map(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok()).collect();
    // HLERUN_WIN=a,b: from guest ms a to b, steps of 500 instructions, one line each
    let win: Option<(u64, u64)> = std::env::var("HLERUN_WIN").ok().and_then(|v| v.split_once(',').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))));
    let starve_log = std::env::var_os("HLERUN_STARVED").is_some();
    let mut last_starved = 0u64;
    // HLERUN_TRACE=n: the first n steps (100,000 instructions of core 0 each), one line each
    let etrace: Option<u64> = std::env::var("HLERUN_ETRACE").ok().and_then(|v| v.parse().ok());
    let mut steps = 0u64;
    let mut trace_n: u64 = std::env::var("HLERUN_TRACE").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    while m.soc.periph.ms() < total {
        if let Some(a) = at.as_mut() {
            a.eng.trace = etrace.is_some_and(|k| steps == k);
        }
        steps += 1;
        let ms_now = m.soc.periph.ms();
        let fine = win.is_some_and(|(a, b)| ms_now >= a && ms_now < b);
        let step = if fine { std::env::var("HLERUN_WSTEP").ok().and_then(|v| v.parse().ok()).unwrap_or(500) } else { 100_000 };
        if fine {
            let wv: Vec<String> = watch.iter().map(|&a| { let r = fm1_eng::harness::ram(&mut m); let o = (a - 0x01c0_0000) as usize; format!("{:08x}", u32::from_le_bytes(r[o..o + 4].try_into().unwrap())) }).collect();
            eprintln!("W cyc {} pc {:08x} lv {:?} ie {} pend {} c1 {:?} half {} w {:?}", m.soc.periph.cycles, m.cpu.pc, m.cpu.irq_levels, m.cpu.ie, m.soc.periph.any_pending(), m.cpu1.as_ref().map(|c| format!("{:08x}", c.pc)), m.soc.periph.audio_halves, wv);
        }
        let r = match at.as_mut() {
            Some(a) => a.run(&mut m, step),
            None => m.run(step),
        };
        if let Err(e) = r {
            err = e.replace(' ', "_");
            break;
        }
        if trace_n > 0 {
            trace_n -= 1;
            eprintln!("step ms {} pc {:08x} insns {} levels {:?} c1 {:?} cyc {} next_due {} pend {}", m.soc.periph.ms(), m.cpu.pc, m.cpu.insn_count, m.cpu.irq_levels, m.cpu1.as_ref().map(|c| (c.pc, c.insn_count)), m.soc.periph.cycles, m.soc.periph.next_due, m.soc.periph.any_pending());
        }
        if starve_log && m.soc.refill.starved != last_starved {
            last_starved = m.soc.refill.starved;
            eprintln!("starved {} at cyc {} ms {} pc {:08x} levels {:?} ie {} c1 {:?}", last_starved, m.soc.periph.cycles, m.soc.periph.ms(), m.cpu.pc, m.cpu.irq_levels, m.cpu.ie, m.cpu1.as_ref().map(|c| (c.pc, c.insn_count)));
        }
        if per_s && m.soc.periph.ms() / 1000 != last_s {
            last_s = m.soc.periph.ms() / 1000;
            let (held, probes, hits) = fm1_soc::spin::stats();
            eprintln!("sec {last_s} missed {} spin_held {held} probes {probes} hits {hits} c1pc {:08x}", m.soc.refill.starved, m.cpu1.as_ref().map_or(0, |c| c.pc));
        }
        audio.extend_from_slice(&m.soc.periph.audio);
        m.soc.periph.audio.clear();
        while si < snaps.len() && m.soc.periph.ms() >= snaps[si] {
            let fb: Vec<u8> = m.soc.lcd.fb.iter().flat_map(|v| v.to_le_bytes()).collect();
            fs::write(out.join(format!("lcd_{}.rgb565", snaps[si])), fb).map_err(|e| e.to_string())?;
            si += 1;
        }
    }
    if std::env::var_os("HLERUN_BLOCK").is_some() {
        let pc = m.cpu.pc;
        eprintln!("core 0 at {pc:#x}, regs {:x?} sp {:#x} ie {:?} levels {:?}", m.cpu.regs, m.cpu.sp, m.cpu.ie, m.cpu.irq_levels);
        if let Ok(Some((_, st, len))) = m.cpu.block_at(&mut m.soc, pc) {
            for o in &m.cpu.bops[st as usize..(st + len) as usize] {
                eprintln!("   {:?} len {} careful {} head {} glue {}", o.fast, o.len, o.careful, o.pair_head, o.glue);
            }
        }
    }
    let eng = at.as_ref().map(|a| a.eng.stats.clone());
    if let Some(a) = at.take() {
        a.detach(&mut m);
    }
    fs::write(out.join("audio.pcm"), audio.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()).map_err(|e| e.to_string())?;
    fs::write(out.join("flash.bin"), &m.soc.flash.mem).map_err(|e| e.to_string())?;
    let mut st = format!(
        "audio_frames={}\nmissed_refills={}\nmissed_quiet={}\nmissed_replayed={}\nmissed_dropped={}\nmissed_partial={}\nend_ms={}\nhost_s={:.3}\nerror={}\n",
        audio.len() / 2, m.soc.refill.starved, m.soc.refill.starved_quiet, m.soc.refill.replayed, m.soc.refill.dropped, m.soc.refill.partial, m.soc.periph.ms(), t0.elapsed().as_secs_f64(), err
    );
    for (i, n) in fm1_soc::hle::ST_NAMES.iter().enumerate() {
        st += &format!("hle_{n}={}\n", m.soc.periph.hst[i]);
    }
    if let Some(s) = eng {
        st += &format!("eng_translated={}\neng_faults={}\neng_io={}\neng_esc={}\neng_interp={}\n", s.translated, s.faults, s.io_calls, s.esc_calls, s.interp_insns);
    }
    fs::write(out.join("state.txt"), st).map_err(|e| e.to_string())?;
    Ok(())
}

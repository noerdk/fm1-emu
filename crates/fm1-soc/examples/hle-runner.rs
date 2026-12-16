// hle-runner (section 22): one scripted run, for comparing HLE settings with the exact model by
// function (the engine's `hlerun` is the same with the engine).
// hle-runner FIRMWARE SCRIPT OUTDIR TOTAL_MS SNAP_MS[,SNAP_MS..]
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
    let out = Path::new(out);
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let t0 = Instant::now();
    let mut audio: Vec<i16> = Vec::new();
    let mut err = String::new();
    let mut si = 0;
    // FM1_HLE_PER_S: one line a guest second to stderr (missed refills, the spin hold's totals)
    let per_s = std::env::var_os("FM1_HLE_PER_S").is_some();
    let mut last_s = 0;
    while m.soc.periph.ms() < total {
        if let Err(e) = m.run(100_000) {
            err = e.replace(' ', "_");
            break;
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
    fs::write(out.join("audio.pcm"), audio.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()).map_err(|e| e.to_string())?;
    fs::write(out.join("flash.bin"), &m.soc.flash.mem).map_err(|e| e.to_string())?;
    let mut st = format!(
        "audio_frames={}\nmissed_refills={}\nend_ms={}\nhost_s={:.3}\nerror={}\n",
        audio.len() / 2, m.soc.refill.starved, m.soc.periph.ms(), t0.elapsed().as_secs_f64(), err
    );
    for (i, n) in fm1_soc::hle::ST_NAMES.iter().enumerate() {
        st += &format!("hle_{n}={}\n", m.soc.periph.hst[i]);
    }
    fs::write(out.join("state.txt"), st).map_err(|e| e.to_string())?;
    Ok(())
}

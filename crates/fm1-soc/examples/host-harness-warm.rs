// (deep12, section 17) a scripted runner with warm lists, for A/B comparisons:
// FM1_WARM=<file>[,<file>...] applies the list in the (first matching) file (recorded by divergence-trace or by this runner,
// with the same build; firmware key: FNV-1a of the package) at each guest ms of FM1_WARM_AT_MS
// (default "0,2000"); FM1_WARM_REC=<file> records one over the run and merges it into the file.
// What was done goes to stderr.
use std::{fs, path::Path, time::Instant};

use fm1_soc::{
    machine::{Machine, Options},
    script, stock_from_package,
};

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [firmware, input, output] = args.as_slice() else {
        return Err("Usage: harness-runner FIRMWARE INPUT_SCRIPT OUTPUT_DIRECTORY".into());
    };

    let package = fs::read(firmware).map_err(|error| error.to_string())?;
    let stock = stock_from_package(&package, None).map_err(|error| error.to_string())?;
    let mut machine = Machine::from_stock(
        stock,
        &Options {
            jit: std::env::var_os("FM1_NO_JIT").is_none(),
            sfc: true,
            // FM1_MHZ: the guest clock (front-end option, default 240)
            mhz: std::env::var("FM1_MHZ").ok().and_then(|v| v.parse().ok()).unwrap_or(240),
            ..Options::default()
        },
    );
    script::queue(&mut machine.soc, &input.to_string_lossy());
    let key = format!("{:016x}", fm1_soc::warm::fnv(fm1_soc::warm::FNV0, &package));
    let rec = std::env::var_os("FM1_WARM_REC");
    machine.warm_record(rec.is_some());
    // (several files, comma-separated: the one made for this firmware)
    let list = std::env::var("FM1_WARM").ok().map(|fs| {
        fs.split(',').find_map(|f| fm1_soc::warm::load(Path::new(f), &key).ok().flatten()).expect("FM1_WARM: no list for this firmware").entries()
    });
    let at: Vec<u64> = std::env::var("FM1_WARM_AT_MS").unwrap_or("0,2000".into()).split(',').map(|v| v.parse().unwrap()).collect();
    let warm = |machine: &mut Machine, ms: u64| {
        if let Some(l) = list.as_ref().filter(|_| at.contains(&ms)) {
            let (st, bus) = machine.warm_apply(l);
            eprintln!("warm at {ms} ms: {st:?} core 1 for {bus}");
        }
    };
    warm(&mut machine, 0);

    // Fixed guest checkpoints give both builds the same starting state and workload.
    run_until(&mut machine, 2_000)?;
    warm(&mut machine, 2000);
    let start_ms = machine.soc.periph.ms();
    let start = Instant::now();
    for checkpoint in [3_000, 4_000, 5_000, 6_000] {
        run_until(&mut machine, checkpoint)?;
    }
    let elapsed = start.elapsed().as_secs_f64();
    let end_ms = machine.soc.periph.ms();
    let audio = &machine.soc.periph.audio;
    if audio.is_empty() {
        return Err("Firmware produced no audio frames".into());
    }

    let output = Path::new(output);
    fs::create_dir_all(output).map_err(|error| error.to_string())?;
    fs::write(output.join("audio.pcm"), le_bytes(audio, i16::to_le_bytes))
        .map_err(|error| error.to_string())?;
    fs::write(
        output.join("lcd.rgb565"),
        le_bytes(&machine.soc.lcd.fb, u16::to_le_bytes),
    )
    .map_err(|error| error.to_string())?;
    fs::write(output.join("flash.bin"), &machine.soc.flash.mem)
        .map_err(|error| error.to_string())?;
    let state = format!(
        "start_ms={start_ms}\nend_ms={end_ms}\naudio_frames={}\nmissed_refills={}\n",
        audio.len() / 2,
        machine.soc.refill.starved,
    );
    fs::write(output.join("state.txt"), state).map_err(|error| error.to_string())?;
    if list.is_some() {
        eprintln!("warm installed: {:?}", fm1_soc::warm::install_stats());
    }
    println!(
        "{{\"seconds\":{elapsed:.9},\"guest_ms\":{},\"nonzero_samples\":{}}}",
        end_ms - start_ms,
        audio.iter().filter(|&&sample| sample != 0).count(),
    );
    if let Some(f) = rec {
        let p = Path::new(&f);
        let old = fm1_soc::warm::load(p, &key).unwrap_or(None);
        let saved = fm1_soc::warm::save(p, &key, old.as_ref(), &machine.warm_take(), 1 << 20)?;
        eprintln!("warm recorded: {saved:?}");
    }
    Ok(())
}

fn run_until(machine: &mut Machine, target_ms: u64) -> Result<(), String> {
    while machine.soc.periph.ms() < target_ms {
        machine.run(100_000)?;
    }
    Ok(())
}

fn le_bytes<T: Copy>(values: &[T], encode: impl Fn(T) -> [u8; 2]) -> Vec<u8> {
    values.iter().flat_map(|&value| encode(value)).collect()
}

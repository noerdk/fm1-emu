// deep5 C (docs/changes-from-upstream.md): run a firmware with an optional save and an input script
// (fm1_soc::script syntax) and keep the audio from FROM_MS to TO_MS, for listening and note-onset
// comparisons. Usage: d5-listen FIRMWARE SAVE|- SCRIPT FROM_MS TO_MS OUT_DIR. Writes
// audio.pcm, lcd.rgb565 (at the end), flash.bin and state.txt (missed refills, key-scan
// interrupts). Threaded with FM1_THREADED_CORE1=1.
use fm1_soc::{machine::{Machine, Options}, script, stock_from_package};
fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [fw, save, input, from, to, out] = a.as_slice() else {
        return Err("usage: d5-listen FIRMWARE SAVE|- SCRIPT FROM_MS TO_MS OUT_DIR".into());
    };
    let (from, to): (u64, u64) = (from.parse().map_err(|_| "FROM_MS")?, to.parse().map_err(|_| "TO_MS")?);
    let package = std::fs::read(fw).map_err(|e| e.to_string())?;
    let stock = stock_from_package(&package, None)?;
    let mhz = std::env::var("FM1_MHZ").ok().and_then(|v| v.parse().ok()).unwrap_or(240);
    let mut m = Machine::from_stock(stock, &Options { jit: true, sfc: true, mhz, ..Options::default() });
    if save != "-" {
        m.soc.restore_flash(&std::fs::read(save).map_err(|e| e.to_string())?);
    }
    script::queue(&mut m.soc, input);
    while m.soc.periph.ms() < from {
        m.run(100_000)?;
        m.soc.periph.audio.clear();
    }
    let mut audio: Vec<i16> = Vec::new();
    let starved0 = m.soc.refill.starved;
    while m.soc.periph.ms() < to {
        m.run(100_000)?;
        audio.extend_from_slice(&m.soc.periph.audio);
        m.soc.periph.audio.clear();
    }
    let out = std::path::Path::new(out);
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    std::fs::write(out.join("audio.pcm"), audio.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()).map_err(|e| e.to_string())?;
    std::fs::write(out.join("lcd.rgb565"), m.soc.lcd.fb.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()).map_err(|e| e.to_string())?;
    std::fs::write(out.join("flash.bin"), &m.soc.flash.mem).map_err(|e| e.to_string())?;
    let state = format!("from_ms={from}\nto_ms={to}\naudio_frames={}\nmissed_refills={}\nmissed_in_window={}\n", audio.len() / 2, m.soc.refill.starved, m.soc.refill.starved - starved0);
    std::fs::write(out.join("state.txt"), &state).map_err(|e| e.to_string())?;
    print!("{state}");
    Ok(())
}

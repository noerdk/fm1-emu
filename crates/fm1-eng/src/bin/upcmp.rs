//! upcmp <package> <guest ms> <chunk>: upstream with its JIT against upstream interpreted, the same
//! package and input, compared after every `chunk` instructions of core 0 (registers, flags apart)
//! and every 1000 chunks (RAM). Tells what "state-identical to upstream" can mean (flags).
use fm1_eng::harness::*;
fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().collect();
    let pkg = std::fs::read(&a[1]).map_err(|e| e.to_string())?;
    let ms: u64 = a[2].parse().unwrap();
    let chunk: u32 = a[3].parse().unwrap();
    let mut x = machine(&pkg, true, ms)?;
    let mut y = machine(&pkg, false, ms)?;
    let (mut k, mut flagdiff, t0) = (0u64, 0u64, std::time::Instant::now());
    while x.soc.periph.ms() < ms {
        x.run(chunk)?;
        y.run(chunk)?;
        k += 1;
        let (sx, sy) = (Snap::of(&x.cpu), Snap::of(&y.cpu));
        if sx.flags != sy.flags { flagdiff += 1; }
        if !sx.eq_noflags(&sy) || x.soc.periph.cycles != y.soc.periph.cycles {
            println!("DIVERGE at chunk {k}: jit {sx:x?}\n interp {sy:x?}\n cycles {} {}", x.soc.periph.cycles, y.soc.periph.cycles);
            return Ok(());
        }
        if k % 1000 == 0 {
            if ram(&mut x) != ram(&mut y) {
                let (rx, ry) = (ram(&mut x).to_vec(), ram(&mut y).to_vec());
                let d: Vec<usize> = (0..rx.len()).filter(|&i| rx[i] != ry[i]).take(8).collect();
                println!("RAM DIVERGE at chunk {k}: first bytes {d:x?}");
                return Ok(());
            }
        }
        if k % 20000 == 0 {
            println!("chunk {k} ms {} insn {} flagdiff-chunks {flagdiff} host {:.1}s", x.soc.periph.ms(), x.cpu.insn_count, t0.elapsed().as_secs_f64());
        }
    }
    println!("SAME through {} ms ({} insns of core 0, {} chunks; flags differed after {flagdiff})", ms, x.cpu.insn_count, k);
    Ok(())
}

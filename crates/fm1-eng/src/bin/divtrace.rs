//! divtrace <package> <chunk> <k>: both machines to chunk k-1 (equal there), then the engine's
//! chunk k traced (entries, exits, interpreter calls) and the oracle's chunk k as single steps.
use fm1_eng::harness::*;
use fm1_eng::run::EngMachine;
fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().collect();
    let pkg = std::fs::read(&a[1]).map_err(|e| e.to_string())?;
    let chunk: u32 = a[2].parse().unwrap();
    let k: u64 = a[3].parse().unwrap();
    let mut x = machine(&pkg, false, 100)?;
    let mut y = EngMachine::new(machine(&pkg, false, 100)?, true);
    for _ in 1..k {
        x.run(chunk)?;
        y.run(chunk)?;
    }
    println!("at chunk {}: equal {}; pc {:#x} cycles {} next_due {}", k - 1, Snap::of(&x.cpu) == Snap::of(&y.m.cpu), x.cpu.pc, x.soc.periph.cycles, x.soc.periph.next_due);
    y.eng.trace = true;
    y.run(chunk)?;
    y.eng.trace = false;
    println!("engine after: pc {:#x} insn {} cycles {}", y.m.cpu.pc, y.m.cpu.insn_count, y.m.soc.periph.cycles);
    let c0 = x.cpu.insn_count;
    x.run(chunk)?;
    println!("oracle after: pc {:#x} insn {} cycles {}", x.cpu.pc, x.cpu.insn_count, x.soc.periph.cycles);
    let _ = c0;
    // the oracle again, an instruction at a time, from a fresh copy
    let mut z = machine(&pkg, false, 100)?;
    for _ in 1..k {
        z.run(chunk)?;
    }
    for _ in 0..chunk {
        let pc = z.cpu.pc;
        let (_, st, len) = z.cpu.block_at(&mut z.soc, pc).ok().flatten().unwrap_or((0, 0, 0));
        let op = if len > 0 { format!("{:?}", z.cpu.bops[st as usize].fast) } else { "step".into() };
        z.run(1)?;
        println!("  oracle step {pc:#x} {op} -> {:#x} cycles {}", z.cpu.pc, z.soc.periph.cycles);
    }
    Ok(())
}

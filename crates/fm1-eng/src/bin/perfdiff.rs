//! perfdiff <package> <max core-0 insns> [chunk]: the engine in perf mode against the engine in
//! precise mode (M2 diagnosis): perf runs `chunk`, precise catches up to the same core-0
//! instruction count, then core 0's state and RAM are compared; the first difference is printed
//! with the interrupt levels and the last pcs of both. Interrupt timing differs by design, so the
//! first difference is a bug only when no interrupt was taken differently before it.
use fm1_eng::harness::*;
use fm1_eng::run::EngMachine;

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().collect();
    let pkg = std::fs::read(&a[1]).map_err(|e| e.to_string())?;
    let max: u64 = a[2].parse().unwrap();
    let chunk: u32 = a.get(3).map_or(100, |v| v.parse().unwrap());
    let mut p = EngMachine::new(machine(&pkg, false, 60_000)?, false);
    let mut q = EngMachine::new(machine(&pkg, false, 60_000)?, true);
    let mut last = (0u32, 0u32);
    let mut ints = (0u64, 0u64);
    while p.m.cpu.insn_count < max {
        let lv = (p.m.cpu.irq_levels.len(), q.m.cpu.irq_levels.len());
        p.run(chunk)?;
        for _ in 0..64 {
            let gap = p.m.cpu.insn_count.saturating_sub(q.m.cpu.insn_count);
            if gap == 0 {
                break;
            }
            q.run(gap as u32)?;
        }
        if p.m.cpu.irq_levels.len() > lv.0 { ints.0 += 1; }
        if q.m.cpu.irq_levels.len() > lv.1 { ints.1 += 1; }
        let (sp, sq) = (Snap::of(&p.m.cpu), Snap::of(&q.m.cpu));
        let rp = ram(&mut p.m).to_vec();
        let rq = ram(&mut q.m).to_vec();
        let rd: Vec<String> = (0..rp.len()).filter(|&i| rp[i] != rq[i]).take(6).map(|i| format!("{:#x}: {:02x} vs {:02x}", 0x01c0_0000 + i, rp[i], rq[i])).collect();
        if sp.pc != sq.pc || sp.regs != sq.regs || !rd.is_empty() {
            println!("differ at core-0 insns {} / {} (interrupt entries seen {:?}), cycles {} / {}", p.m.cpu.insn_count, q.m.cpu.insn_count, ints, p.m.soc.periph.cycles, q.m.soc.periph.cycles);
            println!(" perf    {sp:x?}\n precise {sq:x?}\n RAM {rd:?}\n last pcs perf {:#x} precise {:#x}", last.0, last.1);
            println!(" core 1: perf {:?} precise {:?}", p.m.cpu1.as_ref().map(|c| (c.pc, c.insn_count)), q.m.cpu1.as_ref().map(|c| (c.pc, c.insn_count)));
            for pc in std::env::var("PD_BLOCKS").unwrap_or_default().split(',').filter_map(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok()) {
                println!(" block {pc:#x}:");
                if let Ok(Some((_, st, len))) = q.m.cpu.block_at(&mut q.m.soc, pc) {
                    for o in &q.m.cpu.bops[st as usize..(st + len) as usize] {
                        println!("   {:?} len {} careful {} head {} glue {}", o.fast, o.len, o.careful, o.pair_head, o.glue);
                    }
                }
            }
            return Ok(());
        }
        last = (sp.pc, sq.pc);
    }
    println!("no difference to {max} core-0 insns (interrupt entries {ints:?})");
    Ok(())
}

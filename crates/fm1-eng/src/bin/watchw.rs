//! watchw <package> <perf|precise> <max core-0 insns> <chunk> <addr,...>: (M2 diagnosis) the engine
//! run in chunks; every change of a watched RAM word is printed with both cores' pcs and counts.
use fm1_eng::harness::*;
use fm1_eng::run::EngMachine;

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().collect();
    let pkg = std::fs::read(&a[1]).map_err(|e| e.to_string())?;
    let precise = a[2] == "precise";
    let max: u64 = a[3].parse().unwrap();
    let chunk: u32 = a[4].parse().unwrap();
    let addrs: Vec<u32> = a[5].split(',').map(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).unwrap()).collect();
    let mut p = EngMachine::new(machine(&pkg, false, 60_000)?, precise);
    let rd = |m: &mut fm1_soc::machine::Machine, a: u32| {
        let r = ram(m);
        let o = (a - 0x01c0_0000) as usize;
        u32::from_le_bytes(r[o..o + 4].try_into().unwrap())
    };
    let mut last: Vec<u32> = addrs.iter().map(|&x| rd(&mut p.m, x)).collect();
    let from: u64 = std::env::var("WW_TRACE_FROM").ok().and_then(|v| v.parse().ok()).unwrap_or(u64::MAX);
    let fine: u64 = std::env::var("WW_FINE_FROM").ok().and_then(|v| v.parse().ok()).unwrap_or(u64::MAX);
    while p.m.cpu.insn_count < max {
        p.run(if p.m.cpu.insn_count >= fine { 1 } else { chunk })?;
        if p.m.cpu.insn_count >= from {
            println!("T {} {:#x} rets {:#x} sp {:#x} r0-3 {:x?} cyc {} c1 {:?} waits {:?} c1pend {:?}", p.m.cpu.insn_count, p.m.cpu.pc, p.m.cpu.rets, p.m.cpu.sp, &p.m.cpu.regs[..4], p.m.soc.periph.cycles, p.m.cpu1.as_ref().map(|c| (c.insn_count, format!("{:#x}", c.pc), c.ie, c.irq_levels.len())), p.m.soc.waits, p.m.soc.pending_irq_for(1));
        }
        for (i, &x) in addrs.iter().enumerate() {
            let v = rd(&mut p.m, x);
            if v != last[i] {
                println!("{x:#x}: {:#x} -> {v:#x} at c0 {} pc {:#x} lv {} | c1 {:?} | cyc {}", last[i], p.m.cpu.insn_count, p.m.cpu.pc, p.m.cpu.irq_levels.len(), p.m.cpu1.as_ref().map(|c| (c.insn_count, format!("{:#x}", c.pc))), p.m.soc.periph.cycles);
                last[i] = v;
            }
        }
    }
    Ok(())
}

//! slicediff <package> <max core-0 insns> <chunk a> <chunk b> [perf|precise]: (M2 diagnosis) the
//! same engine mode run in two slicings; after each of b's runs, a catches up to the same core-0
//! count and the RAM words that differ are listed as they first appear.
use fm1_eng::harness::*;
use fm1_eng::run::EngMachine;
use std::collections::HashSet;

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().collect();
    let pkg = std::fs::read(&a[1]).map_err(|e| e.to_string())?;
    let max: u64 = a[2].parse().unwrap();
    let ca: u32 = a[3].parse().unwrap();
    let cb: u32 = a[4].parse().unwrap();
    let precise = a.get(5).is_some_and(|v| v == "precise");
    let mut x = EngMachine::new(machine(&pkg, false, 60_000)?, precise);
    let mut y = EngMachine::new(machine(&pkg, false, 60_000)?, precise);
    let mut seen: HashSet<usize> = HashSet::new();
    while y.m.cpu.insn_count < max {
        y.run(cb)?;
        while x.m.cpu.insn_count < y.m.cpu.insn_count {
            let gap = (y.m.cpu.insn_count - x.m.cpu.insn_count).min(ca as u64) as u32;
            x.run(gap)?;
        }
        let rx = ram(&mut x.m).to_vec();
        let ry = ram(&mut y.m).to_vec();
        let new: Vec<usize> = (0..rx.len() / 4).filter(|&w| rx[4 * w..4 * w + 4] != ry[4 * w..4 * w + 4] && !seen.contains(&w)).collect();
        if !new.is_empty() {
            let c1 = |m: &fm1_soc::machine::Machine| m.cpu1.as_ref().map(|c| (c.insn_count, format!("{:#x}", c.pc)));
            print!("c0 {} / {} pc {:#x} / {:#x} c1 {:?} / {:?}:", x.m.cpu.insn_count, y.m.cpu.insn_count, x.m.cpu.pc, y.m.cpu.pc, c1(&x.m), c1(&y.m));
            for &w in new.iter().take(8) {
                let rd = |r: &[u8]| u32::from_le_bytes(r[4 * w..4 * w + 4].try_into().unwrap());
                print!(" {:#x}={:#x}/{:#x}", 0x01c0_0000 + 4 * w, rd(&rx), rd(&ry));
            }
            println!("{}", if new.len() > 8 { format!(" (+{})", new.len() - 8) } else { String::new() });
            seen.extend(new);
        }
    }
    Ok(())
}

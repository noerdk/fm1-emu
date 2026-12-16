// deep14 (docs/changes-from-upstream.md): how much of the code a firmware runs a static translator
// could find. static-reach <package>: runs it unthreaded under played notes for FM1_BENCH_MS guest
// ms (default 20000), takes every block both cores built (`Cpu::block_ranges`; the JIT compiles
// from these), then walks the XIP image by recursive descent from the entry: (A) direct branches
// and calls only, every instruction falling through unless it is a goto / return / pop into pc;
// (B) also from every 32-bit constant the code loads (`R = #i`) that lands in the image (address-
// taken code: vectors, function pointers, task entries). Prints the executed bytes each reaches,
// the executed bytes outside XIP (RAM code), and how often code words were written.
use fm1_soc::{machine::{Machine, Options}, stock_from_package, Action, XIP_BASE};
use std::collections::{BTreeSet, HashSet};
fn main() -> Result<(), String> {
    let path = std::env::args().nth(1).ok_or("usage: static-reach <package>")?;
    let package = std::fs::read(&path).map_err(|e| e.to_string())?;
    let stock = stock_from_package(&package, None)?;
    let ms: u64 = std::env::var("FM1_BENCH_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000);
    let mut m = Machine::from_stock(stock, &Options { jit: true, sfc: true, mhz: 240, ..Options::default() });
    let entry = m.cpu.pc;
    eprintln!("entry {entry:#x} {:?}", fm1_isa::decode_win({ let o = (entry - XIP_BASE) as usize; let x = &m.soc.xip; u64::from_le_bytes(std::array::from_fn(|k| x.get(o + k).copied().unwrap_or(0))) }, entry).map(|i| i.syntax()));
    let mut i = 0u64;
    while 1000 + i * 250 < ms {
        let id = 21 + ((i * 5) % 12) as u8;
        let on = m.soc.periph.cycle_of_ms(1000 + i * 250);
        let off = m.soc.periph.cycle_of_ms(1000 + i * 250 + 120);
        m.soc.periph.script.push_back((on, Action::Key { id, down: true }));
        m.soc.periph.script.push_back((off, Action::Key { id, down: false }));
        i += 1;
    }
    // (the block table may begin again: gather as it goes)
    let mut ran: BTreeSet<(u32, u32)> = BTreeSet::new();
    while m.soc.periph.ms() < ms {
        m.run(1_000_000)?;
        m.soc.periph.audio.clear();
        if m.soc.periph.ms() % 1000 < 5 {
            ran.extend(m.cpu.block_ranges());
            if let Some(c1) = m.cpu1.as_ref() { ran.extend(c1.block_ranges()); }
        }
    }
    ran.extend(m.cpu.block_ranges());
    if let Some(c1) = m.cpu1.as_ref() { ran.extend(c1.block_ranges()); }
    let xip = m.soc.xip.clone();
    let in_xip = |a: u32| a >= XIP_BASE && ((a - XIP_BASE) as usize) < xip.len();
    let win = |pc: u32| -> u64 {
        let o = (pc - XIP_BASE) as usize;
        let mut b = [0u8; 8];
        for k in 0..8 { b[k] = xip.get(o + k).copied().unwrap_or(0); }
        u64::from_le_bytes(b)
    };
    let mut consts = Vec::new();
    let walk = |roots: &[u32], consts: &mut Vec<u32>| -> HashSet<u32> {
        let mut seen = HashSet::new();
        let mut work: Vec<u32> = roots.to_vec();
        while let Some(mut pc) = work.pop() {
            loop {
                if !in_xip(pc) || !seen.insert(pc) { break; }
                let w = win(pc);
                let Ok(insn) = fm1_isa::decode_win(w, pc) else { break };
                let len = insn.len() as u32;
                for k in 1..len { seen.insert(pc + k); }
                let syn = insn.syntax();
                if let Some(d) = fm1_core::describe(w, pc) {
                    let p: Vec<&str> = d.split(' ').collect();
                    if p[0] == "T" { if let Ok(t) = u32::from_str_radix(p[1], 16) { work.push(t); } }
                    if p[0] == "I" && p.len() > 2 {
                        if let Ok(v) = p[2].parse::<u32>() { consts.push(v); }
                    }
                }
                let stop = syn.starts_with("goto") || syn.starts_with("gotoss") || syn.starts_with("rt") || syn.starts_with("pc =")
                    || (syn.starts_with('{') && syn.contains("pc") && syn.contains("= [sp++]"));
                if stop { break; }
                pc += len;
            }
        }
        seen
    };
    let a = walk(&[entry], &mut consts);
    let mut roots = vec![entry];
    let mut c2 = Vec::new();
    let _ = walk(&[entry], &mut c2);
    // (B): constants from all the code found so far, to a fixed point
    let mut b = a.clone();
    loop {
        let mut cs = Vec::new();
        let _ = walk(&roots, &mut cs);
        let new: Vec<u32> = cs.into_iter().filter(|&v| in_xip(v) && v & 1 == 0 && !roots.contains(&v)).collect();
        if new.is_empty() { break; }
        roots.extend(new);
        roots.sort(); roots.dedup();
        b = walk(&roots, &mut Vec::new());
        if roots.len() > 200_000 { break; }
    }
    let (mut tot, mut xb, mut ina, mut inb, mut ramb) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut miss: Vec<(u32, u32)> = Vec::new();
    let mut seen_bytes = HashSet::new();
    for &(pc, len) in &ran {
        for k in 0..len {
            let x = pc + k;
            if !seen_bytes.insert(x) { continue; }
            tot += 1;
            if in_xip(x) {
                xb += 1;
                if a.contains(&x) { ina += 1; }
                if b.contains(&x) { inb += 1; } else if k == 0 { miss.push((pc, len)); }
            } else { ramb += 1; }
        }
    }
    let ram_blocks = ran.iter().filter(|r| !in_xip(r.0)).count();
    println!("summary blocks {} executed_bytes {} xip {} ram {} (ram blocks {}) direct_reach% {:.1} with_consts% {:.1} roots {} code_writes {}",
        ran.len(), tot, xb, ramb, ram_blocks, 100.0 * ina as f64 / xb.max(1) as f64, 100.0 * inb as f64 / xb.max(1) as f64, roots.len(), m.soc.ram.code_writes);
    for (pc, len) in miss.iter().take(10) { println!("unreached {pc:#010x} {len}"); }
    Ok(())
}

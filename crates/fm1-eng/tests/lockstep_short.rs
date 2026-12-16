//! A short L1 lockstep run (precise mode against the core's interpreter) for every package in
//! FM1_CORPUS (a directory of .fwsc packages; skipped when it is not set): 300 guest ms, state
//! compared every 5,000 instructions, RAM at the end.
use fm1_eng::harness::{corpus, machine, ram, Snap};
use fm1_eng::run::EngMachine;

fn one(p: &std::path::Path) {
    let fw = p.file_name().unwrap().to_string_lossy();
    let pkg = std::fs::read(p).unwrap();
    let ms = 300;
    let mut x = machine(&pkg, false, ms).unwrap();
    let mut y = EngMachine::new(machine(&pkg, false, ms).unwrap(), true);
    while x.soc.periph.ms() < ms {
        x.run(5000).unwrap();
        y.run(5000).unwrap();
        assert_eq!(Snap::of(&x.cpu), Snap::of(&y.m.cpu), "{fw}: core 0 at {} ms", x.soc.periph.ms());
        assert_eq!(x.soc.periph.cycles, y.m.soc.periph.cycles);
    }
    assert!(ram(&mut x) == ram(&mut y.m), "{fw}: RAM differs");
    assert!(y.eng.stats.trans_insns > 0);
}

#[test]
fn corpus_lockstep_300ms() {
    let c = corpus();
    if c.is_empty() {
        eprintln!("skipped: set FM1_CORPUS to a directory of .fwsc packages");
    }
    for p in &c {
        one(p);
    }
}

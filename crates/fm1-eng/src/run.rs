//! A machine whose core 0 runs on the engine: upstream's `Machine` (its Soc, core 1 and the
//! dual-core loop `run_dual`) with core 0's block loop `run_blocks` re-expressed here around
//! `Engine::run_fast`.
//!
//! Derived from fm1-emu (MIT, (c) 2026 Joakim Eriksson): crates/fm1-soc/src/machine.rs
//! (`run_blocks`, `Machine::run`), without the polling-loop skip (both sides of every comparison
//! run with it off).
use crate::engine::Engine;
use fm1_core::Cpu;
use fm1_soc::machine::{cpu0_between, run_dual, Machine};
use fm1_soc::Soc;

/// upstream's `run_blocks` with the engine's `run_fast` (and no loop skip)
pub fn run_blocks(eng: &mut Engine, cpu: &mut Cpu, soc: &mut Soc, n: u32, pending_tick: &mut bool) -> Result<u32, String> {
    assert!(!soc.loop_skip.enabled, "the engine's run loop has no polling-loop skip");
    soc.take_boot(cpu);
    if soc.reset_due() {
        soc.chip_reset(cpu);
        return Ok(0);
    }
    let mut done = 0u32;
    let mut ticked = std::mem::take(pending_tick);
    while done < n {
        // (core 1's worker, if it runs: its requests to the Soc served between blocks, as
        // upstream's `run_blocks` serves them)
        #[cfg(feature = "h1core")]
        fm1_soc::par::service(soc);
        if ticked || soc.periph.tick() {
            soc.advance(0);
        }
        ticked = false;
        if soc.reset_due() {
            soc.chip_reset(cpu);
            break;
        }
        cpu0_between(cpu, soc);
        let mut stepped = false;
        match eng.run_fast(cpu, soc, n - done) {
            Ok((0, _)) => {
                if let Err(e) = cpu.step(soc) {
                    return Err(format!("{e:?} at pc {:#010x}", cpu.pc));
                }
                done += 1;
                stepped = true;
            }
            Ok((k, due)) => {
                done = (done + k).min(n);
                ticked = due;
            }
            Err(e) => return Err(format!("{e:?} at pc {:#010x}", cpu.pc)),
        }
        if std::mem::take(&mut cpu.pc_trip) {
            if !stepped {
                if let Err(e) = cpu.step(soc) {
                    return Err(format!("{e:?} at pc {:#010x}", cpu.pc));
                }
                done += 1;
            }
            soc.guard_trip(12);
        }
        if soc.cpu1_release {
            break;
        }
        if soc.waits[0].is_some() {
            break;
        }
    }
    *pending_tick = ticked;
    Ok(done)
}

/// (M2b) FM1_ENG_CORE1 (default on; 0 off): core 1 on the engine too when it runs on its worker
/// thread (perf mode), instead of upstream's JIT there.
pub fn core1_on_engine() -> bool {
    static V: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_ENG_CORE1").map_or(true, |v| v != "0"));
    *V
}

#[cfg(feature = "h1core")]
fn c1_runner(ctx: usize, cpu: &mut Cpu, bus: &mut fm1_soc::par::ParBus<'_>, budget: u32) -> Result<(u32, bool), fm1_core::CoreError> {
    // SAFETY: `Attached` keeps the engine boxed while the machine runs with it (`detach` takes
    // the runner off the machine's worker first); only the worker runs it
    let e = unsafe { &mut *(ctx as *mut Engine) };
    e.run_core1(cpu, bus, budget)
}

fn run_machine(eng: &mut Engine, eng1: &mut Option<Box<Engine>>, halt: &mut Option<String>, jit: bool, m: &mut Machine, n: u32) -> Result<(), String> {
    if let Some(h) = halt {
        return Err(h.clone());
    }
    #[cfg(feature = "h1core")]
    let r = {
        // (M2) core 1 on its worker thread (FM1_THREADED_CORE1), as `Machine::run` decides it
        // (derived from fm1-soc machine.rs `Machine::run`): core 0 on the engine here, core 1 on
        // upstream's machinery on the worker (`par`), a slice behind
        let Machine { cpu, cpu1, soc, pending_tick, par, par_off, par_resets, .. } = m;
        let ram_size = soc.ram.len();
        if par.as_mut().is_some_and(|p| p.unprofitable()) {
            *par = None;
            *par_off = true;
            if let Some(c1) = cpu1.as_mut() {
                c1.drop_jit();
            }
        }
        let threaded = fm1_soc::par::enabled() && !*par_off && cpu1.is_some()
            && (par.is_some() || (soc.core1_runs >= 50_000 && soc.core1_io * 4 < soc.core1_runs)) && soc.flaky_core1.is_none() && !cpu.cost_model
            && soc.xip_cache.is_none();
        if threaded {
            if *par_resets != Some(soc.resets) {
                if let Some(c1) = cpu1.as_mut() {
                    c1.drop_jit();
                }
                *par_resets = Some(soc.resets);
            }
            let par = par.get_or_insert_with(fm1_soc::par::Par::new);
            // (M2b) core 1 on its own engine on the worker, once core 0's has mapped the memory
            if !eng.precise && core1_on_engine() && eng.ctx.g != 0 {
                let e1 = eng1.get_or_insert_with(|| Engine::new_core1(eng));
                par.runner = Some((c1_runner as fm1_soc::par::Runner, &mut **e1 as *mut Engine as usize));
                if let Some(c1) = cpu1.as_mut() {
                    if c1.jit_on {
                        c1.drop_jit();
                        c1.jit_on = false;
                    }
                }
            }
            fm1_soc::machine::run_threaded(cpu1, soc, n, ram_size, jit, par, |soc, k| run_blocks(eng, cpu, soc, k, pending_tick))
        } else {
            // (core 1 unthreaded: upstream's run_dual, with the machine's own choice of JIT)
            if let Some(c1) = cpu1.as_mut() {
                c1.jit_on = jit;
            }
            run_dual(cpu1, soc, n, ram_size, jit, |soc, k| run_blocks(eng, cpu, soc, k, pending_tick))
        }
    };
    #[cfg(not(feature = "h1core"))]
    let r = {
        let Machine { cpu, cpu1, soc, pending_tick, .. } = m;
        let ram_size = soc.ram.len();
        run_dual(cpu1, soc, n, ram_size, jit, |soc, k| run_blocks(eng, cpu, soc, k, pending_tick))
    };
    if let Err(e) = &r {
        *halt = Some(e.clone());
    }
    r
}

/// (M2) How far (guest cycles) core 1's worker may fall behind core 0 when it runs on its own
/// thread: 16,384 = 68 µs at 240 MHz (ENGINE-DESIGN.md 3.4's Q, 24,000, measured: Melodee 1.6.1
/// misses audio refills from 65,536 on, none at 32,768 and below; the hle1 core's default is 131,072).
pub const CORE1_LAG: u64 = 16_384;

/// An engine attached to a machine its caller keeps (the port): core 0 runs on the engine, core 1
/// and the Soc stay upstream's (`run_dual`, unthreaded). `detach` gives the machine back as it was
/// (Linux: the Soc's own memory buffers) and must come before the machine is dropped.
pub struct Attached {
    pub eng: Box<Engine>,
    /// (M2b) core 1's engine, on its worker (made when core 1 first runs threaded)
    pub eng1: Option<Box<Engine>>,
    /// perf mode: a call may run past its budget to the next checkpoint (the count it reports
    /// is clamped)
    halt: Option<String>,
    /// core 1 compiled (upstream's JIT) or not: the machine's own choice
    jit1: bool,
}

impl Attached {
    pub fn new(m: &mut Machine, precise: bool) -> Attached {
        // core 0 is the engine's: upstream's JIT stays with core 1 (as the machine was made)
        let jit1 = m.cpu.jit_on;
        m.cpu.jit_on = false;
        m.soc.loop_skip.enabled = false;
        // (M2) core 1's worker at most CORE1_LAG guest cycles behind core 0 (unless
        // FM1_PAR_LAG_SHORT says otherwise)
        #[cfg(feature = "h1core")]
        fm1_soc::par::LAG_SHORT_DEFAULT.store(CORE1_LAG, std::sync::atomic::Ordering::Relaxed);
        Attached { eng: Engine::new(precise), eng1: None, halt: None, jit1 }
    }

    /// `Machine::run` with core 0 on the engine.
    pub fn run(&mut self, m: &mut Machine, n: u32) -> Result<(), String> {
        run_machine(&mut self.eng, &mut self.eng1, &mut self.halt, self.jit1, m, n)
    }

    /// Give the machine back (its memory, and core 0 to upstream's JIT if it had it).
    pub fn detach(mut self, m: &mut Machine) {
        #[cfg(feature = "h1core")]
        if let Some(p) = m.par.as_mut() {
            p.runner = None;
        }
        if let Some(c1) = m.cpu1.as_mut() {
            c1.jit_on = self.jit1;
        }
        self.eng1 = None;
        self.eng.release(&mut m.soc);
        m.cpu.jit_on = self.jit1;
    }
}

pub struct EngMachine {
    pub m: Machine,
    pub eng: Box<Engine>,
    pub eng1: Option<Box<Engine>>,
    halt: Option<String>,
    jit1: bool,
}

impl Drop for EngMachine {
    fn drop(&mut self) {
        self.eng.release(&mut self.m.soc);
    }
}

impl EngMachine {
    pub fn new(mut m: Machine, precise: bool) -> EngMachine {
        let Attached { eng, eng1, halt, jit1 } = Attached::new(&mut m, precise);
        EngMachine { m, eng, eng1, halt, jit1 }
    }

    /// `Machine::run` with core 0 on the engine.
    pub fn run(&mut self, n: u32) -> Result<(), String> {
        run_machine(&mut self.eng, &mut self.eng1, &mut self.halt, self.jit1, &mut self.m, n)
    }
}

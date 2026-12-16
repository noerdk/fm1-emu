// Brick speed test on the port's real state: the firmware with its flash save (as the port
// restores it), optionally with the diagnose run's held notes (FM1_TEST_KEYS=1).
use std::time::{Duration, Instant};

use fm1_soc::{
    machine::{Machine, Options},
    stock_from_package, Action,
};

/// Pin the calling thread to the CPU in `cpu_var` and raise its priority (Linux; untested on the
/// Brick). FM1_PIN=0 turns all of it off. FM1_NICE (default -10, 0: leave it) is the nice value;
/// FM1_RT=<1..99> puts the thread under SCHED_FIFO at that priority instead (a spinning thread
/// under FIFO keeps its core: use it only with the threads pinned to cores of their own).
fn tune_thread(name: &str, cpu_var: &str) {
    let cpu = std::env::var(cpu_var).ok().and_then(|v| v.parse::<usize>().ok());
    let nice = std::env::var("FM1_NICE").ok().and_then(|v| v.parse::<i32>().ok()).unwrap_or(-10);
    let rt = std::env::var("FM1_RT").ok().and_then(|v| v.parse::<i32>().ok()).filter(|p| (1..=99).contains(p));
    let report = os_tune(cpu, nice, rt);
    eprintln!("Thread {name}: {report}");
}

#[cfg(target_os = "linux")]
fn os_tune(cpu: Option<usize>, nice: i32, rt: Option<i32>) -> String {
    #[repr(C)]
    struct CpuSet([u64; 16]); // glibc's cpu_set_t: 1024 bits
    #[repr(C)]
    struct SchedParam {
        priority: i32,
    }
    extern "C" {
        fn gettid() -> i32;
        fn sched_setaffinity(pid: i32, size: usize, set: *const CpuSet) -> i32;
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        fn syscall(n: i64, ...) -> i64;
    }
    const PRIO_PROCESS: i32 = 0; // with a thread id: that thread alone (Linux)
    const SCHED_FIFO: i64 = 1;
    // (the system call itself: musl's sched_setscheduler is a stub that fails with ENOSYS)
    const SYS_SCHED_SETSCHEDULER: i64 = if cfg!(target_arch = "aarch64") { 119 } else { 144 };
    let err = || std::io::Error::last_os_error().to_string();
    // SAFETY: plain system calls on this thread, with valid pointers
    let tid = unsafe { gettid() };
    let mut out = Vec::new();
    if let Some(c) = cpu.filter(|&c| c < 1024) {
        let mut set = CpuSet([0; 16]);
        set.0[c / 64] |= 1 << (c % 64);
        let r = unsafe { sched_setaffinity(0, std::mem::size_of::<CpuSet>(), &set) };
        out.push(if r == 0 { format!("pinned to CPU {c}") } else { format!("pin to CPU {c} failed: {}", err()) });
    }
    if let Some(p) = rt {
        let param = SchedParam { priority: p };
        let r = unsafe { syscall(SYS_SCHED_SETSCHEDULER, 0i64, SCHED_FIFO, &param as *const SchedParam) };
        out.push(if r == 0 { format!("SCHED_FIFO {p}") } else { format!("SCHED_FIFO {p} failed: {}", err()) });
    } else if nice != 0 {
        let r = unsafe { setpriority(PRIO_PROCESS, tid as u32, nice) };
        out.push(if r == 0 { format!("nice {nice}") } else { format!("nice {nice} failed: {}", err()) });
    }
    format!("tid {tid}, {}", if out.is_empty() { "unchanged".into() } else { out.join(", ") })
}

#[cfg(not(target_os = "linux"))]
fn os_tune(_cpu: Option<usize>, _nice: i32, _rt: Option<i32>) -> String {
    "unchanged (pinning and priority are Linux only)".into()
}

fn main() -> Result<(), String> {
    // FM1_EMU_CPU / FM1_CORE1_CPU / FM1_NICE / FM1_RT as the port (FM1_PIN=1 to turn on here)
    if std::env::var("FM1_PIN").is_ok_and(|v| v == "1") {
        tune_thread("main", "FM1_EMU_CPU");
    }
    // (deep14) the worker thread (core 1, threaded): pinned as above, and with FM1_PMU set its own
    // counters too, read at the window's start and end (reported as `PMU c1 ...`)
    let _ = fm1_soc::par::WORKER_START.set(|| {
        if std::env::var("FM1_PIN").is_ok_and(|v| v == "1") {
            tune_thread("fm1-core1", "FM1_CORE1_CPU");
        }
        #[cfg(target_os = "linux")]
        prof::open_c1();
    });
    let mut args = std::env::args_os().skip(1);
    let path = args.next().ok_or("Firmware path is required")?;
    let save = args.next();
    let package = std::fs::read(path).map_err(|error| error.to_string())?;
    let window_seconds = std::env::var("FM1_DIAG_WINDOW_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| (1..=60).contains(seconds))
        .unwrap_or(15);
    let stock = stock_from_package(&package, None).map_err(|error| error.to_string())?;
    // FM1_MHZ: the guest clock (default 240)
    let mhz = std::env::var("FM1_MHZ").ok().and_then(|v| v.parse().ok()).unwrap_or(240);
    let mut machine = Machine::from_stock(stock, &Options { jit: true, sfc: true, mhz, ..Options::default() });
    match save.as_ref().map(std::fs::read) {
        Some(Ok(image)) if image.len() == machine.soc.flash.mem.len() => {
            machine.soc.restore_flash(&image);
            println!("Flash save restored");
        }
        Some(Ok(_)) => return Err("Invalid flash save".into()),
        Some(Err(_)) | None => println!("No flash save: factory state"),
    }
    match std::env::var("FM1_TEST_KEYS").ok().as_deref() {
        None => {}
        // (deep7) the port's played notes: from 1 s a note every 250 ms, held 120 ms, over 12 keys
        Some("play") => {
            for i in 0..2400u64 {
                let id = 21 + ((i * 5) % 12) as u8;
                let (on, off) = (machine.soc.periph.cycle_of_ms(1000 + i * 250), machine.soc.periph.cycle_of_ms(1000 + i * 250 + 120));
                machine.soc.periph.script.push_back((on, Action::Key { id, down: true }));
                machine.soc.periph.script.push_back((off, Action::Key { id, down: false }));
            }
        }
        // (deep8) a lighter hand, as the port's `slow`: a note every 500 ms, held 200 ms
        Some("slow") => {
            for i in 0..1200u64 {
                let id = 21 + ((i * 5) % 12) as u8;
                let (on, off) = (machine.soc.periph.cycle_of_ms(1000 + i * 500), machine.soc.periph.cycle_of_ms(1000 + i * 500 + 200));
                machine.soc.periph.script.push_back((on, Action::Key { id, down: true }));
                machine.soc.periph.script.push_back((off, Action::Key { id, down: false }));
            }
        }
        Some(_) => {
            for (ms, id) in [(800, 21), (900, 25), (1000, 28)] {
                let at = machine.soc.periph.cycle_of_ms(ms);
                machine.soc.periph.script.push_back((at, Action::Key { id, down: true }));
            }
        }
    }
    // FM1_PROFILE=<file>: sample every thread's pc and lr ~1000 times a CPU second (SIGPROF)
    let profile = std::env::var_os("FM1_PROFILE");
    // FM1_BENCH_MS=<n>: warm up for 10 guest seconds (FM1_WARM_MS), then time n guest milliseconds
    if let Some(n) = std::env::var("FM1_BENCH_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        // FM1_WARM_MS: the warm-up in guest ms (default 10000)
        let warm = std::env::var("FM1_WARM_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(10_000);
        while machine.soc.periph.ms() < warm {
            machine.run(100_000)?;
            machine.soc.periph.audio.clear();
        }
        #[cfg(target_os = "linux")]
        let pmu = prof::Pmu::open();
        #[cfg(target_os = "linux")]
        let c1_0 = prof::read_c1();
        // FM1_PSAMPLE=<hex event>:<period>:<file>: the main thread's pc at every period-th
        // event (perf sampling: where L1I refills, 0x01, or icache-miss stalls, 0xe1, happen)
        #[cfg(target_os = "linux")]
        let psample = std::env::var("FM1_PSAMPLE").ok().and_then(|v| prof::Sampler::open(&v));
        #[cfg(target_os = "linux")]
        if profile.is_some() {
            prof::start();
        }
        // (a --cfg fm1_count build: the main thread's counters from here on)
        let _ = fm1_core::cnt::take();
        let (t, m0) = (Instant::now(), machine.soc.periph.ms());
        let (i0, i1) = (machine.cpu.insn_count, machine.cpu1.as_ref().map_or(0, |c| c.insn_count));
        #[cfg(target_os = "linux")]
        let ru0 = prof::rusage_thread();
        // (deep11) FM1_PCM_OUT=<file>: the window's audio (stereo s16) written there after the
        // run, for note-onset comparisons and listening (section 15: FM1_PAR_LAG_SHORT by ear)
        let pcm_out = std::env::var_os("FM1_PCM_OUT");
        let mut pcm: Vec<i16> = Vec::new();
        while machine.soc.periph.ms() < m0 + n {
            machine.run(100_000)?;
            if pcm_out.is_some() {
                pcm.extend_from_slice(&machine.soc.periph.audio);
            }
            machine.soc.periph.audio.clear();
        }
        if let Some(path) = &pcm_out {
            std::fs::write(path, pcm.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()).map_err(|e| e.to_string())?;
            println!("PCM: {} frames from guest ms {m0}", pcm.len() / 2);
        }
        println!("Guest: core 0 {} insns, missed refills {}", machine.cpu.insn_count, machine.soc.refill.starved);
        println!("Bench: {:.3}x real time ({:.2} s for {} guest ms)", n as f64 / 1000.0 / t.elapsed().as_secs_f64(), t.elapsed().as_secs_f64(), n);
        // (deep7) per guest second: both cores' instructions; the main thread's user and kernel
        // time and its context switches (getrusage, RUSAGE_THREAD)
        let gs = n as f64 / 1000.0;
        println!("Load: core 0 {:.1} M insns, core 1 {:.1} M insns per guest s", (machine.cpu.insn_count - i0) as f64 / gs / 1e6, (machine.cpu1.as_ref().map_or(0, |c| c.insn_count) - i1) as f64 / gs / 1e6);
        #[cfg(target_os = "linux")]
        {
            let ru = prof::rusage_thread();
            println!("Thread: user {:.3} s, kernel {:.3} s, voluntary switches {:.0}, involuntary {:.0} per guest s (wall {:.3} s)",
                (ru.0 - ru0.0) / gs, (ru.1 - ru0.1) / gs, (ru.2 - ru0.2) as f64 / gs, (ru.3 - ru0.3) as f64 / gs, t.elapsed().as_secs_f64() / gs);
        }
        if fm1_core::cnt::enabled() {
            let c = fm1_core::cnt::take();
            let secs = n as f64 / 1000.0;
            for (i, name) in fm1_core::cnt::NAMES.iter().enumerate() {
                if *name != "-" {
                    println!("count {name:>16} per guest s: other {:>12.0} scan {:>12.0} wait {:>12.0}", c[0][i] as f64 / secs, c[1][i] as f64 / secs, c[2][i] as f64 / secs);
                }
            }
        }
        #[cfg(target_os = "linux")]
        pmu.report(machine.cpu.insn_count);
        #[cfg(target_os = "linux")]
        prof::report_c1(&c1_0);
        #[cfg(target_os = "linux")]
        if let Some(s) = psample {
            s.write(main as usize).map_err(|e| e.to_string())?;
        }
        #[cfg(target_os = "linux")]
        if let Some(path) = &profile {
            prof::write(path, main as usize).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    let start = Instant::now();
    let mut loud = 0u64;
    for window in 1..=2 {
        // (the profile covers the second window: the first compiles most of the code)
        #[cfg(target_os = "linux")]
        if window == 2 && profile.is_some() {
            prof::start();
        }
        let before = machine.soc.periph.ms();
        let begin = Instant::now();
        let end = start + Duration::from_secs(window * window_seconds);
        while Instant::now() < end {
            machine.run(100_000)?;
            loud += machine.soc.periph.audio.iter().filter(|&&v| v.unsigned_abs() > 64).count() as u64;
            machine.soc.periph.audio.clear();
        }
        println!(
            "Window {window}: {:.2}x real time ({} guest ms total, {} missed refills, {} audible samples)",
            (machine.soc.periph.ms() - before) as f64 / (1000.0 * begin.elapsed().as_secs_f64()),
            machine.soc.periph.ms(),
            machine.soc.refill.starved,
            loud,
        );
    }
    #[cfg(target_os = "linux")]
    if let Some(path) = profile {
        prof::write(&path, main as usize).map_err(|e| e.to_string())?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = profile;
    Ok(())
}

#[cfg(target_os = "linux")]
mod prof {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    const N: usize = 1 << 18;
    const DEPTH: usize = 14;
    /// (pc, lr, thread, core 0's phase (`fm1_core::cnt`), the frame-pointer chain's return addresses)
    static mut SAMPLES: [(u64, u64, u32, u8, [u64; DEPTH]); N] = [(0, 0, 0, 0, [0; DEPTH]); N];
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    /// the end of the main thread's stack ([stack] in /proc/self/maps): frame records are read
    /// only below it
    static STACK_HI: AtomicUsize = AtomicUsize::new(0);

    #[repr(C)]
    struct SigAction {
        handler: usize,
        mask: [u64; 16],
        flags: i32,
        restorer: usize,
    }
    #[repr(C)]
    struct ItimerVal {
        interval: [i64; 2],
        value: [i64; 2],
    }
    extern "C" {
        fn sigaction(sig: i32, act: *const SigAction, old: *mut SigAction) -> i32;
        fn setitimer(which: i32, new: *const ItimerVal, old: *mut ItimerVal) -> i32;
        fn syscall(n: i64, ...) -> i64;
    }

    extern "C" fn on_prof(_sig: i32, _info: *mut u8, ctx: *mut u8) {
        // aarch64 Linux ucontext: uc_mcontext at 176; regs[0] at 184, sp at 432, pc at 440
        // SAFETY: the kernel passes a valid ucontext for SA_SIGINFO handlers
        let (pc, lr, mut fp, sp) = unsafe {
            (*(ctx.add(440) as *const u64), *(ctx.add(184 + 30 * 8) as *const u64), *(ctx.add(184 + 29 * 8) as *const u64), *(ctx.add(432) as *const u64))
        };
        let i = NEXT.fetch_add(1, Relaxed);
        if i < N {
            // the frame records (a build with frame pointers): [fp] = the caller's fp, [fp + 8]
            // its return address; only within 1 MB above sp, going up
            let mut chain = [0u64; DEPTH];
            for c in chain.iter_mut() {
                if fp & 7 != 0 || fp < sp || fp + 16 > STACK_HI.load(Relaxed) as u64 {
                    break;
                }
                // SAFETY: fp lies on this thread's stack (checked above)
                let (next, ret) = unsafe { (*(fp as *const u64), *((fp + 8) as *const u64)) };
                *c = ret;
                if next <= fp {
                    break;
                }
                fp = next;
            }
            // SAFETY: each slot is written once, by the sample that took its index
            let tid = unsafe { syscall(178) } as u32;
            unsafe { SAMPLES[i] = (pc, lr, tid, fm1_core::cnt::phase(), chain) };
        }
    }

    /// (user s, kernel s, voluntary, involuntary context switches) of the calling thread
    pub fn rusage_thread() -> (f64, f64, i64, i64) {
        extern "C" {
            fn getrusage(who: i32, ru: *mut [i64; 18]) -> i32;
        }
        let mut r = [0i64; 18];
        // SAFETY: struct rusage is 18 longs on 64-bit Linux; RUSAGE_THREAD = 1
        unsafe { getrusage(1, &mut r) };
        (r[0] as f64 + r[1] as f64 / 1e6, r[2] as f64 + r[3] as f64 / 1e6, r[16], r[17])
    }

    pub fn start() {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        if let Some(l) = maps.lines().find(|l| l.ends_with("[stack]")) {
            let hi = l.split(['-', ' ']).nth(1).and_then(|v| usize::from_str_radix(v, 16).ok()).unwrap_or(0);
            STACK_HI.store(hi, Relaxed);
        }
        let act = SigAction { handler: on_prof as usize, mask: [0; 16], flags: 4 | 0x1000_0000, restorer: 0 };
        let t = ItimerVal { interval: [0, 1000], value: [0, 1000] };
        // SAFETY: plain libc calls with valid structures
        unsafe {
            sigaction(27, &act, std::ptr::null_mut());
            if std::env::var_os("FM1_PROFILE_MAIN").is_some() {
                // only this (the main) thread, 1000 times a wall-clock second: timer_create
                // with SIGEV_THREAD_ID (a process-wide SIGPROF mostly lands on a spinning thread)
                let mut sev = [0u8; 64];
                sev[8..12].copy_from_slice(&27i32.to_ne_bytes()); // signo
                sev[12..16].copy_from_slice(&4i32.to_ne_bytes()); // SIGEV_THREAD_ID
                let tid = syscall(178) as i32;
                sev[16..20].copy_from_slice(&tid.to_ne_bytes());
                let mut id = 0i32;
                syscall(107, 1i64, sev.as_ptr(), &mut id as *mut i32);
                // FM1_PROFILE_US: the interval (default 1000 us)
                let us = std::env::var("FM1_PROFILE_US").ok().and_then(|v| v.parse::<i64>().ok()).unwrap_or(1000);
                let spec: [i64; 4] = [0, us * 1000, 0, us * 1000];
                syscall(110, id as i64, 0i64, spec.as_ptr(), std::ptr::null_mut::<u8>());
            } else {
                setitimer(2, &t, std::ptr::null_mut());
            }
        }
    }

    /// The main thread's hardware counters (perf_event_open), for the bench window.
    pub struct Pmu(Vec<(String, i32)>);
    /// (deep14) the worker thread's counters (`open_c1`, on that thread as it starts)
    static C1: std::sync::Mutex<Vec<(String, i32)>> = std::sync::Mutex::new(Vec::new());
    pub fn open_c1() {
        if std::env::var_os("FM1_PMU").is_some() {
            *C1.lock().unwrap() = Pmu::open().0;
        }
    }
    fn read_fd(fd: i32) -> Option<u64> {
        let mut x = [0u64; 3];
        // SAFETY: a 24-byte read of the counter, time enabled and time running
        let ok = fd >= 0 && unsafe { read(fd, x.as_mut_ptr() as *mut u8, 24) } == 24;
        ok.then(|| if x[2] > 0 && x[2] < x[1] { (x[0] as f64 * x[1] as f64 / x[2] as f64) as u64 } else { x[0] })
    }
    pub fn read_c1() -> Vec<Option<u64>> {
        C1.lock().unwrap().iter().map(|(_, fd)| read_fd(*fd)).collect()
    }
    pub fn report_c1(before: &[Option<u64>]) {
        let c1 = C1.lock().unwrap();
        for ((name, fd), b) in c1.iter().zip(before) {
            match (read_fd(*fd), b) {
                (Some(x), Some(b)) => println!("PMU c1 {name}: {}", x.saturating_sub(*b)),
                _ => println!("PMU c1 {name}: unavailable"),
            }
        }
    }
    #[repr(C)]
    #[derive(Default)]
    struct Attr {
        typ: u32,
        size: u32,
        config: u64,
        sample: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        rest: [u64; 10],
    }
    extern "C" {
        fn read(fd: i32, buf: *mut u8, n: usize) -> isize;
    }
    impl Pmu {
        pub fn open() -> Pmu {
            let hw = |c: u64| (0u32, c);
            // HW_CACHE: id | op << 8 | result << 16 (L1D 0, L1I 1, LL 2, DTLB 3, ITLB 4; read 0; miss 1)
            let cache = |id: u64| (3u32, id | 1 << 16);
            let mut list: Vec<(String, (u32, u64))> = vec![
                ("cycles", hw(0)), ("instructions", hw(1)), ("branches", hw(4)), ("branch misses", hw(5)),
                ("L1D read misses", cache(0)), ("L1I read misses", cache(1)), ("LL read misses", cache(2)),
                ("DTLB misses", cache(3)), ("ITLB misses", cache(4)),
                ("stalled frontend", hw(7)), ("stalled backend", hw(8)),
            ].into_iter().map(|(n, e)| (n.to_string(), e)).collect();
            // FM1_PMU=<hex,...> (or hex+hex: brick-ab.sh splits a variant's variables at commas): raw PMU events instead (PERF_TYPE_RAW; Cortex-A53: at most 6
            // besides the cycle counter run without multiplexing; counts are scaled if they were)
            if let Ok(v) = std::env::var("FM1_PMU") {
                list = v.split([',', '+']).filter_map(|x| u64::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok())
                    .map(|e| (format!("raw 0x{e:02x}"), (4u32, e))).collect();
                list.insert(0, ("cycles".into(), hw(0)));
            }
            let mut v = Vec::new();
            for (name, (typ, config)) in list {
                // read_format: TOTAL_TIME_ENABLED | TOTAL_TIME_RUNNING (to scale a multiplexed count)
                // exclude kernel, hv (FM1_PMU_KERNEL=1: the kernel's share counted too)
                let excl = if std::env::var_os("FM1_PMU_KERNEL").is_some() { 1 << 6 } else { 1 << 5 | 1 << 6 };
                let a = Attr { typ, size: std::mem::size_of::<Attr>() as u32, config, read_format: 3, flags: excl, ..Default::default() };
                // SAFETY: perf_event_open(attr, pid 0 = this thread, cpu -1, group -1, flags 0)
                let fd = unsafe { syscall(241, &a as *const Attr, 0i64, -1i64, -1i64, 0i64) } as i32;
                v.push((name, fd));
            }
            Pmu(v)
        }
        pub fn report(&self, guest_insns: u64) {
            let _ = guest_insns;
            let mut vals = Vec::new();
            for (name, fd) in &self.0 {
                let mut x = [0u64; 3];
                // SAFETY: a 24-byte read of the counter, time enabled and time running
                let ok = *fd >= 0 && unsafe { read(*fd, x.as_mut_ptr() as *mut u8, 24) } == 24;
                let scaled = if x[2] > 0 && x[2] < x[1] { (x[0] as f64 * x[1] as f64 / x[2] as f64) as u64 } else { x[0] };
                vals.push((name.as_str(), ok.then_some(scaled), ok && x[2] < x[1]));
            }
            let get = |n: &str| vals.iter().find(|v| v.0 == n).and_then(|v| v.1);
            for (name, v, mux) in &vals {
                match v {
                    Some(x) => println!("PMU {name}: {x}{}", if *mux { " (multiplexed, scaled)" } else { "" }),
                    None => println!("PMU {name}: unavailable"),
                }
            }
            let ins = get("instructions").or(get("raw 0x08"));
            if let (Some(c), Some(i)) = (get("cycles"), ins) {
                println!("PMU IPC: {:.2}", i as f64 / c as f64);
            }
        }
    }

    /// Event sampling into a perf ring buffer, read once at the end (sized so it need not be
    /// drained: lost records are reported).
    pub struct Sampler {
        base: *mut u8,
        len: usize,
        path: String,
    }
    extern "C" {
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    }
    impl Sampler {
        pub fn open(spec: &str) -> Option<Sampler> {
            let mut it = spec.splitn(3, ':');
            let ev = u64::from_str_radix(it.next()?.trim_start_matches("0x"), 16).ok()?;
            let period: u64 = it.next()?.parse().ok()?;
            let path = it.next()?.to_string();
            // sample_type IP (1); flags exclude_kernel, exclude_hv (FM1_PSAMPLE_KERNEL=1: kernel
            // pcs too, to be named from /proc/kallsyms; event 11 is the cycle counter)
            let excl = if std::env::var_os("FM1_PSAMPLE_KERNEL").is_some() { 1 << 6 } else { 1 << 5 | 1 << 6 };
            let a = Attr { typ: 4, size: std::mem::size_of::<Attr>() as u32, config: ev, sample: period, sample_type: 1, flags: excl, ..Default::default() };
            // SAFETY: perf_event_open as above
            let fd = unsafe { syscall(241, &a as *const Attr, 0i64, -1i64, -1i64, 0i64) } as i32;
            if fd < 0 {
                eprintln!("FM1_PSAMPLE: perf_event_open failed: {}", std::io::Error::last_os_error());
                return None;
            }
            let len = (1 + 4096) * 4096; // 16 MB of records
            // SAFETY: a shared mapping of the event's ring buffer, PROT_READ|PROT_WRITE, MAP_SHARED
            let base = unsafe { mmap(std::ptr::null_mut(), len, 3, 1, fd, 0) };
            if base as isize == -1 {
                eprintln!("FM1_PSAMPLE: mmap failed: {}", std::io::Error::last_os_error());
                return None;
            }
            Some(Sampler { base, len, path })
        }
        pub fn write(&self, anchor: usize) -> std::io::Result<()> {
            use std::io::Write;
            // SAFETY: the mapping is live; data_head at 1024 of the control page, data from page 1
            let head = unsafe { std::ptr::read_volatile(self.base.add(1024) as *const u64) } as usize;
            let size = self.len - 4096;
            let data = unsafe { std::slice::from_raw_parts(self.base.add(4096), size) };
            let mut f = std::io::BufWriter::new(std::fs::File::create(&self.path)?);
            writeln!(f, "anchor {anchor:x}")?;
            let (mut at, mut n, mut lost) = (head.saturating_sub(size), 0u64, 0u64);
            while at + 8 <= head {
                let o = at % size;
                let typ = u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
                let sz = u16::from_le_bytes(data[o + 6..o + 8].try_into().unwrap()) as usize;
                if sz == 0 {
                    break;
                }
                if typ == 9 {
                    let p = (o + 8) % size;
                    writeln!(f, "{:x}", u64::from_le_bytes(data[p..p + 8].try_into().unwrap()))?;
                    n += 1;
                } else if typ == 2 {
                    let p = (o + 16) % size;
                    lost += u64::from_le_bytes(data[p..p + 8].try_into().unwrap());
                }
                at += sz;
            }
            println!("PSAMPLE: {n} samples, {lost} lost, ring {} of {} bytes", head, size);
            Ok(())
        }
    }

    pub fn write(path: &std::ffi::OsStr, anchor: usize) -> std::io::Result<()> {
        let t = ItimerVal { interval: [0, 0], value: [0, 0] };
        // SAFETY: stops the timer
        unsafe { setitimer(2, &t, std::ptr::null_mut()) };
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
        writeln!(f, "anchor {anchor:x}")?;
        let n = NEXT.load(Relaxed).min(N);
        for i in 0..n {
            // SAFETY: the timer is stopped; slots below n are written
            let (pc, lr, tid, phase, chain) = unsafe { SAMPLES[i] };
            write!(f, "{tid} {pc:x} {lr:x} p{phase}")?;
            for r in chain.iter().take_while(|&&r| r != 0) {
                write!(f, " {r:x}")?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

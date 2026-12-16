//! The platform layer: signal handlers and the faulting pc in a ucontext, code-memory protection
//! (W^X) and instruction-cache maintenance, the thread's hardware counters. AArch64 macOS (the
//! development host) and AArch64 Linux (the Brick, glibc).
use std::ffi::c_void;

pub type Handler = extern "C" fn(i32, *mut libc::siginfo_t, *mut c_void);

/// The saved pc in a signal handler's ucontext.
///
/// - macOS arm64: `uc_mcontext` is a pointer at 48; in the mcontext, `__ss.__pc` at 16 + 256.
/// - Linux aarch64: `uc_mcontext` is inline (offset 176: flags, link, stack, a 128-byte sigset,
///   16-aligned); in it `fault_address`, `regs[31]`, `sp`, then `pc` (264): 440 in all.
#[inline]
pub unsafe fn uc_pc(uctx: *mut c_void) -> *mut u64 {
    #[cfg(target_os = "macos")]
    {
        let mc = *((uctx as *mut u8).add(48) as *const *mut u8);
        mc.add(16 + 256) as *mut u64
    }
    #[cfg(target_os = "linux")]
    {
        (uctx as *mut u8).add(UC_PC) as *mut u64
    }
}
#[cfg(target_os = "linux")]
pub const UC_PC: usize = std::mem::offset_of!(libc::ucontext_t, uc_mcontext) + std::mem::offset_of!(libc::mcontext_t, pc);
#[cfg(target_os = "linux")]
const _: () = assert!(UC_PC == 440, "aarch64 Linux ucontext: pc at 440");

/// Install `h` for `sig` (SA_SIGINFO | SA_ONSTACK, plus `extra` flags); the previous action.
pub fn install(sig: i32, h: Handler, extra: i32) -> libc::sigaction {
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = h as usize;
        act.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | extra;
        libc::sigemptyset(&mut act.sa_mask);
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig, &act, &mut old);
        old
    }
}

/// Hand a signal that is not ours to the previous action (or the default one, which then acts
/// when the faulting instruction runs again).
pub unsafe fn chain(old: &libc::sigaction, sig: i32, info: *mut libc::siginfo_t, uctx: *mut c_void) {
    let h = old.sa_sigaction;
    if h > 1 {
        if old.sa_flags & libc::SA_SIGINFO != 0 {
            let f: Handler = std::mem::transmute(h);
            f(sig, info, uctx);
        } else {
            let f: extern "C" fn(i32) = std::mem::transmute(h);
            f(sig);
        }
    } else {
        let mut dfl: libc::sigaction = std::mem::zeroed();
        dfl.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(sig, &dfl, std::ptr::null_mut());
    }
}

// ---------------------------------------------------------------- code memory
pub const PROT_RW: i32 = libc::PROT_READ | libc::PROT_WRITE;
pub const PROT_RX: i32 = libc::PROT_READ | libc::PROT_EXEC;

/// Reserve `bytes` of code memory. macOS: MAP_JIT, RWX with per-thread W^X. Linux: read+execute;
/// writes go through `write_begin`/`write_end` (mprotect RW, then back to RX).
pub fn code_map(bytes: usize) -> *mut u8 {
    #[cfg(target_os = "macos")]
    let p = unsafe { libc::mmap(std::ptr::null_mut(), bytes, PROT_RW | libc::PROT_EXEC, libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT, -1, 0) };
    #[cfg(target_os = "linux")]
    let p = unsafe { libc::mmap(std::ptr::null_mut(), bytes, PROT_RX, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE, -1, 0) };
    assert!(p != libc::MAP_FAILED, "code arena");
    p as *mut u8
}

#[cfg(target_os = "linux")]
fn pages(p: *mut u8, len: usize) -> (*mut c_void, usize) {
    let ps = page_size();
    let a = p as usize & !(ps - 1);
    let e = (p as usize + len + ps - 1) & !(ps - 1);
    (a as *mut c_void, e - a)
}

/// Before writing code at [p, p + len) (async-signal-safe: a syscall, no allocation).
#[inline]
pub fn write_begin(p: *mut u8, len: usize) {
    #[cfg(target_os = "macos")]
    {
        let _ = (p, len);
        unsafe { pthread_jit_write_protect_np(0) };
    }
    #[cfg(target_os = "linux")]
    unsafe {
        let (a, n) = pages(p, len);
        let r = libc::mprotect(a, n, PROT_RW);
        debug_assert_eq!(r, 0);
        let _ = r;
    }
}

/// After writing code at [p, p + len): executable again, and the instruction cache made
/// coherent with what was written.
#[inline]
pub fn write_end(p: *mut u8, len: usize) {
    #[cfg(target_os = "macos")]
    unsafe {
        pthread_jit_write_protect_np(1);
        sys_icache_invalidate(p as *mut c_void, len);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        let (a, n) = pages(p, len);
        let r = libc::mprotect(a, n, PROT_RX);
        debug_assert_eq!(r, 0);
        let _ = r;
        icache_sync(p as usize, len);
    }
}

/// dc cvau over the range, dsb, ic ivau over it, dsb, isb (the lines from CTR_EL0).
#[cfg(target_os = "linux")]
#[inline]
pub unsafe fn icache_sync(p: usize, len: usize) {
    use std::arch::asm;
    let ctr: u64;
    asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack));
    let dline = 4usize << ((ctr >> 16) & 15);
    let iline = 4usize << (ctr & 15);
    let end = p + len;
    let mut a = p & !(dline - 1);
    while a < end {
        asm!("dc cvau, {}", in(reg) a, options(nostack));
        a += dline;
    }
    asm!("dsb ish", options(nostack));
    let mut a = p & !(iline - 1);
    while a < end {
        asm!("ic ivau, {}", in(reg) a, options(nostack));
        a += iline;
    }
    asm!("dsb ish", "isb", options(nostack));
}

#[cfg(target_os = "macos")]
extern "C" {
    fn pthread_jit_write_protect_np(enabled: i32);
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
}

pub fn page_size() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    static PS: AtomicUsize = AtomicUsize::new(0);
    let v = PS.load(Relaxed);
    if v != 0 {
        return v;
    }
    let v = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    PS.store(v, Relaxed);
    v
}

// ---------------------------------------------------------------- counters
#[cfg(target_os = "macos")]
extern "C" {
    fn thread_selfcounts(kind: i32, buf: *mut u64, n: usize) -> i32;
}

/// (instructions, cycles) of this thread so far, user mode. macOS: the fixed counters (no root).
/// Linux: perf_event_open on this thread (0, 0 when the kernel refuses).
pub fn counters() -> (u64, u64) {
    #[cfg(target_os = "macos")]
    {
        let mut b = [0u64; 2];
        unsafe { thread_selfcounts(1, b.as_mut_ptr(), 16) };
        (b[0], b[1])
    }
    #[cfg(target_os = "linux")]
    {
        PE.with(|pe| {
            let (fi, fc) = pe.get().unwrap_or_else(|| {
                let v = (perf_open(1), perf_open(0));
                pe.set(Some(v));
                v
            });
            (perf_read(fi), perf_read(fc))
        })
    }
}

#[cfg(target_os = "linux")]
thread_local! {
    static PE: std::cell::Cell<Option<(i32, i32)>> = const { std::cell::Cell::new(None) };
}

/// perf_event_attr, the first 64 bytes (PERF_ATTR_SIZE_VER0)
#[cfg(target_os = "linux")]
#[repr(C)]
struct PerfAttr {
    type_: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup: u32,
    bp_type: u32,
    bp_addr: u64,
}

/// PERF_TYPE_HARDWARE, config 0 = cycles, 1 = instructions; user mode only.
#[cfg(target_os = "linux")]
fn perf_open(config: u64) -> i32 {
    let a = PerfAttr { type_: 0, size: 64, config, sample_period: 0, sample_type: 0, read_format: 0, flags: (1 << 5) | (1 << 6), wakeup: 0, bp_type: 0, bp_addr: 0 };
    unsafe { libc::syscall(libc::SYS_perf_event_open, &a as *const PerfAttr, 0, -1, -1, 0) as i32 }
}

#[cfg(target_os = "linux")]
fn perf_read(fd: i32) -> u64 {
    if fd < 0 {
        return 0;
    }
    let mut v = 0u64;
    unsafe { libc::read(fd, &mut v as *mut u64 as *mut c_void, 8) };
    v
}

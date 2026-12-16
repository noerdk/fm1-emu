//! SIGPROF sampling of where the thread is: inside the code arena or not (the share of time
//! outside translated code, without the counting brackets' distortion).
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

static LO: AtomicUsize = AtomicUsize::new(0);
static HI: AtomicUsize = AtomicUsize::new(0);
pub static IN: AtomicU64 = AtomicU64::new(0);
pub static OUT: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
struct Timeval {
    sec: i64,
    usec: i64,
}
#[repr(C)]
struct Itimerval {
    interval: Timeval,
    value: Timeval,
}
extern "C" {
    fn setitimer(which: i32, new: *const Itimerval, old: *mut Itimerval) -> i32;
}
const ITIMER_PROF: i32 = 2;

extern "C" fn on_prof(_sig: i32, _info: *mut libc::siginfo_t, uctx: *mut std::ffi::c_void) {
    unsafe {
        let pc = *crate::sys::uc_pc(uctx) as usize;
        if pc >= LO.load(Relaxed) && pc < HI.load(Relaxed) {
            IN.fetch_add(1, Relaxed);
        } else {
            OUT.fetch_add(1, Relaxed);
        }
    }
}

/// Sample every `us` microseconds of this process's CPU time; `range`: the code arena.
pub fn start(us: i64, range: (usize, usize)) {
    set_range(range);
    unsafe {
        crate::sys::install(libc::SIGPROF, on_prof, libc::SA_RESTART);
        let t = Itimerval { interval: Timeval { sec: 0, usec: us }, value: Timeval { sec: 0, usec: us } };
        setitimer(ITIMER_PROF, &t, std::ptr::null_mut());
    }
}
pub fn set_range(range: (usize, usize)) {
    LO.store(range.0, Relaxed);
    HI.store(range.1, Relaxed);
}
pub fn stop() {
    unsafe {
        let t = Itimerval { interval: Timeval { sec: 0, usec: 0 }, value: Timeval { sec: 0, usec: 0 } };
        setitimer(ITIMER_PROF, &t, std::ptr::null_mut());
    }
}

/// Sample only the calling thread, every `us` microseconds of its CPU time (Linux: a POSIX timer
/// on CLOCK_THREAD_CPUTIME_ID aimed at this thread; macOS: the process timer). False if refused.
pub fn start_thread(us: i64, range: (usize, usize)) -> bool {
    set_range(range);
    #[cfg(target_os = "linux")]
    unsafe {
        crate::sys::install(libc::SIGPROF, on_prof, libc::SA_RESTART);
        let mut sev: libc::sigevent = std::mem::zeroed();
        sev.sigev_notify = libc::SIGEV_THREAD_ID;
        sev.sigev_signo = libc::SIGPROF;
        sev.sigev_notify_thread_id = libc::gettid();
        let mut t: libc::timer_t = std::mem::zeroed();
        if libc::timer_create(libc::CLOCK_THREAD_CPUTIME_ID, &mut sev, &mut t) != 0 {
            return false;
        }
        let ts = libc::timespec { tv_sec: 0, tv_nsec: us * 1000 };
        let its = libc::itimerspec { it_interval: ts, it_value: ts };
        libc::timer_settime(t, 0, &its, std::ptr::null_mut()) == 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        start(us, range);
        true
    }
}

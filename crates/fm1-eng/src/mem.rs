//! Guest memory as one host mapping (ENGINE-DESIGN.md 3.1), and the code-word flags.
//!
//! - `G`: a 4 GiB reservation, PROT_NONE. Guest address a is host G + a.
//! - RAM (and SRAM2 and the overlay RAM) are one memory for the Soc, core 1 and translated code.
//!   macOS: the Soc's own bytes, remapped (mach_vm_remap, shared, not copied) to G + their base.
//!   Linux: each RAM moves into a memfd mapped twice, at G + its base and at a host address the
//!   Soc's `Ram` then uses (its `Vec` is swapped for one over that mapping; `release` swaps the
//!   original back, with the current bytes, before the Soc may be dropped).
//! - XIP: a read-only copy of the Soc's window: the image and (M2d) where the window shows the
//!   flash chip past it, the chip's bytes; whole pages, the rest PROT_NONE (the Soc answers
//!   there). The Soc counts changes to the window (`Soc::xip_gen`: erases and programs, SFCENC);
//!   the engine copies the changed pages again (`refresh_xip`) before translated code reads on.
//! - Everything else stays PROT_NONE: an access there faults, and the fault handler sends the
//!   site to the Soc (fastmem with backpatching).
//! - The code-word flags (`Ram::code`, one byte per RAM word) are remapped too, so that the flag of
//!   guest word a is at `F + (a >> 2)` for a pointer F (pinned in x8): a store checks it in three
//!   instructions. The flag area for SRAM2 and the overlay is a zero page range (no code there:
//!   upstream builds blocks only over XIP and RAM).
use std::ffi::c_void;

pub const RAM_BASE: u32 = 0x01c0_0000;
pub const SRAM2_BASE: u32 = 0x01f0_0000;
pub const XIP_BASE: u32 = 0x0200_0000;
pub const OVL_BASE: u32 = 0x0400_0000;

pub const PAGE: usize = 16384;

use libc::{mmap, mprotect, munmap, MAP_FAILED, MAP_FIXED, MAP_PRIVATE, PROT_NONE, PROT_READ, PROT_WRITE};
#[cfg(target_os = "macos")]
use libc::MAP_ANON;
#[cfg(target_os = "linux")]
use libc::MAP_ANONYMOUS as MAP_ANON;

#[cfg(target_os = "macos")]
extern "C" {
    static mach_task_self_: u32;
    fn mach_vm_remap(
        target: u32, addr: *mut u64, size: u64, mask: u64, flags: i32, src_task: u32, src_addr: u64, copy: i32,
        cur: *mut i32, max: *mut i32, inherit: u32,
    ) -> i32;
}
#[cfg(target_os = "macos")]
const VM_FLAGS_FIXED: i32 = 0;
#[cfg(target_os = "macos")]
const VM_FLAGS_OVERWRITE: i32 = 0x4000;
#[cfg(target_os = "macos")]
const VM_INHERIT_NONE: u32 = 2;

pub struct GuestMem {
    /// host address of guest 0
    pub g: *mut u8,
    g_len: usize,
    /// the code-flag reservation and its F (flag of guest word a at F + (a >> 2))
    flags_res: *mut u8,
    flags_len: usize,
    pub f: *mut u8,
    /// what is mapped: (guest base, length, host source) for the remapped RAMs
    pub ram_src: Vec<(u32, usize, *mut u8)>,
    pub xip_len: usize,
    /// Linux: the Soc's original buffers (which Ram, data or code flags), to swap back
    #[cfg(target_os = "linux")]
    saved: Vec<(u8, bool, Vec<u8>, usize)>,
}

unsafe impl Send for GuestMem {}

#[cfg(target_os = "macos")]
fn remap(dst: *mut u8, src: *mut u8, len: usize) {
    assert!(dst as usize % PAGE == 0 && src as usize % PAGE == 0, "remap needs page-aligned memory: {dst:p} {src:p}");
    let len = len.div_ceil(PAGE) * PAGE;
    let mut addr = dst as u64;
    let (mut cur, mut max) = (0i32, 0i32);
    let r = unsafe {
        mach_vm_remap(mach_task_self_, &mut addr, len as u64, 0, VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE, mach_task_self_, src as u64, 0, &mut cur, &mut max, VM_INHERIT_NONE)
    };
    assert!(r == 0 && addr == dst as u64, "mach_vm_remap failed: {r}");
}

/// Linux: move `v` into a memfd mapped at a fresh host address (returned, with its length); the
/// original buffer is returned for `release`. The mapping's length is whole pages.
#[cfg(target_os = "linux")]
fn share(v: &mut Vec<u8>) -> (Vec<u8>, i32, usize) {
    let len = v.len();
    let plen = len.div_ceil(PAGE).max(1) * PAGE;
    unsafe {
        let fd = libc::memfd_create(c"fm1-ram".as_ptr(), libc::MFD_CLOEXEC);
        assert!(fd >= 0, "memfd_create");
        assert_eq!(libc::ftruncate(fd, plen as i64), 0);
        let p = mmap(std::ptr::null_mut(), plen, PROT_READ | PROT_WRITE, libc::MAP_SHARED, fd, 0);
        assert!(p != MAP_FAILED, "map a RAM");
        std::ptr::copy_nonoverlapping(v.as_ptr(), p as *mut u8, len);
        let nv = Vec::from_raw_parts(p as *mut u8, len, len);
        (std::mem::replace(v, nv), fd, plen)
    }
}

/// Linux: map `fd`'s first `len` bytes (whole pages) at `at`.
#[cfg(target_os = "linux")]
fn map_at(at: *mut u8, fd: i32, len: usize) {
    if len == 0 {
        return;
    }
    let r = unsafe { mmap(at as *mut c_void, len, PROT_READ | PROT_WRITE, libc::MAP_SHARED | MAP_FIXED, fd, 0) };
    assert_eq!(r as *mut u8, at, "map a RAM into the guest mapping");
}

/// How much of the XIP window the mapping holds: whole pages of the image, or with `xip_flash`
/// whole pages of the window (image, then the chip from XIP_FLASH_OFFSET on, as `Soc::region`
/// reads it: `Xip`, then `XipFlash`).
fn xip_window(soc: &fm1_soc::Soc) -> usize {
    let img = soc.xip.len() / PAGE * PAGE;
    // (FM1_ENG_XIPMAP=0: the image only, as before M2d)
    static PAST: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_ENG_XIPMAP").map_or(true, |v| v != "0"));
    // (built against upstream's Soc, which counts no changes to the window: the image only)
    if !cfg!(feature = "h1core") || !soc.xip_flash || !*PAST {
        return img;
    }
    let chip = fm1_soc::FLASH_SIZE.saturating_sub(fm1_soc::XIP_FLASH_OFFSET) / PAGE * PAGE;
    img.max(chip)
}

/// Window offsets [a, b) into the mapping at `x` (guest XIP_BASE): the image's bytes, past it
/// the chip's (0xff past the chip), as the Soc reads them.
fn fill_xip(x: *mut u8, soc: &fm1_soc::Soc, a: usize, b: usize) {
    let dst = unsafe { std::slice::from_raw_parts_mut(x.add(a), b - a) };
    let n = soc.xip.len().saturating_sub(a).min(b - a);
    if n > 0 {
        dst[..n].copy_from_slice(&soc.xip[a..a + n]);
    }
    for (k, d) in dst[n..].iter_mut().enumerate() {
        *d = soc.flash.mem.get(a + n + k + fm1_soc::XIP_FLASH_OFFSET).copied().unwrap_or(0xff);
    }
}

fn reserve(len: usize, prot: i32) -> *mut u8 {
    let p = unsafe { mmap(std::ptr::null_mut(), len, prot, MAP_PRIVATE | MAP_ANON | libc::MAP_NORESERVE, -1, 0) };
    assert!(p != MAP_FAILED, "reserve");
    p as *mut u8
}

impl GuestMem {
    /// Map the Soc's memories: RAM, SRAM2 and the overlay (one memory with the Soc's), RAM's code
    /// flags (`Ram::code`), the XIP image (a read-only copy).
    pub fn new(soc: &mut fm1_soc::Soc) -> GuestMem {
        assert!(PAGE % crate::sys::page_size() == 0, "host page size");
        let g_len = 1usize << 32;
        let g = reserve(g_len, PROT_NONE);
        let mut ram_src = vec![];
        #[cfg(target_os = "linux")]
        let mut saved = vec![];
        // code flags: words of guest 0x01C0_0000.. (RAM) at F + 0x0070_0000..; SRAM2's and the
        // overlay's (0x007C_0000.., 0x0100_0000..) read as zeros. Reserve F + 0x0070_0000 ..
        // F + 0x0102_0000 readable (zeros), then RAM's flags over the front.
        let lo = (RAM_BASE >> 2) as usize;
        let hi = ((OVL_BASE >> 2) as usize + (512 << 10) / 4).div_ceil(PAGE) * PAGE;
        let flags_len = hi - lo + PAGE;
        let flags_res = reserve(flags_len, PROT_READ);
        let f = unsafe { flags_res.sub(lo) };
        for (k, base) in [(0u8, RAM_BASE), (1, SRAM2_BASE), (2, OVL_BASE)] {
            let r = match k {
                0 => &mut soc.ram,
                1 => &mut soc.sram2,
                _ => &mut soc.ovl,
            };
            let len = r.data.len();
            if len == 0 {
                continue;
            }
            // (only whole pages: a RAM whose length is not a page multiple keeps its tail with the Soc)
            let whole = len / PAGE * PAGE;
            #[cfg(target_os = "macos")]
            {
                if whole > 0 {
                    remap(unsafe { g.add(base as usize) }, r.data.as_mut_ptr(), whole);
                }
                if k == 0 {
                    remap(flags_res, r.code.as_mut_ptr(), whole / 4);
                }
            }
            #[cfg(target_os = "linux")]
            {
                let (old, fd, _) = share(&mut r.data);
                saved.push((k, false, old, fd as usize));
                map_at(unsafe { g.add(base as usize) }, fd, whole);
                unsafe { libc::close(fd) };
                if k == 0 {
                    let (old, fd, _) = share(&mut r.code);
                    saved.push((k, true, old, 0));
                    map_at(flags_res, fd, whole / 4 / PAGE * PAGE);
                    unsafe { libc::close(fd) };
                }
            }
            ram_src.push((base, whole, r.data.as_mut_ptr()));
        }
        // XIP: a copy, read-only, whole pages: the image and, where the Soc's window shows the
        // flash chip past it (`xip_flash`), the chip's bytes up to the window's end
        let whole = xip_window(soc);
        if whole > 0 {
            let at = unsafe { g.add(XIP_BASE as usize) };
            let r = unsafe { mmap(at as *mut c_void, whole, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON | MAP_FIXED, -1, 0) };
            assert_eq!(r as *mut u8, at);
            fill_xip(at, soc, 0, whole);
            assert_eq!(unsafe { mprotect(at as *mut c_void, whole, PROT_READ) }, 0);
        }
        #[cfg(feature = "h1core")]
        {
            soc.xip_dirty = None;
        }
        GuestMem {
            g,
            g_len,
            flags_res,
            flags_len,
            f,
            ram_src,
            xip_len: whole,
            #[cfg(target_os = "linux")]
            saved,
        }
    }

    /// Linux: give the Soc its own buffers back (with the current bytes), before it may be dropped
    /// or used without the engine. macOS: nothing to do. The mapping is gone after.
    #[allow(unused_mut)]
    pub fn release(mut self, soc: &mut fm1_soc::Soc) {
        #[cfg(target_os = "linux")]
        for (k, code, mut old, _) in std::mem::take(&mut self.saved) {
            let r = match k {
                0 => &mut soc.ram,
                1 => &mut soc.sram2,
                _ => &mut soc.ovl,
            };
            let v = if code { &mut r.code } else { &mut r.data };
            old.copy_from_slice(v);
            let shared = std::mem::replace(v, old);
            let (p, n) = (shared.as_ptr() as *mut c_void, shared.len());
            std::mem::forget(shared);
            unsafe { munmap(p, n.div_ceil(PAGE).max(1) * PAGE) };
        }
        let _ = soc;
    }

    /// (M2d) The Soc's window changed (`Soc::xip_gen`, an erase or program, a new SFCENC): its
    /// changed pages again from the Soc. (Core 1, which reads the same mapping on its worker,
    /// sees either the old or the new bytes of a page while this runs.)
    #[cfg(feature = "h1core")]
    pub fn refresh_xip(&mut self, soc: &mut fm1_soc::Soc) {
        let Some((a, b)) = soc.xip_dirty.take() else { return };
        let (a, b) = (a / PAGE * PAGE, b.div_ceil(PAGE) * PAGE);
        let b = b.min(self.xip_len);
        if a >= b {
            return;
        }
        let at = unsafe { self.g.add(XIP_BASE as usize + a) };
        assert_eq!(unsafe { mprotect(at as *mut c_void, b - a, PROT_READ | PROT_WRITE) }, 0);
        fill_xip(unsafe { self.g.add(XIP_BASE as usize) }, soc, a, b);
        assert_eq!(unsafe { mprotect(at as *mut c_void, b - a, PROT_READ) }, 0);
    }

    /// Is the guest range [a, a + n) mapped read/write (a RAM)?
    pub fn is_ram(&self, a: u32, n: u32) -> bool {
        self.ram_src.iter().any(|&(b, l, _)| a >= b && (a as u64 + n as u64) <= b as u64 + l as u64)
    }
}

impl Drop for GuestMem {
    fn drop(&mut self) {
        // (Linux: buffers not given back stay mapped for the Soc that still uses them)
        #[cfg(target_os = "linux")]
        std::mem::forget(std::mem::take(&mut self.saved));
        unsafe {
            munmap(self.g as *mut c_void, self.g_len);
            munmap(self.flags_res as *mut c_void, self.flags_len);
        }
    }
}

/// (M2d) The XIP mapping shows what the Soc reads, past the image too, and again after the
/// firmware's flash changes (`refresh_xip`). Needs a package in FM1_CORPUS that runs from the
/// flash's XIP window (skipped otherwise).
#[cfg(all(test, feature = "h1core"))]
mod tests {
    use super::*;
    use fm1_core::Bus;

    fn window(m: &GuestMem, soc: &mut fm1_soc::Soc, a: u32) -> (u32, u32) {
        let o = (a - XIP_BASE) as usize;
        let mine = unsafe { std::ptr::read_unaligned(m.g.add(XIP_BASE as usize + o) as *const u32) };
        (mine, soc.read32(a))
    }

    #[test]
    fn xip_window_mapped_and_refreshed() {
        let found = crate::harness::corpus().into_iter().find_map(|p| {
            let pkg = std::fs::read(&p).ok()?;
            let mach = crate::harness::machine(&pkg, false, 100).ok()?;
            mach.soc.xip_flash.then_some(mach)
        });
        let Some(mut mach) = found else {
            eprintln!("skipped: no package in FM1_CORPUS runs from the flash's XIP window");
            return;
        };
        let soc = &mut mach.soc;
        assert!(soc.xip_flash);
        let mut m = GuestMem::new(soc);
        let img = soc.xip.len();
        assert!(m.xip_len > img, "the chip past the image is mapped");
        for a in (0..m.xip_len as u32).step_by(4093) {
            let (mine, theirs) = window(&m, soc, XIP_BASE + (a & !3));
            assert_eq!(mine, theirs, "{:#x}", XIP_BASE + a);
        }
        // a sector past the image and one inside it written, as an erase and program would
        let past = (fm1_soc::XIP_FLASH_OFFSET + img).next_multiple_of(4096) + 4096;
        let inside = fm1_soc::XIP_FLASH_OFFSET + 0x10000;
        for at in [past, inside] {
            let data: Vec<u8> = (0..4096).map(|i| (i * 7 + 3) as u8).collect();
            soc.restore_sector(at, &data);
        }
        let probe = |s: usize| XIP_BASE + (s - fm1_soc::XIP_FLASH_OFFSET) as u32 + 64;
        assert!(soc.xip_dirty.is_some());
        m.refresh_xip(soc);
        assert!(soc.xip_dirty.is_none());
        for s in [past, inside] {
            let (mine, theirs) = window(&m, soc, probe(s));
            assert_eq!(mine, theirs, "after the write, {:#x}", probe(s));
        }
        for a in (0..m.xip_len as u32).step_by(4093) {
            let (mine, theirs) = window(&m, soc, XIP_BASE + (a & !3));
            assert_eq!(mine, theirs, "{:#x}", XIP_BASE + a);
        }
        m.release(soc);
    }
}

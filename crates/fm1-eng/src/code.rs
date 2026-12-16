//! The code arena: one mapping, bump-allocated, never freed piecewise (a full arena is emptied as
//! a whole by the engine). W^X: macOS MAP_JIT with per-thread write protection; Linux read+execute
//! pages made writable (mprotect) only while code is written or patched (`sys::write_begin/end`).
//! Code is written and patched only by the engine's thread (the fault handler runs on it too).
use crate::sys;

pub struct Arena {
    pub base: *mut u32,
    /// in instructions
    pub cap: usize,
    pub used: usize,
}

unsafe impl Send for Arena {}

impl Arena {
    pub fn new(bytes: usize) -> Arena {
        let p = sys::code_map(bytes);
        Arena { base: p as *mut u32, cap: bytes / 4, used: 0 }
    }

    /// Room for n more instructions?
    pub fn room(&self, n: usize) -> bool {
        self.used + n <= self.cap
    }

    /// Host address of instruction index i.
    #[inline]
    pub fn at(&self, i: usize) -> *mut u32 {
        unsafe { self.base.add(i) }
    }

    /// Index of a host address inside the arena.
    pub fn index_of(&self, p: *const u32) -> Option<usize> {
        let d = (p as isize - self.base as isize) / 4;
        (d >= 0 && (d as usize) < self.used).then_some(d as usize)
    }

    pub fn contains(&self, pc: usize) -> bool {
        let b = self.base as usize;
        pc >= b && pc < b + self.used * 4
    }

    /// Append code; returns its index.
    pub fn put(&mut self, words: &[u32]) -> usize {
        assert!(self.room(words.len()), "code arena full");
        let at = self.used;
        let p = unsafe { self.base.add(at) } as *mut u8;
        sys::write_begin(p, words.len() * 4);
        unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), self.base.add(at), words.len()) };
        sys::write_end(p, words.len() * 4);
        self.used += words.len();
        at
    }

    /// Rewrite one instruction (link patching; async-signal-safe: no allocation, no lock).
    #[inline]
    pub fn patch(&self, i: usize, word: u32) {
        let p = unsafe { self.base.add(i) } as *mut u8;
        sys::write_begin(p, 4);
        unsafe { std::ptr::write_volatile(self.base.add(i), word) };
        sys::write_end(p, 4);
    }

    pub fn word(&self, i: usize) -> u32 {
        unsafe { *self.base.add(i) }
    }

    /// Forget everything (the engine re-creates its stubs after).
    pub fn reset(&mut self) {
        self.used = 0;
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base as *mut libc::c_void, self.cap * 4) };
    }
}

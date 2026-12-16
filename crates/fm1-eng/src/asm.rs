//! A small AArch64 assembler: the instructions the translator emits, encoded from the Arm ARM
//! (written for this engine, not copied). Registers are numbers 0..31; 31 is xzr/wzr or sp by
//! context, as in the encodings.

pub type R = u32;
pub const ZR: R = 31;
pub const SP: R = 31;

/// Condition codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum C {
    Eq = 0, Ne = 1, Hs = 2, Lo = 3, Mi = 4, Pl = 5, Vs = 6, Vc = 7,
    Hi = 8, Ls = 9, Ge = 10, Lt = 11, Gt = 12, Le = 13, Al = 14,
}

impl C {
    pub fn inv(self) -> C {
        // (Al has no inverse here; never asked)
        unsafe { std::mem::transmute::<u32, C>(self as u32 ^ 1) }
    }
}

/// Encode a logical (bitmask) immediate for a 32-bit (`sf` false) or 64-bit operation:
/// Some((N, immr, imms)).
pub fn bitmask(v: u64, sf: bool) -> Option<(u32, u32, u32)> {
    let v = if sf { v } else { (v & 0xffff_ffff) | (v << 32) };
    if v == 0 || v == u64::MAX {
        return None;
    }
    // the element size: the smallest power of two the value repeats in
    let mut size = 64u32;
    while size > 2 {
        let h = size / 2;
        let mask = (1u64 << h) - 1;
        if (v & mask) != ((v >> h) & mask) {
            break;
        }
        size = h;
    }
    let mask = if size == 64 { u64::MAX } else { (1u64 << size) - 1 };
    let e = v & mask;
    // e must be a rotated run of ones
    let ones = e.count_ones();
    if ones == 0 || ones == size {
        return None;
    }
    // rotate right until the run starts at bit 0: find r so that ror(e, r) = (1<<ones)-1
    let run = (1u64 << ones) - 1;
    let rot = |x: u64, r: u32| -> u64 { if r == 0 { x } else { ((x >> r) | (x << (size - r))) & mask } };
    for r in 0..size {
        if rot(e, r) == run {
            // ror(run, immr) = e  → immr = (size - r) % size
            let immr = (size - r) % size;
            let n = if size == 64 { 1 } else { 0 };
            let imms = ((!(size * 2 - 1)) & 0x3f) | (ones - 1);
            let imms = if size == 64 { ones - 1 } else { imms & 0x3f };
            return Some((n, immr, imms));
        }
    }
    None
}

#[derive(Default)]
pub struct Asm {
    pub code: Vec<u32>,
}

impl Asm {
    pub fn new() -> Self {
        Asm { code: Vec::with_capacity(256) }
    }
    #[inline]
    pub fn pos(&self) -> usize {
        self.code.len()
    }
    #[inline]
    pub fn emit(&mut self, w: u32) {
        self.code.push(w);
    }

    // ---- moves and immediates
    /// mov wd, ws (orr wd, wzr, ws) / 64-bit with `x`.
    pub fn mov(&mut self, x: bool, d: R, s: R) {
        if d != s || x {
            self.emit((x as u32) << 31 | 0x2a00_03e0 | s << 16 | d);
        }
    }
    /// mov xd, sp / mov sp, xs (add #0)
    pub fn mov_sp(&mut self, d: R, s: R) {
        self.emit(0x9100_0000 | s << 5 | d);
    }
    pub fn movz(&mut self, x: bool, d: R, imm16: u32, hw: u32) {
        self.emit((x as u32) << 31 | 0x5280_0000 | hw << 21 | (imm16 & 0xffff) << 5 | d);
    }
    pub fn movk(&mut self, x: bool, d: R, imm16: u32, hw: u32) {
        self.emit((x as u32) << 31 | 0x7280_0000 | hw << 21 | (imm16 & 0xffff) << 5 | d);
    }
    pub fn movn(&mut self, x: bool, d: R, imm16: u32, hw: u32) {
        self.emit((x as u32) << 31 | 0x1280_0000 | hw << 21 | (imm16 & 0xffff) << 5 | d);
    }
    /// w d = v (1 or 2 instructions, or one orr with a bitmask immediate)
    pub fn movw(&mut self, d: R, v: u32) {
        if v & 0xffff_0000 == 0 {
            self.movz(false, d, v, 0);
        } else if v & 0xffff == 0 {
            self.movz(false, d, v >> 16, 1);
        } else if !v & 0xffff_0000 == 0 {
            self.movn(false, d, !v, 0);
        } else if !v & 0xffff == 0 {
            self.movn(false, d, !v >> 16, 1);
        } else if let Some((n, r, s)) = bitmask(v as u64, false) {
            self.logic_imm_enc(false, 1, d, ZR, n, r, s);
        } else {
            self.movz(false, d, v & 0xffff, 0);
            self.movk(false, d, v >> 16, 1);
        }
    }
    /// x d = v (64-bit)
    pub fn movx(&mut self, d: R, v: u64) {
        let mut first = true;
        for hw in 0..4 {
            let part = ((v >> (16 * hw)) & 0xffff) as u32;
            if part != 0 || (hw == 3 && first) {
                if first {
                    self.movz(true, d, part, hw);
                    first = false;
                } else {
                    self.movk(true, d, part, hw);
                }
            }
        }
        if first {
            self.movz(true, d, 0, 0);
        }
    }

    // ---- arithmetic
    /// add/sub (immediate): op 0 add, 1 sub; s: set flags. imm 0..4095, optionally << 12.
    pub fn addsub_imm(&mut self, x: bool, sub: bool, s: bool, d: R, n: R, imm: u32, lsl12: bool) {
        debug_assert!(imm < 4096);
        self.emit((x as u32) << 31 | (sub as u32) << 30 | (s as u32) << 29 | 0x1100_0000 | (lsl12 as u32) << 22 | imm << 10 | n << 5 | d);
    }
    /// add/sub (shifted register): shift 0 lsl 1 lsr 2 asr
    pub fn addsub_reg(&mut self, x: bool, sub: bool, s: bool, d: R, n: R, m: R, shift: u32, amt: u32) {
        self.emit((x as u32) << 31 | (sub as u32) << 30 | (s as u32) << 29 | 0x0b00_0000 | shift << 22 | m << 16 | amt << 10 | n << 5 | d);
    }
    /// add/sub (extended register): option 2 = uxtw, 6 = sxtw, 3 = uxtx; amt 0..4
    pub fn addsub_ext(&mut self, x: bool, sub: bool, s: bool, d: R, n: R, m: R, option: u32, amt: u32) {
        self.emit((x as u32) << 31 | (sub as u32) << 30 | (s as u32) << 29 | 0x0b20_0000 | m << 16 | option << 13 | amt << 10 | n << 5 | d);
    }
    /// add x d, x n, x m
    pub fn add64(&mut self, d: R, n: R, m: R) {
        self.addsub_reg(true, false, false, d, n, m, 0, 0);
    }
    pub fn add(&mut self, d: R, n: R, m: R) {
        self.addsub_reg(false, false, false, d, n, m, 0, 0);
    }
    pub fn sub(&mut self, d: R, n: R, m: R) {
        self.addsub_reg(false, true, false, d, n, m, 0, 0);
    }
    /// w d = w n + v (any 32-bit v; may use `tmp`)
    pub fn add_imm32(&mut self, d: R, n: R, v: u32, tmp: R) {
        let neg = v.wrapping_neg();
        if v < 4096 {
            if v == 0 { self.mov(false, d, n) } else { self.addsub_imm(false, false, false, d, n, v, false) }
        } else if neg < 4096 {
            self.addsub_imm(false, true, false, d, n, neg, false);
        } else if v & 0xfff == 0 && v < (1 << 24) {
            self.addsub_imm(false, false, false, d, n, v >> 12, true);
        } else if neg & 0xfff == 0 && neg < (1 << 24) {
            self.addsub_imm(false, true, false, d, n, neg >> 12, true);
        } else if v < (1 << 24) {
            self.addsub_imm(false, false, false, d, n, v >> 12, true);
            self.addsub_imm(false, false, false, d, d, v & 0xfff, false);
        } else if neg < (1 << 24) {
            self.addsub_imm(false, true, false, d, n, neg >> 12, true);
            self.addsub_imm(false, true, false, d, d, neg & 0xfff, false);
        } else {
            self.movw(tmp, v);
            self.add(d, n, tmp);
        }
    }
    /// cmp w n, #v (any v; may use tmp)
    pub fn cmp_imm32(&mut self, n: R, v: u32, tmp: R) {
        let neg = v.wrapping_neg();
        if v < 4096 {
            self.addsub_imm(false, true, true, ZR, n, v, false);
        } else if neg < 4096 {
            self.addsub_imm(false, false, true, ZR, n, neg, false);
        } else if v & 0xfff == 0 && v < (1 << 24) {
            self.addsub_imm(false, true, true, ZR, n, v >> 12, true);
        } else {
            self.movw(tmp, v);
            self.addsub_reg(false, true, true, ZR, n, tmp, 0, 0);
        }
    }
    pub fn cmp(&mut self, n: R, m: R) {
        self.addsub_reg(false, true, true, ZR, n, m, 0, 0);
    }

    // ---- logic
    /// opc: 0 and, 1 orr, 2 eor, 3 ands
    fn logic_imm_enc(&mut self, x: bool, opc: u32, d: R, n: R, nn: u32, immr: u32, imms: u32) {
        self.emit((x as u32) << 31 | opc << 29 | 0x1200_0000 | nn << 22 | immr << 16 | imms << 10 | n << 5 | d);
    }
    /// Logical immediate when encodable.
    pub fn logic_imm(&mut self, x: bool, opc: u32, d: R, n: R, v: u64) -> bool {
        match bitmask(v, x) {
            Some((nn, r, s)) => {
                self.logic_imm_enc(x, opc, d, n, nn, r, s);
                true
            }
            None => false,
        }
    }
    /// Logical (shifted register): opc 0 and 1 orr 2 eor 3 ands; neg: bic/orn/eon/bics.
    pub fn logic_reg(&mut self, x: bool, opc: u32, neg: bool, d: R, n: R, m: R, shift: u32, amt: u32) {
        self.emit((x as u32) << 31 | opc << 29 | 0x0a00_0000 | shift << 22 | (neg as u32) << 21 | m << 16 | amt << 10 | n << 5 | d);
    }
    pub fn tst(&mut self, n: R, m: R) {
        self.logic_reg(false, 3, false, ZR, n, m, 0, 0);
    }
    pub fn mvn(&mut self, d: R, m: R) {
        self.logic_reg(false, 1, true, d, ZR, m, 0, 0);
    }

    // ---- shifts and bit fields
    /// ubfm / sbfm / bfm (opc 2 / 0 / 1)
    pub fn bfm(&mut self, x: bool, opc: u32, d: R, n: R, immr: u32, imms: u32) {
        let nn = x as u32;
        self.emit((x as u32) << 31 | opc << 29 | 0x1300_0000 | nn << 22 | immr << 16 | imms << 10 | n << 5 | d);
    }
    pub fn lsl_imm(&mut self, d: R, n: R, sh: u32) {
        let sh = sh & 31;
        self.bfm(false, 2, d, n, (32 - sh) & 31, 31 - sh);
    }
    pub fn lsr_imm(&mut self, d: R, n: R, sh: u32) {
        self.bfm(false, 2, d, n, sh & 31, 31);
    }
    pub fn asr_imm(&mut self, d: R, n: R, sh: u32) {
        self.bfm(false, 0, d, n, sh & 31, 31);
    }
    pub fn lsr_imm64(&mut self, d: R, n: R, sh: u32) {
        self.bfm(true, 2, d, n, sh & 63, 63);
    }
    /// ubfx / sbfx w d, w n, #lsb, #width (width >= 1, lsb + width <= 32)
    pub fn bfx(&mut self, signed: bool, d: R, n: R, lsb: u32, width: u32) {
        self.bfm(false, if signed { 0 } else { 2 }, d, n, lsb, lsb + width - 1);
    }
    /// bfi w d, w n, #lsb, #width
    pub fn bfi(&mut self, d: R, n: R, lsb: u32, width: u32) {
        self.bfm(false, 1, d, n, (32 - lsb) & 31, width - 1);
    }
    /// lslv/lsrv/asrv/rorv: op2 0 1 2 3
    pub fn shiftv(&mut self, x: bool, op2: u32, d: R, n: R, m: R) {
        self.emit((x as u32) << 31 | 0x1ac0_2000 | m << 16 | op2 << 10 | n << 5 | d);
    }
    pub fn madd(&mut self, x: bool, d: R, n: R, m: R, a: R) {
        self.emit((x as u32) << 31 | 0x1b00_0000 | m << 16 | a << 10 | n << 5 | d);
    }
    pub fn msub(&mut self, x: bool, d: R, n: R, m: R, a: R) {
        self.emit((x as u32) << 31 | 0x1b00_8000 | m << 16 | a << 10 | n << 5 | d);
    }
    pub fn mul(&mut self, d: R, n: R, m: R) {
        self.madd(false, d, n, m, ZR);
    }
    pub fn udiv(&mut self, d: R, n: R, m: R) {
        self.emit(0x1ac0_0800 | m << 16 | n << 5 | d);
    }
    /// udiv x d, x n, x m
    pub fn udiv_x(&mut self, d: R, n: R, m: R) {
        self.emit(0x9ac0_0800 | m << 16 | n << 5 | d);
    }
    pub fn sdiv(&mut self, d: R, n: R, m: R) {
        self.emit(0x1ac0_0c00 | m << 16 | n << 5 | d);
    }
    /// rev (32-bit byte reverse)
    pub fn rev(&mut self, d: R, n: R) {
        self.emit(0x5ac0_0800 | n << 5 | d);
    }
    pub fn clz(&mut self, d: R, n: R) {
        self.emit(0x5ac0_1000 | n << 5 | d);
    }
    /// csel/csinc/csinv/csneg: (op, o2) = (0,0) csel, (0,1) csinc, (1,0) csinv, (1,1) csneg
    pub fn csel_k(&mut self, x: bool, op: u32, o2: u32, d: R, n: R, m: R, c: C) {
        self.emit((x as u32) << 31 | op << 30 | 0x1a80_0000 | m << 16 | (c as u32) << 12 | o2 << 10 | n << 5 | d);
    }
    pub fn csel(&mut self, d: R, n: R, m: R, c: C) {
        self.csel_k(false, 0, 0, d, n, m, c);
    }
    /// cset w d, c
    pub fn cset(&mut self, d: R, c: C) {
        self.csel_k(false, 0, 1, d, ZR, ZR, c.inv());
    }

    // ---- loads and stores
    /// size 0 b 1 h 2 w 3 x; opc 0 store, 1 load (zero-ext), 2 load signed to x, 3 load signed to w
    /// Unsigned scaled offset form.
    pub fn ldst_uimm(&mut self, size: u32, opc: u32, t: R, n: R, off: u32) -> bool {
        let scale = 1u32 << size;
        if off % scale != 0 || off / scale >= 4096 {
            return false;
        }
        self.emit(size << 30 | 0x3900_0000 | opc << 22 | (off / scale) << 10 | n << 5 | t);
        true
    }
    /// Register offset form: [n, w m, uxtw] (option 2) or [n, x m] (option 3), no scaling.
    pub fn ldst_reg(&mut self, size: u32, opc: u32, t: R, n: R, m: R, option: u32) {
        self.emit(size << 30 | 0x3820_0800 | opc << 22 | m << 16 | option << 13 | n << 5 | t);
    }
    /// Unscaled immediate (ldur/stur), -256..255
    pub fn ldst_unscaled(&mut self, size: u32, opc: u32, t: R, n: R, off: i32) {
        self.emit(size << 30 | 0x3800_0000 | opc << 22 | ((off as u32) & 0x1ff) << 12 | n << 5 | t);
    }
    /// pre (wb 3) / post (wb 1) indexed, -256..255
    pub fn ldst_idx(&mut self, size: u32, opc: u32, t: R, n: R, off: i32, pre: bool) {
        self.emit(size << 30 | 0x3800_0000 | opc << 22 | ((off as u32) & 0x1ff) << 12 | if pre { 3 } else { 1 } << 10 | n << 5 | t);
    }
    /// ldp/stp: x 64-bit; load; mode 2 offset, 3 pre, 1 post; off in bytes (scaled by 4 or 8)
    pub fn ldstp(&mut self, x: bool, load: bool, mode: u32, t1: R, t2: R, n: R, off: i32) {
        let sc = if x { 8 } else { 4 };
        debug_assert!(off % sc == 0 && off / sc >= -64 && off / sc < 64);
        let imm7 = ((off / sc) as u32) & 0x7f;
        let opc = if x { 2 } else { 0 };
        self.emit(opc << 30 | 0x2800_0000 | mode << 23 | (load as u32) << 22 | imm7 << 15 | t2 << 10 | n << 5 | t1);
    }
    pub fn ldr_x(&mut self, t: R, n: R, off: u32) {
        assert!(self.ldst_uimm(3, 1, t, n, off));
    }
    pub fn str_x(&mut self, t: R, n: R, off: u32) {
        assert!(self.ldst_uimm(3, 0, t, n, off));
    }
    pub fn ldr_w(&mut self, t: R, n: R, off: u32) {
        assert!(self.ldst_uimm(2, 1, t, n, off));
    }
    pub fn str_w(&mut self, t: R, n: R, off: u32) {
        assert!(self.ldst_uimm(2, 0, t, n, off));
    }

    // ---- branches
    pub fn b(&mut self, off_insns: i32) {
        self.emit(0x1400_0000 | (off_insns as u32 & 0x03ff_ffff));
    }
    pub fn bl(&mut self, off_insns: i32) {
        self.emit(0x9400_0000 | (off_insns as u32 & 0x03ff_ffff));
    }
    pub fn bcond(&mut self, c: C, off_insns: i32) {
        self.emit(0x5400_0000 | (off_insns as u32 & 0x7ffff) << 5 | c as u32);
    }
    pub fn cbz(&mut self, x: bool, nz: bool, t: R, off_insns: i32) {
        self.emit((x as u32) << 31 | 0x3400_0000 | (nz as u32) << 24 | (off_insns as u32 & 0x7ffff) << 5 | t);
    }
    pub fn tbz(&mut self, nz: bool, t: R, bit: u32, off_insns: i32) {
        self.emit((bit >> 5) << 31 | 0x3600_0000 | (nz as u32) << 24 | (bit & 31) << 19 | (off_insns as u32 & 0x3fff) << 5 | t);
    }
    pub fn br(&mut self, n: R) {
        self.emit(0xd61f_0000 | n << 5);
    }
    pub fn blr(&mut self, n: R) {
        self.emit(0xd63f_0000 | n << 5);
    }
    pub fn ret(&mut self) {
        self.emit(0xd65f_03c0);
    }
    pub fn adr(&mut self, d: R, off_bytes: i32) {
        let v = off_bytes as u32;
        self.emit(0x1000_0000 | (v & 3) << 29 | ((v >> 2) & 0x7ffff) << 5 | d);
    }
    /// mrs x t, nzcv
    pub fn mrs_nzcv(&mut self, t: R) {
        self.emit(0xd53b_4200 | t);
    }
    pub fn nop(&mut self) {
        self.emit(0xd503_201f);
    }
    pub fn brk(&mut self, imm: u32) {
        self.emit(0xd420_0000 | (imm & 0xffff) << 5);
    }

    // ---- single-precision floating point (s registers)
    /// fmov s d, w n
    pub fn fmov_sw(&mut self, d: R, n: R) {
        self.emit(0x1e27_0000 | n << 5 | d);
    }
    /// fmov w d, s n
    pub fn fmov_ws(&mut self, d: R, n: R) {
        self.emit(0x1e26_0000 | n << 5 | d);
    }
    /// fadd / fsub / fmul / fdiv: op 0..3
    pub fn farith(&mut self, op: u32, d: R, n: R, m: R) {
        let o = [0x2800, 0x3800, 0x0800, 0x1800][op as usize];
        self.emit(0x1e20_0000 | o | m << 16 | n << 5 | d);
    }
    pub fn fcmp(&mut self, n: R, m: R) {
        self.emit(0x1e20_2000 | m << 16 | n << 5);
    }
    /// scvtf / ucvtf s d, w n
    pub fn cvtf(&mut self, unsigned: bool, d: R, n: R) {
        self.emit(0x1e22_0000 | (unsigned as u32) << 16 | n << 5 | d);
    }
    /// fcvt{n,z,p,m}{s,u} w d, s n by rounding k (0 nearest even, 1 trunc, 2 ceil, 3 floor)
    pub fn fcvt(&mut self, k: u32, unsigned: bool, d: R, n: R) {
        let rm = [0x0000_0000, 0x0018_0000, 0x0008_0000, 0x0010_0000][(k & 3) as usize];
        self.emit(0x1e20_0000 | rm | (unsigned as u32) << 16 | n << 5 | d);
    }
    /// frint{n,z,p,m} s d, s n by rounding k
    pub fn frint(&mut self, k: u32, d: R, n: R) {
        let o = [0x0004_4000, 0x0005_c000, 0x0004_c000, 0x0005_4000][(k & 3) as usize];
        self.emit(0x1e20_0000 | o | n << 5 | d);
    }
    /// rev16 w d, w n
    pub fn rev16(&mut self, d: R, n: R) {
        self.emit(0x5ac0_0400 | n << 5 | d);
    }

    // ---- patching helpers (on encoded words)
    /// Set the branch offset of an emitted b/bl/b.cond/cbz/tbz at `at` to reach `to` (both in
    /// instruction indices of the same buffer, or absolute instruction addresses / 4).
    pub fn patch_branch(word: u32, from: i64, to: i64) -> Option<u32> {
        let d = to - from;
        if word & 0x7c00_0000 == 0x1400_0000 {
            // b / bl: imm26
            if d < -(1 << 25) || d >= (1 << 25) { return None; }
            Some((word & 0xfc00_0000) | (d as u32 & 0x03ff_ffff))
        } else if word & 0xff00_0010 == 0x5400_0000 || word & 0x7e00_0000 == 0x3400_0000 {
            // b.cond / cbz / cbnz: imm19
            if d < -(1 << 18) || d >= (1 << 18) { return None; }
            Some((word & !(0x7ffff << 5)) | (d as u32 & 0x7ffff) << 5)
        } else if word & 0x7e00_0000 == 0x3600_0000 {
            // tbz / tbnz: imm14
            if d < -(1 << 13) || d >= (1 << 13) { return None; }
            Some((word & !(0x3fff << 5)) | (d as u32 & 0x3fff) << 5)
        } else {
            None
        }
    }
    /// Patch a branch inside this buffer.
    pub fn fix(&mut self, at: usize, to: usize) {
        self.code[at] = Self::patch_branch(self.code[at], at as i64, to as i64).expect("branch in range");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bitmask_known() {
        // and w0, w0, #0xff  → N=0 immr=0 imms=7
        assert_eq!(bitmask(0xff, false), Some((0, 0, 7)));
        // #0x1 64-bit → N=1 immr=0 imms=0
        assert_eq!(bitmask(1, true), Some((1, 0, 0)));
        // 0x1_0000_0000 64-bit: one bit at 32: N=1, immr=32, imms=0
        assert_eq!(bitmask(1 << 32, true), Some((1, 32, 0)));
        // 0xfffffffe 32-bit: 31 ones rotated: N=0 immr=31 imms=30
        assert_eq!(bitmask(0xffff_fffe, false), Some((0, 31, 30)));
        assert_eq!(bitmask(0x5555_5555, false), Some((0, 0, 0b111100)));
        assert_eq!(bitmask(0, false), None);
        assert_eq!(bitmask(0x1234, false), None);
    }
}

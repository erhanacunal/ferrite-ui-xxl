//! An A32 assembler: the encodings the compiler uses (ARMv7-A with VFP, the A9's and the
//! A15's; `sdiv` only on the A15), labels and the branches to them. Constants by `movw` /
//! `movt`: no literal pool. It writes words; `finish` gives the bytes, little-endian.

// an encoding is its fields shifted into place and or-ed: read as the manual writes it
#![allow(clippy::precedence)]

use alloc::vec::Vec;

/// A core register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reg(pub u8);

pub const R0: Reg = Reg(0);
pub const R1: Reg = Reg(1);
pub const R2: Reg = Reg(2);
pub const R3: Reg = Reg(3);
pub const R4: Reg = Reg(4);
pub const R5: Reg = Reg(5);
pub const R6: Reg = Reg(6);
pub const R7: Reg = Reg(7);
pub const R8: Reg = Reg(8);
pub const R9: Reg = Reg(9);
pub const R10: Reg = Reg(10);
pub const R11: Reg = Reg(11);
pub const R12: Reg = Reg(12);
pub const SP: Reg = Reg(13);
pub const LR: Reg = Reg(14);
pub const PC: Reg = Reg(15);

/// A single-precision VFP register, s0-s31.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SReg(pub u8);

pub const S0: SReg = SReg(0);
pub const S1: SReg = SReg(1);
pub const S2: SReg = SReg(2);

/// A condition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Cond {
    Eq = 0,
    Ne = 1,
    /// unsigned >=
    Hs = 2,
    /// unsigned <
    Lo = 3,
    Mi = 4,
    Pl = 5,
    Vs = 6,
    Vc = 7,
    /// unsigned >
    Hi = 8,
    /// unsigned <=
    Ls = 9,
    Ge = 10,
    Lt = 11,
    Gt = 12,
    Le = 13,
    Al = 14,
}

impl Cond {
    /// The condition that holds when this one doesn't.
    pub fn negate(self) -> Cond {
        assert!(self != Cond::Al);
        // the pairs differ in the low bit
        unsafe { core::mem::transmute::<u8, Cond>(self as u8 ^ 1) }
    }
}

/// A shift of a register operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Shift {
    Lsl = 0,
    Lsr = 1,
    Asr = 2,
    Ror = 3,
}

/// A data-processing instruction's second operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op2 {
    /// an immediate: must be encodable (`Op2::imm`)
    Imm(u32),
    Reg(Reg),
    /// a register shifted by an immediate (0-31; `Lsr` / `Asr` 1-32)
    Shifted(Reg, Shift, u8),
    /// a register shifted by a register's low byte
    ShiftedBy(Reg, Shift, Reg),
}

impl Op2 {
    /// `value` as an A32 modified immediate (8 bits rotated right by an even amount), if it
    /// is one: the 12 bits.
    pub fn imm(value: u32) -> Option<u32> {
        (0..16u32).find_map(|rot| {
            let v = value.rotate_left(rot * 2);
            (v <= 0xFF).then_some(rot << 8 | v)
        })
    }

    fn bits(self) -> u32 {
        match self {
            Op2::Imm(v) => 1 << 25 | Op2::imm(v).expect("an immediate A32 can't encode"),
            Op2::Reg(m) => m.0 as u32,
            Op2::Shifted(m, s, n) => {
                let n = match (s, n) {
                    (Shift::Lsr | Shift::Asr, 32) => 0,
                    (Shift::Lsl, 0..=31) | (_, 1..=31) => n,
                    _ => panic!("shift {s:?} by {n}"),
                };
                (n as u32) << 7 | (s as u32) << 5 | m.0 as u32
            }
            Op2::ShiftedBy(m, s, r) => (r.0 as u32) << 8 | (s as u32) << 5 | 1 << 4 | m.0 as u32,
        }
    }
}

impl From<Reg> for Op2 {
    fn from(r: Reg) -> Op2 {
        Op2::Reg(r)
    }
}

/// A place in the code, bound once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label(u32);

const AND: u32 = 0x0;
const EOR: u32 = 0x1;
const SUB: u32 = 0x2;
const RSB: u32 = 0x3;
const ADD: u32 = 0x4;
const TST: u32 = 0x8;
const CMP: u32 = 0xA;
const CMN: u32 = 0xB;
const ORR: u32 = 0xC;
const MOV: u32 = 0xD;
const BIC: u32 = 0xE;
const MVN: u32 = 0xF;

#[derive(Default)]
pub struct Asm {
    words: Vec<u32>,
    /// each label's word, once bound
    labels: Vec<Option<u32>>,
    /// branches to labels: the branch's word, its label
    fixups: Vec<(u32, Label)>,
}

/// What `finish` refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// a label branched to and never bound
    Unbound,
    /// a branch farther than ±32 MiB
    Far,
}

impl Asm {
    pub fn new() -> Asm {
        Asm::default()
    }

    /// Where the next instruction goes, in bytes.
    pub fn here(&self) -> u32 {
        self.words.len() as u32 * 4
    }

    pub fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() as u32 - 1)
    }

    /// `label` is here.
    pub fn bind(&mut self, label: Label) {
        let slot = &mut self.labels[label.0 as usize];
        assert!(slot.is_none(), "a label bound twice");
        *slot = Some(self.words.len() as u32);
    }

    /// A bound label's place, in bytes.
    pub fn offset(&self, label: Label) -> Option<u32> {
        self.labels[label.0 as usize].map(|w| w * 4)
    }

    pub fn word(&mut self, w: u32) {
        self.words.push(w);
    }

    /// The code, its branches resolved.
    pub fn finish(mut self) -> Result<Vec<u8>, Error> {
        for &(at, label) in &self.fixups {
            let to = self.labels[label.0 as usize].ok_or(Error::Unbound)?;
            // relative to the branch + 8 bytes, in words
            let delta = to as i64 - at as i64 - 2;
            if !(-(1 << 23)..1 << 23).contains(&delta) {
                return Err(Error::Far);
            }
            let w = &mut self.words[at as usize];
            *w = *w & 0xFF00_0000 | (delta as u32 & 0x00FF_FFFF);
        }
        Ok(self.words.iter().flat_map(|w| w.to_le_bytes()).collect())
    }

    // data processing

    fn dp(&mut self, c: Cond, op: u32, s: bool, rn: Reg, rd: Reg, op2: Op2) {
        self.word(
            (c as u32) << 28
                | op << 21
                | (s as u32) << 20
                | (rn.0 as u32) << 16
                | (rd.0 as u32) << 12
                | op2.bits(),
        );
    }

    pub fn add(&mut self, rd: Reg, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, ADD, false, rn, rd, op2.into());
    }

    pub fn adds(&mut self, rd: Reg, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, ADD, true, rn, rd, op2.into());
    }

    pub fn sub(&mut self, rd: Reg, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, SUB, false, rn, rd, op2.into());
    }

    pub fn subs(&mut self, rd: Reg, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, SUB, true, rn, rd, op2.into());
    }

    /// `rd = op2 - rn`
    pub fn rsb(&mut self, rd: Reg, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, RSB, false, rn, rd, op2.into());
    }

    pub fn and(&mut self, rd: Reg, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, AND, false, rn, rd, op2.into());
    }

    pub fn orr(&mut self, rd: Reg, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, ORR, false, rn, rd, op2.into());
    }

    pub fn eor(&mut self, rd: Reg, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, EOR, false, rn, rd, op2.into());
    }

    pub fn bic(&mut self, rd: Reg, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, BIC, false, rn, rd, op2.into());
    }

    pub fn mov(&mut self, rd: Reg, op2: impl Into<Op2>) {
        self.mov_if(Cond::Al, rd, op2);
    }

    /// `mov`, the flags set (by the value: Z when 0)
    pub fn movs(&mut self, rd: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, MOV, true, R0, rd, op2.into());
    }

    pub fn mov_if(&mut self, c: Cond, rd: Reg, op2: impl Into<Op2>) {
        self.dp(c, MOV, false, R0, rd, op2.into());
    }

    pub fn mvn(&mut self, rd: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, MVN, false, R0, rd, op2.into());
    }

    pub fn cmp(&mut self, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, CMP, true, rn, R0, op2.into());
    }

    pub fn cmn(&mut self, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, CMN, true, rn, R0, op2.into());
    }

    pub fn tst(&mut self, rn: Reg, op2: impl Into<Op2>) {
        self.dp(Cond::Al, TST, true, rn, R0, op2.into());
    }

    /// `rd = value`, in one instruction or two (`movw`, `movt`).
    pub fn mov32(&mut self, rd: Reg, value: u32) {
        if Op2::imm(value).is_some() {
            self.mov(rd, Op2::Imm(value));
        } else if Op2::imm(!value).is_some() {
            self.mvn(rd, Op2::Imm(!value));
        } else {
            self.movw(rd, value as u16);
            if value >> 16 != 0 {
                self.movt(rd, (value >> 16) as u16);
            }
        }
    }

    pub fn movw(&mut self, rd: Reg, v: u16) {
        let v = v as u32;
        self.word(0xE300_0000 | (v >> 12) << 16 | (rd.0 as u32) << 12 | v & 0xFFF);
    }

    pub fn movt(&mut self, rd: Reg, v: u16) {
        let v = v as u32;
        self.word(0xE340_0000 | (v >> 12) << 16 | (rd.0 as u32) << 12 | v & 0xFFF);
    }

    // multiply, divide

    pub fn mul(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.word(0xE000_0090 | (rd.0 as u32) << 16 | (rm.0 as u32) << 8 | rn.0 as u32);
    }

    /// `rd = ra - rn * rm`
    pub fn mls(&mut self, rd: Reg, rn: Reg, rm: Reg, ra: Reg) {
        self.word(
            0xE060_0090
                | (rd.0 as u32) << 16
                | (ra.0 as u32) << 12
                | (rm.0 as u32) << 8
                | rn.0 as u32,
        );
    }

    /// `rd = rn / rm` (the A15's; by 0: 0)
    pub fn sdiv(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.word(0xE710_F010 | (rd.0 as u32) << 16 | (rm.0 as u32) << 8 | rn.0 as u32);
    }

    // loads and stores

    fn mem(&mut self, load: bool, byte: bool, rt: Reg, rn: Reg, off: i32) {
        assert!(off.unsigned_abs() < 4096, "an offset of {off}");
        let up = (off >= 0) as u32;
        self.word(
            0xE500_0000
                | up << 23
                | (byte as u32) << 22
                | (load as u32) << 20
                | (rn.0 as u32) << 16
                | (rt.0 as u32) << 12
                | off.unsigned_abs(),
        );
    }

    /// `rt = [rn + off]`
    pub fn ldr(&mut self, rt: Reg, rn: Reg, off: i32) {
        self.mem(true, false, rt, rn, off);
    }

    pub fn str(&mut self, rt: Reg, rn: Reg, off: i32) {
        self.mem(false, false, rt, rn, off);
    }

    pub fn ldrb(&mut self, rt: Reg, rn: Reg, off: i32) {
        self.mem(true, true, rt, rn, off);
    }

    pub fn strb(&mut self, rt: Reg, rn: Reg, off: i32) {
        self.mem(false, true, rt, rn, off);
    }

    fn mem_reg(&mut self, load: bool, byte: bool, rt: Reg, rn: Reg, rm: Reg, lsl: u8) {
        assert!(lsl < 32);
        self.word(
            0xE780_0000
                | (byte as u32) << 22
                | (load as u32) << 20
                | (rn.0 as u32) << 16
                | (rt.0 as u32) << 12
                | (lsl as u32) << 7
                | rm.0 as u32,
        );
    }

    /// `rt = [rn + (rm << lsl)]`
    pub fn ldr_idx(&mut self, rt: Reg, rn: Reg, rm: Reg, lsl: u8) {
        self.mem_reg(true, false, rt, rn, rm, lsl);
    }

    pub fn str_idx(&mut self, rt: Reg, rn: Reg, rm: Reg, lsl: u8) {
        self.mem_reg(false, false, rt, rn, rm, lsl);
    }

    pub fn ldrb_idx(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.mem_reg(true, true, rt, rn, rm, 0);
    }

    pub fn strb_idx(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        self.mem_reg(false, true, rt, rn, rm, 0);
    }

    /// The halfword and signed loads: `op` the bits 7-4, `load` bit 20.
    fn mem_half(&mut self, load: bool, op: u32, rt: Reg, rn: Reg, off: i32) {
        assert!(off.unsigned_abs() < 256, "an offset of {off}");
        let up = (off >= 0) as u32;
        let a = off.unsigned_abs();
        self.word(
            0xE140_0000
                | up << 23
                | (load as u32) << 20
                | (rn.0 as u32) << 16
                | (rt.0 as u32) << 12
                | (a >> 4) << 8
                | op << 4
                | a & 0xF,
        );
    }

    pub fn ldrh(&mut self, rt: Reg, rn: Reg, off: i32) {
        self.mem_half(true, 0xB, rt, rn, off);
    }

    pub fn strh(&mut self, rt: Reg, rn: Reg, off: i32) {
        self.mem_half(false, 0xB, rt, rn, off);
    }

    pub fn ldrsb(&mut self, rt: Reg, rn: Reg, off: i32) {
        self.mem_half(true, 0xD, rt, rn, off);
    }

    pub fn ldrsh(&mut self, rt: Reg, rn: Reg, off: i32) {
        self.mem_half(true, 0xF, rt, rn, off);
    }

    /// `stmdb sp!, {regs}`
    pub fn push(&mut self, regs: &[Reg]) {
        self.word(0xE92D_0000 | list(regs));
    }

    /// `stmia rn, {regs}` (`rn` not written back): ascending registers to ascending words
    pub fn stm(&mut self, rn: Reg, regs: &[Reg]) {
        self.word(0xE880_0000 | (rn.0 as u32) << 16 | list(regs));
    }

    /// `ldmia sp!, {regs}`
    pub fn pop(&mut self, regs: &[Reg]) {
        self.word(0xE8BD_0000 | list(regs));
    }

    // branches

    pub fn b(&mut self, to: Label) {
        self.b_if(Cond::Al, to);
    }

    pub fn b_if(&mut self, c: Cond, to: Label) {
        self.fixups.push((self.words.len() as u32, to));
        self.word((c as u32) << 28 | 0x0A00_0000);
    }

    pub fn bl(&mut self, to: Label) {
        self.fixups.push((self.words.len() as u32, to));
        self.word(0xEB00_0000);
    }

    pub fn bx(&mut self, rm: Reg) {
        self.word(0xE12F_FF10 | rm.0 as u32);
    }

    pub fn blx(&mut self, rm: Reg) {
        self.word(0xE12F_FF30 | rm.0 as u32);
    }

    // VFP, single precision

    fn vfp3(&mut self, base: u32, d: SReg, n: SReg, m: SReg) {
        self.word(base | vd(d) | vn(n) | vm(m));
    }

    pub fn vadd(&mut self, d: SReg, n: SReg, m: SReg) {
        self.vfp3(0xEE30_0A00, d, n, m);
    }

    pub fn vsub(&mut self, d: SReg, n: SReg, m: SReg) {
        self.vfp3(0xEE30_0A40, d, n, m);
    }

    pub fn vmul(&mut self, d: SReg, n: SReg, m: SReg) {
        self.vfp3(0xEE20_0A00, d, n, m);
    }

    pub fn vdiv(&mut self, d: SReg, n: SReg, m: SReg) {
        self.vfp3(0xEE80_0A00, d, n, m);
    }

    pub fn vneg(&mut self, d: SReg, m: SReg) {
        self.word(0xEEB1_0A40 | vd(d) | vm(m));
    }

    /// Compares, the flags in FPSCR: `vmrs` takes them.
    pub fn vcmp(&mut self, d: SReg, m: SReg) {
        self.word(0xEEB4_0A40 | vd(d) | vm(m));
    }

    /// `vmrs APSR_nzcv, fpscr`
    pub fn vmrs(&mut self) {
        self.word(0xEEF1_FA10);
    }

    /// `d = m as i32`, toward zero, saturating, NaN 0 (Rust's `as`)
    pub fn vcvt_s32_f32(&mut self, d: SReg, m: SReg) {
        self.word(0xEEBD_0AC0 | vd(d) | vm(m));
    }

    /// `d = m as f32` (m an i32)
    pub fn vcvt_f32_s32(&mut self, d: SReg, m: SReg) {
        self.word(0xEEB8_0AC0 | vd(d) | vm(m));
    }

    /// `s = rt`
    pub fn vmov_to(&mut self, s: SReg, rt: Reg) {
        self.word(0xEE00_0A10 | vn(s) | (rt.0 as u32) << 12);
    }

    /// `rt = s`
    pub fn vmov_from(&mut self, rt: Reg, s: SReg) {
        self.word(0xEE10_0A10 | vn(s) | (rt.0 as u32) << 12);
    }

    fn vmem(&mut self, load: bool, s: SReg, rn: Reg, off: i32) {
        assert!(off % 4 == 0 && off.unsigned_abs() < 1024, "an offset of {off}");
        let up = (off >= 0) as u32;
        self.word(
            0xED00_0A00
                | up << 23
                | (load as u32) << 20
                | vd(s)
                | (rn.0 as u32) << 16
                | off.unsigned_abs() / 4,
        );
    }

    /// `s = [rn + off]` (off a multiple of 4, under 1024)
    pub fn vldr(&mut self, s: SReg, rn: Reg, off: i32) {
        self.vmem(true, s, rn, off);
    }

    pub fn vstr(&mut self, s: SReg, rn: Reg, off: i32) {
        self.vmem(false, s, rn, off);
    }
}

fn list(regs: &[Reg]) -> u32 {
    regs.iter().fold(0, |l, r| l | 1 << r.0)
}

fn vd(s: SReg) -> u32 {
    ((s.0 as u32) >> 1) << 12 | ((s.0 as u32) & 1) << 22
}

fn vn(s: SReg) -> u32 {
    ((s.0 as u32) >> 1) << 16 | ((s.0 as u32) & 1) << 7
}

fn vm(s: SReg) -> u32 {
    (s.0 as u32) >> 1 | ((s.0 as u32) & 1) << 5
}

#[cfg(test)]
mod tests;

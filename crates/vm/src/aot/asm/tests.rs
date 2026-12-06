//! The encodings against GNU as' (`arm-none-eabi-as`, `.arch armv7ve`, `.fpu vfpv4`): the
//! words in the comments are its output for the instruction beside them.

use super::*;

fn words(a: Asm) -> Vec<u32> {
    a.finish()
        .unwrap()
        .chunks(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

#[test]
#[rustfmt::skip]
fn encodings_match_gnu_as() {
    let mut a = Asm::new();
    let mut want = Vec::new();
    let mut e = |w: u32| want.push(w);

    a.add(R0, R1, R2); e(0xe0810002);
    a.adds(R3, R4, Op2::Imm(255)); e(0xe29430ff);
    a.sub(R5, R6, Op2::Imm(0x3fc)); e(0xe2465fff);
    a.subs(R7, R8, R9); e(0xe0587009);
    a.rsb(R0, R1, Op2::Imm(0)); e(0xe2610000);
    a.and(R2, R3, Op2::Imm(0xff00_0000)); e(0xe20324ff);
    a.orr(R4, R5, Op2::Shifted(R6, Shift::Lsl, 3)); e(0xe1854186);
    a.eor(R7, R8, Op2::Shifted(R9, Shift::Lsr, 32)); e(0xe0287029);
    a.bic(R10, R11, Op2::Shifted(R12, Shift::Asr, 5)); e(0xe1cba2cc);
    a.mov(R0, R1); e(0xe1a00001);
    a.movs(R12, R0); e(0xe1b0c000);
    a.mov_if(Cond::Ne, R2, Op2::Imm(1)); e(0x13a02001);
    a.mvn(R3, Op2::Imm(0)); e(0xe3e03000);
    a.cmp(R4, Op2::Imm(0)); e(0xe3540000);
    a.cmn(R5, R6); e(0xe1750006);
    a.tst(R7, Op2::Imm(1)); e(0xe3170001);
    a.mov(R0, Op2::ShiftedBy(R1, Shift::Lsl, R2)); e(0xe1a00211);
    a.mov(R3, Op2::ShiftedBy(R4, Shift::Asr, R5)); e(0xe1a03554);
    a.mov(R6, Op2::ShiftedBy(R7, Shift::Lsr, R8)); e(0xe1a06837);
    a.movw(R1, 0x1234); e(0xe3011234);
    a.movt(R1, 0xabcd); e(0xe34a1bcd);
    a.movw(R2, 0xffff); e(0xe30f2fff);
    a.mul(R0, R1, R2); e(0xe0000291);
    a.mls(R3, R4, R5, R6); e(0xe0636594);
    a.sdiv(R7, R8, R9); e(0xe717f918);
    a.ldr(R0, R5, 1020); e(0xe59503fc);
    a.ldr(R1, R4, -8); e(0xe5141008);
    a.str(R2, R5, 4); e(0xe5852004);
    a.ldrb(R3, R6, 7); e(0xe5d63007);
    a.strb(R4, R7, -1); e(0xe5474001);
    a.ldr_idx(R0, R6, R1, 2); e(0xe7960101);
    a.str_idx(R2, R7, R3, 2); e(0xe7872103);
    a.ldrb_idx(R4, R5, R6); e(0xe7d54006);
    a.strb_idx(R7, R8, R9); e(0xe7c87009);
    a.ldrh(R0, R1, 255); e(0xe1d10fbf);
    a.strh(R2, R3, -16); e(0xe14321b0);
    a.ldrsb(R4, R5, 3); e(0xe1d540d3);
    a.ldrsh(R6, R7, -2); e(0xe15760f2);
    a.push(&[R4, R5, R6, R7, R8, LR]); e(0xe92d41f0);
    a.pop(&[R4, R5, R6, R7, R8, PC]); e(0xe8bd81f0);
    a.stm(R1, &[R6, R7, R8, R10, R11]); e(0xe8810dc0);
    a.bx(LR); e(0xe12fff1e);
    a.blx(R12); e(0xe12fff3c);
    a.vadd(S0, SReg(1), S2); e(0xee300a81);
    a.vsub(SReg(3), SReg(4), SReg(31)); e(0xee721a6f);
    a.vmul(SReg(5), SReg(6), SReg(7)); e(0xee632a23);
    a.vdiv(SReg(16), SReg(17), SReg(30)); e(0xee888a8f);
    a.vneg(SReg(1), S2); e(0xeef10a41);
    a.vcmp(S0, S1); e(0xeeb40a60);
    a.vmrs(); e(0xeef1fa10);
    a.vcvt_s32_f32(S0, S1); e(0xeebd0ae0);
    a.vcvt_f32_s32(SReg(3), S2); e(0xeef81ac1);
    a.vmov_to(S1, R2); e(0xee002a90);
    a.vmov_from(R3, SReg(5)); e(0xee123a90);
    a.vldr(S0, R5, 1020); e(0xed950aff);
    a.vstr(S1, R4, -8); e(0xed440a02);

    let got = words(a);
    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
        assert_eq!(g, w, "instruction {i}: {g:#010x}, GNU as {w:#010x}");
    }
    assert_eq!(got.len(), want.len());
}

#[test]
fn branches_to_labels() {
    let mut a = Asm::new();
    let back = a.label();
    let ahead = a.label();
    let call = a.label();
    a.bind(back);
    a.b(ahead); // 0: to 3
    a.b_if(Cond::Eq, back); // 1: to 0
    a.bl(call); // 2: to 4
    a.bind(ahead);
    a.b_if(Cond::Lt, back); // 3: to 0
    a.bind(call);
    a.b(call); // 4: to itself
    assert_eq!(a.offset(ahead), Some(12));
    assert_eq!(
        words(a),
        [0xea000001, 0x0afffffd, 0xeb000000, 0xbafffffb, 0xeafffffe]
    );
}

#[test]
fn an_unbound_label_is_refused() {
    let mut a = Asm::new();
    let l = a.label();
    a.b(l);
    assert_eq!(a.finish(), Err(Error::Unbound));
}

#[test]
fn constants() {
    assert_eq!(Op2::imm(0x3fc), Some(0xfff));
    assert_eq!(Op2::imm(0xff00_0000), Some(0x4ff));
    assert_eq!(Op2::imm(0x101), None);
    assert_eq!(Op2::imm(0xf000_000f), Some(0x2ff));
    let mut a = Asm::new();
    a.mov32(R0, 255); // mov r0, #255
    a.mov32(R1, 0xffff_ffff); // mvn r1, #0
    a.mov32(R2, 0x1234); // movw
    a.mov32(R3, 0xdead_beef); // movw, movt
    assert_eq!(
        words(a),
        [0xe3a000ff, 0xe3e01000, 0xe3012234, 0xe30b3eef, 0xe34d3ead]
    );
}

#[test]
fn conditions_negate() {
    assert_eq!(Cond::Eq.negate(), Cond::Ne);
    assert_eq!(Cond::Lt.negate(), Cond::Ge);
    assert_eq!(Cond::Gt.negate(), Cond::Le);
    assert_eq!(Cond::Hs.negate(), Cond::Lo);
}

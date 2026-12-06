//! The compiler on the host: what it takes and the tables it gives. What its code does is
//! the lang tests' (`crates/cc/tests/lang.rs`, every program compiled too, under `qemu-arm`).

use super::compile::{NONE, Options, compile};
use super::loops;
use ferrite_format::op;

/// `int i = 0; while (i < 10) i++; return i;`
fn counting() -> Vec<u8> {
    let mut c = vec![op::CONST, 0, 0, 0, 0, 0]; // 0
    c.extend([op::ADDI, 0, 0, 1, 0]); // 6
    c.extend([op::JLTI, 0, 10, 0, 6, 0]); // 11
    c.extend([op::RET, 0]); // 17
    c
}

const COUNT: Options = Options {
    count: true,
    sdiv: true,
};

#[test]
fn a_loop_is_found() {
    assert!(loops(&counting()));
    assert!(!loops(&[op::CONST, 0, 1, 0, 0, 0, op::RET, 0]));
    // forward only
    assert!(!loops(&[op::JMP, 3, 0, op::RET_VOID]));
}

#[test]
fn resume_at_every_instruction_start() {
    let code = counting();
    let c = compile(&code, 0, COUNT, &|_| false).unwrap();
    assert_eq!(c.resume.len(), code.len());
    let starts = [0, 6, 11, 17];
    for (pc, &r) in c.resume.iter().enumerate() {
        assert_eq!(r != NONE, starts.contains(&pc), "pc {pc}");
    }
    assert_eq!(c.resume[0], 0);
    assert!(c.resume.windows(2).all(|w| w[0] == NONE || w[1] == NONE || w[0] < w[1]));
    assert!((c.resume[17] as usize) < c.bytes.len());
    assert_eq!(c.bytes.len() % 4, 0);
}

#[test]
fn counting_costs_code_only_when_asked() {
    let code = counting();
    let counted = compile(&code, 0, COUNT, &|_| false).unwrap().bytes.len();
    let free = compile(
        &code,
        0,
        Options {
            count: false,
            sdiv: true,
        },
        &|_| false,
    )
    .unwrap()
    .bytes
    .len();
    assert!(free < counted);
}

#[test]
fn every_opcode_has_a_way() {
    use super::compile::{Kind, kind};
    // a call, an allocation, a string's literal: the code's, a helper's, `step`'s
    let code = [
        op::CALL, 0, 0, op::NO_REG, 0, op::NEW, 1, 0, 0, op::SCONST, 2, 0, 0, op::RET_VOID,
    ];
    assert!(compile(&code, 0, COUNT, &|_| true).is_some());
    assert_eq!(kind(op::CALL_VIRT), Kind::Code);
    assert_eq!(kind(op::CONCAT), Kind::Helper);
    assert_eq!(kind(op::FREM), Kind::Step);
    assert_eq!(kind(op::THROW), Kind::Step);
}

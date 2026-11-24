//! Instruction set.
//!
//! An instruction is an opcode byte followed by its operands, little-endian:
//! registers are one byte (a method has at most 256), class / field / method
//! indices and branch targets two bytes, immediates four. Branch targets are
//! absolute offsets into the method's code.
//!
//! Registers are untyped 32-bit words; the compiler gives each register one
//! kind for the whole method (`MethodDef::ref_regs`), so the same `MOV` /
//! `GETF` / `PUTF` serve primitives and references.

/// Operand layout of an opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fmt {
    /// no operands
    None,
    /// `a`
    R,
    /// `a b`
    RR,
    /// `a b c`
    RRR,
    /// `a imm32`
    RI,
    /// `target16`
    L,
    /// `a target16`
    RL,
    /// `a class16`
    RC,
    /// `a b index16` (field slot)
    RRF,
    /// `a b class16`
    RRC,
    /// `method16 first argc`
    Call,
}

impl Fmt {
    /// Encoded size including the opcode byte.
    pub const fn size(self) -> usize {
        match self {
            Fmt::None => 1,
            Fmt::R => 2,
            Fmt::RR => 3,
            Fmt::RRR => 4,
            Fmt::RI => 6,
            Fmt::L => 3,
            Fmt::RL => 4,
            Fmt::RC => 4,
            Fmt::RRF | Fmt::RRC => 5,
            Fmt::Call => 5,
        }
    }
}

macro_rules! ops {
    ($($(#[$m:meta])* $name:ident = $code:literal, $fmt:ident, $text:literal;)*) => {
        $($(#[$m])* pub const $name: u8 = $code;)*

        /// Layout and mnemonic of `op`, or None for an unassigned byte.
        pub const fn info(op: u8) -> Option<(Fmt, &'static str)> {
            match op {
                $($code => Some((Fmt::$fmt, $text)),)*
                _ => None,
            }
        }
    };
}

ops! {
    NOP      = 0x00, None, "nop";
    /// `a = b`
    MOV      = 0x01, RR,   "mov";
    /// `a = imm`
    CONST    = 0x02, RI,   "const";
    /// `a =` the last call's return value
    RESULT   = 0x03, R,    "result";
    /// return `a`
    RET      = 0x04, R,    "ret";
    RET_VOID = 0x05, None, "ret.void";
    JMP      = 0x06, L,    "jmp";
    /// jump if `a == 0`
    JZ       = 0x07, RL,   "jz";
    /// jump if `a != 0`
    JNZ      = 0x08, RL,   "jnz";

    // int arithmetic: `a = b op c` (wrapping; DIV/REM fault on 0)
    ADD      = 0x10, RRR,  "add";
    SUB      = 0x11, RRR,  "sub";
    MUL      = 0x12, RRR,  "mul";
    DIV      = 0x13, RRR,  "div";
    REM      = 0x14, RRR,  "rem";
    AND      = 0x15, RRR,  "and";
    OR       = 0x16, RRR,  "or";
    XOR      = 0x17, RRR,  "xor";
    /// shifts use the low 5 bits of `c`
    SHL      = 0x18, RRR,  "shl";
    SHR      = 0x19, RRR,  "shr";
    USHR     = 0x1A, RRR,  "ushr";
    /// `a = -b`
    NEG      = 0x1B, RR,   "neg";
    /// `a = (b == 0)`
    NOT      = 0x1C, RR,   "not";
    /// `a = !b` (bitwise)
    INV      = 0x1D, RR,   "inv";

    // int comparisons: `a = (b op c)` as 0 / 1
    EQ       = 0x20, RRR,  "eq";
    NE       = 0x21, RRR,  "ne";
    LT       = 0x22, RRR,  "lt";
    LE       = 0x23, RRR,  "le";
    GT       = 0x24, RRR,  "gt";
    GE       = 0x25, RRR,  "ge";

    /// `a = new class` (fields zeroed; the constructor is a separate CALL)
    NEW      = 0x30, RC,   "new";
    /// `a = b.field` (null `b` faults); `index16` names a field ref, the
    /// loader rewrites it to the slot
    GETF     = 0x31, RRF,  "getf";
    /// `b.slot = a` (null `b` faults)
    PUTF     = 0x32, RRF,  "putf";
    /// `a = (b is class)` as 0 / 1 (null is no instance)
    IS       = 0x33, RRC,  "is";
    /// `a = b` if `b is class`, else null
    AS       = 0x34, RRC,  "as";
    /// `a = b` if `b` is null or `b is class`, else an InvalidCast fault
    CAST     = 0x35, RRC,  "cast";

    /// call `method` with `argc` arguments in registers `first..`;
    /// an instance method's receiver is the first (null faults)
    CALL     = 0x38, Call, "call";
    /// call the receiver's class's override of virtual `method`
    CALL_VIRT  = 0x39, Call, "call.virt";
    /// call the receiver's class's implementation of interface `method`
    CALL_IFACE = 0x3A, Call, "call.iface";
}

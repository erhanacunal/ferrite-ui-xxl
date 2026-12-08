//! Instruction set.
//!
//! An instruction is an opcode byte followed by its operands, little-endian:
//! registers are one byte (a method has at most 256), class / field / method
//! indices and branch targets two bytes, immediates four. Branch targets are
//! absolute offsets into the method's code. A call is the one instruction of
//! variable length (its argument registers follow it): `len`.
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
    /// `a b imm8`
    RRB,
    /// `a string16` (a module string, the loader rewrites it to a literal)
    RS,
    /// `method16 dst argc arg0 arg1 ...`: the result goes to `dst` when
    /// the callee returns (`NO_REG`: nowhere); the arguments are any
    /// registers
    Call,
    /// `a b imm16` (signed)
    RRK,
    /// `a b target16`
    RRL,
    /// `a imm16 target16` (signed immediate)
    RKL,
    /// `a n kind0 r0 kind1 r1 ...` (`concat`'s parts: a `cat` kind and a
    /// register each)
    Cat,
    /// `a b index16`: `b` a type context's register or `NO_REG`, the index
    /// a module's type (`types`) or generic class, the loader's
    RRT,
}

impl Fmt {
    /// Encoded size including the opcode byte (a call's without its
    /// argument registers: `len`).
    pub const fn size(self) -> usize {
        match self {
            Fmt::None => 1,
            Fmt::R => 2,
            Fmt::RR => 3,
            Fmt::RRR => 4,
            Fmt::RI => 6,
            Fmt::L => 3,
            Fmt::RL => 4,
            Fmt::RC | Fmt::RS | Fmt::RRB => 4,
            Fmt::RRF | Fmt::RRC | Fmt::RRT => 5,
            Fmt::Call => 5,
            Fmt::RRK | Fmt::RRL => 5,
            Fmt::RKL => 6,
            Fmt::Cat => 3,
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
    /// return `a`
    RET      = 0x04, R,    "ret";
    RET_VOID = 0x05, None, "ret.void";
    JMP      = 0x06, L,    "jmp";
    /// jump if `a == 0`
    JZ       = 0x07, RL,   "jz";
    /// jump if `a != 0`
    JNZ      = 0x08, RL,   "jnz";
    /// throw exception `a` (null: a `NullReferenceException`): to the
    /// first of the method's handlers that covers this instruction and
    /// takes its class, else the caller's, and so on
    THROW    = 0x09, R,    "throw";
    /// `a =` a new `Ferrite.Continuation` holding a copy of this frame's
    /// registers as they are now, to resume at `target` (an `async`
    /// method's `await`: Dart's suspend; the frame itself goes on at the
    /// next instruction). `a` holds a reference
    SUSPEND  = 0x0A, RL,   "suspend";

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

    // compare and branch: jump if `a op b` (ints; `jeq` / `jne` also
    // compare handles)
    JEQ      = 0x26, RRL,  "jeq";
    JNE      = 0x27, RRL,  "jne";
    JLT      = 0x28, RRL,  "jlt";
    JLE      = 0x29, RRL,  "jle";
    JGT      = 0x2A, RRL,  "jgt";
    JGE      = 0x2B, RRL,  "jge";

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

    /// call `method` with `argc` arguments from the listed registers, its
    /// result into `dst`; an instance method's receiver is the first (null
    /// faults)
    CALL     = 0x38, Call, "call";
    /// call the receiver's class's override of virtual `method`
    CALL_VIRT  = 0x39, Call, "call.virt";
    /// call the receiver's class's implementation of interface `method`
    CALL_IFACE = 0x3A, Call, "call.iface";

    // float (f32 bits in a register): `a = b op c`
    FADD     = 0x40, RRR,  "fadd";
    FSUB     = 0x41, RRR,  "fsub";
    FMUL     = 0x42, RRR,  "fmul";
    /// IEEE: by zero gives an infinity / NaN, no fault
    FDIV     = 0x43, RRR,  "fdiv";
    FREM     = 0x44, RRR,  "frem";
    FNEG     = 0x45, RR,   "fneg";
    // float comparisons: `a = (b op c)` as 0 / 1 (false with a NaN, but `fne`)
    FEQ      = 0x46, RRR,  "feq";
    FNE      = 0x47, RRR,  "fne";
    FLT      = 0x48, RRR,  "flt";
    FLE      = 0x49, RRR,  "fle";
    FGT      = 0x4A, RRR,  "fgt";
    FGE      = 0x4B, RRR,  "fge";
    /// `a = (float)b`
    I2F      = 0x4C, RR,   "i2f";
    /// `a = (int)b`, toward zero, saturating, NaN = 0
    F2I      = 0x4D, RR,   "f2i";
    /// `a = b`'s hash code, by `imm` (`hash::WORD` ...): a word itself, a
    /// float's bits (-0 as 0), a string's content's, a handle
    HASH     = 0x4E, RRB,  "hash";

    /// `a = new array of b elements` (b < 0 faults); imm 1 = references
    /// (null), 0 = primitives (zero), 2 = bytes (zero, four to a word)
    NEWARR   = 0x50, RRB,  "newarr";
    /// `a = b.Length`
    ALEN     = 0x51, RR,   "alen";
    /// `a = b[c]` (null `b` / index outside faults)
    AGET     = 0x52, RRR,  "aget";
    /// `b[c] = a`
    APUT     = 0x53, RRR,  "aput";

    /// `a = the string literal` (one shared, immutable instance)
    SCONST   = 0x54, RS,   "sconst";
    /// `a = b + c` (a null string counts as "")
    SCAT     = 0x55, RRR,  "scat";
    /// `a = (b == c)` by content as 0 / 1 (null equals only null)
    SEQ      = 0x56, RRR,  "seq";
    /// `a = b.Length` (chars: code points)
    SLEN     = 0x57, RR,   "slen";
    /// `a = b[c]` (char `c`, a code point)
    SAT      = 0x58, RRR,  "sat";
    /// `a = b.ToString()` of an int / float / bool
    I2S      = 0x59, RR,   "i2s";
    F2S      = 0x5A, RR,   "f2s";
    B2S      = 0x5B, RR,   "b2s";
    /// `a = b.ToString()` of a char
    C2S      = 0x5C, RR,   "c2s";
    /// `a =` the texts of `n` parts joined in one new string: each part a
    /// `cat` kind and a register (a string, null as "", or an int / char /
    /// bool / float's text)
    CONCAT   = 0x5D, Cat,  "concat";
    /// `a = b[c]` of a byte array (0..=255; null `b`, another array or an
    /// index outside faults)
    BGET     = 0x5E, RRR,  "bget";
    /// `b[c] = a` of a byte array: `a`'s low 8 bits
    BPUT     = 0x5F, RRR,  "bput";

    // int arithmetic with an immediate: `a = b op imm` (as `add`...`ushr`;
    // `divi` / `remi` by 0 don't load)
    ADDI     = 0x60, RRK,  "addi";
    MULI     = 0x61, RRK,  "muli";
    DIVI     = 0x62, RRK,  "divi";
    REMI     = 0x63, RRK,  "remi";
    ANDI     = 0x64, RRK,  "andi";
    ORI      = 0x65, RRK,  "ori";
    XORI     = 0x66, RRK,  "xori";
    SHLI     = 0x67, RRK,  "shli";
    SHRI     = 0x68, RRK,  "shri";
    USHRI    = 0x69, RRK,  "ushri";

    // compare with an immediate and branch: jump if `a op imm` (`jeqi` /
    // `jnei` with 0 also test a handle for null)
    JEQI     = 0x6A, RKL,  "jeqi";
    JNEI     = 0x6B, RKL,  "jnei";
    JLTI     = 0x6C, RKL,  "jlti";
    JLEI     = 0x6D, RKL,  "jlei";
    JGTI     = 0x6E, RKL,  "jgti";
    JGEI     = 0x6F, RKL,  "jgei";

    // placeholders: only in a generic body (docs/generics.md); the loader
    // writes each instantiation's instruction in their place, of the same
    // length, by the shape of a type parameter: `imm`'s, else that of the
    // register named (its `MethodDef::param_regs`)
    /// `newarr a b` of `T[]`, T = parameter `imm`: words, references or bytes
    NEWARR_P = 0x70, RRB,  "newarr.p";
    /// `aget` / `bget`, T = `a`'s parameter
    AGET_P   = 0x71, RRR,  "aget.p";
    /// `aput` / `bput`, T = `a`'s parameter
    APUT_P   = 0x72, RRR,  "aput.p";
    /// `eq` / `feq` / `seq`, T = `b`'s parameter: `==` as the argument's
    EQ_P     = 0x73, RRR,  "eq.p";
    /// `hash a b` by the shape of parameter `imm`
    HASH_P   = 0x74, RRB,  "hash.p";

    // types at run time (docs/generics.md "Types at run time"): a type is
    // a number of the VM's (0: none); a type context the type of a generic
    // class's instantiation, a generic method's arguments, or both
    /// `a =` type `index` (a module's `types`), its type parameters those
    /// of context `b` (`NO_REG`: none)
    TYPE     = 0x78, RRT,  "type";
    /// `a = new` object of type `index`, as `type` (its class concrete;
    /// its hidden type field set: `typeof` reads it)
    NEWT     = 0x79, RRT,  "newt";
    /// `a =` type `b` as an instance of generic class `index` (a class,
    /// interface or delegate: through its superclasses and interfaces, the
    /// arguments put in), or 0
    VIEW     = 0x7A, RRT,  "view";
    /// `a =` the type of object `b` (null: 0)
    TYPEOF   = 0x7B, RR,   "typeof";
    /// `a =` the context of a generic method of a generic class: class
    /// context `b`, the method's arguments `c`
    CTX      = 0x7C, RRR,  "ctx";
    /// `a = (b is type c)` as 0 / 1 (null is of no type)
    IST      = 0x7D, RRR,  "ist";
    /// `a = b` if `b is type c`, else null
    AST      = 0x7E, RRR,  "ast";
    /// `a = b` if `b` is of type `c` (or null and `c` a reference type),
    /// else an InvalidCast fault
    CASTT    = 0x7F, RRR,  "castt";
}

/// A placeholder, never past the loader?
pub const fn is_placeholder(op: u8) -> bool {
    matches!(op, NEWARR_P..=HASH_P)
}

/// `hash`'s kinds.
pub mod hash {
    /// the value itself (an int, a bool, a char, a byte)
    pub const WORD: u8 = 0;
    /// a float's bits, -0 as 0
    pub const FLOAT: u8 = 1;
    /// a string's content's (FNV-1a over its UTF-8; null: 0)
    pub const STR: u8 = 2;
    /// the handle (identity; null: 0)
    pub const HANDLE: u8 = 3;
}

/// A string's hash code (`hash::STR`): FNV-1a over its UTF-8.
pub fn str_hash(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    h
}

/// The comparison `k` (0 = eq, ne, lt, le, gt, 5 = ge: the order of `eq`...
/// `ge`, `jeq`...`jge` and `jeqi`...`jgei`).
#[inline(always)]
pub const fn compare(k: u8, x: i32, y: i32) -> bool {
    match k {
        0 => x == y,
        1 => x != y,
        2 => x < y,
        3 => x <= y,
        4 => x > y,
        _ => x >= y,
    }
}

/// `addi`...`ushri`: `x op k` (wrapping), None for a division by 0.
#[inline(always)]
pub const fn arith_imm(o: u8, x: i32, k: i32) -> Option<i32> {
    Some(match o {
        ADDI => x.wrapping_add(k),
        MULI => x.wrapping_mul(k),
        DIVI | REMI if k == 0 => return None,
        DIVI => x.wrapping_div(k),
        REMI => x.wrapping_rem(k),
        ANDI => x & k,
        ORI => x | k,
        XORI => x ^ k,
        SHLI => x.wrapping_shl(k as u32),
        SHRI => x.wrapping_shr(k as u32),
        _ => (x as u32).wrapping_shr(k as u32) as i32,
    })
}

/// The kinds of `concat`'s parts.
pub mod cat {
    pub const STR: u8 = 0;
    pub const INT: u8 = 1;
    pub const CHAR: u8 = 2;
    pub const BOOL: u8 = 3;
    pub const FLOAT: u8 = 4;
    /// the one-letter names (disassembler)
    pub const NAMES: [&str; 5] = ["s", "i", "c", "b", "f"];
}

/// A call's `dst` when the result isn't kept.
pub const NO_REG: u8 = 0xFF;

/// The length of the instruction at `pc` (None: an unassigned opcode, or a
/// call cut off before its argument count).
pub fn len(code: &[u8], pc: usize) -> Option<usize> {
    let (fmt, _) = info(*code.get(pc)?)?;
    Some(match fmt {
        Fmt::Call => fmt.size() + *code.get(pc + 4)? as usize,
        Fmt::Cat => fmt.size() + 2 * *code.get(pc + 2)? as usize,
        f => f.size(),
    })
}

//! Disassembler (`fr dis`).

use std::fmt::Write;

use ferrite_format::module::{NONE, flags};
use ferrite_format::op::{self, Fmt};
use ferrite_format::{Kind, Module};

pub fn module(m: &Module) -> String {
    let mut out = String::new();
    for (ci, c) in m.classes.iter().enumerate() {
        let base = if c.super_class == NONE { String::new() } else {
            format!(" : {}", m.str(m.classes[c.super_class as usize].name))
        };
        let entry = if m.entry == ci as u32 { "  // entry" } else { "" };
        writeln!(out, "class {}{base}{entry}", m.str(c.name)).unwrap();
        for f in &c.fields {
            writeln!(out, "  field {} {:?}", m.str(f.name), f.kind).unwrap();
        }
        for (mi, d) in m.methods.iter().enumerate().filter(|(_, d)| d.class == ci as u32) {
            let mut fl = String::new();
            for (bit, name) in [(flags::STATIC, "static "), (flags::NATIVE, "native "), (flags::CTOR, "ctor ")] {
                if d.is(bit) {
                    fl.push_str(name);
                }
            }
            let params: Vec<String> = d.params.iter().map(|k| format!("{k:?}")).collect();
            writeln!(out, "  #{mi} {fl}{}({}) -> {:?}  regs {}  refs [{}]", m.str(d.name), params.join(", "),
                d.ret, d.regs, refs(d.regs, |r| d.is_ref_reg(r))).unwrap();
            out.push_str(&code(m, &d.code));
        }
    }
    out
}

fn refs(n: u16, is_ref: impl Fn(usize) -> bool) -> String {
    (0..n as usize).filter(|&r| is_ref(r)).map(|r| format!("r{r}")).collect::<Vec<_>>().join(" ")
}

pub fn code(m: &Module, code: &[u8]) -> String {
    let mut out = String::new();
    let mut pc = 0;
    while pc < code.len() {
        let o = code[pc];
        let Some((fmt, name)) = op::info(o) else {
            writeln!(out, "    {pc:4}: ?? {o:#04x}").unwrap();
            pc += 1;
            continue;
        };
        let b = &code[pc + 1..(pc + fmt.size()).min(code.len())];
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let args = match fmt {
            Fmt::None => String::new(),
            Fmt::R => format!("r{}", b[0]),
            Fmt::RR => format!("r{}, r{}", b[0], b[1]),
            Fmt::RRR => format!("r{}, r{}, r{}", b[0], b[1], b[2]),
            Fmt::RI => format!("r{}, {}", b[0], i32::from_le_bytes([b[1], b[2], b[3], b[4]])),
            Fmt::L => format!("{}", u16_at(0)),
            Fmt::RL => format!("r{}, {}", b[0], u16_at(1)),
            Fmt::RC => format!("r{}, {}", b[0], m.str(m.classes[u16_at(1) as usize].name)),
            Fmt::RRF => format!("r{}, r{}, [{}]", b[0], b[1], u16_at(2)),
            Fmt::Call => {
                let t = &m.methods[u16_at(0) as usize];
                let cls = m.str(m.classes[t.class as usize].name);
                let ret = if t.ret == Kind::Void { "" } else { " ->" };
                format!("{cls}.{} r{}..+{}{ret}", m.str(t.name), b[2], b[3])
            }
        };
        writeln!(out, "    {pc:4}: {name:<8} {args}").unwrap();
        pc += fmt.size();
    }
    out
}

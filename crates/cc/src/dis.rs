//! Disassembler (`fr dis`): a module before linking, with its own names.

use std::fmt::Write;

use ferrite_format::module::{NONE, field_flags, flags};
use ferrite_format::op::{self, Fmt};
use ferrite_format::{Kind, Module, PARAM_METHOD, TypeRef, permissions, window};

pub fn module(m: &Module) -> String {
    let mut out = String::new();
    let entry = if m.entry == NONE {
        "library".to_string()
    } else {
        format!("entry {}", m.class_name(m.entry))
    };
    writeln!(
        out,
        "module {} v{}  ({entry})",
        m.str(m.name),
        m.package_version
    )
    .unwrap();
    if m.label != NONE {
        writeln!(out, "label \"{}\"", m.str(m.label)).unwrap();
    }
    // (NAMES lowest bit first, as the reasons)
    let perms = permissions::NAMES.iter().filter(|(_, b)| m.permissions & b != 0);
    for (i, (name, _)) in perms.enumerate() {
        match m.reasons.get(i) {
            Some(&r) => writeln!(out, "permission {name}: \"{}\"", m.str(r)).unwrap(),
            None => writeln!(out, "permission {name} (no reason)").unwrap(),
        }
    }
    if m.window != window::APP {
        writeln!(out, "window {}", window::name(m.window).unwrap_or("?")).unwrap();
    }
    for r in &m.requires {
        writeln!(out, "requires {} v{}", m.str(r.name), r.version).unwrap();
    }
    for l in &m.libraries {
        writeln!(out, "native library {} ({} bytes)", l.name, l.data.len()).unwrap();
    }
    for &c in &m.import_classes {
        writeln!(out, "import class {}", m.str(c)).unwrap();
    }
    for r in &m.import_methods {
        writeln!(
            out,
            "import method {}.{}",
            class_text(m, r.class),
            m.str(r.name)
        )
        .unwrap();
    }
    let own = m.classes.len() + m.import_classes.len();
    for i in 0..m.insts.len() {
        writeln!(out, "inst #{} {}", own + i, class_text(m, (own + i) as u32)).unwrap();
    }
    let own_m = m.methods.len() + m.import_methods.len();
    for (i, t) in m.method_insts.iter().enumerate() {
        let r = m.method_ref(t.method);
        let name = r.map_or("?".to_string(), |r| format!("{}.{}", class_text(m, r.class), m.str(r.name)));
        let args: Vec<String> = t.args.iter().map(|&a| ty(m, a)).collect();
        writeln!(out, "method inst #{} {name}<{}>", own_m + i, args.join(", ")).unwrap();
    }
    for (ci, c) in m.classes.iter().enumerate() {
        let base = if c.super_class == NONE {
            String::new()
        } else {
            format!(" : {}", class_text(m, c.super_class))
        };
        let params = type_params("T", c.type_params.len());
        writeln!(out, "class {}{params}{base}", m.str(c.name)).unwrap();
        for f in &c.fields {
            let private = if f.flags & field_flags::PRIVATE != 0 {
                "private "
            } else {
                ""
            };
            writeln!(out, "  field {private}{} {}", ty(m, f.ty), m.str(f.name)).unwrap();
        }
        for k in &c.consts {
            let private = if k.flags & field_flags::PRIVATE != 0 {
                "private "
            } else {
                ""
            };
            let w = k.value;
            let value = match k.kind {
                Kind::Float => format!("{:?}", f32::from_bits(w)),
                Kind::Bool => (w != 0).to_string(),
                Kind::Char => format!("{:?}", char::from_u32(w).unwrap_or('\u{FFFD}')),
                Kind::Str => format!("{:?}", m.str(w)),
                _ => (w as i32).to_string(),
            };
            let t = ty(m, TypeRef::prim(k.kind));
            writeln!(out, "  const {private}{t} {} = {value}", m.str(k.name)).unwrap();
        }
        for (mi, d) in m
            .methods
            .iter()
            .enumerate()
            .filter(|(_, d)| d.class == ci as u32)
        {
            let mut fl = String::new();
            for (bit, name) in [
                (flags::PRIVATE, "private "),
                (flags::STATIC, "static "),
                (flags::NATIVE, "native "),
                (flags::CTOR, "ctor "),
            ] {
                if d.is(bit) {
                    fl.push_str(name);
                }
            }
            let params: Vec<String> = d.params.iter().map(|&t| ty(m, t)).collect();
            let refs: Vec<String> = (0..d.regs as usize)
                .filter(|&r| d.is_ref_reg(r))
                .map(|r| format!("r{r}"))
                .collect();
            let tp = type_params("M", d.type_params.len());
            let pr: Vec<String> = (d.param_regs.iter())
                .map(|&(r, p)| format!(" r{r}:{}", ty(m, TypeRef { kind: Kind::Param, class: p as u32, dims: 0 })))
                .collect();
            writeln!(
                out,
                "  #{mi} {fl}{} {}{tp}({})  regs {}  refs [{}]{}",
                ty(m, d.ret),
                m.str(d.name),
                params.join(", "),
                d.regs,
                refs.join(" "),
                if pr.is_empty() { String::new() } else { format!("  params [{} ]", pr.concat()) }
            )
            .unwrap();
            out.push_str(&code(m, &d.code));
            for h in &d.handlers {
                let class = if h.class == NONE {
                    "any".to_string()
                } else {
                    m.class_name(h.class).to_string()
                };
                writeln!(
                    out,
                    "       catch {}..{} -> {}  {class} in r{}",
                    h.start, h.end, h.target, h.reg
                )
                .unwrap();
            }
        }
    }
    out
}

/// `<T0, T1>` for `n` parameters.
fn type_params(p: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let names: Vec<String> = (0..n).map(|i| format!("{p}{i}")).collect();
    format!("<{}>", names.join(", "))
}

/// Local class `c`'s name; an instantiation's with its arguments.
fn class_text(m: &Module, c: u32) -> String {
    let k = m.classes.len() + m.import_classes.len();
    match (c as usize).checked_sub(k).and_then(|i| m.insts.get(i)) {
        Some(t) => {
            let args: Vec<String> = t.args.iter().map(|&a| ty(m, a)).collect();
            format!("{}<{}>", m.class_name(t.class), args.join(", "))
        }
        None => m.class_name(c).to_string(),
    }
}

fn ty(m: &Module, t: TypeRef) -> String {
    let base: String = match t.kind {
        Kind::Void => "void".into(),
        Kind::Int => "int".into(),
        Kind::Bool => "bool".into(),
        Kind::Char => "char".into(),
        Kind::Byte => "byte".into(),
        Kind::Float => "float".into(),
        Kind::Str => "string".into(),
        Kind::Ref if t.class == NONE => "ref".into(),
        Kind::Ref => class_text(m, t.class),
        Kind::Param if t.class & PARAM_METHOD as u32 != 0 => format!("M{}", t.class & 0x7f),
        Kind::Param => format!("T{}", t.class),
    };
    base + &"[]".repeat(t.dims as usize)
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
        let size = op::len(code, pc).unwrap_or(fmt.size());
        let b = &code[pc + 1..(pc + size).min(code.len())];
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let args = match fmt {
            Fmt::None => String::new(),
            Fmt::R => format!("r{}", b[0]),
            Fmt::RR => format!("r{}, r{}", b[0], b[1]),
            Fmt::RRR => format!("r{}, r{}, r{}", b[0], b[1], b[2]),
            Fmt::RI => format!(
                "r{}, {}",
                b[0],
                i32::from_le_bytes([b[1], b[2], b[3], b[4]])
            ),
            Fmt::L => format!("{}", u16_at(0)),
            Fmt::RL => format!("r{}, {}", b[0], u16_at(1)),
            Fmt::RRK => format!("r{}, r{}, {}", b[0], b[1], u16_at(2) as i16),
            Fmt::RRL => format!("r{}, r{}, {}", b[0], b[1], u16_at(2)),
            Fmt::RKL => format!("r{}, {}, {}", b[0], u16_at(1) as i16, u16_at(3)),
            Fmt::Cat => {
                let parts: Vec<String> = b[2..]
                    .chunks(2)
                    .map(|p| {
                        let k = op::cat::NAMES.get(p[0] as usize).unwrap_or(&"?");
                        format!("{k}:r{}", p[1])
                    })
                    .collect();
                format!("r{}, {}", b[0], parts.join(" "))
            }
            Fmt::RC => format!("r{}, {}", b[0], class_text(m, u16_at(1) as u32)),
            Fmt::RRB => {
                let k = match o {
                    op::HASH => ["word", "float", "string", "handle"].get(b[2] as usize).unwrap_or(&"?").to_string(),
                    op::NEWARR_P | op::HASH_P => ty(m, TypeRef { kind: Kind::Param, class: b[2] as u32, dims: 0 }),
                    _ => ["prim", "ref", "bytes"].get(b[2] as usize).unwrap_or(&"?").to_string(),
                };
                format!("r{}, r{}, {k}", b[0], b[1])
            }
            Fmt::RS => format!("r{}, {:?}", b[0], m.str(u16_at(1) as u32)),
            Fmt::RRC => format!("r{}, r{}, {}", b[0], b[1], class_text(m, u16_at(2) as u32)),
            Fmt::RRT => {
                let ctx = if b[1] == op::NO_REG { "-".to_string() } else { format!("r{}", b[1]) };
                let what = match o {
                    op::VIEW => class_text(m, u16_at(2) as u32),
                    _ => m.types.get(u16_at(2) as usize).map_or("?".to_string(), |t| {
                        let items: Vec<String> = t.items.iter().map(|&x| ty(m, x)).collect();
                        if t.tuple {
                            format!("<{}>", items.join(", "))
                        } else {
                            items.join(", ")
                        }
                    }),
                };
                format!("r{}, {ctx}, {what}", b[0])
            }
            Fmt::RRF => {
                let field = m
                    .field_refs
                    .get(u16_at(2) as usize)
                    .map_or("?".to_string(), |r| {
                        format!("{}.{}", class_text(m, r.class), m.str(r.name))
                    });
                format!("r{}, r{}, {field}", b[0], b[1])
            }
            Fmt::Call => {
                let target = m.method_ref(u16_at(0) as u32).map_or("?".to_string(), |r| {
                    format!("{}.{}", class_text(m, r.class), m.str(r.name))
                });
                let args: Vec<String> = b[4..].iter().map(|r| format!("r{r}")).collect();
                let to = if b[2] == op::NO_REG {
                    String::new()
                } else {
                    format!(" -> r{}", b[2])
                };
                format!("{target}({}){to}", args.join(", "))
            }
        };
        writeln!(out, "    {pc:4}: {name:<10} {args}").unwrap();
        pc += size;
    }
    out
}

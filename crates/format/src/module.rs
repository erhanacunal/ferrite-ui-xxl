//! The module container: what one compilation produces and the VM loads.
//!
//! Layout (little-endian):
//!
//! ```text
//! magic "FRX\0"  version u16  flags u16  entry u32 (class index or NONE)
//! strings: count u32, each: len u16 + UTF-8 bytes
//! classes: count u32, each: name u32, super u32,
//!          fields: count u16, each: name u32, kind u8, class u32
//! methods: count u32, each: class u32, name u32, flags u16, ret u8,
//!          params: count u8 + kinds, regs u16, ref map ((regs + 7) / 8 bytes),
//!          code: len u32 + bytes
//! ```
//!
//! Names are string indices. `NONE` marks "no class" (no superclass, no entry,
//! a field of primitive kind).

use alloc::string::String;
use alloc::vec::Vec;

pub const MAGIC: [u8; 4] = *b"FRX\0";
pub const VERSION: u16 = 1;
pub const NONE: u32 = u32::MAX;

/// Method flags.
pub mod flags {
    pub const STATIC: u16 = 1 << 0;
    /// implemented by the host (`Class.Method`), no code
    pub const NATIVE: u16 = 1 << 1;
    pub const CTOR: u16 = 1 << 2;
}

/// Kind of a value: what a register, field, parameter or return holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Void = 0,
    Int = 1,
    Bool = 2,
    Float = 3,
    /// an object handle (0 = null)
    Ref = 4,
}

impl Kind {
    pub fn from_u8(b: u8) -> Option<Kind> {
        Some(match b {
            0 => Kind::Void,
            1 => Kind::Int,
            2 => Kind::Bool,
            3 => Kind::Float,
            4 => Kind::Ref,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDef {
    pub name: u32,
    pub kind: Kind,
    /// class of a `Ref` field, else NONE
    pub class: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassDef {
    pub name: u32,
    pub super_class: u32,
    /// own fields; slots continue after the superclass's
    pub fields: Vec<FieldDef>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodDef {
    pub class: u32,
    pub name: u32,
    pub flags: u16,
    pub ret: Kind,
    /// parameter kinds; an instance method's first is its receiver (`Ref`)
    pub params: Vec<Kind>,
    /// registers the frame needs (the parameters are the first ones)
    pub regs: u16,
    /// bit `r` set = register `r` holds a reference
    pub ref_regs: Vec<u8>,
    pub code: Vec<u8>,
}

impl MethodDef {
    pub fn is(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }

    pub fn is_ref_reg(&self, r: usize) -> bool {
        self.ref_regs.get(r / 8).is_some_and(|b| b & (1 << (r % 8)) != 0)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Module {
    pub strings: Vec<String>,
    pub classes: Vec<ClassDef>,
    pub methods: Vec<MethodDef>,
    /// the `Program` class, or NONE for a library
    pub entry: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    Magic,
    Version,
    Truncated,
    Utf8,
    Kind,
    /// bytes left after the last section
    Trailing,
}

impl Module {
    pub fn str(&self, i: u32) -> &str {
        self.strings.get(i as usize).map_or("?", |s| s.as_str())
    }

    pub fn write(&self) -> Vec<u8> {
        let mut w = Vec::new();
        w.extend_from_slice(&MAGIC);
        put16(&mut w, VERSION);
        put16(&mut w, 0);
        put32(&mut w, self.entry);
        put32(&mut w, self.strings.len() as u32);
        for s in &self.strings {
            put16(&mut w, s.len() as u16);
            w.extend_from_slice(s.as_bytes());
        }
        put32(&mut w, self.classes.len() as u32);
        for c in &self.classes {
            put32(&mut w, c.name);
            put32(&mut w, c.super_class);
            put16(&mut w, c.fields.len() as u16);
            for f in &c.fields {
                put32(&mut w, f.name);
                w.push(f.kind as u8);
                put32(&mut w, f.class);
            }
        }
        put32(&mut w, self.methods.len() as u32);
        for m in &self.methods {
            put32(&mut w, m.class);
            put32(&mut w, m.name);
            put16(&mut w, m.flags);
            w.push(m.ret as u8);
            w.push(m.params.len() as u8);
            w.extend(m.params.iter().map(|&k| k as u8));
            put16(&mut w, m.regs);
            w.extend_from_slice(&m.ref_regs);
            put32(&mut w, m.code.len() as u32);
            w.extend_from_slice(&m.code);
        }
        w
    }

    pub fn read(b: &[u8]) -> Result<Module, ReadError> {
        let mut r = Reader { b, at: 0 };
        if r.bytes(4)? != MAGIC {
            return Err(ReadError::Magic);
        }
        if r.u16()? != VERSION {
            return Err(ReadError::Version);
        }
        r.u16()?;
        let entry = r.u32()?;
        let mut m = Module { entry, ..Module::default() };
        for _ in 0..r.u32()? {
            let n = r.u16()? as usize;
            let s = core::str::from_utf8(r.bytes(n)?).map_err(|_| ReadError::Utf8)?;
            m.strings.push(String::from(s));
        }
        for _ in 0..r.u32()? {
            let name = r.u32()?;
            let super_class = r.u32()?;
            let mut fields = Vec::new();
            for _ in 0..r.u16()? {
                fields.push(FieldDef { name: r.u32()?, kind: r.kind()?, class: r.u32()? });
            }
            m.classes.push(ClassDef { name, super_class, fields });
        }
        for _ in 0..r.u32()? {
            let class = r.u32()?;
            let name = r.u32()?;
            let flags = r.u16()?;
            let ret = r.kind()?;
            let mut params = Vec::new();
            for _ in 0..r.u8()? {
                params.push(r.kind()?);
            }
            let regs = r.u16()?;
            let ref_regs = r.bytes(regs.div_ceil(8) as usize)?.to_vec();
            let n = r.u32()? as usize;
            let code = r.bytes(n)?.to_vec();
            m.methods.push(MethodDef { class, name, flags, ret, params, regs, ref_regs, code });
        }
        if r.at != b.len() {
            return Err(ReadError::Trailing);
        }
        Ok(m)
    }
}

fn put16(w: &mut Vec<u8>, v: u16) {
    w.extend_from_slice(&v.to_le_bytes());
}

fn put32(w: &mut Vec<u8>, v: u32) {
    w.extend_from_slice(&v.to_le_bytes());
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], ReadError> {
        let s = self.b.get(self.at..self.at + n).ok_or(ReadError::Truncated)?;
        self.at += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, ReadError> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, ReadError> {
        let s = self.bytes(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32, ReadError> {
        let s = self.bytes(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn kind(&mut self) -> Result<Kind, ReadError> {
        Kind::from_u8(self.u8()?).ok_or(ReadError::Kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn round_trip() {
        let m = Module {
            strings: vec!["Program".into(), "Main".into(), "x".into()],
            classes: vec![ClassDef {
                name: 0,
                super_class: NONE,
                fields: vec![FieldDef { name: 2, kind: Kind::Int, class: NONE }],
            }],
            methods: vec![MethodDef {
                class: 0,
                name: 1,
                flags: 0,
                ret: Kind::Void,
                params: vec![Kind::Ref],
                regs: 9,
                ref_regs: vec![1, 0],
                code: vec![crate::op::RET_VOID],
            }],
            entry: 0,
        };
        assert_eq!(Module::read(&m.write()), Ok(m));
    }
}

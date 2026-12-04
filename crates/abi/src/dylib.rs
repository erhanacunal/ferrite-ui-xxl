//! A native library: a 32-bit little-endian ARM ELF shared object (`ET_DYN`, position
//! independent), read without trusting a byte of it (docs/plan.md, "Native libraries"). The
//! runtime in user mode loads it (Android's linker, a small one): it maps [`Library::span`]
//! bytes writable at an address of its choosing, [`Library::load`]s it there (the segments
//! copied, the relocations applied), then gives each page its access ([`Library::runs`]: code
//! read and run, constants and `GNU_RELRO` read only, data read and write; never write and
//! run) and calls its initializers ([`Loaded::inits`]). Its functions are found by name
//! ([`Loaded::symbols`]).
//!
//! A symbol it uses and doesn't define is the loader's to find ([`Library::load`]'s `resolve`:
//! the libraries loaded before it, the runtime's); a weak one not found is 0. The libraries it
//! names as needed (`DT_NEEDED`, [`Loaded::needed`]) are the loader's to have loaded first. No
//! thread-local storage, no relocations of the code (`TEXTREL`), the relocations
//! `R_ARM_RELATIVE`, `ABS32`, `REL32`, `GLOB_DAT`, `JUMP_SLOT` (`REL`, not `RELA`, as ARM's
//! are).

use crate::PAGE_SIZE;
use crate::elf::{self, PT_LOAD, Segment, u32_at};

/// Why a file isn't a library this loads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not ELF, or not 32-bit little-endian version 1.
    NotElf,
    /// Not an ARM shared object (`ET_DYN`, `EM_ARM`).
    NotArmLibrary,
    /// A header, segment or table outside the file (or its image), or sizes that don't add up.
    Malformed,
    /// No `PT_LOAD` segment, or larger than [`SPAN_MAX`].
    Size,
    /// A page both written and run (two segments on it).
    WriteAndRun,
    /// Something it needs that this loader doesn't do (what).
    Unsupported(&'static str),
    /// A relocation of a kind this loader doesn't know (its type).
    Relocation(u32),
    /// A symbol it uses and doesn't define: where its name is in the image (a NUL-terminated
    /// string, [`name_at`]).
    Undefined(u32),
}

impl From<elf::Error> for Error {
    fn from(e: elf::Error) -> Error {
        match e {
            elf::Error::NotElf => Error::NotElf,
            elf::Error::NotArmExecutable => Error::NotArmLibrary,
            elf::Error::Malformed => Error::Malformed,
            elf::Error::Empty => Error::Size,
        }
    }
}

/// The most address space a library takes.
pub const SPAN_MAX: usize = 64 << 20;

const ET_DYN: u16 = 3;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_TLS: u32 = 7;
const PT_GNU_RELRO: u32 = 0x6474_e552;

const DT_NULL: u32 = 0;
const DT_NEEDED: u32 = 1;
const DT_PLTRELSZ: u32 = 2;
const DT_HASH: u32 = 4;
const DT_STRTAB: u32 = 5;
const DT_SYMTAB: u32 = 6;
const DT_RELA: u32 = 7;
const DT_STRSZ: u32 = 10;
const DT_SYMENT: u32 = 11;
const DT_INIT: u32 = 12;
const DT_REL: u32 = 17;
const DT_RELSZ: u32 = 18;
const DT_RELENT: u32 = 19;
const DT_PLTREL: u32 = 20;
const DT_TEXTREL: u32 = 22;
const DT_JMPREL: u32 = 23;
const DT_INIT_ARRAY: u32 = 25;
const DT_INIT_ARRAYSZ: u32 = 27;
const DT_FLAGS: u32 = 30;
const DT_RELR: u32 = 36;
const DT_GNU_HASH: u32 = 0x6fff_fef5;
const DF_TEXTREL: u32 = 4;
const DF_STATIC_TLS: u32 = 0x10;

const R_ARM_NONE: u32 = 0;
const R_ARM_ABS32: u32 = 2;
const R_ARM_REL32: u32 = 3;
const R_ARM_GLOB_DAT: u32 = 21;
const R_ARM_JUMP_SLOT: u32 = 22;
const R_ARM_RELATIVE: u32 = 23;

const STT_OBJECT: u8 = 1;
const STT_FUNC: u8 = 2;
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;
const SHN_UNDEF: u16 = 0;
const SHN_ABS: u16 = 0xfff1;
const SYMENT: usize = 16;

/// What a page of a loaded library may be used for, once loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Read only (constants, the tables, `GNU_RELRO`).
    Read,
    /// Read and write (data).
    Write,
    /// Read and run (code).
    Run,
}

/// A checked library.
#[derive(Clone, Copy, Debug)]
pub struct Library<'a> {
    file: &'a [u8],
    phoff: usize,
    phnum: usize,
    span: usize,
    /// `PT_DYNAMIC`: where, how long
    dynamic: Option<(u32, u32)>,
    /// `PT_GNU_RELRO`: where, how long
    relro: Option<(u32, u32)>,
}

/// Reads `file`'s headers: an ARM shared object whose segments are in the file and fit in
/// [`SPAN_MAX`], no page both written and run, nothing it would need that isn't done here.
pub fn parse(file: &[u8]) -> Result<Library<'_>, Error> {
    let (phoff, phnum) = elf::headers(file, ET_DYN)?;
    let mut lib = Library { file, phoff, phnum, span: 0, dynamic: None, relro: None };
    let mut loads = 0;
    for i in 0..phnum {
        let (kind, s) = elf::header(file, phoff, i);
        match kind {
            PT_LOAD => {
                let s = s?;
                let end = s.vaddr as usize + s.memsz as usize;
                if end > SPAN_MAX {
                    return Err(Error::Size);
                }
                lib.span = lib.span.max(end.next_multiple_of(PAGE_SIZE));
                loads += 1;
            }
            PT_DYNAMIC => {
                let s = s?;
                lib.dynamic = Some((s.vaddr, s.memsz));
            }
            PT_GNU_RELRO => {
                let s = s?;
                lib.relro = Some((s.vaddr, s.memsz));
            }
            PT_TLS => return Err(Error::Unsupported("thread-local storage")),
            PT_INTERP => return Err(Error::Unsupported("an interpreter (an executable)")),
            _ => {}
        }
    }
    if loads == 0 {
        return Err(Error::Size);
    }
    // (a page's access is its segments': written and run, never)
    for page in 0..lib.span / PAGE_SIZE {
        let (mut w, mut x) = (false, false);
        for s in lib.segments().filter(|s| s.memsz > 0) {
            let (a, b) = pages_of(s.vaddr, s.memsz);
            if (a..b).contains(&page) {
                w |= s.write;
                x |= s.exec;
            }
        }
        if w && x {
            return Err(Error::WriteAndRun);
        }
    }
    Ok(lib)
}

/// The pages `len` bytes at `at` touch: first, past the last.
fn pages_of(at: u32, len: u32) -> (usize, usize) {
    let (a, len) = (at as usize, len as usize);
    (a / PAGE_SIZE, (a + len).div_ceil(PAGE_SIZE))
}

/// The bytes `len` at `at` in `image`, if they are inside it.
fn range(image: &[u8], at: u32, len: u32) -> Option<&[u8]> {
    image.get(at as usize..(at as usize).checked_add(len as usize)?)
}

/// The NUL-terminated name at `at` in `image` (a symbol's, [`Error::Undefined`]'s), if it is
/// one, in UTF-8, and inside it.
pub fn name_at(image: &[u8], at: u32) -> Option<&str> {
    let rest = image.get(at as usize..)?;
    let n = rest.iter().position(|&b| b == 0)?;
    core::str::from_utf8(&rest[..n]).ok()
}

impl<'a> Library<'a> {
    /// The address space it takes, from where it is loaded: whole pages.
    pub fn span(&self) -> usize {
        self.span
    }

    /// Its `PT_LOAD` segments (checked by [`parse`]).
    pub fn segments(&self) -> impl Iterator<Item = Segment> + 'a {
        let (file, phoff) = (self.file, self.phoff);
        (0..self.phnum).filter_map(move |i| match elf::header(file, phoff, i) {
            (PT_LOAD, Ok(s)) => Some(s),
            _ => None,
        })
    }

    /// The access of page `i` of the span once loaded: None if no segment has it (it needn't
    /// be mapped).
    pub fn access(&self, page: usize) -> Option<Access> {
        let (mut any, mut w, mut x) = (false, false, false);
        for s in self.segments().filter(|s| s.memsz > 0) {
            let (a, b) = pages_of(s.vaddr, s.memsz);
            if (a..b).contains(&page) {
                any = true;
                w |= s.write;
                x |= s.exec;
            }
        }
        // (`GNU_RELRO`'s whole pages, as Linux's: its start rounded down, its end too)
        let relro = self.relro.is_some_and(|(at, len)| {
            let (a, end) = (at as usize / PAGE_SIZE, (at as usize + len as usize) / PAGE_SIZE);
            (a..end).contains(&page)
        });
        any.then_some(match (x, w && !relro) {
            (true, _) => Access::Run,
            (false, true) => Access::Write,
            (false, false) => Access::Read,
        })
    }

    /// Its pages from the span's start in runs of the same access: (offset, length, access);
    /// None: unused.
    pub fn runs(&self) -> impl Iterator<Item = (usize, usize, Option<Access>)> + '_ {
        let n = self.span / PAGE_SIZE;
        let mut page = 0;
        core::iter::from_fn(move || {
            if page >= n {
                return None;
            }
            let (start, a) = (page, self.access(page));
            while page < n && self.access(page) == a {
                page += 1;
            }
            Some((start * PAGE_SIZE, (page - start) * PAGE_SIZE, a))
        })
    }

    /// Loads it into `image` ([`Library::span`] bytes, where it runs at `base`): its segments
    /// copied (the rest zero), its relocations applied; a symbol it uses and doesn't define
    /// is `resolve`'s (its address; None: not there).
    pub fn load(&self, image: &mut [u8], base: u32, resolve: &dyn Fn(&str) -> Option<u32>) -> Result<Loaded, Error> {
        let m = Error::Malformed;
        if image.len() != self.span || (base as usize).checked_add(self.span).is_none() {
            return Err(m);
        }
        image.fill(0);
        for s in self.segments() {
            let at = s.vaddr as usize;
            image[at..at + s.filesz as usize].copy_from_slice(s.bytes(self.file));
        }
        let mut l = Loaded { base, ..Loaded::default() };
        let (mut rel, mut jmprel, mut hash, mut gnu_hash) = ((0, 0), (0, 0), None, None);
        let (dyn_at, dyn_len) = self.dynamic.ok_or(Error::Unsupported("no dynamic section"))?;
        let dynamic = range(image, dyn_at, dyn_len).ok_or(m)?;
        l.dynamic = (dyn_at, dyn_len);
        for e in dynamic.chunks_exact(8) {
            let (tag, val) = (u32_at(e, 0).ok_or(m)?, u32_at(e, 4).ok_or(m)?);
            match tag {
                DT_NULL => break,
                DT_RELA => return Err(Error::Unsupported("RELA relocations")),
                DT_RELR => return Err(Error::Unsupported("packed relocations")),
                DT_TEXTREL => return Err(Error::Unsupported("relocations of its code")),
                DT_FLAGS if val & DF_TEXTREL != 0 => return Err(Error::Unsupported("relocations of its code")),
                DT_FLAGS if val & DF_STATIC_TLS != 0 => return Err(Error::Unsupported("thread-local storage")),
                DT_SYMENT if val as usize != SYMENT => return Err(m),
                DT_RELENT if val != 8 => return Err(m),
                DT_PLTREL if val != DT_REL => return Err(Error::Unsupported("RELA relocations")),
                DT_SYMTAB => l.symtab = val,
                DT_STRTAB => l.strtab = val,
                DT_STRSZ => l.strsz = val,
                DT_HASH => hash = Some(val),
                DT_GNU_HASH => gnu_hash = Some(val),
                DT_REL => rel.0 = val,
                DT_RELSZ => rel.1 = val,
                DT_JMPREL => jmprel.0 = val,
                DT_PLTRELSZ => jmprel.1 = val,
                DT_INIT => l.init = Some(val),
                DT_INIT_ARRAY => l.init_array.0 = val,
                DT_INIT_ARRAYSZ => l.init_array.1 = val,
                _ => {}
            }
        }
        range(image, l.strtab, l.strsz).ok_or(m)?;
        l.nsyms = match (hash, gnu_hash) {
            (Some(h), _) => u32_at(image, h as usize + 4).ok_or(m)?,
            (None, Some(h)) => gnu_count(image, h).ok_or(m)?,
            // (no symbols: nothing to find, nothing a relocation may name)
            (None, None) => 0,
        };
        range(image, l.symtab, l.nsyms.checked_mul(SYMENT as u32).ok_or(m)?).ok_or(m)?;
        range(image, l.init_array.0, l.init_array.1).ok_or(m)?;
        if !l.init_array.1.is_multiple_of(4) {
            return Err(m);
        }
        for (at, len) in [rel, jmprel] {
            if !len.is_multiple_of(8) {
                return Err(m);
            }
            range(image, at, len).ok_or(m)?;
            for i in 0..len as usize / 8 {
                let e = at as usize + 8 * i;
                let (offset, info) = (u32_at(image, e).ok_or(m)?, u32_at(image, e + 4).ok_or(m)?);
                l.relocate(image, offset, info, resolve)?;
            }
        }
        Ok(l)
    }
}

/// The symbols a `DT_GNU_HASH` table at `at` covers: past the last of its chains.
fn gnu_count(image: &[u8], at: u32) -> Option<u32> {
    let w = |i: usize| u32_at(image, (at as usize).checked_add(4 * i)?);
    let (nbuckets, symoffset, bloom) = (w(0)? as usize, w(1)?, w(2)? as usize);
    let buckets = 4usize.checked_add(bloom)?;
    let chains = buckets.checked_add(nbuckets)?;
    let mut last = 0;
    for b in 0..nbuckets {
        last = last.max(w(buckets + b)?);
    }
    if last < symoffset {
        return Some(symoffset);
    }
    // (its chain ends at an entry with bit 0 set; at most as many as the image has words)
    for i in last.. {
        if w(chains + (i - symoffset) as usize)? & 1 != 0 {
            return i.checked_add(1);
        }
    }
    None
}

/// A loaded library: where its tables are in its image.
#[derive(Clone, Copy, Debug, Default)]
pub struct Loaded {
    /// where it runs
    pub base: u32,
    /// its dynamic section: where, how long
    dynamic: (u32, u32),
    symtab: u32,
    nsyms: u32,
    strtab: u32,
    strsz: u32,
    init: Option<u32>,
    init_array: (u32, u32),
}

/// A symbol of the dynamic table.
struct Sym {
    name: u32,
    value: u32,
    info: u8,
    shndx: u16,
}

impl Loaded {
    fn sym(&self, image: &[u8], i: u32) -> Option<Sym> {
        if i >= self.nsyms {
            return None;
        }
        let at = self.symtab as usize + SYMENT * i as usize;
        Some(Sym {
            name: u32_at(image, at)?,
            value: u32_at(image, at + 4)?,
            info: *image.get(at + 12)?,
            shndx: elf::u16_at(image, at + 14)?,
        })
    }

    /// Symbol `i`'s name, inside the string table.
    fn name<'i>(&self, image: &'i [u8], s: &Sym) -> Option<&'i str> {
        let table = range(image, self.strtab, self.strsz)?;
        name_at(table, s.name)
    }

    /// The relocation at `offset` (`info`: type and symbol) applied.
    fn relocate(
        &self,
        image: &mut [u8],
        offset: u32,
        info: u32,
        resolve: &dyn Fn(&str) -> Option<u32>,
    ) -> Result<(), Error> {
        let (kind, sym) = (info & 0xff, info >> 8);
        if kind == R_ARM_NONE {
            return Ok(());
        }
        let m = Error::Malformed;
        let at = offset as usize;
        let word = image.get(at..at.checked_add(4).ok_or(m)?).ok_or(m)?;
        let a = u32::from_le_bytes(word.try_into().expect("four bytes"));
        // the symbol's address: its own, else the loader's, else (a weak one) 0
        let s = || -> Result<u32, Error> {
            let s = self.sym(image, sym).ok_or(m)?;
            match s.shndx {
                SHN_UNDEF => match self.name(image, &s).and_then(resolve) {
                    Some(a) => Ok(a),
                    None if s.info >> 4 == STB_WEAK => Ok(0),
                    None => Err(Error::Undefined(self.strtab.wrapping_add(s.name))),
                },
                SHN_ABS => Ok(s.value),
                _ => Ok(self.base.wrapping_add(s.value)),
            }
        };
        let place = self.base.wrapping_add(offset);
        let v = match kind {
            R_ARM_RELATIVE => self.base.wrapping_add(a),
            R_ARM_ABS32 => s()?.wrapping_add(a),
            R_ARM_REL32 => s()?.wrapping_add(a).wrapping_sub(place),
            // (as glibc's: the symbol's address, any addend ignored)
            R_ARM_GLOB_DAT | R_ARM_JUMP_SLOT => s()?,
            k => return Err(Error::Relocation(k)),
        };
        image[at..at + 4].copy_from_slice(&v.to_le_bytes());
        Ok(())
    }

    /// The functions it defines and exports: name, address (bit 0 set: Thumb code).
    pub fn symbols<'i>(&self, image: &'i [u8]) -> impl Iterator<Item = (&'i str, u32)> + 'i {
        let l = *self;
        (1..self.nsyms).filter_map(move |i| {
            let s = l.sym(image, i)?;
            let bind = s.info >> 4;
            let defined = !matches!(s.shndx, SHN_UNDEF | SHN_ABS);
            if s.info & 0xf != STT_FUNC || !matches!(bind, STB_GLOBAL | STB_WEAK) || !defined {
                return None;
            }
            Some((l.name(image, &s)?, l.base.wrapping_add(s.value)))
        })
    }

    /// What it defines and exports, functions and data, for the libraries loaded after it:
    /// name, address.
    pub fn exports<'i>(&self, image: &'i [u8]) -> impl Iterator<Item = (&'i str, u32)> + 'i {
        let l = *self;
        (1..self.nsyms).filter_map(move |i| {
            let s = l.sym(image, i)?;
            let defined = !matches!(s.shndx, SHN_UNDEF);
            let kind = matches!(s.info & 0xf, STT_FUNC | STT_OBJECT);
            if !kind || !matches!(s.info >> 4, STB_GLOBAL | STB_WEAK) || !defined {
                return None;
            }
            let at = if s.shndx == SHN_ABS { s.value } else { l.base.wrapping_add(s.value) };
            Some((l.name(image, &s)?, at))
        })
    }

    /// The libraries it says it needs (`DT_NEEDED`): their file names.
    pub fn needed<'i>(&self, image: &'i [u8]) -> impl Iterator<Item = &'i str> + 'i {
        let l = *self;
        let dynamic = range(image, l.dynamic.0, l.dynamic.1).unwrap_or(&[]);
        dynamic
            .chunks_exact(8)
            .map(|e| (u32_at(e, 0).unwrap_or(DT_NULL), u32_at(e, 4).unwrap_or(0)))
            .take_while(|&(t, _)| t != DT_NULL)
            .filter(|&(t, _)| t == DT_NEEDED)
            .filter_map(move |(_, v)| name_at(range(image, l.strtab, l.strsz)?, v))
    }

    /// Its initializers, to call in order once its pages have their access (`DT_INIT`, then
    /// `DT_INIT_ARRAY`'s): their addresses.
    pub fn inits<'i>(&self, image: &'i [u8]) -> impl Iterator<Item = u32> + 'i {
        let (at, len) = self.init_array;
        let array = (0..len as usize / 4).filter_map(move |i| u32_at(image, at as usize + 4 * i));
        let base = self.base;
        (self.init.map(|v| base.wrapping_add(v)).into_iter())
            .chain(array)
            .filter(|&a| a != 0 && a != u32::MAX)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const BASE: u32 = 0x3800_0000;

    fn put(f: &mut Vec<u8>, at: usize, words: &[u32]) {
        if f.len() < at + 4 * words.len() {
            f.resize(at + 4 * words.len(), 0);
        }
        for (i, w) in words.iter().enumerate() {
            f[at + 4 * i..at + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
    }

    /// A library as lld lays one out, its file offsets its addresses: page 0 the headers and
    /// tables (read), page 1 code (run), page 2 data (write: the dynamic section, words to
    /// relocate, the initializers). `dynamic` and `rels` replace the usual ones if given.
    fn library(extra_dynamic: &[(u32, u32)], rels: Option<&[(u32, u32)]>) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(b"\x7fELF\x01\x01\x01");
        f.resize(16, 0);
        f.extend_from_slice(&ET_DYN.to_le_bytes());
        f.extend_from_slice(&elf::EM_ARM.to_le_bytes());
        f.extend_from_slice(&1u32.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes()); // entry
        f.extend_from_slice(&52u32.to_le_bytes()); // phoff
        f.extend_from_slice(&0u32.to_le_bytes()); // shoff
        f.extend_from_slice(&0x0500_0400u32.to_le_bytes());
        f.extend_from_slice(&52u16.to_le_bytes());
        f.extend_from_slice(&(elf::PHENTSIZE as u16).to_le_bytes());
        let phdrs: &[(u32, u32, u32, u32, u32)] = &[
            (PT_LOAD, 0, 0x1000, 0x1000, 4),
            (PT_LOAD, 0x1000, 0x10, 0x10, 5),
            (PT_LOAD, 0x2000, 0x100, 0x1100, 6),
            (PT_DYNAMIC, 0x2000, 0x80, 0x80, 6),
        ];
        f.extend_from_slice(&(phdrs.len() as u16).to_le_bytes());
        f.extend_from_slice(&[0; 6]);
        for &(t, at, fs, ms, fl) in phdrs {
            for w in [t, at, at, at, fs, ms, fl, 4] {
                f.extend_from_slice(&w.to_le_bytes());
            }
        }
        // symbols: none, a function, a weak one undefined, a strong one undefined, data
        let strings = b"\0fr_Demo_Plasma_Fill\0weak\0missing\0table\0";
        put(&mut f, 0x100, &[0, 0, 0, 0]);
        put(&mut f, 0x110, &[1, 0x1000, 8, 0x12 | 1 << 16]);
        put(&mut f, 0x120, &[21, 0, 0, 0x20]);
        put(&mut f, 0x130, &[26, 0, 0, 0x10]);
        put(&mut f, 0x140, &[34, 0x2090, 4, 0x11 | 2 << 16]);
        f.resize(0x200, 0);
        f.extend_from_slice(strings);
        put(&mut f, 0x300, &[1, 5, 0, 0, 0, 0, 0]); // DT_HASH: 1 bucket, 5 symbols
        let usual: &[(u32, u32)] = &[
            (0x2080, R_ARM_RELATIVE),
            (0x2084, R_ARM_ABS32 | 1 << 8),
            (0x2088, R_ARM_GLOB_DAT | 1 << 8),
            (0x208c, R_ARM_ABS32 | 2 << 8),
            (0x2098, R_ARM_RELATIVE),
        ];
        let rels = rels.unwrap_or(usual);
        for (i, &(o, info)) in rels.iter().enumerate() {
            put(&mut f, 0x400 + 8 * i, &[o, info]);
        }
        put(&mut f, 0x500, &[0x2094, R_ARM_JUMP_SLOT | 1 << 8]);
        put(&mut f, 0x1000, &[0xe12f_ff1e; 4]); // bx lr
        let mut dynamic = std::vec![
            (DT_SYMTAB, 0x100),
            (DT_SYMENT, 16),
            (DT_STRTAB, 0x200),
            (DT_STRSZ, strings.len() as u32),
            (DT_HASH, 0x300),
            (DT_REL, 0x400),
            (DT_RELSZ, 8 * rels.len() as u32),
            (DT_RELENT, 8),
            (DT_JMPREL, 0x500),
            (DT_PLTRELSZ, 8),
            (DT_PLTREL, DT_REL),
            (DT_INIT_ARRAY, 0x2098),
            (DT_INIT_ARRAYSZ, 4),
        ];
        dynamic.extend_from_slice(extra_dynamic);
        for (i, &(t, v)) in dynamic.iter().chain(&[(DT_NULL, 0)]).enumerate() {
            put(&mut f, 0x2000 + 8 * i, &[t, v]);
        }
        // the words relocated: an address (RELATIVE), the function + 4, its address, a weak + 8;
        // the initializer
        put(&mut f, 0x2080, &[0x1000, 4, 0, 8, 0, 0, 0x1004]);
        f.resize(0x2100, 0);
        f
    }

    fn load(f: &[u8]) -> Result<(Vec<u8>, Loaded), Error> {
        let lib = parse(f)?;
        let mut image = std::vec![0xAAu8; lib.span()];
        let l = lib.load(&mut image, BASE, &|n| (n == "outside").then_some(0x1234))?;
        Ok((image, l))
    }

    fn word(image: &[u8], at: usize) -> u32 {
        u32_at(image, at).unwrap()
    }

    #[test]
    fn loaded_and_relocated() {
        let f = library(&[], None);
        let lib = parse(&f).unwrap();
        assert_eq!(lib.span(), 0x4000);
        let runs: Vec<_> = lib.runs().collect();
        assert_eq!(
            runs,
            [(0, 0x1000, Some(Access::Read)), (0x1000, 0x1000, Some(Access::Run)), (0x2000, 0x2000, Some(Access::Write))]
        );
        let (image, l) = load(&f).unwrap();
        assert_eq!(&image[0x1000..0x1004], &0xe12f_ff1eu32.to_le_bytes());
        assert_eq!(word(&image, 0x2080), BASE + 0x1000, "RELATIVE");
        assert_eq!(word(&image, 0x2084), BASE + 0x1004, "ABS32");
        assert_eq!(word(&image, 0x2088), BASE + 0x1000, "GLOB_DAT");
        assert_eq!(word(&image, 0x208c), 8, "ABS32 of a weak symbol not there");
        assert_eq!(word(&image, 0x2094), BASE + 0x1000, "JUMP_SLOT");
        assert_eq!(word(&image, 0x3000), 0, "bss zeroed");
        let syms: Vec<_> = l.symbols(&image).collect();
        assert_eq!(syms, [("fr_Demo_Plasma_Fill", BASE + 0x1000)], "functions only, defined ones");
        assert_eq!(l.inits(&image).collect::<Vec<_>>(), [BASE + 0x1004]);
    }

    #[test]
    fn resolved_needed_exported() {
        // "missing" found by the loader; "weak" too when it has it; the library it needs
        let f = library(&[(DT_NEEDED, 26)], Some(&[(0x2080, R_ARM_ABS32 | 3 << 8), (0x2084, R_ARM_GLOB_DAT | 2 << 8)]));
        let lib = parse(&f).unwrap();
        let mut image = std::vec![0; lib.span()];
        let l = lib
            .load(&mut image, BASE, &|n| match n {
                "missing" => Some(0x5000_0000),
                "weak" => Some(0x6000_0000),
                _ => None,
            })
            .unwrap();
        assert_eq!(word(&image, 0x2080), 0x5000_1000, "ABS32 of the loader's symbol (+ its addend)");
        assert_eq!(word(&image, 0x2084), 0x6000_0000, "a weak one the loader has");
        assert_eq!(l.needed(&image).collect::<Vec<_>>(), ["missing"]);
        let exports: Vec<_> = l.exports(&image).collect();
        assert_eq!(exports, [("fr_Demo_Plasma_Fill", BASE + 0x1000), ("table", BASE + 0x2090)], "functions and data");
    }

    #[test]
    fn relro_read_only() {
        let mut f = library(&[], None);
        // a GNU_RELRO header over the data's first page
        let n = u16::from_le_bytes([f[44], f[45]]);
        let at = 52 + 32 * n as usize;
        let h: Vec<u8> = [PT_GNU_RELRO, 0x2000, 0x2000, 0x2000, 0x100, 0x1000, 4, 1]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        // (the headers end well before the tables at 0x100)
        f[at..at + 32].copy_from_slice(&h);
        f[44..46].copy_from_slice(&(n + 1).to_le_bytes());
        let lib = parse(&f).unwrap();
        assert_eq!(lib.access(2), Some(Access::Read));
        assert_eq!(lib.access(3), Some(Access::Write));
    }

    #[test]
    fn gnu_hash_counted() {
        // 2 buckets, symbols from 1: chains for 1..5, the last ending at symbol 4
        let mut f = library(&[], None);
        put(&mut f, 0x600, &[2, 1, 1, 6, 0, 1, 3, 0, 0, 0, 1]);
        let mut image = f.clone();
        image.resize(0x4000, 0);
        assert_eq!(gnu_count(&image, 0x600), Some(5));
        // no symbols past the offset
        put(&mut image, 0x600, &[2, 3, 1, 6, 0, 0, 0]);
        assert_eq!(gnu_count(&image, 0x600), Some(3));
        // a chain that never ends: past the image, refused
        put(&mut image, 0x600, &[1, 1, 0, 6, 1]);
        image.truncate(0x614);
        assert_eq!(gnu_count(&image, 0x600), None);
    }

    #[test]
    fn refused() {
        let f = library(&[(DT_TEXTREL, 0)], None);
        assert_eq!(load(&f).unwrap_err(), Error::Unsupported("relocations of its code"));
        let f = library(&[(DT_FLAGS, DF_TEXTREL)], None);
        assert_eq!(load(&f).unwrap_err(), Error::Unsupported("relocations of its code"));
        let f = library(&[(DT_RELA, 0x400)], None);
        assert_eq!(load(&f).unwrap_err(), Error::Unsupported("RELA relocations"));
        // a symbol it doesn't define, not weak: named
        let f = library(&[], Some(&[(0x2080, R_ARM_ABS32 | 3 << 8)]));
        let lib = parse(&f).unwrap();
        let mut image = std::vec![0; lib.span()];
        match lib.load(&mut image, BASE, &|_| None) {
            Err(Error::Undefined(at)) => assert_eq!(name_at(&image, at), Some("missing")),
            r => panic!("{r:?}"),
        }
        let f = library(&[], Some(&[(0x2080, 10)]));
        assert_eq!(load(&f).unwrap_err(), Error::Relocation(10));
        let f = library(&[], Some(&[(0x3ffe, R_ARM_RELATIVE)]));
        assert_eq!(load(&f).unwrap_err(), Error::Malformed, "a word past the span");
        let f = library(&[], Some(&[(0x2080, R_ARM_ABS32 | 99 << 8)]));
        assert_eq!(load(&f).unwrap_err(), Error::Malformed, "no such symbol");
        let f = library(&[(DT_SYMENT, 24)], None);
        assert_eq!(load(&f).unwrap_err(), Error::Malformed);
        // a page written and run: the data's segment flags RWX
        let mut f = library(&[], None);
        let flags = 52 + 2 * 32 + 24;
        f[flags..flags + 4].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(parse(&f).unwrap_err(), Error::WriteAndRun);
        // an executable, not a library
        let mut f = library(&[], None);
        f[16] = 2;
        assert_eq!(parse(&f).unwrap_err(), Error::NotArmLibrary);
        // larger than a library may be
        let mut f = library(&[], None);
        let memsz = 52 + 2 * 32 + 20;
        f[memsz..memsz + 4].copy_from_slice(&(SPAN_MAX as u32).to_le_bytes());
        assert_eq!(parse(&f).unwrap_err(), Error::Size);
    }

    /// The example's library as lld makes it, if it has been built (`fr build
    /// examples/plasma`).
    #[test]
    fn a_real_one() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/plasma/native/target/armv7a-ferrite-ndk/release/libplasma.so");
        let Ok(f) = std::fs::read(path) else {
            return;
        };
        let lib = parse(&f).unwrap();
        let mut image = std::vec![0; lib.span()];
        // (what it uses: the runtime's, and the C library's mix)
        let outside = |n: &str| (crate::native::EXPORTS.contains(&n) || n == "shade_mix").then_some(0x1000);
        let l = lib.load(&mut image, BASE, &outside).unwrap();
        let names: Vec<_> = l.symbols(&image).map(|(n, _)| n).filter(|n| n.starts_with("fr_")).collect();
        assert!(names.contains(&"fr_PlasmaDemo_Native_Fill"), "{names:?}");
        // code runs, nothing both written and run, the relocated data read only after
        let runs: Vec<_> = lib.runs().collect();
        assert!(runs.iter().any(|r| r.2 == Some(Access::Run)), "{runs:?}");
        assert_eq!(runs.iter().map(|r| r.1).sum::<usize>(), lib.span());
    }

    #[test]
    fn every_truncation_and_byte_is_safe() {
        let f = library(&[], None);
        for n in 0..f.len() {
            let _ = load(&f[..n]);
        }
        // every byte of the headers and tables changed (a load either works or is refused)
        for at in (0..0x600).chain(0x2000..0x20a0) {
            for v in [0u8, 0x7f, 0xff] {
                let mut g = f.clone();
                g[at] = v;
                if let Ok((image, l)) = load(&g) {
                    let _ = l.symbols(&image).count();
                    let _ = l.inits(&image).count();
                }
            }
        }
    }
}

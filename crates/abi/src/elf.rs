//! A program's file: a 32-bit little-endian ARM ELF executable (`ET_EXEC`), read without
//! trusting a byte of it. The kernel maps its `PT_LOAD` segments where they say and starts it
//! at its entry; everything else in the file is ignored.

/// Why a file isn't a program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not ELF, or not 32-bit little-endian version 1.
    NotElf,
    /// Not an ARM executable (`ET_EXEC`, `EM_ARM`; a library: `ET_DYN`).
    NotArmExecutable,
    /// A header or segment outside the file, or sizes that don't add up.
    Malformed,
    /// No `PT_LOAD` segment.
    Empty,
}

/// A part of the program to map: `memsz` bytes at `vaddr`, the first `filesz` from the file
/// at `offset`, the rest zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    /// Where it goes in the process.
    pub vaddr: u32,
    /// Its size there.
    pub memsz: u32,
    /// Where its bytes are in the file.
    pub offset: u32,
    /// How many there are (at most `memsz`).
    pub filesz: u32,
    /// `PF_W`.
    pub write: bool,
    /// `PF_X`.
    pub exec: bool,
}

impl Segment {
    /// Its bytes in the file.
    pub fn bytes<'a>(&self, file: &'a [u8]) -> &'a [u8] {
        &file[self.offset as usize..][..self.filesz as usize]
    }
}

/// A checked program.
#[derive(Clone, Copy, Debug)]
pub struct Program<'a> {
    file: &'a [u8],
    /// Where it starts.
    pub entry: u32,
    phoff: usize,
    phnum: usize,
}

pub(crate) const PT_LOAD: u32 = 1;
pub(crate) const PF_X: u32 = 1;
pub(crate) const PF_W: u32 = 2;
const ET_EXEC: u16 = 2;
pub(crate) const EM_ARM: u16 = 40;
pub(crate) const PHENTSIZE: usize = 32;

pub(crate) fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

pub(crate) fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

/// `file`'s ELF identity (32-bit, little-endian, version 1), its type and machine; the program
/// headers' place and count, all inside the file.
pub(crate) fn headers(file: &[u8], kind: u16) -> Result<(usize, usize), Error> {
    if file.len() < 52 || &file[..4] != b"ELF" || file[4] != 1 || file[5] != 1 || file[6] != 1
    {
        return Err(Error::NotElf);
    }
    let m = Error::Malformed;
    if u16_at(file, 16) != Some(kind) || u16_at(file, 18) != Some(EM_ARM) {
        return Err(Error::NotArmExecutable);
    }
    let phoff = u32_at(file, 28).ok_or(m)? as usize;
    let phentsize = u16_at(file, 42).ok_or(m)? as usize;
    let phnum = u16_at(file, 44).ok_or(m)? as usize;
    if phnum > 0 && phentsize != PHENTSIZE {
        return Err(m);
    }
    let end = phnum.checked_mul(PHENTSIZE).and_then(|n| n.checked_add(phoff)).ok_or(m)?;
    if end > file.len() {
        return Err(m);
    }
    Ok((phoff, phnum))
}

/// Program header `i` (of those [`headers`] checked): its type and segment, the segment
/// checked (its bytes in the file, its end in the address space).
pub(crate) fn header(file: &[u8], phoff: usize, i: usize) -> (u32, Result<Segment, Error>) {
    let h = phoff + i * PHENTSIZE;
    let word = |k: usize| u32_at(file, h + 4 * k).expect("in the file: headers checked");
    let s = Segment {
        offset: word(1),
        vaddr: word(2),
        filesz: word(4),
        memsz: word(5),
        write: word(6) & PF_W != 0,
        exec: word(6) & PF_X != 0,
    };
    let in_file = (s.offset as usize).checked_add(s.filesz as usize).is_some_and(|e| e <= file.len());
    let fits = s.vaddr.checked_add(s.memsz).is_some();
    (word(0), if in_file && fits && s.filesz <= s.memsz { Ok(s) } else { Err(Error::Malformed) })
}

/// Reads `file`'s headers: every `PT_LOAD` segment's bytes in the file, its sizes
/// consistent, and at least one.
pub fn parse(file: &[u8]) -> Result<Program<'_>, Error> {
    if file.len() < 52 || &file[..4] != b"\x7fELF" || file[4] != 1 || file[5] != 1 || file[6] != 1
    {
        return Err(Error::NotElf);
    }
    let m = Error::Malformed;
    if u16_at(file, 16) != Some(ET_EXEC) || u16_at(file, 18) != Some(EM_ARM) {
        return Err(Error::NotArmExecutable);
    }
    let entry = u32_at(file, 24).ok_or(m)?;
    let phoff = u32_at(file, 28).ok_or(m)? as usize;
    let phentsize = u16_at(file, 42).ok_or(m)? as usize;
    let phnum = u16_at(file, 44).ok_or(m)? as usize;
    if phnum > 0 && phentsize != PHENTSIZE {
        return Err(m);
    }
    let end = phnum.checked_mul(PHENTSIZE).and_then(|n| n.checked_add(phoff)).ok_or(m)?;
    if end > file.len() {
        return Err(m);
    }
    let p = Program { file, entry, phoff, phnum };
    let mut loads = 0;
    for s in p.segments() {
        s?;
        loads += 1;
    }
    if loads == 0 {
        return Err(Error::Empty);
    }
    Ok(p)
}

impl<'a> Program<'a> {
    /// Its `PT_LOAD` segments, each checked.
    pub fn segments(&self) -> impl Iterator<Item = Result<Segment, Error>> + 'a {
        let (file, phoff) = (self.file, self.phoff);
        (0..self.phnum).filter_map(move |i| match header(file, phoff, i) {
            (PT_LOAD, s) => Some(s),
            _ => None,
        })
    }

    /// The file.
    pub fn file(&self) -> &'a [u8] {
        self.file
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// An ELF header and `segs` program headers (type, offset, vaddr, filesz, memsz, flags),
    /// then `body`.
    fn elf(segs: &[(u32, u32, u32, u32, u32, u32)], body: &[u8]) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(b"\x7fELF\x01\x01\x01");
        f.resize(16, 0);
        f.extend_from_slice(&ET_EXEC.to_le_bytes());
        f.extend_from_slice(&EM_ARM.to_le_bytes());
        f.extend_from_slice(&1u32.to_le_bytes());
        f.extend_from_slice(&0x2000_0000u32.to_le_bytes()); // entry
        f.extend_from_slice(&52u32.to_le_bytes()); // phoff
        f.extend_from_slice(&0u32.to_le_bytes()); // shoff
        f.extend_from_slice(&0x0500_0400u32.to_le_bytes()); // flags
        f.extend_from_slice(&52u16.to_le_bytes());
        f.extend_from_slice(&(PHENTSIZE as u16).to_le_bytes());
        f.extend_from_slice(&(segs.len() as u16).to_le_bytes());
        f.extend_from_slice(&[0; 6]);
        assert_eq!(f.len(), 52);
        for &(t, off, va, fs, ms, fl) in segs {
            for w in [t, off, va, va, fs, ms, fl, 4096] {
                f.extend_from_slice(&w.to_le_bytes());
            }
        }
        f.extend_from_slice(body);
        f
    }

    #[test]
    fn a_program() {
        let off = 52 + 2 * 32;
        let f = elf(&[(PT_LOAD, off, 0x2000_0000, 4, 4, PF_X | 4), (PT_LOAD, off + 4, 0x2000_1000, 4, 64, PF_W | 4)], &[1, 2, 3, 4, 5, 6, 7, 8]);
        let p = parse(&f).unwrap();
        assert_eq!(p.entry, 0x2000_0000);
        let s: Vec<_> = p.segments().map(Result::unwrap).collect();
        assert_eq!(s.len(), 2);
        assert!(s[0].exec && !s[0].write && s[0].bytes(&f) == [1, 2, 3, 4]);
        assert!(s[1].write && !s[1].exec && s[1].memsz == 64 && s[1].bytes(&f) == [5, 6, 7, 8]);
    }

    #[test]
    fn other_headers_ignored() {
        let f = elf(&[(6, 0, 0, 0xFFFF_FFFF, 0, 0), (PT_LOAD, 0, 0x2000_0000, 52, 52, 5)], &[]);
        assert_eq!(parse(&f).unwrap().segments().count(), 1);
    }

    #[test]
    fn refused() {
        assert_eq!(parse(b"\x7fELF").unwrap_err(), Error::NotElf);
        let mut f = elf(&[(PT_LOAD, 0, 0x2000_0000, 4, 4, 5)], &[0; 4]);
        f[4] = 2; // 64-bit
        assert_eq!(parse(&f).unwrap_err(), Error::NotElf);
        let mut f = elf(&[(PT_LOAD, 0, 0x2000_0000, 4, 4, 5)], &[0; 4]);
        f[18] = 3; // x86
        assert_eq!(parse(&f).unwrap_err(), Error::NotArmExecutable);
        let f = elf(&[(PT_LOAD, 0, 0x2000_0000, 10_000, 10_000, 5)], &[]);
        assert_eq!(parse(&f).unwrap_err(), Error::Malformed, "bytes past the file");
        let f = elf(&[(PT_LOAD, 0xFFFF_FFF0, 0x2000_0000, 0x20, 0x20, 5)], &[]);
        assert_eq!(parse(&f).unwrap_err(), Error::Malformed, "offset overflows");
        let f = elf(&[(PT_LOAD, 0, 0x2000_0000, 8, 4, 5)], &[0; 8]);
        assert_eq!(parse(&f).unwrap_err(), Error::Malformed, "filesz over memsz");
        let f = elf(&[(PT_LOAD, 0, 0xFFFF_FF00, 0, 0x200, 5)], &[]);
        assert_eq!(parse(&f).unwrap_err(), Error::Malformed, "vaddr overflows");
        let f = elf(&[], &[]);
        assert_eq!(parse(&f).unwrap_err(), Error::Empty);
        let mut f = elf(&[(PT_LOAD, 0, 0x2000_0000, 4, 4, 5)], &[0; 4]);
        f[44] = 200; // more headers than the file holds
        assert_eq!(parse(&f).unwrap_err(), Error::Malformed);
    }

    #[test]
    fn every_truncation_is_safe() {
        let f = elf(&[(PT_LOAD, 0, 0x2000_0000, 60, 60, 5)], &[7; 8]);
        for n in 0..f.len() {
            let _ = parse(&f[..n]).map(|p| p.segments().count());
        }
    }
}

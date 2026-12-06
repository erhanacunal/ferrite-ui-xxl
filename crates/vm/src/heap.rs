//! The heap: objects in a word arena, reached through a handle table.
//!
//! A handle (u32, 0 = null) indexes `table`, which gives the object's arena
//! offset, so the collector moves objects by rewriting one table entry.
//! Block layout: `[handle, class, slots]` then `slots` words.
//!
//! Collection is precise mark-compact: the caller passes the roots (the
//! reference registers of every frame and the pinned handles), objects are
//! traced through their class's reference-slot bitmap, unmarked handles are
//! freed, and live blocks slide down over the dead ones.

use alloc::vec;
use alloc::vec::Vec;

const HDR: usize = 3;
const FREE: u32 = u32::MAX;

// `slot_bytes` / `copy_bytes` / `write_bytes` read the arena's words as
// bytes in place: a string's text is packed little-endian, four per word.
#[cfg(not(target_endian = "little"))]
compile_error!("the heap reads string text in place: little-endian only");

/// Which slots of an object hold references.
pub enum Refs<'a> {
    None,
    All,
    /// a bit per slot (bits past the object's slots are ignored)
    Bits(&'a [u8]),
}

/// What the collector needs to know about a class.
pub trait Layout {
    fn refs(&self, class: u32) -> Refs<'_>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// arena words in use (live + garbage)
    pub used_words: usize,
    pub arena_words: usize,
    pub live_objects: usize,
    pub collections: u32,
}

pub struct Heap {
    arena: Vec<u32>,
    top: usize,
    table: Vec<u32>,
    free: Vec<u32>,
    limit_words: usize,
    marks: Vec<u64>,
    /// the mark stack, kept between collections
    work: Vec<u32>,
    live: usize,
    collections: u32,
}

impl Heap {
    /// A heap starting at `initial_words` that may grow to `limit_words`.
    pub fn new(initial_words: usize, limit_words: usize) -> Heap {
        Heap {
            arena: vec![0; initial_words.min(limit_words)],
            top: 0,
            table: vec![FREE], // handle 0 = null
            free: Vec::new(),
            limit_words,
            marks: Vec::new(),
            work: Vec::new(),
            live: 0,
            collections: 0,
        }
    }

    /// Where the handle table and the arena are now, and the table's length: compiled code
    /// reads them in place (`aot`), until anything that may move them.
    #[cfg(all(feature = "aot", target_arch = "arm"))]
    pub(crate) fn raw(&self) -> (usize, u32, usize) {
        (
            self.table.as_ptr() as usize,
            self.table.len() as u32,
            self.arena.as_ptr() as usize,
        )
    }

    pub fn stats(&self) -> Stats {
        Stats {
            used_words: self.top,
            arena_words: self.arena.len(),
            live_objects: self.live,
            collections: self.collections,
        }
    }

    /// Room for an object of `slots` words without collecting?
    pub fn fits(&self, slots: usize) -> bool {
        self.top + HDR + slots <= self.arena.len()
    }

    /// Would an object of `slots` words leave the arena more than a
    /// quarter full? After a collection that's live data: marking it again
    /// costs as much per collection, so the arena grows to keep at least
    /// three times as much room as the live data takes.
    pub fn tight(&self, slots: usize) -> bool {
        (self.top + HDR + slots) * 4 > self.arena.len()
    }

    /// Worth collecting while idle: over half the arena in use, so the
    /// next allocation's collection is likely near.
    pub fn idle_worth(&self) -> bool {
        self.top * 2 > self.arena.len()
    }

    /// Grow the arena so `slots` fit; false at the limit.
    pub fn grow_for(&mut self, slots: usize) -> bool {
        let need = self.top + HDR + slots;
        if need > self.limit_words {
            return false;
        }
        let new_len = (self.arena.len() * 2).max(need).min(self.limit_words);
        self.arena.resize(new_len, 0);
        true
    }

    /// Allocate an object with zeroed slots; None when it doesn't fit
    /// (collect or grow first).
    pub fn alloc(&mut self, class: u32, slots: usize) -> Option<u32> {
        if !self.fits(slots) {
            return None;
        }
        let h = match self.free.pop() {
            Some(h) => h,
            None => {
                self.table.push(FREE);
                (self.table.len() - 1) as u32
            }
        };
        let at = self.top;
        // SAFETY: `fits`: the block ends inside the arena.
        unsafe {
            let p = self.arena.as_mut_ptr().add(at);
            *p = h;
            *p.add(1) = class;
            *p.add(2) = slots as u32;
            if slots <= 8 {
                // (an object's few: no call to memset; volatile, or the
                // loop becomes one)
                for i in 0..slots {
                    p.add(HDR + i).write_volatile(0);
                }
            } else {
                core::ptr::write_bytes(p.add(HDR), 0, slots);
            }
        }
        self.top += HDR + slots;
        self.table[h as usize] = at as u32;
        self.live += 1;
        Some(h)
    }

    /// Arena offset of a live object.
    #[inline(always)]
    fn at(&self, h: u32) -> Option<usize> {
        match self.table.get(h as usize) {
            Some(&off) if h != 0 && off != FREE => Some(off as usize),
            _ => None,
        }
    }

    pub fn is_live(&self, h: u32) -> bool {
        self.at(h).is_some()
    }

    #[inline(always)]
    pub fn class_of(&self, h: u32) -> Option<u32> {
        // SAFETY: a live handle's header lies in the arena (as `get`'s)
        self.at(h).map(|at| unsafe { *self.arena.get_unchecked(at + 1) })
    }

    pub fn slots_of(&self, h: u32) -> Option<usize> {
        self.at(h).map(|at| self.arena[at + 2] as usize)
    }

    /// An object's slots.
    pub fn words(&self, h: u32) -> Option<&[u32]> {
        let at = self.at(h)?;
        let n = self.arena[at + 2] as usize;
        Some(&self.arena[at + HDR..at + HDR + n])
    }

    pub fn words_mut(&mut self, h: u32) -> Option<&mut [u32]> {
        let at = self.at(h)?;
        let n = self.arena[at + 2] as usize;
        Some(&mut self.arena[at + HDR..at + HDR + n])
    }

    /// Object `h`'s slots as bytes (each word little-endian).
    pub fn slot_bytes(&self, h: u32) -> Option<&[u8]> {
        let w = self.words(h)?;
        // SAFETY: the words' own memory, read as bytes (u8 has no alignment
        // or validity requirements).
        Some(unsafe { core::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 4) })
    }

    /// Copy `len` bytes of `src`'s slots from byte `from` into another
    /// object `dst`'s slots at byte `to`. False if either range is outside
    /// its object (nothing copied).
    pub fn copy_bytes(&mut self, src: u32, from: usize, dst: u32, to: usize, len: usize) -> bool {
        let (Some(s), Some(d)) = (self.at(src), self.at(dst)) else {
            return false;
        };
        let size = |o: usize| self.arena[o + 2] as usize * 4;
        if src == dst || from + len > size(s) || to + len > size(d) {
            return false;
        }
        let base = self.arena.as_mut_ptr() as *mut u8;
        // SAFETY: both ranges inside the arena (checked against the objects'
        // sizes), in two different objects, so apart.
        unsafe {
            core::ptr::copy_nonoverlapping(
                base.add((s + HDR) * 4 + from),
                base.add((d + HDR) * 4 + to),
                len,
            );
        }
        true
    }

    /// Write `bytes` into `dst`'s slots at byte `to`; false if outside.
    pub fn write_bytes(&mut self, dst: u32, to: usize, bytes: &[u8]) -> bool {
        let Some(d) = self.at(dst) else {
            return false;
        };
        if to + bytes.len() > self.arena[d + 2] as usize * 4 {
            return false;
        }
        let base = self.arena.as_mut_ptr() as *mut u8;
        // SAFETY: inside the object (checked).
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                base.add((d + HDR) * 4 + to),
                bytes.len(),
            );
        }
        true
    }

    /// Slot `slot` of object `h`; None if `h` isn't live or hasn't it.
    #[inline(always)]
    pub fn get(&self, h: u32, slot: usize) -> Option<u32> {
        let at = self.at(h)?;
        // SAFETY: a live handle's block (header and slots) lies in
        // `arena[..top]` (`alloc`, `collect` keep it so), and its slot
        // count is the header's
        unsafe {
            let p = self.arena.as_ptr().add(at);
            (slot < *p.add(2) as usize).then(|| *p.add(HDR + slot))
        }
    }

    /// Sets slot `slot` of object `h`; false if `h` isn't live or hasn't
    /// it.
    #[inline(always)]
    pub fn set(&mut self, h: u32, slot: usize, v: u32) -> bool {
        let Some(at) = self.at(h) else { return false };
        // SAFETY: as `get`'s
        unsafe {
            let p = self.arena.as_mut_ptr().add(at);
            if slot >= *p.add(2) as usize {
                return false;
            }
            *p.add(HDR + slot) = v;
        }
        true
    }

    /// Mark everything reachable from `roots`, free the rest, compact.
    /// Root values that aren't live handles are ignored.
    pub fn collect(&mut self, roots: impl Iterator<Item = u32>, layout: &impl Layout) {
        self.collections += 1;
        self.marks.clear();
        self.marks.resize(self.table.len().div_ceil(64), 0);
        let mut work = core::mem::take(&mut self.work);
        for r in roots {
            self.mark(r, &mut work);
        }
        while let Some(h) = work.pop() {
            let at = self.table[h as usize] as usize;
            let class = self.arena[at + 1];
            let slots = self.arena[at + 2] as usize;
            match layout.refs(class) {
                Refs::None => {}
                Refs::All => {
                    for s in 0..slots {
                        let v = self.arena[at + HDR + s];
                        self.mark(v, &mut work);
                    }
                }
                Refs::Bits(bits) => {
                    for (i, &b) in bits.iter().enumerate() {
                        let mut b = b;
                        while b != 0 {
                            let s = i * 8 + b.trailing_zeros() as usize;
                            b &= b - 1;
                            if s < slots {
                                let v = self.arena[at + HDR + s];
                                self.mark(v, &mut work);
                            }
                        }
                    }
                }
            }
        }
        self.work = work;
        // Every block belongs to a live handle: slide the marked ones down,
        // free the others' handles.
        let (mut read, mut write) = (0, 0);
        while read < self.top {
            let h = self.arena[read];
            let n = HDR + self.arena[read + 2] as usize;
            if self.marked(h) {
                if read != write {
                    self.arena.copy_within(read..read + n, write);
                    self.table[h as usize] = write as u32;
                }
                write += n;
            } else {
                self.table[h as usize] = FREE;
                self.free.push(h);
                self.live -= 1;
            }
            read += n;
        }
        self.top = write;
    }

    fn marked(&self, h: u32) -> bool {
        self.marks[h as usize / 64] & (1 << (h % 64)) != 0
    }

    fn mark(&mut self, h: u32, work: &mut Vec<u32>) {
        if self.at(h).is_some() && !self.marked(h) {
            self.marks[h as usize / 64] |= 1 << (h % 64);
            work.push(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Class 0: slot 0 is a reference, slot 1 an int.
    struct L;
    impl Layout for L {
        fn refs(&self, _class: u32) -> Refs<'_> {
            Refs::Bits(&[1])
        }
    }

    #[test]
    fn collect_keeps_reachable_and_compacts() {
        let mut h = Heap::new(64, 64);
        let a = h.alloc(0, 2).unwrap();
        let garbage = h.alloc(0, 2).unwrap();
        let b = h.alloc(0, 2).unwrap();
        h.set(a, 0, b);
        h.set(b, 1, 42);
        h.set(garbage, 1, 7);
        h.collect([a].into_iter(), &L);
        assert!(h.is_live(a) && h.is_live(b) && !h.is_live(garbage));
        assert_eq!(h.get(b, 1), Some(42));
        assert_eq!(h.get(a, 0), Some(b));
        assert_eq!(h.stats().used_words, 2 * (HDR + 2));
        // the freed handle is reused
        assert_eq!(h.alloc(0, 1), Some(garbage));
    }

    #[test]
    fn cycles_and_bogus_roots() {
        let mut h = Heap::new(64, 64);
        let a = h.alloc(0, 2).unwrap();
        let b = h.alloc(0, 2).unwrap();
        h.set(a, 0, b);
        h.set(b, 0, a);
        h.collect([0, 999, 12345].into_iter(), &L);
        assert_eq!(h.stats().live_objects, 0);
        assert_eq!(h.stats().used_words, 0);
    }

    #[test]
    fn grows_to_the_limit() {
        let mut h = Heap::new(8, 32);
        assert!(h.alloc(0, 4).is_some());
        assert!(h.alloc(0, 4).is_none());
        assert!(h.grow_for(4));
        assert!(h.alloc(0, 4).is_some());
        assert!(!h.grow_for(100));
    }
}

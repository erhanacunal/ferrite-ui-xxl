//! `Ferrite.SharedMemory` (docs/plan.md, step 11; Android's SharedMemory, ashmem): bytes two
//! processes see at once, given by a message (`Process.SendShared`). What holds them is the
//! host's ([`Shares`]): pages the kernel maps into both processes on the board in user mode,
//! a heap allocation here elsewhere ([`HeapMemory`]: within a process, or between the sim's).
//! Reads and writes are atomic bytes (and words, `GetInt` / `SetInt`): another process may
//! write them meanwhile; the program agrees with it on what is where.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

/// The most a region has: 64 MiB.
pub const MEMORY_MAX: usize = 64 * 1024 * 1024;

/// A region's bytes, as the host keeps them.
pub trait Memory: Send + Sync {
    /// Its bytes; their start aligned to 4 (words are read there).
    fn bytes(&self) -> &[AtomicU8];
    /// The host's name for it ([`Shares::send`]'s), if it has one.
    fn id(&self) -> u32 {
        0
    }
}

/// Who makes regions and gives them to other processes (`Vm::shares`); none: [`HeapMemory`],
/// given to the process itself only.
pub trait Shares: Sync {
    /// A region of `len` bytes (whole pages), zeroed.
    fn create(&self, len: usize) -> Option<Arc<dyn Memory>>;
    /// A message for process `to`'s looper with `memory` (writable by it, or not): whether
    /// it was taken.
    fn send(&self, to: u32, what: i32, arg: i32, text: Option<&str>, memory: &Arc<dyn Memory>, writable: bool) -> bool;
}

/// A region in the heap.
pub struct HeapMemory(Box<[AtomicU32]>, usize);

impl HeapMemory {
    pub fn new(len: usize) -> HeapMemory {
        let words: Box<[AtomicU32]> = (0..len.div_ceil(4)).map(|_| AtomicU32::new(0)).collect();
        HeapMemory(words, len)
    }
}

impl Memory for HeapMemory {
    fn bytes(&self) -> &[AtomicU8] {
        // SAFETY: the words' bytes, as many as it has (`len` at most theirs); an AtomicU32
        // is four AtomicU8 (the same size, its alignment the larger).
        unsafe { core::slice::from_raw_parts(self.0.as_ptr().cast::<AtomicU8>(), self.1) }
    }
}

/// A process's view of a region (`Vm::regions`): writable or not.
#[derive(Clone)]
pub struct Region {
    pub memory: Arc<dyn Memory>,
    pub writable: bool,
}

impl Region {
    pub fn len(&self) -> usize {
        self.memory.bytes().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn byte(&self, at: usize) -> Option<u8> {
        self.memory.bytes().get(at).map(|b| b.load(Ordering::Relaxed))
    }

    pub fn set_byte(&self, at: usize, v: u8) -> Option<()> {
        self.memory.bytes().get(at).map(|b| b.store(v, Ordering::Relaxed))
    }

    /// The word at `at` (a multiple of 4).
    pub fn word(&self, at: usize) -> Option<&AtomicU32> {
        let b = self.memory.bytes();
        if !at.is_multiple_of(4) || at.checked_add(4)? > b.len() {
            return None;
        }
        // SAFETY: four bytes within it, aligned (its start is: `Memory::bytes`).
        Some(unsafe { AtomicU32::from_ptr(b[at..].as_ptr().cast::<u32>().cast_mut()) })
    }

    /// `out.len()` bytes from `at`.
    pub fn read(&self, at: usize, out: &mut [u8]) -> Option<()> {
        let b = self.memory.bytes().get(at..at.checked_add(out.len())?)?;
        for (o, b) in out.iter_mut().zip(b) {
            *o = b.load(Ordering::Relaxed);
        }
        Some(())
    }

    /// `data` at `at`.
    pub fn write(&self, at: usize, data: &[u8]) -> Option<()> {
        let b = self.memory.bytes().get(at..at.checked_add(data.len())?)?;
        for (d, b) in data.iter().zip(b) {
            b.store(*d, Ordering::Relaxed);
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_memory() {
        let r = Region { memory: Arc::new(HeapMemory::new(10)), writable: true };
        assert_eq!(r.len(), 10);
        r.set_byte(9, 7).unwrap();
        assert_eq!(r.byte(9), Some(7));
        assert_eq!(r.byte(10), None);
        r.word(4).unwrap().store(0x0403_0201, Ordering::Relaxed);
        let mut b = [0u8; 4];
        r.read(4, &mut b).unwrap();
        assert_eq!(b, [1, 2, 3, 4]);
        assert!(r.word(8).is_none() && r.word(2).is_none());
        assert!(r.write(8, &[1, 2, 3]).is_none());
    }
}

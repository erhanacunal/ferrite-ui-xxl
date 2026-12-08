//! What a process in user mode and the kernel agree on (docs/plan.md, "Processes isolated by
//! the MMU"): where things are in a process's addresses, the calls (`svc #0`), their errors,
//! the page the kernel shares with every process, the programs' format (ELF, [`elf`]), native
//! libraries' ([`dylib`]) and what they and the runtime agree on ([`native`]).
//!
//! # A call
//!
//! The number in r7, the arguments in r0-r5, `svc #0`; the result in r0 (r1 too for 64 bits),
//! every other register as it was. A result below 0 is an error ([`Error`]), as Linux's EABI.

#![no_std]

#[cfg(feature = "msg")]
extern crate alloc;

pub mod dylib;
pub mod elf;
pub mod native;
#[cfg(feature = "msg")]
pub mod binder;
#[cfg(feature = "msg")]
pub mod msg;

/// A page of a process's memory.
pub const PAGE_SIZE: usize = 4096;
/// The user window, where a process's pages are (the HAL's `mmu::USER_START` / `USER_END`).
pub const USER_START: usize = 0x2000_0000;
/// Its end.
pub const USER_END: usize = 0x4000_0000;
/// Where a program's image is linked: the window's start.
pub const IMAGE_START: usize = USER_START;
/// The page the kernel shares with every process, read only ([`Shared`]): the window's last.
pub const SHARED_VA: usize = USER_END - PAGE_SIZE;
/// The stack's top: the stack pointer a program starts with. The page under it is mapped, the
/// one above unmapped (a guard), as is the one under the stack's bottom.
pub const STACK_TOP: usize = 0x3FF0_0000;
/// The stack's size, mapped when the program starts.
pub const STACK_SIZE: usize = 256 * 1024;
/// Where the runtime loads an app's native libraries (`dylib`), one after another: above its
/// heap's addresses (`0x2800_0000` and [`MAP_LIMIT`] more).
pub const LIBRARIES_START: usize = 0x3800_0000;
/// Their end.
pub const LIBRARIES_END: usize = 0x3B00_0000;
/// Where the runtime puts the code it compiles (docs/aot.md): written, then made runnable.
pub const CODE_START: usize = 0x3B00_0000;
/// Its end.
pub const CODE_END: usize = 0x3C00_0000;
/// What a process may map with [`call::MAP`] at most, in all (its threads' stacks count).
pub const MAP_LIMIT: usize = 256 * 1024 * 1024;
/// Where the threads' stacks are ([`call::THREAD`]): thread `t`'s (1 to [`THREADS_MAX`] - 1)
/// in the [`THREAD_SLOT`] bytes from `THREADS_START + t * THREAD_SLOT`, its top the slot's
/// end, the slot's first page never mapped (a guard).
pub const THREADS_START: usize = 0x3C00_0000;
/// A thread's slot: its stack at most this less a page.
pub const THREAD_SLOT: usize = 1 << 20;
/// Threads a process may have at once, its first (0) too.
pub const THREADS_MAX: usize = 32;

/// The calls: their numbers (r7).
pub mod call {
    /// Ends the process: r0 its exit code. Doesn't return.
    pub const EXIT: u32 = 1;
    /// A line (or several) for the log: r0 the bytes' address, r1 their count (at most 4096).
    pub const LOG: u32 = 2;
    /// The time since boot in µs: r0 the low word, r1 the high.
    pub const TIME: u32 = 3;
    /// Waits until the time (µs since boot) r0 (low), r1 (high), or a message.
    pub const SLEEP: u32 = 4;
    /// Lets the others on its core run first.
    pub const YIELD: u32 = 5;
    /// Maps fresh zeroed pages: r0 the address (a page's), r1 the length (whole pages), r2 the
    /// access ([`super::prot`]). None of them may be mapped already.
    pub const MAP: u32 = 6;
    /// Unmaps pages it mapped: r0 the address, r1 the length.
    pub const UNMAP: u32 = 7;
    /// Changes what it may do with its pages: r0 the address, r1 the length, r2 the access.
    /// Made executable, they are the instruction caches' from then on (written data reaches
    /// the code).
    pub const PROTECT: u32 = 8;

    // A VM's process (the runtime, `user/rt`): what `ferrite_vm::System` and `Files` ask, its
    // frames, its mail. An answer of bytes is copied to r2 (r3 bytes there) when it fits; the
    // result is its length either way, and one that didn't fit is kept for [`TAKE`].

    /// A request (`msg::Call`'s bytes): r0, r1 its bytes; its answer (`msg::Answer`).
    pub const CALL: u32 = 9;
    /// The answer kept (the last one that didn't fit): r0 where, r1 its length (as said).
    pub const TAKE: u32 = 10;
    /// A frame (`ferrite_gfx::wire`'s words): r0 where, r1 how many words. One the kernel
    /// refuses ends the process.
    pub const SHOW: u32 = 11;
    /// Its mail since it last asked (`msg::Event::encode_all`'s bytes; none: 0); r0, r1 the
    /// instructions it has run (for the list of processes).
    pub const MAIL: u32 = 12;
    /// What it is to run (`msg::Boot`'s bytes): asked first.
    pub const BOOT: u32 = 13;
    /// The zygote (a runtime whose `BOOT` named no app: the framework linked, nothing of an
    /// app's yet) is ready to be copied: it never returns in it; each copy, an app's process
    /// (docs/plan.md, step 7), returns from it with 0 and asks its own `BOOT`.
    pub const ZYGOTE: u32 = 14;

    // Threads (docs/plan.md, step 11): a process's threads run on both process cores, two at
    // a time (docs/threads.md, step 11; its first only on its own core), taking turns there;
    // a call that waits lets the next run. Its first thread is 0; it ends the
    // process when it ends, as `EXIT` from any thread does. A fault in any ends the process.

    /// A new thread: r0 where it starts, r3 its stack's size (whole pages, at most
    /// [`super::THREAD_SLOT`] less a page; mapped by the kernel at its slot, counted in
    /// [`super::MAP_LIMIT`]), r1 and r2 its r0 and r1 (its `lr` 0: it ends by
    /// [`THREAD_EXIT`]). Its id (1 to [`super::THREADS_MAX`] - 1).
    pub const THREAD: u32 = 15;
    /// Ends the calling thread: r0 its exit code (for [`JOIN`]). Doesn't return. Its stack
    /// unmapped. The first thread's ends the process.
    pub const THREAD_EXIT: u32 = 16;
    /// Waits for thread r0 to end: its exit code. One joiner a thread; not a detached one.
    pub const JOIN: u32 = 17;
    /// Thread r0 forgotten when it ends (never joined).
    pub const DETACH: u32 = 18;
    /// Waits while the word at r0 (aligned) is r1, until [`WAKE`] for it or r2 µs pass
    /// (`u32::MAX`: no time): 0 woken, [`super::Error::Again`] not r1, `TimedOut`.
    pub const WAIT: u32 = 19;
    /// Wakes at most r1 threads waiting at the word at r0: how many.
    pub const WAKE: u32 = 20;
    /// The calling thread's id.
    pub const THREAD_ID: u32 = 21;

    // The network (docs/plan.md, step 11): TCP connections the kernel makes for the process
    // (its DNS too; the app's permission `internet`), the TLS and the HTTP over them the
    // process's own. A call on a connection waits (the thread; the others run) until it is
    // done, or its time (r3 ms; 0: [`super::NET_TIMEOUT_MS`]) has passed: `TimedOut`.

    /// r1 random bytes (at most 256) at r0 (the kernel's pool: TLS's keys).
    pub const RANDOM: u32 = 22;
    /// A connection to the host named at r0 (r1 bytes: a name or an IPv4 address) at port r2:
    /// its number. [`super::Error::NoHost`], `Refused`, `Unreachable`, `NoNetwork`,
    /// `TooMany` ([`super::CONNECTIONS`] a process), `NotPermitted`.
    pub const CONNECT: u32 = 23;
    /// The r2 bytes at r1 (at most [`super::NET_IO`]) sent on connection r0: r2.
    /// [`super::Error::Closed`]: the other side has ended it.
    pub const SEND: u32 = 24;
    /// Some bytes from connection r0 into r1 (at most r2, at most [`super::NET_IO`]): how
    /// many; 0: the other side has ended it.
    pub const RECV: u32 = 25;
    /// Connection r0 ended (what was sent goes first; it doesn't wait).
    pub const CLOSE: u32 = 26;
    /// The process's first thread, if it sleeps (`SLEEP`), woken as its mail would: another
    /// of its threads has something for it.
    pub const POKE: u32 = 27;

    // Shared memory (docs/plan.md, step 11; Android's ashmem): a region of pages the kernel
    // keeps while a process has a handle to it or maps it; given to another process with a
    // message (`msg::Call::SendShared`: a handle in its `msg::Event::Shared`). Its pages are
    // the same in every process that maps it (never copied on a write).

    /// A region of r0 bytes (whole pages, at most [`super::SHARE_MAX`]), zeroed: its handle
    /// (to read and write). Its bytes count in [`super::MAP_LIMIT`] while it has it.
    pub const SHARE_NEW: u32 = 28;
    /// Region r0 mapped at r1 (whole pages, none mapped there; not the threads' slots) with
    /// r2 ([`super::prot`]: `READ`, or `WRITE` if the handle may write). `UNMAP` takes it away.
    pub const SHARE_MAP: u32 = 29;
    /// Handle r0 let go (its mappings stay).
    pub const SHARE_CLOSE: u32 = 30;
}

/// The most a shared region has ([`call::SHARE_NEW`]): 64 MiB.
pub const SHARE_MAX: usize = 64 * 1024 * 1024;
/// The handles to regions a process may have at once.
pub const SHARES_MAX: usize = 64;
/// Where the runtime maps regions ([`call::SHARE_MAP`]): between its program and its heap.
pub const SHARES_START: usize = 0x2200_0000;
/// Their end (the runtime's heap's start).
pub const SHARES_END: usize = 0x2800_0000;

/// A connection's call's time when it gives none ([`call::CONNECT`] ...): 20 s.
pub const NET_TIMEOUT_MS: u32 = 20_000;
/// The most a [`call::SEND`] or [`call::RECV`] moves.
pub const NET_IO: usize = 16 * 1024;
/// The connections a process may have at once.
pub const CONNECTIONS: usize = 4;

/// A page's access for [`call::MAP`] and [`call::PROTECT`]: read always; write or run, never
/// both.
pub mod prot {
    /// Read only.
    pub const READ: u32 = 0;
    /// Read and write.
    pub const WRITE: u32 = 1;
    /// Read and run.
    pub const EXEC: u32 = 2;
}

/// A call's error: its result, below 0 (Linux's numbers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Error {
    /// What its app's permissions don't allow.
    NotPermitted = -1,
    /// [`call::CONNECT`]: no such host (the DNS's answer, or none).
    NoHost = -2,
    /// [`call::WAIT`]: the word isn't what it was to be.
    Again = -11,
    /// Too little memory, or more than the process may have.
    NoMemory = -12,
    /// An address the process can't read (or write, where the call writes).
    Fault = -14,
    /// A page is mapped there already, or isn't where it must be.
    Exists = -17,
    /// An argument out of range.
    Invalid = -22,
    /// No such call.
    NoCall = -38,
    /// [`call::CONNECT`]: more connections than it may have, or than the kernel has.
    TooMany = -24,
    /// No network (no WiFi chip, or not joined to one).
    NoNetwork = -100,
    /// The other side ended the connection.
    Closed = -104,
    /// [`call::WAIT`], a connection's call: the time passed.
    TimedOut = -110,
    /// [`call::CONNECT`]: the host refused it.
    Refused = -111,
    /// [`call::CONNECT`]: no way to the host.
    Unreachable = -113,
}

impl Error {
    /// The error a call's result is, if it is one.
    pub fn of(result: i32) -> Option<Error> {
        Some(match result {
            -1 => Error::NotPermitted,
            -2 => Error::NoHost,
            -11 => Error::Again,
            -12 => Error::NoMemory,
            -14 => Error::Fault,
            -17 => Error::Exists,
            -22 => Error::Invalid,
            -38 => Error::NoCall,
            -24 => Error::TooMany,
            -100 => Error::NoNetwork,
            -104 => Error::Closed,
            -110 => Error::TimedOut,
            -111 => Error::Refused,
            -113 => Error::Unreachable,
            _ => return None,
        })
    }
}

/// The page every process reads at [`SHARED_VA`] and the kernel writes: the clocks, read
/// without a call. Its words change together: `seq` is odd while they change, and changed
/// after; a reader reads again while it was odd or not the same before and after
/// ([`Shared::read`]).
#[repr(C)]
#[derive(Debug, Default)]
pub struct Shared {
    /// Odd while the kernel writes.
    pub seq: u32,
    /// The time from one frame to the next (µs).
    pub frame_us: u32,
    /// When the last vsync began (µs since boot; 0: none known), low word.
    pub vsync_lo: u32,
    /// The high word.
    pub vsync_hi: u32,
    /// The wall clock's offset from the time since boot (µs; since 2000-01-01 UTC, the system's epoch), low word.
    pub wall_lo: u32,
    /// The high word.
    pub wall_hi: u32,
}

/// What [`Shared`] says, read whole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clocks {
    /// The time from one frame to the next (µs).
    pub frame_us: u32,
    /// When the last vsync began (µs since boot; 0: none known).
    pub vsync_us: u64,
    /// The wall clock: the time since boot plus this is µs since 2000-01-01 UTC (the system's epoch, `clock.rs`).
    pub wall_offset_us: i64,
}

impl Shared {
    /// Reads `page`'s words, consistent with each other.
    ///
    /// # Safety
    ///
    /// `page` points at a [`Shared`] that stays mapped.
    pub unsafe fn read(page: *const Shared) -> Clocks {
        use core::ptr::{addr_of, read_volatile};
        use core::sync::atomic::{Ordering, fence};
        loop {
            // SAFETY: the caller's.
            unsafe {
                let seq = read_volatile(addr_of!((*page).seq));
                fence(Ordering::Acquire);
                let c = Clocks {
                    frame_us: read_volatile(addr_of!((*page).frame_us)),
                    vsync_us: u64::from(read_volatile(addr_of!((*page).vsync_lo)))
                        | u64::from(read_volatile(addr_of!((*page).vsync_hi))) << 32,
                    wall_offset_us: (u64::from(read_volatile(addr_of!((*page).wall_lo)))
                        | u64::from(read_volatile(addr_of!((*page).wall_hi))) << 32)
                        as i64,
                };
                fence(Ordering::Acquire);
                if seq & 1 == 0 && read_volatile(addr_of!((*page).seq)) == seq {
                    return c;
                }
            }
        }
    }

    /// Writes `c` into `page`. One writer at a time.
    ///
    /// # Safety
    ///
    /// `page` points at a [`Shared`] only this writes.
    pub unsafe fn write(page: *mut Shared, c: Clocks) {
        use core::ptr::{addr_of, addr_of_mut, read_volatile, write_volatile};
        use core::sync::atomic::{Ordering, fence};
        // SAFETY: the caller's.
        unsafe {
            let seq = read_volatile(addr_of!((*page).seq)) | 1;
            write_volatile(addr_of_mut!((*page).seq), seq);
            fence(Ordering::Release);
            write_volatile(addr_of_mut!((*page).frame_us), c.frame_us);
            write_volatile(addr_of_mut!((*page).vsync_lo), c.vsync_us as u32);
            write_volatile(addr_of_mut!((*page).vsync_hi), (c.vsync_us >> 32) as u32);
            write_volatile(addr_of_mut!((*page).wall_lo), c.wall_offset_us as u32);
            write_volatile(addr_of_mut!((*page).wall_hi), (c.wall_offset_us as u64 >> 32) as u32);
            fence(Ordering::Release);
            write_volatile(addr_of_mut!((*page).seq), seq.wrapping_add(1));
        }
    }
}

const _: () = assert!(size_of::<Shared>() <= PAGE_SIZE);
const _: () = assert!(LIBRARIES_END <= THREADS_START);
const _: () = assert!(THREADS_START + THREADS_MAX * THREAD_SLOT <= STACK_TOP - STACK_SIZE - PAGE_SIZE);
const _: () = assert!(STACK_TOP + PAGE_SIZE <= SHARED_VA && STACK_TOP - STACK_SIZE > USER_START);
const _: () = assert!(STACK_TOP.is_multiple_of(PAGE_SIZE) && STACK_SIZE.is_multiple_of(PAGE_SIZE));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_round_trip() {
        let mut s = Shared::default();
        let c = Clocks { frame_us: 16_667, vsync_us: 0x1_2345_6789, wall_offset_us: -5 };
        // SAFETY: a local page.
        unsafe { Shared::write(&mut s, c) };
        assert_eq!(s.seq % 2, 0);
        // SAFETY: as above.
        assert_eq!(unsafe { Shared::read(&s) }, c);
    }

    #[test]
    fn errors() {
        use Error::*;
        let all = [
            NotPermitted, NoHost, Again, NoMemory, Fault, Exists, Invalid, TooMany, NoCall, NoNetwork, Closed,
            TimedOut, Refused, Unreachable,
        ];
        for e in all {
            assert_eq!(Error::of(e as i32), Some(e));
        }
        assert_eq!(Error::of(0), None);
    }

}

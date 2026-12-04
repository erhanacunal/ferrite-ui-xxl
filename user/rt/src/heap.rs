//! The runtime's allocator: TLSF (`rlsf`, as the kernel's) over pages the process maps
//! ([`ferrite_sys::map`]) from [`START`] up, a piece at a time as it needs them. Its natives'
//! threads allocate too (they take turns, but one may be stopped in the middle): a lock
//! ([`Lock`]: a futex's, no call while nobody waits).

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::{self, NonNull};

use ferrite_sys::abi::{MAP_LIMIT, PAGE_SIZE, prot};
use ferrite_sys::thread::Lock;

type Pool = rlsf::Tlsf<'static, u32, u32, 26, 32>;

/// Where the heap's pages go: above the program's image, below the stack.
pub const START: usize = 0x2800_0000;
/// A piece mapped at a time (a larger block: its size).
const PIECE: usize = 4 << 20;

struct Heap {
    pool: Pool,
    /// where the next piece goes
    next: usize,
}

pub struct Allocator(UnsafeCell<Heap>, Lock);

// SAFETY: the heap is touched under the lock only.
unsafe impl Sync for Allocator {}

#[global_allocator]
static HEAP: Allocator = Allocator(UnsafeCell::new(Heap { pool: Pool::new(), next: START }), Lock::new());

impl Heap {
    /// A piece mapped and given to the pool, big enough for `layout`.
    fn grow(&mut self, layout: Layout) -> bool {
        // (TLSF looks for a block in the next size class up, up to 1/32 larger than asked: a
        // piece just as large would never be found; the block's header and alignment besides)
        let size = layout.size();
        let need = size.saturating_add(size / 16).saturating_add(layout.align()).saturating_add(256);
        let len = need.max(PIECE).next_multiple_of(PAGE_SIZE);
        if self.next + len > START + MAP_LIMIT || ferrite_sys::map(self.next, len, prot::WRITE).is_err() {
            return false;
        }
        let block = ptr::slice_from_raw_parts_mut(self.next as *mut u8, len);
        self.next += len;
        // SAFETY: pages just mapped, this heap's alone.
        unsafe { self.pool.insert_free_block_ptr(NonNull::new(block).unwrap()) }.is_some()
    }
}

// SAFETY: TLSF's blocks, of the layouts asked; `Sync` above.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.1.lock();
        // SAFETY: under the lock.
        let h = unsafe { &mut *self.0.get() };
        // (one piece at most a request: it is large enough)
        let p = match h.pool.allocate(layout) {
            Some(p) => p.as_ptr(),
            None if !h.grow(layout) => ptr::null_mut(),
            None => h.pool.allocate(layout).map_or(ptr::null_mut(), |p| p.as_ptr()),
        };
        self.1.unlock();
        p
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        self.1.lock();
        // SAFETY: under the lock; `block` one of its blocks with this alignment.
        unsafe { (*self.0.get()).pool.deallocate(NonNull::new_unchecked(block), layout.align()) };
        self.1.unlock();
    }
}

/// Bytes of pages the heap has mapped.
pub fn mapped() -> usize {
    HEAP.1.lock();
    // SAFETY: under the lock.
    let n = unsafe { (*HEAP.0.get()).next - START };
    HEAP.1.unlock();
    n
}

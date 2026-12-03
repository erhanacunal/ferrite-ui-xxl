//! The runtime's allocator: TLSF (`rlsf`, as the kernel's) over pages the process maps
//! ([`ferrite_sys::map`]) from [`START`] up, a piece at a time as it needs them. One thread:
//! nothing to lock.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::{self, NonNull};

use ferrite_sys::abi::{MAP_LIMIT, PAGE_SIZE, prot};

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

pub struct Allocator(UnsafeCell<Heap>);

// SAFETY: a process of one thread, no interrupts in user mode: never two at once.
unsafe impl Sync for Allocator {}

#[global_allocator]
static HEAP: Allocator = Allocator(UnsafeCell::new(Heap { pool: Pool::new(), next: START }));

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
        // SAFETY: one at a time (`Sync`'s reason).
        let h = unsafe { &mut *self.0.get() };
        // (one piece at most a request: it is large enough)
        if let Some(p) = h.pool.allocate(layout) {
            return p.as_ptr();
        }
        if !h.grow(layout) {
            return ptr::null_mut();
        }
        h.pool.allocate(layout).map_or(ptr::null_mut(), |p| p.as_ptr())
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        // SAFETY: as `alloc`'s; `block` one of its blocks with this alignment.
        unsafe { (*self.0.get()).pool.deallocate(NonNull::new_unchecked(block), layout.align()) };
    }
}

/// Bytes of pages the heap has mapped.
pub fn mapped() -> usize {
    // SAFETY: as `alloc`'s.
    unsafe { (*HEAP.0.get()).next - START }
}

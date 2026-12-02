//! A window's pixels as the CPU draws them and the FIMD scans them: the
//! tablet HAL's `display::Framebuffer` (the shared `display` uses its
//! calls), for the phone's MMU. Uncached when the buffer is where the MMU's
//! uncached view of DRAM reaches (its first GiB) and on whole cache lines:
//! what the CPU writes is in DRAM after a barrier. Else cached, written
//! out by a flush.

use core::mem::{size_of, size_of_val};

use exynos_5410_rs::mmu;

/// The data cache's line (the A15's 64 bytes).
const DCACHE_LINE: usize = 64;

#[derive(Debug)]
pub struct Framebuffer {
    pixels: &'static mut [u32],
    width: usize,
    height: usize,
    /// the address of the uncached view of `pixels`; 0 when cached
    uncached: usize,
}

impl Framebuffer {
    /// Wraps a buffer of at least `width * height` pixels (`None` if it is
    /// smaller), uncached if it can be. What the caches hold of it is
    /// written out first, then dropped.
    pub fn new(pixels: &'static mut [u32], width: usize, height: usize) -> Option<Self> {
        if pixels.len() < width.checked_mul(height)? {
            return None;
        }
        let mut buffer = Self { pixels, width, height, uncached: 0 };
        let (start, len) = (buffer.address(), size_of_val(buffer.pixels));
        let whole_lines = start % DCACHE_LINE == 0 && len % DCACHE_LINE == 0;
        let reachable = mmu::is_enabled() && mmu::uncached(start + len - 1).is_some();
        // (cached too: the zeroes of its allocation, dirty lines, would land
        // later over what the GPU draws there, measured: black lines of 16
        // pixels)
        mmu::flush_dcache_range(start, len);
        if let (true, true, Some(uncached)) = (whole_lines, reachable, mmu::uncached(start)) {
            buffer.uncached = uncached;
        }
        Some(buffer)
    }

    /// Whether the CPU draws through the uncached view.
    pub const fn is_uncached(&self) -> bool {
        self.uncached != 0
    }

    pub const fn width(&self) -> usize {
        self.width
    }

    pub const fn height(&self) -> usize {
        self.height
    }

    /// Where the pixels start (identity-mapped: physical).
    pub fn address(&self) -> usize {
        self.pixels.as_ptr() as usize
    }

    /// Bytes from one line to the next.
    pub const fn stride(&self) -> usize {
        self.width * size_of::<u32>()
    }

    /// The pixels, line after line, as DRAM (uncached) or the caches
    /// (cached) have them.
    pub fn pixels(&self) -> &[u32] {
        if self.is_uncached() {
            // SAFETY: the uncached view of the buffer, which `new` checked
            // it covers, while `self` is borrowed; nothing writes through
            // the CPU meanwhile.
            unsafe { core::slice::from_raw_parts(self.uncached as *const u32, self.width * self.height) }
        } else {
            &self.pixels[..self.width * self.height]
        }
    }

    /// `count` pixels of line `row` from column `x`, the way the CPU draws
    /// them; the caller keeps them inside the buffer.
    fn span(&mut self, row: usize, x: usize, count: usize) -> &mut [u32] {
        let start = row * self.width + x;
        if self.is_uncached() {
            // SAFETY: inside the buffer (the caller), in its uncached view,
            // while `self` is borrowed mutably; the cached view has no
            // dirty line there (`new`) and isn't written through.
            unsafe { core::slice::from_raw_parts_mut((self.uncached as *mut u32).add(start), count) }
        } else {
            &mut self.pixels[start..start + count]
        }
    }

    /// `pixels` into line `y` from column `x`, clipped to the buffer.
    pub fn write_span(&mut self, x: usize, y: usize, pixels: &[u32]) {
        if y >= self.height || x >= self.width {
            return;
        }
        let count = pixels.len().min(self.width - x);
        self.span(y, x, count).copy_from_slice(&pixels[..count]);
    }

    /// Fills a rectangle, clipped to the buffer.
    pub fn fill_rect(&mut self, x: usize, y: usize, width: usize, height: usize, color: u32) {
        let right = x.saturating_add(width).min(self.width);
        let bottom = y.saturating_add(height).min(self.height);
        if x >= right {
            return;
        }
        for row in y..bottom {
            self.span(row, x, right - x).fill(color);
        }
    }

    /// The whole buffer out to DRAM, where the FIMD reads it, and out of
    /// the caches (cached: the GPU may draw there next, the CPU then reads
    /// what it drew, not old lines).
    pub fn flush(&self) {
        if self.is_uncached() {
            // SAFETY: a barrier; it touches no memory or register.
            unsafe { core::arch::asm!("dsb", options(nostack, preserves_flags)) };
        } else {
            mmu::flush_dcache_range(self.address(), self.stride() * self.height);
        }
    }
}

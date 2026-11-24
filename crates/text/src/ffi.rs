//! `c/ferrite_ft.c`'s calls, and the memory FreeType gets (`c/ftsystem.c`
//! calls the `ferrite_ft_*` allocation functions here).

use alloc::vec::Vec;
use core::alloc::Layout;
use core::ffi::{c_int, c_long, c_uint, c_void};

use crate::{Glyph, Metrics};

#[repr(C)]
struct RawGlyph {
    width: c_int,
    rows: c_int,
    pitch: c_int,
    left: c_int,
    top: c_int,
    advance: c_int,
    buffer: *const u8,
}

unsafe extern "C" {
    fn ferrite_ft_init() -> c_int;
    fn ferrite_ft_face(data: *const u8, size: c_long, face: *mut *mut c_void) -> c_int;
    fn ferrite_ft_size(face: *mut c_void, px: c_int) -> c_int;
    fn ferrite_ft_metrics(face: *mut c_void, asc: *mut c_int, desc: *mut c_int, height: *mut c_int);
    fn ferrite_ft_index(face: *mut c_void, cp: c_uint) -> c_uint;
    fn ferrite_ft_glyph(
        face: *mut c_void,
        index: c_uint,
        render: c_int,
        out: *mut RawGlyph,
    ) -> c_int;
}

/// An open face (never closed: the engine keeps it).
pub struct Face(*mut c_void);

// SAFETY: used only under the engine's lock.
unsafe impl Send for Face {}

impl Face {
    /// `data` must live as long as the face: it is read in place.
    pub fn open(data: &'static [u8]) -> Option<Face> {
        let mut face = core::ptr::null_mut();
        // SAFETY: FreeType's init and a face from memory that outlives it;
        // the engine's lock keeps calls one at a time.
        let ok = unsafe {
            ferrite_ft_init() == 0
                && ferrite_ft_face(data.as_ptr(), data.len() as c_long, &mut face) == 0
        };
        (ok && !face.is_null()).then_some(Face(face))
    }

    pub fn set_size(&self, px: u16) -> Result<(), ()> {
        // SAFETY: an open face.
        match unsafe { ferrite_ft_size(self.0, px as c_int) } {
            0 => Ok(()),
            _ => Err(()),
        }
    }

    pub fn metrics(&self) -> Metrics {
        let (mut a, mut d, mut h) = (0, 0, 0);
        // SAFETY: an open face with a size set.
        unsafe { ferrite_ft_metrics(self.0, &mut a, &mut d, &mut h) };
        let px = |v: c_int| (v + 32) >> 6;
        Metrics {
            ascent: px(a),
            descent: px(d),
            line_height: px(h),
        }
    }

    /// `ch` rendered at the size set.
    pub fn render(&self, ch: char) -> Option<Glyph> {
        let mut g = RawGlyph {
            width: 0,
            rows: 0,
            pitch: 0,
            left: 0,
            top: 0,
            advance: 0,
            buffer: core::ptr::null(),
        };
        // SAFETY: an open face; `g` is written by the call; its buffer is
        // FreeType's glyph slot, valid until the next load, copied below.
        unsafe {
            let index = ferrite_ft_index(self.0, ch as c_uint);
            if ferrite_ft_glyph(self.0, index, 1, &mut g) != 0 {
                return None;
            }
            let (w, rows) = (g.width.max(0) as usize, g.rows.max(0) as usize);
            let mut coverage = Vec::with_capacity(w * rows);
            if !g.buffer.is_null() {
                for r in 0..rows {
                    let line = g.buffer.offset(r as isize * g.pitch as isize);
                    coverage.extend_from_slice(core::slice::from_raw_parts(line, w));
                }
            }
            Some(Glyph {
                width: w as u16,
                rows: if coverage.is_empty() { 0 } else { rows as u16 },
                left: g.left as i16,
                top: g.top as i16,
                advance: g.advance,
                coverage,
            })
        }
    }
}

/// Bytes kept before each block: its size, so `free` knows the layout.
const HEAD: usize = 8;

fn layout(size: usize) -> Option<Layout> {
    Layout::from_size_align(size.checked_add(HEAD)?, 8).ok()
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_ft_alloc(size: c_long) -> *mut c_void {
    let Some(l) = layout(size.max(0) as usize) else {
        return core::ptr::null_mut();
    };
    // SAFETY: a non-zero layout; the size is written in front of the block,
    // FreeType gets what follows. FreeType expects zeroed memory.
    unsafe {
        let p = alloc::alloc::alloc_zeroed(l);
        if p.is_null() {
            return p.cast();
        }
        (p as *mut usize).write(size as usize);
        p.add(HEAD).cast()
    }
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_ft_free(block: *mut c_void) {
    if block.is_null() {
        return;
    }
    // SAFETY: a block from `ferrite_ft_alloc` / `_realloc`: its head holds
    // the size it was made with.
    unsafe {
        let p = (block as *mut u8).sub(HEAD);
        let size = (p as *const usize).read();
        alloc::alloc::dealloc(p, layout(size).unwrap());
    }
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_ft_realloc(block: *mut c_void, _cur: c_long, new: c_long) -> *mut c_void {
    if block.is_null() {
        return ferrite_ft_alloc(new);
    }
    let new = new.max(0) as usize;
    // SAFETY: as `ferrite_ft_free`; the head is updated to the new size.
    unsafe {
        let p = (block as *mut u8).sub(HEAD);
        let size = (p as *const usize).read();
        let q = alloc::alloc::realloc(p, layout(size).unwrap(), new + HEAD);
        if q.is_null() {
            return q.cast();
        }
        (q as *mut usize).write(new);
        if new > size {
            // FreeType's FT_REALLOC zeroes the new part itself
        }
        q.add(HEAD).cast()
    }
}

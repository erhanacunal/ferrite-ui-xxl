//! What a host's native method may do with the heap during its call ([`crate::Host::call`]:
//! the runtime's native libraries, docs/plan.md "Native libraries", JNI's `Get*ArrayElements`,
//! `NewStringUTF`): read and write arrays and strings in place, and make new ones.
//!
//! Nothing here collects, so a handle a host's call is given or makes stays valid until it
//! returns, unless the call runs the VM again (`Host::call_vm`, `Vm::invoke`: it may collect;
//! what the call holds then must be kept, `Vm::keep`). An object stays where it is until the
//! call allocates or runs the VM: the arena may grow, a collection slides objects down, and
//! then every object moves. A host that hands out an object's place keeps that in mind.

use crate::builtin;
use crate::heap::Heap;

/// An int, float, bool or char array's elements (`ARRAY_PRIM`: a word each), in place.
pub fn words(heap: &mut Heap, h: u32) -> Option<&mut [u32]> {
    if heap.class_of(h)? != builtin::ARRAY_PRIM {
        return None;
    }
    heap.words_mut(h)
}

/// A byte array's bytes, in place.
pub fn bytes(heap: &mut Heap, h: u32) -> Option<&mut [u8]> {
    if heap.class_of(h)? != builtin::ARRAY_BYTE {
        return None;
    }
    let w = heap.words_mut(h)?;
    let n = *w.first()? as usize;
    let body = w.get_mut(1..)?;
    if n > body.len() * 4 {
        return None;
    }
    // SAFETY: the words as bytes (any bit pattern is a byte; a u8's alignment is 1), the same
    // memory borrowed as long; little-endian (heap.rs refuses others), as the VM packs them.
    Some(unsafe { core::slice::from_raw_parts_mut(body.as_mut_ptr().cast::<u8>(), n) })
}

/// A string's text, in place.
pub fn text(heap: &Heap, h: u32) -> Option<&str> {
    if heap.class_of(h)? != builtin::STRING {
        return None;
    }
    let all = heap.slot_bytes(h)?;
    let n = u32::from_le_bytes(all.get(..4)?.try_into().ok()?) as usize;
    let at = builtin::STRING_HEADER * 4;
    core::str::from_utf8(all.get(at..at.checked_add(n)?)?).ok()
}

/// An array's length (of any kind), or a string's in chars.
pub fn length(heap: &Heap, h: u32) -> Option<usize> {
    match heap.class_of(h)? {
        builtin::ARRAY_PRIM | builtin::ARRAY_REF => heap.slots_of(h),
        builtin::ARRAY_BYTE => {
            let n = heap.get(h, 0)? as usize;
            (n.div_ceil(4) < heap.slots_of(h)?).then_some(n)
        }
        builtin::STRING => heap.get(h, 1).map(|c| c as usize),
        _ => None,
    }
}

/// An object of `slots` zeroed words: the arena grown if it must be, never collected. None:
/// past the heap's limit.
fn alloc(heap: &mut Heap, class: u32, slots: usize) -> Option<u32> {
    if !heap.fits(slots) && !heap.grow_for(slots) {
        return None;
    }
    heap.alloc(class, slots)
}

/// A new string of `text`.
pub fn new_string(heap: &mut Heap, text: &str) -> Option<u32> {
    let b = text.as_bytes();
    let h = alloc(heap, builtin::STRING, builtin::STRING_HEADER + b.len().div_ceil(4))?;
    heap.set(h, 0, b.len() as u32);
    heap.set(h, 1, text.chars().count() as u32);
    if !heap.write_bytes(h, builtin::STRING_HEADER * 4, b) {
        return None;
    }
    Some(h)
}

/// A new array of `n` zero words (an `int[]`, `float[]`, ...).
pub fn new_words(heap: &mut Heap, n: usize) -> Option<u32> {
    alloc(heap, builtin::ARRAY_PRIM, n)
}

/// A new byte array of `n` zeros.
pub fn new_bytes(heap: &mut Heap, n: usize) -> Option<u32> {
    let h = alloc(heap, builtin::ARRAY_BYTE, 1 + n.div_ceil(4))?;
    heap.set(h, 0, n as u32);
    Some(h)
}

/// A new array of `n` null references (an `object[]`, `string[]`, ...).
pub fn new_refs(heap: &mut Heap, n: usize) -> Option<u32> {
    alloc(heap, builtin::ARRAY_REF, n)
}

/// Element `i` of an array of references.
pub fn element(heap: &Heap, h: u32, i: usize) -> Option<u32> {
    if heap.class_of(h)? != builtin::ARRAY_REF {
        return None;
    }
    heap.get(h, i)
}

/// Element `i` of an array of references set to `v` (null or a live handle): false if not.
pub fn set_element(heap: &mut Heap, h: u32, i: usize, v: u32) -> bool {
    if heap.class_of(h) != Some(builtin::ARRAY_REF) || (v != 0 && !heap.is_live(v)) {
        return false;
    }
    heap.set(h, i, v)
}

/// A new object of class `class` (`slots` words, as the program says it has), its fields
/// zeroed (no constructor run).
pub fn new_object(heap: &mut Heap, class: u32, slots: usize) -> Option<u32> {
    alloc(heap, class, slots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_place() {
        let mut heap = Heap::new(8, 1 << 16);
        let s = new_string(&mut heap, "héllo").unwrap();
        assert_eq!(text(&heap, s), Some("héllo"));
        assert_eq!(length(&heap, s), Some(5));
        assert_eq!(crate::read_str(&heap, s).as_deref(), Some("héllo"));
        let w = new_words(&mut heap, 3).unwrap();
        words(&mut heap, w).unwrap()[2] = 7;
        assert_eq!(heap.get(w, 2), Some(7));
        assert_eq!(length(&heap, w), Some(3));
        let b = new_bytes(&mut heap, 5).unwrap();
        bytes(&mut heap, b).unwrap()[4] = 9;
        assert_eq!(bytes(&mut heap, b).unwrap(), [0, 0, 0, 0, 9]);
        assert_eq!(length(&heap, b), Some(5));
        // not what each asks for
        assert!(words(&mut heap, b).is_none() && bytes(&mut heap, w).is_none() && text(&heap, w).is_none());
        assert!(words(&mut heap, 0).is_none() && length(&heap, 999).is_none());
        let r = new_refs(&mut heap, 2).unwrap();
        assert!(set_element(&mut heap, r, 1, s) && element(&heap, r, 1) == Some(s));
        assert!(!set_element(&mut heap, r, 2, s) && !set_element(&mut heap, r, 0, 999) && !set_element(&mut heap, w, 0, s));
        assert_eq!(length(&heap, r), Some(2));
        // the limit
        assert!(new_words(&mut heap, 1 << 20).is_none());
    }
}

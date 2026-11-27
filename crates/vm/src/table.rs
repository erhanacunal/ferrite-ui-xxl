//! A table of a program (its methods, classes, literals): a shared base
//! (`Base`, the framework linked once for every process) and what the
//! process adds after it. Indices go on from the base's, so an index means
//! the same in every process on that base. A base entry changed in one
//! process (`get_mut`, copy-on-write) is that process's copy; the base
//! never changes.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::{Index, IndexMut};

/// No copy of a base entry (`Table::patch`).
const SHARED: u32 = u32::MAX;

pub struct Table<T> {
    base: Arc<[T]>,
    own: Vec<T>,
    /// per base entry: its index in `copies`, or `SHARED` (empty: none
    /// copied)
    patch: Vec<u32>,
    copies: Vec<T>,
    /// every entry's place, while nothing changes (`seal`; emptied by
    /// anything that may move one): the interpreter's one read
    flat: Vec<*const T>,
}

// SAFETY: `flat` points only into what the table owns (its `Arc`, its
// vectors), read through `&self` like the rest.
unsafe impl<T: Send + Sync> Send for Table<T> {}
unsafe impl<T: Sync> Sync for Table<T> {}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Table {
            base: Arc::from(Vec::new()),
            own: Vec::new(),
            patch: Vec::new(),
            copies: Vec::new(),
            flat: Vec::new(),
        }
    }
}

impl<T> Table<T> {
    /// On top of `base`, nothing of its own yet.
    pub fn on(base: &Arc<[T]>) -> Self {
        Table {
            base: base.clone(),
            ..Table::default()
        }
    }

    /// The whole table as a base (nothing of it copied: a table of its own
    /// only, `Base::new`).
    pub(crate) fn into_base(self) -> Arc<[T]> {
        debug_assert!(self.base.is_empty() && self.copies.is_empty());
        Arc::from(self.own)
    }

    pub fn len(&self) -> usize {
        self.base.len() + self.own.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Where the process's own entries start.
    pub fn shared(&self) -> usize {
        self.base.len()
    }

    /// Base entries this process has its own copy of.
    pub fn copied(&self) -> usize {
        self.copies.len()
    }

    #[inline(always)]
    pub fn get(&self, i: usize) -> Option<&T> {
        let n = self.base.len();
        if i < n {
            Some(self.base_entry(i))
        } else {
            self.own.get(i - n)
        }
    }

    /// # Safety
    /// `i < self.len()`.
    #[inline(always)]
    pub unsafe fn get_unchecked(&self, i: usize) -> &T {
        let n = self.base.len();
        if i < n {
            self.base_entry(i)
        } else {
            unsafe { self.own.get_unchecked(i - n) }
        }
    }

    #[inline(always)]
    fn base_entry(&self, i: usize) -> &T {
        if !self.patch.is_empty() {
            let k = self.patch[i];
            if k != SHARED {
                return &self.copies[k as usize];
            }
        }
        &self.base[i]
    }

    /// Every entry's place kept for `sealed` (until the table changes).
    pub fn seal(&mut self) {
        let flat: Vec<*const T> = (0..self.len()).map(|i| self.get(i).unwrap() as *const T).collect();
        self.flat = flat;
    }

    /// Entry `i` by one read once `seal`ed (else as `get_unchecked`).
    ///
    /// # Safety
    /// `i < self.len()`.
    #[inline(always)]
    pub unsafe fn sealed(&self, i: usize) -> &T {
        match self.flat.get(i) {
            // SAFETY: a place `seal` took; nothing moved since (all that
            // could empties `flat`)
            Some(&p) => unsafe { &*p },
            None => unsafe { self.get_unchecked(i) },
        }
    }

    pub fn push(&mut self, x: T) {
        self.flat.clear();
        self.own.push(x);
    }

    /// Drop own entries from `len` on (never the base's).
    pub fn truncate(&mut self, len: usize) {
        self.flat.clear();
        self.own.truncate(len.saturating_sub(self.base.len()));
    }

    pub fn last(&self) -> Option<&T> {
        match self.own.last() {
            Some(x) => Some(x),
            None => self.len().checked_sub(1).map(|i| &self[i]),
        }
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> + ExactSizeIterator {
        (0..self.len()).map(move |i| &self[i])
    }

    /// The process's own entries.
    pub fn own_mut(&mut self) -> &mut [T] {
        self.flat.clear();
        &mut self.own
    }
}

impl<T: Clone> Table<T> {
    /// Entry `i` to change: a base entry is copied first (this process's
    /// from then on).
    pub fn get_mut(&mut self, i: usize) -> Option<&mut T> {
        self.flat.clear();
        let n = self.base.len();
        if i >= n {
            return self.own.get_mut(i - n);
        }
        if self.patch.is_empty() {
            self.patch = alloc::vec![SHARED; n];
        }
        if self.patch[i] == SHARED {
            self.patch[i] = self.copies.len() as u32;
            self.copies.push(self.base[i].clone());
        }
        Some(&mut self.copies[self.patch[i] as usize])
    }
}

impl<T> Index<usize> for Table<T> {
    type Output = T;
    #[inline(always)]
    fn index(&self, i: usize) -> &T {
        self.get(i).expect("table index")
    }
}

impl<T: Clone> IndexMut<usize> for Table<T> {
    fn index_mut(&mut self, i: usize) -> &mut T {
        self.get_mut(i).expect("table index")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_own_and_copies() {
        let mut t: Table<u32> = Table::default();
        t.push(1);
        t.push(2);
        let base = t.into_base();
        let mut a = Table::on(&base);
        let b = Table::on(&base);
        a.push(3);
        assert_eq!(a.len(), 3);
        assert_eq!((a[0], a[2]), (1, 3));
        a[1] = 20;
        assert_eq!((a[1], b[1], base[1]), (20, 2, 2));
        assert_eq!(a.copied(), 1);
        a.truncate(2);
        assert_eq!(a.iter().copied().collect::<Vec<_>>(), [1, 20]);
        a.seal();
        assert_eq!(unsafe { (*a.sealed(0), *a.sealed(1)) }, (1, 20));
        a.push(4);
        assert_eq!(unsafe { *a.sealed(2) }, 4);
    }
}

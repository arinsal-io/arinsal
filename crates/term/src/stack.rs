//! Explicit work stacks for iterative term walkers.
//!
//! Port of DECLARE_WSTACK / DECLARE_ESTACK in erts/emulator/beam/global.h and
//! erl_grow_estack / erl_grow_wstack in erts/emulator/beam/utils.c, OTP-29.1.1. The stack and
//! its memory live in [`crate::raw::estack`]; this module adds the safe conveniences.
use crate::Term;
use std::ops::{Index, IndexMut};

pub use crate::raw::estack::WStack;

/// Stack of terms: the Rust form of ESTACK (a WSTACK whose words are `Eterm`s).
pub type EStack<const N: usize> = WStack<Term, N>;

impl<T, const N: usize> WStack<T, N> {
    /// Drop every entry, keeping a grown array.
    #[inline]
    pub fn clear(&mut self) {
        self.truncate(0);
    }

    /// Top entry without popping.
    #[inline(always)]
    pub fn last(&self) -> Option<&T> {
        self.as_slice().last()
    }

    /// Mutable top entry.
    #[inline(always)]
    pub fn last_mut(&mut self) -> Option<&mut T> {
        self.as_mut_slice().last_mut()
    }

    /// Entry `index` counted from the bottom.
    #[inline(always)]
    pub fn get(&self, index: usize) -> Option<&T> {
        self.as_slice().get(index)
    }

    /// Mutable entry `index` counted from the bottom.
    #[inline(always)]
    pub fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        self.as_mut_slice().get_mut(index)
    }

    /// Entries from the bottom to the top.
    #[inline]
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> + '_ {
        self.as_slice().iter()
    }
}

impl<T: Clone, const N: usize> Clone for WStack<T, N> {
    fn clone(&self) -> Self {
        let mut copy = Self::new();
        copy.extend(self.iter().cloned());
        copy
    }
}

impl<T: std::fmt::Debug, const N: usize> std::fmt::Debug for WStack<T, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T, const N: usize> Index<usize> for WStack<T, N> {
    type Output = T;

    #[inline]
    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("stack index is in range")
    }
}

impl<T, const N: usize> IndexMut<usize> for WStack<T, N> {
    #[inline]
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        self.get_mut(index).expect("stack index is in range")
    }
}

impl<T, const N: usize> Extend<T> for WStack<T, N> {
    #[inline]
    fn extend<I: IntoIterator<Item = T>>(&mut self, items: I) {
        for item in items {
            self.push(item);
        }
    }
}

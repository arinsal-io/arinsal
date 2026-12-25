//! The union an `erlang:subtract/2` trap context keeps its elements and result in.
//!
//! Port of erts/emulator/beam/erl_bif_lists.c (`ErtsSubtractContext.u`), OTP-29.1.1.

use crate::Term;
use std::cell::UnsafeCell;
use std::mem::{ManuallyDrop, MaybeUninit};

/// `union { Eterm elements[N]; struct {..} rhs_set; } u` of a list BIF context.
///
/// The owner's stage says which member is live, as in C. Access goes through a shared
/// reference because the context also holds a pointer into itself (`result_cdr`).
///
/// Contract of the element accessors: `index` (and `index + len`) is below `N`, the elements
/// member is live and every element read was stored before. Contract of the set accessors: the
/// set member is live and no other access to it is in progress.
// Port of erts/emulator/beam/erl_bif_lists.c (ErtsSubtractContext.u), OTP-29.1.1.
#[repr(transparent)]
pub struct SubtractUnion<const N: usize, S>(UnsafeCell<SubtractUnionMembers<N, S>>);

#[repr(C)]
union SubtractUnionMembers<const N: usize, S> {
    elements: [MaybeUninit<Term>; N],
    rhs_set: ManuallyDrop<S>,
}

impl<const N: usize, S> SubtractUnion<N, S> {
    /// An uninitialized union.
    #[inline(always)]
    pub fn new() -> Self {
        Self(UnsafeCell::new(SubtractUnionMembers {
            elements: [const { MaybeUninit::uninit() }; N],
        }))
    }

    /// `u.elements[index]`.
    #[inline(always)]
    pub fn element(&self, index: usize) -> Term {
        debug_assert!(index < N);
        // SAFETY: the type's contract: an in-bounds element stored before.
        unsafe { self.0.get().cast::<Term>().wrapping_add(index).read() }
    }

    /// `u.elements[index] = term`.
    #[inline(always)]
    pub fn set_element(&self, index: usize, term: Term) {
        debug_assert!(index < N);
        // SAFETY: the type's contract: an in-bounds slot of the live elements member.
        unsafe { self.0.get().cast::<Term>().wrapping_add(index).write(term) }
    }

    /// `sys_memmove(&u.elements[index], &u.elements[index + 1], len * sizeof(Eterm))`.
    #[inline(always)]
    pub fn shift_elements_down(&self, index: usize, len: usize) {
        debug_assert!(index + len < N);
        let to = self.0.get().cast::<Term>().wrapping_add(index);
        // SAFETY: the type's contract: both ranges are stored elements of the live member;
        // `ptr::copy` permits overlap.
        unsafe { std::ptr::copy(to.wrapping_add(1), to, len) }
    }

    /// Make `rhs_set` the live member.
    #[inline(always)]
    pub fn enter_set(&self, set: S) {
        // SAFETY: the owner leaves the elements member, which needs no drop.
        unsafe { self.0.get().cast::<S>().write(set) }
    }

    /// Run `visit` on the live `rhs_set`.
    #[inline(always)]
    pub fn with_set<R>(&self, visit: impl FnOnce(&mut S) -> R) -> R {
        // SAFETY: the type's contract: the set is live and this is the only access to it.
        visit(unsafe { &mut *self.0.get().cast::<S>() })
    }

    /// Move the members out; the source must not use a live `rhs_set` again.
    pub fn take(&self) -> Self {
        // SAFETY: a bitwise move of the live member; the caller drops the source's claim on it.
        unsafe { std::ptr::read(self) }
    }
}

impl<const N: usize, S> Default for SubtractUnion<N, S> {
    fn default() -> Self {
        Self::new()
    }
}

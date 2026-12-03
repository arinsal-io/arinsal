//! Raw `ErtsProcList` node ownership and link updates.
// Port of erts/emulator/beam/erl_process.c (`ErtsProcList` operations), OTP-29.1.1.

use std::marker::PhantomData;
use std::ptr::NonNull;

struct Node<E> {
    entry: E,
    previous: Option<NonNull<Node<E>>>,
    next: Option<NonNull<Node<E>>>,
}

pub(super) struct ErtsProcList<E> {
    first: Option<NonNull<Node<E>>>,
    last: Option<NonNull<Node<E>>>,
    len: usize,
}

impl<E> Default for ErtsProcList<E> {
    fn default() -> Self {
        Self {
            first: None,
            last: None,
            len: 0,
        }
    }
}

// SAFETY: the list uniquely owns every linked Box node and its entry. Its links are accessed
// only through `&mut self` or a shared borrow of the list (under the lock that protects the
// list, `schdlr_sspnd.mtx` or `dep->qlock`), and moving the list transfers that ownership.
unsafe impl<E: Send> Send for ErtsProcList<E> {}

impl<E> ErtsProcList<E> {
    pub(super) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn iter(&self) -> Iter<'_, E> {
        Iter {
            next: self.first,
            _list: PhantomData,
        }
    }

    pub(super) fn pop_first(&mut self) -> Option<E> {
        let first = self.first?;
        // SAFETY: `first` is the live head node uniquely owned by this list.
        let next = unsafe { first.as_ref().next };
        if let Some(mut next_node) = next {
            // SAFETY: `next_node` is the live successor and becomes the new head.
            unsafe { next_node.as_mut().previous = None };
        } else {
            self.last = None;
        }
        self.first = next;
        self.len -= 1;
        // SAFETY: `first` originated from `Box::leak` in `push_last` and is no longer linked.
        let node = unsafe { Box::from_raw(first.as_ptr()) };
        Some(node.entry)
    }

    pub(super) fn push_last(&mut self, entry: E) {
        let node = NonNull::from(Box::leak(Box::new(Node {
            entry,
            previous: self.last,
            next: None,
        })));
        if let Some(mut last) = self.last {
            // SAFETY: `last` is the live tail node uniquely owned by this list.
            unsafe { last.as_mut().next = Some(node) };
        } else {
            self.first = Some(node);
        }
        self.last = Some(node);
        self.len += 1;
    }

    /// Unlink and destroy the first entry matching `same`, or every one when `all`.
    pub(super) fn remove(&mut self, mut same: impl FnMut(&E) -> bool, all: bool) {
        let mut found = false;
        let mut current = self.first;
        while let Some(node) = current {
            // SAFETY: every linked node remains live until it is unlinked below.
            let matches = (all || !found) && same(unsafe { &node.as_ref().entry });
            // SAFETY: `node` remains live until after its successor is saved.
            let next = unsafe { node.as_ref().next };
            if matches {
                found = true;
                // SAFETY: `node` is still live and linked in this list.
                let previous = unsafe { node.as_ref().previous };
                if let Some(mut previous) = previous {
                    // SAFETY: `previous` is the live predecessor; replacing its next link unlinks `node`.
                    unsafe { previous.as_mut().next = next };
                } else {
                    self.first = next;
                }
                if let Some(mut next_node) = next {
                    // SAFETY: `next_node` is the live successor; replacing its previous link unlinks `node`.
                    unsafe { next_node.as_mut().previous = previous };
                } else {
                    self.last = previous;
                }
                self.len -= 1;
                // SAFETY: `node` came from `Box::leak` in `push_last` and is no longer linked.
                unsafe { drop(Box::from_raw(node.as_ptr())) };
            }
            current = next;
        }
    }

    pub(super) fn append(&mut self, other: &mut Self) {
        let Some(other_first) = other.first else {
            return;
        };
        if let Some(mut last) = self.last {
            // SAFETY: `last` is this list's live tail; `other_first` is the other list's live head.
            unsafe { last.as_mut().next = Some(other_first) };
            let mut other_first = other_first;
            // SAFETY: `other_first` is live and becomes adjacent to `last` after the splice.
            unsafe { other_first.as_mut().previous = Some(last) };
        } else {
            self.first = Some(other_first);
        }
        self.last = other.last;
        self.len += other.len;
        other.first = None;
        other.last = None;
        other.len = 0;
    }
}

impl<E> Drop for ErtsProcList<E> {
    fn drop(&mut self) {
        let mut current = self.first;
        while let Some(node) = current {
            // SAFETY: each node is live and owned by this list until reconstructed as a Box below.
            current = unsafe { node.as_ref().next };
            // SAFETY: each linked node originated from `Box::leak` and is freed exactly once here.
            unsafe { drop(Box::from_raw(node.as_ptr())) };
        }
    }
}

pub(super) struct Iter<'a, E> {
    next: Option<NonNull<Node<E>>>,
    _list: PhantomData<&'a ErtsProcList<E>>,
}

impl<'a, E> Iterator for Iter<'a, E> {
    type Item = &'a E;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.next?;
        // SAFETY: the iterator borrows its list immutably, so linked nodes remain live.
        let node_ref: &'a Node<E> = unsafe { node.as_ref() };
        self.next = node_ref.next;
        Some(&node_ref.entry)
    }
}

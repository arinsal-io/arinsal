//! Raw `ErtsProcList` ring: node ownership and link updates.
//! The list is one pointer to its first element; the elements form a ring through `next` and
//! `prev`, so the first element's `prev` is the last one.
// Port of erts/emulator/beam/erl_process.h (`erts_proclist_store_last`,
// `erts_proclist_fetch_first`, `erts_proclist_remove`, `erts_proclist_peek_next`), OTP-29.1.1.

use std::marker::PhantomData;
use std::ptr::NonNull;

use super::ProcPtr;

// SAFETY: this crate never dereferences the held process address. The owner transfers
// the reference between threads under the same rules as the process it came from.
unsafe impl Send for ProcPtr {}

impl ProcPtr {
    /// Store the process reference as `ErtsProcList.u.p`.
    ///
    /// # Safety
    /// The caller transfers a counted reference to a live, thread-safe process at this
    /// address, in the representation expected by the consumer of the list. That consumer
    /// takes back the same reference once.
    // Port of erts/emulator/beam/erl_process.h (ErtsProcList.u.p), OTP-29.1.1.
    pub unsafe fn new(process: NonNull<()>) -> Self {
        Self(process)
    }
}

struct Node<E> {
    entry: E,
    next: NonNull<Node<E>>,
    prev: NonNull<Node<E>>,
}

/// `ErtsProcList *`: the first element of the ring, or none.
pub(crate) struct ErtsProcList<E> {
    first: Option<NonNull<Node<E>>>,
}

impl<E> ErtsProcList<E> {
    pub(crate) const fn new() -> Self {
        Self { first: None }
    }
}

impl<E> Default for ErtsProcList<E> {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: the list uniquely owns every linked Box node and its entry. Its links are accessed
// only through `&mut self` or a shared borrow of the list (under the lock that protects the
// list: `prt->sched.mtx`, `dep->qlock` or `schdlr_sspnd.mtx`), and moving the list transfers
// that ownership.
unsafe impl<E: Send> Send for ErtsProcList<E> {}

impl<E> ErtsProcList<E> {
    pub(crate) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    pub(crate) fn iter(&self) -> Iter<'_, E> {
        Iter {
            next: self.first,
            // SAFETY: `first` is a live node of this ring; its `prev` is the last node.
            last: self.first.map(|first| unsafe { first.as_ref().prev }),
            _list: PhantomData,
        }
    }

    /// Unlink `node` from the ring, moving `first` past it when it is the first.
    ///
    /// # Safety
    ///
    /// `node` is a live node linked in this list.
    unsafe fn unlink(&mut self, node: NonNull<Node<E>>) -> Box<Node<E>> {
        // SAFETY: `node` is live and linked (caller), so its neighbours are live ring nodes.
        unsafe {
            let (mut prev, mut next) = (node.as_ref().prev, node.as_ref().next);
            if next == node {
                self.first = None;
            } else {
                prev.as_mut().next = next;
                next.as_mut().prev = prev;
                if self.first == Some(node) {
                    self.first = Some(next);
                }
            }
            // The node came from `Box::leak` in `push_last` and is no longer linked.
            Box::from_raw(node.as_ptr())
        }
    }

    pub(crate) fn pop_first(&mut self) -> Option<E> {
        let first = self.first?;
        // SAFETY: `first` is the live first node of this list.
        Some(unsafe { self.unlink(first) }.entry)
    }

    pub(crate) fn push_last(&mut self, entry: E) {
        let mut node = NonNull::from(Box::leak(Box::new(Node {
            entry,
            next: NonNull::dangling(),
            prev: NonNull::dangling(),
        })));
        match self.first {
            None => {
                // SAFETY: `node` was just leaked and is linked to itself only.
                unsafe {
                    node.as_mut().next = node;
                    node.as_mut().prev = node;
                }
                self.first = Some(node);
            }
            Some(mut first) => {
                // SAFETY: `first` and its `prev` (the last node) are live nodes of this ring, and
                // `node` was just leaked; the four links put `node` between them.
                unsafe {
                    let mut last = first.as_ref().prev;
                    node.as_mut().prev = last;
                    node.as_mut().next = first;
                    last.as_mut().next = node;
                    first.as_mut().prev = node;
                }
            }
        }
    }

    /// Unlink and destroy the first entry matching `same`, or every one when `all`.
    pub(crate) fn remove(&mut self, mut same: impl FnMut(&E) -> bool, all: bool) {
        let Some(first) = self.first else {
            return;
        };
        // SAFETY: `first` is live; its `prev` is the last node, where the walk stops.
        let last = unsafe { first.as_ref().prev };
        let mut current = first;
        loop {
            // SAFETY: `current` is a live node not yet visited; removing it leaves `next` and
            // `last` (when `current` is not `last`) linked.
            let (next, matches) = unsafe { (current.as_ref().next, same(&current.as_ref().entry)) };
            let done = current == last;
            if matches {
                // SAFETY: `current` is live and linked in this list.
                drop(unsafe { self.unlink(current) });
                if !all {
                    return;
                }
            }
            if done {
                return;
            }
            current = next;
        }
    }

    pub(crate) fn append(&mut self, other: &mut Self) {
        let Some(mut other_first) = other.first.take() else {
            return;
        };
        let Some(mut first) = self.first else {
            self.first = Some(other_first);
            return;
        };
        // SAFETY: both firsts are live nodes of their rings, their `prev`s the last nodes; the
        // four links join the two rings into one, owned by this list.
        unsafe {
            let mut last = first.as_ref().prev;
            let mut other_last = other_first.as_ref().prev;
            last.as_mut().next = other_first;
            other_first.as_mut().prev = last;
            other_last.as_mut().next = first;
            first.as_mut().prev = other_last;
        }
    }
}

impl<E> Drop for ErtsProcList<E> {
    fn drop(&mut self) {
        while self.pop_first().is_some() {}
    }
}

pub(crate) struct Iter<'a, E> {
    next: Option<NonNull<Node<E>>>,
    last: Option<NonNull<Node<E>>>,
    _list: PhantomData<&'a ErtsProcList<E>>,
}

impl<'a, E> Iterator for Iter<'a, E> {
    type Item = &'a E;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.next?;
        // SAFETY: the iterator borrows its list immutably, so linked nodes remain live.
        let node_ref: &'a Node<E> = unsafe { node.as_ref() };
        self.next = (Some(node) != self.last).then_some(node_ref.next);
        Some(&node_ref.entry)
    }
}

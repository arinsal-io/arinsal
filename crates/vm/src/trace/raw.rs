//! Intrusive trace-session links guarded by the ERTS list locks.
//!
//! Port of `erts/emulator/beam/erl_trace.c` and `erl_bif_trace.c` (OTP-29.1.1).

use super::ErtsTraceSession;
use std::cell::UnsafeCell;
use std::ptr::NonNull;
use std::sync::{Arc, RwLock};

#[derive(Default)]
struct Links {
    next: Option<NonNull<ErtsTraceSession>>,
    prev: Option<NonNull<ErtsTraceSession>>,
}

/// The `ErtsTraceSession.next/prev` links, accessed only under the containing list lock.
pub(crate) struct SessionLinks(UnsafeCell<Links>);

impl SessionLinks {
    pub(crate) const fn new() -> Self {
        Self(UnsafeCell::new(Links {
            next: None,
            prev: None,
        }))
    }
}

/// Take an owning session reference for a tracer reference or a lookup result.
// Port of `erl_trace.c` (erts_ref_trace_session), OTP-29.1.1.
pub(crate) fn reference(session: &ErtsTraceSession) -> Arc<ErtsTraceSession> {
    let ptr = std::ptr::from_ref(session);
    // SAFETY: ErtsTraceSession values are constructed only in Arc allocations, and callers hold
    // an owning reference or a list lock that prevents unlink until this count is taken.
    unsafe { Arc::increment_strong_count(ptr) };
    // SAFETY: This consumes the strong count added above.
    unsafe { Arc::from_raw(ptr) }
}

// SAFETY: The link pair is read or written only while holding the lock of the sole list that
// contains this session. A session is unlinked from one list before it can join the other.
unsafe impl Send for SessionLinks {}
// SAFETY: Shared access is restricted to list readers; link updates require the list write lock.
unsafe impl Sync for SessionLinks {}

/// `erts_trace_session_0` and its `next` chain under `erts_trace_session_list_lock`.
pub(crate) struct TraceSessionList {
    lock: RwLock<()>,
}

impl TraceSessionList {
    pub(crate) fn new() -> Self {
        Self {
            lock: RwLock::new(()),
        }
    }

    /// Visit linked sessions in list order while holding the read lock.
    // Port of `erl_trace.c` session-list walks and `erl_bif_trace.c:217-235` (term_to_session),
    // OTP-29.1.1.
    pub(crate) fn walk(
        &self,
        head: &ErtsTraceSession,
        mut visit: impl for<'a> FnMut(&'a ErtsTraceSession) -> bool,
    ) {
        let _lock = self.lock.read().unwrap();
        let mut current = Some(NonNull::from(head));
        while let Some(node) = current {
            // SAFETY: The read lock excludes unlink and free; the legacy head is owned by Runtime,
            // and every dynamic session remains Arc-owned until after it is unlinked.
            let session = unsafe { node.as_ref() };
            if !visit(session) {
                break;
            }
            // SAFETY: The read lock protects the next link from concurrent updates.
            current = unsafe { (*session.links.0.get()).next };
        }
    }

    /// Find a linked session and take one owning reference to the matching object.
    // Port of `erl_bif_trace.c:217-235` (term_to_session), OTP-29.1.1.
    pub(crate) fn find(
        &self,
        head: &ErtsTraceSession,
        mut matches: impl for<'a> FnMut(&'a ErtsTraceSession) -> bool,
    ) -> Option<Arc<ErtsTraceSession>> {
        let mut found = None;
        self.walk(head, |session| {
            if !matches(session) {
                return true;
            }
            let ptr = std::ptr::from_ref(session);
            // SAFETY: Every linked node, including the legacy head, is allocated by Arc and is
            // kept alive by its current owner until it has been unlinked under the write lock.
            unsafe { Arc::increment_strong_count(ptr) };
            // SAFETY: This consumes the strong count added above and returns the matching session
            // to the caller after the list read lock is released.
            found = Some(unsafe { Arc::from_raw(ptr) });
            false
        });
        found
    }

    /// Insert at the head, as `erts_trace_session_init` does.
    pub(crate) fn insert_after_head(&self, head: &ErtsTraceSession, session: &ErtsTraceSession) {
        let _lock = self.lock.write().unwrap();
        let head = NonNull::from(head);
        let node = NonNull::from(session);
        // SAFETY: The write lock excludes all readers and writers of the session links.
        unsafe {
            let links = &mut *session.links.0.get();
            let next = (*head.as_ref().links.0.get()).next;
            links.prev = Some(head);
            links.next = next;
            (*head.as_ref().links.0.get()).next = Some(node);
            if let Some(next) = next {
                (*next.as_ref().links.0.get()).prev = Some(node);
            }
        }
    }

    /// Remove a dynamic session, as `trace_session_destroy` does.
    pub(crate) fn remove(&self, session: &ErtsTraceSession) {
        let _lock = self.lock.write().unwrap();
        let node = NonNull::from(session);
        // SAFETY: The write lock excludes all readers and writers of the session links. The caller
        // holds an owning session reference and has removed it from this list exactly once.
        unsafe {
            let links = &mut *session.links.0.get();
            let previous = links.prev.expect("trace session is linked");
            let next = links.next;
            (*previous.as_ref().links.0.get()).next = next;
            if let Some(next) = next {
                (*next.as_ref().links.0.get()).prev = Some(previous);
            }
            *node.as_ref().links.0.get() = Links::default();
        }
    }
}

struct CleanerHeads {
    wait: Option<NonNull<ErtsTraceSession>>,
    do_list: Option<NonNull<ErtsTraceSession>>,
}

/// The cleaner's wait/do chains; each linked node owns one Arc reference like the ERTS refcount.
pub(crate) struct TraceCleanerLists {
    lock: RwLock<()>,
    heads: UnsafeCell<CleanerHeads>,
}

impl TraceCleanerLists {
    pub(crate) fn new() -> Self {
        Self {
            lock: RwLock::new(()),
            heads: UnsafeCell::new(CleanerHeads {
                wait: None,
                do_list: None,
            }),
        }
    }

    /// Put a session on `erts_trace_cleaner_wait_list` after the breakpoint barrier.
    // Port of `erl_bif_trace.c:553-599` (smp_bp_finisher), OTP-29.1.1.
    pub(crate) fn push_wait(&self, session: &Arc<ErtsTraceSession>) {
        let _lock = self.lock.write().unwrap();
        let retained = Arc::clone(session);
        let node = NonNull::from(session.as_ref());
        let owner = Arc::into_raw(retained);
        debug_assert_eq!(owner, node.as_ptr());
        // SAFETY: The write lock excludes cleaner readers and writers. The Arc reference converted
        // above keeps the new node alive until it is released from the do list.
        unsafe {
            let heads = &mut *self.heads.get();
            let links = &mut *session.links.0.get();
            links.next = heads.wait;
            links.prev = None;
            heads.wait = Some(node);
        }
    }

    /// Visit the stable `erts_trace_cleaner_do_list` while holding its read lock.
    // Port of `erl_bif_trace.c:680-729` (handle_trace_clean_rpc), OTP-29.1.1.
    pub(crate) fn walk_do(&self, mut visit: impl for<'a> FnMut(&'a ErtsTraceSession)) {
        let _lock = self.lock.read().unwrap();
        // SAFETY: The read lock prevents round advancement from changing either head.
        let mut current = unsafe { (*self.heads.get()).do_list };
        while let Some(node) = current {
            // SAFETY: Each cleaner-linked node owns an Arc reference until round advancement.
            let session = unsafe { node.as_ref() };
            // SAFETY: The read lock prevents changes to the current link.
            current = unsafe { (*session.links.0.get()).next };
            visit(session);
        }
    }

    /// Release the previous round, then promote the wait list to the do list.
    // Port of `erl_bif_trace.c:605-646` (erts_trace_cleaner_check_0), OTP-29.1.1.
    pub(crate) fn advance_round(
        &self,
        mut release: impl for<'a> FnMut(&'a ErtsTraceSession),
    ) -> bool {
        let _lock = self.lock.write().unwrap();
        // SAFETY: The write lock excludes all cleaner readers and writers.
        let heads = unsafe { &mut *self.heads.get() };
        let mut current = heads.do_list.take();
        while let Some(node) = current {
            // SAFETY: The do-list-owned Arc reference keeps this node alive through release.
            let session = unsafe { node.as_ref() };
            // SAFETY: The write lock protects the link and all other link mutation.
            current = unsafe { (*session.links.0.get()).next };
            release(session);
            // SAFETY: The write lock protects these links; the node is removed from the do chain.
            unsafe { *session.links.0.get() = Links::default() };
            // SAFETY: push_wait converted exactly one Arc strong reference into this raw pointer.
            drop(unsafe { Arc::from_raw(node.as_ptr()) });
        }
        heads.do_list = heads.wait.take();
        heads.do_list.is_some()
    }
}

// SAFETY: Cleaner heads are accessed only while `lock` is held; the linked nodes have explicit
// Arc ownership until removed under that same lock.
unsafe impl Send for TraceCleanerLists {}
// SAFETY: Shared access to cleaner links uses the read lock and mutations use its write lock.
unsafe impl Sync for TraceCleanerLists {}

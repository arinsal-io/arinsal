//! Intrusive trace-session links guarded by the ERTS list locks.
//!
//! Port of `erts/emulator/beam/erl_trace.c` and `erl_bif_trace.c` (OTP-29.1.1).

use super::ErtsTraceSession;
use arinsal_alloc::ethread::{
    ErtsMtx, ErtsRwMtx, EthrMutexGuard, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexType,
};
use arinsal_term::{Term, atoms};
use std::cell::UnsafeCell;
use std::ops::Deref;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;

/// Walk the running process's tracer refs under MAIN.
// Port of erts/emulator/beam/erl_trace.c:704-714 (trace_sched), OTP-29.1.1.
pub(crate) fn for_each_tracer_ref(
    tracee: &crate::Process,
    remove: impl FnMut(&super::TracerRef) -> bool,
) {
    // SAFETY: schedule and send tracing hold tracee MAIN. The callback marks flags, asks the
    // traversal to unlink its current ref, or runs a send match-spec trace operation, which
    // changes refs only through the locked tracee writers (erl_db_util.c matchEnableTrace).
    unsafe { tracee.erts_for_each_tracer_ref(remove) }
}

/// The current MFA tuple built by `trace_sched_session` under MAIN.
// Port of erts/emulator/beam/erl_trace.c:745-760 (trace_sched_session), OTP-29.1.1.
pub(super) fn running_mfa(p: NonNull<crate::Process>) -> Option<Term> {
    let p = p.as_ptr();
    // SAFETY: the scheduled process holds MAIN for the instruction pointer, current MFA,
    // NIF trap-wrapper slot and heap allocator fields used here.
    unsafe {
        let i = (*p).heap.abi.i as usize;
        let mut current = (*p).heap.abi.current;
        if current.is_null()
            && let Some(mfa) = crate::beam_ranges::erts_find_function_from_pc(i)
        {
            current = std::ptr::from_ref(mfa).cast();
            (*p).heap.abi.current = current;
        }
        let (module, function, arity) = if current.is_null() {
            let (module, function, arity) =
                crate::erl_nfunc_sched::trampoline_mfa(&*crate::Process::psd_at(p), i)?;
            let atoms = arinsal_term::global_atoms();
            (
                atoms.intern(module).ok()?,
                atoms.intern(function).ok()?,
                arity,
            )
        } else {
            crate::raw::beam_common_ffi::code_mfa(current as u64)?
        };
        let arity = Term::small(i64::from(arity)).expect("MFA arity fits a small");
        let hp = arinsal_term::raw::halloc(&raw mut (*p).heap, 4, 0);
        Some(arinsal_term::tuple3_at(
            hp,
            Term::atom(module),
            Term::atom(function),
            arity,
        ))
    }
}

// Port of erts/emulator/beam/beam_common.c (next_catch) and erl_trace.c
// (get_tracer_ref_from_weak_id), OTP-29.1.1.
pub(super) fn with_tracee_refs<R>(
    probe: &crate::Process,
    read: impl FnOnce(&super::TracerRefs) -> R,
) -> R {
    // SAFETY: these trace handlers and next_catch run under the tracee's MAIN lock. The callbacks
    // may mark a ref or invoke a tracer, but cannot structurally edit the refs or release MAIN.
    unsafe { probe.erts_read_tracee(read) }
}

// Port of erts/emulator/beam/erl_trace.c:3181-3245 (send_to_tracer_nif_raw), OTP-29.1.1.
pub(super) fn with_tracer_options(
    extra: Option<Term>,
    pam_result: Option<Term>,
    scheduler_id: Option<Term>,
    timestamp: Option<Term>,
    send: impl FnOnce(Term),
) {
    const MAP_SIZE: usize = 4;
    const MAP_HEADER_FLATMAP: u64 = 0x12c;
    let mut local_heap = [0; (1 + MAP_SIZE) + (3 + MAP_SIZE)];
    let (keys, map) = local_heap.split_at_mut(1 + MAP_SIZE);
    let mut len = 0;
    for (key, value) in [
        (atoms::EXTRA, extra),
        (atoms::MATCH_SPEC_RESULT, pam_result),
        (atoms::SCHEDULER_ID, scheduler_id),
        (atoms::TIMESTAMP, timestamp),
    ] {
        if let Some(value) = value {
            keys[1 + len] = Term::atom(key).word();
            map[3 + len] = value.word();
            len += 1;
        }
    }
    let key_tuple = if len == 0 {
        arinsal_term::global_empty_tuple()
    } else {
        keys[0] = (len as u64) << 6;
        crate::native_hooks::from_raw(keys.as_ptr() as u64 | 2)
    };
    map[0] = MAP_HEADER_FLATMAP;
    map[1] = len as u64;
    map[2] = key_tuple.word();
    // The callback runs synchronously while the stack terms are live.
    send(crate::native_hooks::from_raw(map.as_ptr() as u64 | 2));
}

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

/// One counted reference to a dynamic trace session; the legacy session is immortal.
pub struct SessionRef {
    ptr: NonNull<ErtsTraceSession>,
}

impl SessionRef {
    /// Adopt the initial binary reference of a newly allocated session.
    pub(crate) fn from_box(session: Box<ErtsTraceSession>) -> Self {
        let ptr = NonNull::from(Box::leak(session));
        Self { ptr }
    }

    pub(crate) fn get(&self) -> &ErtsTraceSession {
        // SAFETY: A dynamic session's counted reference keeps its allocation alive; the legacy
        // session is stored inline in the process runtime, which outlives every process.
        unsafe { self.ptr.as_ref() }
    }

    pub(crate) fn key(&self) -> u64 {
        self.get().key()
    }

    pub(crate) fn weak_id(&self) -> i64 {
        self.get().weak_id
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.get().state.load(Ordering::Acquire) == super::TRACE_SESSION_ALIVE
    }

    pub(crate) fn name(&self) -> String {
        self.get().name()
    }

    /// Transfer the cleaner-list reference into its intrusive pointer chain.
    fn into_raw(self) -> NonNull<ErtsTraceSession> {
        let this = std::mem::ManuallyDrop::new(self);
        this.ptr
    }

    /// Reclaim the reference transferred into a cleaner-list pointer.
    ///
    /// # Safety
    /// The pointer must carry one live, counted session reference transferred by `into_raw`.
    unsafe fn from_raw(ptr: NonNull<ErtsTraceSession>) -> Self {
        Self { ptr }
    }
}

impl Clone for SessionRef {
    fn clone(&self) -> Self {
        // SAFETY: `self` owns a live reference, so a dynamic session cannot be at refcount zero.
        let session = unsafe { self.ptr.as_ref() };
        if !session.is_legacy() {
            session
                .ref_count
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                    (count != 0).then_some(count + 1)
                })
                .expect("clone of a live trace session reference");
        }
        Self { ptr: self.ptr }
    }
}

impl Drop for SessionRef {
    fn drop(&mut self) {
        // SAFETY: `self` owns the counted reference being released, so the allocation is live
        // until the decrement below. On zero the runtime pins it for destruction or later free.
        let session = unsafe { self.ptr.as_ref() };
        if session.is_legacy() {
            return;
        }
        if session.ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
            super::session_reference_zero(session);
        }
    }
}

/// A non-owning session address stored in an `ErtsTracerRef`, like `ErtsTracerRef.session`.
///
/// The containing tracee lock keeps the link valid. Code that outlives that lock must first
/// acquire a `SessionRef` with `reference`.
pub struct SessionPointer {
    ptr: NonNull<ErtsTraceSession>,
}

impl SessionPointer {
    /// Capture a session address for storage under the tracee lock.
    pub(crate) fn from_ref(session: &ErtsTraceSession) -> Self {
        Self {
            ptr: NonNull::from(session),
        }
    }

    /// Take a counted reference while the stored pointer is protected by its tracee lock.
    pub(crate) fn reference(&self) -> Option<SessionRef> {
        // SAFETY: The caller holds the tracee lock containing this link, and a zero-ref session
        // remains pinned until its asynchronous cleanup removes every such link.
        try_reference(unsafe { self.ptr.as_ref() })
    }

    // Port of erts/emulator/beam/erl_trace.c:3621 (erts_ref_trace_session), OTP-29.1.1.
    pub(crate) fn erts_ref_trace_session(&self) -> SessionRef {
        // SAFETY: the tracee's locks keep its tracer reference and session pinned.
        reference(unsafe { self.ptr.as_ref() })
    }

    pub(crate) fn key(&self) -> u64 {
        // SAFETY: Callers inspect stored links under their tracee lock or use an owning snapshot.
        unsafe { self.ptr.as_ref().key() }
    }

    pub(crate) fn weak_id(&self) -> i64 {
        // SAFETY: Callers inspect stored links under their tracee lock or use an owning snapshot.
        unsafe { self.ptr.as_ref().weak_id }
    }

    pub(crate) fn is_alive(&self) -> bool {
        // SAFETY: Callers inspect stored links under their tracee lock or use an owning snapshot.
        unsafe { self.ptr.as_ref().state.load(Ordering::Acquire) == super::TRACE_SESSION_ALIVE }
    }

    pub(super) fn event_pattern(&self, event: &str) -> super::EventPattern {
        // SAFETY: the tracee's lock pins this session until its stored ref is removed.
        let session = unsafe { self.ptr.as_ref() };
        super::event_pattern_for_session(session, event).expect("send or receive event")
    }

    pub(crate) fn same(&self, session: &ErtsTraceSession) -> bool {
        self.ptr == NonNull::from(session)
    }
}

impl Clone for SessionPointer {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for SessionPointer {}

// SAFETY: `SessionPointer` is only dereferenced under the tracee lock holding the link, or after
// converting it to a counted `SessionRef`; the pointer itself is immutable.
unsafe impl Send for SessionPointer {}
// SAFETY: See `Send`; shared access does not dereference the pointer without its lifetime guard.
unsafe impl Sync for SessionPointer {}

// SAFETY: `SessionRef` owns a reference; session fields shared across threads are synchronized
// by their atomics and locks, and the refcount protects the allocation.
unsafe impl Send for SessionRef {}
// SAFETY: See `Send`; references provide shared access to internally synchronized session data.
unsafe impl Sync for SessionRef {}

/// The temporary owner retained by a zero-ref magic-binary destructor until aux cleanup starts.
pub(crate) struct PendingSessionRef {
    ptr: NonNull<ErtsTraceSession>,
}

impl PendingSessionRef {
    /// Recover the session while its zero-ref destructor pin is active.
    pub(crate) fn from_address(address: usize) -> Option<Self> {
        let ptr = NonNull::new(address as *mut ErtsTraceSession)?;
        // SAFETY: The destructor pin is published before its address is sent to aux work and is
        // kept until `claim` transfers it into a counted reference.
        let session = unsafe { ptr.as_ref() };
        session
            .destroy_pending
            .load(Ordering::Acquire)
            .then_some(Self { ptr })
    }

    /// Transfer the destructor pin into the cleanup operation's counted reference.
    pub(crate) fn claim(self) -> SessionRef {
        // SAFETY: This object owns the unique destructor pin; it remains active through the CAS.
        let session = unsafe { self.ptr.as_ref() };
        assert!(session.destroy_pending.load(Ordering::Acquire));
        session.ref_count.fetch_add(1, Ordering::AcqRel);
        session.destroy_pending.store(false, Ordering::Release);
        let this = std::mem::ManuallyDrop::new(self);
        SessionRef { ptr: this.ptr }
    }
}

impl Deref for PendingSessionRef {
    type Target = ErtsTraceSession;

    fn deref(&self) -> &Self::Target {
        // SAFETY: `destroy_pending` pins the allocation until `claim` transfers ownership.
        unsafe { self.ptr.as_ref() }
    }
}

// SAFETY: The pair is read or written only while holding the lock of the sole list that contains
// this session. A session is unlinked from one list before it can join the other.
unsafe impl Send for SessionLinks {}
// SAFETY: Shared access is restricted to list readers; link updates require the list write lock.
unsafe impl Sync for SessionLinks {}

/// `erts_trace_session_0` and its `next` chain under `erts_trace_session_list_lock`.
pub(crate) struct TraceSessionList {
    lock: ErtsRwMtx,
}

pub(crate) struct TraceSessionIter<'a> {
    next: Option<NonNull<ErtsTraceSession>>,
    lifetime: std::marker::PhantomData<&'a ErtsTraceSession>,
}

impl<'a> TraceSessionIter<'a> {
    fn new(_lock: &'a impl Sized, head: &'a ErtsTraceSession) -> Self {
        Self {
            next: Some(NonNull::from(head)),
            lifetime: std::marker::PhantomData,
        }
    }
}

impl<'a> Iterator for TraceSessionIter<'a> {
    type Item = &'a ErtsTraceSession;

    fn next(&mut self) -> Option<Self::Item> {
        // SAFETY: the list lock keeps the node linked until the iterator and its yielded
        // references expire. The legacy head is stored statically.
        let session = unsafe { self.next?.as_ref() };
        // SAFETY: the same lock protects each session's next link.
        self.next = unsafe { (*session.links.0.get()).next };
        Some(session)
    }
}

impl TraceSessionList {
    // Port of erts/emulator/beam/erl_bif_trace.c (erts_bif_trace_init), OTP-29.1.1.
    pub(crate) fn new() -> Self {
        Self {
            lock: ErtsRwMtx::with_options(EthrRwMutexOptions {
                kind: EthrRwMutexType::ExtremelyFrequentRead,
                lived: EthrRwMutexLived::Long,
                ..Default::default()
            }),
        }
    }

    fn lock(&'static self) -> Pin<&'static ErtsRwMtx> {
        // SAFETY: erl_init places the lock in static storage before any acquisition.
        unsafe { Pin::new_unchecked(&self.lock) }
    }

    /// Visit linked sessions in list order while holding the read lock.
    // Port of `erl_trace.c` session-list walks and `erl_bif_trace.c:217-235` (term_to_session),
    // OTP-29.1.1.
    pub(crate) fn walk(
        &'static self,
        head: &ErtsTraceSession,
        mut visit: impl for<'a> FnMut(&'a ErtsTraceSession) -> bool,
    ) {
        self.read_with(head, |mut sessions| {
            sessions.all(&mut visit);
        });
    }

    pub(crate) fn read_with<R>(
        &'static self,
        head: &ErtsTraceSession,
        use_list: impl FnOnce(TraceSessionIter<'_>) -> R,
    ) -> R {
        let lock = self.lock().read();
        use_list(TraceSessionIter::new(&lock, head))
    }

    pub(crate) fn write_with<R>(
        &'static self,
        head: &ErtsTraceSession,
        use_list: impl FnOnce(TraceSessionIter<'_>) -> R,
    ) -> R {
        let lock = self.lock().write();
        use_list(TraceSessionIter::new(&lock, head))
    }

    /// Find a linked session and take one owning reference to the matching object.
    // Port of `erl_bif_trace.c:217-235` (term_to_session), OTP-29.1.1.
    pub(crate) fn find(
        &'static self,
        head: &ErtsTraceSession,
        mut matches: impl for<'a> FnMut(&'a ErtsTraceSession) -> bool,
    ) -> Option<SessionRef> {
        let mut found = None;
        self.walk(head, |session| {
            if !matches(session) {
                return true;
            }
            found = try_reference(session);
            false
        });
        found
    }

    /// Insert at the head, as `erts_trace_session_init` does.
    pub(crate) fn insert_after_head(
        &'static self,
        head: &ErtsTraceSession,
        mut session: Box<ErtsTraceSession>,
    ) -> SessionRef {
        static NEXT_WEAK_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let _lock = self.lock().write();
        session.weak_id = NEXT_WEAK_ID.fetch_add(1, Ordering::Relaxed) as i64;
        let reference = SessionRef::from_box(session);
        let session = reference.get();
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
        reference
    }

    /// Remove a dynamic session, as `trace_session_destroy` does.
    pub(crate) fn remove(&'static self, session: &ErtsTraceSession) {
        let _lock = self.lock().write();
        let node = NonNull::from(session);
        // SAFETY: The write lock excludes all readers and writers of the session links. The caller
        // owns a counted reference or the destructor pin and removes the node exactly once.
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

/// `erts_ref_trace_session`: take a reference for an internal tracer reference.
pub(crate) fn reference(session: &ErtsTraceSession) -> SessionRef {
    if session.is_legacy() {
        return SessionRef {
            ptr: NonNull::from(session),
        };
    }
    session.ref_count.fetch_add(1, Ordering::AcqRel);
    SessionRef {
        ptr: NonNull::from(session),
    }
}

/// `term_to_session`: resolve a weak id only when it cannot resurrect a dying session.
fn try_reference(session: &ErtsTraceSession) -> Option<SessionRef> {
    if session.is_legacy() {
        return Some(SessionRef {
            ptr: NonNull::from(session),
        });
    }
    session
        .ref_count
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count != 0).then_some(count + 1)
        })
        .ok()
        .map(|_| SessionRef {
            ptr: NonNull::from(session),
        })
}

/// Schedule final allocation release after every thread has crossed the later-op barrier.
// Port of `erl_bif_trace.c:1216-1228` (`free_session`), OTP-29.1.1.
pub(crate) fn free_after_thread_progress(session: &ErtsTraceSession) {
    debug_assert!(!session.is_legacy());
    debug_assert_eq!(
        session.state.load(Ordering::Acquire),
        super::TRACE_SESSION_DEAD
    );
    let runtime = session.runtime.expect("dynamic session has a runtime");
    let scheduler = runtime
        .scheduler()
        .expect("session free is scheduled before scheduler shutdown");
    let address = std::ptr::from_ref(session) as usize;
    let later_op = std::ptr::addr_of!(session.later_op).cast_mut();
    scheduler.erts_schedule_thr_prgr_later_op(free_session_later, address as *mut (), later_op);
}

// Port of `erl_bif_trace.c:1216-1228` (`free_session`), OTP-29.1.1.
fn free_session_later(data: *mut ()) {
    let session = data.cast::<ErtsTraceSession>();
    // SAFETY: The later-op barrier has passed, the session is DEAD and unlinked, and its counted
    // reference count reached zero before this callback was queued. Dynamic sessions originate
    // from `Box::into_raw` in `SessionRef::from_box`.
    unsafe { drop(Box::from_raw(session)) };
}

/// `erts_trace_cleaner_lock` with the wait and do lists of erl_bif_trace.c. Every linked node
/// carries one explicit session reference.
// Port of erts/emulator/beam/erl_bif_trace.c:119-122 (erts_trace_cleaner_wait_list,
// erts_trace_cleaner_do_list, erts_trace_cleaner_lock), OTP-29.1.1.
pub(crate) struct TraceCleanerLists {
    lock: ErtsMtx,
    /// `erts_trace_cleaner_wait_list`, under `lock`.
    wait: UnsafeCell<Option<NonNull<ErtsTraceSession>>>,
    /// `erts_trace_cleaner_do_list`: published under `lock`, then read and released only by
    /// the cleaner round it belongs to.
    do_list: UnsafeCell<Option<NonNull<ErtsTraceSession>>>,
}

impl TraceCleanerLists {
    pub(crate) const fn new() -> Self {
        Self {
            lock: ErtsMtx::new(),
            wait: UnsafeCell::new(None),
            do_list: UnsafeCell::new(None),
        }
    }

    fn lock(&'static self) -> EthrMutexGuard<'static> {
        Pin::static_ref(&self.lock).lock()
    }

    /// Put a session on `erts_trace_cleaner_wait_list` after the breakpoint barrier.
    // Port of `erl_bif_trace.c:553-599` (smp_bp_finisher), OTP-29.1.1.
    pub(crate) fn push_wait(&'static self, session: &SessionRef) {
        let _lock = self.lock();
        let node = session.clone().into_raw();
        // SAFETY: The lock protects the wait list and the links of its nodes. The transferred
        // counted reference keeps the linked node alive until it is released from the do list.
        unsafe {
            let wait = &mut *self.wait.get();
            let links = &mut *session.get().links.0.get();
            links.next = *wait;
            links.prev = None;
            *wait = Some(node);
        }
    }

    /// Visit the `erts_trace_cleaner_do_list` of the current cleaning round.
    // Port of `erl_bif_trace.c:680-729` (handle_trace_clean_rpc), OTP-29.1.1.
    pub(crate) fn walk_do(&self, mut visit: impl for<'a> FnMut(&'a ErtsTraceSession)) {
        // SAFETY: erts_trace_cleaner runs the trace_clean rpcs of a round only between two
        // `erts_trace_cleaner_check/0` calls, so the do list and its links do not change here.
        let mut current = unsafe { *self.do_list.get() };
        while let Some(node) = current {
            // SAFETY: Each cleaner-linked node owns a counted reference until round advancement.
            let session = unsafe { node.as_ref() };
            // SAFETY: As above, the do list links are stable during the round.
            current = unsafe { (*session.links.0.get()).next };
            visit(session);
        }
    }

    /// Release the previous round, then promote the wait list to the do list.
    // Port of `erl_bif_trace.c:605-646` (erts_trace_cleaner_check_0), OTP-29.1.1.
    pub(crate) fn advance_round(
        &'static self,
        mut release: impl for<'a> FnMut(&'a ErtsTraceSession),
    ) -> bool {
        // SAFETY: Only the cleaner process calls erts_trace_cleaner_check/0, after the rpcs of
        // the round have completed; nothing else reads or writes the do list now.
        let mut current = unsafe { (*self.do_list.get()).take() };
        while let Some(node) = current {
            // SAFETY: The do-list-owned counted reference keeps this node alive through release.
            let session = unsafe { node.as_ref() };
            // SAFETY: The node is on the cleaner-owned do list, as above.
            current = unsafe { (*session.links.0.get()).next };
            release(session);
            // SAFETY: As above; the node is removed from the do chain.
            unsafe { *session.links.0.get() = Links::default() };
            // SAFETY: `push_wait` transferred exactly one counted session reference to this node.
            drop(unsafe { SessionRef::from_raw(node) });
        }
        let _lock = self.lock();
        // SAFETY: The lock protects the wait list; the do list is cleaner-owned, as above.
        unsafe {
            *self.do_list.get() = (*self.wait.get()).take();
            (*self.do_list.get()).is_some()
        }
    }
}

// SAFETY: The wait list is accessed only while `lock` is held, and the do list only by the
// cleaner round that owns it. Each linked node has an explicit session reference.
unsafe impl Send for TraceCleanerLists {}
// SAFETY: As for Send.
unsafe impl Sync for TraceCleanerLists {}

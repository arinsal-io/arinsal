//! Intrusive trace-session links guarded by the ERTS list locks.
//!
//! Port of `erts/emulator/beam/erl_trace.c` and `erl_bif_trace.c` (OTP-29.1.1).

use super::tracer_nif::TracerFuncs;
use super::{ErtsTraceSession, ErtsTracerOpt, ErtsTracingEvent, PROCS};
use crate::natives::erl_nif::ModuleNifPtr;
use crate::trace_bp::OnLoadPattern;
use arinsal_alloc::ethread::{
    ErtsMtx, ErtsRwMtx, EthrMutexGuard, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexType,
};
use arinsal_alloc::hash::{Hash, HashBucket, HashEntry, HashFunctions, HashValue};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::message::NodeFragment;
use arinsal_term::raw::Cons;
use arinsal_term::{Atom, MagicBin, MagicDestructor, MagicPayload, Term, ZeroCountMagicBin, atoms};
use arinsal_thr_progress::{ErtsThrPrgrLaterOp, UnmanagedDelay};
use std::cell::UnsafeCell;
use std::mem::{ManuallyDrop, MaybeUninit, offset_of};
use std::ops::Deref;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

/// Trace a receive operation under the port lock, with no process locks held.
// Port of erts/emulator/beam/erl_trace.c (trace_port_receive), OTP-29.1.1.
pub(crate) fn trace_port_receive(
    port: crate::port::Port,
    caller: Term,
    args: super::PortReceive<'_>,
) {
    let mut next = port.tracee().with(port, |refs| refs.first_ref);
    while let Some(pointer) = next {
        // SAFETY: the port lock protects this ref. Save its successor before an enabled
        // check can delete the current one.
        let reference = unsafe { pointer.as_ref() };
        next = reference.next;
        if reference.flags() & super::RECEIVE != 0 {
            trace_port_session_receive(port, reference, caller, args);
        }
    }
}

// Port of erts/emulator/beam/erl_trace.c (trace_port_session_receive), OTP-29.1.1.
fn trace_port_session_receive(
    port: crate::port::Port,
    reference: &super::TracerRef,
    caller: Term,
    args: super::PortReceive<'_>,
) {
    use super::PortReceive;
    use arinsal_term::{heap_bits_size, raw::cons_at, tuple2_at};

    let tracer = reference.tracer.word();
    let flags = reference.flags();
    let session = reference.session;
    let mut tnif = None;
    match super::is_tracer_ref_enabled(
        (session.is_alive(), tracer),
        port.id(),
        Some(&mut tnif),
        ErtsTracerOpt::EReceive,
        atoms::RECEIVE,
    ) {
        Some(true) => {}
        Some(false) => return,
        None => {
            if super::may_remove_tracer_ref() {
                super::change_port_tracer_refs(&port, |refs| {
                    refs.retain(|reference| reference.session.key() != session.key());
                });
            }
            return;
        }
    }

    const REFC_BITS_SIZE: usize = 8;
    const LOCAL_HEAP_SIZE: usize = 3 + 3 + 3 + heap_bits_size(64 * 8);
    let mut local_heap = [MaybeUninit::<u64>::uninit(); LOCAL_HEAP_SIZE];
    let mut hp = local_heap.as_mut_ptr().cast();
    let mut orig_heap = None;
    let mut binary = None;

    let message = match args {
        PortReceive::Close => None,
        PortReceive::Command(bytes) => {
            let arg = trace_port_tmp_binary(&mut hp, bytes, &mut binary);
            Some((atoms::COMMAND, arg))
        }
        PortReceive::Indexed(what, index, bytes) => {
            let binary = trace_port_tmp_binary(&mut hp, bytes, &mut binary);
            let arg = tuple2_at(hp, Term::make_small(i64::from(index)), binary);
            hp = hp.wrapping_add(3);
            Some((what, arg))
        }
        PortReceive::Commandv(ev) => {
            let words = 6 + ev.vsize as usize * (2 + REFC_BITS_SIZE);
            if words > LOCAL_HEAP_SIZE {
                let block = AllocBlock::new(ErtsAlcType::TMP, words).unwrap_or_else(|_| {
                    arinsal_alloc::typed::erts_alloc_enomem(
                        ErtsAlcType::TMP,
                        words * size_of::<u64>(),
                    )
                });
                hp = orig_heap.insert(block).as_mut_ptr();
            }
            let mut arg = Term::NIL;
            for (binary, offset, len) in crate::drv::mem::iovec_segments(ev) {
                let wrapped = arinsal_term::raw::wrap_refc_bitstring_at(
                    hp,
                    binary,
                    binary.bytes_ptr(),
                    offset * 8,
                    len * 8,
                );
                hp = hp.wrapping_add(REFC_BITS_SIZE);
                arg = cons_at(hp, wrapped, arg);
                hp = hp.wrapping_add(2);
            }
            Some((atoms::COMMAND, arg))
        }
        PortReceive::Connect(pid) => Some((atoms::CONNECT, pid)),
    };
    let data = if let Some((what, arg)) = message {
        let tuple = tuple2_at(hp, Term::atom(what), arg);
        hp = hp.wrapping_add(3);
        tuple
    } else {
        Term::atom(atoms::CLOSE)
    };
    let data = tuple2_at(hp, caller, data);
    debug_assert!(
        orig_heap.is_some()
            || hp.wrapping_add(3)
                <= local_heap
                    .as_ptr()
                    .cast_mut()
                    .cast::<u64>()
                    .wrapping_add(LOCAL_HEAP_SIZE)
    );
    super::send_to_tracer_nif_raw(
        None,
        None,
        tracer,
        flags,
        port.id(),
        tnif,
        ErtsTracerOpt::TReceive,
        Term::atom(atoms::RECEIVE),
        data,
        None,
        Term::atom(atoms::TRUE),
    );
}

// Port of erts/emulator/beam/erl_trace.c (trace_port_tmp_binary), OTP-29.1.1.
fn trace_port_tmp_binary(
    hp: &mut *mut u64,
    bytes: &[u8],
    binary: &mut Option<arinsal_term::RefcBinary>,
) -> Term {
    let size = bytes.len() * 8;
    if bytes.len() <= 64 {
        // SAFETY: the local trace heap has room for the bitstring and is disjoint from bytes.
        let result = unsafe { arinsal_term::write_heap_bitstring(*hp, bytes, 0, size) };
        *hp = hp.wrapping_add(arinsal_term::heap_bits_size(size));
        return result;
    }

    let binary = binary.insert(arinsal_term::RefcBinary::new_uninit(bytes.len()));
    arinsal_term::raw::copy_to_binary_payload(binary.as_ptr().addr(), bytes);
    let result =
        arinsal_term::raw::wrap_refc_bitstring_at(*hp, binary.view(), binary.as_ptr(), 0, size);
    *hp = hp.wrapping_add(8);
    result
}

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

/// Emit a spawn event, sharing the tracee's MFA tuple across enabled tracers.
// Port of erts/emulator/beam/erl_trace.c (trace_proc_spawn), OTP-29.1.1.
#[cold]
pub(crate) fn trace_proc_spawn(
    tracee: &mut crate::CP<'_>,
    what: Atom,
    other: Term,
    (module, function, args): (Term, Term, Term),
) {
    let id = tracee.process().pid().into();
    let mut mfa = None;
    // SAFETY: the tracee's MAIN lock protects its ref list throughout the traversal.
    let mut next = unsafe { tracee.process().tracee().read(|refs| refs.first_ref) };
    while let Some(pointer) = next {
        // SAFETY: MAIN retains this ref, and a spawn event cannot unlink the tracer refs.
        let reference = unsafe { pointer.as_ref() };
        next = reference.next;
        let flags = reference.flags();
        if flags & PROCS == 0 {
            continue;
        }
        let tracer = reference.tracer.word();
        let mut tnif = None;
        if super::is_tracer_ref_enabled(
            (reference.session.is_alive(), tracer),
            id,
            Some(&mut tnif),
            ErtsTracerOpt::EProcs,
            what,
        ) == Some(true)
        {
            let mfa = *mfa.get_or_insert_with(|| {
                arinsal_term::TermBuilder::new(tracee.heap_mut()).tuple3(module, function, args)
            });
            super::send_to_tracer_nif_raw(
                None,
                Some(tracee.process()),
                tracer,
                flags,
                id,
                tnif,
                ErtsTracerOpt::TProcs,
                Term::atom(what),
                other,
                Some(mfa),
                Term::atom(atoms::TRUE),
            );
        }
    }
}

/// The current MFA tuple built by `trace_sched_session` under MAIN.
// Port of erts/emulator/beam/erl_trace.c:745-760 (trace_sched_session), OTP-29.1.1.
pub(super) fn running_mfa(p: NonNull<crate::Process>) -> Option<Term> {
    let p = p.as_ptr();
    // SAFETY: the scheduled process holds MAIN for the instruction pointer, current MFA,
    // NIF trap-wrapper slot and heap allocator fields used here.
    unsafe {
        let i = (*p).heap.abi.i.addr();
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
pub(crate) fn with_tracee_refs<R>(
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

/// One counted reference to a dynamic trace session: a count of the magic binary that holds it.
/// The legacy session is a static and is not counted.
pub struct SessionRef {
    ptr: NonNull<ErtsTraceSession>,
}

impl SessionRef {
    pub(crate) fn get(&self) -> &ErtsTraceSession {
        // SAFETY: A dynamic session's counted reference keeps its magic binary allocated; the
        // legacy session is a static.
        unsafe { self.ptr.as_ref() }
    }

    pub(crate) fn key(&self) -> u64 {
        self.get().key()
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.get().state.load(Ordering::Acquire) == super::TRACE_SESSION_ALIVE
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
        reference(self.get())
    }
}

impl Drop for SessionRef {
    // Port of erts/emulator/beam/erl_trace.c (erts_deref_trace_session), OTP-29.1.1.
    fn drop(&mut self) {
        if !self.get().is_legacy() {
            // `self` owns this count and gives it up.
            drop(ManuallyDrop::into_inner(counted_bin(self.ptr)));
        }
    }
}

/// `tracer_session_destructor` identifies the magic binaries that hold a session.
// Port of erts/emulator/beam/erl_bif_trace.c (tracer_session_destructor), OTP-29.1.1.
fn tracer_session_destructor(bin: ZeroCountMagicBin) -> bool {
    // Other threads may still read the session, so the destructor sees it shared.
    let free = bin
        .header()
        .downcast_ref::<ErtsTraceSession>()
        .is_some_and(super::tracer_session_destructor);
    // `free_session`: the session is DEAD and nothing else can reach it.
    free && bin.finalize_payload::<ErtsTraceSession>(|_, _| true)
}

// SAFETY: only this type uses `tracer_session_destructor`; it drops the payload exactly when it
// returns `true`, which it does once, for a DEAD session whose count reached zero.
unsafe impl MagicPayload for ErtsTraceSession {
    const DESTRUCTOR: MagicDestructor = tracer_session_destructor;
}

/// A non-owning session address stored in an `ErtsTracerRef`, like `ErtsTracerRef.session`.
///
/// The containing tracee lock keeps the link valid. Code that outlives that lock must first
/// acquire a `SessionRef` with `reference`. Equality is the erts pointer comparison
/// `a->session == b->session`.
#[derive(PartialEq, Eq)]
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

    /// The session, which the lock holding the stored pointer keeps from being freed.
    #[inline]
    pub(super) fn pinned(&self) -> &ErtsTraceSession {
        // SAFETY: Callers hold the lock of the tracee (or breakpoint) that stores this link, or
        // own a snapshot; `erts_trace_cleaner` removes every link before a session is DEAD, and
        // only a DEAD session is freed.
        unsafe { self.ptr.as_ref() }
    }

    /// Take a counted reference unless the session's count has reached zero.
    pub(crate) fn reference(&self) -> Option<SessionRef> {
        try_reference(self.pinned())
    }

    // Port of erts/emulator/beam/erl_trace.c (erts_ref_trace_session), OTP-29.1.1.
    pub(crate) fn erts_ref_trace_session(&self) -> SessionRef {
        reference(self.pinned())
    }

    pub(crate) fn key(&self) -> u64 {
        self.pinned().key()
    }

    pub(crate) fn weak_id(&self) -> i64 {
        self.pinned().weak_id()
    }

    pub(crate) fn name_atom(&self) -> arinsal_term::Atom {
        self.pinned().name_atom
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.pinned().state.load(Ordering::Acquire) == super::TRACE_SESSION_ALIVE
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
        let claimed = reference(session);
        session.destroy_pending.store(false, Ordering::Release);
        claimed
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

/// `erts_trace_session_list_lock`, guarding `erts_trace_session_0` and its `next` chain.
pub(crate) struct TraceSessionList {
    lock: StaticRwMtx<()>,
}

/// `erts_rwmtx_t erts_trace_session_list_lock`.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_trace_session_list_lock), OTP-29.1.1.
pub(crate) static ERTS_TRACE_SESSION_LIST_LOCK: TraceSessionList = TraceSessionList {
    lock: StaticRwMtx::new(()),
};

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
    /// `erts_rwmtx_init_opt(&erts_trace_session_list_lock, ...)`.
    // Port of erts/emulator/beam/erl_bif_trace.c (erts_bif_trace_init), OTP-29.1.1.
    pub(crate) fn init(&'static self) {
        // SAFETY: `erts_bif_trace_init` calls this once, from `erl_init` before any thread can
        // trace.
        unsafe { self.lock.init() };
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
        self.lock
            .with_read(|held| use_list(TraceSessionIter::new(held, head)))
    }

    pub(crate) fn write_with<R>(
        &'static self,
        head: &ErtsTraceSession,
        use_list: impl FnOnce(TraceSessionIter<'_>) -> R,
    ) -> R {
        self.lock
            .with_write(|held| use_list(TraceSessionIter::new(held, head)))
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

    /// Link a new session behind the head and give it its weak id.
    // Port of erts/emulator/beam/erl_bif_trace.c (erts_trace_session_init), OTP-29.1.1.
    pub(crate) fn insert_after_head(
        &'static self,
        head: &ErtsTraceSession,
        session: &ErtsTraceSession,
    ) {
        static NEXT_WEAK_ID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        let head = NonNull::from(head);
        let node = NonNull::from(session);
        self.lock.with_write(|_| {
            // `static Uint next_weak_id`, counted under the write lock.
            session.weak_id.store(
                NEXT_WEAK_ID.fetch_add(1, Ordering::Relaxed),
                Ordering::Relaxed,
            );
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
        });
    }

    /// Remove a dynamic session, as `trace_session_destroy` does.
    pub(crate) fn remove(&'static self, session: &ErtsTraceSession) {
        let node = NonNull::from(session);
        self.lock.with_write(|_| {
            // SAFETY: The write lock excludes all readers and writers of the session links. The
            // caller owns a counted reference and removes the node exactly once.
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
        });
    }
}

/// `erts_ref_trace_session`: count one more owner of a session.
// Port of erts/emulator/beam/erl_trace.c (erts_ref_trace_session), OTP-29.1.1.
pub(crate) fn reference(session: &ErtsTraceSession) -> SessionRef {
    let ptr = NonNull::from(session);
    if !session.is_legacy() {
        std::mem::forget(MagicBin::clone(&counted_bin(ptr)));
    }
    SessionRef { ptr }
}

/// `ERTS_MAGIC_BIN_FROM_DATA` of a dynamic session, without a count of its own: the caller
/// borrows it to count another owner, or takes over a count it already has.
fn counted_bin(session: NonNull<ErtsTraceSession>) -> ManuallyDrop<MagicBin> {
    // SAFETY: a dynamic session is the payload of a magic binary, allocated for as long as the
    // caller can name it. The handle releases nothing unless the caller takes it out.
    ManuallyDrop::new(unsafe { MagicBin::from_payload_ptr_held(session) })
}

/// `term_to_session`: resolve a weak id only when it cannot resurrect a dying session.
// Port of erts/emulator/beam/erl_bif_trace.c (term_to_session: erts_refc_inc_unless), OTP-29.1.1.
fn try_reference(session: &ErtsTraceSession) -> Option<SessionRef> {
    let ptr = NonNull::from(session);
    if !session.is_legacy() {
        // SAFETY: as in `reference`, the block of a session the caller can name is allocated.
        std::mem::forget(unsafe { MagicBin::retain_payload_unless_dead(ptr) }?);
    }
    Some(SessionRef { ptr })
}

/// `ErtsTracingEvent send_tracing[ERTS_NUM_BP_IX]` (and `receive_tracing`): read without a lock
/// in the active slot, written in the staging slot by the holder of code modification
/// permission and published by the `finish_bp` code barriers.
// Port of erts/emulator/beam/erl_trace.h (ErtsTraceSession) and erl_bif_trace.c
// (set_event_trace, clear_event_trace, consolidate_event_tracing), OTP-29.1.1.
pub(crate) struct TracingEvents(UnsafeCell<[ErtsTracingEvent; 2]>);

// SAFETY: see the type: no slot is written while a thread can read it.
unsafe impl Sync for TracingEvents {}

impl TracingEvents {
    /// Both slots on, without a match specification.
    pub(super) const fn new() -> Self {
        Self(UnsafeCell::new([const { ErtsTracingEvent::new(true) }; 2]))
    }

    fn slot(&self, ix: usize) -> *mut ErtsTracingEvent {
        self.0.get().cast::<ErtsTracingEvent>().wrapping_add(ix)
    }

    /// `&te[erts_active_bp_ix()]`, valid until this thread's next thread progress. An unmanaged
    /// thread delays thread progress while it uses it.
    #[inline]
    pub(super) fn active(&self) -> &ErtsTracingEvent {
        // SAFETY: the active slot is not written; after it becomes the staging slot its next
        // writer waits for a code barrier, which this thread has not passed.
        unsafe { &*self.slot(crate::trace_bp::erts_active_bp_ix()) }
    }

    /// Write `te[erts_staging_bp_ix()]`. The caller holds code modification permission.
    pub(super) fn set_staging(&self, event: ErtsTracingEvent) {
        // SAFETY: no thread reads the staging slot, and the permission excludes other writers.
        unsafe { *self.slot(crate::trace_bp::erts_staging_bp_ix()) = event };
    }
}

/// The `on_load_*` fields of an `ErtsTraceSession`: written by the holder of code modification
/// permission, read by it or with thread progress blocked.
// Port of erts/emulator/beam/erl_trace.h (ErtsTraceSession on_load_*), OTP-29.1.1.
pub(crate) struct OnLoadFields(UnsafeCell<OnLoadPattern>);

// SAFETY: see the type.
unsafe impl Sync for OnLoadFields {}

impl OnLoadFields {
    pub(super) const fn new() -> Self {
        Self(UnsafeCell::new(OnLoadPattern::off()))
    }

    /// Read the fields. The caller holds code modification permission, or thread progress is
    /// blocked.
    pub(crate) fn with<R>(&self, read: impl FnOnce(&OnLoadPattern) -> R) -> R {
        // SAFETY: the writers hold code modification permission, see above; `read` does not
        // change a trace pattern of `on_load`.
        read(unsafe { &*self.0.get() })
    }

    /// Change the fields. The caller holds code modification permission.
    pub(crate) fn with_mut<R>(&self, change: impl FnOnce(&mut OnLoadPattern) -> R) -> R {
        // SAFETY: the permission excludes every other writer and reader; `change` does not
        // reach these fields again.
        change(unsafe { &mut *self.0.get() })
    }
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

/// The memory of an `ErtsTracer` that is a list: `[Module | State]` and the later-op node that
/// frees it.
// Port of erts/emulator/beam/erl_trace.c (erts_tracer_update_impl: the cons cell, the
// ErtsThrPrgrLaterOp and, for a state that is not an immediate, the heap fragment of the
// state), OTP-29.1.1.
#[repr(C)]
struct TracerBlock {
    /// The cons cell; the tracer word points here.
    cons: [u64; 2],
    lop: ErtsThrPrgrLaterOp,
    /// The words and off-heap list of a boxed or list state.
    state: Option<NodeFragment>,
}

const TRACER_BLOCK_WORDS: usize = size_of::<TracerBlock>().div_ceil(size_of::<u64>());

/// An `ErtsTracer` field: NIL, a local pid, or `[Module | State]` in memory the field owns.
///
/// [`word`](Self::word) lends the tracer as erts copies `ref->tracer`: replacing or dropping the
/// field frees the memory only after thread progress, so a scheduler may use the word until it
/// next reports progress.
// Port of erts/emulator/beam/erl_trace.h (ErtsTracer, erts_tracer_update, ERTS_TRACER_CLEAR),
// OTP-29.1.1.
#[repr(transparent)]
pub struct ErtsTracer(Term);

impl ErtsTracer {
    /// `erts_tracer_nil`.
    pub(crate) const fn nil() -> Self {
        Self(Term::NIL)
    }

    /// A field holding a copy of `tracer`.
    pub(crate) fn new(tracer: Term) -> Self {
        let mut field = Self::nil();
        field.update(tracer);
        field
    }

    /// The tracer word.
    #[inline(always)]
    pub(crate) fn word(&self) -> Term {
        self.0
    }

    /// `ERTS_TRACER_IS_NIL`.
    #[inline(always)]
    pub(crate) fn is_nil(&self) -> bool {
        self.0 == Term::NIL
    }

    /// `erts_tracer_update(&field, new_tracer)`.
    // Port of erts/emulator/beam/erl_trace.c (erts_tracer_update_impl), OTP-29.1.1.
    pub(crate) fn update(&mut self, new_tracer: Term) {
        if self.0 == new_tracer {
            return;
        }
        // The copy is made first: `new_tracer` may be part of the tracer being replaced.
        let old = std::mem::replace(&mut self.0, copy_tracer(new_tracer));
        free_tracer_later(old);
    }
}

impl Default for ErtsTracer {
    fn default() -> Self {
        Self::nil()
    }
}

impl Clone for ErtsTracer {
    fn clone(&self) -> Self {
        Self::new(self.0)
    }
}

impl Drop for ErtsTracer {
    fn drop(&mut self) {
        free_tracer_later(self.0);
    }
}

impl PartialEq for ErtsTracer {
    // `ERTS_TRACER_COMPARE`.
    fn eq(&self, other: &Self) -> bool {
        arinsal_term::exact_eq(self.0, other.0)
    }
}

impl std::fmt::Debug for ErtsTracer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// The owned tracer word of `copy`: `[erl_tracer | Pid]` is the pid itself.
// Port of erts/emulator/beam/erl_trace.c (erts_tracer_update_impl, new_tracer), OTP-29.1.1.
fn copy_tracer(new_tracer: Term) -> Term {
    let Ok(cell) = Cons::try_from(new_tracer) else {
        debug_assert!(new_tracer == Term::NIL || new_tracer.is_pid());
        return new_tracer;
    };
    let (module, state) = (cell.head(), cell.tail());
    if module == Term::atom(atoms::ERL_TRACER) && state.is_pid() {
        return state;
    }
    let (state, fragment) = if state.is_immed() {
        (state, None)
    } else {
        let words = arinsal_term::size_object(state);
        let mut fragment = NodeFragment::new_message_buffer(words);
        let state = arinsal_term::copy_struct(state, &mut fragment.fragment_mut(), words);
        (state, Some(fragment))
    };
    let block = alloc_value(
        ErtsAlcType::HEAP_FRAG,
        TRACER_BLOCK_WORDS,
        TracerBlock {
            cons: [0; 2],
            lop: ErtsThrPrgrLaterOp::new(),
            state: fragment,
        },
    );
    // The cons cell is the first field, so the term's address is the block's.
    arinsal_term::cons_at(block.cast::<u64>(), module, state)
}

/// Schedule the memory of an owned tracer word for freeing once no scheduler can still use it.
// Port of erts/emulator/beam/erl_trace.c (erts_tracer_update_impl,
// erts_schedule_thr_prgr_later_cleanup_op), OTP-29.1.1.
fn free_tracer_later(tracer: Term) {
    if tracer.is_immed() {
        return;
    }
    let block = std::ptr::with_exposed_provenance_mut::<TracerBlock>((tracer.word() & !3) as usize);
    let lop = block
        .wrapping_byte_add(offset_of!(TracerBlock, lop))
        .cast::<ErtsThrPrgrLaterOp>();
    let state_words = Cons::try_from(tracer).map_or(0, |cell| {
        let state = cell.tail();
        if state.is_immed() {
            0
        } else {
            arinsal_term::size_object(state)
        }
    });
    let size = size_of::<TracerBlock>() + state_words * size_of::<u64>();
    crate::erl_process::erts_schedule_thr_prgr_later_cleanup_op(
        free_tracer,
        block.cast(),
        lop,
        size,
    );
}

// Port of erts/emulator/beam/erl_trace.c (free_tracer), OTP-29.1.1.
fn free_tracer(data: *mut ()) {
    free_value(
        data.cast::<TracerBlock>(),
        ErtsAlcType::HEAP_FRAG,
        TRACER_BLOCK_WORDS,
    );
}

/// An owned `ErtsTracer` field that schedulers read while its writer replaces it:
/// `BpMetaTracer.tracer` and the tracers of an `ErtsTraceSession`.
// Port of erts/emulator/beam/beam_bp.h (BpMetaTracer), beam_bp.c (do_session_breakpoint, the
// meta tracer cmpxchg) and erl_trace.h (ErtsTraceSession tracer, new_procs_tracer,
// new_ports_tracer: plain `ErtsTracer` words), OTP-29.1.1.
#[repr(transparent)]
pub(crate) struct AtomicErtsTracer(AtomicU64);

impl AtomicErtsTracer {
    /// A field holding `erts_tracer_nil`.
    pub(crate) const fn nil() -> Self {
        Self(AtomicU64::new(Term::NIL.word()))
    }

    /// Take over the tracer of `tracer`.
    pub(crate) fn new(tracer: ErtsTracer) -> Self {
        Self(AtomicU64::new(std::mem::ManuallyDrop::new(tracer).0.word()))
    }

    /// `erts_atomic_read_nob`: the tracer word.
    #[inline]
    pub(crate) fn load(&self) -> Term {
        crate::native_hooks::from_raw(self.0.load(Ordering::Relaxed))
    }

    /// `erts_tracer_update(&field, tracer)`. The `swap` hands each replaced tracer to one
    /// caller, which frees it.
    pub(crate) fn update(&self, tracer: Term) {
        if self.load() == tracer {
            return;
        }
        // The copy is made first: `tracer` may be part of the tracer being replaced.
        let new = std::mem::ManuallyDrop::new(ErtsTracer::new(tracer));
        let old = self.0.swap(new.0.word(), Ordering::AcqRel);
        drop(ErtsTracer(crate::native_hooks::from_raw(old)));
    }

    /// Replace the tracer `old` read by [`load`](Self::load) with nil and free it, unless
    /// another scheduler has replaced it meanwhile.
    pub(crate) fn clear(&self, old: Term) {
        if self
            .0
            .compare_exchange(
                old.word(),
                Term::NIL.word(),
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            drop(ErtsTracer(old));
        }
    }
}

impl Drop for AtomicErtsTracer {
    fn drop(&mut self) {
        drop(ErtsTracer(self.load()));
    }
}

/// One tracer module of `tracer_hash`.
// Port of erts/emulator/beam/erl_trace.c (struct ErtsTracerNif_), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsTracerNif {
    hb: HashBucket,
    module: Atom,
    pub(super) nif_mod: ModuleNifPtr,
    /// `tracers[].cb->fptr`; the arity is the template's.
    pub(super) tracers: TracerFuncs,
    /// Frees the entry after `erts_tracer_nif_clear` (see [`TracerNifRef`]).
    lop: ErtsThrPrgrLaterOp,
}

impl HashEntry for ErtsTracerNif {}

const TRACER_NIF_WORDS: usize = size_of::<ErtsTracerNif>().div_ceil(size_of::<u64>());

/// `tracer_hash` is keyed by the module; `load` is the rest of the template `hash_put` copies.
struct TracerTmpl<'a> {
    module: Atom,
    load: Option<(ModuleNifPtr, &'a TracerFuncs)>,
}

// Port of erts/emulator/beam/erl_trace.c (tracer_hash_fun, tracer_cmp_fun, tracer_alloc_fun,
// tracer_free_fun), OTP-29.1.1.
struct TracerHashFunctions;

impl HashFunctions for TracerHashFunctions {
    type Entry = ErtsTracerNif;
    type Template<'a> = TracerTmpl<'a>;

    #[inline]
    fn hash(&self, tmpl: &TracerTmpl<'_>) -> HashValue {
        // `erts_internal_hash(module)`: the table's fibonacci slot map spreads the index.
        u64::from(tmpl.module.0)
    }

    #[inline]
    fn cmp(&self, tmpl: &TracerTmpl<'_>, entry: &ErtsTracerNif) -> bool {
        tmpl.module == entry.module
    }

    fn alloc(&self, tmpl: &TracerTmpl<'_>) -> *mut ErtsTracerNif {
        let (nif_mod, tracers) = tmpl.load.expect("hash_put takes a loaded template");
        alloc_value(
            ErtsAlcType::TRACER_NIF,
            TRACER_NIF_WORDS,
            ErtsTracerNif {
                hb: HashBucket::new(),
                module: tmpl.module,
                nif_mod,
                tracers: *tracers,
                lop: ErtsThrPrgrLaterOp::new(),
            },
        )
    }

    /// Deferred by thread progress for the readers holding a [`TracerNifRef`].
    fn free(&self, addr: usize) {
        let tnif = std::ptr::with_exposed_provenance_mut::<ErtsTracerNif>(addr);
        let lop = tnif
            .wrapping_byte_add(offset_of!(ErtsTracerNif, lop))
            .cast::<ErtsThrPrgrLaterOp>();
        crate::erl_process::erts_schedule_thr_prgr_later_cleanup_op(
            destroy_tracer_nif,
            tnif.cast(),
            lop,
            size_of::<ErtsTracerNif>(),
        );
    }
}

fn destroy_tracer_nif(data: *mut ()) {
    free_value(
        data.cast::<ErtsTracerNif>(),
        ErtsAlcType::TRACER_NIF,
        TRACER_NIF_WORDS,
    );
}

/// `erts_alloc` a block of `ty` and move `value` into it. `words` covers `T`.
fn alloc_value<T>(ty: ErtsAlcType, words: usize, value: T) -> *mut T {
    assert!(words * size_of::<u64>() >= size_of::<T>() && align_of::<T>() <= align_of::<u64>());
    let block = AllocBlock::new(ty, words)
        .expect("erts_alloc: out of memory for tracing")
        .into_raw()
        .cast::<T>()
        .as_ptr();
    // SAFETY: the fresh block is word aligned and large enough for one `T`.
    unsafe { block.write(value) };
    block.expose_provenance() as *mut T
}

/// Drop and free a value of [`alloc_value`]. Only the later ops of this module call it, once
/// for each block they were scheduled with, after thread progress.
fn free_value<T>(value: *mut T, ty: ErtsAlcType, words: usize) {
    let value = NonNull::new(value).expect("a scheduled block");
    // SAFETY: the block came from `alloc_value(ty, words, _)`, thread progress has passed since
    // its owner gave it up, and its one later op runs once.
    unsafe {
        std::ptr::drop_in_place(value.as_ptr());
        drop(AllocBlock::from_raw(value.cast(), ty, words));
    }
}

/// A `static erts_rwmtx_t` and the data it guards, set up by `erts_init_trace`: the shape of
/// `tracer_mtx`, `sys_trace_rwmtx` and `erts_trace_session_list_lock`.
pub(crate) struct StaticRwMtx<T> {
    mtx: UnsafeCell<MaybeUninit<ErtsRwMtx>>,
    data: UnsafeCell<T>,
}

// SAFETY: `init` writes `mtx` once, in single-threaded `erl_init` before any lock; `data` is
// only reached while `mtx` is held. Every instance is a static of a trace lock above.
unsafe impl<T> Sync for StaticRwMtx<T> {}

impl<T> StaticRwMtx<T> {
    pub(crate) const fn new(data: T) -> Self {
        Self {
            mtx: UnsafeCell::new(MaybeUninit::uninit()),
            data: UnsafeCell::new(data),
        }
    }

    /// `erts_rwmtx_init_opt` with the options of the trace locks: extremely frequent read,
    /// long lived.
    ///
    /// # Safety
    /// Called once, from `erl_init` before any other thread exists. The other methods are only
    /// reached after that.
    pub(crate) unsafe fn init(&self) {
        let lock = ErtsRwMtx::with_options(EthrRwMutexOptions {
            kind: EthrRwMutexType::ExtremelyFrequentRead,
            lived: EthrRwMutexLived::Long,
            ..Default::default()
        });
        // SAFETY: the caller guarantees that nothing reads or borrows the cell now.
        unsafe { (*self.mtx.get()).write(lock) };
    }

    #[inline]
    fn mtx(&'static self) -> Pin<&'static ErtsRwMtx> {
        // SAFETY: `erts_init_trace` initializes the lock during `erl_init`, before any code can
        // be loaded or traced; it is never written again.
        Pin::static_ref(unsafe { (*self.mtx.get()).assume_init_ref() })
    }

    /// Run `read` under the read lock.
    #[inline]
    pub(crate) fn with_read<R>(&'static self, read: impl FnOnce(&T) -> R) -> R {
        let _held = self.mtx().read();
        // SAFETY: the read lock excludes writers while `read` runs.
        read(unsafe { &*self.data.get() })
    }

    /// Run `change` under the write lock.
    #[inline]
    pub(crate) fn with_write<R>(&'static self, change: impl FnOnce(&mut T) -> R) -> R {
        let _held = self.mtx().write();
        // SAFETY: the write lock excludes every other reader and writer while `change` runs.
        change(unsafe { &mut *self.data.get() })
    }
}

/// `static Hash *tracer_hash` (`None` is `NULL`) under `static erts_rwmtx_t tracer_mtx`.
// Port of erts/emulator/beam/erl_trace.c (tracer_hash, tracer_mtx), OTP-29.1.1.
static TRACER: StaticRwMtx<Option<Hash>> = StaticRwMtx::new(None);

/// `erts_rwmtx_init_opt(&tracer_mtx, ...)`.
// Port of erts/emulator/beam/erl_trace.c (init_tracer_nif), OTP-29.1.1.
pub(super) fn init_tracer_mtx() {
    // SAFETY: `erts_init_trace` calls this once during `erl_init`, before any scheduler thread.
    unsafe { TRACER.init() };
}

/// `hash_get(tracer_hash, &tnif_tmpl)` under the read lock of `tracer_mtx`.
#[inline]
pub(super) fn tracer_hash_get(module: Atom) -> Option<TracerNifRef> {
    // ERTS_LC_ASSERT(erts_thr_progress_lc_is_delaying() || erts_get_scheduler_id() > 0): a
    // managed thread takes no handle.
    let delay = crate::erts_thr_progress_unmanaged_delay();
    let tmpl = TracerTmpl { module, load: None };
    TRACER.with_read(|hash| {
        hash.as_ref()?
            .get(&TracerHashFunctions, &tmpl)
            .map(|entry| TracerNifRef {
                tnif: NonNull::from(entry),
                _delay: delay,
            })
    })
}

/// `hash_put(tracer_hash, &tnif_tmpl)`.
pub(super) fn tracer_hash_put(module: Atom, nif_mod: ModuleNifPtr, tracers: &TracerFuncs) {
    let tmpl = TracerTmpl {
        module,
        load: Some((nif_mod, tracers)),
    };
    TRACER.with_write(|hash| {
        hash.as_mut()
            .expect("init_tracer_nif made tracer_hash")
            .put(&TracerHashFunctions, &tmpl);
    });
}

/// Replace a missing or non-empty `tracer_hash` by an empty one (`hash_delete`, `hash_new`).
// Port of erts/emulator/beam/erl_trace.c (erts_tracer_nif_clear), OTP-29.1.1.
pub(super) fn tracer_hash_clear() {
    if TRACER.with_read(|hash| hash.as_ref().is_some_and(|hash| hash.num_objects() == 0)) {
        return;
    }
    TRACER.with_write(|hash| {
        if let Some(hash) = hash.take() {
            hash.delete(&TracerHashFunctions);
        }
        *hash = Some(Hash::init(ErtsAlcType::TRACER_NIF, "tracer_hash", 10));
    });
}

/// An `ErtsTracerNif *` found in `tracer_hash`. `erts_tracer_nif_clear` frees an entry only
/// after thread progress, which a managed thread does not pass while it runs the callback and
/// which an unmanaged thread delays with the handle kept here.
pub(crate) struct TracerNifRef {
    tnif: NonNull<ErtsTracerNif>,
    _delay: UnmanagedDelay,
}

impl Deref for TracerNifRef {
    type Target = ErtsTracerNif;

    #[inline]
    fn deref(&self) -> &ErtsTracerNif {
        // SAFETY: see the type: only `tracer_hash_get` makes one, and the entry outlives the
        // thread progress delay it holds.
        unsafe { self.tnif.as_ref() }
    }
}

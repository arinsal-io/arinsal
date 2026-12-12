//! Process state word and signal in-queue buffer allocation.
//!
//! Port of erts/emulator/beam/erl_process.h (`erts_atomic32_t state` in `struct process`),
//! erl_message.h (ErtsSignalInQueueBufferArray), and erl_proc_sig_queue.c/.h, OTP-29.1.1.

use super::{BUFFER_ENQUEUES_TO_KEEP, BUFFER_FLUSH_ROUNDS, SIGNAL_BUFFER_COUNT, SignalBuffer};
use super::{ErtsSignalInQueue, InqField, NodePtr, RecvMarker, into_node};
use crate::message::{ErtsMessageRef as Sig, OwnedSignal, SignalHost};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_thr_progress::erts_thr_progress_unmanaged_delay;
use arinsal_thr_progress::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_thr_progress::raw::ErtsThrPrgrLaterOp;
use std::cell::UnsafeCell;
use std::mem::{MaybeUninit, align_of, size_of};
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// The signal a node unlinked from a queue holds.
#[inline(always)]
pub fn owned_signal<T: SignalHost>(node: NodePtr) -> OwnedSignal<T> {
    // SAFETY: the queue owned the node, which came from `OwnedSignal::into_raw` of the signal
    // type its tag names, and the caller has unlinked it.
    unsafe { OwnedSignal::from_raw(node.cast()) }
}

// SAFETY: the queue links nodes it owns; the lock of the process or sender buffer that holds
// it serializes every access.
unsafe impl Send for ErtsSignalInQueue {}

// SAFETY: a marker is owned by its block; `prev_next` only names a field of the same process's
// queues.
unsafe impl Send for RecvMarker {}

impl RecvMarker {
    /// `ERL_MESSAGE_TERM` of a linked receive marker during process inspection.
    // Port of erts/emulator/beam/erl_message.h (ERL_MESSAGE_TERM) and break.c
    // (print_process_info), OTP-29.1.1.
    pub fn message_term(&self) -> crate::Term {
        crate::Term(Sig::tag(NonNull::from(&self.header).cast()) as u64)
    }

    /// Repair a successor receive marker's `prev_next` after unlinking a message.
    ///
    /// Contract (as every node accessor): `node` is a live node the caller, holding MAIN, has
    /// just linked at `field`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2378-2379, OTP-29.1.1.
    #[inline(always)]
    pub fn set_prev_next_at(node: NodePtr, field: InqField) {
        if let Some(mut marker) = Self::of(node) {
            // SAFETY: the marker tag identified this live node as a queue-owned
            // ErtsRecvMarker, which the caller just linked at `field`.
            unsafe { marker.as_mut().prev_next = field };
        }
    }
}

// The C union pads the size to a cache line without raising the allocator alignment.
// Port of erts/emulator/beam/erl_message.h (ErtsSignalInQueueBuffer), OTP-29.1.1.
const CACHE_LINE_SIZE: usize = 64;
const SLOT_SIZE: usize = size_of::<ErtsSignalInQueueBuffer>();

/// `ErtsSignalInQueueBuffer`: the slot's `erts_mtx_t lock` followed by the fields it guards.
/// Only `install_locked` creates one, in place in its array block, which is never moved.
// Port of erts/emulator/beam/erl_message.h (ErtsSignalInQueueBuffer), OTP-29.1.1.
#[repr(C)]
pub struct ErtsSignalInQueueBuffer {
    lock: ErtsMtx,
    fields: UnsafeCell<SignalBuffer>,
}

/// A slot whose `lock` is held; dropping it is `erts_mtx_unlock(&buffer->lock)`.
pub struct SignalBufferGuard<'a> {
    _held: EthrMutexGuard<'a>,
    fields: &'a mut SignalBuffer,
}

impl ErtsSignalInQueueBuffer {
    /// `erts_mtx_lock(&buffer->lock)`.
    #[inline]
    pub fn lock(&self) -> SignalBufferGuard<'_> {
        // SAFETY: a slot only exists in place in its array block, which is freed (and the lock
        // destroyed) by `free_array` and never moved.
        let _held = unsafe { Pin::new_unchecked(&self.lock) }.lock();
        SignalBufferGuard {
            _held,
            // SAFETY: `_held` holds the slot's lock for the guard's lifetime, so this is the
            // only reference to the fields.
            fields: unsafe { &mut *self.fields.get() },
        }
    }

    fn get_mut(&mut self) -> &mut SignalBuffer {
        self.fields.get_mut()
    }
}

impl Deref for SignalBufferGuard<'_> {
    type Target = SignalBuffer;
    #[inline]
    fn deref(&self) -> &SignalBuffer {
        self.fields
    }
}

impl DerefMut for SignalBufferGuard<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut SignalBuffer {
        self.fields
    }
}

#[repr(C)]
pub struct PaddedBuffer {
    pub buffer: ErtsSignalInQueueBuffer,
    padding: MaybeUninit<[u8; SLOT_SIZE.next_multiple_of(CACHE_LINE_SIZE) - SLOT_SIZE]>,
}

#[repr(C)]
struct BufferStats {
    rounds_left: usize,
    enqueues: usize,
    alive: i32,
}

#[repr(C)]
struct BufferArrayTail {
    free_item: UnsafeCell<ErtsThrPrgrLaterOp>,
    nonempty_slots: AtomicU64,
    nonmsgs_in_slots: AtomicU32,
    msgs_in_slots: AtomicU32,
    dirty_refc: AtomicUsize,
    stats: UnsafeCell<BufferStats>,
}

// Port of erts/emulator/beam/erl_message.h (ErtsSignalInQueueBufferArray), OTP-29.1.1.
#[repr(C)]
pub struct SignalBuffers {
    pub slots: [PaddedBuffer; SIGNAL_BUFFER_COUNT],
    tail: BufferArrayTail,
}

// erl_alloc.c erts_alloc_init: fix_type_sizes[SIGQ_BUFFERS] = sizeof(ErtsSignalInQueueBufferArray).
const _: () = assert!(size_of::<SignalBuffers>() == arinsal_alloc::typed::SIGQ_BUFFERS_SIZE);

// SAFETY: each slot owns its queue under its own mutex. MSGQ serializes stats access;
// only the normal scheduler that owns the deferred operation accesses free_item.
unsafe impl Sync for SignalBuffers {}

impl SignalBuffers {
    pub fn nonempty_slots(&self) -> &AtomicU64 {
        &self.tail.nonempty_slots
    }

    pub fn nonmsgs_in_slots(&self) -> &AtomicU32 {
        &self.tail.nonmsgs_in_slots
    }

    pub fn msgs_in_slots(&self) -> &AtomicU32 {
        &self.tail.msgs_in_slots
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_sig_queue_flush_buffers),
    // OTP-29.1.1.
    pub fn record_flush_locked(&self, enqueues: usize) -> bool {
        // SAFETY: the MSGQ lock serializes every stats read and write.
        let stats = unsafe { &mut *self.tail.stats.get() };
        stats.enqueues += enqueues;
        stats.rounds_left -= 1;
        if stats.rounds_left != 0 {
            return false;
        }
        if stats.enqueues < BUFFER_ENQUEUES_TO_KEEP {
            return true;
        }
        stats.rounds_left = BUFFER_FLUSH_ROUNDS;
        stats.enqueues = 0;
        false
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_queue_force_buffers),
    // OTP-29.1.1.
    pub fn force_locked(&self) {
        // SAFETY: the MSGQ lock serializes every stats read and write.
        unsafe { (*self.tail.stats.get()).rounds_left = usize::MAX };
    }
}

/// `p->sig_inq_buffers`, published and cleared under ERTS_PROC_LOCK_MSGQ: an `erts_atomic_t`
/// word holding the `ErtsSignalInQueueBufferArray *`, 0 while none is installed.
// Port of erts/emulator/beam/erl_process.h (`erts_atomic_t sig_inq_buffers`), OTP-29.1.1.
#[repr(transparent)]
pub struct BufferArraySlot(AtomicUsize);

impl Default for BufferArraySlot {
    fn default() -> Self {
        Self::new()
    }
}

impl BufferArraySlot {
    pub const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    pub fn is_occupied(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_queue_maybe_install_buffers),
    // OTP-29.1.1.
    pub fn install_locked(&self) {
        let bytes = size_of::<SignalBuffers>();
        const {
            assert!(align_of::<SignalBuffers>() <= align_of::<usize>());
            assert!(size_of::<ErtsSignalInQueueBuffer>() == SLOT_SIZE);
        };
        let block = erts_alloc(ErtsAlcType::SIGQ_BUFFERS, bytes);
        let buffers = block.cast::<SignalBuffers>().as_ptr();
        // SAFETY: the fresh, aligned block has room for the tail and all slots.
        let tail = unsafe { &raw mut (*buffers).tail };
        // SAFETY: the unpublished allocation gives this caller exclusive access to its tail.
        unsafe {
            tail.write(BufferArrayTail {
                free_item: UnsafeCell::new(ErtsThrPrgrLaterOp::new()),
                nonempty_slots: AtomicU64::new(0),
                nonmsgs_in_slots: AtomicU32::new(0),
                msgs_in_slots: AtomicU32::new(0),
                dirty_refc: AtomicUsize::new(1),
                stats: UnsafeCell::new(BufferStats {
                    rounds_left: BUFFER_FLUSH_ROUNDS,
                    enqueues: 0,
                    alive: 1,
                }),
            });
        }
        // SAFETY: the allocation contains the full slot array.
        let slots = unsafe { (&raw mut (*buffers).slots).cast::<PaddedBuffer>() };
        for i in 0..SIGNAL_BUFFER_COUNT {
            // SAFETY: i is within the slot array of the unpublished allocation.
            let slot = unsafe { slots.add(i) };
            // SAFETY: this slot is uninitialized and private to this caller.
            unsafe {
                slot.write(PaddedBuffer {
                    buffer: ErtsSignalInQueueBuffer {
                        lock: ErtsMtx::new(),
                        fields: UnsafeCell::new(SignalBuffer {
                            alive: 1,
                            enqueues: 0,
                            queue: ErtsSignalInQueue::new_unbound(),
                        }),
                    },
                    padding: MaybeUninit::uninit(),
                });
            }
            // SAFETY: the slot is initialized in its final location, with no readers yet.
            let slot = unsafe { &mut *slot };
            slot.buffer.get_mut().queue.init();
        }
        self.0.store(buffers.expose_provenance(), Ordering::Release);
    }

    /// Free the installed array, if any, of a process being freed: no sender or reader can
    /// reach it any more. A deinstalled array is owned by its later operation instead.
    // Port of erts/emulator/beam/erl_process.c:14536 (erts_continue_exit_process:
    // erts_proc_sig_queue_flush_and_deinstall_buffers; erts_free_proc then finds it NULL),
    // OTP-29.1.1.
    pub fn free_exclusive<T: SignalHost>(&mut self) {
        if let Some(mut buffers) = NonNull::new(array_at(std::mem::replace(self.0.get_mut(), 0))) {
            // SAFETY: no sender or reader can reach the array any more.
            for slot in unsafe { &mut buffers.as_mut().slots } {
                slot.buffer.get_mut().queue.erts_cleanup_messages::<T>();
            }
            free_array(buffers);
        }
    }

    pub fn with_locked<R>(&self, f: impl FnOnce(&SignalBuffers) -> R) -> Option<R> {
        let buffers = NonNull::new(array_at(self.0.load(Ordering::Acquire)))?;
        // SAFETY: MSGQ prevents the current array from being removed during this call.
        Some(f(unsafe { buffers.as_ref() }))
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.h (erts_proc_sig_queue_get_buffers,
    // erts_proc_sig_queue_unget_buffers), OTP-29.1.1.
    pub fn with_reader<R>(&self, f: impl FnOnce(&SignalBuffers) -> R) -> Option<R> {
        let delay = erts_thr_progress_unmanaged_delay();
        let pointer = array_at(self.0.load(Ordering::Acquire));
        let counted = !delay.is_managed();
        // SAFETY: a managed reader passes no progress point here, and an unmanaged reader
        // holds the delay until it has taken a count from the installed array.
        let buffers = unsafe { pointer.as_ref() };
        let reader = buffers.filter(|_| counted).map(|buffers| {
            buffers.tail.dirty_refc.fetch_add(1, Ordering::Relaxed);
            DirtyBufferReader(pointer)
        });
        delay.continue_();
        let result = buffers.map(f);
        drop(reader);
        result
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_queue_flush_and_deinstall_buffers,
    // schedule_sigq_buffer_array_refc_dec), OTP-29.1.1.
    pub fn deinstall_locked(
        &self,
        drain: impl FnOnce(&SignalBuffers),
    ) -> Option<DeinstalledSignalBuffers> {
        let buffers = NonNull::new(array_at(self.0.load(Ordering::Acquire)))?;
        // SAFETY: MSGQ excludes another removal and serializes stats access. The slot owns
        // the array until it hands that reference to the embedded later operation.
        let array = unsafe { buffers.as_ref() };
        // SAFETY: MSGQ serializes all accesses to stats.
        unsafe { (*array.tail.stats.get()).alive = 0 };
        drain(array);
        self.0.store(0, Ordering::SeqCst);
        Some(DeinstalledSignalBuffers(buffers))
    }
}

/// The installed reference to a detached `ErtsSignalInQueueBufferArray`.
#[must_use]
pub struct DeinstalledSignalBuffers(NonNull<SignalBuffers>);

impl DeinstalledSignalBuffers {
    /// Transfer the installed reference to the scheduler that will enqueue its later op.
    pub fn into_raw(self) -> NonNull<SignalBuffers> {
        self.0
    }
}

/// Queue the unget operation using the detached buffer array's own later-op link.
///
/// # Safety
/// `arg` must hold the installed reference returned by deinstallation, transferred once to a
/// normal scheduler. No other thread may queue the array's embedded later op.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (schedule_sigq_buffer_array_refc_dec), OTP-29.1.1.
pub unsafe fn schedule_sigq_buffer_array_refc_dec(arg: *mut std::ffi::c_void) {
    let buffers = arg.cast::<SignalBuffers>();
    // SAFETY: the installed reference keeps the array live, and this is its sole cleanup.
    let free_item = unsafe { (*buffers).tail.free_item.get() };
    crate::monitor_link::raw::erts_schedule_thr_prgr_later_cleanup_op(
        sigq_buffer_array_refc_dec,
        buffers.cast(),
        free_item,
        size_of::<SignalBuffers>(),
    );
}

/// `(ErtsSignalInQueueBufferArray *) erts_atomic_read_*(&p->sig_inq_buffers)`: the array an
/// installed word names, NULL for 0. The word was stored with its provenance exposed.
fn array_at(word: usize) -> *mut SignalBuffers {
    ptr::with_exposed_provenance_mut(word)
}

struct DirtyBufferReader(*mut SignalBuffers);

impl Drop for DirtyBufferReader {
    fn drop(&mut self) {
        sigq_buffer_array_refc_dec(self.0.cast());
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.h (erts_proc_sig_queue_unget_buffers) and
// erl_proc_sig_queue.c (sigq_buffer_array_refc_dec), OTP-29.1.1.
fn sigq_buffer_array_refc_dec(data: *mut ()) {
    let buffers = data.cast::<SignalBuffers>();
    // SAFETY: the caller owns one reference to this live array.
    let last = unsafe { (*buffers).tail.dirty_refc.fetch_sub(1, Ordering::AcqRel) == 1 };
    if last {
        // SAFETY: consuming the last reference leaves the array live until free_array.
        let stats = unsafe { (*buffers).tail.stats.get() };
        // SAFETY: the last reference guarantees exclusive access, including to stats.
        let alive = unsafe { (*stats).alive };
        debug_assert_eq!(alive, 0);
        free_array(NonNull::new(buffers).expect("live buffer array"));
    }
}

fn free_array(buffers: NonNull<SignalBuffers>) {
    // SAFETY: no reader remains, so this call owns the initialized block and all its slots.
    unsafe { ptr::drop_in_place(buffers.as_ptr()) };
    erts_free(ErtsAlcType::SIGQ_BUFFERS, buffers.cast());
}

/// One receiver's FIFO of trace messages a tracee could not deliver at once (`enif_send`
/// from a tracer NIF found the receiver's MSGQ busy).
// Port of erts/emulator/beam/erl_message.h (ErlTraceMessageQueue), OTP-29.1.1.
#[repr(C)]
pub struct ErlTraceMessageQueue {
    /// `next`: the next receiver's queue.
    pub next: Option<NonNull<Self>>,
    /// `receiver`: the pid the messages go to.
    pub receiver: crate::Term,
    first: UnsafeCell<Option<NodePtr>>,
    last: std::cell::Cell<InqField>,
    len: std::cell::Cell<usize>,
}

impl ErlTraceMessageQueue {
    /// Link a message at the end of the run; the tracee holds TRACE.
    // Port of erts/emulator/beam/erl_nif.c (enif_send), OTP-29.1.1.
    pub fn push_back_node<T: SignalHost>(&self, message: OwnedSignal<T>) {
        let node = into_node(message);
        Sig::store_next(self.last.get(), Some(node));
        self.last.set(Sig::next_field(node));
        self.len.set(self.len.get() + 1);
    }

    /// Move the whole run to the end of `messages`; returns its length. The tracee holds
    /// TRACE.
    // Port of erts/emulator/beam/erl_nif.c (erts_flush_trace_messages), OTP-29.1.1.
    pub fn detach(&self, messages: &mut ErtsSignalInQueue) -> usize {
        let first = Sig::load_next(InqField::cell(&self.first));
        Sig::store_next(InqField::cell(&self.first), None);
        let last = self.last.replace(InqField::cell(&self.first));
        let len = self.len.replace(0);
        if let Some(first) = first {
            messages.link_node_run(first, last, len);
        }
        len
    }

    /// `len`: messages in the run.
    pub fn len(&self) -> usize {
        self.len.get()
    }

    /// Whether the run is empty.
    pub fn is_empty(&self) -> bool {
        self.len.get() == 0
    }
}

/// `p->trace_msg_q`: the tracee's list of [`ErlTraceMessageQueue`]s, one per receiver, under
/// `ERTS_PROC_LOCK_TRACE`.
// Port of erts/emulator/beam/erl_process.h (`ErlTraceMessageQueue *trace_msg_q`), OTP-29.1.1.
#[repr(transparent)]
pub struct TraceMessageQueues {
    /// The first receiver's queue, NULL when there is none.
    pub first: Option<NonNull<ErlTraceMessageQueue>>,
}

// SAFETY: the list owns its entries and their messages; TRACE serializes every access.
unsafe impl Send for TraceMessageQueues {}

impl TraceMessageQueues {
    /// An empty list.
    pub const fn new() -> Self {
        Self { first: None }
    }

    /// Whether no receiver has queued messages.
    pub fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    /// The queue of `receiver`, if any.
    pub fn for_receiver(&self, receiver: crate::Term) -> Option<&ErlTraceMessageQueue> {
        let mut next = self.first;
        while let Some(pointer) = next {
            // SAFETY: every entry is in this list while TRACE is held.
            let entry = unsafe { pointer.as_ref() };
            if entry.receiver == receiver {
                return Some(entry);
            }
            next = entry.next;
        }
        None
    }

    /// Start a queue for `receiver` with `message`.
    // Port of erts/emulator/beam/erl_nif.c (enif_send: `erts_alloc(ERTS_ALC_T_TRACE_MSG_QUEUE)`),
    // OTP-29.1.1.
    pub fn insert<T: SignalHost>(&mut self, receiver: crate::Term, message: OwnedSignal<T>) {
        let size = size_of::<ErlTraceMessageQueue>();
        let ty = ErtsAlcType::TRACE_MSG_QUEUE;
        let entry = erts_alloc_fnf(ty, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ty, size))
            .cast::<ErlTraceMessageQueue>();
        let node = into_node(message);
        // SAFETY: the allocator returned uninitialized storage for one aligned entry.
        unsafe {
            entry.write(ErlTraceMessageQueue {
                next: self.first,
                receiver,
                first: UnsafeCell::new(Some(node)),
                last: std::cell::Cell::new(Sig::next_field(node)),
                len: std::cell::Cell::new(1),
            })
        };
        self.first = Some(entry);
    }

    /// Unlink and free the entries whose run was flushed.
    // Port of erts/emulator/beam/erl_nif.c (erts_flush_trace_messages), OTP-29.1.1.
    pub fn remove_empty(&mut self) {
        let mut link = &mut self.first;
        while let Some(mut pointer) = *link {
            // SAFETY: TRACE is held and the only flusher owns MAIN, so the entry is live.
            let entry = unsafe { pointer.as_mut() };
            if entry.is_empty() {
                *link = entry.next;
                erts_free(ErtsAlcType::TRACE_MSG_QUEUE, pointer.cast());
            } else {
                link = &mut entry.next;
            }
        }
    }

    /// Free every entry and its messages, as signals of type `T`: the process is being freed
    /// and no sender or flusher can reach the list.
    pub fn cleanup<T: SignalHost>(&mut self) {
        while let Some(entry) = self.first.take() {
            // SAFETY: the dying process owns the list exclusively.
            let entry_ref = unsafe { entry.as_ref() };
            self.first = entry_ref.next;
            let mut messages = ErtsSignalInQueue::new_unbound();
            messages.init();
            entry_ref.detach(&mut messages);
            messages.erts_cleanup_messages::<T>();
            erts_free(ErtsAlcType::TRACE_MSG_QUEUE, entry.cast());
        }
    }
}

impl Default for TraceMessageQueues {
    fn default() -> Self {
        Self::new()
    }
}

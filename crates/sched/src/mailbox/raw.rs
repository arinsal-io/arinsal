//! Process state word and signal in-queue buffer allocation.
//!
//! Port of erts/emulator/beam/erl_process.h (`erts_atomic32_t state` in `struct process`),
//! erl_message.h (ErtsSignalInQueueBufferArray), and erl_proc_sig_queue.c/.h, OTP-29.1.1.

use super::{BUFFER_ENQUEUES_TO_KEEP, BUFFER_FLUSH_ROUNDS, SIGNAL_BUFFER_COUNT, SignalBuffer};
use crate::ptab_slot::Progress;
use crate::run_queue::raw::RqMutex;
use crate::sig_queue::{SignalHost, SignalQueue};
use crate::thr_progress::raw::{ErtsThrPrgrLaterOp, LaterOpArgs};
use crate::thr_progress::{self, DelayHandle};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::cell::UnsafeCell;
use std::mem::{MaybeUninit, align_of, size_of};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// The word `delta` bytes from the in-queue's own `state` field (`SignalHost::STATE_WORD_DELTA`).
#[inline(always)]
pub(super) fn prefix_word(own: &AtomicU32, delta: isize) -> &AtomicU32 {
    // SAFETY: a host type with `STATE_WORD_DELTA` set has its in-queues only inside the process
    // struct of its task (`Process<T>.shared.input`), where `delta` is the offset from this
    // field to the prefix `state` word of the same struct (`state_word_delta`); the word is an
    // aligned `AtomicU32` and lives as long as the struct.
    unsafe {
        &*std::ptr::from_ref(own)
            .cast::<u8>()
            .offset(delta)
            .cast::<AtomicU32>()
    }
}

// The C union pads the size to a cache line without raising the allocator alignment.
// Port of erts/emulator/beam/erl_message.h (ErtsSignalInQueueBuffer), OTP-29.1.1.
const CACHE_LINE_SIZE: usize = 64;
const SLOT_SIZE: usize = size_of::<RqMutex<SignalBuffer<crate::Event<()>>>>();

#[repr(C)]
pub(super) struct PaddedBuffer<T: SignalHost> {
    pub(super) mutex: RqMutex<SignalBuffer<T>>,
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
pub(super) struct SignalBuffers<T: SignalHost> {
    pub(super) slots: [PaddedBuffer<T>; SIGNAL_BUFFER_COUNT],
    tail: BufferArrayTail,
}

// SAFETY: each slot owns its queue under its own mutex. MSGQ serializes stats access;
// only the normal scheduler that owns the deferred operation accesses free_item.
unsafe impl<T: SignalHost + Send> Sync for SignalBuffers<T> {}

impl<T: SignalHost> SignalBuffers<T> {
    pub(super) fn nonempty_slots(&self) -> &AtomicU64 {
        &self.tail.nonempty_slots
    }

    pub(super) fn nonmsgs_in_slots(&self) -> &AtomicU32 {
        &self.tail.nonmsgs_in_slots
    }

    pub(super) fn msgs_in_slots(&self) -> &AtomicU32 {
        &self.tail.msgs_in_slots
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_sig_queue_flush_buffers),
    // OTP-29.1.1.
    pub(super) fn record_flush_locked(&self, enqueues: usize) -> bool {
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
    pub(super) fn force_locked(&self) {
        // SAFETY: the MSGQ lock serializes every stats read and write.
        unsafe { (*self.tail.stats.get()).rounds_left = usize::MAX };
    }
}

/// `p->sig_inq_buffers`, published and cleared under ERTS_PROC_LOCK_MSGQ.
pub(super) struct BufferArraySlot<T: SignalHost>(AtomicPtr<SignalBuffers<T>>);

impl<T: SignalHost + Send + 'static> BufferArraySlot<T> {
    pub(super) const fn new() -> Self {
        Self(AtomicPtr::new(ptr::null_mut()))
    }

    pub(super) fn is_occupied(&self) -> bool {
        !self.0.load(Ordering::Acquire).is_null()
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_queue_maybe_install_buffers),
    // OTP-29.1.1.
    pub(super) fn install_locked(&self) {
        let bytes = size_of::<SignalBuffers<T>>();
        const {
            assert!(align_of::<SignalBuffers<T>>() <= align_of::<usize>());
            assert!(size_of::<RqMutex<SignalBuffer<T>>>() == SLOT_SIZE);
        };
        let block = erts_alloc_fnf(ErtsAlcType::SIGQ_BUFFERS, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::SIGQ_BUFFERS, bytes));
        let buffers = block.cast::<SignalBuffers<T>>().as_ptr();
        // SAFETY: the fresh block is properly aligned and has room for the entire array.
        // Initialize each slot in place so its queue tail points at its final address.
        unsafe {
            (&raw mut (*buffers).tail).write(BufferArrayTail {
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
            let slots = (&raw mut (*buffers).slots).cast::<PaddedBuffer<T>>();
            for i in 0..SIGNAL_BUFFER_COUNT {
                let slot = slots.add(i);
                slot.write(PaddedBuffer {
                    mutex: RqMutex::new(SignalBuffer {
                        alive: 1,
                        enqueues: 0,
                        queue: SignalQueue::new_unbound(),
                    }),
                    padding: MaybeUninit::uninit(),
                });
                (*slot).mutex.get_mut().queue.init();
            }
        }
        self.0.store(buffers, Ordering::Release);
    }

    pub(super) fn with_locked<R>(&self, f: impl FnOnce(&SignalBuffers<T>) -> R) -> Option<R> {
        let buffers = NonNull::new(self.0.load(Ordering::Acquire))?;
        // SAFETY: MSGQ prevents the current array from being removed during this call.
        Some(f(unsafe { buffers.as_ref() }))
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.h (erts_proc_sig_queue_get_buffers,
    // erts_proc_sig_queue_unget_buffers), OTP-29.1.1.
    pub(super) fn with_reader<R>(
        &self,
        progress: &Progress,
        f: impl FnOnce(&SignalBuffers<T>) -> R,
    ) -> Option<R> {
        let delay = thr_progress::unmanaged_delay(&progress.0);
        let pointer = self.0.load(Ordering::Acquire);
        let counted = !matches!(delay, DelayHandle::Managed);
        // SAFETY: a managed reader passes no progress point here, and an unmanaged reader
        // holds the delay until it has taken a count from the installed array.
        let buffers = unsafe { pointer.as_ref() };
        let reader = buffers.filter(|_| counted).map(|buffers| {
            buffers.tail.dirty_refc.fetch_add(1, Ordering::Relaxed);
            DirtyBufferReader(pointer)
        });
        thr_progress::unmanaged_continue(&progress.0, delay);
        let result = buffers.map(f);
        drop(reader);
        result
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_queue_flush_and_deinstall_buffers,
    // schedule_sigq_buffer_array_refc_dec), OTP-29.1.1.
    pub(super) fn deinstall_locked(
        &self,
        drain: impl FnOnce(&SignalBuffers<T>),
    ) -> Option<LaterOpArgs> {
        let buffers = NonNull::new(self.0.load(Ordering::Acquire))?;
        // SAFETY: MSGQ excludes another removal and serializes stats access. The slot owns
        // the array until it hands that reference to the embedded later operation.
        let array = unsafe { buffers.as_ref() };
        // SAFETY: MSGQ serializes all accesses to stats.
        unsafe { (*array.tail.stats.get()).alive = 0 };
        drain(array);
        self.0.store(ptr::null_mut(), Ordering::SeqCst);
        Some(LaterOpArgs {
            func: release_array::<T>,
            data: buffers.as_ptr().cast(),
            lop: array.tail.free_item.get(),
            size: Some(size_of::<SignalBuffers<T>>()),
        })
    }
}

impl<T: SignalHost> Drop for BufferArraySlot<T> {
    fn drop(&mut self) {
        // Exclusive teardown has no readers. A deinstalled array is owned by its later op.
        if let Some(buffers) = NonNull::new(*self.0.get_mut()) {
            free_array(buffers);
        }
    }
}

struct DirtyBufferReader<T: SignalHost>(*mut SignalBuffers<T>);

impl<T: SignalHost> Drop for DirtyBufferReader<T> {
    fn drop(&mut self) {
        release_array::<T>(self.0.cast());
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.h (erts_proc_sig_queue_unget_buffers) and
// erl_proc_sig_queue.c (sigq_buffer_array_refc_dec), OTP-29.1.1.
fn release_array<T: SignalHost>(data: *mut ()) {
    let buffers = data.cast::<SignalBuffers<T>>();
    // SAFETY: the caller owns one reference to this live array.
    let last = unsafe { (*buffers).tail.dirty_refc.fetch_sub(1, Ordering::AcqRel) == 1 };
    if last {
        // SAFETY: the last reference guarantees exclusive access, including to stats.
        let alive = unsafe { (*(*buffers).tail.stats.get()).alive };
        debug_assert_eq!(alive, 0);
        free_array(NonNull::new(buffers).expect("live buffer array"));
    }
}

fn free_array<T: SignalHost>(buffers: NonNull<SignalBuffers<T>>) {
    // SAFETY: no reader remains, so this call owns the initialized block and all its slots.
    unsafe { ptr::drop_in_place(buffers.as_ptr()) };
    erts_free(ErtsAlcType::SIGQ_BUFFERS, buffers.cast());
}

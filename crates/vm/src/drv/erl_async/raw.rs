//! Raw storage of erl_async.c: the permanent `ErtsAsyncData` with its queues, the
//! `ErtsAsync` jobs passed by address through those queues, and the async threads.
//!
//! Port of erts/emulator/beam/erl_async.c (ErtsAsyncData, erts_init_async, async_thread_init,
//! async_wakeup, async_main, erts_exit_flush_async), OTP-29.1.1.

use std::cell::UnsafeCell;
use std::ffi::{CStr, c_void};
use std::mem::MaybeUninit;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicI64, AtomicPtr, AtomicUsize, Ordering};

use arinsal_alloc::ethread::{
    ErtsCnd, ErtsMtx, EthrMutexGuard, EthrThrOpts, ethr_thr_create, ethr_thr_join,
};
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_alloc_permanent_cache_aligned, erts_free,
};
use arinsal_drv::thr_queue::{ErtsThrQ, ErtsThrQFinDeQ, ErtsThrQInit};
use arinsal_thr_progress::UnmanagedRegistration;
use arinsal_thr_progress::ethread::{ErtsTse, erts_tse_set};
use arinsal_thr_progress::raw::{
    ErtsThrPrgrCallbacks, erts_thr_progress_register_unmanaged_thread,
};

use super::ErtsAsync;

/// `ErtsAsyncInit`, alone on its cache line(s).
#[repr(C, align(64))]
pub(super) struct ErtsAsyncInit {
    /// `no_initialized`, changed under `mtx`.
    pub(super) no_initialized: AtomicUsize,
    mtx: ErtsMtx,
    cnd: ErtsCnd,
    /// `id`: the last `driver_async` job id.
    pub(super) id: AtomicI64,
}

impl ErtsAsyncInit {
    pub(super) fn mtx(&'static self) -> Pin<&'static ErtsMtx> {
        Pin::static_ref(&self.mtx)
    }

    pub(super) fn cnd_wait(&'static self, guard: &mut EthrMutexGuard<'_>) {
        Pin::static_ref(&self.cnd).wait(guard);
    }

    pub(super) fn cnd_signal(&'static self) {
        Pin::static_ref(&self.cnd).signal();
    }
}

/// `ErtsAlgndAsyncQ`: the job queue of one async thread and its thread id.
#[repr(C, align(64))]
pub(super) struct ErtsAsyncQ {
    thr_q: UnsafeCell<MaybeUninit<ErtsThrQ>>,
    thr_id: UnsafeCell<libc::pthread_t>,
}

// SAFETY: `thr_q` is written once by its async thread before `erts_init_async` returns, then
// only shared; `thr_id` is written by `erts_thr_create` before the thread runs and read by the
// one `erts_exit_flush_async`.
unsafe impl Sync for ErtsAsyncQ {}

impl ErtsAsyncQ {
    /// `&aq->thr_q`.
    pub(super) fn thr_q(&self) -> &ErtsThrQ {
        // SAFETY: the owning async thread initializes the queue in `async_thread_init` before it
        // counts itself initialized, and `erts_init_async` returns only after every count.
        unsafe { (*self.thr_q.get()).assume_init_ref() }
    }

    /// `erts_thr_q_initialize(&aq->thr_q, &qinit)` on the owning async thread.
    pub(super) fn initialize(&'static self, qinit: &ErtsThrQInit) {
        // SAFETY: only the queue's own thread calls this, once, before it signals that it is
        // initialized; nothing reads the queue before that signal.
        unsafe {
            let slot = &mut *self.thr_q.get();
            slot.write(ErtsThrQ::unlinked(qinit));
            Pin::new_unchecked(slot.assume_init_mut()).initialize_marker();
        }
    }
}

/// `ErtsAlgndAsyncReadyQ`: the ready queue of one normal scheduler.
#[repr(C, align(64))]
pub(super) struct ErtsAsyncReadyQ {
    /// `x.data.enq_mtx` (`ERTS_USE_ASYNC_READY_ENQ_MTX`).
    enq_mtx: ErtsMtx,
    /// `thr_q`; the cache-line-aligned `ErtsThrQ` starts the next line, as the erts union.
    pub(super) thr_q: ErtsThrQ,
    fin_deq: UnsafeCell<ErtsThrQFinDeQ>,
}

// SAFETY: `fin_deq` is touched only by the queue's scheduler (the queue consumer); the rest is
// a mutex and a thread queue.
unsafe impl Sync for ErtsAsyncReadyQ {}

impl ErtsAsyncReadyQ {
    pub(super) fn enq_mtx(&'static self) -> Pin<&'static ErtsMtx> {
        Pin::static_ref(&self.enq_mtx)
    }

    /// `&arq->fin_deq`, on the queue's own scheduler.
    pub(super) fn with_fin_deq<R>(&self, f: impl FnOnce(&mut ErtsThrQFinDeQ) -> R) -> R {
        // SAFETY: only the consumer of the ready queue (its scheduler's aux work) reaches the
        // finalize state, and it does not re-enter here while `f` runs.
        f(unsafe { &mut *self.fin_deq.get() })
    }
}

/// `ErtsAsyncData`.
pub(super) struct ErtsAsyncData {
    pub(super) init: ErtsAsyncInit,
    queue: &'static [ErtsAsyncQ],
    ready_queue: &'static [ErtsAsyncReadyQ],
}

impl ErtsAsyncData {
    /// `async_q(i)`.
    pub(super) fn async_q(&'static self, i: usize) -> &'static ErtsAsyncQ {
        &self.queue[i]
    }

    /// `async_ready_q(sched_id)`, one-based.
    pub(super) fn async_ready_q(&'static self, sched_id: usize) -> &'static ErtsAsyncReadyQ {
        &self.ready_queue[sched_id - 1]
    }
}

/// erl_async.c `static ErtsAsyncData *async`.
static ASYNC: AtomicPtr<ErtsAsyncData> = AtomicPtr::new(ptr::null_mut());

/// `async`, NULL (`None`) before `erts_init_async` or without async threads.
pub(super) fn async_data() -> Option<&'static ErtsAsyncData> {
    // SAFETY: a non-null value is the permanent block `init_async_data` published.
    unsafe { ASYNC.load(Ordering::Acquire).as_ref() }
}

/// Allocate the permanent `ErtsAsyncData` with `threads` async queues (initialized later by
/// their threads) and `no_schedulers` ready queues initialized from `ready_qinit(sched_id)`,
/// and publish it as `async`.
// Port of erts/emulator/beam/erl_async.c:143-196 (erts_init_async), OTP-29.1.1.
pub(super) fn init_async_data(
    threads: usize,
    no_schedulers: usize,
    ready_qinit: impl Fn(usize) -> ErtsThrQInit,
) -> &'static ErtsAsyncData {
    let head = size_of::<ErtsAsyncData>().next_multiple_of(64);
    let tot_size =
        head + size_of::<ErtsAsyncQ>() * threads + size_of::<ErtsAsyncReadyQ>() * no_schedulers;
    let base = erts_alloc_permanent_cache_aligned(ErtsAlcType::ASYNC_DATA, tot_size).as_ptr();
    // SAFETY: the block is cache-line aligned, never freed and `tot_size` bytes long: the
    // header, then `threads` queues and `no_schedulers` ready queues, each a multiple of the
    // cache line. Every element is written before the slices over them are formed, except the
    // async queue headers, which stay `MaybeUninit` until their threads write them.
    let data = unsafe {
        let queue = base.add(head).cast::<ErtsAsyncQ>();
        for i in 0..threads {
            queue.add(i).write(ErtsAsyncQ {
                thr_q: UnsafeCell::new(MaybeUninit::uninit()),
                thr_id: UnsafeCell::new(std::mem::zeroed()),
            });
        }
        let ready_queue = queue.add(threads).cast::<ErtsAsyncReadyQ>();
        for i in 0..no_schedulers {
            let arq = ready_queue.add(i);
            ptr::addr_of_mut!((*arq).enq_mtx).write(ErtsMtx::new());
            ptr::addr_of_mut!((*arq).fin_deq).write(UnsafeCell::new(ErtsThrQFinDeQ::new()));
            ptr::addr_of_mut!((*arq).thr_q).write(ErtsThrQ::unlinked(&ready_qinit(i + 1)));
            Pin::new_unchecked(&mut (*arq).thr_q).initialize_marker();
        }
        let data = base.cast::<ErtsAsyncData>();
        data.write(ErtsAsyncData {
            init: ErtsAsyncInit {
                no_initialized: AtomicUsize::new(0),
                mtx: ErtsMtx::new(),
                cnd: ErtsCnd::new(),
                id: AtomicI64::new(0),
            },
            queue: std::slice::from_raw_parts(queue, threads),
            ready_queue: std::slice::from_raw_parts(ready_queue, no_schedulers),
        });
        &*data
    };
    ASYNC.store(ptr::from_ref(data).cast_mut(), Ordering::Release);
    data
}

/// `erts_thr_create(&aq->thr_id, async_main, aq, &thr_opts)`: a joinable thread named `name`
/// with a `stack_kw` kilo word stack.
// Port of erts/emulator/beam/erl_async.c:184-191 (erts_init_async) and erl_threads.h
// (erts_thr_create), OTP-29.1.1.
pub(super) fn erts_thr_create(aq: &'static ErtsAsyncQ, name: &CStr, stack_kw: usize) {
    let opts = EthrThrOpts {
        detached: false,
        suggested_stack_size: i32::try_from(stack_kw).expect("+a stack size fits an int"),
        name: Some(name),
    };
    // SAFETY: `thr_id` is written only here, before the thread exists, and read only by the
    // one `erts_exit_flush_async`.
    let tid = unsafe { &mut *aq.thr_id.get() };
    let res = ethr_thr_create(
        tid,
        async_main_entry,
        ptr::from_ref(aq).cast_mut().cast(),
        Some(&opts),
    );
    if res != 0 {
        // erl_threads.h (erts_thr_create): erts_thr_fatal_error(res, "create thread").
        arinsal_term::erts_exit(
            arinsal_term::ExitMode::Abort,
            &format!("Failed to create thread: {res}"),
        );
    }
}

/// `erts_thr_join(aq->thr_id, NULL)`.
// Port of erl_threads.h (erts_thr_join), OTP-29.1.1.
pub(super) fn erts_thr_join(aq: &'static ErtsAsyncQ) {
    // SAFETY: the thread is joinable, created by `erts_thr_create`, and joined once by
    // `erts_exit_flush_async`.
    let res = unsafe { ethr_thr_join(*aq.thr_id.get(), ptr::null_mut()) };
    assert_eq!(res, 0, "failed to join async thread");
}

/// `async_main(void *arg)`.
extern "C" fn async_main_entry(arg: *mut c_void) -> *mut c_void {
    // SAFETY: `erts_init_async` is the only creator of these threads and passes a permanent
    // `ErtsAsyncQ`.
    super::async_main(unsafe { &*arg.cast::<ErtsAsyncQ>() });
    ptr::null_mut()
}

/// `erts_notify_check_async_ready_queue`, the ready queues' `notify`; `vno` is the scheduler
/// number.
// Port of erts/emulator/beam/erl_process.c:1992 (erts_notify_check_async_ready_queue),
// OTP-29.1.1.
pub(super) extern "C" fn notify_check_async_ready_queue(vno: *mut ()) {
    arinsal_erts_process::ssi::erts_notify_check_async_ready_queue(vno as usize);
}

/// The ready queue behind `awdp->async_ready.queue`.
pub(super) fn ready_queue(varq: *mut c_void) -> &'static ErtsAsyncReadyQ {
    // SAFETY: `varq` is a non-null result of `erts_get_async_ready_queue`, a permanent queue.
    unsafe { &*varq.cast::<ErtsAsyncReadyQ>() }
}

/// `async_wakeup`: the queue `notify` of an async queue.
// Port of erts/emulator/beam/erl_async.c:369 (async_wakeup), OTP-29.1.1.
pub(super) extern "C" fn async_wakeup(vtse: *mut ()) {
    // SAFETY: the only callers are the async queue's `notify` and the thread-progress wakeup,
    // which pass the `arg` they were initialized with: null or the async thread's
    // `erts_tse_fetch` event, which lives as long as the thread.
    if let Some(tse) = unsafe { vtse.cast::<ErtsTse>().as_ref() } {
        erts_tse_set(tse);
    }
}

/// `async_wakeup` as the thread-progress wakeup callback (NULL after unregistration).
fn async_wakeup_thr_prgr(vtse: *mut c_void) {
    async_wakeup(vtse.cast());
}

/// `erts_thr_progress_register_unmanaged_thread` with `async_wakeup` on `tse`; dropping the
/// result is `erts_thr_progress_unregister_unmanaged_thread`.
// Port of erts/emulator/beam/erl_async.c:378-396 (async_thread_init), OTP-29.1.1.
pub(super) fn register_unmanaged(tse: &'static ErtsTse) -> UnmanagedRegistration {
    let callbacks = ErtsThrPrgrCallbacks::unmanaged(
        ptr::from_ref(tse).cast_mut().cast(),
        async_wakeup_thr_prgr,
    );
    // SAFETY: `async_wakeup_thr_prgr` accepts the thread's permanent event or null, from any
    // thread.
    unsafe { erts_thr_progress_register_unmanaged_thread(callbacks) }
}

/// One `ErtsAsync` in `ERTS_ALC_T_ASYNC` memory; it travels by address through an async queue
/// and then a ready queue, and its holder owns it.
pub(super) struct AsyncPtr(NonNull<ErtsAsync>);

impl AsyncPtr {
    /// `erts_alloc(ERTS_ALC_T_ASYNC, sizeof(ErtsAsync))` holding `a`.
    pub(super) fn alloc(a: ErtsAsync) -> Self {
        let size = size_of::<ErtsAsync>();
        let block = erts_alloc_fnf(ErtsAlcType::ASYNC, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::ASYNC, size))
            .cast::<ErtsAsync>();
        // SAFETY: the block is fresh, erts-aligned and `size` bytes long.
        unsafe { block.as_ptr().write(a) };
        Self(block)
    }

    /// The address queued with `erts_thr_q_enqueue`.
    pub(super) fn into_data(self) -> *mut () {
        self.0.as_ptr().cast()
    }

    /// The job behind a non-null `erts_thr_q_dequeue` result of an async or ready queue.
    pub(super) fn from_dequeued(data: *mut ()) -> Self {
        Self(NonNull::new(data.cast()).expect("a queued async job"))
    }

    /// `erts_free(ERTS_ALC_T_ASYNC, a)`.
    pub(super) fn free(self) {
        // SAFETY: the holder owns the job; it is dropped in place, then its block freed.
        unsafe { ptr::drop_in_place(self.0.as_ptr()) };
        erts_free(ErtsAlcType::ASYNC, self.0.cast());
    }
}

impl Deref for AsyncPtr {
    type Target = ErtsAsync;
    fn deref(&self) -> &ErtsAsync {
        // SAFETY: the holder owns the live job.
        unsafe { self.0.as_ref() }
    }
}

impl DerefMut for AsyncPtr {
    fn deref_mut(&mut self) -> &mut ErtsAsync {
        // SAFETY: the holder owns the live job exclusively.
        unsafe { self.0.as_mut() }
    }
}

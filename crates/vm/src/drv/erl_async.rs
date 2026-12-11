//! `driver_async`: driver jobs on the async threads and their `ready_async` completion.
//!
//! Port of erts/emulator/beam/erl_async.c, OTP-29.1.1. `driver_async` allocates an
//! `ErtsAsync`, prepares its element in the issuing scheduler's ready queue and enqueues it on
//! the async thread its key picks (`async_add`). The thread (`async_main`) dequeues it
//! (`async_get`), runs `async_invoke`, and enqueues it on the ready queue (`async_reply`),
//! whose `notify` sets that scheduler's `ERTS_SSI_AUX_WORK_ASYNC_READY`. The scheduler's aux
//! work (`erts_check_async_ready`) looks the port up and runs `ready_async` with the port locked
//! (`call_async_ready`, io.c `async_ready`); a port that is gone gets `async_free` instead.

#[allow(unsafe_code)]
mod raw;

use std::ffi::{CString, c_long, c_uint, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};

use arinsal_erts_process::MsaccState;
use arinsal_erts_process::msacc::{erts_msacc_push_and_set_state, erts_msacc_set_state};
use arinsal_term::Term;
use arinsal_thr_progress::erts_thr_progress_wakeup;
use arinsal_thr_progress::ethread::{
    ErtsTse, erts_tse_fetch, erts_tse_reset, erts_tse_return, erts_tse_use, erts_tse_wait,
};

use self::raw::{AsyncPtr, ErtsAsyncQ};
use crate::drv::erts_msacc_init_thread;
use crate::drv::io::HandlePtr;
use crate::drv::task::call1;
use crate::drv::thr_queue::{
    CleanState, ErtsThrQ, ErtsThrQFinDeQ, ErtsThrQInit, ErtsThrQLive, ErtsThrQPrepEnQ,
    erts_thr_q_append_finalize_dequeue_data, erts_thr_q_finalize_dequeue,
};
use crate::drv::threads::{self, PortDataLock};
use crate::drv::{DrvFn1, Port};

/// Result of `erts_async_ready_clean` (`ERTS_ASYNC_READY_*`, erl_async.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsyncReadyClean {
    /// `ERTS_ASYNC_READY_CLEAN`.
    Clean,
    /// `ERTS_ASYNC_READY_DIRTY`.
    Dirty,
    /// `ERTS_ASYNC_READY_NEED_THR_PRGR`, with the thread-progress value to wait for.
    NeedThrProgress(u64),
}

/// erl_init.c `ERTS_DEFAULT_NO_ASYNC_THREADS`.
pub const ERTS_DEFAULT_NO_ASYNC_THREADS: usize = 1;
/// erl_async.h `ERTS_MAX_NO_OF_ASYNC_THREADS`.
pub const ERTS_MAX_NO_OF_ASYNC_THREADS: usize = 1024;
/// erl_async.h `ERTS_ASYNC_THREAD_MIN_STACK_SIZE`, kilo words.
const ERTS_ASYNC_THREAD_MIN_STACK_SIZE: usize = 16;
/// erl_async.c:35 `ERTS_MAX_ASYNC_READY_CALLS_IN_SEQ`.
const ERTS_MAX_ASYNC_READY_CALLS_IN_SEQ: usize = 20;

/// `erts_async_max_threads` (initialized by erl_init.c).
static ERTS_ASYNC_MAX_THREADS: AtomicUsize = AtomicUsize::new(ERTS_DEFAULT_NO_ASYNC_THREADS);
/// `erts_async_thread_suggested_stack_size` (initialized by erl_init.c).
static ERTS_ASYNC_THREAD_SUGGESTED_STACK_SIZE: AtomicUsize =
    AtomicUsize::new(ERTS_ASYNC_THREAD_MIN_STACK_SIZE);

/// Set `erts_async_max_threads` (`+A`, `ERL_THREAD_POOL_SIZE`) before [`erts_init_async`].
pub fn set_async_threads(threads: usize) {
    ERTS_ASYNC_MAX_THREADS.store(threads, Ordering::Relaxed);
}

/// Set `erts_async_thread_suggested_stack_size` (`+a`, kilo words) before
/// [`erts_init_async`].
pub fn set_async_thread_stack_size(kilo_words: usize) {
    ERTS_ASYNC_THREAD_SUGGESTED_STACK_SIZE.store(kilo_words, Ordering::Relaxed);
}

/// `erts_async_max_threads` (`+A`).
pub(crate) fn erts_async_max_threads() -> usize {
    ERTS_ASYNC_MAX_THREADS.load(Ordering::Relaxed)
}

/// The `q` union of `ErtsAsync`: the prepared ready-queue element until an async thread
/// dequeues the job, then the async queue's retired elements the scheduler frees.
enum AsyncQ {
    PrepEnQ(ErtsThrQPrepEnQ),
    FinDeQ(ErtsThrQFinDeQ),
}

/// `ErtsAsync`.
pub(crate) struct ErtsAsync {
    /// `hndl`: the driver handle, needed when the port is gone.
    hndl: Option<HandlePtr>,
    /// `port`: the port id, NIL for the job that ends an async thread.
    port: Term,
    async_id: c_long,
    async_data: *mut c_void,
    /// `pdl`, null when none.
    pdl: *mut PortDataLock,
    async_invoke: Option<DrvFn1>,
    async_free: Option<DrvFn1>,
    /// One-based scheduler that issued the job.
    sched_id: usize,
    q: Option<AsyncQ>,
}

/// Create the ready queues of `no_schedulers` normal schedulers and the
/// `erts_async_max_threads` async threads, and wait until every thread is initialized.
// Port of erts/emulator/beam/erl_async.c:143 (erts_init_async), OTP-29.1.1.
pub fn erts_init_async(no_schedulers: usize) {
    let max_threads = erts_async_max_threads();
    if max_threads == 0 {
        return;
    }
    let async_ = raw::init_async_data(max_threads, no_schedulers, |sched_id| ErtsThrQInit {
        live_queue: ErtsThrQLive::Long,
        live_objects: ErtsThrQLive::Short,
        arg: sched_id as *mut (),
        notify: Some(raw::notify_check_async_ready_queue),
        auto_finalize_dequeue: true,
    });
    let stack_kw = ERTS_ASYNC_THREAD_SUGGESTED_STACK_SIZE.load(Ordering::Relaxed);
    for i in 0..max_threads {
        let name = CString::new(format!("erts_async_{}", i + 1)).expect("thread name");
        raw::erts_thr_create(async_.async_q(i), &name, stack_kw);
    }
    // Wait for async threads to initialize...
    let init = &async_.init;
    let mut guard = init.mtx().lock();
    while init.no_initialized.load(Ordering::Relaxed) != max_threads {
        init.cnd_wait(&mut guard);
    }
}

/// `erts_get_async_ready_queue(sched_id)`: the ready queue a normal scheduler keeps in
/// `awdp->async_ready.queue`, null without async threads.
// Port of erts/emulator/beam/erl_async.c:200 (erts_get_async_ready_queue), OTP-29.1.1.
pub fn erts_get_async_ready_queue(sched_id: usize) -> *mut c_void {
    raw::async_data().map_or(std::ptr::null_mut(), |async_| {
        std::ptr::from_ref(async_.async_ready_q(sched_id))
            .cast_mut()
            .cast()
    })
}

// Port of erts/emulator/beam/erl_async.c:206 (async_add), OTP-29.1.1.
fn async_add(mut a: AsyncPtr, q: &ErtsAsyncQ) {
    if a.port.is_port() {
        let arq = raw::async_data()
            .expect("async threads exist")
            .async_ready_q(a.sched_id);
        a.q = Some(AsyncQ::PrepEnQ(arq.thr_q.prepare_enqueue()));
        // Make sure the driver will stay around.
        if let Some(hndl) = a.hndl {
            crate::ddll::erts_ddll_reference_referenced_driver(hndl);
        }
    }
    q.thr_q().enqueue_data(a.into_data());
}

// Port of erts/emulator/beam/erl_async.c:224 (async_get), OTP-29.1.1.
fn async_get(q: &ErtsThrQ, tse: &'static ErtsTse) -> (AsyncPtr, Option<ErtsThrQPrepEnQ>) {
    let mut fin_deq: Option<ErtsThrQFinDeQ> = None;
    loop {
        if let Some(data) = q.dequeue_data() {
            let mut a = AsyncPtr::from_dequeued(data);
            let prep_enq = match a.q.take() {
                Some(AsyncQ::PrepEnQ(prep_enq)) => Some(prep_enq),
                _ => None,
            };
            let mut a_fin_deq = ErtsThrQFinDeQ::new();
            q.get_finalize_dequeue_data(&mut a_fin_deq);
            if let Some(fin_deq) = &fin_deq {
                erts_thr_q_append_finalize_dequeue_data(&mut a_fin_deq, fin_deq);
            }
            a.q = Some(AsyncQ::FinDeQ(a_fin_deq));
            return (a, prep_enq);
        }

        if q.clean() != CleanState::Dirty {
            erts_tse_use(tse);
            erts_tse_reset(tse);
            loop {
                // chk_fin_deq:
                let mut tmp_fin_deq = ErtsThrQFinDeQ::new();
                if q.get_finalize_dequeue_data(&mut tmp_fin_deq) {
                    erts_thr_q_append_finalize_dequeue_data(
                        fin_deq.get_or_insert_with(ErtsThrQFinDeQ::new),
                        &tmp_fin_deq,
                    );
                }
                match q.inspect(true) {
                    CleanState::Dirty => {}
                    CleanState::NeedThrProgress => {
                        erts_thr_progress_wakeup(q.need_thr_progress());
                        // No dequeue finalizing, in the hope that a new async job arrives
                        // before the thread-progress wakeup.
                        erts_tse_wait(tse);
                    }
                    CleanState::Clean => {
                        if let Some(state) = &mut fin_deq {
                            if erts_thr_q_finalize_dequeue(state) {
                                continue;
                            }
                            fin_deq = None;
                        }
                        erts_tse_wait(tse);
                    }
                }
                break;
            }
            erts_tse_return(tse);
        }
    }
}

/// `call_async_ready`: `ready_async` on the locked port, or `async_free` when it is gone.
// Port of erts/emulator/beam/erl_async.c:311 (call_async_ready), OTP-29.1.1.
fn call_async_ready(a: &ErtsAsync) {
    let found = crate::port::erts_port().id2port_sflgs(
        a.port,
        crate::drv::SFLGS_INVALID_DRIVER_LOOKUP,
        |p| {
            if crate::drv::io::async_ready(&p, a.async_data)
                && let Some(async_free) = a.async_free
            {
                let _msacc = erts_msacc_push_and_set_state(MsaccState::Port);
                call1(async_free, a.async_data);
            }
        },
    );
    if found.is_none()
        && let Some(async_free) = a.async_free
    {
        let _msacc = erts_msacc_push_and_set_state(MsaccState::Port);
        call1(async_free, a.async_data);
    }
    if !a.pdl.is_null() {
        threads::pdl_dec(a.pdl);
    }
    if let Some(hndl) = a.hndl {
        crate::ddll::erts_ddll_dereference_driver(hndl);
    }
}

// Port of erts/emulator/beam/erl_async.c:347 (async_reply), OTP-29.1.1.
fn async_reply(a: AsyncPtr, prep_enq: ErtsThrQPrepEnQ) {
    let arq = raw::async_data()
        .expect("async threads exist")
        .async_ready_q(a.sched_id);
    let _enq = arq.enq_mtx().lock();
    arq.thr_q.enqueue_prepared(a.into_data(), prep_enq);
}

// Port of erts/emulator/beam/erl_async.c:380 (async_thread_init), OTP-29.1.1.
fn async_thread_init(
    aq: &'static ErtsAsyncQ,
) -> (
    &'static ErtsTse,
    arinsal_thr_progress::UnmanagedRegistration,
) {
    let tse = erts_tse_fetch();
    erts_tse_return(tse);
    let registration = raw::register_unmanaged(tse);
    aq.initialize(&ErtsThrQInit {
        live_queue: ErtsThrQLive::Long,
        live_objects: ErtsThrQLive::Short,
        arg: std::ptr::from_ref(tse).cast_mut().cast(),
        notify: Some(raw::async_wakeup),
        auto_finalize_dequeue: false,
    });
    // Inform the main thread that we are done initializing...
    let init = &raw::async_data().expect("erts_init_async runs").init;
    let no = {
        let _guard = init.mtx().lock();
        let no = init.no_initialized.fetch_add(1, Ordering::Relaxed);
        init.cnd_signal();
        no
    };
    erts_msacc_init_thread("async", no, false);
    (tse, registration)
}

// Port of erts/emulator/beam/erl_async.c:414 (async_main), OTP-29.1.1.
fn async_main(aq: &'static ErtsAsyncQ) {
    let (tse, registration) = async_thread_init(aq);
    loop {
        let (a, prep_enq) = async_get(aq.thr_q(), tse);
        if a.port == Term::NIL {
            break; // Time to die
        }
        erts_msacc_set_state(MsaccState::Port);
        call1(
            a.async_invoke.expect("a driver job has async_invoke"),
            a.async_data,
        );
        erts_msacc_set_state(MsaccState::Other);
        async_reply(
            a,
            prep_enq.expect("a driver job has a prepared ready element"),
        );
    }
    // erts_thr_progress_unregister_unmanaged_thread
    drop(registration);
}

/// Terminate the async threads to flush their queues during a runtime exit.
// Port of erts/emulator/beam/erl_async.c:446 (erts_exit_flush_async), OTP-29.1.1.
pub fn erts_exit_flush_async() {
    let Some(async_) = raw::async_data() else {
        return;
    };
    let max_threads = erts_async_max_threads();
    // erts queues one stack `ErtsAsync` on every queue; each thread here gets its own, as
    // `async_get` writes the job's `q` on the dequeuing thread. They are not freed: the runtime
    // is about to terminate.
    for i in 0..max_threads {
        let a = AsyncPtr::alloc(ErtsAsync {
            hndl: None,
            port: Term::NIL,
            async_id: 0,
            async_data: std::ptr::null_mut(),
            pdl: std::ptr::null_mut(),
            async_invoke: None,
            async_free: None,
            sched_id: 0,
            q: None,
        });
        async_add(a, async_.async_q(i));
    }
    for i in 0..max_threads {
        raw::erts_thr_join(async_.async_q(i));
    }
}

/// Run up to `ERTS_MAX_ASYNC_READY_CALLS_IN_SEQ` finished jobs of the ready queue `varq`;
/// `true` when it may hold more.
// Port of erts/emulator/beam/erl_async.c:463 (erts_check_async_ready), OTP-29.1.1.
pub fn erts_check_async_ready(varq: *mut c_void) -> bool {
    let arq = raw::ready_queue(varq);
    let mut res = true;
    for _ in 0..ERTS_MAX_ASYNC_READY_CALLS_IN_SEQ {
        let Some(data) = arq.thr_q.dequeue_data() else {
            res = false;
            break;
        };
        let mut a = AsyncPtr::from_dequeued(data);
        if let Some(AsyncQ::FinDeQ(fin_deq)) = a.q.take() {
            arq.with_fin_deq(|arq_fin_deq| {
                erts_thr_q_append_finalize_dequeue_data(arq_fin_deq, &fin_deq);
            });
        }
        call_async_ready(&a);
        a.free();
    }
    arq.with_fin_deq(erts_thr_q_finalize_dequeue);
    res
}

/// Whether the ready queue `varq` is clean.
// Port of erts/emulator/beam/erl_async.c:488 (erts_async_ready_clean), OTP-29.1.1.
pub fn erts_async_ready_clean(varq: *mut c_void) -> AsyncReadyClean {
    let arq = raw::ready_queue(varq);
    let cstate = arq.thr_q.clean();
    if arq.with_fin_deq(erts_thr_q_finalize_dequeue) {
        return AsyncReadyClean::Dirty;
    }
    match cstate {
        CleanState::Dirty => AsyncReadyClean::Dirty,
        CleanState::NeedThrProgress => {
            AsyncReadyClean::NeedThrProgress(arq.thr_q.need_thr_progress())
        }
        CleanState::Clean => AsyncReadyClean::Clean,
    }
}

/// `driver_async_port_key`: `internal_port_data` of the port id spreads ports over the async
/// queues.
// Port of erts/emulator/beam/erl_async.c:518 (driver_async_port_key), OTP-29.1.1.
pub(crate) fn driver_async_port_key(prt: Port) -> c_uint {
    prt.number() as c_uint
}

/// `driver_async` on the locked port `prt`: queue `async_invoke(async_data)` on the async
/// thread `key` picks (round robin on the job id without a key; `*key` becomes the queue
/// index). Returns the job id; with no async threads the job runs here and the result is 0.
// Port of erts/emulator/beam/erl_async.c:541 (driver_async), OTP-29.1.1.
pub(crate) fn driver_async(
    prt: Port,
    key: Option<&mut c_uint>,
    async_invoke: DrvFn1,
    async_data: *mut c_void,
    async_free: Option<DrvFn1>,
) -> c_long {
    let mut sched_id = crate::erl_process::sched_data_key::erts_get_scheduler_id();
    if sched_id == 0 {
        sched_id = 1;
    }
    let mut a = ErtsAsync {
        sched_id,
        hndl: prt.driver().handle(),
        port: prt.id(),
        pdl: std::ptr::null_mut(),
        async_data,
        async_invoke: Some(async_invoke),
        async_free,
        async_id: 0,
        q: None,
    };
    let id = match raw::async_data() {
        None => 0,
        Some(async_) => {
            let mut id;
            loop {
                id = async_
                    .init
                    .id
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1);
                if id != 0 {
                    break;
                }
            }
            if id < 0 {
                id = id.wrapping_neg();
            }
            id as c_long
        }
    };
    a.async_id = id;
    let max_threads = erts_async_max_threads();
    let qix = match key {
        None if max_threads > 0 => (id as usize % max_threads) as c_uint,
        None => 0,
        Some(key) => {
            let qix = if max_threads > 0 {
                (*key as usize % max_threads) as c_uint
            } else {
                0
            };
            *key = qix;
            qix
        }
    };
    if max_threads > 0 {
        let pdl = prt.f_pdl().load(Ordering::Acquire) as *mut PortDataLock;
        if !pdl.is_null() {
            threads::pdl_inc(pdl);
            a.pdl = pdl;
        }
        let async_ = raw::async_data().expect("erts_init_async created the async threads");
        async_add(AsyncPtr::alloc(a), async_.async_q(qix as usize));
        return id;
    }
    {
        let _msacc = erts_msacc_push_and_set_state(MsaccState::Port);
        call1(async_invoke, async_data);
    }
    if crate::drv::io::async_ready(&prt, async_data)
        && let Some(async_free) = async_free
    {
        let _msacc = erts_msacc_push_and_set_state(MsaccState::Port);
        call1(async_free, async_data);
    }
    id
}

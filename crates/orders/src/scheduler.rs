//! The sleep of a scheduler without work, on its thread event and in the scheduler pollset, and
//! what ends it: a process in its run queue, auxiliary work, the delayed wakeups of another
//! scheduler. Walked is `scheduler_wait` with the files it calls into; below is what it uses of
//! the rest of the emulator, for a node without timers, tracing and dirty schedulers.

use crate::drv::misc_aux_work;
use crate::drv::thr_queue::{CleanState, erts_thr_q_init};
pub use crate::erts_process::ssi;
use crate::erts_process::{DelayedAuxWorkWakeup, DelayedAuxWorkWakeupJob};
pub use crate::model::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use crate::model::futex::Errno;
use crate::model::{DEADLOCK, Limit, Memory, as_thread, finds, holds, meanwhile, spawn, start};
pub use crate::poll::ERTS_POLL_NO_TIMEOUT;
use crate::poll::ErtsPollThread;
pub(crate) use crate::thr_progress;
use crate::thr_progress::ErtsThrPrgrData;
pub(crate) use crate::thr_progress::erts_cache_aligned;
use crate::thr_progress::ethread::{ErtsMtx, EthrMutexGuard};
pub use crate::thr_progress::ethread::{erts_tse_return, erts_tse_wait};
use crate::thread_progress::lead;
use crate::threads::{Permanent, Scheduler, schedulers};
use crate::vm::poll_spin::PollWakes;
use std::cell::Cell;
use std::ffi::c_void;
use std::pin::Pin;

/// `erts_get_monotonic_time`: no time passes, and no timer is set.
pub const NOW: i64 = 0;
const NO_TIMER: i64 = i64::MAX;

pub struct ErtsSchedulerData {
    pub ssi: &'static ssi::ErtsSchedulerSleepInfo,
    pub thr_progress_data: &'static ErtsThrPrgrData,
    pub aux_work_data: ErtsAuxWorkData,
    pub alcu_blockscan: (),
    pub unread_deadlines: Unread,
    pub poll_wakes: PollWakes,
    reductions: Reductions,
    runq: &'static ErtsRunQueue,
    spins: ErtsSchedBusyWaitParams,
    told: &'static Told,
    /// Thread progress that makes a process ready, as a later operation does.
    later: Cell<Option<u64>>,
    /// Has `thr_progress_data`.
    threads: Permanent<Vec<Scheduler>>,
}

/// Work that another scheduler left here and tells of by a delayed wakeup, as it does with timers
/// that it has canceled: to put a process in a run queue.
struct Told {
    lock: ErtsMtx,
    process_for: Cell<Option<&'static ErtsRunQueue>>,
}
include!(concat!(env!("OUT_DIR"), "/scheduler_data.rs"));

impl ErtsSchedulerData {
    pub fn runq(&self) -> &ErtsRunQueue {
        self.runq
    }
    pub fn dirty_kind(&self) -> Option<DirtyKind> {
        None
    }
    pub fn no(&self) -> usize {
        self.aux_work_data.sched_id
    }
    pub fn sched_wall_time_change(&self, _: bool) {}
    pub fn next_timeout_time(&self) -> u64 {
        NO_TIMER as u64
    }
    pub fn timer_wheel(&self) -> Option<TimerWheel> {
        Some(TimerWheel)
    }

    /// Looks for a process until there is one, as `erts_schedule` does.
    fn schedule(&'static self) {
        let mut rq = run_queue::RqHold {
            rq: self.runq,
            guard: None,
        };
        rq.lock();
        while !self.runq.has_runnable_work() {
            crate::vm::wait(self, &mut rq);
        }
        self.runq.length.set(self.runq.length.get() - 1);
        self.runq.processes.write();
        rq.unlock();
    }

    /// Has a process made ready once thread progress has passed all that is done so far.
    fn queue_later(&'static self) {
        let later = thr_progress::erts_thr_progress_later(self.thr_progress_data);
        self.later.set(Some(later));
        thr_progress::erts_thr_progress_wakeup(later);
        ssi::set_aux_work_flags_wakeup_nob(self.ssi, thr_progress::SSI_AUX_WORK_THR_PRGR_LATER_OP);
    }

    /// Leaves work for this scheduler; the caller tells it.
    fn leave_told(&'static self, process_for: &'static ErtsSchedulerData) {
        let _lock = Pin::static_ref(&self.told.lock).lock();
        self.told.process_for.set(Some(process_for.runq));
    }

    /// Gives this scheduler miscellaneous auxiliary work: to put a process in its own queue.
    fn schedule_misc(&self) {
        unsafe fn add2runq(runq: *mut c_void) {
            // SAFETY: run queues are never freed.
            unsafe { &*runq.cast::<ErtsRunQueue>() }.add2runq();
        }
        let runq = std::ptr::from_ref(self.runq).cast_mut().cast();
        // SAFETY: the argument is what the function expects.
        unsafe { misc_aux_work::erts_schedule_misc_aux_work(self.no(), add2runq, runq) };
    }
}

pub fn erts_get_scheduler_id() -> usize {
    0
}

/// The flag of the work in [`Told`].
const TOLD: u32 = ssi::ERTS_SSI_AUX_WORK_ASYNC_READY;

pub struct ErtsAuxWorkData {
    pub sched_id: usize,
    pub ssi: &'static ssi::ErtsSchedulerSleepInfo,
    delayed_wakeup: DelayedAuxWorkWakeup,
}

/// `handle_aux_work` for the four kinds there are here.
pub fn handle_aux_work(
    esdp: Option<&ErtsSchedulerData>,
    _: &ErtsAuxWorkData,
    (): &(),
    mut aux_work: u32,
    waiting: bool,
) -> u32 {
    let esdp = esdp.expect("a scheduler");
    if aux_work & crate::erts_process::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP != 0 {
        aux_work = esdp.handle_delayed_aux_work_wakeup(aux_work, waiting);
    }
    if aux_work & ssi::ERTS_SSI_AUX_WORK_MISC != 0 {
        // SAFETY: the scheduler is the only one that takes from its queue.
        let (state, _) = unsafe { misc_aux_work::handle_misc_aux_work(&esdp.aux_work_data) };
        aux_work &= !ssi::ERTS_SSI_AUX_WORK_MISC;
        // Elements that wait for thread progress are left: a walk does not free them.
        if state == CleanState::Dirty {
            let flag = ssi::ERTS_SSI_AUX_WORK_MISC;
            esdp.ssi.aux_work.fetch_or(flag, Ordering::Relaxed);
            aux_work |= flag;
        }
    }
    if aux_work & TOLD != 0 {
        ssi::unset_aux_work_flags_mb(esdp.ssi, TOLD);
        let lock = Pin::static_ref(&esdp.told.lock).lock();
        let process_for = esdp.told.process_for.take();
        drop(lock);
        if let Some(runq) = process_for {
            runq.add2runq();
        }
        aux_work &= !TOLD;
    }
    // The flag stays set until progress is there, but the scheduler does not wait for it awake.
    if aux_work & thr_progress::SSI_AUX_WORK_THR_PRGR_LATER_OP != 0 {
        let later = esdp.later.get().expect("a later operation");
        if thr_progress::has_reached_value(later) {
            ssi::unset_aux_work_flags_mb(esdp.ssi, thr_progress::SSI_AUX_WORK_THR_PRGR_LATER_OP);
            esdp.later.set(None);
            esdp.runq.add2runq();
        }
        aux_work &= !thr_progress::SSI_AUX_WORK_THR_PRGR_LATER_OP;
    }
    aux_work
}

pub struct ErtsRunQueue {
    mtx: ErtsMtx,
    pub ix: usize,
    pub flags: AtomicU32,
    pub sleepers: NoSleepers,
    ssi: &'static ssi::ErtsSchedulerSleepInfo,
    /// Guarded by `mtx`.
    length: Cell<u32>,
    processes: Memory,
}
include!(concat!(env!("OUT_DIR"), "/run_queue.rs"));

struct RunQueueScheduler {
    ssi: &'static ssi::ErtsSchedulerSleepInfo,
}

impl ErtsRunQueue {
    pub fn has_runnable_work(&self) -> bool {
        self.length.get() != 0
    }
    fn scheduler(&self) -> RunQueueScheduler {
        RunQueueScheduler { ssi: self.ssi }
    }
    /// `add2runq`: queues a process under the lock, and wakes the scheduler after it.
    fn add2runq(&'static self) {
        let lock = Pin::static_ref(&self.mtx).lock();
        self.length.set(self.length.get() + 1);
        self.processes.write();
        drop(lock);
        self.wake_scheduler();
    }
}

pub mod run_queue {
    use super::{ErtsRunQueue, EthrMutexGuard, Pin};

    pub struct RqHold<'a> {
        pub(super) rq: &'static ErtsRunQueue,
        pub(super) guard: Option<EthrMutexGuard<'a>>,
    }
    impl RqHold<'_> {
        pub fn lock(&mut self) {
            if self.guard.is_none() {
                self.guard = Some(Pin::static_ref(&self.rq.mtx).lock());
            }
        }
        pub fn unlock(&mut self) {
            self.guard = None;
        }
    }
}

pub mod balance {
    pub const FLG_NONEMPTY: u32 = 1;
    pub const PORT_BIT: u32 = 2;
}

/// Of the owner alone, so it needs no order.
struct Reductions(Cell<u64>);
impl Reductions {
    fn load(&self, _: Ordering) -> u64 {
        self.0.get()
    }
}

/// `erts_sched_poll_enabled` and the number of rounds of a spin.
#[derive(Clone, Copy)]
struct Node {
    poll: bool,
    spin: i32,
}
std::thread_local! {
    /// Of the walk: its threads are one thread of the system.
    static NODE: Cell<Node> = const { Cell::new(Node { poll: false, spin: 0 }) };
}
pub fn erts_sched_poll_enabled() -> bool {
    NODE.get().poll
}

pub struct ErtsSchedBusyWaitParams {
    pub tse: AtomicI32,
    pub aux_work: AtomicI32,
}
pub fn sched_get_busy_wait_params(esdp: &ErtsSchedulerData) -> &ErtsSchedBusyWaitParams {
    &esdp.spins
}

/// `erts_check_io`: polls again after a wakeup that was not an interrupt.
pub fn erts_check_io(psi: &ErtsPollThread, timeout_time: i64, _: bool) -> bool {
    loop {
        match psi.wait(timeout_time) {
            Err(Errno::AGAIN) => {}
            Err(Errno::INTR | Errno::TIMEDOUT) => return false,
            other => unreachable!("I/O without files: {other:?}"),
        }
    }
}

pub fn erts_port_task_outstanding_io_tasks() -> &'static AtomicU32 {
    static NONE: AtomicU32 = AtomicU32::new(0);
    &NONE
}

pub struct TimerWheel;
impl TimerWheel {
    pub fn check_next_timeout_time(&self, _: impl FnOnce() -> i64) -> i64 {
        NO_TIMER
    }
}
pub fn scheduler_time(_: &ErtsSchedulerData, _: bool) -> u64 {
    NOW as u64
}
pub fn bump_timers(_: &ErtsSchedulerData, _: u64) {
    unreachable!("no timer is set")
}

pub struct Unread;
impl Unread {
    pub fn settle(&self, _: &ErtsSchedulerData) {}
}

/// Dirty schedulers have a sleep of their own.
#[derive(Clone, Copy)]
pub enum DirtyKind {}
pub fn dirty_active(kind: DirtyKind, _: i32) {
    match kind {}
}
pub struct NoSleepers;
impl NoSleepers {
    pub fn insert(&self, _: &ssi::ErtsSchedulerSleepInfo) {
        unreachable!("no dirty scheduler")
    }
    pub fn remove(&self, _: &ssi::ErtsSchedulerSleepInfo) {
        unreachable!("no dirty scheduler")
    }
}

pub mod arinsal_term {
    pub enum ExitMode {
        Abort,
    }
    pub fn erts_exit(_: ExitMode, text: &str) -> ! {
        panic!("{text}")
    }
}

// Statistics.
pub fn sched_waiting(_: u32, _: &ErtsRunQueue) {}
pub fn sched_active(_: u32, _: &ErtsRunQueue) {}
pub fn erts_sched_wall_time_change(_: &ErtsSchedulerData, _: bool) {}
pub fn erts_io_clear_nif_select_handles(_: &ErtsSchedulerData) {}
pub enum MsaccState {
    Sleep,
    CheckIo,
}
/// The state is popped when this is dropped.
pub struct Pushed;
pub fn erts_msacc_push_and_set_state(_: MsaccState) -> Pushed {
    Pushed
}
pub mod msacc {
    pub fn erts_msacc_set_state(_: super::MsaccState) {}
}

/// `count` schedulers that have waited for processes and for auxiliary work before.
fn node(count: usize, node: Node) -> Permanent<Vec<ErtsSchedulerData>> {
    NODE.set(node);
    let threads = schedulers(count);
    erts_thr_q_init(count);
    misc_aux_work::init_misc_aux_work(ssi::aligned_sched_sleep_info(), count);
    let pollset: &ErtsPollThread = Box::leak(Box::new(ErtsPollThread::new()));
    let all = Permanent::new(
        threads
            .get()
            .iter()
            .enumerate()
            .map(|(ix, thread)| {
                if node.poll {
                    thread.ssi.set_poll_thread(pollset);
                }
                scheduler_data(ix + 1, count, &threads, node)
            })
            .collect::<Vec<_>>(),
    );
    all_sleep(all.get(), 0);
    for (id, esdp) in all.get().iter().enumerate() {
        esdp.schedule_misc();
        as_thread(id, || esdp.schedule());
        esdp.leave_told(esdp);
        ssi::set_aux_work_flags_wakeup_nob(esdp.ssi, TOLD);
        as_thread(id, || esdp.schedule());
    }
    all
}

/// Each scheduler goes to sleep while those before it do; the last one gets them all up.
fn all_sleep(all: &'static [ErtsSchedulerData], id: usize) {
    let Some(esdp) = all.get(id) else {
        return all.iter().for_each(|esdp| esdp.runq.add2runq());
    };
    meanwhile(move || all_sleep(all, id + 1));
    as_thread(id, || esdp.schedule());
}

fn scheduler_data(
    no: usize,
    count: usize,
    threads: &Permanent<Vec<Scheduler>>,
    node: Node,
) -> ErtsSchedulerData {
    let no_job = DelayedAuxWorkWakeupJob {
        sched: 0,
        aux_work: 0,
    };
    let thread = &threads.get()[no - 1];
    ErtsSchedulerData {
        ssi: thread.ssi,
        thr_progress_data: thread.tpd(),
        aux_work_data: ErtsAuxWorkData {
            sched_id: no,
            ssi: thread.ssi,
            delayed_wakeup: DelayedAuxWorkWakeup {
                next: Cell::new(crate::erts_process::ERTS_DELAYED_WAKEUP_INFINITY),
                sched2jix: vec![Cell::new(-1); count + 1].into(),
                jix: Cell::new(-1),
                job: vec![Cell::new(no_job); count + 1].into(),
            },
        },
        alcu_blockscan: (),
        unread_deadlines: Unread,
        poll_wakes: PollWakes::default(),
        reductions: Reductions(Cell::new(0)),
        runq: Box::leak(Box::new(ErtsRunQueue {
            mtx: ErtsMtx::new(),
            ix: no,
            flags: AtomicU32::new(0),
            sleepers: NoSleepers,
            ssi: thread.ssi,
            length: Cell::new(0),
            processes: Memory::new(),
        })),
        spins: ErtsSchedBusyWaitParams {
            tse: AtomicI32::new(node.spin),
            aux_work: AtomicI32::new(node.spin),
        },
        told: Box::leak(Box::new(Told {
            lock: ErtsMtx::new(),
            process_for: Cell::new(None),
        })),
        later: Cell::new(None),
        threads: threads.clone(),
    }
}

/// The state in which the scheduler that polls spins first: four short waits.
fn let_it_spin(esdp: &'static ErtsSchedulerData) {
    for _ in 0..4 {
        crate::vm::short_wait(esdp);
    }
}

/// Another thread puts a process in the queue of a scheduler that has none.
fn a_process_for_a_sleeper(on: Node) {
    let all = node(1, on);
    let esdp = &all.get()[0];
    let_it_spin(esdp);
    start();
    let waker = spawn(1, || esdp.runq.add2runq());
    esdp.schedule();
    waker.join().unwrap();
}

/// Another thread gives the scheduler auxiliary work, which makes a process ready.
fn aux_work_for_a_sleeper(on: Node) {
    let all = node(1, on);
    let esdp = &all.get()[0];
    start();
    let waker = spawn(1, || esdp.schedule_misc());
    esdp.schedule();
    waker.join().unwrap();
}

/// The second piece of work may come while the scheduler takes the first one: either it finds both,
/// or it is told again.
fn more_aux_work_for_a_sleeper(on: Node) {
    let all = node(1, on);
    let esdp = &all.get()[0];
    start();
    let waker = spawn(1, || {
        esdp.schedule_misc();
        esdp.schedule_misc();
    });
    esdp.schedule();
    esdp.schedule();
    waker.join().unwrap();
}

/// A scheduler has work for another one, tells it when it goes to sleep itself, and is woken by
/// what the other one does.
fn a_delayed_wakeup(on: Node) {
    let all = node(2, on);
    let [one, other] = all.get().as_slice() else {
        unreachable!()
    };
    start();
    let sleeper = spawn(1, || {
        other.schedule();
        one.runq.add2runq();
    });
    other.leave_told(other);
    one.schedule_aux_work_wakeup(other.no(), TOLD);
    one.schedule();
    sleeper.join().unwrap();
}

const EVENT: Node = Node {
    poll: false,
    spin: 0,
};
const POLLSET: Node = Node {
    poll: true,
    spin: 0,
};
/// Two rounds: longer spins give no other orders, only more.
const SPIN: Node = Node {
    poll: true,
    spin: 2,
};

/// A scheduler sleeps until thread progress lets it release something, beside a thread that is not
/// managed and holds progress back for a while. Whoever ends the wait of the other has to wake it.
fn progress_for_a_sleeper(on: Node) {
    // Managed thread 0 is the auxiliary thread, which sleeps, and 1 the first scheduler.
    let all = node(2, on);
    let esdp = &all.get()[1];
    lead(&esdp.threads);
    let auxiliary = esdp.threads.get()[0].tpd();
    thr_progress::erts_thr_progress_active(auxiliary, false);
    thr_progress::erts_thr_progress_prepare_wait(auxiliary);
    as_thread(1, start);
    let reader = spawn(2, || {
        thr_progress::erts_thr_progress_unmanaged_delay().continue_()
    });
    esdp.queue_later();
    esdp.schedule();
    reader.join().unwrap();
}

/// One scheduler stops the others. The other one gets there while it runs, and sleeps until the
/// stop is over; then it goes to sleep for want of work, and no stop waits for it.
fn a_stop() {
    let all = node(2, EVENT);
    let [one, other] = all.get().as_slice() else {
        unreachable!()
    };
    start();
    let stopped = spawn(1, || {
        one.runq.processes.read();
        thr_progress::scheduler_progress(other.thr_progress_data);
        one.runq.processes.read();
        thr_progress::erts_thr_progress_prepare_wait(other.thr_progress_data);
    });
    thr_progress::erts_thr_progress_block();
    one.runq.processes.write();
    thr_progress::erts_thr_progress_unblock();
    stopped.join().unwrap();
}

const ALL: Limit = None;
const AUX_WORK: Limit = Some(3);
/// With two schedulers that work and sleep.
const TWO_SCHEDULERS: Limit = Some(2);
const STOP: Limit = Some(5);

#[test]
fn a_process_ends_a_sleep_on_the_event() {
    holds(ALL, || a_process_for_a_sleeper(EVENT));
}

#[test]
fn a_process_ends_a_sleep_in_the_pollset() {
    holds(ALL, || a_process_for_a_sleeper(POLLSET));
}

#[test]
fn a_process_ends_a_spin_before_the_pollset() {
    holds(ALL, || a_process_for_a_sleeper(SPIN));
}

#[test]
fn aux_work_ends_a_sleep_on_the_event() {
    holds(ALL, || aux_work_for_a_sleeper(EVENT));
}

#[test]
fn aux_work_ends_a_sleep_in_the_pollset() {
    holds(ALL, || aux_work_for_a_sleeper(POLLSET));
}

#[test]
fn aux_work_that_comes_while_there_is_some_is_not_missed() {
    holds(AUX_WORK, || more_aux_work_for_a_sleeper(EVENT));
}

#[test]
fn finds_an_aux_work_flag_cleared_without_its_barrier() {
    let fault = "aux work flag cleared without its barrier";
    finds(AUX_WORK, fault, DEADLOCK, || {
        more_aux_work_for_a_sleeper(EVENT);
    });
}

#[test]
fn a_delayed_wakeup_arrives() {
    holds(TWO_SCHEDULERS, || a_delayed_wakeup(EVENT));
}

#[test]
fn progress_ends_a_sleep() {
    holds(AUX_WORK, || progress_for_a_sleeper(EVENT));
}

#[test]
fn finds_an_end_of_a_delay_without_its_barrier() {
    let fault = "end of a delay without its barrier";
    finds(AUX_WORK, fault, DEADLOCK, || progress_for_a_sleeper(EVENT));
}

/// Without the atomic instructions of ARMv8.1 the load overtakes the announcement of the sleep.
#[test]
fn finds_a_relaxed_look_for_aux_work() {
    let fault = "relaxed look for aux work";
    finds(ALL, fault, DEADLOCK, || aux_work_for_a_sleeper(EVENT));
    finds(ALL, fault, DEADLOCK, || aux_work_for_a_sleeper(POLLSET));
}

#[test]
fn a_stop_waits_and_ends() {
    holds(STOP, a_stop);
}

#[test]
fn finds_a_poke_without_its_barrier() {
    let fault = "poke without its barrier";
    finds(ALL, fault, DEADLOCK, || aux_work_for_a_sleeper(EVENT));
    finds(ALL, fault, DEADLOCK, || aux_work_for_a_sleeper(POLLSET));
    finds(TWO_SCHEDULERS, fault, DEADLOCK, || a_delayed_wakeup(EVENT));
}

#[test]
fn finds_a_sleep_after_the_wakeup() {
    let fault = "sleep of a scheduler that was woken";
    finds(ALL, fault, DEADLOCK, || a_process_for_a_sleeper(EVENT));
    finds(ALL, fault, DEADLOCK, || a_process_for_a_sleeper(POLLSET));
    finds(ALL, fault, DEADLOCK, || a_process_for_a_sleeper(SPIN));
}

#[test]
fn finds_a_pollset_made_ready_late() {
    // A look at the pollset before the sleep leaves it as one that was woken.
    let fault = "pollset made ready after the scheduler said that it sleeps";
    finds(ALL, fault, DEADLOCK, || a_process_for_a_sleeper(SPIN));
}

#[test]
fn finds_a_wait_for_the_end_of_a_stop_without_its_barrier() {
    let fault = "wait for the end of a stop without its barrier";
    finds(STOP, fault, DEADLOCK, a_stop);
}

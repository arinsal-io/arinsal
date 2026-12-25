//! Unit tests of the timer service: the time tree, the wheel, BIF timers, pause and resume of
//! BIF timers, and cancellation across schedulers.

use super::bif_timer::{access_btm, cancel_bif_timer};
use super::create::{ErtsCreateTimerFunc, ErtsTmrType, create_hl_timer, create_tw_timer};
use super::paused_bif_timer::erts_pause_bif_timers;
use super::raw::{self, TimerPtr, UnreadDeadlines, handle_canceled_queue};
use super::timeout_pos::{BIF_TIMER_SHORT_TIME, get_timeout_pos};
use super::{TimerService, erts_create_timer_service};
use crate::erl_time_sup::erts_get_monotonic_time;
use crate::twheel::{TIMER_WHEEL_MSEC, TimerWheel};
use crate::unique::ordinary_ref_words;
use arinsal_term::message::OwnedSignal;
use arinsal_term::{Term, atoms};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};

struct DropMessage(Arc<AtomicBool>);

impl Drop for DropMessage {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

type Deliveries = Mutex<Vec<(u64, Option<u64>)>>;

struct ObservedMessage {
    id: u64,
    deliveries: Arc<Deliveries>,
}
arinsal_term::magic_payload!(
    DropMessage => drop_canceled_timer_message,
    ObservedMessage => drop_expired_timer_message,
);

impl Drop for ObservedMessage {
    fn drop(&mut self) {
        let root = crate::erts_get_scheduler_data(|esdp| {
            esdp.timer_service()
                .unwrap()
                .yield_root
                .get()
                .map(|t| t.refn_value())
        })
        .flatten();
        self.deliveries.lock().unwrap().push((self.id, root));
    }
}

/// A BIF timer to a pid, with the receiver tree's reference but no `receiver.proc`.
fn insert_to_process(
    esdp: &crate::ErtsSchedulerData,
    refn: u64,
    deadline: u64,
    payload: impl arinsal_term::MagicPayload,
) -> TimerPtr {
    let mut heap = arinsal_term::VecHeap::new();
    let message =
        arinsal_term::TermBuilder::new(&mut heap).magic_ref(arinsal_term::MagicBin::new(payload));
    // A pid receiver whose `receiver.proc` is not set.
    create_tw_timer(
        esdp,
        deadline,
        false,
        ErtsTmrType::Bif {
            msg: message,
            refn: ordinary_ref_words(refn),
        },
        Term::from(crate::Pid::new(0, 0)),
    )
}

/// A BIF timer to a registered name: no receiver process is needed.
fn insert(wheel: &TimerTest, refn: u64, deadline: u64) -> TimerPtr {
    let tmo = deadline.saturating_sub(wheel.now()) as i64;
    let create_timer: ErtsCreateTimerFunc = if tmo < TIMER_WHEEL_MSEC {
        create_tw_timer
    } else {
        create_hl_timer
    };
    let mut heap = arinsal_term::VecHeap::new();
    let message = arinsal_term::TermBuilder::new(&mut heap)
        .magic_ref(arinsal_term::MagicBin::new(wheel.observed_message(refn)));
    create_timer(
        wheel.esdp,
        deadline,
        tmo < BIF_TIMER_SHORT_TIME,
        ErtsTmrType::Bif {
            msg: message,
            refn: ordinary_ref_words(refn),
        },
        Term::atom(arinsal_term::Atom(1)),
    )
}

#[test]
fn rb_tree_insert_delete_fixups_preserve_invariants() {
    let wheel = test_wheel(0);
    let mut keys: Vec<u64> = (1..=2_000).collect();
    let mut seed = 0x1234_5678_u64;
    for i in (1..keys.len()).rev() {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        keys.swap(i, seed as usize % (i + 1));
    }
    for key in &keys {
        insert(&wheel, refn(*key), TIMER_WHEEL_MSEC as u64 + *key);
        wheel.service().time_tree.validate();
    }
    for key in keys {
        wheel.cancel(refn(key)).expect("timer remains in the tree");
        wheel.service().time_tree.validate();
    }
    similar_asserts::assert_eq!(wheel.service().time_tree.root(), None);
    similar_asserts::assert_eq!(thread_progress(), 2_000);
}

// Let the owner's real later-op list reach a reclamation point, then process it.
fn thread_progress() -> usize {
    crate::erts_get_scheduler_data(|esdp| {
        let managed = &esdp.thr_progress_data;
        let target = crate::thr_progress::erts_thr_progress_later(managed);
        while !crate::thr_progress::has_reached_value(target) {
            crate::thr_progress::scheduler_progress(managed);
        }
        drain_cleanup_ops(esdp)
    })
    .unwrap()
}

fn pending_cleanup_ops(esdp: &crate::ErtsSchedulerData) -> usize {
    crate::thr_progress::raw::aux_work_later_ref(esdp.aux_work_data.later_cell()).list_len()
}

fn drain_cleanup_ops(esdp: &crate::ErtsSchedulerData) -> usize {
    use crate::thr_progress::{LaterOpHandle, handle_thr_prgr_later_op};
    let count = pending_cleanup_ops(esdp);
    let current = crate::thr_progress::current_value();
    loop {
        match handle_thr_prgr_later_op(esdp.aux_work_data.later_cell(), current, &esdp.ssi.aux_work)
        {
            LaterOpHandle::Empty => return count,
            LaterOpHandle::More => {}
            LaterOpHandle::Waiting => panic!("cleanup is still waiting for thread progress"),
        }
    }
}

/// `btm.refn` of the BIF timer made with reference number `n`.
const fn refn(n: u64) -> u64 {
    n
}

struct TimerTest {
    scheduler: &'static crate::Scheduler,
    esdp: &'static crate::ErtsSchedulerData,
    deliveries: Arc<Deliveries>,
}

impl std::ops::Deref for TimerTest {
    type Target = TimerService;

    fn deref(&self) -> &Self::Target {
        self.service()
    }
}

impl TimerTest {
    fn observed_message(&self, id: u64) -> ObservedMessage {
        ObservedMessage {
            id,
            deliveries: self.deliveries.clone(),
        }
    }

    fn take_deliveries(&self) -> Vec<(u64, Option<u64>)> {
        std::mem::take(&mut *self.deliveries.lock().unwrap())
    }

    fn service(&self) -> &'static TimerService {
        self.esdp.timer_service().unwrap()
    }

    fn wheel(&self) -> &TimerWheel {
        self.esdp.timer_wheel().unwrap()
    }

    fn now(&self) -> u64 {
        self.esdp.last_monotonic_time.get() / 1_000_000
    }

    fn bump_timers(&self, now: u64) {
        self.esdp.last_monotonic_time.set(now * 1_000_000);
        self.wheel().bump_timers(now as i64);
    }

    /// The ticks from the manual clock to the position of an active timer that
    /// `access_btm` finds (and cancels). `access_btm` reads the real clock for its own
    /// time left and aborts if that is behind `last_monotonic_time`, so the manual
    /// clock is set aside around the call.
    fn access(&self, id: u64, cancel: bool) -> Option<u64> {
        let tmr = self.service().lookup_bif_timer(ordinary_ref_words(id))?;
        let left = tmr.read_timeout() - self.now();
        let manual = self.esdp.last_monotonic_time.replace(0);
        let found = access_btm(Some(tmr), self.esdp.no(), self.esdp, cancel, None);
        self.esdp.last_monotonic_time.set(manual);
        found.map(|_| left)
    }

    fn cancel(&self, id: u64) -> Option<u64> {
        self.access(id, true)
    }

    fn remaining(&self, id: u64) -> Option<u64> {
        self.access(id, false)
    }

    fn cleanup_canceled(&self, timer: TimerPtr) {
        self.service().cleanup_canceled(self.esdp, timer);
    }

    fn has_timers(&self) -> bool {
        self.service().has_timers(self.wheel())
    }
}

/// The scheduler of the runtime after `erl_init`; the test thread plays its scheduler
/// threads. The other managed threads `erts_start_schedulers` starts are the poll threads
/// (erl_process.c erts_start_schedulers -> poll_thread), started here as erts does, so
/// thread-progress registration completes.
fn test_scheduler(workers: usize) -> &'static crate::Scheduler {
    static POLL_THREADS: std::sync::Once = std::sync::Once::new();
    let scheduler = crate::boot::test_scheduler_unstarted(workers);
    POLL_THREADS.call_once(|| {
        crate::check_io::erts_start_poll_threads(&arinsal_alloc::ethread::EthrThrOpts {
            detached: true,
            ..Default::default()
        })
    });
    scheduler
}

fn test_wheel(worker: usize) -> TimerTest {
    let scheduler = test_scheduler(worker + 1);
    let esdp = crate::sched_data_key::erts_scheduler_ix(worker);
    init_test_time_sup(esdp);
    std::thread::scope(|scope| {
        park_other_managed_threads(scope, &[worker + 1]);
        register_stand_in(worker + 1);
    });
    crate::sched_data_key::set_sched_data(esdp);
    TimerTest {
        scheduler,
        esdp,
        deliveries: Arc::default(),
    }
}

/// The clock is read for the timers armed since the last time when the scheduler settles them
/// or the list is full, for each that is still armed, and never for an earlier moment.
#[test]
fn unread_deadlines_are_settled_together() {
    let wheel = test_wheel(0);
    let esdp = wheel.esdp;
    let list = UnreadDeadlines::new();
    let arm = |tmo: u32| {
        let timer = TimerPtr::tw_timer_alloc();
        timer.arm_tw_unread(esdp, tmo);
        list.push(esdp, timer);
        timer
    };
    let from = |moment| move |tmo: u32| get_timeout_pos(moment, i64::from(tmo));
    let start = from(erts_get_monotonic_time(esdp));

    let timers = [100, 50, 5000].map(|tmo| (arm(tmo), tmo));
    for (timer, tmo) in timers {
        similar_asserts::assert_eq!(timer.unread_tmo(), Some(tmo));
    }
    timers[1].0.clear_tw_deadline();
    list.settle(esdp);
    for (timer, tmo) in [timers[0], timers[2]] {
        similar_asserts::assert_eq!(timer.unread_tmo(), None);
        assert!(timer.tw_deadline() >= start(tmo));
    }
    similar_asserts::assert_eq!(timers[1].0.tw_deadline(), 0);

    let full: Vec<_> = (1..=UnreadDeadlines::LEN as u32)
        .map(|tmo| (arm(tmo), tmo))
        .collect();
    for &(timer, tmo) in &full {
        similar_asserts::assert_eq!(timer.unread_tmo(), None);
        assert!(timer.tw_deadline() >= start(tmo));
    }
    let next = arm(7);
    similar_asserts::assert_eq!(next.unread_tmo(), Some(7));
    for (timer, _) in timers.into_iter().chain(full).chain([(next, 7)]) {
        timer.destroy();
    }
}

/// `ssi->event = erts_tse_fetch(); erts_tse_return(ssi->event)`, as the scheduler thread
/// funcs do before they register with thread progress.
fn fetch_ssi_event(ssi: &crate::ssi::ErtsSchedulerSleepInfo) {
    ssi.set_event(arinsal_thr_progress::ethread::erts_tse_fetch());
    arinsal_thr_progress::ethread::erts_tse_return(ssi.event());
}

fn init_test_time_sup(esdp: &crate::ErtsSchedulerData) {
    // These wheel walks use exact ticks on a manually advanced clock.
    let wheel = Box::leak(Box::new(TimerWheel::new(0)));
    esdp.timer_wheel.set(Some(wheel));
    esdp.next_tmo_ref
        .set(Some(crate::twheel::erts_get_next_timeout_reference(wheel)));
    let service = erts_create_timer_service(crate::thr_progress::current_value());
    esdp.timer_service.set(Some(service));
}

/// Register this thread as the managed thread with aux-work TID `tid`, passing what
/// `sched_thread_func` (`esdp->thr_progress_data`) or `aux_thread` (no esdp, preferred
/// wakeup) pass: later cleanup ops ask `erts_thr_prgr_data(awdp->esdp)` for the wakeup.
// Port of erts/emulator/beam/erl_process.c (sched_thread_func, aux_thread), OTP-29.1.1.
fn register_stand_in(tid: usize) -> &'static crate::thr_progress::ErtsThrPrgrData {
    let ssi = &crate::ssi::aligned_sched_sleep_info()[tid];
    fetch_ssi_event(ssi);
    let esdp = (1..=crate::erl_process::erts_no_schedulers())
        .contains(&tid)
        .then(|| crate::sched_data_key::erts_scheduler_ix(tid - 1));
    crate::ssi::raw::register_managed(
        ssi,
        esdp.map(|esdp| (&esdp.thr_progress_data, tid)),
        esdp.is_none(),
    )
}

fn park_other_managed_threads<'scope, 'env>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    active: &[usize],
) {
    for tid in 0..crate::ssi::aligned_sched_sleep_info().len() {
        if !active.contains(&tid) {
            scope.spawn(move || {
                let managed = register_stand_in(tid);
                // erl_process.c:3576-3579 (scheduler_wait).
                crate::thr_progress::erts_thr_progress_active(managed, false);
                crate::thr_progress::erts_thr_progress_prepare_wait(managed);
            });
        }
    }
}

#[test]
fn remote_cancellation_waits_for_queue_progress_and_timer_reclamation_progress() {
    let _scheduler = test_scheduler(2);
    let esdp = crate::sched_data_key::erts_scheduler_ix(0);
    init_test_time_sup(esdp);
    crate::sched_data_key::set_sched_data(esdp);
    let freed = Arc::new(AtomicBool::new(false));
    let timer_id = refn(77);
    let service = esdp.timer_service().unwrap();
    insert_to_process(esdp, timer_id, 100, DropMessage(Arc::clone(&freed)));
    let timer = service
        .lookup_bif_timer(ordinary_ref_words(timer_id))
        .expect("inserted timer");
    let timer_word = timer.to_word();
    // Each process stays alive until both have cancelled: a process that exits first
    // cancels its own timer (erl_hl_timer.c erts_cancel_proc_timers via erts_do_exit_process),
    // and the peer's cancel_timer then returns false in erts too.
    use arinsal_test_child::CommandExt as _;
    let reference = arinsal_test_child::timeout()
        .args([
            "60",
            "erl",
            "+S",
            "2:2",
            "-noshell",
            "-eval",
            "Parent=self(), A=spawn_opt(fun() -> receive {peer,B} -> R=erlang:send_after(60000,self(),tick), B!{timer,self(),R}, receive {timer,_,Other} -> C=erlang:cancel_timer(Other), Parent!{done,is_reference(R),is_integer(C)}, receive stop -> ok end end end end,[{scheduler,1}]), B=spawn_opt(fun() -> receive {peer,A} -> R=erlang:send_after(60000,self(),tick), A!{timer,self(),R}, receive {timer,_,Other} -> C=erlang:cancel_timer(Other), Parent!{done,is_reference(R),is_integer(C)}, receive stop -> ok end end end end,[{scheduler,2}]), A!{peer,B}, B!{peer,A}, D1=receive {done,X1,Y1}->{X1,Y1} end, D2=receive {done,X2,Y2}->{X2,Y2} end, A!stop, B!stop, io:format(\"~tp\",[lists:sort([D1,D2])]), halt().",
        ])
        .output_polled();
    match reference {
        Ok(output) if output.status.success() => {
            similar_asserts::assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                "[{true,true},{true,true}]"
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("OTP differential unavailable: erl is not on PATH");
        }
        other => panic!("OTP cross-scheduler cancel_timer probe failed: {other:?}"),
    }

    let barrier = Arc::new(Barrier::new(2));
    let target = std::sync::atomic::AtomicU64::new(0);
    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::scope(|scope| {
        park_other_managed_threads(scope, &[1, 2]);
        let queue_ref = &service.canceled_queue;
        let barrier_ref = Arc::clone(&barrier);
        let freed_ref = &freed;
        let target_ref = &target;
        scope.spawn(move || {
            let managed = register_stand_in(2);
            let timer = TimerPtr::from_word(timer_word);
            // No `receiver.proc`: canceled, with no tree reference to hand over.
            similar_asserts::assert_eq!(timer.read_timeout(), 100);
            similar_asserts::assert_eq!(cancel_bif_timer(timer, None), -1);
            assert!(freed_ref.load(Ordering::SeqCst));
            raw::cq_enqueue(queue_ref, timer, -1);
            ready_tx.send(()).unwrap();
            for _ in 0..8 {
                barrier_ref.wait();
                let target = target_ref.load(Ordering::SeqCst);
                while crate::thr_progress::current_value() < target {
                    crate::thr_progress::scheduler_progress(managed);
                    std::thread::yield_now();
                }
                barrier_ref.wait();
            }
        });

        let managed = register_stand_in(1);
        ready_rx.recv().unwrap();
        let handle = || {
            handle_canceled_queue(
                &service.canceled_queue,
                service,
                managed,
                true,
                100,
                |timer| service.cleanup_canceled(esdp, timer),
            )
        };
        let first = handle();

        let mut last_need_thr_progress = first.need_thr_progress;
        // erl_thr_progress.c: only the leader advances the value, once every other managed
        // thread confirmed it, and erts schedulers keep updating until it does. A round
        // with a fixed number of updates can end with the leader done before the other
        // thread confirmed, so each round runs until the value moved two steps.
        for _ in 0..8 {
            target.store(crate::thr_progress::later_value(), Ordering::SeqCst);
            barrier.wait();
            while crate::thr_progress::current_value() < target.load(Ordering::SeqCst) {
                crate::thr_progress::scheduler_progress(managed);
                std::thread::yield_now();
            }
            barrier.wait();
            last_need_thr_progress = handle().need_thr_progress;
        }
        assert!(first.need_thr_progress);
        assert!(!last_need_thr_progress);
    });
    assert!(freed.load(Ordering::SeqCst));
    // The timer remains addressable with refc zero until the scheduled later-op runs.
    similar_asserts::assert_eq!(pending_cleanup_ops(esdp), 1);
    similar_asserts::assert_eq!(TimerPtr::from_word(timer_word).get().references(), 0);
    similar_asserts::assert_eq!(drain_cleanup_ops(esdp), 1);
    similar_asserts::assert_eq!(pending_cleanup_ops(esdp), 0);
}

fn drain(wheel: &TimerTest, now: u64) -> Vec<u64> {
    wheel.take_deliveries();
    wheel.bump_timers(now);
    wheel
        .take_deliveries()
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn bump(wheel: &TimerTest, now: u64) -> Vec<u64> {
    let mut ids = Vec::new();
    loop {
        ids.extend(drain(wheel, now));
        if wheel.wheel().next_timeout_time() as u64 > now || !wheel.has_timers() {
            return ids;
        }
    }
}

#[test]
fn deadlines_and_cancel() {
    let wheel = test_wheel(0);
    insert(&wheel, refn(1), 1);
    insert(&wheel, refn(2), 257);
    insert(&wheel, refn(3), 65_537);
    similar_asserts::assert_eq!(wheel.cancel(refn(3)), Some(65_537));
    similar_asserts::assert_eq!(bump(&wheel, 1), [refn(1)]);
    similar_asserts::assert_eq!(wheel.remaining(refn(2)), Some(256));
    similar_asserts::assert_eq!(bump(&wheel, 256), Vec::<u64>::new());
    similar_asserts::assert_eq!(bump(&wheel, 257), [refn(2)]);
}

#[test]
fn bif_timer_queues_its_existing_buffer_on_a_message_reference() {
    let wheel = test_wheel(0);
    let pid = wheel.scheduler.spawn().unwrap();
    let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
    let mut heap = arinsal_term::VecHeap::new();
    let message = Term::local_ref(&mut heap, ordinary_ref_words(refn(2)));
    let timer = create_tw_timer(
        wheel.esdp,
        10,
        true,
        ErtsTmrType::Bif {
            msg: message,
            refn: ordinary_ref_words(refn(1)),
        },
        Term::from(pid),
    );
    {
        let process = process.ptr();
        let mut btm = process.lock_btm();
        process.bif_timers(&mut btm).insert(timer.btm_mut());
        timer.set_bif_receiver(process.inc_refc());
    }
    let copied = timer.btm().message();
    assert_ne!(copied, message);
    drop(heap);

    wheel.bump_timers(10);
    let mut node: OwnedSignal<crate::Event> = {
        let mut main = process.lock_main();
        crate::CP::new(&process, &mut main)
            .msgq()
            .unlink_at_save()
            .expect("timer message")
    };
    similar_asserts::assert_eq!(node.from(), Term::atom(atoms::CLOCK_SERVICE));
    assert!(node.fragment_words().is_none());
    let words = node.message_words();
    similar_asserts::assert_eq!(words.token, Term::atom(atoms::UNDEFINED));
    similar_asserts::assert_eq!(words.term, copied);
    assert!(words.has_heap_frag());
    similar_asserts::assert_eq!(
        words.term.local_ref_numbers(),
        Some(ordinary_ref_words(refn(2)))
    );
}

#[test]
fn read_timer_ignores_a_canceled_timer_awaiting_owner_cleanup() {
    let wheel = test_wheel(0);
    insert_to_process(wheel.esdp, refn(1), 10, wheel.observed_message(1));
    let index = wheel.lookup_bif_timer(ordinary_ref_words(refn(1))).unwrap();
    assert!(index.btm().cancel());

    similar_asserts::assert_eq!(wheel.remaining(refn(1)), None);
    wheel.cleanup_canceled(index);
    similar_asserts::assert_eq!(thread_progress(), 1);
}

// Port of erts/emulator/beam/erl_hl_timer.c (timer_pre_dec_refc, hl_timer_dec_refc), OTP-29.1.1:
// the process-tree reference keeps a timer the wheel no longer holds.
#[test]
fn process_tree_reference_keeps_the_timer_after_wheel_removal() {
    // A BIF timer: in `btm_tree` by its reference until the cancel takes it out.
    let id = refn(1);
    let wheel = test_wheel(0);
    insert_to_process(wheel.esdp, id, 10, wheel.observed_message(1));
    let index = wheel.lookup_bif_timer(ordinary_ref_words(id)).unwrap();

    similar_asserts::assert_eq!(wheel.cancel(id), Some(10));
    similar_asserts::assert_eq!(wheel.lookup_bif_timer(ordinary_ref_words(id)), None);
    similar_asserts::assert_eq!(thread_progress(), 0);
    // exit_cancel_bif_timer: the process tree drops the last reference and schedules the
    // destroy itself.
    similar_asserts::assert_eq!(index.get().references(), 1);
    TimerService::release_entry(index);
    similar_asserts::assert_eq!(thread_progress(), 1);
}

// Port of erts/emulator/beam/erl_hl_timer.c (erts_pause_bif_timers, create_paused_bif_timer,
// access_btm), OTP-29.1.1: each active timer of the tree is canceled, leaves the tree and gets a
// paused copy. One whose timeout won the state CAS stays in the tree and, unlike in erts, gets no
// copy: it has sent its message.
#[test]
fn pause_holds_the_timers_it_cancels() {
    let wheel = test_wheel(0);
    let pid = wheel.scheduler.spawn().unwrap();
    let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
    let process = process.ptr();
    let now = crate::erl_time_sup::erts_get_monotonic_time(wheel.esdp) / 1_000_000;
    let timers = (1..=5u64)
        .map(|key| {
            let mut heap = arinsal_term::VecHeap::new();
            let msg = Term::local_ref(&mut heap, ordinary_ref_words(refn(100 + key)));
            let tmr = create_tw_timer(
                wheel.esdp,
                now + 10_000 * key,
                false,
                ErtsTmrType::Bif {
                    msg,
                    refn: ordinary_ref_words(refn(key)),
                },
                Term::from(pid),
            );
            let mut btm = process.lock_btm();
            process.bif_timers(&mut btm).insert(tmr.btm_mut());
            tmr.set_bif_receiver(process.inc_refc());
            tmr
        })
        .collect::<Vec<_>>();
    assert!(timers[2].btm().time_out());

    let main = process.lock_main();
    erts_pause_bif_timers(wheel.esdp, &process, None);
    erts_pause_bif_timers(wheel.esdp, &process, None);
    drop(main);

    for key in 1..=5u64 {
        // The canceled timers left this scheduler's `btm_tree` too.
        similar_asserts::assert_eq!(
            wheel
                .lookup_bif_timer(ordinary_ref_words(refn(key)))
                .is_some(),
            key == 3
        );
    }
    let mut btm = process.lock_btm();
    let (tree, mut paused) = process.btm_fields(&mut btm);
    similar_asserts::assert_eq!(tree.len(), 1);
    let paused = paused.get().expect("paused list");
    similar_asserts::assert_eq!(paused.dec(), 1);
    let mut copies = Vec::new();
    while let Some(held) = paused.pop() {
        let words = held.message.local_ref_numbers().expect("copied message");
        let key = (1..=5u64)
            .find(|key| ordinary_ref_words(refn(100 + key)) == words)
            .expect("a message of one of the timers");
        assert!(held.remaining > 10_000 * key - 5_000 && held.remaining <= 10_000 * key + 1);
        copies.push(key);
    }
    copies.sort_unstable();
    similar_asserts::assert_eq!(copies, [1, 2, 4, 5]);
}

#[test]
fn bif_timers_are_found_by_reference_until_they_time_out() {
    let wheel = test_wheel(0);
    let ids = [5u64, 1, 9, 3, 7].map(refn);
    for (n, id) in ids.iter().enumerate() {
        insert(&wheel, *id, 10 + n as u64);
    }
    for id in ids {
        similar_asserts::assert_eq!(
            wheel
                .lookup_bif_timer(ordinary_ref_words(id))
                .map(|t| t.refn_value()),
            Some(id)
        );
    }
    similar_asserts::assert_eq!(wheel.bif_timer_messages().len(), 5);
    similar_asserts::assert_eq!(drain(&wheel, 11), [ids[0], ids[1]]);
    similar_asserts::assert_eq!(wheel.lookup_bif_timer(ordinary_ref_words(ids[0])), None);
    similar_asserts::assert_eq!(wheel.remaining(ids[2]), Some(1));
    similar_asserts::assert_eq!(wheel.bif_timer_messages().len(), 3);
    similar_asserts::assert_eq!(thread_progress(), 2);
}

#[test]
fn timeout_callback_retires_the_bif_timer_before_cancel() {
    let wheel = test_wheel(0);
    insert(&wheel, refn(1), 1);
    similar_asserts::assert_eq!(drain(&wheel, 1), [refn(1)]);
    assert!(wheel.cancel(refn(1)).is_none());
    assert!(!wheel.has_timers());
}

#[test]
fn time_tree_timers_fire_through_the_service_timer_in_order() {
    let wheel = test_wheel(0);
    let deadline = TIMER_WHEEL_MSEC as u64 + 100;
    for id in (1..=3).map(refn) {
        insert(&wheel, id, deadline);
    }
    insert(&wheel, refn(4), deadline + 5);
    insert(&wheel, refn(5), 50);
    similar_asserts::assert_eq!(
        (1..=5)
            .map(refn)
            .filter(|&id| wheel
                .lookup_bif_timer(ordinary_ref_words(id))
                .unwrap()
                .hlt())
            .count(),
        4
    );
    similar_asserts::assert_eq!(wheel.cancel(refn(2)), Some(deadline));
    similar_asserts::assert_eq!(bump(&wheel, 50), [refn(5)]);
    assert!(wheel.wheel().check_next_timeout_time(|| 50) as u64 <= deadline * 1_000_000);
    similar_asserts::assert_eq!(bump(&wheel, deadline - 1), Vec::<u64>::new());
    similar_asserts::assert_eq!(bump(&wheel, deadline), [refn(3), refn(1)]);
    similar_asserts::assert_eq!(wheel.remaining(refn(4)), Some(5));
    similar_asserts::assert_eq!(bump(&wheel, deadline + 5), [refn(4)]);
    assert!(!wheel.has_timers());
    assert!(!wheel.service_timer.is_active());
}

#[test]
fn deleting_a_same_time_representative_promotes_the_last_list_timer() {
    let wheel = test_wheel(0);
    let deadline = TIMER_WHEEL_MSEC as u64 + 100;
    for id in 1..=3 {
        insert(&wheel, refn(id), deadline);
    }

    wheel.cancel(refn(1)).expect("representative is active");
    wheel.time_tree.validate();
    similar_asserts::assert_eq!(
        wheel.next_timeout.get().map(|timer| timer.refn_value()),
        Some(refn(3))
    );
    similar_asserts::assert_eq!(
        wheel.time_tree.smallest().map(|timer| timer.refn_value()),
        Some(refn(3))
    );

    similar_asserts::assert_eq!(drain(&wheel, deadline), [refn(2), refn(3)]);
    assert!(wheel.time_tree.root().is_none());
    similar_asserts::assert_eq!(thread_progress(), 3);
}

#[test]
fn same_time_time_tree_yields_after_one_hundred_before_the_representative() {
    let wheel = test_wheel(0);
    let deadline = TIMER_WHEEL_MSEC as u64 + 100;
    for id in 1..=205 {
        insert(&wheel, refn(id), deadline);
    }

    wheel.bump_timers(deadline);
    let deliveries = wheel.take_deliveries();
    let fired: Vec<_> = deliveries.iter().map(|&(id, _)| id).collect();
    similar_asserts::assert_eq!(fired, (2..=205).chain([1]).map(refn).collect::<Vec<_>>(),);
    assert!(
        deliveries.contains(&(refn(102), Some(refn(1)))),
        "next service callback sees the yielded representative"
    );
    assert!(wheel.yield_root.get().is_none());
    assert!(wheel.next_timeout.get().is_none());
    assert!(!wheel.service_timer.is_active());
    similar_asserts::assert_eq!(thread_progress(), 205);
}

#[test]
fn a_large_bump_yields_and_continues_in_order() {
    let wheel = test_wheel(0);
    let deadline = 16_384 + 123;
    for id in (1..=20_050).map(refn) {
        insert(&wheel, id, deadline);
    }
    let mut ids = drain(&wheel, deadline);
    assert!(ids.len() < 20_050);
    assert!(wheel.wheel().next_timeout_time() as u64 <= deadline);
    ids.extend(bump(&wheel, deadline));
    similar_asserts::assert_eq!(ids, (1..=20_050).map(refn).collect::<Vec<_>>());
}

// Port of erts/emulator/beam/erl_hl_timer.c (access_btm), OTP-29.1.1: a timer whose
// timeout started cannot be canceled or read, even before its timeout has run.
#[test]
fn a_triggered_timer_is_no_longer_cancelable() {
    let wheel = test_wheel(0);
    insert(&wheel, refn(1), 5);
    insert(&wheel, refn(2), 5);
    similar_asserts::assert_eq!(drain(&wheel, 5), [refn(1), refn(2)]);
    assert!(wheel.cancel(refn(2)).is_none());
    similar_asserts::assert_eq!(wheel.remaining(refn(2)), None);
    assert!(!wheel.has_timers());
}

// Port of erts/emulator/beam/erl_hl_timer.c (schedule_tw_timer_destroy,
// scheduled_tw_timer_destroy), OTP-29.1.1: each timer is its own allocation, freed by a
// later-op only after thread progress, never reused while a reader may still hold it.
#[test]
fn timers_are_freed_by_a_later_op_after_timeout_and_cancel() {
    let wheel = test_wheel(0);
    for round in 0..10u64 {
        for id in 0..100 {
            let id = refn(round * 1000 + id);
            insert(&wheel, id, round * 10 + 5);
        }
        for id in 0..50 {
            wheel.cancel(refn(round * 1000 + id));
        }
        similar_asserts::assert_eq!(bump(&wheel, round * 10 + 5).len(), 50);
        similar_asserts::assert_eq!(thread_progress(), 100);
    }
    assert!(!wheel.has_timers());
}

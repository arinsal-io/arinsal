//! The delay of thread progress by an unmanaged thread against the leader.

use crate::model::atomic::{AtomicBool, AtomicPtr, Ordering};
use crate::model::{
    CONCURRENT, ENDLESS, Limit, Memory, as_thread, finds, holds, spawn, start, yield_now,
};
use crate::thr_progress::{
    ErtsThrPrgrData, current_value, erts_thr_progress_finalize_wait,
    erts_thr_progress_has_reached_this, erts_thr_progress_later, erts_thr_progress_prepare_wait,
    erts_thr_progress_unmanaged_delay, has_reached_value, scheduler_progress,
};
use crate::threads::{Permanent, Scheduler, schedulers};

struct Shared {
    published: AtomicPtr<Memory>,
    object: Memory,
}

/// Waits as a scheduler that has nothing else to do and does not sleep.
fn until_reached(tpd: &ErtsThrPrgrData, value: u64) {
    loop {
        let before = current_value();
        if erts_thr_progress_has_reached_this(before, value) {
            return;
        }
        scheduler_progress(tpd);
        // Only then: loom shows a thread that has yielded no value again that it saw before.
        if current_value() == before {
            yield_now();
        }
    }
}

/// The setup of a leader, the first scheduler: progress has gone on, and both counters of delays
/// have been in use. The others slept meanwhile.
pub fn lead(all: &[Scheduler]) {
    let tpd = all[0].tpd();
    for (id, other) in all.iter().enumerate().skip(1) {
        as_thread(id, || erts_thr_progress_prepare_wait(other.tpd()));
    }
    scheduler_progress(tpd);
    for _ in 0..2 {
        let delay = as_thread(9, erts_thr_progress_unmanaged_delay);
        let value = erts_thr_progress_later(tpd);
        scheduler_progress(tpd);
        as_thread(9, || delay.continue_());
        while !has_reached_value(value) {
            scheduler_progress(tpd);
        }
    }
    for (id, other) in all.iter().enumerate().skip(1) {
        as_thread(id, || erts_thr_progress_finalize_wait(other.tpd()));
    }
}

/// A thread that is not managed looks an object up and uses it under a delay.
fn look_up_and_use(shared: &Shared) {
    let delay = erts_thr_progress_unmanaged_delay();
    look_up(shared);
    delay.continue_();
}

fn look_up(shared: &Shared) {
    // SAFETY: null or the object of this order.
    if let Some(object) = unsafe { shared.published.load(Ordering::Acquire).as_ref() } {
        object.read();
    }
}

/// Meanwhile a scheduler unlinks the object and releases it after thread progress.
fn unlink_and_release(tpd: &ErtsThrPrgrData, shared: &Shared) {
    shared
        .published
        .store(std::ptr::null_mut(), Ordering::Relaxed);
    until_reached(tpd, erts_thr_progress_later(tpd));
    shared.object.release();
}

fn published_object() -> Permanent<Shared> {
    let shared = Permanent::new(Shared {
        published: AtomicPtr::new(std::ptr::null_mut()),
        object: Memory::new(),
    });
    let object = std::ptr::from_ref(&shared.object).cast_mut();
    shared.published.store(object, Ordering::Relaxed);
    shared
}

fn a_delay_and_a_release() {
    let all = schedulers(1);
    let shared = published_object();
    lead(&all);
    start();
    let reader = spawn(1, {
        let shared = shared.clone();
        move || look_up_and_use(&shared)
    });
    unlink_and_release(all[0].tpd(), &shared);
    reader.join().unwrap();
}

/// Before the object is unlinked, the leader finds the delay of another thread and lets new ones
/// count in the other counter.
fn a_delay_while_the_counters_change() {
    let all = schedulers(1);
    let shared = published_object();
    let tpd = all[0].tpd();
    lead(&all);
    let earlier = as_thread(2, erts_thr_progress_unmanaged_delay);
    erts_thr_progress_later(tpd);
    start();
    let reader = spawn(1, {
        let shared = shared.clone();
        move || look_up_and_use(&shared)
    });
    let earlier = spawn(2, || earlier.continue_());
    scheduler_progress(tpd);
    earlier.join().unwrap();
    scheduler_progress(tpd);
    unlink_and_release(tpd, &shared);
    reader.join().unwrap();
}

/// A managed thread wakes up while the leader makes progress without it. It has to say its value
/// before it looks at the global one again, or it says one that the leader has passed, and no
/// progress is made until it sleeps the next time.
fn a_wakeup_beside_progress() {
    let all = schedulers(2);
    let shared = published_object();
    let done: Permanent<AtomicBool> = Permanent::new(AtomicBool::new(false));
    done.load(Ordering::Relaxed);
    lead(&all);
    as_thread(1, || erts_thr_progress_prepare_wait(all[1].tpd()));
    start();
    let woken = spawn(1, {
        let (all, shared, done) = (all.clone(), shared.clone(), done.clone());
        move || {
            let tpd = all[1].tpd();
            erts_thr_progress_finalize_wait(tpd);
            look_up(&shared);
            until_reached(tpd, erts_thr_progress_later(tpd));
            done.store(true, Ordering::Release);
            erts_thr_progress_prepare_wait(tpd);
        }
    });
    let tpd = all[0].tpd();
    unlink_and_release(tpd, &shared);
    while !done.load(Ordering::Acquire) {
        let before = current_value();
        scheduler_progress(tpd);
        if current_value() == before {
            yield_now();
        }
    }
    woken.join().unwrap();
}

const MANY: Limit = Some(5);
const FEW: Limit = Some(3);
/// With two managed threads.
const MANAGED: Limit = Some(2);

#[test]
fn a_delay_holds_back_a_release() {
    holds(MANY, a_delay_and_a_release);
}

#[test]
fn a_delay_holds_while_the_counters_change() {
    holds(FEW, a_delay_while_the_counters_change);
}

#[test]
fn a_thread_that_wakes_up_takes_part_in_progress() {
    holds(MANAGED, a_wakeup_beside_progress);
}

#[test]
fn finds_a_value_with_a_load_barrier() {
    let fault = "value of progress followed by a load barrier only";
    finds(MANAGED, fault, ENDLESS, a_wakeup_beside_progress);
}

#[test]
fn finds_a_delay_without_its_barrier() {
    finds(
        MANY,
        "delay without the barrier after the count",
        CONCURRENT,
        a_delay_and_a_release,
    );
}

#[test]
fn finds_a_delay_that_does_not_look_again() {
    finds(
        FEW,
        "delay without the look at the changed counter",
        CONCURRENT,
        a_delay_while_the_counters_change,
    );
}

#[test]
fn finds_a_leader_without_its_barrier() {
    finds(
        FEW,
        "leader without the barrier after the change of counters",
        CONCURRENT,
        a_delay_while_the_counters_change,
    );
}

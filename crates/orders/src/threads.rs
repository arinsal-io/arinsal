//! Threads that are registered with thread progress as the schedulers are.

use crate::erts_process::ssi::{
    ErtsSchedulerSleepInfo, init_sched_sleep_info, raw::register_managed,
};
use crate::model::{as_thread, meanwhile};
use crate::thr_progress::ErtsThrPrgrData;
use crate::thr_progress::ethread::{erts_tse_fetch, erts_tse_return};
use std::ops::Deref;
use std::rc::Rc;

/// A thing that lives as long as the threads of an order, which see it as `'static`.
pub struct Permanent<T: 'static>(Rc<T>);
impl<T> Permanent<T> {
    pub fn new(value: T) -> Self {
        Self(Rc::new(value))
    }
    /// For the runtime's own `'static` references.
    pub fn get(&self) -> &'static T {
        // SAFETY: the tests keep one until every thread of the order has ended.
        unsafe { &*Rc::as_ptr(&self.0) }
    }
}
impl<T> Clone for Permanent<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}
impl<T> Deref for Permanent<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

/// What a scheduler has for its sleep and its thread progress.
pub struct Scheduler {
    pub ssi: &'static ErtsSchedulerSleepInfo,
    tpd: ErtsThrPrgrData,
}
impl Scheduler {
    pub fn tpd(&self) -> &ErtsThrPrgrData {
        &self.tpd
    }
}

/// Registers `count` managed threads in the setup, with the callbacks that schedulers have. A
/// registration sleeps until all are there, so each one makes the next.
pub fn schedulers(count: usize) -> Permanent<Vec<Scheduler>> {
    crate::thr_progress::erts_thr_progress_pre_init();
    crate::thr_progress::erts_thr_progress_init(count, count, 1);
    // The entry of the auxiliary thread is in front.
    let ssi = &init_sched_sleep_info(count, 0)[1..];
    let all = Permanent::new(
        ssi.iter()
            .map(|ssi| Scheduler {
                ssi,
                tpd: ErtsThrPrgrData::new_esdp(),
            })
            .collect::<Vec<_>>(),
    );
    register(all.get(), 0);
    all
}

fn register(all: &'static [Scheduler], id: usize) {
    let Some(scheduler) = all.get(id) else { return };
    meanwhile(move || register(all, id + 1));
    as_thread(id, || {
        let tse = erts_tse_fetch();
        scheduler.ssi.set_event(tse);
        erts_tse_return(tse);
        register_managed(scheduler.ssi, Some((&scheduler.tpd, id)), false);
    });
}

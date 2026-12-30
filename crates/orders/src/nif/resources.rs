//! `nif/src/resources.rs` and the walks over it.
#![expect(dead_code, reason = "parts of the shipped items that no walk needs")]

use super::boxes::Box;
use super::raw::deref;
use super::{ErtsModuleNif, LaterOps, SCHEDULER};
use crate::model::atomic::{AtomicPtr, Ordering};
use crate::model::{CONCURRENT, Limit, finds, holds, spawn, start, yield_now};
use crate::thr_progress::{
    AuxWorkLater, LaterOpHandle, current_value, erts_thr_progress_block,
    erts_thr_progress_prepare_wait, erts_thr_progress_unblock, handle_thr_prgr_later_op,
    scheduler_progress,
};
use crate::thread_progress::lead;
use crate::threads::{Permanent, schedulers};
use std::cell::UnsafeCell;
use std::ffi::c_int;
use std::ptr;
use std::sync::Arc;

type Term = usize;

/// The callbacks: whether there are any is all that counts here.
#[derive(Clone, Copy, Default)]
struct ErlNifResourceTypeInit {
    dtor: Option<fn()>,
}

const ERL_NIF_RT_CREATE: c_int = 1;
const ERL_NIF_RT_TAKEOVER: c_int = 2;

include!(concat!(env!("OUT_DIR"), "/nif_resources.rs"));

/// The type of a library that a new version of it takes over.
struct Takeover {
    old: ErtsModuleNif,
    new: ErtsModuleNif,
    ty: Arc<ResourceType>,
    later: UnsafeCell<AuxWorkLater>,
}

const CALLBACKS: ErlNifResourceTypeInit = ErlNifResourceTypeInit { dtor: Some(|| {}) };

fn takeover() -> Permanent<Takeover> {
    let old = ErtsModuleNif::new();
    let shared = Permanent::new(Takeover {
        ty: Arc::new(ResourceType {
            real: AtomicPtr::new(ptr::null_mut()),
            module: 0,
            name: 0,
        }),
        old,
        new: ErtsModuleNif::new(),
        later: UnsafeCell::new(AuxWorkLater::new()),
    });
    let owner = Box::into_raw(Box::new(TypeOwner::new(&shared.old, CALLBACKS)));
    shared.ty.real.store(owner, Ordering::Relaxed);
    shared
}

/// A callback of a resource on a thread that no stop of the schedulers waits for: the library it
/// runs in is one of the two, and stays open until it returned.
fn callback(shared: &Takeover) {
    let in_effect = shared.ty.in_effect();
    assert!(
        ptr::eq(in_effect.owner, &shared.old) || ptr::eq(in_effect.owner, &shared.new),
        "the owner was released while it was read"
    );
    // SAFETY: a library of this order.
    unsafe { &*in_effect.owner }.code.read();
    drop(in_effect);
}

/// `publish_nif` (natives/erl_nif.rs) as far as types go, then the purge of the old library and
/// the scheduler's later operations.
fn load_and_purge(
    shared: &Permanent<Takeover>,
    tpd: &'static crate::thr_progress::ErtsThrPrgrData,
) {
    let later: LaterOps = (&shared.get().later, tpd);
    SCHEDULER.set(Some(later));
    let mut opened = vec![OpenedType {
        op: ERL_NIF_RT_TAKEOVER,
        ty: Arc::clone(&shared.ty),
        callbacks: CALLBACKS,
        next: None,
    }];
    prepare_opened_rt(&mut opened, &shared.new);
    erts_thr_progress_block();
    let retired = commit_opened_rt(opened);
    erts_thr_progress_unblock();
    retired.release_later();
    let old = ptr::from_ref(&shared.old).cast_mut();
    // SAFETY: the two references that the instance of the module had.
    unsafe {
        ErtsModuleNif::deref_dynlib(old);
        ErtsModuleNif::deref_nifmod(old);
    }
    let aux_work = crate::model::atomic::AtomicU32::new(0);
    loop {
        let current = current_value();
        if let LaterOpHandle::Empty = handle_thr_prgr_later_op(later.0, current, &aux_work) {
            return;
        }
        scheduler_progress(tpd);
        if current_value() == current {
            yield_now();
        }
    }
}

fn a_takeover_beside_a_callback() {
    let all = schedulers(1);
    let shared = takeover();
    lead(&all);
    start();
    let reader = spawn(1, {
        let shared = shared.clone();
        move || callback(&shared)
    });
    load_and_purge(&shared, all.get()[0].tpd());
    reader.join().unwrap();
    // Every order releases the old library once, and nothing of the new one.
    let (old, new) = (&shared.old, &shared.new);
    let counts = [&old.refc, &old.dynlib_refc, &new.refc, &new.dynlib_refc];
    assert_eq!(
        counts.map(|count| count.load(Ordering::Relaxed)),
        [0, 0, 2, 2]
    );
}

/// A callback on another normal scheduler has no reference: the stop of the schedulers waits for it.
fn a_takeover_beside_a_scheduler() {
    let all = schedulers(2);
    let shared = takeover();
    lead(&all);
    start();
    let other = spawn(1, {
        let (all, shared) = (all.clone(), shared.clone());
        move || {
            callback(&shared);
            // It goes to sleep.
            erts_thr_progress_prepare_wait(all[1].tpd());
        }
    });
    load_and_purge(&shared, all.get()[0].tpd());
    other.join().unwrap();
}

const LIMIT: Limit = Some(5);

#[test]
fn a_callback_keeps_its_library() {
    holds(LIMIT, a_takeover_beside_a_callback);
}

#[test]
fn a_load_waits_for_a_scheduler_in_a_callback() {
    holds(LIMIT, a_takeover_beside_a_scheduler);
}

#[test]
fn finds_an_owner_released_at_once() {
    finds(
        LIMIT,
        "owner released at once",
        CONCURRENT,
        a_takeover_beside_a_callback,
    );
}

#[test]
fn finds_an_owner_read_without_a_delay() {
    finds(
        LIMIT,
        "owner read without a delay",
        CONCURRENT,
        a_takeover_beside_a_callback,
    );
}

#[test]
fn finds_a_callback_without_a_reference() {
    finds(
        LIMIT,
        "callback without a reference to its library",
        CONCURRENT,
        a_takeover_beside_a_callback,
    );
}

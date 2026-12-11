//! Port of erts/emulator/beam/erl_nif.c (run_resource_dtor, erts_fire_nif_monitor), OTP-29.1.1.

use arinsal_nif::{
    ERL_NIF_RT_CREATE, ErlNifEntry, ErlNifEnv, ErlNifResourceTypeInit, enif_alloc_resource,
    enif_make_resource, enif_open_resource_type_x, enif_release_resource, enif_sizeof_resource,
    erts_fire_nif_monitor, monitored_resource_ref, resource_monitor, static_nif_image,
};
use arinsal_term::Term;
use arinsal_term::raw::{ERTS_REF_THING_SIZE, erts_make_ref_in_buffer};
use arinsal_vm::nif_test_support;
use similar_asserts::assert_eq;
use std::ffi::{c_int, c_void};
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{OnceLock, mpsc};
use std::time::Duration;

#[test]
fn zero_binary_count_waits_for_the_resource_monitor_target() {
    static DESTROYED: OnceLock<mpsc::Sender<usize>> = OnceLock::new();
    static KIND: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
    static ENTRY: ErlNifEntry = ErlNifEntry::new(c"monitor_test", &[], Some(load), None, None);
    extern "C" fn dtor(_: *mut ErlNifEnv, data: *mut c_void) {
        DESTROYED
            .get()
            .unwrap()
            .send(enif_sizeof_resource(data))
            .unwrap();
    }
    extern "C" fn down(_: *mut ErlNifEnv, _: *mut c_void, _: *mut c_void, _: *mut c_void) {
        panic!("a demonitor target does not call down");
    }
    extern "C" fn load(env: *mut ErlNifEnv, _: *mut *mut c_void, _: Term) -> c_int {
        let callbacks = ErlNifResourceTypeInit::with_stop_and_down(Some(dtor), None, Some(down));
        let kind = enif_open_resource_type_x(
            env,
            c"monitored".as_ptr(),
            &callbacks,
            ERL_NIF_RT_CREATE,
            ptr::null_mut(),
        );
        KIND.store(kind, Ordering::Relaxed);
        i32::from(kind.is_null())
    }
    nif_test_support::start_nif_test_scheduler();
    let (destroyed, callback) = mpsc::channel();
    DESTROYED.set(destroyed).unwrap();
    let library = static_nif_image(&ENTRY, "monitor_test")
        .unwrap()
        .commit(Term::NIL)
        .unwrap();
    library.commit_standalone_types();
    let mut message = arinsal_nif::NifMessageEnv::new();
    let data = enif_alloc_resource(KIND.load(Ordering::Relaxed), 13);
    assert_eq!(enif_sizeof_resource(data), 13);
    let reference = enif_make_resource(message.env(), data);
    let bin = reference.magic_owner().unwrap();
    let mut buffer = [MaybeUninit::uninit(); ERTS_REF_THING_SIZE];
    let reference = erts_make_ref_in_buffer(&mut buffer);
    let monitor = resource_monitor(&bin, Term::pid(1, 0).unwrap(), reference);
    enif_release_resource(data);
    drop(bin);
    drop(message);
    // The last count is gone; the monitor keeps the block allocated for its destructor.
    assert!(monitored_resource_ref(monitor.view()).is_none());
    nif_test_support::wait_for_nif_test_aux_work();
    assert_eq!(callback.try_recv(), Err(mpsc::TryRecvError::Empty));
    erts_fire_nif_monitor(monitor);
    assert_eq!(callback.recv_timeout(Duration::from_secs(5)).unwrap(), 13);
    assert_eq!(callback.try_recv(), Err(mpsc::TryRecvError::Empty));
}

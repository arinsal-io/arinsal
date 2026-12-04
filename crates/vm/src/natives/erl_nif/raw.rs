// Port of erts/emulator/beam/erl_nif.c, OTP-29.1.1.

use super::ModuleNif;
use arinsal_nif::{ErlNifEnv, NifError};
use arinsal_term::Term;
use arinsal_thr_progress::ThreadEvent;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

pub(super) fn install_on_halt_callback(lib: &Arc<ModuleNif>) {
    // SAFETY: successful publication keeps the Arc allocation and its dynamic library
    // alive until the last dynlib reference uninstalls the callback.
    unsafe { lib.library.install_on_halt_callback() };
}

pub(super) fn uninstall_on_halt_callback(lib: &ModuleNif) {
    // SAFETY: this is the last dynamic library reference of a published library;
    // close_dynlib unlinks the callback once, before unloading.
    unsafe { lib.library.uninstall_on_halt_callback() };
}

// Port of erts/emulator/beam/erl_nif.c:409-417 (handle_halting_unblocked_halt), OTP-29.1.1.
pub(super) fn signal_halt_tse(slot: &AtomicPtr<ThreadEvent>) {
    let event = slot.load(Ordering::Relaxed);
    // SAFETY: WAITING and the preceding barrier synchronize with publication of the
    // exit thread's TSE. The exit thread keeps it alive until the OS process exits.
    unsafe { &*event }.signal();
}

/// Cache heap cursors for a callback on a MAIN-locked process.
// Port of erts/emulator/beam/erl_nif.c:249-282 (erts_pre_nif), OTP-29.1.1.
pub(super) fn erts_pre_nif(
    c_p: *mut crate::Process,
    lib: &Arc<ModuleNif>,
    tracee: *const std::ffi::c_void,
) -> arinsal_nif::ErlNifEnv {
    // SAFETY: the live, MAIN-locked Process and the library have their ABI fields at offset zero
    // and both remain live for the callback.
    unsafe { ErlNifEnv::from_process(c_p.cast(), Arc::as_ptr(lib).cast(), tracee) }
}

/// Read `env->proc`, returning null for an independent message environment.
// Port of erts/emulator/beam/erl_nif.c:180-203 (execution_state), OTP-29.1.1.
pub(super) fn env_process(env: *const ErlNifEnv) -> *mut crate::Process {
    // SAFETY: a non-null env belongs to this synchronous callback or a live phony process.
    unsafe { ErlNifEnv::process(env) }.cast()
}

/// The library owner has its ABI fields at offset zero.
pub(super) fn env_module_nif(env: *const ErlNifEnv) -> usize {
    // SAFETY: the emulator is running a live NIF callback with an owning ModuleNif.
    unsafe { ErlNifEnv::module(env) }.expose_provenance()
}

// Port of erts/emulator/beam/erl_nif.c:4956-4988 (erts_load_nif), OTP-29.1.1.
pub(super) fn load_callbacks(
    c_p: *mut crate::Process,
    lib: &Arc<ModuleNif>,
    previous: Option<&ModuleNif>,
    info: Term,
) -> Result<(), NifError> {
    let library = &lib.library;
    // SAFETY: the loader has code modification permission and has not published the library.
    unsafe { library.set_loading(true) };
    let result = if let Some(previous) = previous {
        let previous = &previous.library;
        if let Some(upgrade) = library.upgrade_callback() {
            let saved = previous.priv_data();
            let mut veto = 0;
            let scheduler = super::super::raw::load_nif_runtime(c_p)
                .scheduler()
                .expect("the process loading a NIF has a scheduler");
            scheduler.with_thread_progress_blocked(|| {
                let mut env = erts_pre_nif(c_p, lib, std::ptr::null());
                // SAFETY: thread progress is blocked with the caller's MAIN retaken. Both slots
                // belong to the live owners, and info is rooted in the calling process.
                veto = unsafe {
                    upgrade(
                        &mut env,
                        library.priv_data_slot(),
                        previous.priv_data_slot(),
                        info,
                    )
                };
                super::erts_post_nif(&mut env);
            });
            if veto != 0 {
                previous.restore_priv_data(saved);
                Err(NifError::UpgradeRejected(veto))
            } else {
                Ok(())
            }
        } else {
            Err(NifError::UpgradeUnsupported)
        }
    } else if let Some(load) = library.load_callback() {
        let mut env = erts_pre_nif(c_p, lib, std::ptr::null());
        // SAFETY: the caller holds MAIN, and the callback's owner and priv_data slot are live.
        let veto = unsafe { load(&mut env, library.priv_data_slot(), info) };
        super::erts_post_nif(&mut env);
        if veto != 0 {
            Err(NifError::LoadRejected(veto))
        } else {
            Ok(())
        }
    } else {
        Ok(())
    };
    // SAFETY: the library has yet to be published.
    unsafe { library.set_loading(false) };
    result
}

pub(super) fn commit_resource_types(lib: &Arc<ModuleNif>) {
    // SAFETY: the type's reference retains the ModuleNif and its library fields in this allocation.
    unsafe {
        lib.library
            .commit_resource_types(&(Arc::new(super::ModuleRefs(Arc::clone(lib))) as Arc<_>))
    };
}

// Port of erts/emulator/beam/erl_nif.c, OTP-29.1.1.

use super::ModuleNif;
use arinsal_alloc::ethread::{
    ErtsMtx, ErtsRwMtx, EthrMutexGuard, EthrRwMutexReadGuard, EthrRwMutexWriteGuard,
};
use arinsal_nif::{ErlNifEnv, NifError};
use arinsal_term::Term;
use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;

use arinsal_thr_progress::InitOnceStatic;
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
            let scheduler = crate::erl_process::erts_scheduler();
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

// Port of erts/emulator/beam/erl_nif.c (erts_load_nif: prepare_opened_rt), OTP-29.1.1.
pub(super) fn prepare_opened_rt(lib: &Arc<ModuleNif>) {
    // SAFETY: the type's reference retains the ModuleNif and its library fields in this allocation.
    unsafe {
        lib.library
            .prepare_opened_rt(&(Arc::new(super::ModuleRefs(Arc::clone(lib))) as Arc<_>))
    };
}

/// `erts_nif_call_tab`: the stub of every function of a library being loaded, keyed by its
/// `code_info_ptr`. `erts_call_nif_early` reads it until the `call_nif` code is in place.
// Port of erts/emulator/beam/erl_nif.c:4654-4700 (erts_nif_call_tab, erts_nif_call_tab_lock,
// nif_call_hash, nif_call_cmp), OTP-29.1.1.
struct NifCallTab(UnsafeCell<HashMap<usize, usize>>);

// SAFETY: every access to the table holds ERTS_NIF_CALL_TAB_LOCK.
unsafe impl Sync for NifCallTab {}

static ERTS_NIF_CALL_TAB: InitOnceStatic<NifCallTab> = InitOnceStatic::new();

/// Initializes the call table and its long-lived lock.
// Port of erts/emulator/beam/erl_nif.c (nif_call_table_init), OTP-29.1.1.
pub(super) fn nif_call_table_init() {
    let table = NifCallTab(UnsafeCell::new(HashMap::with_capacity(100)));
    arinsal_nif::erts_nif_call_tab_lock_init();
    ERTS_NIF_CALL_TAB.init(table);
}

fn erts_nif_call_tab_lock() -> Pin<&'static ErtsRwMtx> {
    arinsal_nif::erts_nif_call_tab_lock()
}

fn erts_nif_call_tab() -> *mut HashMap<usize, usize> {
    ERTS_NIF_CALL_TAB.get().0.get()
}

/// `erts_nif_call_tab` under the read lock of `erts_nif_call_tab_lock`.
pub(super) struct NifCallTabRead {
    _held: EthrRwMutexReadGuard<'static>,
}

/// `erts_nif_call_tab` under the write lock of `erts_nif_call_tab_lock`.
pub(super) struct NifCallTabWrite {
    _held: EthrRwMutexWriteGuard<'static>,
}

pub(super) fn nif_call_tab_rlock() -> NifCallTabRead {
    NifCallTabRead {
        _held: erts_nif_call_tab_lock().read(),
    }
}

pub(super) fn nif_call_tab_rwlock() -> NifCallTabWrite {
    NifCallTabWrite {
        _held: erts_nif_call_tab_lock().write(),
    }
}

impl Deref for NifCallTabRead {
    type Target = HashMap<usize, usize>;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the read lock excludes writers for the guard's lifetime.
        unsafe { &*erts_nif_call_tab() }
    }
}

impl Deref for NifCallTabWrite {
    type Target = HashMap<usize, usize>;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the write lock excludes every other reader and writer.
        unsafe { &*erts_nif_call_tab() }
    }
}

impl DerefMut for NifCallTabWrite {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the write lock and the exclusive guard borrow make this the only reference.
        unsafe { &mut *erts_nif_call_tab() }
    }
}

/// `load_mtx` and the `finish` field it protects (`struct erl_module_nif`).
// Port of erts/emulator/beam/erl_nif.c:93-124 (erl_module_nif: load_mtx, finish), OTP-29.1.1.
pub(super) struct NifLoadFinish {
    load_mtx: ErtsMtx,
    finish: UnsafeCell<Option<super::ErtsNifFinish>>,
}

// SAFETY: every access to `finish` holds `load_mtx`.
unsafe impl Sync for NifLoadFinish {}

/// `lib->finish` under `lib->load_mtx`.
pub(super) struct NifLoadFinishLocked<'a> {
    _held: EthrMutexGuard<'a>,
    finish: *mut Option<super::ErtsNifFinish>,
}

impl NifLoadFinish {
    pub(super) const fn new() -> Self {
        Self {
            load_mtx: ErtsMtx::new(),
            finish: UnsafeCell::new(None),
        }
    }
}

/// `erts_mtx_lock(&lib->load_mtx)`.
pub(super) fn lock_load_finish(lib: &ModuleNif) -> NifLoadFinishLocked<'_> {
    // SAFETY: load_nif creates every library in an Arc allocation, which never moves it.
    let load_mtx = unsafe { Pin::new_unchecked(&lib.finish.load_mtx) };
    NifLoadFinishLocked {
        _held: load_mtx.lock(),
        finish: lib.finish.finish.get(),
    }
}

impl Deref for NifLoadFinishLocked<'_> {
    type Target = Option<super::ErtsNifFinish>;

    fn deref(&self) -> &Self::Target {
        // SAFETY: `_held` excludes every other access to `finish`.
        unsafe { &*self.finish }
    }
}

impl DerefMut for NifLoadFinishLocked<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `_held` and the exclusive guard borrow make this the only reference.
        unsafe { &mut *self.finish }
    }
}

/// `struct tainted_module_t`: one tainting NIF or driver module.
// Port of erts/emulator/beam/erl_nif.c:4463-4467 (struct tainted_module_t), OTP-29.1.1.
#[repr(C)]
struct TaintedModule {
    next: *mut TaintedModule,
    module_atom: Term,
}

/// `erts_atomic_t first_taint`: the newest entry of the never-freed taint list.
// Port of erts/emulator/beam/erl_nif.c:4469 (first_taint), OTP-29.1.1.
static FIRST_TAINT: AtomicPtr<TaintedModule> = AtomicPtr::new(std::ptr::null_mut());

/// `erts_add_taint(mod_atom)`. Writers are serialized by the caller (the driver list write
/// lock or code modification permission, as erts' `ERTS_LC_ASSERT`); readers walk without a
/// lock because entries are only prepended and never freed.
// Port of erts/emulator/beam/erl_nif.c:4471-4494 (erts_add_taint), OTP-29.1.1.
pub(crate) fn erts_add_taint(mod_atom: Term) {
    let first = FIRST_TAINT.load(Ordering::Relaxed);
    let mut known = false;
    for_each_from(first, |atom| known |= atom == mod_atom);
    if known {
        return;
    }
    let Ok(block) = arinsal_alloc::typed::erts_alloc_fnf(
        arinsal_alloc::typed::ErtsAlcType::TAINT,
        std::mem::size_of::<TaintedModule>(),
    ) else {
        return;
    };
    let t = block.cast::<TaintedModule>().as_ptr();
    // SAFETY: `block` is a fresh, suitably aligned allocation of one `TaintedModule`.
    unsafe {
        t.write(TaintedModule {
            next: first,
            module_atom: mod_atom,
        })
    };
    FIRST_TAINT.store(t, Ordering::Release);
}

/// Visit the taint list from the newest entry to the oldest.
// Port of erts/emulator/beam/erl_nif.c:4503-4507 (erts_nif_taints: read_acqb, walk), OTP-29.1.1.
pub(crate) fn for_each_taint(f: impl FnMut(Term)) {
    for_each_from(FIRST_TAINT.load(Ordering::Acquire), f);
}

fn for_each_from(first: *mut TaintedModule, mut f: impl FnMut(Term)) {
    let mut t = first;
    while !t.is_null() {
        // SAFETY: list entries are published with release order after initialization and
        // are never freed or changed.
        let entry = unsafe { &*t };
        f(entry.module_atom);
        t = entry.next;
    }
}

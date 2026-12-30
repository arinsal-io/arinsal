// Port of erts/emulator/beam/erl_nif.c, OTP-29.1.1.

use super::ModuleNif;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf};
use arinsal_nif::{ErlNifEnv, NifError};
use arinsal_term::Term;
use std::ops::Deref;
use std::ptr::{self, NonNull};

use std::sync::atomic::{AtomicPtr, Ordering};

/// An `erl_module_nif*` whose lifetime is managed by the instance, resources and finishers.
// Port of erts/emulator/beam/erl_nif.c:93-124 (struct erl_module_nif), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub(crate) struct ModuleNifPtr(NonNull<ModuleNif>);

// SAFETY: the module's fields are immutable or synchronized after publication. Transferring
// the address requires the caller to keep the corresponding erts reference live.
unsafe impl Send for ModuleNifPtr {}
// SAFETY: the native call site, tracer or finisher guards the lifetime of the shared allocation.
unsafe impl Sync for ModuleNifPtr {}

impl ModuleNifPtr {
    /// Recover the module pointer protected by the code instance or pending finisher.
    pub(crate) fn from_ptr(ptr: *mut ModuleNif) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    /// Recover the pointer in a live `call_nif` sequence or scheduled native function.
    pub(super) fn from_address(addr: usize) -> Self {
        Self::from_ptr(ptr::with_exposed_provenance_mut(addr)).expect("live NIF code")
    }

    /// The pointer stored in `erl_module_instance.nif` and native code.
    pub(crate) fn as_ptr(self) -> *mut ModuleNif {
        self.0.as_ptr()
    }

    // Port of erts/emulator/beam/erl_nif.c:2528-2535 (deref_nifmod), OTP-29.1.1.
    pub(super) fn deref_nifmod(self) {
        // SAFETY: the instance or finisher transfers its explicit module reference.
        unsafe { arinsal_nif::ErtsModuleNif::deref_nifmod(self.as_ptr().cast()) }
    }

    // Port of erts/emulator/beam/erl_nif.c:3362-3368,5369-5370, OTP-29.1.1.
    pub(super) fn deref_dynlib(self) {
        // SAFETY: the instance or native function transfers its native-code reference.
        unsafe { arinsal_nif::ErtsModuleNif::deref_dynlib(self.as_ptr().cast()) }
    }

    // Port of erts/emulator/beam/erl_nif.c:5019-5031 (erts_load_nif error), OTP-29.1.1.
    pub(super) fn abort_load(self) {
        // SAFETY: the loader has disposed of the failed load's resources and finish record.
        unsafe { arinsal_nif::ErtsModuleNif::abort_load(self.as_ptr().cast()) }
    }
}

impl Deref for ModuleNifPtr {
    type Target = ModuleNif;

    fn deref(&self) -> &ModuleNif {
        // SAFETY: a live code instance, scheduled function or later operation keeps the
        // module allocated for the duration of this borrow.
        unsafe { self.0.as_ref() }
    }
}

// Port of erts/emulator/beam/erl_nif.c:4565-4577 (create_lib), OTP-29.1.1.
pub(super) fn create_lib(lib: ModuleNif) -> ModuleNifPtr {
    let bytes = size_of::<ModuleNif>();
    let block = erts_alloc_fnf(ErtsAlcType::NIF, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::NIF, bytes))
        .cast::<ModuleNif>();
    // SAFETY: the fresh allocation has the size and alignment of ModuleNif.
    unsafe { block.as_ptr().write(lib) };
    ModuleNifPtr(block)
}

pub(super) fn install_on_halt_callback(lib: &ModuleNif) {
    // SAFETY: successful publication keeps the NIF allocation and its dynamic library
    // alive until the last dynlib reference uninstalls the callback.
    unsafe { lib.library.install_on_halt_callback() };
}

/// Cache heap cursors for a callback on a MAIN-locked process.
// Port of erts/emulator/beam/erl_nif.c:249-282 (erts_pre_nif), OTP-29.1.1.
pub(super) fn erts_pre_nif(
    c_p: *mut crate::Process,
    lib: &ModuleNif,
    tracee: *const crate::Process,
) -> arinsal_nif::ErlNifEnv {
    // SAFETY: the live, MAIN-locked Process and the library have their ABI fields at offset zero
    // and both remain live for the callback.
    unsafe { ErlNifEnv::from_process(c_p.cast(), ptr::from_ref(lib).cast(), tracee.cast()) }
}

/// Invoke the initializer-validated native callback with the same environment pointer
/// as `esdp->current_nif`.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp (beam_jit_call_nif), OTP-29.1.1.
pub(super) fn call_nif(
    lib: &arinsal_nif::ErtsModuleNif,
    env: *mut ErlNifEnv,
    fptr: arinsal_nif::NifFn,
    args: (*const Term, usize),
) -> Term {
    // SAFETY: the NIF instance holds the library live, and the invocation owns env and argv.
    unsafe { lib.call(env, fptr, args) }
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
    lib: &ModuleNif,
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
pub(super) fn prepare_opened_rt(lib: &ModuleNif) {
    // SAFETY: the type's reference retains the ModuleNif and its library fields in this allocation.
    unsafe { lib.library.prepare_opened_rt() };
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

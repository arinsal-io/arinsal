// Port of erts/emulator/beam/erl_nif.c, OTP-29.1.1.

use super::{FUNC_INFO_BYTES, ModuleNif, NIF_STUB_CODE_BYTES};
use arinsal_alloc::ethread::{
    ErtsRwMtx, EthrMutexGuard, EthrRwMutexReadGuard, EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_nif::{ErlNifEnv, NifError};
use arinsal_term::{Hash, HashBucket, HashEntry, HashFunctions, HashValue, Term};
use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr::{self, NonNull};

use arinsal_thr_progress::InitOnceStatic;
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

/// `erts_nif_call_tab`: the stub of every function of a library being loaded, keyed by its
/// `code_info_ptr`. `erts_call_nif_early` reads it until the `call_nif` code is in place.
// Port of erts/emulator/beam/erl_nif.c:4654-4700 (erts_nif_call_tab, erts_nif_call_tab_lock,
// nif_call_hash, nif_call_cmp), OTP-29.1.1.
struct NifCallTab(UnsafeCell<Hash<NifCallHashFunctions>>);

/// One pending `call_nif` sequence, with its intrusive hash bucket.
// Port of erts/emulator/beam/erl_nif.c:4628-4641 (ErtsNifBeamStub), OTP-29.1.1.
#[repr(C)]
pub(super) struct ErtsNifBeamStub {
    bucket: HashBucket,
    pub(super) code_info_ptr: usize,
    /// The copied `ErtsCodeInfo` followed by the `call_nif` code.
    pub(super) info: [u8; FUNC_INFO_BYTES + NIF_STUB_CODE_BYTES],
}

impl HashEntry for ErtsNifBeamStub {}

/// The hash table borrows stubs directly from the load finisher.
// Port of erts/emulator/beam/erl_nif.c:4659-4676 (nif_call_hash, nif_call_cmp,
// nif_call_alloc, nif_call_free), OTP-29.1.1.
struct NifCallHashFunctions;

impl HashFunctions for NifCallHashFunctions {
    type Entry = ErtsNifBeamStub;
    type Template<'a> = (usize, *mut ErtsNifBeamStub);

    fn hash(&self, (ci, _): &Self::Template<'_>) -> HashValue {
        (ci / size_of::<usize>()) as HashValue
    }

    fn cmp(&self, (ci, _): &Self::Template<'_>, obj: &ErtsNifBeamStub) -> bool {
        *ci == obj.code_info_ptr
    }

    fn alloc(&self, (_, stub): &Self::Template<'_>) -> *mut ErtsNifBeamStub {
        *stub
    }

    fn free(&self, _obj: *mut Self::Entry) {}
}

// SAFETY: every access to the table holds ERTS_NIF_CALL_TAB_LOCK.
unsafe impl Sync for NifCallTab {}

static ERTS_NIF_CALL_TAB: InitOnceStatic<NifCallTab> = InitOnceStatic::new();

/// Initializes the call table and its long-lived lock.
// Port of erts/emulator/beam/erl_nif.c (nif_call_table_init), OTP-29.1.1.
pub(super) fn nif_call_table_init() {
    arinsal_nif::erts_nif_call_tab_lock_init();
    let table = NifCallTab(UnsafeCell::new(Hash::init(
        ErtsAlcType::NIF,
        "nif_call_tab",
        100,
        NifCallHashFunctions,
    )));
    ERTS_NIF_CALL_TAB.init(table);
}

fn erts_nif_call_tab_lock() -> Pin<&'static ErtsRwMtx> {
    arinsal_nif::erts_nif_call_tab_lock()
}

fn erts_nif_call_tab() -> *mut Hash<NifCallHashFunctions> {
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

impl NifCallTabRead {
    /// Find a pending sequence by its original code-info address.
    // Port of erts/emulator/beam/erl_nif.c:5109-5122 (erts_call_nif_early), OTP-29.1.1.
    pub(super) fn call_nif_code(&self, ci: usize) -> usize {
        // SAFETY: the read lock excludes writers for the guard's lifetime.
        let tab = unsafe { &*erts_nif_call_tab() };
        let stub = tab
            .get(&(ci, ptr::null_mut()))
            .expect("call_nif_early breakpoint has a hashed stub");
        stub.info.as_ptr().wrapping_add(FUNC_INFO_BYTES) as usize
    }
}

impl NifCallTabWrite {
    fn table(&mut self) -> &mut Hash<NifCallHashFunctions> {
        // SAFETY: the write lock and the exclusive guard borrow make this the only reference.
        unsafe { &mut *erts_nif_call_tab() }
    }
}

/// `ErtsNifFinish`: a header and the trailing array of stubs in one NIF allocation.
// Port of erts/emulator/beam/erl_nif.c:4643-4649 (ErtsNifFinish, sizeof_ErtsNifFinish),
// OTP-29.1.1.
#[repr(C)]
struct NifFinish {
    nstubs_hashed: i32,
    beam_stubv: [ErtsNifBeamStub; 0],
}

pub(super) struct ErtsNifFinish(NonNull<NifFinish>);

// SAFETY: load_mtx serializes access to the published finish pointer. The call table lock
// protects the bucket links, and a code barrier protects code readers from reclamation.
unsafe impl Send for ErtsNifFinish {}

impl ErtsNifFinish {
    // Port of erts/emulator/beam/erl_nif.c:4840-4842 (erts_load_nif), OTP-29.1.1.
    pub(super) fn alloc(nstubs: usize) -> Self {
        let bytes = Self::size(nstubs);
        let block = erts_alloc_fnf(ErtsAlcType::NIF, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::NIF, bytes))
            .cast::<NifFinish>();
        // SAFETY: the NIF allocation is aligned and includes the header and trailing array.
        unsafe {
            block.as_ptr().write(NifFinish {
                nstubs_hashed: 0,
                beam_stubv: [],
            });
        }
        Self(block)
    }

    // Port of erts/emulator/beam/erl_nif.c:4648-4649 (sizeof_ErtsNifFinish), OTP-29.1.1.
    pub(super) fn size(nstubs: usize) -> usize {
        size_of::<NifFinish>() + nstubs * size_of::<ErtsNifBeamStub>()
    }

    fn stubv(&self) -> *mut ErtsNifBeamStub {
        self.0.as_ptr().wrapping_add(1).cast()
    }

    pub(super) fn stubs(&self) -> &[ErtsNifBeamStub] {
        // SAFETY: each counted stub was initialized before insertion. The allocation lives
        // with self; the call table can change the atomic bucket fields independently.
        unsafe { std::slice::from_raw_parts(self.stubv(), self.0.as_ref().nstubs_hashed as usize) }
    }

    // Port of erts/emulator/beam/erl_nif.c:4893-4910 (erts_load_nif), OTP-29.1.1.
    pub(super) fn put(
        &mut self,
        tab: &mut NifCallTabWrite,
        ci: usize,
    ) -> Option<&mut [u8; FUNC_INFO_BYTES + NIF_STUB_CODE_BYTES]> {
        let index = self.stubs().len();
        let stub = self.stubv().wrapping_add(index);
        // SAFETY: the caller allocated a slot for each entry and invokes put once per entry,
        // stopping at the first failure. The write lock excludes table readers during emission.
        unsafe {
            stub.write(ErtsNifBeamStub {
                bucket: HashBucket::new(),
                code_info_ptr: ci,
                info: [0; FUNC_INFO_BYTES + NIF_STUB_CODE_BYTES],
            });
            if tab.table().put(&(ci, stub)) != stub {
                return None;
            }
            (*self.0.as_ptr()).nstubs_hashed += 1;
            Some(&mut (*stub).info)
        }
    }

    // Port of erts/emulator/beam/erl_nif.c:5284-5308 (release_beam_stubs, erase_hashed_stubs),
    // OTP-29.1.1.
    pub(super) fn release(self) {
        let mut tab = nif_call_tab_rwlock();
        for stub in self.stubs() {
            tab.table().erase(ptr::from_ref(stub).cast_mut());
        }
        drop(tab);
        erts_free(ErtsAlcType::NIF, self.0.cast());
    }
}

/// `load_mtx` and the `finish` field it protects (`struct erl_module_nif`).
// Port of erts/emulator/beam/erl_nif.c:93-124 (erl_module_nif: load_mtx, finish), OTP-29.1.1.
pub(super) struct NifLoadFinish {
    finish: UnsafeCell<Option<ErtsNifFinish>>,
}

// SAFETY: the loader initializes `finish` under code modification permission. Once the first
// finisher is queued, `load_mtx` protects all accesses.
unsafe impl Sync for NifLoadFinish {}

/// `lib->finish` under `lib->load_mtx`.
pub(super) struct NifLoadFinishLocked<'a> {
    _held: EthrMutexGuard<'a>,
    finish: *mut Option<ErtsNifFinish>,
}

impl NifLoadFinish {
    pub(super) const fn new() -> Self {
        Self {
            finish: UnsafeCell::new(None),
        }
    }
}

/// Access `lib->finish` before scheduling its first later operation.
// Port of erts/emulator/beam/erl_nif.c:4840-4942,4992-5031 (erts_load_nif), OTP-29.1.1.
pub(super) fn with_initial_finish<T>(
    lib: &ModuleNif,
    f: impl FnOnce(&mut Option<ErtsNifFinish>) -> T,
) -> T {
    // SAFETY: the loader holds code modification permission and has not queued the first
    // finisher. Only that loader can use the finish pointer during this phase.
    f(unsafe { &mut *lib.finish.finish.get() })
}

/// `erts_mtx_lock(&lib->load_mtx)`.
pub(super) fn lock_load_finish(lib: &ModuleNif) -> NifLoadFinishLocked<'_> {
    // SAFETY: create_lib establishes the library's permanent address in its NIF allocation.
    let held = unsafe { lib.library.lock_load() };
    NifLoadFinishLocked {
        _held: held,
        finish: lib.finish.finish.get(),
    }
}

impl Deref for NifLoadFinishLocked<'_> {
    type Target = Option<ErtsNifFinish>;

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

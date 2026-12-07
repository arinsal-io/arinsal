//! C resource headers and magic reference ownership.
use crate::Library;
use crate::raw::{cstr, deref, deref_mut};
use crate::{
    DownFn, DtorFn, DyncallFn, ErlNifEnv, ErlNifResourceTypeInit, ErtsModuleNif, NifMessageEnv,
    StopFn, put, terms,
};
use arinsal_alloc::ethread::{ErtsRwMtx, EthrRwMutexLived, EthrRwMutexOptions};
use arinsal_term::{MagicBin, Term, TermBuilder, ZeroCountMagicBin};
use std::ffi::{c_char, c_int, c_void};
use std::hint::black_box;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The `dynlib_refc` of the owning library. A type with callbacks holds one reference, so the
/// library is not closed (`unload` does not run) while a resource of such a type is alive.
pub trait LibraryRefs: Send + Sync {
    /// `erts_refc_inc(&lib->dynlib_refc)`.
    fn dynlib_inc(&self);
    /// `erts_refc_dectest(&lib->dynlib_refc)`; the last reference closes the library.
    fn dynlib_dec(&self);
}
/// What `type->owner` stands for beyond its address: `lib->refc` and `lib->dynlib_refc`
/// (`steal_resource_type`), and the mapped code of a dynamic library.
pub(crate) struct TypeOwner {
    /// `lib->refc`: keeps the library struct alive while it owns the type.
    pub(crate) refs: Arc<dyn LibraryRefs>,
    /// Keep a dynamic callback's code mapped while the type has an owner.
    _library: Option<Arc<Library>>,
}
/// `ErlNifResourceTypeInit` as the plain words of `type->fn` and `type->fn_real`: the callbacks
/// are read directly, as erts does, and rewritten only by the load that owns code modification
/// permission.
// Port of erts/emulator/beam/erl_nif.c (struct enif_resource_type_t: fn, fn_real), OTP-29.1.1.
#[derive(Default)]
struct TypeCallbacks {
    dtor: AtomicUsize,
    stop: AtomicUsize,
    down: AtomicUsize,
    dyncall: AtomicUsize,
}
impl TypeCallbacks {
    fn set(&self, init: &ErlNifResourceTypeInit) {
        self.dtor
            .store(init.dtor.map_or(0, |f| f as usize), Ordering::Relaxed);
        self.stop
            .store(init.stop.map_or(0, |f| f as usize), Ordering::Relaxed);
        self.down
            .store(init.down.map_or(0, |f| f as usize), Ordering::Relaxed);
        self.dyncall
            .store(init.dyncall.map_or(0, |f| f as usize), Ordering::Relaxed);
    }
    fn set_takeover_wrappers(&self) {
        self.dtor.store(
            resource_dtor_during_takeover as *const () as usize,
            Ordering::Relaxed,
        );
        self.stop.store(
            resource_stop_during_takeover as *const () as usize,
            Ordering::Relaxed,
        );
        self.down.store(
            resource_down_during_takeover as *const () as usize,
            Ordering::Relaxed,
        );
        self.dyncall.store(
            resource_dyncall_during_takeover as *const () as usize,
            Ordering::Relaxed,
        );
    }
    fn dtor(&self) -> Option<DtorFn> {
        crate::raw::callback_from_word(self.dtor.load(Ordering::Relaxed))
    }
    fn stop(&self) -> Option<StopFn> {
        crate::raw::callback_from_word(self.stop.load(Ordering::Relaxed))
    }
    fn down(&self) -> Option<DownFn> {
        crate::raw::callback_from_word(self.down.load(Ordering::Relaxed))
    }
    fn dyncall(&self) -> Option<DyncallFn> {
        crate::raw::callback_from_word(self.dyncall.load(Ordering::Relaxed))
    }
}
/// Port of `struct enif_resource_type_t` (erts/emulator/beam/erl_nif.c), OTP-29.1.1. The
/// `Arc` count plays `refc`: the type list (while the owner is loaded) and every live
/// resource hold one reference; the last one released frees the type. An `ErlNifResourceType*`
/// is the address of this struct.
struct ResourceType {
    /// `fn`: what resources call; the takeover wrappers while an upgrade commits.
    fn_: TypeCallbacks,
    /// `fn_real`: the callbacks of the library that owns the type.
    fn_real: TypeCallbacks,
    /// `owner`: the `erl_module_nif` of the library; null once the type is stolen.
    owner: AtomicPtr<ErtsModuleNif>,
    /// The counts `type->owner` stands for (`lib->refc`, `lib->dynlib_refc`), released by
    /// `steal_resource_type`.
    owner_refs: crate::raw::OwnerRefs,
}
impl Drop for ResourceType {
    // Port of erts/emulator/beam/erl_nif.c:3022-3029 (nif_resource_dtor), 5359-5363.
    fn drop(&mut self) {
        steal_resource_type(self);
    }
}
/// `erts_refc_inc(&type->refc, 2)` on the `ErlNifResourceType*` a NIF passes, as
/// `enif_alloc_resource` does: the pointer is the type, there is no table to look it up in.
fn type_ref(address: *mut c_void) -> Arc<ResourceType> {
    crate::raw::type_ref(address.cast())
}
/// Port of erts/emulator/beam/erl_nif.c:2683 (struct opened_resource_type), OTP-29.1.1: a
/// create or take-over made by a load callback, applied only if the load succeeds.
pub(crate) struct OpenedType {
    op: c_int,
    ty: Arc<ResourceType>,
    key: String,
    callbacks: ErlNifResourceTypeInit,
    library: Option<Arc<Library>>,
}
fn type_address(ty: &Arc<ResourceType>) -> *mut c_void {
    Arc::as_ptr(ty).cast_mut().cast()
}
fn have_callbacks(init: &ErlNifResourceTypeInit) -> bool {
    init.dtor.is_some()
}
extern "C" fn resource_dtor_nop(_: *mut ErlNifEnv, _: *mut c_void) {}
impl ResourceType {
    /// `type->owner` as `pre_nif_noproc` takes it.
    // Port of erts/emulator/beam/erl_nif.c (pre_nif_noproc), OTP-29.1.1.
    fn env(&self) -> NifMessageEnv {
        NifMessageEnv::with_module(self.owner.load(Ordering::Relaxed), ptr::null())
    }
}
/// `erts_nif_call_tab_lock`: the callbacks of a type being taken over run under its read lock,
/// and the load commits `fn_real` under its write lock.
// Port of erts/emulator/beam/erl_nif.c (erts_nif_call_tab_lock, nif_call_table_init), OTP-29.1.1.
pub fn erts_nif_call_tab_lock() -> std::pin::Pin<&'static ErtsRwMtx> {
    static LOCK: OnceLock<ErtsRwMtx> = OnceLock::new();
    std::pin::Pin::static_ref(LOCK.get_or_init(|| {
        ErtsRwMtx::with_options(EthrRwMutexOptions {
            lived: EthrRwMutexLived::Long,
            ..Default::default()
        })
    }))
}
/// The type of the resource whose user data is `obj` (`DATA_TO_RESOURCE(obj)->type`).
fn type_of_data(obj: *mut c_void) -> *const ResourceType {
    crate::raw::with_resource(obj, |bin| {
        Arc::as_ptr(
            &bin.downcast_ref::<Resource>()
                .expect("a resource binary")
                .kind,
        )
    })
    .expect("a resource binary")
}
// Port of erts/emulator/beam/erl_nif.c (resource_dtor_during_takeover), OTP-29.1.1.
extern "C" fn resource_dtor_during_takeover(env: *mut ErlNifEnv, obj: *mut c_void) {
    let rt = crate::raw::deref(type_of_data(obj));
    let _tab = erts_nif_call_tab_lock().read();
    if let Some(dtor) = rt.fn_real.dtor() {
        crate::raw::call_dtor(dtor, env, obj);
    }
}
// Port of erts/emulator/beam/erl_nif.c (resource_stop_during_takeover), OTP-29.1.1.
extern "C" fn resource_stop_during_takeover(
    env: *mut ErlNifEnv,
    obj: *mut c_void,
    event: c_int,
    is_direct_call: c_int,
) {
    let rt = crate::raw::deref(type_of_data(obj));
    let _tab = erts_nif_call_tab_lock().read();
    if let Some(stop) = rt.fn_real.stop() {
        crate::raw::call_stop(stop, env, obj, event, is_direct_call);
    }
}
// Port of erts/emulator/beam/erl_nif.c (resource_down_during_takeover), OTP-29.1.1.
extern "C" fn resource_down_during_takeover(
    env: *mut ErlNifEnv,
    obj: *mut c_void,
    pid: *mut c_void,
    mon: *mut c_void,
) {
    let rt = crate::raw::deref(type_of_data(obj));
    let _tab = erts_nif_call_tab_lock().read();
    if let Some(down) = rt.fn_real.down() {
        crate::raw::call_down(down, env, obj, pid, mon);
    }
}
// Port of erts/emulator/beam/erl_nif.c (resource_dyncall_during_takeover), OTP-29.1.1.
extern "C" fn resource_dyncall_during_takeover(
    env: *mut ErlNifEnv,
    obj: *mut c_void,
    call_data: *mut c_void,
) {
    let rt = crate::raw::deref(type_of_data(obj));
    let _tab = erts_nif_call_tab_lock().read();
    if let Some(dyncall) = rt.fn_real.dyncall() {
        crate::raw::call_dyncall(dyncall, env, obj, call_data);
    }
}
/// Port of erts/emulator/beam/erl_nif.c:2620 (steal_resource_type): the type leaves its owner.
fn steal_resource_type(ty: &ResourceType) {
    ty.owner.store(ptr::null_mut(), Ordering::Relaxed);
    let owner = ty.owner_refs.replace(None);
    if let Some(owner) = owner
        && ty.fn_real.dtor().is_some()
    {
        owner.refs.dynlib_dec();
    }
}
/// Port of erts/emulator/beam/erl_nif.c:2879 (rollback_opened_resource_types).
pub(crate) fn rollback_opened(opened: Vec<OpenedType>) {
    // A created type was never published: dropping the entry frees it.
    drop(opened);
}
/// Port of erts/emulator/beam/erl_nif.c:2807 (prepare_opened_rt), OTP-29.1.1: link created
/// types, steal taken-over ones and route their callbacks through the lock wrappers.
pub(crate) fn prepare_opened_rt(
    opened: &[OpenedType],
    owner: &ErtsModuleNif,
    refs: &Arc<dyn LibraryRefs>,
) {
    for entry in opened.iter().rev() {
        let ty = &entry.ty;
        if entry.op == 1 {
            ty.fn_.set(&entry.callbacks);
            ty.fn_real.set(&entry.callbacks);
            // Port of erts/emulator/beam/erl_nif.c:2814-2820: CREATE inserts at the head of
            // `resource_type_list`. Two types may share a name (`zstd_nif.c` registers both
            // dict types as "ZstdCompressDict"); a map keyed by name would drop one.
            types()
                .lock()
                .unwrap()
                .insert(0, (entry.key.clone(), Arc::clone(ty)));
        } else {
            steal_resource_type(ty);
            // Prepare for atomic change of callbacks with lock-wrappers.
            ty.fn_.set_takeover_wrappers();
        }
        ty.owner
            .store(ptr::from_ref(owner).cast_mut(), Ordering::Relaxed);
        ty.owner_refs.replace(Some(TypeOwner {
            refs: Arc::clone(refs),
            _library: entry.library.clone(),
        }));
        if have_callbacks(&entry.callbacks) {
            refs.dynlib_inc();
        }
    }
}
/// Port of erts/emulator/beam/erl_nif.c:2848 (commit_opened_rt), OTP-29.1.1: the atomic change
/// from old to new callbacks, under the write lock of `erts_nif_call_tab_lock`.
pub(crate) fn commit_opened_rt(opened: &[OpenedType]) {
    for entry in opened {
        if entry.op == 2 {
            entry.ty.fn_real.set(&entry.callbacks);
        }
    }
}
/// Port of erts/emulator/beam/erl_nif.c:2865 (cleanup_opened_rt), OTP-29.1.1: let callbacks be
/// called directly without locking.
pub(crate) fn cleanup_opened_rt(opened: Vec<OpenedType>) {
    for entry in opened {
        if entry.op == 2 {
            entry.ty.fn_.set(&entry.callbacks);
        }
    }
}
/// Port of erts/emulator/beam/erl_nif.c:5345-5366 (erts_unload_nif): the purged library's
/// types leave the type list; those without resources are freed.
pub(crate) fn unload_types(owner: &ErtsModuleNif) {
    let removed: Vec<Arc<ResourceType>> = {
        let mut table = types().lock().unwrap();
        let mut i = 0;
        let mut removed = Vec::new();
        while i < table.len() {
            let owned = ptr::eq(table[i].1.owner.load(Ordering::Relaxed), owner);
            if owned {
                removed.push(table.remove(i).1);
            } else {
                i += 1;
            }
        }
        removed
    };
    // The list reference goes away; a type without resources is freed here.
    drop(removed);
}

/// Alignment of a resource's user data (`ErtsResource.data`): the allocator payload alignment, as
/// erts places it at a fixed offset in the unaligned magic data.
pub(crate) const DATA_ALIGN: usize = 8;

/// `ErtsResource`: the head of a resource's magic binary data. The user data follows it in the
/// same block (the trailing bytes of the magic binary), so `obj` pointers handed to C map back
/// to the binary by address (`DATA_TO_RESOURCE`, `ERTS_MAGIC_BIN_FROM_UNALIGNED_DATA`).
// Port of erts/emulator/beam/global.h (ErtsResource, ErtsResourceMonitors), OTP-29.1.1.
#[repr(C)]
pub(crate) struct Resource {
    /// `type`: the resource holds one reference to its type (`erts_refc_inc(&type->refc)`).
    kind: Arc<ResourceType>,
    /// `monitors`: present when the type has a `down` callback.
    pub(crate) monitors: std::cell::UnsafeCell<*mut crate::res_monitor::ResourceMonitors>,
}

// Port of erts/emulator/beam/erl_nif.c (nif_resource_dtor_prologue), OTP-29.1.1.
#[inline(never)]
pub(crate) fn nif_resource_dtor_prologue(bin: ZeroCountMagicBin) -> bool {
    let scheduler_id = arinsal_erts_process::erts_get_scheduler_id().max(1);
    crate::raw::schedule_run_resource_dtor(scheduler_id, bin);
    false
}

// Port of erts/emulator/beam/erl_nif.c (run_resource_dtor), OTP-29.1.1.
pub(crate) fn run_resource_dtor(bin: ZeroCountMagicBin) {
    let detached = bin
        .header()
        .downcast_ref::<Resource>()
        .and_then(crate::raw::resource_monitors)
        .map(crate::res_monitor::ResourceMonitors::detach_for_destruction);
    if let Some((mut origins, remaining)) = detached {
        // A target can queue the next destructor pass as soon as its signal is sent.
        for origin in origins.drain() {
            crate::raw::send_resource_demonitor(origin);
        }
        if remaining != 0 {
            return;
        }
        let resource = bin
            .header()
            .downcast_ref::<Resource>()
            .expect("a resource binary");
        crate::raw::destroy_resource_monitors(resource);
    }
    let resource = bin
        .header()
        .downcast_ref::<Resource>()
        .expect("a resource binary");
    let kind = &resource.kind;
    if let Some(dtor) = kind.fn_.dtor() {
        let mut message = kind.env();
        crate::raw::call_resource_destructor(
            dtor,
            message.env(),
            resource_data(bin.header()).cast(),
        );
    }
    crate::raw::free_resource_binary(bin);
}

/// `resource->data` of a resource binary.
fn resource_data(bin: &arinsal_term::MagicRef) -> *mut u8 {
    bin.trailing_ptr::<Resource>(DATA_ALIGN)
        .expect("a resource binary")
}

/// `enif_get_resource` for a magic binary already retained by its caller.
pub fn resource_data_for_type(bin: &MagicBin, kind: *mut c_void) -> Option<*mut c_void> {
    let resource = bin.downcast_ref::<Resource>()?;
    (type_address(&resource.kind) == kind).then(|| resource_data(bin).cast())
}

/// `mb->orig_size` for a resource of `size` user bytes, with the monitors block that a type
/// with a `down` callback adds after the user data.
///
/// Port of erts/emulator/beam/erl_nif.c (`enif_alloc_resource`) and erl_binary.h
/// (`ERTS_MAGIC_BIN_UNALIGNED_ORIG_SIZE`), OTP-29.1.1.
pub const fn resource_magic_orig_size(size: usize, has_down: bool) -> usize {
    // offsetof(ErtsMagicBinary, u.unaligned.data) - offsetof(Binary, orig_bytes).
    const MAGIC_DATA_OFFSET: usize = 24;
    // offsetof(ErtsResource, data): the `type` and `monitors` pointers.
    const RESOURCE_DATA_OFFSET: usize = 16;
    // sizeof(ErtsResourceMonitors): erts_mtx_t (`ethr_mutex` = `pthread_mutex_t` on Unix
    // release builds), then `root`, `refc` and `user_data_sz` (global.h).
    // ERTS_ALLOC_ALIGN_BYTES
    const ALLOC_ALIGN: usize = 8;
    let base = MAGIC_DATA_OFFSET + RESOURCE_DATA_OFFSET;
    if has_down {
        base + size.next_multiple_of(ALLOC_ALIGN) + MONITORS_SIZE
    } else {
        base + size
    }
}

pub(crate) const MONITORS_SIZE: usize = size_of::<libc::pthread_mutex_t>() + 3 * size_of::<usize>();

/// The resource binary a reference term names, as `enif_get_resource` reads it.
fn from_reference(reference: Term) -> Option<MagicBin> {
    reference
        .magic_owner()
        .filter(|bin| bin.downcast_ref::<Resource>().is_some())
}
/// Deliver a monitored process exit to a live resource's down callback.
pub fn resource_down(reference: Term, pid: Term, monitor: &[u8; 32]) -> bool {
    let Some(bin) = from_reference(reference) else {
        return false;
    };
    call_down(&bin, pid, monitor)
}
/// Deliver a reactor stop event to a live resource's stop callback.
pub fn resource_stop(reference: Term, event: i32, direct: bool) -> bool {
    let Some(bin) = from_reference(reference) else {
        return false;
    };
    erts_resource_stop(&bin, event, direct)
}
/// The resource at `data` as a magic reference term on `heap`.
/// Build the term for a live resource in the private heap used by `enif_select`.
// Port of erts/emulator/sys/common/erl_check_io.c (prepare_select_msg), OTP-29.1.1.
pub fn resource_term(data: *mut c_void, heap: &mut impl arinsal_term::HeapAlloc) -> Option<Term> {
    crate::raw::with_resource(data, |bin| TermBuilder::new(heap).magic_ref(bin.clone()))
}
/// `Module:Name` of the type of the resource at `data`.
pub fn resource_type_name(data: usize) -> String {
    crate::raw::with_resource(data as *mut c_void, |bin| {
        let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
        types()
            .lock()
            .unwrap()
            .iter()
            .find(|(_, candidate)| Arc::ptr_eq(candidate, &resource.kind))
            .map(|(name, _)| name.clone())
            .unwrap_or_default()
    })
    .unwrap_or_default()
}
/// Port of erts/emulator/beam/erl_nif.c:1318 (erts_resource_stop) for the resource at
/// `data`; `false` when its type has no stop callback.
pub fn resource_stop_data(data: usize, event: i32, direct: bool) -> bool {
    crate::raw::with_resource(data as *mut c_void, |bin| {
        erts_resource_stop(bin, event, direct)
    })
    .unwrap_or(false)
}
// Port of erts/emulator/beam/erl_nif.c (erts_resource_stop), OTP-29.1.1.
fn erts_resource_stop(bin: &MagicBin, event: i32, direct: bool) -> bool {
    let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
    let kind = &resource.kind;
    let Some(callback) = kind.fn_.stop() else {
        return false;
    };
    let mut message = kind.env();
    // SAFETY: the NIF callback sees a live environment and resource allocation.
    unsafe {
        callback(
            message.env(),
            resource_data(bin).cast(),
            event,
            i32::from(direct),
        )
    };
    true
}
/// `resource_type_list` (erl_nif.c): CREATE links every type, including two with the same
/// name. `find_resource_type` walks from the head and returns the first match.
type ResourceTypeList = Vec<(String, Arc<ResourceType>)>;
static TYPES: OnceLock<Mutex<ResourceTypeList>> = OnceLock::new();
fn types() -> &'static Mutex<ResourceTypeList> {
    TYPES.get_or_init(|| Mutex::new(Vec::new()))
}
fn name(p: *const c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        Some(
            // SAFETY: The resource allocation and callback remain live during this access.
            cstr(p).to_string_lossy().into_owned(),
        )
    }
}

#[inline(never)]
pub extern "C" fn enif_open_resource_type(
    e: *mut ErlNifEnv,
    module: *const c_char,
    kind: *const c_char,
    dtor: Option<DtorFn>,
    flags: c_int,
    tried: *mut c_int,
) -> *mut c_void {
    let Some(kind_name) = name(kind) else {
        return ptr::null_mut();
    };
    let _ = module;
    if e.is_null() {
        return ptr::null_mut();
    }
    // Port of erts/emulator/beam/erl_nif.c:2713 (open_resource_type: name_am = enif_make_atom).
    let _ = terms::enif_make_atom(e, kind);
    // SAFETY: the NIF load callback receives a live environment.
    let env = deref(e);
    let module = env.module_nif().map_or("", ErtsModuleNif::module_name);
    let key = format!("{module}:{kind_name}");
    let init = ErlNifResourceTypeInit {
        dtor,
        ..ErlNifResourceTypeInit::default()
    };
    open_type(e, kind, &key, &init, flags, tried)
}
#[inline(never)]
pub extern "C" fn enif_open_resource_type_x(
    e: *mut ErlNifEnv,
    kind: *const c_char,
    init: *const ErlNifResourceTypeInit,
    flags: c_int,
    tried: *mut c_int,
) -> *mut c_void {
    let (Some(kind_name), Some(init)) = (
        name(kind),
        // SAFETY: The resource allocation and callback remain live during this access.
        unsafe { init.as_ref() },
    ) else {
        return ptr::null_mut();
    };
    if e.is_null() {
        return ptr::null_mut();
    }
    // Port of erts/emulator/beam/erl_nif.c:2713 (open_resource_type: name_am = enif_make_atom).
    let _ = terms::enif_make_atom(e, kind);
    // SAFETY: the NIF load callback receives a live environment.
    let env = deref(e);
    let module = env.module_nif().map_or("", ErtsModuleNif::module_name);
    let init = ErlNifResourceTypeInit {
        dtor: init.dtor,
        stop: init.stop,
        down: init.down,
        members: 3,
        dyncall: None,
    };
    open_type(
        e,
        kind,
        &format!("{module}:{kind_name}"),
        &init,
        flags,
        tried,
    )
}
#[inline(never)]
pub extern "C" fn enif_init_resource_type(
    e: *mut ErlNifEnv,
    kind: *const c_char,
    init: *const ErlNifResourceTypeInit,
    flags: c_int,
    tried: *mut c_int,
) -> *mut c_void {
    let (Some(kind_name), Some(init)) = (
        name(kind),
        // SAFETY: the caller provides the initialized callback members.
        unsafe { init.as_ref() },
    ) else {
        return ptr::null_mut();
    };
    if e.is_null() || !(0..=4).contains(&init.members) {
        return ptr::null_mut();
    }
    // Port of erts/emulator/beam/erl_nif.c:2713 (open_resource_type: name_am = enif_make_atom).
    let _ = terms::enif_make_atom(e, kind);
    // SAFETY: the NIF load callback receives a live environment.
    let env = deref(e);
    let module = env.module_nif().map_or("", ErtsModuleNif::module_name);
    let callbacks = ErlNifResourceTypeInit {
        dtor: if init.members >= 1 { init.dtor } else { None },
        stop: if init.members >= 2 { init.stop } else { None },
        down: if init.members >= 3 { init.down } else { None },
        members: init.members,
        dyncall: if init.members >= 4 {
            init.dyncall
        } else {
            None
        },
    };
    open_type(
        e,
        kind,
        &format!("{module}:{kind_name}"),
        &callbacks,
        flags,
        tried,
    )
}
/// Port of erts/emulator/beam/erl_nif.c:2697 (open_resource_type), OTP-29.1.1: `tried`
/// always receives the operation that was attempted (`flags` when nothing matched).
fn open_type(
    e: *mut ErlNifEnv,
    name_str: *const c_char,
    key: &str,
    init: &ErlNifResourceTypeInit,
    flags: c_int,
    tried: *mut c_int,
) -> *mut c_void {
    // SAFETY: callers checked the load environment pointer.
    let loading = deref(e)
        .module_nif()
        .is_some_and(|lib| crate::raw::option_flags(lib) & crate::ERTS_MOD_NIF_FLG_LOADING != 0);
    // Port of erts/emulator/beam/erl_nif.c:2712-2713: `name_am = enif_make_atom(env, name_str)`
    // only while the NIF is loading.
    if loading {
        let _ = terms::enif_make_atom(e, name_str);
    }
    let env = deref_mut(e);
    let (op, address) = open_type_op(env, key, init, flags);
    if !tried.is_null() {
        put(tried, op)
    }
    address
}
fn open_type_op(
    env: &mut ErlNifEnv,
    key: &str,
    init: &ErlNifResourceTypeInit,
    flags: c_int,
) -> (c_int, *mut c_void) {
    let Some(owner) = env.module_nif() else {
        return (flags, ptr::null_mut());
    };
    if crate::raw::option_flags(owner) & crate::ERTS_MOD_NIF_FLG_LOADING == 0 {
        return (flags, ptr::null_mut());
    }
    let library = owner.library.lock().unwrap().clone();
    let found = types()
        .lock()
        .unwrap()
        .iter()
        .find(|(candidate, _)| candidate == key)
        .map(|(_, ty)| Arc::clone(ty));
    let (op, ty) = match found {
        None if flags & 1 != 0 => {
            let ty = Arc::new(ResourceType {
                fn_: TypeCallbacks::default(),
                fn_real: TypeCallbacks::default(),
                owner: AtomicPtr::new(ptr::null_mut()),
                owner_refs: crate::raw::OwnerRefs::default(),
            });
            (1, ty)
        }
        Some(ty) if flags & 2 != 0 => (2, ty),
        _ => return (flags, ptr::null_mut()),
    };
    let mut callbacks = *init;
    if callbacks.dtor.is_none()
        && (callbacks.down.is_some() || callbacks.stop.is_some() || callbacks.dyncall.is_some())
    {
        // Dummy dtor for fast rt_have_callbacks().
        callbacks.dtor = Some(resource_dtor_nop);
    }
    let address = type_address(&ty);
    owner.opened_rt_list.lock().unwrap().push(OpenedType {
        op,
        ty,
        key: key.to_owned(),
        callbacks,
        library,
    });
    (op, address)
}
/// Port of erts/emulator/beam/erl_nif.c (enif_alloc_resource), OTP-29.1.1: one magic binary
/// holds the `ErtsResource` head, the user data and the monitors; the caller owns the first
/// count until `enif_release_resource`.
#[inline(never)]
pub extern "C" fn enif_alloc_resource(kind: *mut c_void, size: usize) -> *mut c_void {
    let kind = type_ref(kind);
    let has_down = kind.fn_.down().is_some();
    let orig_size = resource_magic_orig_size(size, has_down);
    let trailing = orig_size - resource_magic_orig_size(0, false);
    let bin = MagicBin::with_trailing_and_refn(
        Resource {
            kind,
            monitors: std::cell::UnsafeCell::new(ptr::null_mut()),
        },
        trailing.max(1),
        DATA_ALIGN,
        orig_size,
        arinsal_erts_process::unique::next_ref_words(),
    );
    if has_down {
        crate::raw::init_resource_monitors(&bin, resource_data(&bin), size);
    }
    crate::raw::give_resource_count(bin)
}
/// Port of erts/emulator/beam/erl_nif.c (enif_keep_resource): `erts_refc_inc`.
#[inline(never)]
pub extern "C" fn enif_keep_resource(data: *mut c_void) {
    let _ = crate::raw::with_resource(data, |bin| crate::raw::give_resource_count(bin.clone()));
}
/// Port of erts/emulator/beam/erl_nif.c (enif_release_resource): `erts_bin_release`.
#[inline(never)]
pub extern "C" fn enif_release_resource(data: *mut c_void) {
    crate::raw::release_resource(data);
}
/// Port of erts/emulator/beam/erl_nif.c (enif_sizeof_resource).
#[inline(never)]
pub extern "C" fn enif_sizeof_resource(data: *mut c_void) -> usize {
    crate::raw::with_resource(data, |bin| {
        let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
        crate::raw::resource_monitor_data_size(resource)
            .unwrap_or_else(|| bin.orig_size() - resource_magic_orig_size(0, false))
    })
    .unwrap_or(0)
}
/// Port of erts/emulator/beam/erl_nif.c (enif_make_resource): `erts_mk_magic_ref`.
#[inline(never)]
pub extern "C" fn enif_make_resource(e: *mut ErlNifEnv, data: *mut c_void) -> Term {
    let Some(bin) = crate::raw::with_resource(data, MagicBin::clone) else {
        return terms::enif_make_badarg(e);
    };
    // SAFETY: the host passes a live environment to this callback.
    let env = deref_mut(e);
    TermBuilder::new(&mut env.heap).magic_ref(bin)
}
/// Port of erts/emulator/beam/erl_nif.c (enif_get_resource): the destructor and the type
/// identify the resource.
#[inline(never)]
pub extern "C" fn enif_get_resource(
    _: *mut ErlNifEnv,
    t: Term,
    kind: *mut c_void,
    out: *mut *mut c_void,
) -> c_int {
    // SAFETY: the term's heap is live through the callback.
    let Some(magic) = (unsafe {
        t.magic_ref()
            .or_else(|| arinsal_term::bitstring_magic_binary(t))
    }) else {
        return 0;
    };
    let Some(resource) = magic.downcast_ref::<Resource>() else {
        return 0;
    };
    if type_address(&resource.kind) != kind {
        return 0;
    };
    if !out.is_null() {
        put(out, resource_data(magic).cast())
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_dynamic_resource_call(
    e: *mut ErlNifEnv,
    module: Term,
    name: Term,
    reference: Term,
    call_data: *mut c_void,
) -> c_int {
    let Some(module) =
        arinsal_term::global_atoms().text(module.as_atom().unwrap_or(arinsal_term::Atom(u32::MAX)))
    else {
        return 1;
    };
    let Some(name) =
        arinsal_term::global_atoms().text(name.as_atom().unwrap_or(arinsal_term::Atom(u32::MAX)))
    else {
        return 1;
    };
    let key = format!("{module}:{name}");
    let Some(kind) = types()
        .lock()
        .unwrap()
        .iter()
        .find(|(candidate, _)| candidate == &key)
        .map(|(_, ty)| Arc::clone(ty))
    else {
        return 1;
    };
    let mut object = ptr::null_mut();
    if enif_get_resource(e, reference, type_address(&kind), &mut object) == 0 {
        return 1;
    };
    if let Some(f) = kind.fn_.dyncall() {
        // SAFETY: a registered callback and its resource are live during this invocation.
        unsafe { f(e, object, call_data) };
        0
    } else {
        1
    }
}
pub(crate) fn retain_exports() {
    let exports: &[usize] = &[
        enif_open_resource_type as *const () as usize,
        enif_alloc_resource as *const () as usize,
        enif_release_resource as *const () as usize,
        enif_make_resource as *const () as usize,
        enif_get_resource as *const () as usize,
    ];
    black_box(exports);
}

/// Run the `down` callback of the resource in `bin` for the exit of monitored process `pid`;
/// `false` when its type has none.
// Port of erts/emulator/beam/erl_nif.c (erts_fire_nif_monitor: the `fn.down` call), OTP-29.1.1.
pub(crate) fn call_down(bin: &MagicBin, pid: Term, monitor: &[u8; 32]) -> bool {
    let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
    let kind = &resource.kind;
    let Some(callback) = kind.fn_.down() else {
        return false;
    };
    let mut message = kind.env();
    let mut pid = pid;
    // SAFETY: the NIF callback sees live environment, resource, pid, and monitor storage.
    unsafe {
        callback(
            message.env(),
            resource_data(bin).cast(),
            (&mut pid as *mut Term).cast(),
            monitor.as_ptr().cast_mut().cast(),
        )
    };
    true
}

#[cfg(test)]
mod orig_size_tests {
    use super::*;

    #[test]
    fn orig_size_follows_enif_alloc_resource() {
        // 24 magic data offset + 16 ErtsResource head + user data.
        assert_eq!(resource_magic_orig_size(4, false), 44);
        assert_eq!(resource_magic_orig_size(0, false), 40);
        // The monitors block follows the user data rounded up to 8 bytes.
        const MONITORS: usize = size_of::<libc::pthread_mutex_t>() + 3 * size_of::<usize>();
        assert_eq!(resource_magic_orig_size(4, true), 40 + 8 + MONITORS);
        assert_eq!(resource_magic_orig_size(16, true), 40 + 16 + MONITORS);
    }
}

/// The exported C symbols of this file's `enif_*` functions, which dynamically loaded NIF
/// libraries resolve by name. Static NIFs call the Rust items above directly.
// Port of erts/emulator/beam/erl_nif.h (the `enif_*` API of a NIF library), OTP-29.1.1.
mod dyn_export {
    use super::*;
    #[unsafe(no_mangle)]
    extern "C" fn enif_open_resource_type(
        a0: *mut ErlNifEnv,
        a1: *const c_char,
        a2: *const c_char,
        a3: Option<DtorFn>,
        a4: c_int,
        a5: *mut c_int,
    ) -> *mut c_void {
        super::enif_open_resource_type(a0, a1, a2, a3, a4, a5)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_open_resource_type_x(
        a0: *mut ErlNifEnv,
        a1: *const c_char,
        a2: *const ErlNifResourceTypeInit,
        a3: c_int,
        a4: *mut c_int,
    ) -> *mut c_void {
        super::enif_open_resource_type_x(a0, a1, a2, a3, a4)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_init_resource_type(
        a0: *mut ErlNifEnv,
        a1: *const c_char,
        a2: *const ErlNifResourceTypeInit,
        a3: c_int,
        a4: *mut c_int,
    ) -> *mut c_void {
        super::enif_init_resource_type(a0, a1, a2, a3, a4)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_alloc_resource(a0: *mut c_void, a1: usize) -> *mut c_void {
        super::enif_alloc_resource(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_keep_resource(a0: *mut c_void) {
        super::enif_keep_resource(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_release_resource(a0: *mut c_void) {
        super::enif_release_resource(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_sizeof_resource(a0: *mut c_void) -> usize {
        super::enif_sizeof_resource(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_resource(a0: *mut ErlNifEnv, a1: *mut c_void) -> Term {
        super::enif_make_resource(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_resource(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut c_void,
        a3: *mut *mut c_void,
    ) -> c_int {
        super::enif_get_resource(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_dynamic_resource_call(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: Term,
        a3: Term,
        a4: *mut c_void,
    ) -> c_int {
        super::enif_dynamic_resource_call(a0, a1, a2, a3, a4)
    }
}

//! C resource headers and magic reference ownership.
// Port of erts/emulator/beam/erl_nif.c, OTP-29.1.1.

use crate::raw::{deref, deref_mut};
use crate::{
    DtorFn, ErlNifEnv, ErlNifMonitor, ErlNifResourceTypeInit, ErtsModuleNif, NifMessageEnv, put,
    terms,
};
use arinsal_alloc::ethread::ErtsMtx;
use arinsal_term::{MagicBin, Term, TermBuilder, ZeroCountMagicBin};
use std::ffi::{c_char, c_int, c_void};
use std::hint::black_box;
use std::mem::size_of;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

/// A library's callbacks in use, see `ResourceType::in_effect`.
struct InEffect {
    owner: *mut ErtsModuleNif,
    callbacks: ErlNifResourceTypeInit,
    /// `owner` is referenced: the thread is not one that a stop of the schedulers waits for.
    referenced: bool,
}
impl InEffect {
    /// `pre_nif_noproc(&msg_env, type->owner, NULL)`.
    // Port of erts/emulator/beam/erl_nif.c (pre_nif_noproc), OTP-29.1.1.
    fn env(&self) -> NifMessageEnv {
        NifMessageEnv::with_module(self.owner, ptr::null())
    }
}
impl Drop for InEffect {
    fn drop(&mut self) {
        if self.referenced {
            crate::raw::steal_resource_type(self.owner, true);
        }
    }
}
/// `type->owner` with its `type->fn_real`. It does not change once a type has it, and holds the
/// references of the type to the library.
pub(crate) struct TypeOwner {
    /// `owner`: the `erl_module_nif` of the library; null before the type's first load ends.
    owner: *mut ErtsModuleNif,
    /// `fn_real`: the callbacks of that library.
    callbacks: ErlNifResourceTypeInit,
    /// For the release after a takeover.
    pub(crate) lop: std::cell::UnsafeCell<arinsal_thr_progress::ErtsThrPrgrLaterOp>,
}
impl TypeOwner {
    // Port of erts/emulator/beam/erl_nif.c:2835-2839 (prepare_opened_rt), OTP-29.1.1.
    fn new(owner: &ErtsModuleNif, callbacks: ErlNifResourceTypeInit) -> Self {
        if have_callbacks(&callbacks) {
            owner.ref_dynlib();
        }
        owner.ref_nifmod();
        Self {
            owner: ptr::from_ref(owner).cast_mut(),
            callbacks,
            lop: Default::default(),
        }
    }
    /// A type that its load has not published yet.
    fn none() -> Self {
        Self {
            owner: ptr::null_mut(),
            callbacks: ErlNifResourceTypeInit::default(),
            lop: Default::default(),
        }
    }
}
impl Drop for TypeOwner {
    // Port of erts/emulator/beam/erl_nif.c:2620 (steal_resource_type), OTP-29.1.1.
    fn drop(&mut self) {
        if !self.owner.is_null() {
            crate::raw::steal_resource_type(self.owner, have_callbacks(&self.callbacks));
        }
    }
}
/// Port of `struct enif_resource_type_t` (erts/emulator/beam/erl_nif.c), OTP-29.1.1. The
/// `Arc` count plays `refc`: the type list (while the owner is loaded) and every live
/// resource hold one reference; the last one released frees the type. An `ErlNifResourceType*`
/// is the address of this struct.
pub(crate) struct ResourceType {
    /// `owner` and `fn`. erts changes the two apart: `owner` first, then `fn` to wrappers that take
    /// a lock, `fn_real` under that lock, and `fn` again. In between they are not of one library,
    /// so the load waits for the callbacks that begin then. Here one store changes both while the
    /// schedulers stand still. There is no time in between, and so no wrappers, no lock and
    /// nothing to wait for. A thread that does not stand still finds one library or the other.
    real: AtomicPtr<TypeOwner>,
    /// `module`: the atom of the module that created the type.
    module: Term,
    /// `name`: the atom of the type's name.
    name: Term,
}
impl Drop for ResourceType {
    // Port of erts/emulator/beam/erl_nif.c:3022-3029 (nif_resource_dtor), 5359-5363.
    fn drop(&mut self) {
        crate::raw::free_type_owner(*self.real.get_mut());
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
    callbacks: ErlNifResourceTypeInit,
    /// What the type gets, from `prepare_opened_rt` to `commit_opened_rt`.
    next: Option<Box<TypeOwner>>,
}
fn type_address(ty: &Arc<ResourceType>) -> *mut c_void {
    Arc::as_ptr(ty).cast_mut().cast()
}
fn have_callbacks(init: &ErlNifResourceTypeInit) -> bool {
    init.dtor.is_some()
}
extern "C" fn resource_dtor_nop(_: *mut ErlNifEnv, _: *mut c_void) {}
impl ResourceType {
    /// Reads the owner in effect. A takeover releases the one before after thread progress, which a
    /// thread that is not managed holds up for the time of `f`.
    fn read<R>(&self, f: impl FnOnce(&TypeOwner) -> R) -> R {
        let _delay = arinsal_thr_progress::erts_thr_progress_unmanaged_delay();
        f(deref(self.real.load(Ordering::Acquire)))
    }
    /// What a callback of a resource uses: `type->owner` for its environment and `type->fn`, both
    /// of one library. The caller holds the result until the callback returned.
    ///
    /// The load that takes the type over and the purge of the library wait for a callback on a
    /// normal scheduler. They do not wait for one on a dirty scheduler or on a thread of a library:
    /// erts closes the library while such a callback runs, here it has a reference.
    // Port of erts/emulator/beam/erl_nif.c:3016-3021 (run_resource_dtor), 3037-3038
    // (erts_resource_stop), 3105-3111 (erts_fire_nif_monitor) and 3296-3300
    // (enif_dynamic_resource_call), OTP-29.1.1.
    fn in_effect(&self) -> InEffect {
        self.read(|real| {
            let referenced =
                have_callbacks(&real.callbacks) && !arinsal_thr_progress::is_managed_thread();
            if referenced {
                deref(real.owner).ref_dynlib();
                deref(real.owner).ref_nifmod();
            }
            InEffect {
                owner: real.owner,
                callbacks: real.callbacks,
                referenced,
            }
        })
    }
}
/// Port of erts/emulator/beam/erl_nif.c:2879 (rollback_opened_resource_types).
pub(crate) fn rollback_opened(opened: Vec<OpenedType>) {
    // A created type was never published: dropping the entry frees it.
    drop(opened);
}
/// A library may open one type more than once in a load. erts walks its list from the last to the
/// first, so the first one decides: whether `opened[i]` is another opening after that.
fn opened_again(opened: &[OpenedType], i: usize) -> bool {
    opened[..i]
        .iter()
        .any(|first| Arc::ptr_eq(&first.ty, &opened[i].ty))
}
/// Port of erts/emulator/beam/erl_nif.c:2807 (prepare_opened_rt), OTP-29.1.1: link created
/// types and take the references of `owner`. No type changes yet.
pub(crate) fn prepare_opened_rt(opened: &mut [OpenedType], owner: &ErtsModuleNif) {
    for i in (0..opened.len()).rev() {
        if opened_again(opened, i) {
            continue;
        }
        let entry = &mut opened[i];
        entry.next = Some(Box::new(TypeOwner::new(owner, entry.callbacks)));
        if entry.op == ERL_NIF_RT_CREATE {
            // Port of erts/emulator/beam/erl_nif.c:2814-2820: CREATE inserts at the head of
            // `resource_type_list`. Two types may share a name (`zstd_nif.c` registers both
            // dict types as "ZstdCompressDict"); `find_resource_type` returns the newer one.
            crate::raw::with_resource_type_list(|list| list.insert(0, Arc::clone(&entry.ty)));
        }
    }
}
/// Port of erts/emulator/beam/erl_nif.c:2848 (commit_opened_rt), OTP-29.1.1: the atomic change
/// from the old owner and its callbacks to the new. Returns the old owners.
pub(crate) fn commit_opened_rt(opened: Vec<OpenedType>) -> RetiredOwners {
    RetiredOwners(
        opened
            .into_iter()
            .filter_map(|entry| {
                let next = Box::into_raw(entry.next?);
                Some(entry.ty.real.swap(next, Ordering::AcqRel))
            })
            .collect(),
    )
}
/// Owners that types had until a load took them over; another thread may be reading them.
#[must_use]
pub struct RetiredOwners(Vec<*mut TypeOwner>);
impl RetiredOwners {
    /// `steal_resource_type` for each of them after thread progress. Runs on a normal scheduler.
    pub fn release_later(self) {
        self.0
            .into_iter()
            .for_each(crate::raw::free_type_owner_later);
    }
    /// The same at once, for a standalone library, which no other thread uses.
    pub(crate) fn release(self) {
        self.0.into_iter().for_each(crate::raw::free_type_owner);
    }
}
/// Port of erts/emulator/beam/erl_nif.c:5345-5366 (erts_unload_nif): the purged library's
/// types leave the type list; those without resources are freed.
pub(crate) fn unload_types(owner: &ErtsModuleNif) {
    // The instance still owns both references while unlinked types drop theirs.
    crate::raw::with_resource_type_list(|list| {
        list.retain(|ty| !ty.read(|real| ptr::eq(real.owner, owner)));
    });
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
    let in_effect = kind.in_effect();
    if let Some(dtor) = in_effect.callbacks.dtor {
        crate::raw::call_resource_destructor(
            dtor,
            in_effect.env().env(),
            resource_data(bin.header()).cast(),
        );
    }
    drop(in_effect);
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

pub(crate) const MONITORS_SIZE: usize = size_of::<ErtsMtx>() + 3 * size_of::<usize>();

/// The resource binary a reference term names, as `enif_get_resource` reads it.
fn from_reference(reference: Term) -> Option<MagicBin> {
    reference
        .magic_owner()
        .filter(|bin| bin.downcast_ref::<Resource>().is_some())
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
impl Resource {
    /// `rsrc->type->module`.
    pub(crate) fn kind_module(&self) -> Term {
        self.kind.module
    }

    /// `rsrc->type->name`.
    pub(crate) fn kind_name(&self) -> Term {
        self.kind.name
    }
}
/// `rt->module` and `rt->name` of the type of the resource at `data`.
pub fn resource_type_atoms(data: usize) -> Option<(Term, Term)> {
    crate::raw::with_resource(data as *mut c_void, |bin| {
        let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
        (resource.kind.module, resource.kind.name)
    })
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
    let in_effect = kind.in_effect();
    let Some(callback) = in_effect.callbacks.stop else {
        return false;
    };
    crate::raw::call_stop(
        callback,
        in_effect.env().env(),
        resource_data(bin).cast(),
        event,
        c_int::from(direct),
    );
    true
}
/// Port of erts/emulator/beam/erl_nif.c:2506 (find_resource_type), OTP-29.1.1: the first type
/// from the head of `resource_type_list` with this module and name atom. The caller holds the
/// code modification permission.
fn find_resource_type(module: Term, name: Term) -> Option<Arc<ResourceType>> {
    crate::raw::with_resource_type_list(|list| {
        list.iter()
            .find(|ty| ty.module == module && ty.name == name)
            .cloned()
    })
}
/// Port of erts/emulator/beam/erl_nif.c (enif_open_resource_type), OTP-29.1.1: `module_str`
/// is unused, the module is the one being loaded.
#[inline(never)]
pub extern "C" fn enif_open_resource_type(
    e: *mut ErlNifEnv,
    _module: *const c_char,
    kind: *const c_char,
    dtor: Option<DtorFn>,
    flags: c_int,
    tried: *mut c_int,
) -> *mut c_void {
    let init = ErlNifResourceTypeInit {
        dtor,
        ..ErlNifResourceTypeInit::default()
    };
    open_resource_type(e, kind, &init, flags, tried, 1)
}
/// Port of erts/emulator/beam/erl_nif.c (enif_open_resource_type_x), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_open_resource_type_x(
    e: *mut ErlNifEnv,
    kind: *const c_char,
    init: *const ErlNifResourceTypeInit,
    flags: c_int,
    tried: *mut c_int,
) -> *mut c_void {
    // SAFETY: the caller passes its initialized `{dtor, stop, down}` callbacks.
    let Some(init) = (unsafe { init.as_ref() }) else {
        return ptr::null_mut();
    };
    open_resource_type(e, kind, init, flags, tried, 3)
}
/// Port of erts/emulator/beam/erl_nif.c (enif_init_resource_type), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_init_resource_type(
    e: *mut ErlNifEnv,
    kind: *const c_char,
    init: *const ErlNifResourceTypeInit,
    flags: c_int,
    tried: *mut c_int,
) -> *mut c_void {
    // SAFETY: the caller provides the initialized callback members.
    let Some(init) = (unsafe { init.as_ref() }) else {
        return ptr::null_mut();
    };
    if !(0..=4).contains(&init.members) {
        return ptr::null_mut();
    }
    open_resource_type(e, kind, init, flags, tried, init.members)
}
/// Port of erts/emulator/beam/erl_nif.c:2697 (open_resource_type), OTP-29.1.1: only a loading
/// library opens types; the type is found by its module and name atoms, created or taken over,
/// and recorded in the library's `opened_rt_list` until the load commits. `tried` always
/// receives the operation that was attempted (`flags` when nothing matched).
fn open_resource_type(
    e: *mut ErlNifEnv,
    name_str: *const c_char,
    init: &ErlNifResourceTypeInit,
    flags: c_int,
    tried: *mut c_int,
    init_members: c_int,
) -> *mut c_void {
    let (op, address) = if e.is_null() || name_str.is_null() {
        (flags, ptr::null_mut())
    } else {
        open_resource_type_op(e, name_str, init, flags, init_members)
    };
    if !tried.is_null() {
        put(tried, op)
    }
    address
}
fn open_resource_type_op(
    e: *mut ErlNifEnv,
    name_str: *const c_char,
    init: &ErlNifResourceTypeInit,
    flags: c_int,
    init_members: c_int,
) -> (c_int, *mut c_void) {
    let Some(owner) = deref(e).module_nif() else {
        return (flags, ptr::null_mut());
    };
    if crate::raw::option_flags(owner) & crate::ERTS_MOD_NIF_FLG_LOADING == 0 {
        return (flags, ptr::null_mut());
    }
    let module_am = owner.module_atom();
    let name_am = terms::enif_make_atom(e, name_str);
    let (op, ty) = match find_resource_type(module_am, name_am) {
        None if flags & ERL_NIF_RT_CREATE != 0 => {
            let ty = Arc::new(ResourceType {
                real: AtomicPtr::new(Box::into_raw(Box::new(TypeOwner::none()))),
                module: module_am,
                name: name_am,
            });
            (ERL_NIF_RT_CREATE, ty)
        }
        Some(ty) if flags & ERL_NIF_RT_TAKEOVER != 0 => (ERL_NIF_RT_TAKEOVER, ty),
        _ => return (flags, ptr::null_mut()),
    };
    let mut callbacks = ErlNifResourceTypeInit::default();
    if init_members >= 4 {
        callbacks.dyncall = init.dyncall;
    }
    if init_members >= 3 {
        callbacks.down = init.down;
    }
    if init_members >= 2 {
        callbacks.stop = init.stop;
    }
    if init_members >= 1 {
        callbacks.dtor = init.dtor;
    }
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
        callbacks,
        next: None,
    });
    (op, address)
}
/// `ERL_NIF_RT_CREATE` and `ERL_NIF_RT_TAKEOVER` (erl_nif.h).
const ERL_NIF_RT_CREATE: c_int = 1;
const ERL_NIF_RT_TAKEOVER: c_int = 2;
/// Port of erts/emulator/beam/erl_nif.c (enif_alloc_resource), OTP-29.1.1: one magic binary
/// holds the `ErtsResource` head, the user data and the monitors; the caller owns the first
/// count until `enif_release_resource`.
#[inline(never)]
pub extern "C" fn enif_alloc_resource(kind: *mut c_void, size: usize) -> *mut c_void {
    let kind = type_ref(kind);
    let has_down = kind.read(|real| real.callbacks.down.is_some());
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
/// Port of erts/emulator/beam/erl_nif.c (enif_dynamic_resource_call), OTP-29.1.1: the type is
/// the resource's own (`resource->type`); it must carry the given module and name atoms and a
/// `dyncall` callback.
#[inline(never)]
pub extern "C" fn enif_dynamic_resource_call(
    e: *mut ErlNifEnv,
    rt_module_atom: Term,
    rt_name_atom: Term,
    resource_term: Term,
    call_data: *mut c_void,
) -> c_int {
    // SAFETY: the term's heap is live through the callback.
    let Some(mbin) = (unsafe { resource_term.magic_ref() }) else {
        return 1;
    };
    let Some(resource) = mbin.downcast_ref::<Resource>() else {
        return 1;
    };
    let rt = &resource.kind;
    if rt.module != rt_module_atom || rt.name != rt_name_atom {
        return 1;
    }
    let in_effect = rt.in_effect();
    let Some(dyncall) = in_effect.callbacks.dyncall else {
        return 1;
    };
    crate::raw::call_dyncall(dyncall, e, resource_data(mbin).cast(), call_data);
    0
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

/// Run the `down` callback of the resource in `bin` for the exit of monitored process `pid`.
// Port of erts/emulator/beam/erl_nif.c (erts_fire_nif_monitor: the `fn.down` call), OTP-29.1.1.
pub(crate) fn call_down(bin: &MagicBin, mut pid: Term, monitor: &mut ErlNifMonitor) {
    let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
    let kind = &resource.kind;
    let in_effect = kind.in_effect();
    // A library that took the type over may have no `down`.
    if let Some(down) = in_effect.callbacks.down {
        crate::raw::call_down(
            down,
            in_effect.env().env(),
            resource_data(bin).cast(),
            ptr::from_mut(&mut pid).cast(),
            ptr::from_mut(monitor).cast(),
        );
    }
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
        const MONITORS: usize = size_of::<ErtsMtx>() + 3 * size_of::<usize>();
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
    const _: crate::erl_nif_api_funcs::EnifDynamicResourceCallFn = enif_dynamic_resource_call;
}

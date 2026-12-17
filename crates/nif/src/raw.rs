//! Checked views of the raw pointers and terms a NIF passes through the C ABI.
//!
//! Each helper holds the one `unsafe` block for its pattern, with the contract of the NIF API
//! as its safety argument, so call sites stay free of repeated blocks.
// Port of erts/emulator/beam/erl_nif.c, OTP-29.1.1.

use crate::res_monitor::ResourceMonitor;
use crate::res_monitor::ResourceMonitors;
use crate::resources::{MONITORS_SIZE, Resource};
use crate::{
    DdllHandle, ERTS_MOD_NIF_FLG_DELAY_HALT, ERTS_MOD_NIF_FLG_LOADING, ERTS_MOD_NIF_FLG_ON_HALT,
    EnvHeap, EnvOptions, ErlNifEntry, ErlNifEnv, ErlNifMonitor, ErtsModuleNif, ErtsNifOnHaltData,
    NifError, NifFunction, NifImage, NifInitFunc, NifLibrary, NifMessageEnv,
};
use arinsal_alloc::ethread::ErtsMtx;
use arinsal_alloc::raw::{BinaryView, OwnedBinaryRef};
use arinsal_alloc::typed::BinaryBlock;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_drv::erl_unix_sys_ddll::{ERL_DE_NO_ERROR, raw as ddll};
use arinsal_drv::io::erts_driver_monitor_to_ref;
use arinsal_term::raw::magic_bin::MagicMonitor;
use arinsal_term::raw::{BinRef, Cons, ERTS_REF_THING_SIZE};
use arinsal_term::{
    ListIter, MagicBin, MagicDestructor, MagicPayload, Term, TermBuilder, ZeroCountMagicBin,
};
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::mem::MaybeUninit;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

/// `erts_refc_inc(&bin->intern.refc, 2)`: another count on the same Binary.
// Port of erts/emulator/beam/erl_nif.c (enif_inspect_iovec), OTP-29.1.1.
pub(crate) fn handle_clone(handle: *mut c_void) -> *mut c_void {
    // SAFETY: the incoming handle's count keeps the Binary live through the increment.
    let copy = unsafe { OwnedBinaryRef::inc_from_header(handle.cast()) };
    crate::binref::handle_from_owner(copy)
}

/// `erts_bin_realloc_fnf`: resize the Binary, keeping the old one live on failure.
// Port of erts/emulator/beam/erl_nif.c (enif_realloc_binary), OTP-29.1.1.
pub(crate) fn realloc_block(bin: *mut c_void, len: usize) -> *mut c_void {
    // SAFETY: the caller's ref_bin holds the live Binary for the duration of this call.
    let view = unsafe { BinaryView::from_header(bin.cast()) };
    let mut block = BinaryBlock::borrow_from_view(view);
    if block.realloc_fnf(len).is_err() {
        return ptr::null_mut();
    }
    block.into_raw().cast_mut().cast()
}

/// `struct enif_tmp_obj_t`: the header of a temporary object, which follows it.
// Port of erts/emulator/beam/erl_nif.c (struct enif_tmp_obj_t), OTP-29.1.1.
#[repr(C, align(8))]
struct EnifTmpObj {
    next: Option<NonNull<EnifTmpObj>>,
    dtor: fn(NonNull<EnifTmpObj>),
    allocator: ErtsAlcType,
}

// Port of erts/emulator/beam/erl_nif.c (tmp_alloc_dtor, aligned_binary_dtor), OTP-29.1.1.
fn tmp_alloc_dtor(tmp_obj: NonNull<EnifTmpObj>) {
    // SAFETY: the list unlinked this live header, which `alloc_tmp_obj` initialized.
    let allocator = unsafe { tmp_obj.as_ref().allocator };
    erts_free(allocator, tmp_obj.cast());
}

/// `env->tmp_obj_list`: the objects freed when the environment is cleared.
#[derive(Default)]
pub(crate) struct TmpObjList(Option<NonNull<EnifTmpObj>>);

impl TmpObjList {
    /// Allocate a zeroed object of `size` bytes, 8-byte aligned, that lives until
    /// `free_tmp_objs`. `proc_bound` selects `ERTS_ALC_T_TMP` over `ERTS_ALC_T_NIF`.
    // Port of erts/emulator/beam/erl_nif.c (alloc_tmp_obj), OTP-29.1.1.
    pub(crate) fn alloc_tmp_obj(&mut self, proc_bound: bool, size: usize) -> &mut [u8] {
        let allocator = if proc_bound {
            ErtsAlcType::TMP
        } else {
            ErtsAlcType::NIF
        };
        let bytes = size_of::<EnifTmpObj>() + size.max(1);
        let tmp_obj = erts_alloc_fnf(allocator, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(allocator, bytes))
            .cast::<EnifTmpObj>();
        // SAFETY: a fresh block of `bytes` bytes, aligned for the header, with `size` bytes
        // after it that nothing else refers to; the list owns it until the destructor runs.
        let data = unsafe {
            tmp_obj.write(EnifTmpObj {
                next: self.0,
                dtor: tmp_alloc_dtor,
                allocator,
            });
            let data = tmp_obj.add(1).cast::<u8>();
            data.write_bytes(0, size);
            std::slice::from_raw_parts_mut(data.as_ptr(), size)
        };
        self.0 = Some(tmp_obj);
        data
    }

    // Port of erts/emulator/beam/erl_nif.c (free_tmp_objs), OTP-29.1.1.
    #[inline]
    pub(crate) fn free_tmp_objs(&mut self) {
        while let Some(free_me) = self.0 {
            // SAFETY: a linked object is live and its header initialized.
            let (next, dtor) = unsafe { (free_me.as_ref().next, free_me.as_ref().dtor) };
            self.0 = next;
            dtor(free_me);
        }
    }
}

impl Drop for TmpObjList {
    #[inline]
    fn drop(&mut self) {
        self.free_tmp_objs();
    }
}

// Port of erts/emulator/beam/erl_nif.c:2970 (nif_resource_dtor_prologue), OTP-29.1.1.
pub(crate) fn schedule_run_resource_dtor(tid: usize, bin: ZeroCountMagicBin) {
    // SAFETY: the single queued invocation takes over the binary's disposal authority.
    unsafe {
        arinsal_drv::misc_aux_work::erts_schedule_misc_aux_work(
            tid,
            run_resource_dtor,
            bin.into_raw().as_ptr().cast(),
        );
    }
}

// Port of erts/emulator/beam/erl_nif.c (run_resource_dtor), OTP-29.1.1.
unsafe fn run_resource_dtor(arg: *mut c_void) {
    // SAFETY: the queued invocation owns the pending destructor's binary.
    let bin = unsafe { ZeroCountMagicBin::from_raw(NonNull::new(arg.cast()).unwrap()) };
    crate::resources::run_resource_dtor(bin);
}

// SAFETY: the owner can move before publication. Once linked, install_on_halt_callback
// requires the allocation to stay at its original address through uninstall.
unsafe impl Send for ErtsModuleNif {}

// SAFETY: flags and the unload callback are immutable after publication. The mutable on-halt
// node is accessed under ON_HALT_MTX, and the other mutable fields synchronize their access.
unsafe impl Sync for ErtsModuleNif {}

// `erl_nif.c` calls these emulator functions through declarations in its headers. The NIF
// crate uses the same link-time contract for the two process-signal operations it owns.
// `safe`: a call's only precondition is that the definition has this signature, which the
// `const _` checks below and at each definition make the compiler enforce.
unsafe extern "Rust" {
    safe fn erts_proc_sig_send_monitor(
        target: Term,
        monitor: crate::res_monitor::ResourceMonitor,
    ) -> Result<(), crate::res_monitor::ResourceMonitor>;
    #[link_name = "erts_proc_sig_send_demonitor"]
    safe fn c_erts_proc_sig_send_demonitor(origin: ResourceMonitor);
}

// erl_nif.c calls these erl_time_sup.c functions, which read `erts_get_scheduler_data()`;
// the VM defines them next to `ErtsSchedulerData` and the link binds them as in beam.smp.
// `safe`: a call's only precondition is that the definition has this signature, which the
// `const _` checks below and at each definition make the compiler enforce.
unsafe extern "Rust" {
    #[link_name = "erts_napi_convert_time_unit"]
    safe fn erts_napi_convert_time_unit_ffi(val: i64, from: i32, to: i32) -> i64;
    #[link_name = "erts_napi_monotonic_time"]
    safe fn erts_napi_monotonic_time_ffi(time_unit: i32) -> i64;
    #[link_name = "erts_napi_time_offset"]
    safe fn erts_napi_time_offset_ffi(time_unit: i32) -> i64;
    #[link_name = "erts_get_now_micros"]
    safe fn get_now_micros_ffi() -> i64;
    #[link_name = "erts_get_now_cpu"]
    safe fn erts_get_now_cpu_ffi() -> (i64, i64, i64);
}

// Signatures of the declarations above, checked against the same alias at each definition so
// a mismatch fails the build instead of linking a wrong Rust ABI.
/// Signature of `erts_proc_sig_send_monitor`.
pub type ErtsProcSigSendMonitorFn = fn(
    Term,
    crate::res_monitor::ResourceMonitor,
) -> Result<(), crate::res_monitor::ResourceMonitor>;
/// Signature of `erts_proc_sig_send_demonitor`.
pub type ErtsProcSigSendDemonitorFn = fn(ResourceMonitor);
/// Signature of `erts_napi_convert_time_unit`.
pub type ErtsNapiConvertTimeUnitFn = fn(i64, i32, i32) -> i64;
/// Signature of `erts_napi_monotonic_time`.
pub type ErtsNapiMonotonicTimeFn = fn(i32) -> i64;
/// Signature of `erts_napi_time_offset`.
pub type ErtsNapiTimeOffsetFn = fn(i32) -> i64;
/// Signature of `erts_get_now_micros`.
pub type ErtsGetNowMicrosFn = fn() -> i64;
/// Signature of `erts_get_now_cpu`.
pub type ErtsGetNowCpuFn = fn() -> (i64, i64, i64);

const _: ErtsProcSigSendMonitorFn = erts_proc_sig_send_monitor;
const _: ErtsProcSigSendDemonitorFn = c_erts_proc_sig_send_demonitor;
const _: ErtsNapiConvertTimeUnitFn = erts_napi_convert_time_unit_ffi;
const _: ErtsNapiMonotonicTimeFn = erts_napi_monotonic_time_ffi;
const _: ErtsNapiTimeOffsetFn = erts_napi_time_offset_ffi;
const _: ErtsGetNowMicrosFn = get_now_micros_ffi;
const _: ErtsGetNowCpuFn = erts_get_now_cpu_ffi;

/// `erts_napi_convert_time_unit` (erl_time_sup.c).
pub(crate) fn erts_napi_convert_time_unit(val: i64, from: i32, to: i32) -> i64 {
    erts_napi_convert_time_unit_ffi(val, from, to)
}

/// `erts_napi_monotonic_time` (erl_time_sup.c).
pub(crate) fn erts_napi_monotonic_time(time_unit: i32) -> i64 {
    erts_napi_monotonic_time_ffi(time_unit)
}

/// `erts_napi_time_offset` (erl_time_sup.c).
pub(crate) fn erts_napi_time_offset(time_unit: i32) -> i64 {
    erts_napi_time_offset_ffi(time_unit)
}

/// `get_now` (erl_time_sup.c) in microseconds.
pub(crate) fn get_now_micros() -> i64 {
    get_now_micros_ffi()
}

/// `erts_get_now_cpu` (erl_time_sup.c).
pub(crate) fn erts_get_now_cpu() -> (i64, i64, i64) {
    erts_get_now_cpu_ffi()
}

unsafe extern "C" {
    /// Fetch the calling process's PID through its NIF environment.
    // ErlNifEnv is opaque to C. This signature passes only its address across the ABI.
    #[allow(improper_ctypes)]
    pub safe fn enif_self(env: *mut ErlNifEnv, out: *mut Term) -> *mut Term;
}
const _: crate::erl_nif_api_funcs::EnifSelfFn = enif_self;

// Unit tests run without a scheduler, so their process demonitor signals have no receiver.
#[cfg(test)]
#[unsafe(no_mangle)]
pub(crate) extern "Rust" fn erts_proc_sig_send_demonitor(_origin: ResourceMonitor) {}
#[cfg(test)]
const _: ErtsProcSigSendDemonitorFn = erts_proc_sig_send_demonitor;

/// Send the target half of a resource monitor through the emulator signal path.
pub(crate) fn send_resource_monitor(
    target: Term,
    monitor: crate::res_monitor::ResourceMonitor,
) -> Result<(), crate::res_monitor::ResourceMonitor> {
    erts_proc_sig_send_monitor(target, monitor)
}

/// Send the demonitor signal through the emulator signal path.
pub(crate) fn send_resource_demonitor(origin: ResourceMonitor) {
    c_erts_proc_sig_send_demonitor(origin)
}

/// The callback a word stored from `type->fn.*` stands for: a C function pointer of type `F`, or
/// null for a type without it.
pub(crate) fn callback_from_word<F: Copy>(word: usize) -> Option<F> {
    const { assert!(size_of::<Option<F>>() == size_of::<usize>()) };
    // SAFETY: the word is a function pointer of type `F` stored from `ErlNifResourceTypeInit`,
    // or null; `Option<fn>` is one word with null for `None`.
    unsafe { std::mem::transmute_copy(&word) }
}

/// The resource callbacks `resource_*_during_takeover` forward to `fn_real`, called with the
/// arguments the resource machinery passed. The caller holds the read lock of
/// `erts_nif_call_tab_lock`, so the callback's library stays loaded for the call.
pub(crate) fn call_dtor(dtor: crate::DtorFn, env: *mut ErlNifEnv, obj: *mut c_void) {
    // SAFETY: the callback and its resource are live under the call table lock.
    unsafe { dtor(env, obj) }
}

/// See [`call_dtor`].
pub(crate) fn call_stop(
    stop: crate::StopFn,
    env: *mut ErlNifEnv,
    obj: *mut c_void,
    event: c_int,
    is_direct_call: c_int,
) {
    // SAFETY: the callback and its resource are live under the call table lock.
    unsafe { stop(env, obj, event, is_direct_call) }
}

/// See [`call_dtor`].
pub(crate) fn call_down(
    down: crate::DownFn,
    env: *mut ErlNifEnv,
    obj: *mut c_void,
    pid: *mut c_void,
    mon: *mut c_void,
) {
    // SAFETY: the callback and its resource are live under the call table lock.
    unsafe { down(env, obj, pid, mon) }
}

/// See [`call_dtor`].
pub(crate) fn call_dyncall(
    dyncall: crate::DyncallFn,
    env: *mut ErlNifEnv,
    obj: *mut c_void,
    call_data: *mut c_void,
) {
    // SAFETY: the callback and its resource are live under the call table lock.
    unsafe { dyncall(env, obj, call_data) }
}

/// `resource_type_list` (erl_nif.c): every created type, newest first. erts reads and links it
/// without a lock: `open_resource_type`, `prepare_opened_rt` and `erts_unload_nif` run only
/// while the code modification permission is held (`ERTS_LC_ASSERT(erts_has_code_mod_permission())`).
// Port of erts/emulator/beam/erl_nif.c:2504 (resource_type_list), OTP-29.1.1.
struct ResourceTypeList(std::cell::UnsafeCell<Vec<Arc<crate::resources::ResourceType>>>);

// SAFETY: every access holds the code modification permission, which serializes them.
unsafe impl Sync for ResourceTypeList {}

static RESOURCE_TYPE_LIST: ResourceTypeList =
    ResourceTypeList(std::cell::UnsafeCell::new(Vec::new()));

/// Run `f` on `resource_type_list`. The caller holds the code modification permission (the
/// load of a NIF library or the purge of its module).
pub(crate) fn with_resource_type_list<R>(
    f: impl FnOnce(&mut Vec<Arc<crate::resources::ResourceType>>) -> R,
) -> R {
    // SAFETY: the code modification permission the caller holds makes this the only access.
    f(unsafe { &mut *RESOURCE_TYPE_LIST.0.get() })
}

/// `erts_refc_inc(&type->refc, 2)` on the `ErlNifResourceType*` a NIF passes in: the pointer
/// is the type's address, as `Arc::as_ptr` handed it out when the type was opened.
pub(crate) fn type_ref<T>(address: *const T) -> Arc<T> {
    // SAFETY: the NIF holds a type it opened or took over, which the type list or a resource
    // keeps alive; this adds the reference the new resource holds.
    unsafe {
        Arc::increment_strong_count(address);
        Arc::from_raw(address)
    }
}

// SAFETY: the pointer is initialized before the binary is published and the monitor state
// is protected by its mutex until the last target acknowledgment.
unsafe impl Send for crate::resources::Resource {}
// SAFETY: the monitor pointer is immutable after publication and only read with a binary
// count or monitor count. Resource type access is synchronized by the type itself.
unsafe impl Sync for crate::resources::Resource {}

// SAFETY: this destructor identifies Resource and transfers its zero-count binary to
// run_resource_dtor, which finalizes it only after the last monitor acknowledgment.
unsafe impl MagicPayload for Resource {
    const DESTRUCTOR: MagicDestructor = crate::resources::nif_resource_dtor_prologue;
}

const _: () = assert!(std::mem::size_of::<ResourceMonitors>() <= MONITORS_SIZE);
const _: () = assert!(std::mem::align_of::<ResourceMonitors>() <= 8);

/// Port of erts/emulator/beam/erl_nif.c (enif_alloc_resource), OTP-29.1.1.
pub(crate) fn init_resource_monitors(bin: &MagicBin, data: *mut u8, size: usize) {
    let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
    // SAFETY: the fresh allocation has room for the aligned state after its user bytes.
    // The only binary count belongs to the allocating thread and has not been published.
    unsafe {
        let monitors = data
            .add(size.next_multiple_of(8))
            .cast::<ResourceMonitors>();
        monitors.write(ResourceMonitors::new(size));
        resource.monitors.get().write(monitors);
    }
}

/// `erts_mtx_lock(&rm->lock)`, `visit` on `rm->root` and `rm->refc`, `erts_mtx_unlock`.
pub(crate) fn with_locked_monitors<T, R>(
    lock: &ErtsMtx,
    state: &std::cell::UnsafeCell<T>,
    visit: impl FnOnce(&mut T) -> R,
) -> R {
    // SAFETY: the resource sits at one address inside its magic binary from
    // `enif_alloc_resource` until it is freed, and the monitors block never moves.
    let _held = unsafe { std::pin::Pin::new_unchecked(lock) }.lock();
    // SAFETY: `lock` is held and protects `state`.
    visit(unsafe { &mut *state.get() })
}

pub(crate) fn resource_monitors(resource: &Resource) -> Option<&ResourceMonitors> {
    // SAFETY: the allocation initialized this pointer before it published the resource.
    // Its monitor state remains live through the borrow, which holds a binary or monitor count.
    unsafe { (*resource.monitors.get()).as_ref() }
}

/// Read `user_data_sz` while the binary is allocated, including inside its user destructor.
pub(crate) fn resource_monitor_data_size(resource: &Resource) -> Option<usize> {
    // SAFETY: `user_data_size` is initialized independently of the monitor lock and does not
    // need a reference to the monitor state, whose lock may already have been destroyed.
    unsafe {
        let monitors = *resource.monitors.get();
        (!monitors.is_null()).then(|| (&raw const (*monitors).user_data_size).read())
    }
}

pub(crate) fn destroy_resource_monitors(resource: &Resource) {
    // SAFETY: the destructor owns the zero-count binary and has observed the last target
    // acknowledgment under the monitor mutex. No reader can reach the trailing state now.
    unsafe { (*resource.monitors.get()).drop_in_place() };
}

/// Port of erts/emulator/beam/erl_nif.c (run_resource_dtor), OTP-29.1.1.
pub(crate) fn free_resource_binary(bin: ZeroCountMagicBin) {
    // SAFETY: this pass drained the monitors and returned from the user destructor.
    unsafe { bin.free::<Resource>() };
}

/// Adopt the count returned by `enif_alloc_resource`.
///
/// # Safety
/// `data` must be the live data pointer carrying the allocation's count, transferred once.
pub unsafe fn adopt_allocated_resource(data: *mut c_void) -> MagicBin {
    // SAFETY: the caller transferred the allocation count by contract.
    unsafe { adopt_resource_count(data) }.expect("an allocated NIF resource")
}

/// Borrow the resource count that keeps an NIF callback's data live.
///
/// # Safety
/// The callback caller must keep one live resource count throughout `visit`.
pub unsafe fn with_callback_resource(data: *mut c_void, visit: impl FnOnce(&MagicBin)) {
    with_resource(data, visit).expect("a live callback resource");
}

/// Port of erts/emulator/beam/erl_nif.c:3206 (`enif_make_resource_binary`), OTP-29.1.1:
/// a BinRef on the resource's magic Binary and a SubBits over the caller's bytes.
#[inline(never)]
pub extern "C" fn enif_make_resource_binary(
    e: *mut ErlNifEnv,
    data: *mut c_void,
    bytes: *const c_void,
    size: usize,
) -> Term {
    // `erts_refc_inc(&bin->intern.refc, 1)` on the resource's magic Binary.
    let Some(bin) = with_resource(data, MagicBin::clone) else {
        return crate::terms::enif_make_badarg(e);
    };
    // SAFETY: the NIF passes a live environment to this C ABI entry point.
    let env = crate::raw::deref_mut(e);
    // erl_nif.md: the bytes stay readable and unchanged until the resource's destructor, so
    // the term's BinRef on the magic Binary keeps them alive.
    TermBuilder::new(&mut env.heap).wrap_refc_bitstring(
        MagicBin::into_binary_ref(bin),
        bytes.cast(),
        0,
        size * 8,
    )
}

/// Adopts the resource count owned by an `enif_*_resource` C pointer.
///
/// # Safety
/// `data` must be a live resource pointer whose C caller owns one count from
/// `enif_alloc_resource` or `enif_keep_resource`.
unsafe fn adopt_resource_count(data: *mut c_void) -> Option<MagicBin> {
    // SAFETY: forwarded `erl_nif.c` count ownership contract.
    unsafe {
        MagicBin::from_trailing_data::<crate::resources::Resource>(
            data.cast(),
            crate::resources::DATA_ALIGN,
        )
    }
}

/// Gives one resource count from Rust to the `enif_*_resource` C owner.
///
/// # Safety
/// The caller must transfer this count to a C owner that will use the resource pointer under
/// the `enif_keep_resource` / `enif_release_resource` contract.
unsafe fn give_resource_count_to_c(owner: MagicBin) -> Option<*mut c_void> {
    // SAFETY: forwarded `erl_nif.c` count transfer contract.
    unsafe {
        MagicBin::into_trailing_data::<crate::resources::Resource>(
            owner,
            crate::resources::DATA_ALIGN,
        )
    }
    .map(|data| data.cast())
}

/// Runs `visit` with the count passed by C, then returns that count to the same C owner.
pub(crate) fn with_resource<R>(data: *mut c_void, visit: impl FnOnce(&MagicBin) -> R) -> Option<R> {
    // SAFETY: NIF C ABI entry points and runtime resource callbacks pass a pointer whose C
    // owner holds one count; that same count is returned after the borrowed access.
    unsafe {
        let owner = adopt_resource_count(data)?;
        let result = visit(&owner);
        let _ = give_resource_count_to_c(owner);
        Some(result)
    }
}

/// Gives one already-counted resource reference to C.
pub(crate) fn give_resource_count(owner: MagicBin) -> *mut c_void {
    // SAFETY: the caller transfers this count through the `enif_keep_resource` contract.
    unsafe { give_resource_count_to_c(owner) }.expect("a resource owner has trailing data")
}

/// Releases the count owned by a C `enif_*_resource` pointer.
pub(crate) fn release_resource(data: *mut c_void) {
    // SAFETY: this entry point consumes the count owned by the C caller.
    drop(unsafe { adopt_resource_count(data) });
}

/// Allocate the pair whose target points at the resource payload.
pub(crate) fn create_resource_monitor(
    owner: &MagicBin,
    reference: arinsal_term::Term,
    target: Term,
) -> (ResourceMonitor, ResourceMonitor) {
    let resource = owner.payload_ptr::<Resource>().expect("a resource binary");
    // SAFETY: the caller holds the binary count and will take an external monitor count
    // under the resource lock before publishing either half.
    unsafe {
        arinsal_term::monitor_link::raw::create_resource_monitor(reference, resource.cast(), target)
    }
}

/// `ERTS_MAGIC_BIN_FROM_UNALIGNED_DATA` while a resource target half holds a monitor count.
pub(crate) fn resource_monitor_binary(resource: NonNull<()>) -> MagicMonitor {
    // SAFETY: this pointer came from a live resource target whose acknowledgement is pending.
    unsafe { MagicMonitor::from_payload_ptr(resource.cast::<Resource>()) }
}

/// Runs the deferred resource destructor after the final monitor count was released.
pub(crate) fn finish_dead_monitor(bin: &MagicMonitor) {
    // SAFETY: the target event only calls this after releasing the last count while dying.
    unsafe { bin.finish_dead() };
}

/// Invoke the destructor callback retained by a live resource type.
// Port of erts/emulator/beam/erl_nif.c (run_resource_dtor), OTP-29.1.1.
pub(crate) fn call_resource_destructor(
    dtor: unsafe extern "C" fn(*mut ErlNifEnv, *mut c_void),
    env: &mut ErlNifEnv,
    data: *mut c_void,
) {
    // SAFETY: `erl_nif.c` invokes this callback while the resource allocation and its type are
    // live; the resource destructor calls us before dropping the payload.
    unsafe { dtor(env, data) };
}

// Port of erts/emulator/beam/erl_nif.c (enif_make_monitor_term), OTP-29.1.1.
pub(crate) fn make_monitor_term(heap: &mut EnvHeap, monitor: &ErlNifMonitor) -> Term {
    let hp = heap.alloc_heap(ERTS_REF_THING_SIZE);
    // SAFETY: alloc_heap reserved these aligned words exclusively until the NIF heap is flushed.
    let words = unsafe { &mut *hp.cast::<[MaybeUninit<u64>; ERTS_REF_THING_SIZE]>() };
    erts_driver_monitor_to_ref(words, monitor)
}

/// A shared reference to the object behind a pointer the NIF API contract makes valid.
pub(crate) fn deref<'a, T>(p: *const T) -> &'a T {
    // SAFETY: NIF API calls take live objects; the reference does not outlive the call.
    unsafe { &*p }
}

/// An exclusive reference to the object behind a pointer the NIF API contract makes valid.
pub(crate) fn deref_mut<'a, T>(p: *mut T) -> &'a mut T {
    // SAFETY: NIF API calls take live objects; the reference does not outlive the call.
    unsafe { &mut *p }
}

/// A pinned exclusive reference to a record the NIF API keeps at one address.
pub(crate) fn pin_mut<'a, T>(p: *mut T) -> std::pin::Pin<&'a mut T> {
    // SAFETY: NIF API calls take live objects; the record is allocated once and never moved.
    unsafe { std::pin::Pin::new_unchecked(&mut *p) }
}

impl ErtsModuleNif {
    /// Link the resource types the load callback opened.
    ///
    /// # Safety
    /// This library is in its final NIF allocation and the caller holds code modification permission.
    // Port of erts/emulator/beam/erl_nif.c:2807 (prepare_opened_rt), OTP-29.1.1.
    pub unsafe fn prepare_opened_rt(&self) {
        crate::resources::prepare_opened_rt(&self.opened_rt_list.lock().unwrap(), self);
    }

    /// Acquire `lib->load_mtx` while using `lib->finish`.
    ///
    /// # Safety
    /// The caller must borrow the library at its permanent address.
    // Port of erts/emulator/beam/erl_nif.c:5288-5291 (release_beam_stubs), OTP-29.1.1.
    pub unsafe fn lock_load(&self) -> arinsal_alloc::ethread::EthrMutexGuard<'_> {
        // SAFETY: the library has reached its permanent address, which keeps the mutex pinned.
        unsafe { std::pin::Pin::new_unchecked(&self.load_mtx) }.lock()
    }

    /// Switch taken-over types to the new callbacks. The caller holds the write lock of
    /// `erts_nif_call_tab_lock`.
    // Port of erts/emulator/beam/erl_nif.c:2848 (commit_opened_rt), OTP-29.1.1.
    pub fn commit_opened_rt(&self) {
        crate::resources::commit_opened_rt(&self.opened_rt_list.lock().unwrap());
    }

    /// Let callbacks be called directly again and drop the opened list.
    // Port of erts/emulator/beam/erl_nif.c:2865 (cleanup_opened_rt), OTP-29.1.1.
    pub fn cleanup_opened_rt(&self) {
        let opened = std::mem::take(&mut *self.opened_rt_list.lock().unwrap());
        crate::resources::cleanup_opened_rt(opened);
    }

    /// Set or clear `ERTS_MOD_NIF_FLG_LOADING` around a load or upgrade.
    ///
    /// # Safety
    /// The library has not been published and the caller owns its load operation.
    pub unsafe fn set_loading(&self, loading: bool) {
        // SAFETY: the loading thread owns the options until publication.
        let flags = unsafe { &mut (*self.options.get()).flags };
        if loading {
            *flags |= ERTS_MOD_NIF_FLG_LOADING;
        } else {
            *flags &= !ERTS_MOD_NIF_FLG_LOADING;
        }
    }
}

// These are direct references to code_ix.c/erl_process.c functions in the emulator.
type AuxFn = arinsal_drv::misc_aux_work::ErtsMiscAuxWorkFunction;
unsafe extern "Rust" {
    safe fn erts_try_seize_code_mod_permission_aux(func: AuxFn, arg: usize) -> bool;
    safe fn erts_release_code_mod_permission();
    safe fn erts_no_schedulers() -> usize;
}

/// Signature of `erts_try_seize_code_mod_permission_aux`.
pub type ErtsTrySeizeCodeModPermissionAuxFn = fn(AuxFn, usize) -> bool;
/// Signature of `erts_release_code_mod_permission`.
pub type ErtsReleaseCodeModPermissionFn = fn();
/// Signature of `erts_no_schedulers`.
pub type ErtsNoSchedulersFn = fn() -> usize;
const _: ErtsTrySeizeCodeModPermissionAuxFn = erts_try_seize_code_mod_permission_aux;
const _: ErtsReleaseCodeModPermissionFn = erts_release_code_mod_permission;
const _: ErtsNoSchedulersFn = erts_no_schedulers;

impl ErtsModuleNif {
    /// Release one reference from the module instance, load finisher or native code.
    ///
    /// # Safety
    /// The caller transfers one live `refc` reference and cannot borrow through it afterwards.
    // Port of erts/emulator/beam/erl_nif.c:2528-2535 (deref_nifmod), OTP-29.1.1.
    pub unsafe fn deref_nifmod(lib: *mut Self) {
        // SAFETY: the caller holds one live reference which this operation consumes.
        let last = unsafe { (*lib).refc.fetch_sub(1, Ordering::Relaxed) == 1 };
        if last {
            // SAFETY: no other reference can access the library after the last decrement.
            unsafe {
                debug_assert!((*lib).handle.load(Ordering::Relaxed).is_null());
                debug_assert!((*lib).erts_nif_get_module().is_null());
                free_lib(lib);
            }
        }
    }

    /// Release one reference to native code and schedule its close when it is the last.
    ///
    /// # Safety
    /// The caller transfers one live `dynlib_refc` reference.
    // Port of erts/emulator/beam/erl_nif.c:2624-2628,3365-3366,5369-5370, OTP-29.1.1.
    pub unsafe fn deref_dynlib(lib: *mut Self) {
        // SAFETY: native code retains the structure until really_close_dynlib.
        let last = unsafe { (*lib).dynlib_refc.fetch_sub(1, Ordering::Relaxed) == 1 };
        if last {
            close_dynlib(lib);
        }
    }

    /// Free an unpublished library after load or upgrade failed.
    ///
    /// # Safety
    /// The caller owns the allocation and has already removed any pending stubs and resources.
    // Port of erts/emulator/beam/erl_nif.c:5019-5031 (erts_load_nif error), OTP-29.1.1.
    pub unsafe fn abort_load(lib: *mut Self) {
        // SAFETY: the unpublished allocation belongs to the failing load alone.
        let handle = unsafe { (*lib).take_handle() };
        // SAFETY: the allocation has no published references.
        unsafe { free_lib(lib) };
        drop(handle);
    }

    // Port of erts/emulator/beam/erl_nif.c (erts_load_nif error cleanup), OTP-29.1.1.
    fn take_handle(&self) -> DdllHandle {
        DdllHandle(self.handle.swap(ptr::null_mut(), Ordering::Relaxed))
    }
}

impl Drop for ErtsModuleNif {
    fn drop(&mut self) {
        drop(self.take_handle());
    }
}

type DdllErrorHandler = unsafe extern "C" fn(*mut c_void, *const c_char);

// Port of erts/emulator/beam/erl_nif.c (enif_dlopen), OTP-29.1.1.
#[unsafe(no_mangle)]
extern "C" fn enif_dlopen(
    library: *const c_char,
    err_handler: Option<DdllErrorHandler>,
    err_arg: *mut c_void,
) -> *mut c_void {
    let mut err = ddll::ErtsSysDdllError::default();
    let mut handle = ptr::null_mut();
    let mut init = ptr::null_mut();
    // SAFETY: the C caller supplies a terminated path and a valid callback and context,
    // if present. DDLL uses a private diagnostic and the opened reference keeps init live.
    unsafe {
        if ddll::erts_sys_ddll_open(cstr(library).to_bytes(), &mut handle, Some(&mut err))
            == ERL_DE_NO_ERROR
        {
            if ddll::erts_sys_ddll_load_nif_init(handle, &mut init, &mut err) == ERL_DE_NO_ERROR {
                ddll::erts_sys_ddll_call_init(init);
            }
        } else if let Some(handler) = err_handler {
            handler(err_arg, err.text().map_or(ptr::null(), CStr::as_ptr));
        }
    }
    handle
}

// Port of erts/emulator/beam/erl_nif.c (enif_dlsym), OTP-29.1.1.
#[unsafe(no_mangle)]
extern "C" fn enif_dlsym(
    handle: *mut c_void,
    symbol: *const c_char,
    err_handler: Option<DdllErrorHandler>,
    err_arg: *mut c_void,
) -> *mut c_void {
    let mut err = ddll::ErtsSysDdllError::default();
    let mut address = ptr::null_mut();
    // SAFETY: the caller keeps the handle live, passes a terminated name, and supplies
    // a valid callback and context if present. The descriptor lives through the callback.
    unsafe {
        if ddll::erts_sys_ddll_sym2(handle, cstr(symbol), &mut address, Some(&mut err))
            != ERL_DE_NO_ERROR
            && let Some(handler) = err_handler
        {
            handler(err_arg, err.text().map_or(ptr::null(), CStr::as_ptr));
        }
    }
    address
}

pub(crate) fn retain_exports() {
    std::hint::black_box([enif_dlopen as *const (), enif_dlsym as *const ()]);
}

// Port of erts/emulator/beam/erl_nif.c (erts_load_nif), OTP-29.1.1.
pub(crate) fn open_nif_library(path: &[u8]) -> Result<DdllHandle, NifError> {
    let mut handle = ptr::null_mut();
    let mut err = ddll::ErtsSysDdllError::default();
    // SAFETY: this load owns its diagnostic and does not access the driver's error table.
    let status = unsafe { ddll::erts_sys_ddll_open(path, &mut handle, Some(&mut err)) };
    if status != ERL_DE_NO_ERROR {
        return Err(NifError::Link(err));
    }
    Ok(DdllHandle(handle))
}

pub(crate) fn open_nif_library_noext(path: &Path) -> Result<DdllHandle, NifError> {
    let path = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| NifError::BadLibrary("library path contains a NUL byte".into()))?;
    let mut handle = ptr::null_mut();
    let mut err = ddll::ErtsSysDdllError::default();
    // SAFETY: this load owns its diagnostic and does not access the driver's error table.
    let status = unsafe { ddll::erts_sys_ddll_open_noext(&path, &mut handle, Some(&mut err)) };
    if status != ERL_DE_NO_ERROR {
        return Err(NifError::Link(err));
    }
    Ok(DdllHandle(handle))
}

// Port of erts/emulator/beam/erl_nif.c (erts_load_nif), OTP-29.1.1.
pub(crate) fn load_nif_init(handle: &DdllHandle) -> Result<*mut c_void, NifError> {
    let mut init = ptr::null_mut();
    let mut err = ddll::ErtsSysDdllError::default();
    // SAFETY: the owner keeps the library open through both symbol lookups.
    let status = unsafe { ddll::erts_sys_ddll_load_nif_init(handle.0, &mut init, &mut err) };
    if status != ERL_DE_NO_ERROR {
        return Err(NifError::MissingInit(err));
    }
    debug_assert!(!init.is_null());
    Ok(init)
}

// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_call_nif_init), OTP-29.1.1.
pub(crate) fn call_nif_init(init: &NifInitFunc<'_>) -> *const ErlNifEntry {
    // SAFETY: the initializer has the NIF ABI and its library is owned by init.
    unsafe { ddll::erts_sys_ddll_call_init(init.init) }.cast()
}

// Port of erts/emulator/beam/erl_nif.c (erts_load_nif error, really_close_dynlib), OTP-29.1.1.
pub(crate) fn close_dynlib_handle(handle: *mut c_void) {
    if !handle.is_null() {
        // SAFETY: the caller transfers a live reference and no code relies on it after close.
        unsafe { ddll::erts_sys_ddll_close2(handle, None, None) };
    }
}

// Port of erts/emulator/beam/erl_nif.c:2533 (deref_nifmod), OTP-29.1.1.
unsafe fn free_lib(lib: *mut ErtsModuleNif) {
    // SAFETY: only the last owner or failing loader calls this. The NIF allocation starts
    // with ErtsModuleNif and any tail has no Rust destructor.
    unsafe { ptr::drop_in_place(lib) };
    erts_free(ErtsAlcType::NIF, NonNull::new(lib).unwrap().cast());
}

// Port of erts/emulator/beam/erl_nif.c:2620-2629 (steal_resource_type), OTP-29.1.1.
pub(crate) fn steal_resource_type(lib: *mut ErtsModuleNif, callbacks: bool) {
    // SAFETY: a committed type holds one structure reference and, when it has callbacks,
    // one native code reference. Takeover or destruction releases them exactly once.
    unsafe {
        if callbacks {
            ErtsModuleNif::deref_dynlib(lib);
        }
        ErtsModuleNif::deref_nifmod(lib);
    }
}

// Port of erts/emulator/beam/erl_nif.c:2542-2557 (close_dynlib), OTP-29.1.1.
fn close_dynlib(lib: *mut ErtsModuleNif) {
    let sched_id = arinsal_erts_process::erts_get_scheduler_id().max(1);
    // SAFETY: the native-code reference keeps lib live until really_close_dynlib,
    // and only the last dynlib_refc release may uninstall the on-halt callback.
    unsafe {
        (*lib).uninstall_on_halt_callback();
        arinsal_drv::misc_aux_work::erts_schedule_misc_aux_work(
            sched_id,
            close_dynlib_aux,
            lib.cast(),
        );
    }
}

// Port of erts/emulator/beam/erl_nif.c:2559-2586 (close_dynlib_aux), OTP-29.1.1.
unsafe fn close_dynlib_aux(data: *mut c_void) {
    if !erts_try_seize_code_mod_permission_aux(close_dynlib_aux, data.expose_provenance()) {
        return;
    }
    // SAFETY: native code retains lib until the last unload job completes.
    let lib = unsafe { &*data.cast::<ErtsModuleNif>() };
    if on_unload_thread(lib).is_none() {
        really_close_dynlib(data.cast());
        return;
    }
    let schedulers = erts_no_schedulers();
    lib.unload_thr_counter
        .store(schedulers as isize, Ordering::Relaxed);
    // SAFETY: the counter includes all queued invocations before the first can run.
    unsafe {
        arinsal_drv::misc_aux_work::erts_schedule_multi_misc_aux_work(
            false,
            1,
            schedulers,
            call_on_unload_thr,
            data,
        );
    }
}

// Port of erts/emulator/beam/erl_nif.c:2588-2599 (call_on_unload_thr), OTP-29.1.1.
unsafe fn call_on_unload_thr(data: *mut c_void) {
    // SAFETY: this invocation is included in unload_thr_counter, which keeps lib live.
    let lib = unsafe { &*data.cast::<ErtsModuleNif>() };
    on_unload_thread(lib).expect("scheduled unload thread callback")(lib.priv_data());
    if lib.unload_thr_counter.fetch_sub(1, Ordering::Relaxed) == 1 {
        really_close_dynlib(data.cast());
    }
}

// Port of erts/emulator/beam/erl_nif.c:2602-2618 (really_close_dynlib), OTP-29.1.1.
fn really_close_dynlib(lib: *mut ErtsModuleNif) {
    // SAFETY: code modification permission is seized by close_dynlib_aux and the
    // last unload job owns the handle and the native code's structure reference.
    unsafe {
        (*lib).call_unload();
        close_dynlib_handle((*lib).handle.load(Ordering::Relaxed));
        (*lib).handle.store(ptr::null_mut(), Ordering::Relaxed);
        erts_release_code_mod_permission();
        ErtsModuleNif::deref_nifmod(lib);
    }
}

type NifOptionCallback = extern "C" fn(*mut c_void);

unsafe extern "C" {
    fn enif_option_callback(args: *mut c_void) -> Option<NifOptionCallback>;
}

const ERL_NIF_OPT_DELAY_HALT: c_int = 1;
const ERL_NIF_OPT_ON_HALT: c_int = 2;
const ERL_NIF_OPT_ON_UNLOAD_THREAD: c_int = 3;

// Port of erts/emulator/beam/erl_nif.c (enif_set_option), OTP-29.1.1.
#[unsafe(no_mangle)]
extern "C" fn enif_set_option_v(env: *const ErlNifEnv, option: c_int, args: *mut c_void) -> c_int {
    // SAFETY: the C entry point supplies a live environment or NULL.
    let Some(lib) = (unsafe { env.as_ref() }).and_then(ErlNifEnv::module_nif) else {
        return libc::EINVAL;
    };
    if option_flags(lib) & ERTS_MOD_NIF_FLG_LOADING == 0 {
        return libc::EINVAL;
    }

    // SAFETY: only the load or upgrade callback can mutate its unpublished library's options.
    let options = unsafe { &mut *lib.options.get() };
    match option {
        ERL_NIF_OPT_DELAY_HALT if options.flags & ERTS_MOD_NIF_FLG_DELAY_HALT == 0 => {
            options.flags |= ERTS_MOD_NIF_FLG_DELAY_HALT;
        }
        ERL_NIF_OPT_ON_HALT if options.flags & ERTS_MOD_NIF_FLG_ON_HALT == 0 => {
            // SAFETY: the variadic ABI for this option supplies an ErlNifOnHaltCallback pointer.
            let Some(callback) = (unsafe { enif_option_callback(args) }) else {
                return libc::EINVAL;
            };
            debug_assert!(options.on_halt.callback.is_none());
            options.on_halt.callback = Some(callback);
            options.flags |= ERTS_MOD_NIF_FLG_ON_HALT;
        }
        ERL_NIF_OPT_ON_UNLOAD_THREAD if options.on_unload_thread.is_none() => {
            // SAFETY: the variadic ABI supplies the unload callback of the same signature.
            let Some(callback) = (unsafe { enif_option_callback(args) }) else {
                return libc::EINVAL;
            };
            options.on_unload_thread = Some(callback);
        }
        _ => return libc::EINVAL,
    }
    0
}

pub(crate) fn option_flags(lib: &ErtsModuleNif) -> c_int {
    // SAFETY: flags are read by the loading thread or after publication, when they are immutable.
    unsafe { (*lib.options.get()).flags }
}

pub(crate) fn on_unload_thread(lib: &ErtsModuleNif) -> Option<extern "C" fn(*mut c_void)> {
    // SAFETY: the unload callback is immutable after publication.
    unsafe { (*lib.options.get()).on_unload_thread }
}

struct OnHaltRequests(*mut ErtsNifOnHaltData);

// SAFETY: each link belongs to a library kept live from install to uninstall, and cross-thread
// access to the list and its links is serialized by ON_HALT_MTX.
unsafe impl Send for OnHaltRequests {}

// Port of erts/emulator/beam/erl_nif.c (on_halt_mtx, on_halt_requests), OTP-29.1.1.
static ON_HALT_MTX: Mutex<OnHaltRequests> = Mutex::new(OnHaltRequests(ptr::null_mut()));

fn on_halt_node(lib: &ErtsModuleNif) -> *mut ErtsNifOnHaltData {
    let lib = ptr::from_ref(lib);
    // SAFETY: the lib is live. Keep the allocation's provenance for the container lookup.
    unsafe { &raw mut (*std::cell::UnsafeCell::raw_get(&raw const (*lib).options)).on_halt }
}

impl ErtsModuleNif {
    /// Link the callback of a successfully loaded library, if it registered one.
    ///
    /// # Safety
    /// Call once after the load callback succeeds. The library must stay live and fixed in
    /// memory with its native code loaded until `uninstall_on_halt_callback` returns.
    // Port of erts/emulator/beam/erl_nif.c:5647-5658 (install_on_halt_callback), OTP-29.1.1.
    pub unsafe fn install_on_halt_callback(&self) {
        if option_flags(self) & ERTS_MOD_NIF_FLG_ON_HALT == 0 {
            return;
        }
        let mut requests = ON_HALT_MTX.lock().unwrap();
        let node = on_halt_node(self);
        // SAFETY: the caller keeps the new node alive, as other linked libraries do.
        // ON_HALT_MTX exclusively protects all the links.
        unsafe {
            debug_assert!((*node).callback.is_some());
            (*node).next = requests.0;
            (*node).prev = ptr::null_mut();
            if !requests.0.is_null() {
                (*requests.0).prev = node;
            }
        }
        requests.0 = node;
    }

    /// Unlink this library's callback before closing its dynamic library.
    ///
    /// # Safety
    /// Call once, following `install_on_halt_callback`, before unloading or freeing the library.
    // Port of erts/emulator/beam/erl_nif.c:5661-5684 (uninstall_on_halt_callback), OTP-29.1.1.
    pub unsafe fn uninstall_on_halt_callback(&self) {
        if option_flags(self) & ERTS_MOD_NIF_FLG_ON_HALT == 0 {
            return;
        }
        let mut requests = ON_HALT_MTX.lock().unwrap();
        let node = on_halt_node(self);
        // SAFETY: this installed node and its neighbors are live, and ON_HALT_MTX protects
        // their links even after the list head is cleared by erts_nif_execute_on_halt.
        unsafe {
            (*node).callback = None;
            let prev = (*node).prev;
            let next = (*node).next;
            if !prev.is_null() {
                debug_assert_ne!(requests.0, node);
                (*prev).next = next;
            } else if requests.0 == node {
                requests.0 = next;
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
        }
    }
}

/// Run the registered on-halt callbacks in list order under the on-halt lock.
// Port of erts/emulator/beam/erl_nif.c:5566-5578 (erts_nif_execute_on_halt), OTP-29.1.1.
pub fn erts_nif_execute_on_halt() {
    let mut requests = ON_HALT_MTX.lock().unwrap();
    let mut node = requests.0;
    while !node.is_null() {
        const OFFSET: usize = std::mem::offset_of!(ErtsModuleNif, options)
            + std::mem::offset_of!(EnvOptions, on_halt);
        // SAFETY: nodes are embedded in live libraries, which cannot unlink or unload
        // until the locked traversal ends.
        unsafe {
            let lib = &*node.byte_sub(OFFSET).cast::<ErtsModuleNif>();
            (*node).callback.expect("linked on-halt callback")(lib.priv_data());
            node = (*node).next;
        }
    }
    requests.0 = ptr::null_mut();
}

pub(crate) fn pre_nif_standalone(
    lib: &ErtsModuleNif,
    proc: &mut arinsal_term::ProcessHeap,
) -> ErlNifEnv {
    // SAFETY: the standalone caller keeps this heap and library alive and exclusive for the call.
    unsafe { ErlNifEnv::from_process(std::ptr::from_mut(proc), lib, std::ptr::null()) }
}

impl ErtsModuleNif {
    /// Invoke a function of this library in its live NIF environment.
    ///
    /// # Safety
    /// The callback accepts this env and the argv pointer has argc live terms.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp (beam_jit_call_nif), OTP-29.1.1.
    pub unsafe fn call(
        &self,
        env: *mut ErlNifEnv,
        fptr: crate::NifFn,
        args: (*const Term, usize),
    ) -> Term {
        call_fptr(env, fptr, args)
    }
}

/// `(*fp)(&env, argc, argv)`.
pub(crate) fn call_fptr(
    env: *mut ErlNifEnv,
    fptr: crate::NifFn,
    (argv, argc): (*const Term, usize),
) -> Term {
    // SAFETY: the owner keeps the callback, environment and argc argument terms live.
    unsafe { fptr(env, argc as c_int, argv) }
}

pub(crate) fn call_unload(func: crate::NifUnloadFn, env: &mut ErlNifEnv, data: *mut c_void) {
    // SAFETY: the library is still open and the phony process lives through the callback.
    unsafe { func(env, data) }
}

pub(crate) fn load_standalone(
    image: NifImage,
    old: Option<&ErtsModuleNif>,
    term: Term,
) -> Result<NifLibrary, NifError> {
    let bytes = size_of::<ErtsModuleNif>();
    let ptr = erts_alloc_fnf(ErtsAlcType::NIF, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::NIF, bytes))
        .cast::<ErtsModuleNif>();
    let mut lib = image.create_lib(ptr::null());
    for function in &mut lib.functions {
        function.standalone = ptr.as_ptr();
    }
    // SAFETY: this is a fresh NIF allocation with the size and alignment of ErtsModuleNif.
    unsafe { ptr.as_ptr().write(lib) };
    // SAFETY: the two initial references retain the allocation through its load callback.
    let lib = unsafe { ptr.as_ref() };
    if let Err(error) = load_standalone_callbacks(lib, old, term) {
        lib.rollback_resource_types();
        // SAFETY: the callback failed before publication, and opened types were rolled back.
        unsafe { ErtsModuleNif::abort_load(ptr.as_ptr()) };
        return Err(error);
    }
    // SAFETY: the callback succeeded and the allocation is fixed until it is unlinked.
    unsafe { lib.install_on_halt_callback() };
    Ok(NifLibrary(ptr))
}

fn load_standalone_callbacks(
    lib: &ErtsModuleNif,
    old: Option<&ErtsModuleNif>,
    term: Term,
) -> Result<(), NifError> {
    let mut message = NifMessageEnv::with_module(lib, std::ptr::null());
    // SAFETY: the new library is exclusively owned by its standalone caller until publication.
    unsafe { lib.set_loading(true) };
    let result = if let Some(old) = old {
        let callback = lib.upgrade_callback().ok_or(NifError::UpgradeUnsupported)?;
        let saved = old.priv_data();
        // SAFETY: the two libraries, their private-data slots and both term heaps remain live.
        let veto = unsafe {
            callback(
                message.env(),
                lib.priv_data_slot(),
                old.priv_data_slot(),
                term,
            )
        };
        if veto == 0 {
            Ok(())
        } else {
            old.restore_priv_data(saved);
            Err(NifError::UpgradeRejected(veto))
        }
    } else if let Some(callback) = lib.load_callback() {
        // SAFETY: the standalone caller owns the library, phony process and term heap.
        let veto = unsafe { callback(message.env(), lib.priv_data_slot(), term) };
        if veto == 0 {
            Ok(())
        } else {
            Err(NifError::LoadRejected(veto))
        }
    } else {
        Ok(())
    };
    // SAFETY: this library has not been published.
    unsafe { lib.set_loading(false) };
    result
}

// Port of erts/emulator/beam/erl_nif.c (erts_load_nif: prepare_opened_rt, commit_opened_rt under
// the call table lock, cleanup_opened_rt), OTP-29.1.1.
pub(crate) fn commit_standalone_types(lib: &ErtsModuleNif) {
    // SAFETY: the standalone caller keeps this NIF allocation live and owns publication.
    unsafe { lib.prepare_opened_rt() };
    {
        let _tab = crate::resources::erts_nif_call_tab_lock().write();
        lib.commit_opened_rt();
    }
    lib.cleanup_opened_rt();
}

// SAFETY: the standalone owner retains the same immutable and synchronized fields as a
// module instance, and transferring the handle does not move the allocation.
unsafe impl Send for NifLibrary {}
// SAFETY: shared access borrows the library, whose published fields are Sync.
unsafe impl Sync for NifLibrary {}

pub(crate) fn standalone_library(lib: &NifLibrary) -> &ErtsModuleNif {
    // SAFETY: lib owns the standalone instance reference to this fixed NIF allocation.
    unsafe { lib.0.as_ref() }
}

pub(crate) fn standalone_module(function: &NifFunction) -> &ErtsModuleNif {
    // SAFETY: a function with a standalone owner is borrowed from that live library's table.
    unsafe { function.standalone.as_ref() }.expect("a loaded standalone NIF")
}

pub(crate) fn unload_standalone(lib: &mut NifLibrary) {
    lib.unload_resource_types();
    // SAFETY: dropping lib consumes the standalone instance's two references.
    unsafe {
        ErtsModuleNif::deref_dynlib(lib.0.as_ptr());
        ErtsModuleNif::deref_nifmod(lib.0.as_ptr());
    }
}

pub(crate) fn alloc_message_env() -> *mut ErlNifEnv {
    let message = Box::into_raw(Box::new(NifMessageEnv::new()));
    // SAFETY: the message environment has reached its final address in the box.
    unsafe { (*message).env.heap.proc = (&raw mut (*message).phony_proc).cast() };
    message.cast()
}

pub(crate) fn free_message_env(env: *mut ErlNifEnv) {
    if !env.is_null() {
        // SAFETY: enif_alloc_env returned the unique message environment, with env at offset 0.
        unsafe { drop(Box::from_raw(env.cast::<NifMessageEnv>())) };
    }
}

pub(crate) fn clear_message_env(env: *mut ErlNifEnv) {
    let env = deref_mut(env);
    assert!(env.process_pid().is_none());
    env.free_tmp_objs();
    env.heap.proc_mut().clear_nif_message_heap();
    env.heap.cache_env();
}

impl ErlNifEnv {
    /// Set up a callback environment with the process's heap cursors and the library pointer.
    ///
    /// # Safety
    /// The owner and process remain live through the callback, and MAIN protects the process
    /// heap until the callback ends or the environment is bound to the dirty shadow.
    // Port of erts/emulator/beam/erl_nif.c:249-282 (erts_pre_nif), OTP-29.1.1.
    pub unsafe fn from_process(
        proc: *mut arinsal_term::ProcessHeap,
        mod_nif: *const ErtsModuleNif,
        tracee: *const arinsal_term::ProcessHeap,
    ) -> Self {
        // SAFETY: the caller holds MAIN, and the environment retains the original process pointer.
        let heap = unsafe { &*proc };
        Self::new(mod_nif, proc, heap.abi.htop, heap.heap_limit(), tracee)
    }

    /// Fetch `env->mod_nif` for operations that need the enclosing emulator owner.
    ///
    /// # Safety
    /// The environment is live and was initialized by `erts_pre_nif`.
    pub unsafe fn module(env: *const Self) -> *const ErtsModuleNif {
        // SAFETY: env is live, and this place read does not borrow the environment through
        // a reference while the native callback is using its raw pointer.
        unsafe { (&raw const (*env).mod_nif).read() }
    }

    /// Return the process address for VM operations, or null for a phony process or null env.
    ///
    /// # Safety
    /// A non-null environment must be live. Only the emulator can use the returned address
    /// as a full process. Standalone NIF calls can use a heap without the rest of the process.
    pub unsafe fn process(env: *const Self) -> *mut arinsal_term::ProcessHeap {
        if env.is_null() {
            return std::ptr::null_mut();
        }
        let env = deref(env);
        env.process_pid()
            .map_or(std::ptr::null_mut(), |_| env.heap.proc)
    }

    /// Bind the dirty call to the shadow with the heap cursors cached by `erts_pre_nif`.
    ///
    /// # Safety
    ///
    /// The scheduler owns the shadow Process and keeps it live until the environment is flushed.
    /// Its heap fields start at the Process address.
    // Port of erts/emulator/beam/erl_nif.c:453 (erts_call_dirty_nif), OTP-29.1.1.
    pub unsafe fn bind_dirty_shadow(&mut self, shadow: *mut arinsal_term::ProcessHeap) {
        // SAFETY: the scheduler owns the shadow Process and its heap prefix.
        let heap = unsafe { &*shadow };
        debug_assert_eq!(self.heap.hp, heap.abi.htop);
        debug_assert_eq!(self.heap.hp_end, heap.heap_limit());
        self.heap.proc = shadow;
    }
}

/// The NUL-terminated string a NIF passed.
pub(crate) fn cstr<'a>(p: *const c_char) -> &'a CStr {
    // SAFETY: the NIF passes a NUL-terminated string valid for the call.
    unsafe { CStr::from_ptr(p) }
}

/// The `n` elements at `p` that the caller keeps readable for the returned borrow.
pub(crate) fn slice<'a, T>(p: *const T, n: usize) -> &'a [T] {
    if n == 0 {
        return &[];
    }
    // SAFETY: callers pass `n` readable elements that remain live for the returned borrow.
    // `n == 0` is handled above: C NIFs pass NULL with a zero count (`enif_make_list(env, 0)`).
    unsafe { std::slice::from_raw_parts(p, n) }
}

/// Head and tail of a list cell. The term's heap is live throughout the NIF call.
pub(crate) fn cons(t: Term) -> Option<(Term, Term)> {
    Cons::try_from(t).ok().map(Cons::pair)
}

/// Iterator over the cells of a list term. The term's heap is live throughout the NIF call.
pub(crate) fn list_iter(t: Term) -> ListIter {
    // SAFETY: the term's heap stays live and unmoved for the NIF call.
    unsafe { ListIter::new(t) }
}

/// Copy a binary into the byte-aligned NIF buffer reserved by the caller.
// Port of erts/emulator/beam/erl_nif.c (enif_inspect_binary, marshal_iovec_binary),
// OTP-29.1.1.
#[inline]
pub(crate) fn copy_binary_to_buffer(binary: BinRef<'_>, destination: *mut u8) {
    // SAFETY: the caller reserves bit_len / 8 whole bytes in a fresh, disjoint buffer.
    // The view spans the source through the end bit, and an empty copy touches neither base.
    unsafe {
        arinsal_term::raw::copy_binary_to_buffer_raw(
            destination,
            0,
            binary.window().as_ptr(),
            binary.start_bit(),
            binary.bit_len(),
        );
    }
}

/// The `size`/`data`/`ref_bin` fields `enif_inspect_binary` writes.
pub(crate) fn write_inspected_binary(out: *mut crate::ErlNifBinary, data: *mut u8, size: usize) {
    let bin = deref_mut(out);
    bin.size = size;
    bin.data = data;
    bin.ref_bin = std::ptr::null_mut();
}

/// `bin->data = (unsigned char*)&bin->data` for the empty iolist (`[]`) in
/// `enif_inspect_iolist_as_binary` (erl_nif.c:1391-1396).
pub(crate) fn write_empty_iolist_binary(out: *mut crate::ErlNifBinary) {
    // SAFETY: `out` is the caller's live `ErlNifBinary` for this ABI call.
    unsafe {
        (*out).size = 0;
        (*out).data = std::ptr::addr_of_mut!((*out).data).cast();
        (*out).ref_bin = std::ptr::null_mut();
    }
}

/// Whether a static `ErlNifFunc` table contains `name/arity`.
pub(crate) fn entry_has_function(
    funcs: *const crate::ErlNifFunc,
    n: usize,
    name: &str,
    arity: u32,
) -> bool {
    if funcs.is_null() || n == 0 {
        return false;
    }
    // SAFETY: `funcs` is the static `ErlNifFunc` table of this library entry.
    let funcs = unsafe { std::slice::from_raw_parts(funcs, n) };
    funcs.iter().any(|function| {
        if function.name.is_null() {
            return false;
        }
        // SAFETY: each function name is a static C string in the table.
        let function_name = unsafe { CStr::from_ptr(function.name) };
        function_name.to_bytes() == name.as_bytes() && function.arity == arity as c_uint
    })
}

/// The exported C symbols of this file's `enif_*` functions, which dynamically loaded NIF
/// libraries resolve by name. Static NIFs call the Rust items above directly.
// Port of erts/emulator/beam/erl_nif.h (the `enif_*` API of a NIF library), OTP-29.1.1.
mod dyn_export {
    use super::*;
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_resource_binary(
        a0: *mut ErlNifEnv,
        a1: *mut c_void,
        a2: *const c_void,
        a3: usize,
    ) -> Term {
        super::enif_make_resource_binary(a0, a1, a2, a3)
    }
}

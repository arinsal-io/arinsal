//! Checked views of the raw pointers and terms a NIF passes through the C ABI.
//!
//! Each helper holds the one `unsafe` block for its pattern, with the contract of the NIF API
//! as its safety argument, so call sites stay free of repeated blocks.
use crate::ErlNifEnv;
use crate::binref::NifBinary;
use crate::res_monitor::ResourceMonitors;
use crate::resources::{MONITORS_SIZE, Resource};
use arinsal_term::raw::magic_bin::MagicMonitor;
use arinsal_term::{
    BinaryOwner, BinaryRef, ExternalBinary, FloatRef, ListIter, MagicBin, MagicDestructor,
    MagicPayload, MagicRef, Term, TermBuilder, TupleRef, ZeroCountMagicBin,
};
use std::ffi::{CStr, c_char, c_uint, c_void};

// `erl_nif.c` calls these emulator functions through declarations in its headers. The NIF
// crate uses the same link-time contract for the two process-signal operations it owns.
unsafe extern "Rust" {
    fn erts_proc_sig_send_monitor(
        target: Term,
        monitor: crate::res_monitor::ResourceMonitor,
    ) -> Result<(), crate::res_monitor::ResourceMonitor>;
    #[link_name = "erts_proc_sig_send_demonitor"]
    fn c_erts_proc_sig_send_demonitor(target: Term, id: u64);
}

// Unit tests run without a scheduler, so their process demonitor signals have no receiver.
#[cfg(test)]
#[unsafe(no_mangle)]
pub(crate) extern "Rust" fn erts_proc_sig_send_demonitor(_target: Term, _id: u64) {}

/// Send the target half of a resource monitor through the emulator signal path.
pub(crate) fn send_resource_monitor(
    target: Term,
    monitor: crate::res_monitor::ResourceMonitor,
) -> Result<(), crate::res_monitor::ResourceMonitor> {
    // SAFETY: the VM executable defines this symbol with the matching Rust ABI and owns the
    // process signal path, which accepts ownership or returns the rejected target.
    unsafe { erts_proc_sig_send_monitor(target, monitor) }
}

/// Send the demonitor signal through the emulator signal path.
pub(crate) fn send_resource_demonitor(target: Term, id: u64) {
    // SAFETY: the VM executable defines this symbol with the matching Rust ABI and owns the
    // process signal path.
    unsafe { c_erts_proc_sig_send_demonitor(target, id) }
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

/// Port of erts/emulator/beam/erl_nif.c:3206 (`enif_make_resource_binary`), OTP-29.1.1.
/// The NIF raw boundary retains the magic block and uses the C API's external-byte lifetime
/// contract to construct a typed, owner-carrying span.
#[unsafe(no_mangle)]
pub extern "C" fn enif_make_resource_binary(
    e: *mut ErlNifEnv,
    data: *mut c_void,
    bytes: *const c_void,
    size: usize,
) -> Term {
    if bytes.is_null() && size > 0 {
        return crate::terms::enif_make_badarg(e);
    }
    let Some(bin) = with_resource(data, MagicBin::clone) else {
        return crate::terms::enif_make_badarg(e);
    };
    // SAFETY: erl_nif.md's enif_make_resource_binary contract requires the byte span to remain
    // readable and unchanged until this resource's destructor; the resource pointer has a live
    // count held by its C caller, retained by `with_resource` above.
    let Some(bytes) =
        (unsafe { bin.external_data::<crate::resources::Resource>(bytes.cast(), size) })
    else {
        return crate::terms::enif_make_badarg(e);
    };
    let external = ExternalBinary::from_magic_data::<crate::resources::Resource>(bytes);
    // SAFETY: the NIF passes a live environment to this C ABI entry point.
    let env = crate::raw::deref_mut(e);
    TermBuilder::new(&mut env.heap)
        .external_binary(external)
        .unwrap_or_else(|_| crate::terms::enif_make_badarg(e))
}

/// The bytes owned by one NIF `Binary*` handle.
// Port of erts/emulator/beam/erl_nif.c (enif_ioq_peek_head), OTP-29.1.1.
pub(crate) fn nif_binary_data_bytes<'a>(
    binary: &'a NifBinary,
    _: &'a MagicRef,
) -> Option<&'a [u8]> {
    if let NifBinary::Owner(BinaryOwner::Binary(owner)) = binary {
        return owner.payload(0, owner.capacity()?);
    }
    let (data, len) = match binary {
        NifBinary::Owner(BinaryOwner::External(external)) => {
            let range = external.data_range();
            (
                range.start as *const u8,
                range.end.checked_sub(range.start)?,
            )
        }
        NifBinary::Block(block) => (block.data.cast_const(), block.orig_size),
        NifBinary::Owner(BinaryOwner::Binary(_)) => unreachable!(),
    };
    if len == 0 {
        return Some(&[]);
    }
    if data.is_null() {
        return None;
    }
    Some(slice(data, len))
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

/// Makes a weak monitor handle after the corresponding `ErtsResourceMonitors.refc` count was
/// added for `owner`.
pub(crate) fn monitor_ref(owner: &MagicBin, target: Term, id: u64) -> MagicMonitor {
    let resource = owner.downcast_ref::<Resource>().expect("a resource binary");
    let state = resource_monitors(resource).expect("a resource with monitors");
    state.add(target, id);
    // SAFETY: the count just inserted into this payload keeps it live until the target event.
    unsafe { owner.monitor_ref::<Resource>() }.expect("a monitored resource matches its binary")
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

/// Read the pid supplied to `enif_monitor_process` for the duration of the NIF call.
// Port of erts/emulator/beam/erl_nif.c (enif_monitor_process), OTP-29.1.1.
pub(crate) fn resource_monitor_pid(pid: *const Term) -> Option<Term> {
    if pid.is_null() {
        return None;
    }
    // SAFETY: `erl_nif.c` passes a readable `ErlNifPid` for the duration of this call.
    Some(unsafe { *pid })
}

/// Copy the monitor supplied to `enif_demonitor_process` for the duration of the NIF call.
// Port of erts/emulator/beam/erl_nif.c (enif_demonitor_process), OTP-29.1.1.
pub(crate) fn resource_monitor_id(monitor: *const [u8; 32]) -> Option<[u8; 32]> {
    if monitor.is_null() {
        return None;
    }
    // SAFETY: `erl_nif.c` passes a readable `ErlNifMonitor` for the duration of this call.
    Some(unsafe { *monitor })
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

/// Read the process identifier from a live NIF environment.
pub(crate) fn environment_pid(env: *mut ErlNifEnv) -> Option<Term> {
    if env.is_null() {
        return None;
    }
    deref(env).process_pid()
}

/// Whether a live environment carries the process pointer from `erts_pre_nif`.
pub(crate) fn environment_is_process_bound(env: *mut ErlNifEnv) -> bool {
    !env.is_null() && deref(env).is_process_bound()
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
    // SAFETY: the term's heap stays live and unmoved for the NIF call.
    unsafe { t.cons_ref() }
}

/// Iterator over the cells of a list term. The term's heap is live throughout the NIF call.
pub(crate) fn list_iter(t: Term) -> ListIter {
    // SAFETY: the term's heap stays live and unmoved for the NIF call.
    unsafe { ListIter::new(t) }
}

/// View of a bitstring term. The term's heap is live throughout the NIF call.
pub(crate) fn binary_view<'a>(t: Term) -> Option<BinaryRef<'a>> {
    // SAFETY: the term's heap and owner stay live and unmoved for the NIF call.
    unsafe { t.binary_ref() }
}

/// View of a float term. The term's heap is live throughout the NIF call.
pub(crate) fn float_view<'a>(t: Term) -> Option<FloatRef<'a>> {
    // SAFETY: the term's heap stays live and unmoved for the NIF call.
    unsafe { t.float_ref() }
}

/// View of a tuple term. The term's heap is live throughout the NIF call.
pub(crate) fn tuple_view<'a>(t: Term) -> Option<TupleRef<'a>> {
    // SAFETY: the term's heap stays live and unmoved for the NIF call.
    unsafe { t.tuple_ref() }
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

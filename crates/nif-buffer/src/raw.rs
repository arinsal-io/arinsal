//! Raw NIF pointers and the `buffer_data_t` resource payload.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c, OTP-29.1.1.

use std::ffi::{c_char, c_int, c_void};
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::AtomicU32;

use arinsal_nif::{
    ERL_NIF_IOQ_NORMAL, ErlNifBinary, ErlNifEnv, ErlNifIOQueue, ErlNifIOVec, SysIOVec,
};
use arinsal_term::Term;

const ACCUMULATOR_SIZE: usize = 2 << 10;

/// `buffer_data_t`, stored directly in the resource allocation.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:58-70 (buffer_data_t), OTP-29.1.1.
#[repr(C)]
pub(crate) struct BufferData {
    accumulator: ErlNifBinary,
    accumulated_bytes: usize,
    accumulator_present: c_int,
    queue: *mut ErlNifIOQueue,
    external_lock: AtomicU32,
}

/// A borrowed view of `ErlNifIOVec` during the callback that inspected it.
pub(crate) struct Iovec<'a> {
    pointer: *mut ErlNifIOVec,
    _storage: std::marker::PhantomData<&'a mut ErlNifIOVec>,
}

unsafe extern "C" {
    fn memchr(memory: *const c_void, byte: c_int, size: usize) -> *mut c_void;
    // VM-hosted NIF symbols (defined in arinsal_vm, which depends on this crate).
    #[link_name = "enif_thread_type"]
    fn c_enif_thread_type() -> c_int;
}

#[cfg(not(test))]
unsafe extern "C" {
    #[link_name = "enif_schedule_nif"]
    fn c_enif_schedule_nif(
        env: *mut c_void,
        function_name: *const c_char,
        flags: c_int,
        function: Option<arinsal_nif::NifFn>,
        argc: c_int,
        argv: *const Term,
    ) -> Term;
}

/// `argv[0..argc]` of a NIF callback.
pub(crate) fn args<'a>(argc: c_int, argv: *const Term) -> Option<&'a [Term]> {
    let len = usize::try_from(argc).ok()?;
    if len == 0 {
        return Some(&[]);
    }
    if argv.is_null() {
        return None;
    }
    // SAFETY: `argc` is the live argument-register count supplied by the NIF call path.
    Some(unsafe { std::slice::from_raw_parts(argv, len) })
}

/// A newly allocated buffer resource with a normal I/O queue.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:252-276 (new_nif), OTP-29.1.1.
pub(crate) fn new_buffer(resource_type: *mut c_void) -> *mut BufferData {
    let buffer = arinsal_nif::enif_alloc_resource(resource_type, size_of::<BufferData>())
        .cast::<BufferData>();
    if buffer.is_null() {
        return buffer;
    }
    let queue = arinsal_nif::enif_ioq_create(ERL_NIF_IOQ_NORMAL);
    // SAFETY: the resource allocation has aligned, unused storage for `BufferData`.
    unsafe {
        buffer.write(BufferData {
            accumulator: ErlNifBinary::default(),
            accumulated_bytes: 0,
            accumulator_present: 0,
            queue,
            external_lock: AtomicU32::new(0),
        })
    };
    buffer
}

pub(crate) fn queue_is_null(buffer: *mut BufferData) -> bool {
    // SAFETY: `buffer` is the resource payload returned by `new_buffer`.
    unsafe { (*buffer).queue.is_null() }
}

/// The resource destructor releases its accumulator and queue.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:146-154 (gc_buffer), OTP-29.1.1.
pub(crate) extern "C" fn gc_buffer(_env: *mut ErlNifEnv, data: *mut c_void) {
    let buffer = data.cast::<BufferData>();
    // SAFETY: `gc_buffer` is called once for a resource payload initialized by `new_buffer`.
    let (has_acc, acc, queue) = unsafe {
        (
            (*buffer).accumulator_present != 0,
            ptr::addr_of_mut!((*buffer).accumulator),
            (*buffer).queue,
        )
    };
    if has_acc {
        arinsal_nif::enif_release_binary(acc);
    }
    arinsal_nif::enif_ioq_destroy(queue);
}

/// Resolve a `gc_buffer` resource term.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:156-158 (get_buffer_data), OTP-29.1.1.
pub(crate) fn get_buffer(
    env: *mut ErlNifEnv,
    term: Term,
    resource_type: *mut c_void,
) -> Option<*mut BufferData> {
    let mut buffer = ptr::null_mut();
    (arinsal_nif::enif_get_resource(env, term, resource_type, &mut buffer) != 0)
        .then_some(buffer.cast())
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:278-300 (size_nif), OTP-29.1.1.
pub(crate) fn buffer_size(buffer: *mut BufferData) -> usize {
    // SAFETY: the resource payload stays alive for the duration of its NIF callback.
    let (queue, acc_bytes) = unsafe { ((*buffer).queue, (*buffer).accumulated_bytes) };
    arinsal_nif::enif_ioq_size(queue) + acc_bytes
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:302-334, 390-413 (copying_read_nif, skip_nif), OTP-29.1.1.
pub(crate) fn queue_size(buffer: *mut BufferData) -> usize {
    // SAFETY: the resource payload stays alive for the duration of its NIF callback.
    let queue = unsafe { (*buffer).queue };
    arinsal_nif::enif_ioq_size(queue)
}

/// `enif_inspect_iovec` with the same stack vector and 64-element window as `write_nif`.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:336-364 (write_nif), OTP-29.1.1.
pub(crate) fn with_iovec<R>(
    env: *mut ErlNifEnv,
    list: Term,
    function: impl FnOnce(&Iovec<'_>, Term) -> R,
) -> Option<R> {
    let mut storage = ErlNifIOVec::prealloc();
    let mut pointer = &mut storage as *mut ErlNifIOVec;
    let mut tail = Term::NIL;
    if arinsal_nif::enif_inspect_iovec(env, 64, list, &mut tail, &mut pointer) == 0 {
        return None;
    }
    let iovec = Iovec {
        pointer,
        _storage: std::marker::PhantomData,
    };
    Some(function(&iovec, tail))
}

impl Iovec<'_> {
    fn size(&self) -> usize {
        // SAFETY: `with_iovec` borrows a live iovec from the current NIF environment.
        unsafe { (*self.pointer).size }
    }

    fn copy_to(&self, destination: *mut u8, offset: usize, size: usize) {
        // SAFETY: `with_iovec` keeps this vector and its inspected binary owners alive.
        unsafe {
            copy_from_iovec(
                (*self.pointer).iov,
                (*self.pointer).iovcnt,
                0,
                0,
                size,
                destination.add(offset),
            )
        }
    }

    fn pointer(&self) -> *mut ErlNifIOVec {
        self.pointer
    }
}

/// Transfer pending small writes into the queue.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:204-220 (enqueue_write_accumulator), OTP-29.1.1.
pub(crate) fn enqueue_write_accumulator(buffer: *mut BufferData) -> bool {
    // SAFETY: prim_buffer operations are thread-unsafe in OTP; callers serialize shared-buffer
    // access with the exported lock, and the payload remains owned by the resource.
    enqueue_write_accumulator_ref(unsafe { &mut *buffer })
}

fn enqueue_write_accumulator_ref(data: &mut BufferData) -> bool {
    if data.accumulator_present != 0 && data.accumulated_bytes > 0 {
        if arinsal_nif::enif_realloc_binary(&mut data.accumulator, data.accumulated_bytes) == 0
            || arinsal_nif::enif_ioq_enq_binary(data.queue, &mut data.accumulator, 0) == 0
        {
            return false;
        }
        data.accumulator_present = 0;
        data.accumulated_bytes = 0;
    }
    true
}

/// Coalesce a small iovec into the 2 KiB accumulator.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:222-248 (combine_small_writes), OTP-29.1.1.
pub(crate) fn combine_small_writes(buffer: *mut BufferData, iovec: &Iovec<'_>) -> bool {
    let size = iovec.size();
    // SAFETY: prim_buffer operations are thread-unsafe in OTP; callers serialize shared-buffer
    // access with the exported lock, and the iovec remains live for the callback.
    let data = unsafe { &mut *buffer };
    if data.accumulated_bytes.wrapping_add(size) >= ACCUMULATOR_SIZE
        && (size >= ACCUMULATOR_SIZE / 2 || !enqueue_write_accumulator_ref(data))
    {
        return false;
    }
    if data.accumulator_present == 0 {
        if arinsal_nif::enif_alloc_binary(ACCUMULATOR_SIZE, &mut data.accumulator) == 0 {
            return false;
        }
        data.accumulator_present = 1;
    }
    iovec.copy_to(data.accumulator.data, data.accumulated_bytes, size);
    data.accumulated_bytes = data.accumulated_bytes.wrapping_add(size);
    true
}

pub(crate) fn enqueue_iovec(buffer: *mut BufferData, iovec: &Iovec<'_>) -> bool {
    // SAFETY: the queue belongs to the live resource.
    let queue = unsafe { (*buffer).queue };
    arinsal_nif::enif_ioq_enqv(queue, iovec.pointer(), 0) != 0
}

/// Copy bytes from the queue without creating a slice that outlives the NIF call.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:162-202 (copy_from_iovec, copy_from_queue), OTP-29.1.1.
pub(crate) fn copy_from_queue(
    buffer: *mut BufferData,
    queue_skip: c_int,
    byte_skip: usize,
    size: usize,
    destination: *mut u8,
) {
    // SAFETY: the queue belongs to the live resource.
    let queue = unsafe { (*buffer).queue };
    let mut queue_length = 0;
    let queued_data = arinsal_nif::enif_ioq_peek(queue, &mut queue_length);
    debug_assert!(queue_skip < queue_length);
    // SAFETY: size was checked against the queue; its live entries cover the requested span.
    unsafe {
        copy_from_iovec(
            queued_data,
            queue_length,
            queue_skip,
            byte_skip,
            size,
            destination,
        );
    }
}

/// # Safety
/// `iovec` must contain `vec_len` readable entries spanning `size` bytes after the skip.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:162-189 (copy_from_iovec), OTP-29.1.1.
unsafe fn copy_from_iovec(
    iovec: *mut SysIOVec,
    vec_len: c_int,
    vec_skip: c_int,
    byte_skip: usize,
    size: usize,
    destination: *mut u8,
) {
    let mut skip_offset = byte_skip;
    let mut vec_index = vec_skip;
    let mut bytes_copied = 0;
    while bytes_copied < size {
        debug_assert!(vec_index < vec_len);
        // SAFETY: the queue/iovec owns `vec_len` entries and the loop bounds the index.
        let entry = unsafe { &*iovec.offset(isize::try_from(vec_index).unwrap()) };
        let block_start = entry.iov_base.cast::<u8>();
        let copy_size = (size - bytes_copied).min(entry.iov_len - skip_offset);
        // SAFETY: the source is a live iovec segment and the output binary holds `size` bytes.
        unsafe {
            ptr::copy_nonoverlapping(
                block_start.add(skip_offset),
                destination.add(bytes_copied),
                copy_size,
            )
        };
        bytes_copied += copy_size;
        skip_offset = 0;
        vec_index += 1;
    }
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:302-334 (copying_read_nif), OTP-29.1.1.
pub(crate) fn new_binary(env: *mut ErlNifEnv, size: usize) -> (Term, *mut u8) {
    let mut term = Term::NON_VALUE;
    let data = arinsal_nif::enif_make_new_binary(env, size, &mut term);
    (term, data)
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:302-334, 390-413 (copying_read_nif, skip_nif), OTP-29.1.1.
pub(crate) fn dequeue(buffer: *mut BufferData, size: usize) {
    // SAFETY: the queue belongs to the live resource.
    let queue = unsafe { (*buffer).queue };
    arinsal_nif::enif_ioq_deq(queue, size, ptr::null_mut());
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:366-388 (peek_head_nif), OTP-29.1.1.
pub(crate) fn peek_head(env: *mut ErlNifEnv, buffer: *mut BufferData) -> Option<Term> {
    // SAFETY: the queue belongs to the live resource.
    let queue = unsafe { (*buffer).queue };
    let mut result = Term::NON_VALUE;
    (arinsal_nif::enif_ioq_peek_head(env, queue, ptr::null_mut(), &mut result) != 0)
        .then_some(result)
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:415-485 (find_nif), OTP-29.1.1.
pub(crate) fn find_byte(buffer: *mut BufferData, byte: u8) -> Option<u64> {
    // SAFETY: the queue belongs to the live resource.
    let queue = unsafe { (*buffer).queue };
    let mut queue_length = 0;
    let queued_data = arinsal_nif::enif_ioq_peek(queue, &mut queue_length);
    let mut queue_index = 0;
    let mut search_offset = 0;
    while queue_index < queue_length {
        // SAFETY: `queued_data` holds `queue_length` live iovec segments for this NIF call.
        let entry = unsafe { &*queued_data.offset(isize::try_from(queue_index).ok()?) };
        // SAFETY: `entry.iov_base` points to `entry.iov_len` readable bytes.
        let needle_address = unsafe { memchr(entry.iov_base, c_int::from(byte), entry.iov_len) };
        if !needle_address.is_null() {
            return Some(
                search_offset + (needle_address as usize - entry.iov_base as usize) as u64,
            );
        }
        search_offset += entry.iov_len as u64;
        queue_index += 1;
    }
    None
}

pub(crate) fn thread_type() -> c_int {
    // SAFETY: `enif_thread_type` takes no pointers and is safe for any NIF thread.
    unsafe { c_enif_thread_type() }
}

pub(crate) fn schedule_nif(
    env: *mut ErlNifEnv,
    function_name: *const c_char,
    flags: c_int,
    function: extern "C" fn(*mut ErlNifEnv, c_int, *const Term) -> Term,
    args: [Term; 2],
) -> Term {
    let function: arinsal_nif::NifFn = function;
    call_schedule_nif(
        env,
        function_name,
        flags,
        Some(function),
        c_int::try_from(args.len()).unwrap(),
        args.as_ptr(),
    )
}

#[cfg(not(test))]
fn call_schedule_nif(
    env: *mut ErlNifEnv,
    function_name: *const c_char,
    flags: c_int,
    function: Option<arinsal_nif::NifFn>,
    argc: c_int,
    argv: *const Term,
) -> Term {
    // SAFETY: the current NIF owns `env`; the callback and live terms remain valid until
    // `enif_schedule_nif` copies them into the process's native-function wrapper.
    unsafe { c_enif_schedule_nif(env.cast(), function_name, flags, function, argc, argv) }
}

#[cfg(test)]
fn call_schedule_nif(
    env: *mut ErlNifEnv,
    _function_name: *const c_char,
    _flags: c_int,
    function: Option<arinsal_nif::NifFn>,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let Some(function) = function else {
        return arinsal_nif::enif_make_badarg(env);
    };
    // The VM-less harness follows nif/tests/support/mod.rs: the VM's native-function
    // trampoline runs the continuation immediately once selected.
    // SAFETY: the NIF passes its live environment and an array of `argc` terms.
    unsafe { function(env, argc, argv) }
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:489-501 (trylock_nif), OTP-29.1.1.
pub(crate) fn try_lock(buffer: *mut BufferData) -> bool {
    // SAFETY: `external_lock` is initialized in the resource payload and is atomic.
    unsafe {
        (*buffer)
            .external_lock
            .compare_exchange(
                0,
                1,
                std::sync::atomic::Ordering::Acquire,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
    }
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:503-515 (unlock_nif), OTP-29.1.1.
pub(crate) fn unlock(buffer: *mut BufferData) -> bool {
    // SAFETY: `external_lock` is initialized in the resource payload and is atomic.
    unsafe {
        (*buffer)
            .external_lock
            .compare_exchange(
                1,
                0,
                std::sync::atomic::Ordering::Release,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
    }
}

pub(crate) fn atom(atom: &std::sync::atomic::AtomicU64) -> Term {
    // SAFETY: `load` stored an atom term word, which is a valid non-pointer immediate term.
    unsafe { Term::from_raw_bits(atom.load(std::sync::atomic::Ordering::Relaxed)) }
}

pub(crate) fn put_priv(priv_data: *mut *mut c_void, value: *mut c_void) {
    if !priv_data.is_null() {
        // SAFETY: a NIF load or upgrade callback receives writable `void **priv_data`.
        unsafe { priv_data.write(value) };
    }
}

pub(crate) fn get_priv(priv_data: *mut *mut c_void) -> *mut c_void {
    if priv_data.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: a NIF upgrade callback receives readable `void **priv_data` values.
    unsafe { priv_data.read() }
}

//! Raw NIF pointers and the `buffer_data_t` resource payload.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c, OTP-29.1.1.

use std::ffi::{c_char, c_int, c_void};
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::AtomicU32;

use arinsal_nif::{ErlNifBinary, ErlNifEnv};
use arinsal_term::Term;

const ACCUMULATOR_SIZE: usize = 2 << 10;
const ERL_NIF_IOQ_NORMAL: c_int = 1;
const ERL_NIF_IOVEC_SIZE: usize = 16;
const ERL_NIF_IOVEC_FLAGS_PREALLOC: c_int = 1;

#[repr(C)]
struct ErlNifIOQueue {
    _opaque: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SysIOVec {
    iov_base: *mut c_void,
    iov_len: usize,
}

#[repr(C)]
struct ErlNifIOVec {
    iovcnt: c_int,
    size: usize,
    iov: *mut SysIOVec,
    ref_bins: *mut *mut c_void,
    flags: c_int,
    small_iov: [SysIOVec; ERL_NIF_IOVEC_SIZE],
    small_ref_bin: [*mut c_void; ERL_NIF_IOVEC_SIZE],
}

/// `buffer_data_t`, stored directly in the resource allocation.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:49-63 (buffer_data_t), OTP-29.1.1.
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

// SAFETY: these declarations match the NIF ABI symbols exported by arinsal-nif.
unsafe extern "C" {
    fn enif_alloc_binary(size: usize, out: *mut ErlNifBinary) -> c_int;
    fn enif_realloc_binary(binary: *mut ErlNifBinary, size: usize) -> c_int;
    fn enif_release_binary(binary: *mut ErlNifBinary);
    fn enif_inspect_iovec(
        env: *mut c_void,
        max_elements: usize,
        list: Term,
        tail: *mut Term,
        iovec: *mut *mut ErlNifIOVec,
    ) -> c_int;
    fn enif_ioq_create(options: c_int) -> *mut ErlNifIOQueue;
    fn enif_ioq_destroy(queue: *mut ErlNifIOQueue);
    fn enif_ioq_enq_binary(
        queue: *mut ErlNifIOQueue,
        binary: *mut ErlNifBinary,
        skip: usize,
    ) -> c_int;
    fn enif_ioq_enqv(queue: *mut ErlNifIOQueue, iovec: *mut ErlNifIOVec, skip: usize) -> c_int;
    fn enif_ioq_size(queue: *mut ErlNifIOQueue) -> usize;
    fn enif_ioq_deq(queue: *mut ErlNifIOQueue, elements: usize, size: *mut usize) -> c_int;
    fn enif_ioq_peek(queue: *mut ErlNifIOQueue, iovlen: *mut c_int) -> *mut SysIOVec;
    fn enif_ioq_peek_head(
        env: *mut c_void,
        queue: *mut ErlNifIOQueue,
        size: *mut usize,
        binary: *mut Term,
    ) -> c_int;
    fn enif_get_uint64(env: *mut c_void, term: Term, value: *mut u64) -> c_int;
    fn enif_get_int(env: *mut c_void, term: Term, value: *mut c_int) -> c_int;
    fn enif_consume_timeslice(env: *mut c_void, percent: c_int) -> c_int;
    fn enif_thread_type() -> c_int;
    fn memchr(memory: *const c_void, byte: c_int, size: usize) -> *mut c_void;
}

#[cfg(not(test))]
// SAFETY: the VM exports the OTP-compatible continuation trampoline for static NIF calls.
unsafe extern "C" {
    fn enif_schedule_nif(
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
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:204-228 (new_nif), OTP-29.1.1.
pub(crate) fn new_buffer(resource_type: *mut c_void) -> *mut BufferData {
    let buffer = arinsal_nif::enif_alloc_resource(resource_type, size_of::<BufferData>())
        .cast::<BufferData>();
    if buffer.is_null() {
        return buffer;
    }
    // SAFETY: the resource allocation has aligned, unused storage for `BufferData`.
    unsafe {
        buffer.write(BufferData {
            accumulator: ErlNifBinary::default(),
            accumulated_bytes: 0,
            accumulator_present: 0,
            queue: enif_ioq_create(ERL_NIF_IOQ_NORMAL),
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
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:157-166 (gc_buffer), OTP-29.1.1.
pub(crate) extern "C" fn gc_buffer(_env: *mut ErlNifEnv, data: *mut c_void) {
    let buffer = data.cast::<BufferData>();
    // SAFETY: `gc_buffer` is called once for a resource payload initialized by `new_buffer`.
    unsafe {
        if (*buffer).accumulator_present != 0 {
            enif_release_binary(ptr::addr_of_mut!((*buffer).accumulator));
        }
        enif_ioq_destroy((*buffer).queue);
    }
}

/// Resolve a `gc_buffer` resource term.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:168-171 (get_buffer_data), OTP-29.1.1.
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
    unsafe { enif_ioq_size((*buffer).queue) + (*buffer).accumulated_bytes }
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:302-334, 390-413 (copying_read_nif, skip_nif), OTP-29.1.1.
pub(crate) fn queue_size(buffer: *mut BufferData) -> usize {
    // SAFETY: the resource payload stays alive for the duration of its NIF callback.
    unsafe { enif_ioq_size((*buffer).queue) }
}

/// `enif_inspect_iovec` with the same stack vector and 64-element window as `write_nif`.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:256-294 (write_nif), OTP-29.1.1.
pub(crate) fn with_iovec<R>(
    env: *mut ErlNifEnv,
    list: Term,
    function: impl FnOnce(&Iovec<'_>, Term) -> R,
) -> Option<R> {
    let empty = SysIOVec {
        iov_base: ptr::null_mut(),
        iov_len: 0,
    };
    let mut storage = ErlNifIOVec {
        iovcnt: 0,
        size: 0,
        iov: ptr::null_mut(),
        ref_bins: ptr::null_mut(),
        flags: ERL_NIF_IOVEC_FLAGS_PREALLOC,
        small_iov: [empty; ERL_NIF_IOVEC_SIZE],
        small_ref_bin: [ptr::null_mut(); ERL_NIF_IOVEC_SIZE],
    };
    let mut pointer = &mut storage as *mut ErlNifIOVec;
    let mut tail = Term::NIL;
    // SAFETY: storage matches `ErlNifIOVec`; both output pointers stay live through the call.
    if unsafe { enif_inspect_iovec(env.cast(), 64, list, &mut tail, &mut pointer) } == 0 {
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
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:174-185 (enqueue_write_accumulator), OTP-29.1.1.
pub(crate) fn enqueue_write_accumulator(buffer: *mut BufferData) -> bool {
    // SAFETY: prim_buffer operations are thread-unsafe in OTP; callers serialize shared-buffer
    // access with the exported lock, and the payload remains owned by the resource.
    unsafe {
        let data = &mut *buffer;
        if data.accumulator_present != 0 && data.accumulated_bytes > 0 {
            if enif_realloc_binary(&mut data.accumulator, data.accumulated_bytes) == 0
                || enif_ioq_enq_binary(data.queue, &mut data.accumulator, 0) == 0
            {
                return false;
            }
            data.accumulator_present = 0;
            data.accumulated_bytes = 0;
        }
        true
    }
}

/// Coalesce a small iovec into the 2 KiB accumulator.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:187-202 (combine_small_writes), OTP-29.1.1.
pub(crate) fn combine_small_writes(buffer: *mut BufferData, iovec: &Iovec<'_>) -> bool {
    // SAFETY: prim_buffer operations are thread-unsafe in OTP; callers serialize shared-buffer
    // access with the exported lock, and the iovec remains live for the callback.
    unsafe {
        let data = &mut *buffer;
        let size = iovec.size();
        if data.accumulated_bytes.wrapping_add(size) >= ACCUMULATOR_SIZE
            && (size >= ACCUMULATOR_SIZE / 2 || !enqueue_write_accumulator(buffer))
        {
            return false;
        }
        let data = &mut *buffer;
        if data.accumulator_present == 0 {
            if enif_alloc_binary(ACCUMULATOR_SIZE, &mut data.accumulator) == 0 {
                return false;
            }
            data.accumulator_present = 1;
        }
        iovec.copy_to(data.accumulator.data, data.accumulated_bytes, size);
        data.accumulated_bytes = data.accumulated_bytes.wrapping_add(size);
        true
    }
}

pub(crate) fn enqueue_iovec(buffer: *mut BufferData, iovec: &Iovec<'_>) -> bool {
    // SAFETY: the queue belongs to the live resource and the inspected vector is live here.
    unsafe { enif_ioq_enqv((*buffer).queue, iovec.pointer(), 0) != 0 }
}

/// Copy bytes from the queue without creating a slice that outlives the NIF call.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:133-154 (copy_from_iovec, copy_from_queue), OTP-29.1.1.
pub(crate) fn copy_from_queue(
    buffer: *mut BufferData,
    queue_skip: c_int,
    byte_skip: usize,
    size: usize,
    destination: *mut u8,
) {
    // SAFETY: size was checked against the queue; its live entries cover the requested span.
    unsafe {
        let mut queue_length = 0;
        let queued_data = enif_ioq_peek((*buffer).queue, &mut queue_length);
        debug_assert!(queue_skip < queue_length);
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
    // SAFETY: callers verify the queue contains at least `size` bytes.
    unsafe { enif_ioq_deq((*buffer).queue, size, ptr::null_mut()) };
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:366-388 (peek_head_nif), OTP-29.1.1.
pub(crate) fn peek_head(env: *mut ErlNifEnv, buffer: *mut BufferData) -> Option<Term> {
    let mut result = Term::NON_VALUE;
    // SAFETY: the environment and queue are live for the NIF call; result is writable.
    (unsafe { enif_ioq_peek_head(env.cast(), (*buffer).queue, ptr::null_mut(), &mut result) } != 0)
        .then_some(result)
}

pub(crate) fn get_uint64(env: *mut ErlNifEnv, term: Term) -> Option<u64> {
    let mut value = 0;
    // SAFETY: the output is writable and the NIF owns the environment and term.
    (unsafe { enif_get_uint64(env.cast(), term, &mut value) } != 0).then_some(value)
}

pub(crate) fn get_int(env: *mut ErlNifEnv, term: Term) -> Option<c_int> {
    let mut value = 0;
    // SAFETY: the output is writable and the NIF owns the environment and term.
    (unsafe { enif_get_int(env.cast(), term, &mut value) } != 0).then_some(value)
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:415-487 (find_nif), OTP-29.1.1.
pub(crate) fn find_byte(buffer: *mut BufferData, byte: u8) -> Option<u64> {
    // SAFETY: the resource queue remains live during the NIF callback.
    unsafe {
        let mut queue_length = 0;
        let queued_data = enif_ioq_peek((*buffer).queue, &mut queue_length);
        let mut queue_index = 0;
        let mut search_offset = 0;
        while queue_index < queue_length {
            let entry = &*queued_data.offset(isize::try_from(queue_index).ok()?);
            let needle_address = memchr(entry.iov_base, c_int::from(byte), entry.iov_len);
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
}

pub(crate) fn thread_type() -> c_int {
    // SAFETY: `enif_thread_type` takes no pointers and is safe for any NIF thread.
    unsafe { enif_thread_type() }
}

pub(crate) fn consume_timeslice(env: *mut ErlNifEnv, percent: c_int) {
    // SAFETY: `env` is the live NIF callback environment.
    unsafe { enif_consume_timeslice(env.cast(), percent) };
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
    unsafe { enif_schedule_nif(env.cast(), function_name, flags, function, argc, argv) }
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

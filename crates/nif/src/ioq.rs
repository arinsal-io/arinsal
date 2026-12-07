//! `enif_ioq_*`: the NIF I/O queue.
//!
//! Port of erts/emulator/beam/erl_nif.c (enif_ioq_create, enif_ioq_destroy, enif_ioq_enqv,
//! enif_ioq_enq_binary, enif_ioq_size, enif_ioq_deq, enif_ioq_peek_head, enif_ioq_peek),
//! OTP-29.1.1. The queue is the `ErtsIOQueue` of `arinsal_drv::erl_io_queue`, as in erts.
use crate::binref::{handle_clone, owner_from_handle};
use crate::iovec::ErlNifIOVec;
use crate::raw::{deref, deref_mut, pin_mut, slice};
use crate::{ErlNifBinary, ErlNifEnv};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_drv::erl_io_queue::{ErtsIOQueue, ErtsIOVec, SysIOVec};
use arinsal_term::{Term, TermBuilder};
use std::ffi::{c_int, c_void};
use std::mem::MaybeUninit;
use std::ptr;

/// `ERL_ONHEAP_BINARY_LIMIT` (erl_bits.h:167).
const ERL_ONHEAP_BINARY_LIMIT: usize = 64;
/// `ERL_NIF_IOQ_NORMAL`.
pub const ERL_NIF_IOQ_NORMAL: c_int = 1;

/// `ErlNifIOQueue` is `ErtsIOQueue`.
pub type ErlNifIOQueue = ErtsIOQueue;

#[inline(never)]
pub extern "C" fn enif_ioq_create(opts: c_int) -> *mut ErlNifIOQueue {
    if opts != ERL_NIF_IOQ_NORMAL {
        return ptr::null_mut();
    }
    let q =
        crate::terms::enif_alloc(size_of::<ErlNifIOQueue>()).cast::<MaybeUninit<ErlNifIOQueue>>();
    if q.is_null() {
        return ptr::null_mut();
    }
    ErtsIOQueue::init(deref_mut(q), ErtsAlcType::NIF, false);
    q.cast()
}

#[inline(never)]
pub extern "C" fn enif_ioq_destroy(queue: *mut ErlNifIOQueue) {
    pin_mut(queue).clear();
    crate::terms::enif_free(queue.cast());
}

/// `ErlNifIOVec` seen as the `ErtsIOVec` its leading fields are.
fn iovec_common(vec: &ErlNifIOVec) -> ErtsIOVec {
    ErtsIOVec {
        vsize: vec.iovcnt,
        size: vec.size,
        iov: vec.iov,
        binv: vec.ref_bins.cast(),
    }
}

#[inline(never)]
pub extern "C" fn enif_ioq_enqv(
    queue: *mut ErlNifIOQueue,
    vec: *mut ErlNifIOVec,
    skip: usize,
) -> c_int {
    let vec = deref(vec);
    if skip <= vec.size {
        return c_int::from(pin_mut(queue).enqv(iovec_common(vec), skip) == 0);
    }
    0
}

#[inline(never)]
pub extern "C" fn enif_ioq_enq_binary(
    queue: *mut ErlNifIOQueue,
    bin: *mut ErlNifBinary,
    skip: usize,
) -> c_int {
    // SAFETY: the NIF passes a live binary.
    let b = deref_mut(bin);
    // The vector names the NIF's Binary (NULL for an inspected binary, which the queue
    // copies), then `enif_release_binary` drops the NIF's count once the queue holds its own.
    let mut vec = ErlNifIOVec::single(b.data.cast(), b.size, b.ref_bin);
    vec.link();
    let result = enif_ioq_enqv(queue, &mut vec, skip);
    crate::terms::enif_release_binary(bin);
    result
}

#[inline(never)]
pub extern "C" fn enif_ioq_size(queue: *mut ErlNifIOQueue) -> usize {
    deref(queue).size()
}

#[inline(never)]
pub extern "C" fn enif_ioq_deq(queue: *mut ErlNifIOQueue, elems: usize, size: *mut usize) -> c_int {
    if pin_mut(queue).deq(elems) == -1 {
        return 0;
    }
    if !size.is_null() {
        // SAFETY: a non-NULL out-parameter is writable.
        unsafe { *size = deref(queue).size() };
    }
    1
}

#[inline(never)]
pub extern "C" fn enif_ioq_peek_head(
    e: *mut ErlNifEnv,
    queue: *mut ErlNifIOQueue,
    size: *mut usize,
    bin_term: *mut Term,
) -> c_int {
    let (queue, env) = (deref(queue), deref_mut(e));
    if queue.size == 0 {
        return 0;
    }
    // SAFETY: a non-empty queue has a queued element at `v_head` with its Binary at `b_head`.
    let (entry, handle) = unsafe { (*queue.v_head, (*queue.b_head).cast::<c_void>()) };
    if !size.is_null() {
        // SAFETY: a non-NULL out-parameter is writable.
        unsafe { *size = entry.iov_len };
    }
    let mut builder = TermBuilder::new(&mut env.heap);
    let term = if entry.iov_len > ERL_ONHEAP_BINARY_LIMIT {
        // `erts_refc_inc` on the segment's own Binary, wrapped over the exact iov span.
        // SAFETY: the new count is owned by the term built from it.
        let owner = unsafe { owner_from_handle(handle_clone(handle)) };
        builder.wrap_refc_bitstring(owner, entry.iov_base.cast(), 0, entry.iov_len * 8)
    } else {
        // SAFETY: the segment holds `iov_len` readable bytes.
        let bytes = slice(entry.iov_base.cast::<u8>(), entry.iov_len);
        builder.binary(bytes)
    };
    // SAFETY: the NIF passes a writable slot.
    unsafe { *bin_term = term };
    1
}

#[inline(never)]
pub extern "C" fn enif_ioq_peek(queue: *mut ErlNifIOQueue, iovlen: *mut c_int) -> *mut SysIOVec {
    let (iov, len) = deref(queue).peekq();
    // SAFETY: the NIF passes a writable length.
    unsafe { *iovlen = len };
    iov
}

pub(crate) fn retain_exports() {
    std::hint::black_box(enif_ioq_create as *const ());
    std::hint::black_box(enif_ioq_peek_head as *const ());
}

/// The exported C symbols of this file's `enif_*` functions, which dynamically loaded NIF
/// libraries resolve by name. Static NIFs call the Rust items above directly.
// Port of erts/emulator/beam/erl_nif.h (the `enif_*` API of a NIF library), OTP-29.1.1.
mod dyn_export {
    use super::*;
    #[unsafe(no_mangle)]
    extern "C" fn enif_ioq_create(a0: c_int) -> *mut ErlNifIOQueue {
        super::enif_ioq_create(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_ioq_destroy(a0: *mut ErlNifIOQueue) {
        super::enif_ioq_destroy(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_ioq_enqv(a0: *mut ErlNifIOQueue, a1: *mut ErlNifIOVec, a2: usize) -> c_int {
        super::enif_ioq_enqv(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_ioq_enq_binary(
        a0: *mut ErlNifIOQueue,
        a1: *mut ErlNifBinary,
        a2: usize,
    ) -> c_int {
        super::enif_ioq_enq_binary(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_ioq_size(a0: *mut ErlNifIOQueue) -> usize {
        super::enif_ioq_size(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_ioq_deq(a0: *mut ErlNifIOQueue, a1: usize, a2: *mut usize) -> c_int {
        super::enif_ioq_deq(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_ioq_peek_head(
        a0: *mut ErlNifEnv,
        a1: *mut ErlNifIOQueue,
        a2: *mut usize,
        a3: *mut Term,
    ) -> c_int {
        super::enif_ioq_peek_head(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_ioq_peek(a0: *mut ErlNifIOQueue, a1: *mut c_int) -> *mut SysIOVec {
        super::enif_ioq_peek(a0, a1)
    }
}

//! `enif_inspect_iovec` and `enif_free_iovec`.
//!
//! Port of erts/emulator/beam/erl_nif.c:4062-4335 (enif_free_iovec, examine_iovec_term,
//! marshal_iovec_binary, fill_iovec_with_slice, create_iovec_from_slice and
//! enif_inspect_iovec), OTP-29.1.1. Off-heap aligned binaries are referenced in place and
//! their owner is retained per entry; on-heap and unaligned binaries are copied into one
//! shared block that every entry referencing it retains.
use crate::ErlNifEnv;
use crate::binref::{alloc_block, handle_clone, handle_free, owner_from_handle};
use crate::raw::{binary_view, cons, copy_iovec_binary, deref_mut};
use arinsal_term::raw::bitstring_br_val;
use arinsal_term::{Term, TermBuilder, writable_finalize};
use std::ffi::{c_int, c_void};

unsafe extern "C" {
    fn malloc(n: usize) -> *mut c_void;
    fn free(p: *mut c_void);
}

pub use arinsal_drv::erl_io_queue::SysIOVec;

const ERL_NIF_IOVEC_SIZE: usize = 16;
/// erl_nif.c:4062.
const ERL_NIF_IOVEC_FLAGS_PREALLOC: c_int = 1;
/// Largest length of one iovec entry: erl_io_queue.h:41-42 (release build).
const MAX_SYSIOVEC_IOVLEN: usize = 1 << (usize::BITS - 1);

/// `ErlNifIOVec` (erl_nif.h:288).
#[repr(C)]
pub struct ErlNifIOVec {
    pub iovcnt: c_int,
    pub size: usize,
    pub iov: *mut SysIOVec,
    pub(crate) ref_bins: *mut *mut c_void,
    flags: c_int,
    small_iov: [SysIOVec; ERL_NIF_IOVEC_SIZE],
    small_ref_bin: [*mut c_void; ERL_NIF_IOVEC_SIZE],
}
const _: () = assert!(size_of::<ErlNifIOVec>() == 424);

impl ErlNifIOVec {
    /// Stack storage for `enif_inspect_iovec` (`ErlNifIOVec prealloc, *iovec = &prealloc`).
    // Port of erts/emulator/nifs/common/zlib_nif.c:975 (zlib_enqueue_input), OTP-29.1.1.
    pub fn prealloc() -> Self {
        let empty = SysIOVec {
            iov_base: std::ptr::null_mut(),
            iov_len: 0,
        };
        Self {
            iovcnt: 0,
            size: 0,
            iov: std::ptr::null_mut(),
            ref_bins: std::ptr::null_mut(),
            flags: ERL_NIF_IOVEC_FLAGS_PREALLOC,
            small_iov: [empty; ERL_NIF_IOVEC_SIZE],
            small_ref_bin: [std::ptr::null_mut(); ERL_NIF_IOVEC_SIZE],
        }
    }

    /// An iovec of one entry on the stack (`enif_ioq_enq_binary`, erl_nif.c:4349-4358).
    pub(crate) fn single(base: *mut c_void, len: usize, bin: *mut c_void) -> Self {
        let empty = SysIOVec {
            iov_base: std::ptr::null_mut(),
            iov_len: 0,
        };
        let mut vec = Self {
            iovcnt: 1,
            size: len,
            iov: std::ptr::null_mut(),
            ref_bins: std::ptr::null_mut(),
            flags: ERL_NIF_IOVEC_FLAGS_PREALLOC,
            small_iov: [empty; ERL_NIF_IOVEC_SIZE],
            small_ref_bin: [std::ptr::null_mut(); ERL_NIF_IOVEC_SIZE],
        };
        vec.small_iov[0] = SysIOVec {
            iov_base: base,
            iov_len: len,
        };
        vec.small_ref_bin[0] = bin;
        vec
    }

    /// Point `iov` and `ref_bins` at the inline tables; done in place, since the pointers
    /// would not survive a move of the struct.
    pub(crate) fn link(&mut self) {
        self.iov = self.small_iov.as_mut_ptr();
        self.ref_bins = self.small_ref_bin.as_mut_ptr();
    }
}

#[inline(never)]
pub extern "C" fn enif_free_iovec(iov: *mut ErlNifIOVec) {
    if iov.is_null() {
        return;
    }
    // SAFETY: the NIF passes an iovec made by enif_inspect_iovec with a NULL environment.
    let (count, bins, flags) = unsafe { ((*iov).iovcnt, (*iov).ref_bins, (*iov).flags) };
    for index in 0..usize::try_from(count).unwrap_or(0) {
        // Decrement the refc of all the binaries; the entry can be NULL after enq_binary.
        // SAFETY: `ref_bins` holds `iovcnt` entries.
        handle_free(unsafe { *bins.add(index) });
    }
    if flags & ERL_NIF_IOVEC_FLAGS_PREALLOC == 0 {
        // SAFETY: a non-preallocated iovec is one malloc block.
        unsafe { free(iov.cast()) };
    }
}

struct Slice {
    sublist_length: usize,
    sublist_start: Term,
    sublist_end: Term,
    referenced_size: usize,
    copied_size: usize,
    iovec_len: usize,
}

fn cell(list: Term) -> Option<(Term, Term)> {
    // SAFETY: `list` is an argument of the running NIF call, whose heap stays live.
    cons(list)
}

/// Size in bytes, start bit and whether erts references (rather than copies) the binary.
fn describe(binary: Term) -> Option<(usize, usize, bool)> {
    // SAFETY: `binary` is an argument of the running NIF call, whose heap stays live.
    let view = binary_view(binary)?;
    if view.bit_len() % 8 != 0 {
        return None;
    }
    let start = view.start_bit();
    Some((
        view.bit_len() / 8,
        start,
        view.is_off_heap() && start % 8 == 0,
    ))
}

// Port of erts/emulator/beam/erl_nif.c:4092-4152 (examine_iovec_term).
fn examine(list: Term, max_length: usize) -> Option<Slice> {
    let mut result = Slice {
        sublist_length: 0,
        sublist_start: list,
        sublist_end: list,
        referenced_size: 0,
        copied_size: 0,
        iovec_len: 0,
    };
    let mut lookahead = list;
    while let Some((binary, tail)) = cell(lookahead) {
        let (size, _, referenced) = describe(binary)?;
        if size > 0 {
            if referenced {
                result.referenced_size += size;
            } else {
                result.copied_size += size;
            }
            result.iovec_len += size.div_ceil(MAX_SYSIOVEC_IOVLEN);
        }
        result.sublist_length += 1;
        lookahead = tail;
        if result.sublist_length >= max_length {
            break;
        }
    }
    if lookahead != Term::NIL && cell(lookahead).is_none() {
        return None;
    }
    result.sublist_end = lookahead;
    Some(result)
}

/// `iov[index]` and `ref_bins[index]` of an iovec whose tables are set up.
fn put_entry(
    iovec: &mut ErlNifIOVec,
    index: usize,
    base: *mut c_void,
    len: usize,
    bin: *mut c_void,
) {
    // SAFETY: `iovec.iov` and `ref_bins` hold `iovcnt` entries and `index < iovcnt`.
    unsafe {
        *iovec.iov.add(index) = SysIOVec {
            iov_base: base,
            iov_len: len,
        };
        *iovec.ref_bins.add(index) = bin;
    }
}

// Port of erts/emulator/beam/erl_nif.c:4154-4256 (marshal_iovec_binary and
// fill_iovec_with_slice), OTP-29.1.1.
fn fill(env: *mut ErlNifEnv, slice: &Slice, iovec: &mut ErlNifIOVec) -> Option<()> {
    // Set up a common refc binary for all on-heap and unaligned binaries.
    let copy = if slice.copied_size > 0 {
        Some(alloc_block(slice.copied_size)?)
    } else {
        None
    };
    let mut copy_offset = 0;
    let mut index = 0;
    let mut cursor = slice.sublist_start;
    while cursor != slice.sublist_end {
        let (binary, tail) = cell(cursor)?;
        // ERTS_PIN_BITSTRING: a writable binary is shrunk in place, never reallocated.
        writable_finalize(binary);
        let view = binary_view(binary)?;
        let size = view.bit_len() / 8;
        let start = view.start_bit();
        // marshal_iovec_binary: an aligned off-heap binary is named by `br->val` and its
        // bytes in place; any other is copied into the common buffer.
        let (mut base, ref_bin) = if view.is_off_heap() && start % 8 == 0 {
            // The term keeps `br->val` alive; this function takes no count of its own.
            let ref_bin = bitstring_br_val(binary)?.as_ptr().cast::<c_void>();
            let base = view.bytes().as_ptr().wrapping_add(start / 8).cast_mut();
            (base, ref_bin)
        } else {
            // erts leaves `copy_buffer` zeroed when `copied_size == 0`; an empty heap binary
            // then names that NULL buffer with size 0 and adds no entries.
            let (copy_bin, block) = copy.unwrap_or((std::ptr::null_mut(), std::ptr::null_mut()));
            let base = block.wrapping_add(copy_offset);
            copy_iovec_binary(&view, base);
            copy_offset += size;
            (base, copy_bin)
        };
        let mut remaining = size;
        while remaining > 0 {
            let chunk = remaining.min(MAX_SYSIOVEC_IOVLEN);
            put_entry(iovec, index, base.cast(), chunk, ref_bin);
            base = base.wrapping_add(chunk);
            remaining -= chunk;
            index += 1;
        }
        cursor = tail;
    }
    if env.is_null() {
        for entry in 0..index {
            // SAFETY: `ref_bins` holds `iovcnt >= index` entries, each a live Binary.
            let slot = unsafe { &mut *iovec.ref_bins.add(entry) };
            *slot = handle_clone(*slot);
        }
        if let Some((copy_bin, _)) = copy {
            // Transfer ownership to the iovec; the loop above took its references.
            handle_free(copy_bin);
        }
    } else if let Some((copy_bin, _)) = copy {
        // Attach the binary to our environment and let the next minor GC get rid of it.
        let env = deref_mut(env);
        // SAFETY: the buffer's single count moves to the dummy BinRef.
        let owner = unsafe { owner_from_handle(copy_bin) };
        TermBuilder::new(&mut env.heap).dummy_bin_ref(owner, 0);
    }
    Some(())
}

// Port of erts/emulator/beam/erl_nif.c:4258-4335 (create_iovec_from_slice).
fn create(env: *mut ErlNifEnv, slice: &Slice, result: *mut *mut ErlNifIOVec) -> Option<()> {
    // SAFETY: the NIF passes a writable `ErlNifIOVec*` slot.
    let mut iovec = unsafe { *result };
    if !iovec.is_null() && slice.iovec_len < ERL_NIF_IOVEC_SIZE {
        // SAFETY: the NIF passes storage for an ErlNifIOVec.
        let v = deref_mut(iovec);
        v.iov = v.small_iov.as_mut_ptr();
        v.ref_bins = v.small_ref_bin.as_mut_ptr();
        v.flags = ERL_NIF_IOVEC_FLAGS_PREALLOC;
    } else {
        let iov_offset = size_of::<ErlNifIOVec>().next_multiple_of(8);
        let binv_offset =
            iov_offset + (slice.iovec_len * size_of::<SysIOVec>()).next_multiple_of(8);
        let alloc_size = binv_offset + slice.iovec_len * size_of::<*mut c_void>();
        // When the user passes an environment the iovec is attached to it, so it
        // disappears with the environment; otherwise the caller frees it.
        let base: *mut u8 = if env.is_null() {
            // SAFETY: malloc returns a block of the requested size or NULL.
            let block = unsafe { malloc(alloc_size) }.cast::<u8>();
            if block.is_null() {
                return None;
            }
            block
        } else {
            // SAFETY: the NIF passes its live environment.
            let env = deref_mut(env);
            env.tmp_iovecs.push(vec![0u64; alloc_size.div_ceil(8)]);
            env.tmp_iovecs.last_mut()?.as_mut_ptr().cast()
        };
        iovec = base.cast();
        // SAFETY: the block holds the header, the SysIOVec table and the Binary table.
        unsafe {
            let v = &mut *iovec;
            v.iov = base.add(iov_offset).cast();
            v.ref_bins = base.add(binv_offset).cast();
            v.flags = 0;
        }
    }
    // SAFETY: `iovec` is a live ErlNifIOVec.
    let v = deref_mut(iovec);
    v.size = slice.referenced_size + slice.copied_size;
    v.iovcnt = c_int::try_from(slice.iovec_len).ok()?;
    if fill(env, slice, v).is_none() {
        if env.is_null() && v.flags & ERL_NIF_IOVEC_FLAGS_PREALLOC == 0 {
            // SAFETY: the block came from malloc above.
            unsafe { free(iovec.cast()) };
        }
        return None;
    }
    // SAFETY: the NIF passes a writable slot.
    unsafe { *result = iovec };
    Some(())
}

#[inline(never)]
pub extern "C" fn enif_inspect_iovec(
    env: *mut ErlNifEnv,
    max_elements: usize,
    list: Term,
    tail: *mut Term,
    iov: *mut *mut ErlNifIOVec,
) -> c_int {
    let Some(slice) = examine(list, max_elements) else {
        return 0;
    };
    if create(env, &slice, iov).is_none() {
        return 0;
    }
    // SAFETY: the NIF passes a writable slot.
    unsafe { *tail = slice.sublist_end };
    1
}

pub(crate) fn retain_exports() {
    std::hint::black_box(enif_inspect_iovec as *const ());
    std::hint::black_box(enif_free_iovec as *const ());
}

/// The exported C symbols of this file's `enif_*` functions, which dynamically loaded NIF
/// libraries resolve by name. Static NIFs call the Rust items above directly.
// Port of erts/emulator/beam/erl_nif.h (the `enif_*` API of a NIF library), OTP-29.1.1.
mod dyn_export {
    use super::*;
    #[unsafe(no_mangle)]
    extern "C" fn enif_free_iovec(a0: *mut ErlNifIOVec) {
        super::enif_free_iovec(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_inspect_iovec(
        a0: *mut ErlNifEnv,
        a1: usize,
        a2: Term,
        a3: *mut Term,
        a4: *mut *mut ErlNifIOVec,
    ) -> c_int {
        super::enif_inspect_iovec(a0, a1, a2, a3, a4)
    }
}

//! Port of erts/emulator/beam/erl_unicode.c (do_build_utf8 output pointer,
//! characters_to_utf8_trap, mk_utf8_result_bin), OTP-29.1.1.

use super::{BuildState, do_build_utf8, erts_native_filename_need, erts_native_filename_put};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};
use arinsal_term::Term;
use arinsal_term::raw::{binary_payload, erts_shrink_binary_term};
use std::ffi::CStr;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// Fill the BIF's unshared output at the pointer returned by `erts_new_binary` or the
/// temporary UTF-8 buffer of `characters_to_list`.
#[inline(always)]
pub(super) fn build_utf8(
    p: &mut crate::CP<'_>,
    input: Term,
    address: usize,
    capacity: usize,
    state: &mut BuildState,
    latin1: bool,
) -> Term {
    // SAFETY: the two Unicode BIFs and their private traps keep their freshly allocated
    // outputs exclusive. HAlloc only bumps the heap or adds a fragment and cannot move
    // the output during this call. MaybeUninit permits a partially filled destination.
    let target =
        unsafe { std::slice::from_raw_parts_mut(address as *mut MaybeUninit<u8>, capacity) };
    do_build_utf8(p, input, state, target, latin1)
}

/// Recover `bytes` and `size` from the first argument of `characters_to_utf8_trap`.
pub(super) fn trap_binary_payload(bin: Term) -> (usize, usize) {
    // SAFETY: only build_utf8_return traps here, with the binary it owns.
    unsafe { binary_payload(bin) }
}

/// Publish the prefix written by `do_build_utf8`.
#[inline(always)]
pub(super) fn mk_utf8_result_bin(bin: Term, pos: usize) -> Term {
    // SAFETY: build_utf8_return owns the destination, and do_build_utf8 initialized all
    // bytes before pos and released its view before build_utf8_return runs.
    unsafe { erts_shrink_binary_term(bin, pos) }
}

/// Write a list integer into the payload sized by `utf8_need`. Zero signals an invalid
/// character, which leaves both the next write position and the input unchanged.
// Port of erts/emulator/beam/erl_unicode.c:622-657 (do_build_utf8), OTP-29.1.1.
#[inline(always)]
pub(super) fn put_utf8_codepoint(
    target: &mut [MaybeUninit<u8>],
    pos: usize,
    x: u64,
    latin1: bool,
) -> usize {
    if latin1 && x > 255 {
        return 0;
    }
    // SAFETY: the conversion allocated utf8_need's complete payload before entering
    // do_build_utf8. The sizing loop counts these same widths for every valid small.
    // Split binaries preserve the combined size of their bytes, and resuming a trap
    // starts from the saved position in the same allocation. Invalid input never writes.
    unsafe {
        let out = target.as_mut_ptr().cast::<u8>().wrapping_add(pos);
        if x < 0x80 {
            debug_assert!(pos < target.len());
            out.write(x as u8);
            1
        } else if x < 0x800 {
            debug_assert!(pos + 2 <= target.len());
            out.write((x >> 6) as u8 | 0xC0);
            out.add(1).write((x & 0x3F) as u8 | 0x80);
            2
        } else if x < 0x10000 {
            if (0xD800..=0xDFFF).contains(&x) {
                return 0;
            }
            debug_assert!(pos + 3 <= target.len());
            out.write((x >> 12) as u8 | 0xE0);
            out.add(1).write(((x >> 6) & 0x3F) as u8 | 0x80);
            out.add(2).write((x & 0x3F) as u8 | 0x80);
            3
        } else if x < 0x110000 {
            debug_assert!(pos + 4 <= target.len());
            out.write((x >> 18) as u8 | 0xF0);
            out.add(1).write(((x >> 12) & 0x3F) as u8 | 0x80);
            out.add(2).write(((x >> 6) & 0x3F) as u8 | 0x80);
            out.add(3).write((x & 0x3F) as u8 | 0x80);
            4
        } else {
            0
        }
    }
}

/// The dynamic buffer returned by `erts_convert_filename_to_encoding`, including room
/// for `extra` bytes after the initial terminator.
pub(crate) struct NativeFilename {
    ptr: NonNull<u8>,
    len: usize,
    capacity: usize,
    allocation_type: ErtsAlcType,
}

impl NativeFilename {
    // Port of erl_unicode.c (erts_convert_filename_to_encoding), OTP-29.1.1.
    fn alloc(len: usize, allocation_type: ErtsAlcType, extra: usize) -> Self {
        let capacity = len + 1 + extra;
        Self {
            ptr: erts_alloc(allocation_type, capacity),
            len,
            capacity,
            allocation_type,
        }
    }

    // Port of erl_unicode.c (erts_convert_filename_to_encoding), OTP-29.1.1.
    pub(super) fn from_list(
        name: Term,
        encoding: i32,
        allocation_type: ErtsAlcType,
        extra: usize,
    ) -> Option<Self> {
        let len = erts_native_filename_need(name, encoding)?;
        let path = Self::alloc(len, allocation_type, extra);
        // SAFETY: The fresh block holds len bytes followed by a terminator. The length
        // returned by erts_native_filename_need bounds the identical walk in put.
        let dst = unsafe {
            std::slice::from_raw_parts_mut(path.ptr.as_ptr().cast::<MaybeUninit<u8>>(), len + 1)
        };
        erts_native_filename_put(name, encoding, &mut dst[..len]);
        dst[len].write(0);
        Some(path)
    }

    // Port of erl_unicode.c (erts_convert_filename_to_encoding), OTP-29.1.1.
    pub(super) fn from_binary(bytes: &[u8], allocation_type: ErtsAlcType, extra: usize) -> Self {
        let path = Self::alloc(bytes.len(), allocation_type, extra);
        // SAFETY: The fresh block can hold bytes plus the terminator and cannot overlap bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), path.ptr.as_ptr(), bytes.len());
            path.ptr.as_ptr().add(bytes.len()).write(0);
        }
        path
    }

    /// The initialized native filename bytes, before its trailing terminator.
    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: Construction and replace_suffix initialize the full prefix of length len.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// Replace the end of the filename inside the space reserved by the conversion.
    // Port of erl_bif_ddll.c (erl_ddll_try_load_3), OTP-29.1.1.
    pub(crate) fn replace_suffix(&mut self, start: usize, parts: &[&[u8]]) {
        let end = start + parts.iter().map(|part| part.len()).sum::<usize>();
        assert!(start <= self.len && end < self.capacity);
        let mut len = start;
        // SAFETY: The block is exclusive and holds capacity bytes. MaybeUninit allows the
        // spare bytes to be uninitialized. This tail starts inside the initialized prefix.
        let dst = unsafe {
            std::slice::from_raw_parts_mut(
                self.ptr.as_ptr().cast::<MaybeUninit<u8>>(),
                self.capacity,
            )
        };
        for part in parts {
            let end = len + part.len();
            dst[len..end].write_copy_of_slice(part);
            len = end;
        }
        dst[len].write(0);
        self.len = len;
    }

    /// The filename as the system loader sees it, ending at the first NUL.
    pub(crate) fn as_c_str(&self) -> &CStr {
        // SAFETY: The initialized prefix has a trailing NUL and lives through this borrow.
        unsafe { CStr::from_ptr(self.ptr.as_ptr().cast()) }
    }
}

impl Drop for NativeFilename {
    fn drop(&mut self) {
        erts_free(self.allocation_type, self.ptr);
    }
}

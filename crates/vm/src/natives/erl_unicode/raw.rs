//! Port of erts/emulator/beam/erl_unicode.c (do_build_utf8 output pointer,
//! characters_to_utf8_trap, mk_utf8_result_bin), OTP-29.1.1.

use super::{
    ERTS_UTF8_ANALYZE_MORE, ERTS_UTF8_ERROR, ERTS_UTF8_INCOMPLETE, ERTS_UTF8_OK,
    erts_native_filename_need, erts_native_filename_put,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};
use arinsal_term::Term;
use arinsal_term::raw::{Uninit, binary_payload, erts_shrink_binary_term, make_list};
use std::ffi::CStr;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// Return the state, bytes accepted and characters accepted by the UTF-8 scan.
// Port of erts/emulator/beam/erl_unicode.c:1177-1280 (analyze_utf8, erts_analyze_utf8), OTP-29.1.1.
#[inline(always)]
pub(super) fn erts_analyze_utf8(bytes: &[u8], mut left: Option<&mut i32>) -> (i32, usize, usize) {
    let mut res = ERTS_UTF8_OK;
    let mut source = bytes.as_ptr();
    let mut size = bytes.len();
    let mut nchars = 0;
    // SAFETY: size is the number of bytes from source to the end of bytes.
    // Each width is checked before reading its continuation bytes.
    unsafe {
        while size != 0 {
            let byte = source.read();
            if byte & 0x80 == 0 {
                source = source.add(1);
                size -= 1;
            } else if byte & 0xE0 == 0xC0 {
                if size < 2 {
                    res = ERTS_UTF8_INCOMPLETE;
                    break;
                }
                if source.add(1).read() & 0xC0 != 0x80 || byte < 0xC2 {
                    res = ERTS_UTF8_ERROR;
                    break;
                }
                source = source.add(2);
                size -= 2;
            } else if byte & 0xF0 == 0xE0 {
                if size < 3 {
                    res = ERTS_UTF8_INCOMPLETE;
                    break;
                }
                let second = source.add(1).read();
                if second & 0xC0 != 0x80
                    || source.add(2).read() & 0xC0 != 0x80
                    || (byte == 0xE0 && second < 0xA0)
                {
                    res = ERTS_UTF8_ERROR;
                    break;
                }
                if byte & 0xF == 0xD && second & 0x20 != 0 {
                    res = ERTS_UTF8_ERROR;
                    break;
                }
                source = source.add(3);
                size -= 3;
            } else if byte & 0xF8 == 0xF0 {
                if size < 4 {
                    res = ERTS_UTF8_INCOMPLETE;
                    break;
                }
                let second = source.add(1).read();
                if second & 0xC0 != 0x80
                    || source.add(2).read() & 0xC0 != 0x80
                    || source.add(3).read() & 0xC0 != 0x80
                    || (byte == 0xF0 && second < 0x90)
                {
                    res = ERTS_UTF8_ERROR;
                    break;
                }
                if byte & 0x7 > 0x4 || (byte & 0x7 == 0x4 && second & 0x3F > 0xF) {
                    res = ERTS_UTF8_ERROR;
                    break;
                }
                source = source.add(4);
                size -= 4;
            } else {
                res = ERTS_UTF8_ERROR;
                break;
            }
            nchars += 1;
            if let Some(left) = left.as_deref_mut() {
                *left = left.wrapping_sub(1);
                if *left <= 0 && size != 0 {
                    res = ERTS_UTF8_ANALYZE_MORE;
                    break;
                }
            }
        }
    }
    // SAFETY: source stays within bytes or one-past-end.
    let accepted = unsafe { source.offset_from_unsigned(bytes.as_ptr()) };
    (res, accepted, nchars)
}

/// How many characters start in `bytes`: the bytes that are not `10xxxxxx`. No valid prefix
/// has more characters.
#[inline(always)]
pub(super) fn count_starts(bytes: &[u8]) -> usize {
    const EACH: u64 = 0x0101_0101_0101_0101;
    let (words, rest) = bytes.as_chunks::<8>();
    let in_words: u64 = words
        .iter()
        .map(|word| {
            let word = u64::from_le_bytes(*word);
            (((!word >> 7) | (word >> 6)) & EACH).wrapping_mul(EACH) >> 56
        })
        .sum();
    in_words as usize + rest.iter().filter(|&&byte| byte & 0xC0 != 0x80).count()
}

/// [`erts_analyze_utf8`] and [`erts_make_list_from_utf8_buf`] of what it accepts in one walk from
/// the start (docs/runtime/utf8-to-list.md): the state, the bytes and the characters accepted,
/// the list, and the part of `heap` not used. `heap` has two words for each of
/// [`count_starts`].
// Port of erts/emulator/beam/erl_unicode.c:1177 (analyze_utf8) and :1293
// (erts_make_list_from_utf8_buf), OTP-29.1.1.
#[inline(never)]
pub(super) fn utf8_to_list(
    heap: Uninit<'_>,
    bytes: &[u8],
) -> (i32, usize, usize, Term, std::ops::Range<*mut u64>) {
    const HIGH_BITS: u64 = 0x8080_8080_8080_8080;
    let (words, start) = heap.into_words();
    debug_assert_eq!(words.len(), 2 * count_starts(bytes));
    let mut hp = start;
    let mut cons = |point: u32| {
        let next = hp.wrapping_add(2);
        // SAFETY: each call accepts one more character of a valid prefix, for which the caller
        // reserved two words.
        unsafe {
            hp.write(Term::make_small(i64::from(point)).tagged_word());
            hp.add(1).write(make_list(next).tagged_word());
        }
        hp = next;
    };
    let mut rest = bytes;
    let continues = |byte: u8| byte & 0xC0 == 0x80;
    let low = |byte: u8| u32::from(byte & 0x3F);
    let state = 'done: loop {
        if let Some((ascii, tail)) = rest.split_first_chunk::<8>()
            && u64::from_le_bytes(*ascii) & HIGH_BITS == 0
        {
            for &byte in ascii {
                cons(u32::from(byte));
            }
            rest = tail;
            continue;
        }
        // One by one past these eight bytes.
        let stop = rest.len().saturating_sub(8);
        while rest.len() > stop {
            let first = rest[0];
            if first & 0x80 == 0 {
                cons(u32::from(first));
                rest = &rest[1..];
            } else if first & 0xE0 == 0xC0 {
                let Some((&[_, second], tail)) = rest.split_first_chunk() else {
                    break 'done ERTS_UTF8_INCOMPLETE;
                };
                if !continues(second) || first < 0xC2 {
                    break 'done ERTS_UTF8_ERROR;
                }
                cons((u32::from(first & 0x1F) << 6) | low(second));
                rest = tail;
            } else if first & 0xF0 == 0xE0 {
                let Some((&[_, second, third], tail)) = rest.split_first_chunk() else {
                    break 'done ERTS_UTF8_INCOMPLETE;
                };
                if !continues(second)
                    || !continues(third)
                    || (first == 0xE0 && second < 0xA0)
                    || (first == 0xED && second >= 0xA0)
                {
                    break 'done ERTS_UTF8_ERROR;
                }
                cons((u32::from(first & 0xF) << 12) | (low(second) << 6) | low(third));
                rest = tail;
            } else if first & 0xF8 == 0xF0 {
                let Some((&[_, second, third, fourth], tail)) = rest.split_first_chunk() else {
                    break 'done ERTS_UTF8_INCOMPLETE;
                };
                if !continues(second)
                    || !continues(third)
                    || !continues(fourth)
                    || (first == 0xF0 && second < 0x90)
                    || first > 0xF4
                    || (first == 0xF4 && second >= 0x90)
                {
                    break 'done ERTS_UTF8_ERROR;
                }
                cons(
                    (u32::from(first & 0x7) << 18)
                        | (low(second) << 12)
                        | (low(third) << 6)
                        | low(fourth),
                );
                rest = tail;
            } else {
                break 'done ERTS_UTF8_ERROR;
            }
        }
        if rest.is_empty() {
            break ERTS_UTF8_OK;
        }
    };
    let list = if hp == start {
        Term::NIL
    } else {
        // SAFETY: the word before `hp` is the tail of the last cell written above.
        unsafe { hp.sub(1).write(Term::NIL.tagged_word()) };
        make_list(start)
    };
    let chars = (hp.addr() - start.addr()) / 16;
    let unused = hp..start.wrapping_add(words.len());
    (state, bytes.len() - rest.len(), chars, list, unused)
}

/// Prepend the last `num` code points of an analyzed UTF-8 prefix to `tail`.
// Port of erts/emulator/beam/erl_unicode.c:1293 (erts_make_list_from_utf8_buf), OTP-29.1.1.
#[inline(never)]
pub(super) fn erts_make_list_from_utf8_buf(
    heap: Uninit<'_>,
    num: usize,
    bytes: &[u8],
    mut tail: Term,
) -> (Term, usize) {
    let (words, mut hp) = heap.into_words();
    debug_assert_eq!(words.len(), 2 * num);
    let start = bytes.as_ptr();
    let end = start.wrapping_add(bytes.len());
    let mut source = end;
    let mut left = num;
    // SAFETY: do_utf8_to_list passes an analyzed or constructed UTF-8 prefix with at
    // least num complete code points and reserves exactly two words for each cons.
    unsafe {
        while source != start {
            source = source.sub(1);
            let byte = source.read();
            let point = if byte & 0x80 == 0 {
                u32::from(byte)
            } else if byte & 0xE0 == 0xC0 {
                (u32::from(byte & 0x1F) << 6) | u32::from(source.add(1).read() & 0x3F)
            } else if byte & 0xF0 == 0xE0 {
                (u32::from(byte & 0xF) << 12)
                    | (u32::from(source.add(1).read() & 0x3F) << 6)
                    | u32::from(source.add(2).read() & 0x3F)
            } else if byte & 0xF8 == 0xF0 {
                (u32::from(byte & 0x7) << 18)
                    | (u32::from(source.add(1).read() & 0x3F) << 12)
                    | (u32::from(source.add(2).read() & 0x3F) << 6)
                    | u32::from(source.add(3).read() & 0x3F)
            } else {
                continue;
            };
            hp.write(Term::make_small(i64::from(point)).tagged_word());
            hp.add(1).write(tail.tagged_word());
            tail = make_list(hp);
            hp = hp.add(2);
            left -= 1;
            if left == 0 {
                break;
            }
        }
    }
    // SAFETY: source remained within the allocated prefix or one-past-end.
    let eaten = unsafe { end.offset_from_unsigned(source) };
    (tail, eaten)
}

const UNICODE_BUFFER: ErtsAlcType =
    ErtsAlcType::from_number(arinsal_alloc::types::type_value("UNICODE_BUFFER"))
        .expect("ERTS_ALC_T_UNICODE_BUFFER");

/// The byte pointer in RestartContext. A null pointer has transferred its allocation.
// Port of erts/emulator/beam/erl_unicode.c:110-125 (alloc_restart, free_restart), OTP-29.1.1.
#[derive(Default)]
#[repr(transparent)]
pub(super) struct RestartBuffer(usize);

impl RestartBuffer {
    pub(super) fn alloc(size: usize) -> Self {
        Self(
            erts_alloc(UNICODE_BUFFER, size)
                .as_ptr()
                .expose_provenance(),
        )
    }

    pub(super) fn ptr(&self) -> *mut u8 {
        std::ptr::with_exposed_provenance_mut(self.0)
    }

    pub(super) fn built_prefix(&self, len: usize) -> &[u8] {
        // SAFETY: the conversion calls this only after filling len complete prefix bytes.
        unsafe { std::slice::from_raw_parts(self.ptr(), len) }
    }
}

impl Drop for RestartBuffer {
    fn drop(&mut self) {
        if let Some(ptr) = NonNull::new(self.ptr()) {
            erts_free(UNICODE_BUFFER, ptr);
        }
    }
}

// Port of erts/emulator/beam/erl_unicode.c (copy_utf8_bin, do_build_utf8), OTP-29.1.1.
#[inline(always)]
pub(super) fn put_byte(target: *mut u8, byte: u8) {
    // SAFETY: utf8_need sized the exclusive destination for this write.
    unsafe { target.write(byte) };
}

// Port of erts/emulator/beam/erl_unicode.c (copy_utf8_bin), OTP-29.1.1.
#[inline(always)]
pub(super) fn put_bytes(target: *mut u8, bytes: &[u8]) {
    // SAFETY: utf8_need sized the destination, which is fresh and disjoint from the input.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len()) };
}

/// Recover `bytes` and `size` from the first argument of `characters_to_utf8_trap`.
pub(super) fn trap_binary_payload(bin: Term) -> *mut u8 {
    // SAFETY: only build_utf8_return traps here, with the binary it owns.
    let (address, _) = unsafe { binary_payload(bin) };
    std::ptr::with_exposed_provenance_mut(address)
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
pub(super) fn put_utf8_codepoint(target: *mut u8, x: u64, latin1: bool) -> usize {
    if latin1 && x > 255 {
        return 0;
    }
    // SAFETY: the conversion allocated utf8_need's complete payload before entering
    // do_build_utf8. The sizing loop counts these same widths for every valid small.
    // Split binaries preserve the combined size of their bytes, and resuming a trap
    // starts from the saved position in the same allocation. Invalid input never writes.
    unsafe {
        if x < 0x80 {
            target.write(x as u8);
            1
        } else if x < 0x800 {
            target.write((x >> 6) as u8 | 0xC0);
            target.add(1).write((x & 0x3F) as u8 | 0x80);
            2
        } else if x < 0x10000 {
            if (0xD800..=0xDFFF).contains(&x) {
                return 0;
            }
            target.write((x >> 12) as u8 | 0xE0);
            target.add(1).write(((x >> 6) & 0x3F) as u8 | 0x80);
            target.add(2).write((x & 0x3F) as u8 | 0x80);
            3
        } else if x < 0x110000 {
            target.write((x >> 18) as u8 | 0xF0);
            target.add(1).write(((x >> 12) & 0x3F) as u8 | 0x80);
            target.add(2).write(((x >> 6) & 0x3F) as u8 | 0x80);
            target.add(3).write((x & 0x3F) as u8 | 0x80);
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

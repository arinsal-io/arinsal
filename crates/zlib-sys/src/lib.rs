//! FFI for OTP 29.1.1's bundled zlib, linked into the emulator executable.
// Port of erts/emulator/zlib/zlib.h, OTP-29.1.1.

#![allow(non_camel_case_types)]
#![allow(non_snake_case)]

use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void};

pub type Bytef = u8;
pub type uInt = c_uint;
pub type uLong = c_ulong;
pub type z_off_t = c_long;
pub type voidpf = *mut c_void;
pub type alloc_func = unsafe extern "C" fn(opaque: voidpf, items: uInt, size: uInt) -> voidpf;
pub type free_func = unsafe extern "C" fn(opaque: voidpf, address: voidpf);

pub enum internal_state {}

/// zlib's public streaming state, matching `z_stream` in its C header.
#[repr(C)]
pub struct z_stream {
    pub next_in: *mut Bytef,
    pub avail_in: uInt,
    pub total_in: uLong,
    pub next_out: *mut Bytef,
    pub avail_out: uInt,
    pub total_out: uLong,
    pub msg: *mut c_char,
    pub state: *mut internal_state,
    pub zalloc: alloc_func,
    pub zfree: free_func,
    pub opaque: voidpf,
    pub data_type: c_int,
    pub adler: uLong,
    pub reserved: uLong,
}

pub const Z_NO_FLUSH: c_int = 0;
pub const Z_OK: c_int = 0;
pub const Z_STREAM_END: c_int = 1;
pub const Z_NEED_DICT: c_int = 2;
pub const Z_ERRNO: c_int = -1;
pub const Z_STREAM_ERROR: c_int = -2;
pub const Z_DATA_ERROR: c_int = -3;
pub const Z_MEM_ERROR: c_int = -4;
pub const Z_BUF_ERROR: c_int = -5;
pub const Z_VERSION_ERROR: c_int = -6;
pub const Z_BINARY: c_int = 0;

unsafe extern "C" {
    pub fn adler32(adler: uLong, buf: *const Bytef, len: uInt) -> uLong;
    pub fn adler32_combine(adler1: uLong, adler2: uLong, len2: z_off_t) -> uLong;
    pub fn crc32(crc: uLong, buf: *const Bytef, len: uInt) -> uLong;
    pub fn crc32_combine(crc1: uLong, crc2: uLong, len2: z_off_t) -> uLong;
    pub fn deflate(strm: *mut z_stream, flush: c_int) -> c_int;
    pub fn deflateEnd(strm: *mut z_stream) -> c_int;
    pub fn deflateInit2_(
        strm: *mut z_stream,
        level: c_int,
        method: c_int,
        window_bits: c_int,
        mem_level: c_int,
        strategy: c_int,
        version: *const c_char,
        stream_size: c_int,
    ) -> c_int;
    pub fn deflateParams(strm: *mut z_stream, level: c_int, strategy: c_int) -> c_int;
    pub fn deflateReset(strm: *mut z_stream) -> c_int;
    pub fn deflateSetDictionary(strm: *mut z_stream, dictionary: *const Bytef, len: uInt) -> c_int;
    pub fn inflate(strm: *mut z_stream, flush: c_int) -> c_int;
    pub fn inflateEnd(strm: *mut z_stream) -> c_int;
    pub fn inflateGetDictionary(
        strm: *mut z_stream,
        dictionary: *mut Bytef,
        len: *mut uInt,
    ) -> c_int;
    pub fn inflateInit2_(
        strm: *mut z_stream,
        window_bits: c_int,
        version: *const c_char,
        stream_size: c_int,
    ) -> c_int;
    pub fn inflateReset(strm: *mut z_stream) -> c_int;
    pub fn inflateSetDictionary(strm: *mut z_stream, dictionary: *const Bytef, len: uInt) -> c_int;
    pub fn zlibVersion() -> *const c_char;
}

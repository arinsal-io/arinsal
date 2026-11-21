//! The NIF ABI boundary of `zlib`: the argument vector, the `gc_zlib` resource payload
//! and the zlib C library calls. Every raw access of the library is here; the NIF bodies
//! are safe.
// Port of the C-ABI side of erts/emulator/nifs/common/zlib_nif.c, OTP-29.1.1.

use std::ffi::{c_int, c_uint, c_void};
use std::sync::Mutex;

use arinsal_nif::{ErlNifBinary, ErlNifEnv, ErlNifIOQueue, SysIOVec};
use arinsal_term::Term;
use libz_sys as z;

/// `zlib_state_t`.
// Port of erts/emulator/nifs/common/zlib_nif.c:71-76 (zlib_state_t), OTP-29.1.1.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum ZlibState {
    None = 0,
    Deflate = 1,
    Inflate = 2,
    Closed = 3,
}

/// `zlib_eos_behavior_t`.
// Port of erts/emulator/nifs/common/zlib_nif.c:86-90 (zlib_eos_behavior_t), OTP-29.1.1.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum EosBehavior {
    Error = 0,
    Reset = 1,
    Cut = 2,
}

impl EosBehavior {
    pub(crate) fn from_int(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::Error),
            1 => Some(Self::Reset),
            2 => Some(Self::Cut),
            _ => None,
        }
    }
}

/// `zlib_data_t`: the payload of a `gc_zlib` resource.
// Port of erts/emulator/nifs/common/zlib_nif.c:92-119 (zlib_data_t), OTP-29.1.1.
pub(crate) struct ZlibData {
    pub(crate) s: z::z_stream,
    pub(crate) state: ZlibState,
    pub(crate) eos_behavior: EosBehavior,
    pub(crate) input_crc: z::uLong,
    pub(crate) output_crc: z::uLong,
    pub(crate) want_input_crc: i32,
    pub(crate) want_output_crc: i32,
    pub(crate) is_raw_stream: i32,
    pub(crate) eos_seen: i32,
    #[allow(dead_code)]
    pub(crate) inflate_chunk_buffer_size: i32,
    pub(crate) controlling_process: Mutex<Term>,
    pub(crate) input_queue: *mut ErlNifIOQueue,
    pub(crate) stash_env: *mut ErlNifEnv,
    pub(crate) stash_term: Term,
}

// SAFETY: zlib stream access is serialized by the controlling-process check; the resource
// destructor runs once. No zlib pointer is retained outside a call.
unsafe impl Send for ZlibData {}

/// `argv[0..argc]` of a NIF call.
pub(crate) fn args<'a>(argc: c_int, argv: *const Term) -> &'a [Term] {
    let Ok(len) = usize::try_from(argc) else {
        return &[];
    };
    if argv.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the emulator passes `argc` live argument registers at `argv` for the call.
    unsafe { std::slice::from_raw_parts(argv, len) }
}

/// `*priv_data = value` in a load or upgrade callback.
pub(crate) fn put_priv(priv_data: *mut *mut c_void, value: *mut c_void) {
    if !priv_data.is_null() {
        // SAFETY: the emulator passes a writable `void **priv_data` to the callback.
        unsafe { priv_data.write(value) }
    }
}

/// `*priv_data` in an upgrade callback.
pub(crate) fn get_priv(priv_data: *mut *mut c_void) -> *mut c_void {
    if priv_data.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the emulator passes a readable `void **priv_data` to the callback.
    unsafe { priv_data.read() }
}

/// A new `gc_zlib` resource of `kind`, as erts `enif_alloc_resource`.
pub(crate) fn alloc_zlib(kind: *mut c_void) -> *mut ZlibData {
    arinsal_nif::enif_alloc_resource(kind, size_of::<ZlibData>()).cast()
}

/// Write the payload of a freshly allocated `gc_zlib` resource.
pub(crate) fn write_zlib(data: *mut ZlibData, value: ZlibData) {
    // SAFETY: `data` is `size_of::<ZlibData>()` aligned unused bytes from `alloc_zlib`.
    unsafe { data.write(value) };
}

/// The `gc_zlib` payload of `term`, when it is a resource of type `kind`.
// Port of erts/emulator/nifs/common/zlib_nif.c:307-309 (get_zlib_data), OTP-29.1.1.
pub(crate) fn zlib_data<'a>(
    env: *mut ErlNifEnv,
    kind: *mut c_void,
    term: Term,
) -> Option<&'a mut ZlibData> {
    let mut data = std::ptr::null_mut();
    if arinsal_nif::enif_get_resource(env, term, kind, &mut data) == 0 {
        return None;
    }
    // SAFETY: a resource of the `gc_zlib` type holds a `ZlibData` written by `write_zlib`;
    // the term keeps it alive through the NIF call.
    unsafe { data.cast::<ZlibData>().as_mut() }
}

/// The destructor of the `gc_zlib` type.
// Port of erts/emulator/nifs/common/zlib_nif.c:296-305 (gc_zlib), OTP-29.1.1.
pub(crate) extern "C" fn gc_zlib(_env: *mut ErlNifEnv, obj: *mut c_void) {
    let data = obj.cast::<ZlibData>();
    if data.is_null() {
        return;
    }
    // SAFETY: the resource is being freed and holds the `ZlibData` written by `write_zlib`.
    unsafe {
        let d = &mut *data;
        if !d.input_queue.is_null() {
            arinsal_nif::enif_ioq_destroy(d.input_queue);
            d.input_queue = std::ptr::null_mut();
        }
        zlib_internal_close(d);
        data.drop_in_place();
    }
}

/// `zlib_internal_close`.
// Port of erts/emulator/nifs/common/zlib_nif.c:280-294 (zlib_internal_close), OTP-29.1.1.
pub(crate) fn zlib_internal_close(d: &mut ZlibData) {
    match d.state {
        ZlibState::Deflate => {
            let _ = deflate_end(&mut d.s);
        }
        ZlibState::Inflate => {
            let _ = inflate_end(&mut d.s);
        }
        _ => {}
    }
    if d.state != ZlibState::Closed {
        if !d.stash_env.is_null() {
            arinsal_nif::enif_free_env(d.stash_env);
            d.stash_env = std::ptr::null_mut();
        }
        d.state = ZlibState::Closed;
    }
}

/// `zlib_alloc`.
// Port of erts/emulator/nifs/common/zlib_nif.c:236-239 (zlib_alloc), OTP-29.1.1.
pub(crate) unsafe extern "C" fn zlib_alloc(
    _data: *mut c_void,
    items: z::uInt,
    size: z::uInt,
) -> *mut c_void {
    arinsal_nif::enif_alloc((items as usize).wrapping_mul(size as usize))
}

/// `zlib_free`.
// Port of erts/emulator/nifs/common/zlib_nif.c:241-244 (zlib_free), OTP-29.1.1.
pub(crate) unsafe extern "C" fn zlib_free(_data: *mut c_void, addr: *mut c_void) {
    arinsal_nif::enif_free(addr);
}

/// A zeroed `z_stream` with `zalloc`/`zfree`/`opaque` set as `zlib_open` does.
pub(crate) fn new_stream(opaque: *mut c_void) -> z::z_stream {
    // Port of erts/emulator/nifs/common/zlib_nif.c:530-541 (zlib_open memset + zalloc/zfree).
    z::z_stream {
        next_in: std::ptr::null_mut(),
        avail_in: 0,
        total_in: 0,
        total_out: 0,
        next_out: std::ptr::null_mut(),
        avail_out: 0,
        msg: std::ptr::null_mut(),
        state: std::ptr::null_mut(),
        zalloc: zlib_alloc,
        zfree: zlib_free,
        opaque,
        data_type: z::Z_BINARY,
        adler: 0,
        reserved: 0,
    }
}

/// `enif_ioq_peek` as a slice of live segments.
pub(crate) fn ioq_peek<'a>(queue: *mut ErlNifIOQueue) -> &'a [SysIOVec] {
    let mut len: c_int = 0;
    let ptr = arinsal_nif::enif_ioq_peek(queue, &mut len);
    if ptr.is_null() || len <= 0 {
        return &[];
    }
    // SAFETY: enif_ioq_peek returns `len` live segments of `queue`.
    unsafe { std::slice::from_raw_parts(ptr, len as usize) }
}

pub(crate) fn deflate_init2(
    s: &mut z::z_stream,
    level: i32,
    method: i32,
    window_bits: i32,
    mem_level: i32,
    strategy: i32,
) -> i32 {
    // SAFETY: `s` is a zlib stream with `zalloc`/`zfree` set; zlib does not retain the version
    // string past the call.
    unsafe {
        z::deflateInit2_(
            s,
            level,
            method,
            window_bits,
            mem_level,
            strategy,
            z::zlibVersion(),
            size_of::<z::z_stream>() as i32,
        )
    }
}

pub(crate) fn inflate_init2(s: &mut z::z_stream, window_bits: i32) -> i32 {
    // SAFETY: as `deflate_init2`.
    unsafe {
        z::inflateInit2_(
            s,
            window_bits,
            z::zlibVersion(),
            size_of::<z::z_stream>() as i32,
        )
    }
}

pub(crate) fn deflate(s: &mut z::z_stream, flush: i32) -> i32 {
    // SAFETY: `s` is an initialized deflate stream; `next_in`/`next_out` cover `avail_*`.
    unsafe { z::deflate(s, flush) }
}

pub(crate) fn inflate(s: &mut z::z_stream, flush: i32) -> i32 {
    // SAFETY: `s` is an initialized inflate stream; `next_in`/`next_out` cover `avail_*`.
    unsafe { z::inflate(s, flush) }
}

pub(crate) fn deflate_end(s: &mut z::z_stream) -> i32 {
    // SAFETY: `s` was initialized by `deflateInit2`.
    unsafe { z::deflateEnd(s) }
}

pub(crate) fn inflate_end(s: &mut z::z_stream) -> i32 {
    // SAFETY: `s` was initialized by `inflateInit2`.
    unsafe { z::inflateEnd(s) }
}

pub(crate) fn deflate_reset(s: &mut z::z_stream) -> i32 {
    // SAFETY: `s` is an initialized deflate stream.
    unsafe { z::deflateReset(s) }
}

pub(crate) fn inflate_reset(s: &mut z::z_stream) -> i32 {
    // SAFETY: `s` is an initialized inflate stream.
    unsafe { z::inflateReset(s) }
}

pub(crate) fn deflate_params(s: &mut z::z_stream, level: i32, strategy: i32) -> i32 {
    // SAFETY: `s` is an initialized deflate stream.
    unsafe { z::deflateParams(s, level, strategy) }
}

pub(crate) fn deflate_set_dictionary(s: &mut z::z_stream, data: &[u8]) -> i32 {
    // SAFETY: zlib reads only `data`.
    unsafe { z::deflateSetDictionary(s, data.as_ptr(), data.len() as u32) }
}

pub(crate) fn inflate_set_dictionary(s: &mut z::z_stream, data: &[u8]) -> i32 {
    // SAFETY: zlib reads only `data`.
    unsafe { z::inflateSetDictionary(s, data.as_ptr(), data.len() as u32) }
}

unsafe extern "C" {
    fn inflateGetDictionary(
        stream: *mut z::z_stream,
        dictionary: *mut u8,
        length: *mut z::uInt,
    ) -> i32;
}

pub(crate) fn inflate_get_dictionary(s: &mut z::z_stream, buf: &mut [u8], len: &mut u32) -> i32 {
    // SAFETY: `buf` has `INFL_DICT_SZ` bytes, the largest zlib window.
    unsafe { inflateGetDictionary(s, buf.as_mut_ptr(), len as *mut c_uint) }
}

pub(crate) fn crc32(crc: z::uLong, data: *const u8, len: u32) -> z::uLong {
    // SAFETY: zlib reads `len` bytes at `data`, or nothing when `data` is null and `len` is 0.
    unsafe { z::crc32(crc, data, len) }
}

pub(crate) fn adler32(adler: z::uLong, data: &[u8]) -> z::uLong {
    // SAFETY: zlib reads only `data`.
    unsafe { z::adler32(adler, data.as_ptr(), data.len() as u32) }
}

pub(crate) fn crc32_init() -> z::uLong {
    crc32(0, std::ptr::null(), 0)
}

/// `zlib_supports_inflateGetDictionary`.
// Port of erts/emulator/nifs/common/zlib_nif.c:833-849, OTP-29.1.1.
pub(crate) fn supports_inflate_get_dictionary() -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::sync::atomic::{AtomicI32, Ordering};
        static SUPPORTS: AtomicI32 = AtomicI32::new(-1);
        let mut supports = SUPPORTS.load(Ordering::Relaxed);
        if supports < 0 {
            // SAFETY: zlibVersion returns a static NUL-terminated string.
            let ptr = unsafe { z::zlibVersion() };
            let version = if ptr.is_null() {
                ""
            } else {
                unsafe { std::ffi::CStr::from_ptr(ptr) }
                    .to_str()
                    .unwrap_or("")
            };
            let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
            let v0 = parts.next().unwrap_or(0);
            let v1 = parts.next().unwrap_or(0);
            let v2 = parts.next().unwrap_or(0);
            let v3 = parts.next().unwrap_or(0);
            let hexver = (v0 << 24) | (v1 << 16) | (v2 << 8) | v3;
            supports = i32::from(hexver >= 0x1020_0701);
            SUPPORTS.store(supports, Ordering::Relaxed);
        }
        supports != 0
    }
    #[cfg(not(target_os = "macos"))]
    {
        // erts leaves the cached flag at -1 off Apple, which is true in `if (supports)`.
        true
    }
}

/// The bytes of an `ErlNifBinary` filled by inspect/alloc.
pub(crate) fn bin_bytes(bin: &ErlNifBinary) -> &[u8] {
    if bin.data.is_null() || bin.size == 0 {
        return &[];
    }
    // SAFETY: the NIF filled `bin` with `bin.size` readable bytes at `bin.data`.
    unsafe { std::slice::from_raw_parts(bin.data, bin.size) }
}

/// The writable bytes of an `ErlNifBinary` filled by `enif_alloc_binary`.
pub(crate) fn bin_bytes_mut(bin: &mut ErlNifBinary) -> &mut [u8] {
    if bin.data.is_null() || bin.size == 0 {
        return &mut [];
    }
    // SAFETY: the NIF filled `bin` with `bin.size` writable bytes at `bin.data`.
    unsafe { std::slice::from_raw_parts_mut(bin.data, bin.size) }
}

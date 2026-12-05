//! The NIF ABI boundary of `zlib`: the argument vector, the `gc_zlib` resource payload
//! and the zlib C library calls. Every raw access of the library is here; the NIF bodies
//! are safe.
// Port of the C-ABI side of erts/emulator/nifs/common/zlib_nif.c, OTP-29.1.1.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr;

use arinsal_nif::{ErlNifBinary, ErlNifEnv, ErlNifIOQueue, SysIOVec};
use arinsal_term::Term;
use arinsal_zlib_sys as z;
use zstd_sys as zstd;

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
    pub(crate) controlling_process: Term,
    pub(crate) controller_lock: *mut ErlNifMutex,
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
        mutex_destroy(d.controller_lock);
        d.controller_lock = ptr::null_mut();
        arinsal_nif::enif_ioq_destroy(d.input_queue);
        d.input_queue = ptr::null_mut();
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
                // SAFETY: `ptr` is non-null and points to zlib's static NUL-terminated version string.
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

/// Opaque `ErlNifMutex` from `erl_nif.c` (`enif_mutex_*` → `erl_drv_mutex_*`).
// Port of erts/emulator/beam/erl_nif.c:2405 (enif_mutex_create), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErlNifMutex {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    fn enif_mutex_create(name: *mut c_char) -> *mut ErlNifMutex;
    fn enif_mutex_destroy(mtx: *mut ErlNifMutex);
    fn enif_mutex_lock(mtx: *mut ErlNifMutex);
    fn enif_mutex_unlock(mtx: *mut ErlNifMutex);
}

/// `enif_mutex_create`.
pub(crate) fn mutex_create(name: &CStr) -> *mut ErlNifMutex {
    // SAFETY: shim.c `enif_mutex_create` copies `name` and returns a heap mutex, or null.
    unsafe { enif_mutex_create(name.as_ptr().cast_mut()) }
}

/// `enif_mutex_destroy`.
pub(crate) fn mutex_destroy(mtx: *mut ErlNifMutex) {
    // SAFETY: `mtx` is a lock from `mutex_create`, destroyed once from the resource dtor.
    unsafe { enif_mutex_destroy(mtx) }
}

/// `enif_mutex_lock`.
pub(crate) fn mutex_lock(mtx: *mut ErlNifMutex) {
    // SAFETY: `mtx` is a live lock from `mutex_create`.
    unsafe { enif_mutex_lock(mtx) }
}

/// `enif_mutex_unlock`.
pub(crate) fn mutex_unlock(mtx: *mut ErlNifMutex) {
    // SAFETY: `mtx` is the lock this thread holds.
    unsafe { enif_mutex_unlock(mtx) }
}

/// `ZstdCtx`.
// Port of erts/emulator/nifs/common/zstd_nif.c:66-76 (ZstdCtx), OTP-29.1.1.
pub(crate) struct ZstdCtx {
    pub handle: *mut c_void,
    pub dict: *mut ErlNifEnv,
    pub owner: Term,
    pub in_use: u8,
}

// SAFETY: a context is used from its controlling process; the destructor runs once.
unsafe impl Send for ZstdCtx {}

/// `ZstdDict`.
// Port of erts/emulator/nifs/common/zstd_nif.c:78-85 (ZstdDict), OTP-29.1.1.
pub(crate) struct ZstdDict {
    pub ptr: *mut c_void,
    pub env: *mut ErlNifEnv,
}

// SAFETY: a digested dictionary is immutable; the destructor runs once.
unsafe impl Send for ZstdDict {}

/// `ztsd_alloc`.
// Port of erts/emulator/nifs/common/zstd_nif.c:87-91 (ztsd_alloc), OTP-29.1.1.
unsafe extern "C" fn ztsd_alloc(_state: *mut c_void, size: usize) -> *mut c_void {
    arinsal_nif::enif_alloc(size)
}

/// `zstd_free`.
// Port of erts/emulator/nifs/common/zstd_nif.c:93-96 (zstd_free), OTP-29.1.1.
unsafe extern "C" fn zstd_free(_state: *mut c_void, ptr: *mut c_void) {
    arinsal_nif::enif_free(ptr)
}

fn zstd_custom_mem() -> zstd::ZSTD_customMem {
    zstd::ZSTD_customMem {
        customAlloc: Some(ztsd_alloc),
        customFree: Some(zstd_free),
        opaque: ptr::null_mut(),
    }
}

pub(crate) fn alloc_zstd_ctx(kind: *mut c_void) -> *mut ZstdCtx {
    arinsal_nif::enif_alloc_resource(kind, size_of::<ZstdCtx>()).cast()
}

pub(crate) fn write_zstd_ctx(data: *mut ZstdCtx, value: ZstdCtx) {
    // SAFETY: `data` is `size_of::<ZstdCtx>()` unused bytes from `enif_alloc_resource`.
    unsafe { data.write(value) }
}

pub(crate) fn alloc_zstd_dict(kind: *mut c_void) -> *mut ZstdDict {
    arinsal_nif::enif_alloc_resource(kind, size_of::<ZstdDict>()).cast()
}

pub(crate) fn write_zstd_dict(data: *mut ZstdDict, value: ZstdDict) {
    // SAFETY: `data` is `size_of::<ZstdDict>()` unused bytes from `enif_alloc_resource`.
    unsafe { data.write(value) }
}

pub(crate) fn zstd_ctx<'a>(
    env: *mut ErlNifEnv,
    kind: *mut c_void,
    term: Term,
) -> Option<&'a mut ZstdCtx> {
    let mut data = ptr::null_mut();
    if arinsal_nif::enif_get_resource(env, term, kind, &mut data) == 0 {
        return None;
    }
    // SAFETY: a resource of a zstd context type holds a `ZstdCtx` written by `write_zstd_ctx`.
    unsafe { data.cast::<ZstdCtx>().as_mut() }
}

pub(crate) fn zstd_dict<'a>(
    env: *mut ErlNifEnv,
    kind: *mut c_void,
    term: Term,
) -> Option<&'a mut ZstdDict> {
    let mut data = ptr::null_mut();
    if arinsal_nif::enif_get_resource(env, term, kind, &mut data) == 0 {
        return None;
    }
    // SAFETY: a resource of a zstd dictionary type holds a `ZstdDict` written by `write_zstd_dict`.
    unsafe { data.cast::<ZstdDict>().as_mut() }
}

pub(crate) fn create_cctx() -> *mut c_void {
    // SAFETY: `ZSTD_createCCtx_advanced` has no preconditions on `zstd_custom_mem`.
    unsafe { zstd::ZSTD_createCCtx_advanced(zstd_custom_mem()).cast() }
}

pub(crate) fn create_dctx() -> *mut c_void {
    // SAFETY: as `create_cctx`.
    unsafe { zstd::ZSTD_createDCtx_advanced(zstd_custom_mem()).cast() }
}

/// `close_compress_context`.
// Port of erts/emulator/nifs/common/zstd_nif.c:112-120, OTP-29.1.1.
pub(crate) fn close_compress_context(ctx: &mut ZstdCtx) {
    if !ctx.handle.is_null() {
        // SAFETY: `handle` came from `create_cctx` and is freed once.
        unsafe { zstd::ZSTD_freeCCtx(ctx.handle.cast()) };
        ctx.handle = ptr::null_mut();
        if !ctx.dict.is_null() {
            arinsal_nif::enif_free_env(ctx.dict);
        }
        ctx.dict = ptr::null_mut();
    }
}

/// `close_decompress_context`.
// Port of erts/emulator/nifs/common/zstd_nif.c:122-130, OTP-29.1.1.
pub(crate) fn close_decompress_context(ctx: &mut ZstdCtx) {
    if !ctx.handle.is_null() {
        // SAFETY: `handle` came from `create_dctx` and is freed once.
        unsafe { zstd::ZSTD_freeDCtx(ctx.handle.cast()) };
        ctx.handle = ptr::null_mut();
        if !ctx.dict.is_null() {
            arinsal_nif::enif_free_env(ctx.dict);
        }
        ctx.dict = ptr::null_mut();
    }
}

/// `reset_compress_context`.
// Port of erts/emulator/nifs/common/zstd_nif.c:132-137, OTP-29.1.1.
pub(crate) fn reset_compress_context(ctx: &mut ZstdCtx) {
    if !ctx.handle.is_null() {
        // SAFETY: `handle` is a live compression context.
        unsafe {
            zstd::ZSTD_CCtx_reset(
                ctx.handle.cast(),
                zstd::ZSTD_ResetDirective::ZSTD_reset_session_only,
            )
        };
        ctx.in_use = 0;
    }
}

/// `reset_decompress_context`.
// Port of erts/emulator/nifs/common/zstd_nif.c:139-144, OTP-29.1.1.
pub(crate) fn reset_decompress_context(ctx: &mut ZstdCtx) {
    if !ctx.handle.is_null() {
        // SAFETY: `handle` is a live decompression context.
        unsafe {
            zstd::ZSTD_DCtx_reset(
                ctx.handle.cast(),
                zstd::ZSTD_ResetDirective::ZSTD_reset_session_only,
            )
        };
        ctx.in_use = 0;
    }
}

pub(crate) extern "C" fn compress_context_dtor(_env: *mut ErlNifEnv, obj: *mut c_void) {
    // SAFETY: the resource is being freed and holds the `ZstdCtx` written at alloc.
    if let Some(ctx) = unsafe { obj.cast::<ZstdCtx>().as_mut() } {
        close_compress_context(ctx);
    }
}

pub(crate) extern "C" fn decompress_context_dtor(_env: *mut ErlNifEnv, obj: *mut c_void) {
    // SAFETY: as `compress_context_dtor`.
    if let Some(ctx) = unsafe { obj.cast::<ZstdCtx>().as_mut() } {
        close_decompress_context(ctx);
    }
}

pub(crate) extern "C" fn compress_dict_dtor(_env: *mut ErlNifEnv, obj: *mut c_void) {
    // SAFETY: the resource is being freed and holds the `ZstdDict` written at alloc.
    if let Some(dict) = unsafe { obj.cast::<ZstdDict>().as_mut() } {
        // SAFETY: `ptr` came from `create_cdict` and is freed once.
        unsafe { zstd::ZSTD_freeCDict(dict.ptr.cast()) };
        arinsal_nif::enif_free_env(dict.env);
        dict.ptr = ptr::null_mut();
        dict.env = ptr::null_mut();
    }
}

pub(crate) extern "C" fn decompress_dict_dtor(_env: *mut ErlNifEnv, obj: *mut c_void) {
    // SAFETY: as `compress_dict_dtor`.
    if let Some(dict) = unsafe { obj.cast::<ZstdDict>().as_mut() } {
        // SAFETY: `ptr` came from `create_ddict` and is freed once.
        unsafe { zstd::ZSTD_freeDDict(dict.ptr.cast()) };
        arinsal_nif::enif_free_env(dict.env);
        dict.ptr = ptr::null_mut();
        dict.env = ptr::null_mut();
    }
}

pub(crate) fn is_error(code: usize) -> bool {
    // SAFETY: any zstd result may be passed to `ZSTD_isError`.
    unsafe { zstd::ZSTD_isError(code) != 0 }
}

pub(crate) fn error_name(code: usize) -> &'static [u8] {
    // SAFETY: zstd returns a static NUL-terminated name for any code.
    unsafe { CStr::from_ptr(zstd::ZSTD_getErrorName(code)) }.to_bytes()
}

pub(crate) fn copy_to(dst: *mut u8, src: &[u8]) {
    if dst.is_null() || src.is_empty() {
        return;
    }
    // SAFETY: `dst` has `src.len()` writable bytes from `enif_make_new_binary`.
    unsafe { ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len()) }
}

pub(crate) fn cctx_load_dictionary(ctx: *mut c_void, data: &[u8]) -> usize {
    // SAFETY: `ctx` is a live compression context; zstd copies `data`.
    unsafe { zstd::ZSTD_CCtx_loadDictionary(ctx.cast(), data.as_ptr().cast(), data.len()) }
}

pub(crate) fn dctx_load_dictionary(ctx: *mut c_void, data: &[u8]) -> usize {
    // SAFETY: `ctx` is a live decompression context; zstd copies `data`.
    unsafe { zstd::ZSTD_DCtx_loadDictionary(ctx.cast(), data.as_ptr().cast(), data.len()) }
}

pub(crate) fn cctx_ref_cdict(ctx: *mut c_void, dict: *mut c_void) -> usize {
    // SAFETY: `ctx` is a live compression context and `dict` a live CDict.
    unsafe { zstd::ZSTD_CCtx_refCDict(ctx.cast(), dict.cast()) }
}

pub(crate) fn dctx_ref_ddict(ctx: *mut c_void, dict: *mut c_void) -> usize {
    // SAFETY: `ctx` is a live decompression context and `dict` a live DDict.
    unsafe { zstd::ZSTD_DCtx_refDDict(ctx.cast(), dict.cast()) }
}

pub(crate) fn cctx_set_parameter(
    ctx: *mut c_void,
    param: zstd::ZSTD_cParameter,
    value: i32,
) -> usize {
    // SAFETY: `ctx` is a live compression context.
    unsafe { zstd::ZSTD_CCtx_setParameter(ctx.cast(), param, value) }
}

pub(crate) fn cctx_get_parameter(
    ctx: *mut c_void,
    param: zstd::ZSTD_cParameter,
    value: &mut i32,
) -> usize {
    // SAFETY: `ctx` is a live compression context; `value` is writable.
    unsafe { zstd::ZSTD_CCtx_getParameter(ctx.cast(), param, value) }
}

pub(crate) fn cctx_set_pledged_src_size(ctx: *mut c_void, size: u64) -> usize {
    // SAFETY: `ctx` is a live compression context.
    unsafe { zstd::ZSTD_CCtx_setPledgedSrcSize(ctx.cast(), size) }
}

pub(crate) fn dctx_set_parameter(
    ctx: *mut c_void,
    param: zstd::ZSTD_dParameter,
    value: i32,
) -> usize {
    // SAFETY: `ctx` is a live decompression context.
    unsafe { zstd::ZSTD_DCtx_setParameter(ctx.cast(), param, value) }
}

pub(crate) fn dctx_get_parameter(
    ctx: *mut c_void,
    param: zstd::ZSTD_dParameter,
    value: &mut i32,
) -> usize {
    // SAFETY: `ctx` is a live decompression context; `value` is writable.
    unsafe { zstd::ZSTD_DCtx_getParameter(ctx.cast(), param, value) }
}

unsafe extern "C" {
    /// `ZSTD_compressStream2` with the end directive as the plain `int` the NIF receives.
    #[link_name = "ZSTD_compressStream2"]
    fn compress_stream_any(
        ctx: *mut zstd::ZSTD_CCtx,
        output: *mut zstd::ZSTD_outBuffer,
        input: *mut zstd::ZSTD_inBuffer,
        directive: i32,
    ) -> usize;
}

pub(crate) fn compress_stream2(
    ctx: *mut c_void,
    out: &mut zstd::ZSTD_outBuffer,
    input: &mut zstd::ZSTD_inBuffer,
    flush: i32,
) -> usize {
    // SAFETY: `ctx` is a live compression context; both buffers describe live memory.
    unsafe { compress_stream_any(ctx.cast(), out, input, flush) }
}

pub(crate) fn decompress_stream(
    ctx: *mut c_void,
    out: &mut zstd::ZSTD_outBuffer,
    input: &mut zstd::ZSTD_inBuffer,
) -> usize {
    // SAFETY: `ctx` is a live decompression context; both buffers describe live memory.
    unsafe { zstd::ZSTD_decompressStream(ctx.cast(), out, input) }
}

pub(crate) fn cstream_out_size() -> usize {
    // SAFETY: the size function has no preconditions.
    unsafe { zstd::ZSTD_CStreamOutSize() }
}

pub(crate) fn dstream_out_size() -> usize {
    // SAFETY: the size function has no preconditions.
    unsafe { zstd::ZSTD_DStreamOutSize() }
}

pub(crate) fn find_decompressed_size(data: &[u8]) -> u64 {
    // SAFETY: zstd reads only `data`.
    unsafe { zstd::ZSTD_findDecompressedSize(data.as_ptr().cast(), data.len()) }
}

pub(crate) fn create_cdict(data: &[u8], level: i32) -> *mut c_void {
    // SAFETY: `data` is kept alive in the dictionary's `ErlNifEnv` (`ZSTD_dlm_byRef`).
    unsafe {
        zstd::ZSTD_createCDict_advanced(
            data.as_ptr().cast(),
            data.len(),
            zstd::ZSTD_dictLoadMethod_e::ZSTD_dlm_byRef,
            zstd::ZSTD_dictContentType_e::ZSTD_dct_auto,
            zstd::ZSTD_getCParams(level, 0, data.len()),
            zstd_custom_mem(),
        )
        .cast()
    }
}

pub(crate) fn create_ddict(data: &[u8]) -> *mut c_void {
    // SAFETY: as `create_cdict`.
    unsafe {
        zstd::ZSTD_createDDict_advanced(
            data.as_ptr().cast(),
            data.len(),
            zstd::ZSTD_dictLoadMethod_e::ZSTD_dlm_byRef,
            zstd::ZSTD_dictContentType_e::ZSTD_dct_auto,
            zstd_custom_mem(),
        )
        .cast()
    }
}

pub(crate) fn dict_id_from_cdict(dict: *mut c_void) -> u32 {
    // SAFETY: `dict` is a live CDict.
    unsafe { zstd::ZSTD_getDictID_fromCDict(dict.cast()) }
}

pub(crate) fn dict_id_from_ddict(dict: *mut c_void) -> u32 {
    // SAFETY: `dict` is a live DDict.
    unsafe { zstd::ZSTD_getDictID_fromDDict(dict.cast()) }
}

pub(crate) fn dict_id_from_dict(data: &[u8]) -> u32 {
    // SAFETY: zstd reads only `data`.
    unsafe { zstd::ZSTD_getDictID_fromDict(data.as_ptr().cast(), data.len()) }
}

pub(crate) fn dict_id_from_frame(data: &[u8]) -> u32 {
    // SAFETY: zstd reads only `data`.
    unsafe { zstd::ZSTD_getDictID_fromFrame(data.as_ptr().cast(), data.len()) }
}

pub(crate) fn get_frame_header(data: &[u8]) -> (zstd::ZSTD_FrameHeader, usize) {
    // SAFETY: this C POD may be zeroed before `ZSTD_getFrameHeader` fills it.
    unsafe {
        let mut hdr: zstd::ZSTD_FrameHeader = std::mem::zeroed();
        let result = zstd::ZSTD_getFrameHeader(&mut hdr, data.as_ptr().cast(), data.len());
        (hdr, result)
    }
}

pub(crate) use zstd::{
    ZSTD_CONTENTSIZE_ERROR, ZSTD_CONTENTSIZE_UNKNOWN, ZSTD_FrameType_e, ZSTD_cParameter,
    ZSTD_dParameter, ZSTD_inBuffer, ZSTD_outBuffer, ZSTD_strategy,
};

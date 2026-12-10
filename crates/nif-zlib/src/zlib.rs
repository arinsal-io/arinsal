//! OTP 29.1.1 `zlib` NIF library, linked into the executable as a static NIF library.
//!
//! [`zlib_nif_init`] returns the library's `ErlNifEntry` (`ERL_NIF_INIT(zlib, ...)`),
//! which the emulator's `erts_static_nif_tab` lists; `erlang:load_nif/2` from `zlib` binds
//! it through the same path as a dynamic library. Handles are `gc_zlib` resources.
// Port of erts/emulator/nifs/common/zlib_nif.c, OTP-29.1.1.
#![allow(non_snake_case)]

use arinsal_thr_progress::InitOnceStatic;
use std::ffi::{CStr, c_int, c_ulong, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};

use arinsal_nif::{
    ERL_NIF_IOQ_NORMAL, ErlNifBinary, ErlNifEntry, ErlNifEnv, ErlNifFunc, ErlNifIOVec,
};
use arinsal_term::Term;
use arinsal_zlib_sys as z;

use crate::raw::{self, EosBehavior, ZlibData, ZlibState};

/// `rtype_zlib`.
// Port of erts/emulator/nifs/common/zlib_nif.c:45 (rtype_zlib), OTP-29.1.1.
static RTYPE_ZLIB: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Atoms `load` creates.
// Port of erts/emulator/nifs/common/zlib_nif.c:47-69, OTP-29.1.1.
struct Atoms {
    not_on_controlling_process: Term,
    not_initialized: Term,
    already_initialized: Term,
    ok: Term,
    error: Term,
    continue_: Term,
    finished: Term,
    not_supported: Term,
    need_dictionary: Term,
    empty: Term,
    stream_end: Term,
    stream_error: Term,
    data_error: Term,
    mem_error: Term,
    buf_error: Term,
    version_error: Term,
    unknown_error: Term,
}

/// The `am_*` atom statics of the zlib NIF, set by its `load` callback.
static ATOMS: InitOnceStatic<Atoms> = InitOnceStatic::new();

fn atoms() -> &'static Atoms {
    ATOMS.get()
}

/// `INFL_DICT_SZ`.
const INFL_DICT_SZ: usize = 32768;

/// `nif_funcs`.
// Port of erts/emulator/nifs/common/zlib_nif.c:147-177 (nif_funcs), OTP-29.1.1.
static NIF_FUNCS: [ErlNifFunc; 19] = [
    ErlNifFunc::new(c"close_nif", 1, zlib_close, 0),
    ErlNifFunc::new(c"open_nif", 0, zlib_open, 0),
    ErlNifFunc::new(c"set_controller_nif", 2, zlib_set_controller, 0),
    ErlNifFunc::new(c"deflateInit_nif", 6, zlib_deflateInit, 0),
    ErlNifFunc::new(c"deflateSetDictionary_nif", 2, zlib_deflateSetDictionary, 0),
    ErlNifFunc::new(c"deflateReset_nif", 1, zlib_deflateReset, 0),
    ErlNifFunc::new(c"deflateEnd_nif", 1, zlib_deflateEnd, 0),
    ErlNifFunc::new(c"deflateParams_nif", 3, zlib_deflateParams, 0),
    ErlNifFunc::new(c"deflate_nif", 4, zlib_deflate, 0),
    ErlNifFunc::new(c"inflateInit_nif", 3, zlib_inflateInit, 0),
    ErlNifFunc::new(c"inflateSetDictionary_nif", 2, zlib_inflateSetDictionary, 0),
    ErlNifFunc::new(c"inflateGetDictionary_nif", 1, zlib_inflateGetDictionary, 0),
    ErlNifFunc::new(c"inflateReset_nif", 1, zlib_inflateReset, 0),
    ErlNifFunc::new(c"inflateEnd_nif", 1, zlib_inflateEnd, 0),
    ErlNifFunc::new(c"inflate_nif", 4, zlib_inflate, 0),
    ErlNifFunc::new(c"getStash_nif", 1, zlib_getStash, 0),
    ErlNifFunc::new(c"clearStash_nif", 1, zlib_clearStash, 0),
    ErlNifFunc::new(c"setStash_nif", 2, zlib_setStash, 0),
    ErlNifFunc::new(c"enqueue_nif", 2, zlib_enqueue_input, 0),
];

// Port of erts/emulator/nifs/common/zlib_nif.c:179 (ERL_NIF_INIT), OTP-29.1.1.
static ENTRY: ErlNifEntry =
    ErlNifEntry::new(c"zlib", &NIF_FUNCS, Some(load), Some(upgrade), Some(unload));

/// `zlib_nif_init`: the entry of the static `zlib` library.
// Port of erts/emulator/beam/erl_nif.h:403-404 (ERL_NIF_INIT_DECL with STATIC_ERLANG_NIF),
// OTP-29.1.1.
pub fn zlib_nif_init() -> &'static ErlNifEntry {
    &ENTRY
}

fn intern(env: *mut ErlNifEnv, name: &CStr) -> Term {
    arinsal_nif::enif_make_atom(env, name.as_ptr())
}

// Port of erts/emulator/nifs/common/zlib_nif.c:183-215 (load), OTP-29.1.1.
extern "C" fn load(env: *mut ErlNifEnv, priv_data: *mut *mut c_void, _load_info: Term) -> c_int {
    let created = Atoms {
        not_on_controlling_process: intern(env, c"not_on_controlling_process"),
        not_initialized: intern(env, c"not_initialized"),
        already_initialized: intern(env, c"already_initialized"),
        ok: intern(env, c"ok"),
        error: intern(env, c"error"),
        continue_: intern(env, c"continue"),
        finished: intern(env, c"finished"),
        not_supported: intern(env, c"not_supported"),
        need_dictionary: intern(env, c"need_dictionary"),
        empty: intern(env, c"empty"),
        stream_end: intern(env, c"stream_end"),
        stream_error: intern(env, c"stream_error"),
        data_error: intern(env, c"data_error"),
        mem_error: intern(env, c"mem_error"),
        buf_error: intern(env, c"buf_error"),
        version_error: intern(env, c"version_error"),
        unknown_error: intern(env, c"unknown_error"),
    };
    ATOMS.init(created);
    let mut tried = 0;
    let kind = arinsal_nif::enif_open_resource_type(
        env,
        std::ptr::null(),
        c"gc_zlib".as_ptr(),
        Some(raw::gc_zlib),
        1, // ERL_NIF_RT_CREATE
        &mut tried,
    );
    RTYPE_ZLIB.store(kind, Ordering::Release);
    raw::put_priv(priv_data, std::ptr::null_mut());
    0
}

// Port of erts/emulator/nifs/common/zlib_nif.c:217-220 (unload), OTP-29.1.1.
extern "C" fn unload(_env: *mut ErlNifEnv, _priv_data: *mut c_void) {}

// Port of erts/emulator/nifs/common/zlib_nif.c:222-234 (upgrade), OTP-29.1.1.
extern "C" fn upgrade(
    env: *mut ErlNifEnv,
    priv_data: *mut *mut c_void,
    old_priv_data: *mut *mut c_void,
    load_info: Term,
) -> c_int {
    if !raw::get_priv(old_priv_data).is_null() || !raw::get_priv(priv_data).is_null() {
        return -1;
    }
    if load(env, priv_data, load_info) != 0 {
        return -1;
    }
    0
}

fn rtype() -> *mut c_void {
    RTYPE_ZLIB.load(Ordering::Acquire)
}

fn get_zlib_data<'a>(env: *mut ErlNifEnv, opaque: Term) -> Option<&'a mut ZlibData> {
    raw::zlib_data(env, rtype(), opaque)
}

/// `zlib_process_check`.
// Port of erts/emulator/nifs/common/zlib_nif.c:311-326 (zlib_process_check), OTP-29.1.1.
fn zlib_process_check(env: *mut ErlNifEnv, d: &ZlibData) -> bool {
    let mut current = Term::NIL;
    arinsal_nif::enif_self(env, &mut current);
    raw::mutex_lock(d.controller_lock);
    let same = arinsal_nif::enif_is_identical(current, d.controlling_process);
    raw::mutex_unlock(d.controller_lock);
    same != 0
}

fn not_controlling(env: *mut ErlNifEnv) -> Term {
    arinsal_nif::enif_raise_exception(env, atoms().not_on_controlling_process)
}

/// `zlib_return`.
// Port of erts/emulator/nifs/common/zlib_nif.c:246-278 (zlib_return), OTP-29.1.1.
fn zlib_return(env: *mut ErlNifEnv, code: i32) -> Term {
    match code {
        z::Z_OK => atoms().ok,
        z::Z_STREAM_END => atoms().stream_end,
        z::Z_ERRNO => {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            arinsal_nif::enif_make_int(env, errno)
        }
        z::Z_STREAM_ERROR => arinsal_nif::enif_raise_exception(env, atoms().stream_error),
        z::Z_DATA_ERROR => arinsal_nif::enif_raise_exception(env, atoms().data_error),
        z::Z_MEM_ERROR => atoms().mem_error,
        z::Z_BUF_ERROR => atoms().buf_error,
        z::Z_VERSION_ERROR => atoms().version_error,
        _ => atoms().unknown_error,
    }
}

fn make_list1(env: *mut ErlNifEnv, item: Term) -> Term {
    arinsal_nif::enif_make_list_from_array(env, &item, 1)
}

fn make_tuple2(env: *mut ErlNifEnv, a: Term, b: Term) -> Term {
    let items = [a, b];
    arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), 2)
}

fn make_tuple3(env: *mut ErlNifEnv, a: Term, b: Term, c: Term) -> Term {
    let items = [a, b, c];
    arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), 3)
}

/// `zlib_reset_input`.
// Port of erts/emulator/nifs/common/zlib_nif.c:328-337 (zlib_reset_input), OTP-29.1.1.
fn zlib_reset_input(d: &mut ZlibData) {
    arinsal_nif::enif_ioq_destroy(d.input_queue);
    d.input_queue = arinsal_nif::enif_ioq_create(ERL_NIF_IOQ_NORMAL);
    if !d.stash_env.is_null() {
        arinsal_nif::enif_free_env(d.stash_env);
        d.stash_env = std::ptr::null_mut();
        d.stash_term = Term::NIL;
    }
}

type Codec = fn(&mut z::z_stream, i32) -> i32;

/// `zlib_flush_queue`.
// Port of erts/emulator/nifs/common/zlib_nif.c:339-406 (zlib_flush_queue), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn zlib_flush_queue(
    codec: Codec,
    env: *mut ErlNifEnv,
    d: &mut ZlibData,
    input_limit: usize,
    output_buffer: &mut ErlNifBinary,
    flush: i32,
    bytes_produced: &mut usize,
    bytes_consumed: &mut usize,
    bytes_remaining: &mut usize,
) -> i32 {
    let input_vec = raw::ioq_peek(d.input_queue);
    let mut vec_idx = 0;
    let mut res = z::Z_OK;
    *bytes_produced = 0;
    *bytes_consumed = 0;
    d.s.avail_out = output_buffer.size as u32;
    d.s.next_out = output_buffer.data;
    while res == z::Z_OK && vec_idx < input_vec.len() && *bytes_consumed < input_limit {
        let block_size = input_vec[vec_idx].iov_len.min(input_limit);
        d.s.next_in = input_vec[vec_idx].iov_base.cast();
        d.s.avail_in = block_size as u32;
        res = codec(&mut d.s, z::Z_NO_FLUSH);
        let block_consumed = block_size - d.s.avail_in as usize;
        *bytes_consumed += block_consumed;
        if d.want_input_crc != 0 {
            d.input_crc = raw::crc32(
                d.input_crc,
                input_vec[vec_idx].iov_base.cast(),
                block_consumed as u32,
            );
        }
        let timeslice_percent = (100 * block_consumed) / input_limit;
        if arinsal_nif::enif_consume_timeslice(env, 1.max(timeslice_percent as i32)) != 0 {
            break;
        }
        vec_idx += 1;
    }
    if arinsal_nif::enif_ioq_deq(d.input_queue, *bytes_consumed, bytes_remaining) == 0 {
        *bytes_remaining = 0;
        res = z::Z_BUF_ERROR;
    }
    if res == z::Z_OK && *bytes_remaining == 0 && d.s.avail_out > 0 {
        d.s.next_in = std::ptr::null_mut();
        d.s.avail_in = 0;
        res = codec(&mut d.s, flush);
    }
    *bytes_produced = output_buffer.size - d.s.avail_out as usize;
    res
}

/// `zlib_codec`.
// Port of erts/emulator/nifs/common/zlib_nif.c:408-469 (zlib_codec), OTP-29.1.1.
fn zlib_codec(
    codec: Codec,
    env: *mut ErlNifEnv,
    d: &mut ZlibData,
    input_chunk_size: i32,
    output_chunk_size: i32,
    flush: i32,
) -> Term {
    let mut output_buffer = ErlNifBinary::default();
    if arinsal_nif::enif_alloc_binary(output_chunk_size as usize, &mut output_buffer) == 0 {
        return zlib_return(env, z::Z_MEM_ERROR);
    }
    let mut bytes_produced = 0;
    let mut bytes_consumed = 0;
    let mut bytes_remaining = 0;
    let res = zlib_flush_queue(
        codec,
        env,
        d,
        input_chunk_size as usize,
        &mut output_buffer,
        flush,
        &mut bytes_produced,
        &mut bytes_consumed,
        &mut bytes_remaining,
    );
    if res < 0 && res != z::Z_BUF_ERROR {
        arinsal_nif::enif_release_binary(&mut output_buffer);
        return zlib_return(env, res);
    }
    if res == z::Z_STREAM_END {
        d.eos_seen = 1;
    }
    if d.want_output_crc != 0 {
        d.output_crc = raw::crc32(d.output_crc, output_buffer.data, bytes_produced as u32);
    }
    if bytes_consumed == 0 && bytes_produced == 0 && bytes_remaining != 0 {
        arinsal_nif::enif_release_binary(&mut output_buffer);
        zlib_return(env, z::Z_DATA_ERROR)
    } else {
        let flushed_output = if bytes_produced > 0 {
            if bytes_produced < output_buffer.size {
                arinsal_nif::enif_realloc_binary(&mut output_buffer, bytes_produced);
            }
            make_list1(env, arinsal_nif::enif_make_binary(env, &mut output_buffer))
        } else {
            arinsal_nif::enif_release_binary(&mut output_buffer);
            arinsal_nif::enif_make_list_from_array(env, std::ptr::null(), 0)
        };
        if bytes_remaining == 0 && bytes_produced < output_chunk_size as usize {
            make_tuple2(env, atoms().finished, flushed_output)
        } else if res != z::Z_NEED_DICT {
            make_tuple2(env, atoms().continue_, flushed_output)
        } else {
            make_tuple3(
                env,
                atoms().need_dictionary,
                arinsal_nif::enif_make_ulong(env, d.s.adler as c_ulong),
                flushed_output,
            )
        }
    }
}

// Port of erts/emulator/nifs/common/zlib_nif.c:473-487 (zlib_getStash), OTP-29.1.1.
extern "C" fn zlib_getStash(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(d) = (argc == 1)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.stash_env.is_null() {
        return atoms().empty;
    }
    make_tuple2(
        env,
        atoms().ok,
        arinsal_nif::enif_make_copy(env, d.stash_term),
    )
}

// Port of erts/emulator/nifs/common/zlib_nif.c:489-505 (zlib_clearStash), OTP-29.1.1.
extern "C" fn zlib_clearStash(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(d) = (argc == 1)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.stash_env.is_null() {
        return arinsal_nif::enif_raise_exception(env, atoms().error);
    }
    arinsal_nif::enif_free_env(d.stash_env);
    d.stash_env = std::ptr::null_mut();
    d.stash_term = Term::NIL;
    atoms().ok
}

// Port of erts/emulator/nifs/common/zlib_nif.c:507-522 (zlib_setStash), OTP-29.1.1.
extern "C" fn zlib_setStash(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(d) = (argc == 2)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if !d.stash_env.is_null() {
        return arinsal_nif::enif_raise_exception(env, atoms().error);
    }
    d.stash_env = arinsal_nif::enif_alloc_env();
    d.stash_term = arinsal_nif::enif_make_copy(d.stash_env, args[1]);
    atoms().ok
}

// Port of erts/emulator/nifs/common/zlib_nif.c:524-564 (zlib_open), OTP-29.1.1.
extern "C" fn zlib_open(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    let d = raw::alloc_zlib(rtype());
    let mut owner = Term::NIL;
    arinsal_nif::enif_self(env, &mut owner);
    let queue = arinsal_nif::enif_ioq_create(ERL_NIF_IOQ_NORMAL);
    raw::write_zlib(
        d,
        ZlibData {
            s: raw::new_stream(d.cast()),
            state: ZlibState::None,
            eos_behavior: EosBehavior::Cut,
            input_crc: raw::crc32_init(),
            output_crc: raw::crc32_init(),
            want_input_crc: 0,
            want_output_crc: 0,
            is_raw_stream: 0,
            eos_seen: 0,
            inflate_chunk_buffer_size: 4000,
            controlling_process: owner,
            controller_lock: raw::mutex_create(c"zlib_controller_lock"),
            input_queue: queue,
            stash_env: std::ptr::null_mut(),
            stash_term: Term::NIL,
        },
    );
    let result = arinsal_nif::enif_make_resource(env, d.cast());
    arinsal_nif::enif_release_resource(d.cast());
    result
}

// Port of erts/emulator/nifs/common/zlib_nif.c:566-581 (zlib_close), OTP-29.1.1.
extern "C" fn zlib_close(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(d) = (argc == 1)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state == ZlibState::Closed {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    raw::zlib_internal_close(d);
    atoms().ok
}

// Port of erts/emulator/nifs/common/zlib_nif.c:583-602 (zlib_set_controller), OTP-29.1.1.
extern "C" fn zlib_set_controller(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let mut new_owner = Term::NIL;
    let Some(d) = (argc == 2)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
        .filter(|_| arinsal_nif::enif_get_local_pid(env, args[1], &mut new_owner) != 0)
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    raw::mutex_lock(d.controller_lock);
    d.controlling_process = new_owner;
    raw::mutex_unlock(d.controller_lock);
    atoms().ok
}

// Port of erts/emulator/nifs/common/zlib_nif.c:606-639 (zlib_deflateInit), OTP-29.1.1.
extern "C" fn zlib_deflateInit(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let mut level = 0;
    let mut method = 0;
    let mut window_bits = 0;
    let mut mem_level = 0;
    let mut strategy = 0;
    let Some(d) = (argc == 6).then_some(()).and_then(|_| {
        let d = get_zlib_data(env, args[0])?;
        if arinsal_nif::enif_get_int(env, args[1], &mut level) == 0
            || arinsal_nif::enif_get_int(env, args[2], &mut method) == 0
            || arinsal_nif::enif_get_int(env, args[3], &mut window_bits) == 0
            || arinsal_nif::enif_get_int(env, args[4], &mut mem_level) == 0
            || arinsal_nif::enif_get_int(env, args[5], &mut strategy) == 0
        {
            return None;
        }
        Some(d)
    }) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::None {
        return arinsal_nif::enif_raise_exception(env, atoms().already_initialized);
    }
    let res = raw::deflate_init2(&mut d.s, level, method, window_bits, mem_level, strategy);
    if res == z::Z_OK {
        d.state = ZlibState::Deflate;
        d.eos_seen = 0;
        d.is_raw_stream = i32::from(window_bits < 0);
        d.want_output_crc = 0;
        d.want_input_crc = d.is_raw_stream;
        d.output_crc = raw::crc32_init();
        d.input_crc = raw::crc32_init();
    }
    zlib_return(env, res)
}

// Port of erts/emulator/nifs/common/zlib_nif.c:641-668 (zlib_deflateSetDictionary), OTP-29.1.1.
extern "C" fn zlib_deflateSetDictionary(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    let mut bin = ErlNifBinary::default();
    let Some(d) = (argc == 2).then_some(()).and_then(|_| {
        let d = get_zlib_data(env, args[0])?;
        if arinsal_nif::enif_inspect_iolist_as_binary(env, args[1], &mut bin) == 0 {
            return None;
        }
        Some(d)
    }) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Deflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    let bytes = raw::bin_bytes(&bin);
    let res = raw::deflate_set_dictionary(&mut d.s, bytes);
    if res == z::Z_OK {
        let checksum = if d.is_raw_stream != 0 {
            raw::adler32(0, bytes)
        } else {
            d.s.adler
        };
        arinsal_nif::enif_make_ulong(env, checksum as c_ulong)
    } else {
        zlib_return(env, res)
    }
}

// Port of erts/emulator/nifs/common/zlib_nif.c:670-690 (zlib_deflateReset), OTP-29.1.1.
extern "C" fn zlib_deflateReset(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(d) = (argc == 1)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Deflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    let res = raw::deflate_reset(&mut d.s);
    d.input_crc = raw::crc32_init();
    d.eos_seen = 0;
    zlib_reset_input(d);
    zlib_return(env, res)
}

// Port of erts/emulator/nifs/common/zlib_nif.c:692-714 (zlib_deflateEnd), OTP-29.1.1.
extern "C" fn zlib_deflateEnd(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(d) = (argc == 1)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Deflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    let mut res = raw::deflate_end(&mut d.s);
    if res == z::Z_OK && arinsal_nif::enif_ioq_size(d.input_queue) > 0 {
        res = z::Z_DATA_ERROR;
    }
    zlib_reset_input(d);
    d.state = ZlibState::None;
    zlib_return(env, res)
}

// Port of erts/emulator/nifs/common/zlib_nif.c:716-754 (zlib_deflateParams), OTP-29.1.1.
extern "C" fn zlib_deflateParams(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let mut level = 0;
    let mut strategy = 0;
    let Some(d) = (argc == 3).then_some(()).and_then(|_| {
        let d = get_zlib_data(env, args[0])?;
        if arinsal_nif::enif_get_int(env, args[1], &mut level) == 0
            || arinsal_nif::enif_get_int(env, args[2], &mut strategy) == 0
        {
            return None;
        }
        Some(d)
    }) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Deflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    let mut dummy_buffer = 0u8;
    d.s.next_out = &mut dummy_buffer;
    d.s.avail_out = 1;
    let res = raw::deflate_params(&mut d.s, level, strategy);
    if d.s.avail_out == 0 {
        return zlib_return(env, z::Z_STREAM_ERROR);
    }
    zlib_return(env, res)
}

// Port of erts/emulator/nifs/common/zlib_nif.c:756-773 (zlib_deflate), OTP-29.1.1.
extern "C" fn zlib_deflate(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let mut input_chunk_size = 0;
    let mut output_chunk_size = 0;
    let mut flush = 0;
    let Some(d) = (argc == 4).then_some(()).and_then(|_| {
        let d = get_zlib_data(env, args[0])?;
        if arinsal_nif::enif_get_int(env, args[1], &mut input_chunk_size) == 0
            || arinsal_nif::enif_get_int(env, args[2], &mut output_chunk_size) == 0
            || arinsal_nif::enif_get_int(env, args[3], &mut flush) == 0
        {
            return None;
        }
        Some(d)
    }) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Deflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    zlib_codec(
        raw::deflate,
        env,
        d,
        input_chunk_size,
        output_chunk_size,
        flush,
    )
}

// Port of erts/emulator/nifs/common/zlib_nif.c:777-810 (zlib_inflateInit), OTP-29.1.1.
extern "C" fn zlib_inflateInit(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let mut window_bits = 0;
    let mut eos_behavior = 0;
    let Some(d) = (argc == 3).then_some(()).and_then(|_| {
        let d = get_zlib_data(env, args[0])?;
        if arinsal_nif::enif_get_int(env, args[1], &mut window_bits) == 0
            || arinsal_nif::enif_get_int(env, args[2], &mut eos_behavior) == 0
        {
            return None;
        }
        Some(d)
    }) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::None {
        return arinsal_nif::enif_raise_exception(env, atoms().already_initialized);
    }
    let res = raw::inflate_init2(&mut d.s, window_bits);
    if res == z::Z_OK {
        d.state = ZlibState::Inflate;
        d.eos_behavior = EosBehavior::from_int(eos_behavior).unwrap_or(EosBehavior::Cut);
        d.eos_seen = 0;
        d.is_raw_stream = i32::from(window_bits < 0);
        d.want_output_crc = d.is_raw_stream;
        d.want_input_crc = 0;
        d.output_crc = raw::crc32_init();
        d.input_crc = raw::crc32_init();
    }
    zlib_return(env, res)
}

// Port of erts/emulator/nifs/common/zlib_nif.c:812-829 (zlib_inflateSetDictionary), OTP-29.1.1.
extern "C" fn zlib_inflateSetDictionary(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    let mut bin = ErlNifBinary::default();
    let Some(d) = (argc == 2).then_some(()).and_then(|_| {
        let d = get_zlib_data(env, args[0])?;
        if arinsal_nif::enif_inspect_iolist_as_binary(env, args[1], &mut bin) == 0 {
            return None;
        }
        Some(d)
    }) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Inflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    zlib_return(
        env,
        raw::inflate_set_dictionary(&mut d.s, raw::bin_bytes(&bin)),
    )
}

/// `zlib_supports_inflateGetDictionary`.
// Port of erts/emulator/nifs/common/zlib_nif.c:833-849, OTP-29.1.1.
fn zlib_supports_inflateGetDictionary() -> bool {
    raw::supports_inflate_get_dictionary()
}

// Port of erts/emulator/nifs/common/zlib_nif.c:852-883 (zlib_inflateGetDictionary), OTP-29.1.1.
extern "C" fn zlib_inflateGetDictionary(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    let Some(d) = (argc == 1)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Inflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    if zlib_supports_inflateGetDictionary() {
        let mut obin = ErlNifBinary::default();
        arinsal_nif::enif_alloc_binary(INFL_DICT_SZ, &mut obin);
        let mut len = 0u32;
        let res = raw::inflate_get_dictionary(&mut d.s, raw::bin_bytes_mut(&mut obin), &mut len);
        if res < 0 {
            arinsal_nif::enif_release_binary(&mut obin);
            return zlib_return(env, res);
        }
        arinsal_nif::enif_realloc_binary(&mut obin, len as usize);
        return arinsal_nif::enif_make_binary(env, &mut obin);
    }
    arinsal_nif::enif_raise_exception(env, atoms().not_supported)
}

// Port of erts/emulator/nifs/common/zlib_nif.c:885-905 (zlib_inflateReset), OTP-29.1.1.
extern "C" fn zlib_inflateReset(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(d) = (argc == 1)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Inflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    let res = raw::inflate_reset(&mut d.s);
    d.output_crc = raw::crc32_init();
    d.eos_seen = 0;
    zlib_reset_input(d);
    zlib_return(env, res)
}

// Port of erts/emulator/nifs/common/zlib_nif.c:907-929 (zlib_inflateEnd), OTP-29.1.1.
extern "C" fn zlib_inflateEnd(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(d) = (argc == 1)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Inflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    let mut res = raw::inflate_end(&mut d.s);
    if res == z::Z_OK && (d.eos_seen == 0 || arinsal_nif::enif_ioq_size(d.input_queue) > 0) {
        res = z::Z_DATA_ERROR;
    }
    zlib_reset_input(d);
    d.state = ZlibState::None;
    zlib_return(env, res)
}

// Port of erts/emulator/nifs/common/zlib_nif.c:931-969 (zlib_inflate), OTP-29.1.1.
extern "C" fn zlib_inflate(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let mut input_chunk_size = 0;
    let mut output_chunk_size = 0;
    let mut flush = 0;
    let Some(d) = (argc == 4).then_some(()).and_then(|_| {
        let d = get_zlib_data(env, args[0])?;
        if arinsal_nif::enif_get_int(env, args[1], &mut input_chunk_size) == 0
            || arinsal_nif::enif_get_int(env, args[2], &mut output_chunk_size) == 0
            || arinsal_nif::enif_get_int(env, args[3], &mut flush) == 0
        {
            return None;
        }
        Some(d)
    }) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Inflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    if d.eos_seen != 0 && arinsal_nif::enif_ioq_size(d.input_queue) > 0 {
        match d.eos_behavior {
            EosBehavior::Error => return zlib_return(env, z::Z_DATA_ERROR),
            EosBehavior::Reset => {
                let res = raw::inflate_reset(&mut d.s);
                if res != z::Z_OK {
                    return zlib_return(env, res);
                }
                d.eos_seen = 0;
            }
            EosBehavior::Cut => zlib_reset_input(d),
        }
    }
    zlib_codec(
        raw::inflate,
        env,
        d,
        input_chunk_size,
        output_chunk_size,
        flush,
    )
}

// Port of erts/emulator/nifs/common/zlib_nif.c:971-996 (zlib_enqueue_input), OTP-29.1.1.
extern "C" fn zlib_enqueue_input(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(d) = (argc == 2)
        .then_some(())
        .and_then(|_| get_zlib_data(env, args[0]))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !zlib_process_check(env, d) {
        return not_controlling(env);
    }
    if d.state != ZlibState::Deflate && d.state != ZlibState::Inflate {
        return arinsal_nif::enif_raise_exception(env, atoms().not_initialized);
    }
    let mut prealloc = ErlNifIOVec::prealloc();
    let mut iovec = &mut prealloc as *mut ErlNifIOVec;
    let mut tail = Term::NIL;
    if arinsal_nif::enif_inspect_iovec(env, 256, args[1], &mut tail, &mut iovec) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    if arinsal_nif::enif_ioq_enqv(d.input_queue, iovec, 0) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    if arinsal_nif::enif_is_empty_list(env, tail) == 0 {
        return make_tuple2(env, atoms().continue_, tail);
    }
    atoms().ok
}

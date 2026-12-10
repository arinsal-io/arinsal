//! OTP 29.1.1 `zstd` NIF library, linked into the executable as a static NIF library.
//!
//! [`zstd_nif_init`] returns the library's `ErlNifEntry` (`ERL_NIF_INIT(zstd, ...)`),
//! which the emulator's `erts_static_nif_tab` lists; `erlang:load_nif/2` from `zstd` binds
//! it through the same path as a dynamic library.
// Port of erts/emulator/nifs/common/zstd_nif.c, OTP-29.1.1.
#![allow(non_snake_case)]

use arinsal_thr_progress::InitOnceStatic;
use std::ffi::{CStr, c_int, c_uint, c_ulong, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};

use arinsal_nif::{
    ERL_NIF_DIRTY_JOB_CPU_BOUND, ErlNifBinary, ErlNifEntry, ErlNifEnv, ErlNifFunc,
    ErlNifResourceTypeInit,
};
use arinsal_term::Term;

use crate::raw::{self, ZSTD_cParameter as C, ZSTD_dParameter as D, ZSTD_strategy as S, ZstdCtx};

const CPU: u32 = ERL_NIF_DIRTY_JOB_CPU_BOUND;
const BYTES_PER_REDUCTION: usize = 1024;

static COMPRESS_TYPE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static DECOMPRESS_TYPE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static COMPRESS_DICT_TYPE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static DECOMPRESS_DICT_TYPE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

struct Atoms {
    error: Term,
    ok: Term,
    undefined: Term,
    badarg: Term,
    continue_: Term,
    flush: Term,
    done: Term,
    true_: Term,
    false_: Term,
}

/// The `am_*` atom statics of the zstd NIF, set by its `load` callback.
static ATOMS: InitOnceStatic<Atoms> = InitOnceStatic::new();

fn atoms() -> &'static Atoms {
    ATOMS.get()
}

fn intern(env: *mut ErlNifEnv, name: &CStr) -> Term {
    arinsal_nif::enif_make_atom(env, name.as_ptr())
}

fn atom_eq(env: *mut ErlNifEnv, key: Term, name: &CStr) -> bool {
    arinsal_nif::enif_is_identical(key, intern(env, name)) != 0
}

fn make_tuple2(env: *mut ErlNifEnv, a: Term, b: Term) -> Term {
    let items = [a, b];
    arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), 2)
}

fn make_tuple3(env: *mut ErlNifEnv, a: Term, b: Term, c: Term) -> Term {
    let items = [a, b, c];
    arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), 3)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:1082-1116 (nif_funcs), OTP-29.1.1.
static NIF_FUNCS: [ErlNifFunc; 24] = [
    ErlNifFunc::new(c"init_compress_nif", 0, init_compress_nif, 0),
    ErlNifFunc::new(c"init_decompress_nif", 0, init_decompress_nif, 0),
    ErlNifFunc::new(
        c"load_compress_dictionary_nif",
        2,
        load_compress_dictionary_nif,
        CPU,
    ),
    ErlNifFunc::new(
        c"ref_compress_dictionary_nif",
        2,
        ref_compress_dictionary_nif,
        0,
    ),
    ErlNifFunc::new(
        c"set_compress_parameter_nif",
        3,
        set_compress_parameter_nif,
        0,
    ),
    ErlNifFunc::new(
        c"get_compress_parameter_nif",
        2,
        get_compress_parameter_nif,
        0,
    ),
    ErlNifFunc::new(c"set_pledged_src_size_nif", 2, set_pledged_src_size_nif, 0),
    ErlNifFunc::new(
        c"load_decompress_dictionary_nif",
        2,
        load_decompress_dictionary_nif,
        CPU,
    ),
    ErlNifFunc::new(
        c"ref_decompress_dictionary_nif",
        2,
        ref_decompress_dictionary_nif,
        0,
    ),
    ErlNifFunc::new(
        c"set_decompress_parameter_nif",
        3,
        set_decompress_parameter_nif,
        0,
    ),
    ErlNifFunc::new(
        c"get_decompress_parameter_nif",
        2,
        get_decompress_parameter_nif,
        0,
    ),
    ErlNifFunc::new(c"compress_stream_nif", 3, compress_stream_nif, 0),
    ErlNifFunc::new(c"decompress_stream_nif", 3, decompress_stream_nif, 0),
    ErlNifFunc::new(c"compress_reset_nif", 1, compress_reset_nif, 0),
    ErlNifFunc::new(c"decompress_reset_nif", 1, decompress_reset_nif, 0),
    ErlNifFunc::new(c"compress_close_nif", 1, compress_close_nif, 0),
    ErlNifFunc::new(c"decompress_close_nif", 1, decompress_close_nif, 0),
    ErlNifFunc::new(c"create_cdict_nif", 2, create_cdict_nif, CPU),
    ErlNifFunc::new(c"create_ddict_nif", 1, create_ddict_nif, CPU),
    ErlNifFunc::new(c"getDictId_fromCDict_nif", 1, getDictId_fromCDict_nif, 0),
    ErlNifFunc::new(c"getDictId_fromDDict_nif", 1, getDictId_fromDDict_nif, 0),
    ErlNifFunc::new(c"getDictId_fromDict_nif", 1, getDictId_fromDict_nif, 0),
    ErlNifFunc::new(c"getDictId_fromFrame_nif", 1, getDictId_fromFrame_nif, 0),
    ErlNifFunc::new(c"get_frame_header_nif", 1, get_frame_header_nif, 0),
];

// Port of erts/emulator/nifs/common/zstd_nif.c:1118 (ERL_NIF_INIT), OTP-29.1.1.
static ENTRY: ErlNifEntry =
    ErlNifEntry::new(c"zstd", &NIF_FUNCS, Some(load), Some(upgrade), Some(unload));

/// `zstd_nif_init`: the entry of the static `zstd` library.
// Port of erts/emulator/beam/erl_nif.h:403-404 (ERL_NIF_INIT_DECL with STATIC_ERLANG_NIF),
// OTP-29.1.1.
pub fn zstd_nif_init() -> &'static ErlNifEntry {
    &ENTRY
}

fn open_type(
    env: *mut ErlNifEnv,
    name: &CStr,
    dtor: extern "C" fn(*mut ErlNifEnv, *mut c_void),
) -> *mut c_void {
    let callbacks = ErlNifResourceTypeInit {
        dtor: Some(dtor),
        members: 3,
        ..ErlNifResourceTypeInit::default()
    };
    arinsal_nif::enif_init_resource_type(env, name.as_ptr(), &callbacks, 1, std::ptr::null_mut())
}

// Port of erts/emulator/nifs/common/zstd_nif.c:1008-1070 (load), OTP-29.1.1.
extern "C" fn load(env: *mut ErlNifEnv, priv_data: *mut *mut c_void, _arg: Term) -> c_int {
    COMPRESS_TYPE.store(
        open_type(env, c"ZstdCompressContext", raw::compress_context_dtor),
        Ordering::Release,
    );
    DECOMPRESS_TYPE.store(
        open_type(env, c"ZstdDecompressContext", raw::decompress_context_dtor),
        Ordering::Release,
    );
    COMPRESS_DICT_TYPE.store(
        open_type(env, c"ZstdCompressDict", raw::compress_dict_dtor),
        Ordering::Release,
    );
    DECOMPRESS_DICT_TYPE.store(
        open_type(env, c"ZstdCompressDict", raw::decompress_dict_dtor),
        Ordering::Release,
    );
    ATOMS.init(Atoms {
        true_: intern(env, c"true"),
        false_: intern(env, c"false"),
        undefined: intern(env, c"undefined"),
        badarg: intern(env, c"badarg"),
        error: intern(env, c"error"),
        ok: intern(env, c"ok"),
        continue_: intern(env, c"continue"),
        flush: intern(env, c"flush"),
        done: intern(env, c"done"),
    });
    raw::put_priv(priv_data, std::ptr::null_mut());
    0
}

// Port of erts/emulator/nifs/common/zstd_nif.c:1072-1075 (unload), OTP-29.1.1.
extern "C" fn unload(_env: *mut ErlNifEnv, _priv_data: *mut c_void) {}

// Port of erts/emulator/nifs/common/zstd_nif.c:1077-1080 (upgrade), OTP-29.1.1.
extern "C" fn upgrade(
    _env: *mut ErlNifEnv,
    _priv_data: *mut *mut c_void,
    _old_priv_data: *mut *mut c_void,
    _load_info: Term,
) -> c_int {
    0
}

fn compress_type() -> *mut c_void {
    COMPRESS_TYPE.load(Ordering::Acquire)
}

fn decompress_type() -> *mut c_void {
    DECOMPRESS_TYPE.load(Ordering::Acquire)
}

fn compress_dict_type() -> *mut c_void {
    COMPRESS_DICT_TYPE.load(Ordering::Acquire)
}

fn decompress_dict_type() -> *mut c_void {
    DECOMPRESS_DICT_TYPE.load(Ordering::Acquire)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:100-110 (make_zstd_error), OTP-29.1.1.
fn make_zstd_error(env: *mut ErlNifEnv, code: usize) -> Term {
    let name = raw::error_name(code);
    let mut result = Term::NIL;
    let data = arinsal_nif::enif_make_new_binary(env, name.len(), &mut result);
    raw::copy_to(data, name);
    arinsal_nif::enif_raise_exception(env, make_tuple2(env, intern(env, c"zstd_error"), result))
}

// Port of erts/emulator/nifs/common/zstd_nif.c:184-204 (get_zstd_context), OTP-29.1.1.
fn get_zstd_context<'a>(
    env: *mut ErlNifEnv,
    ctx_term: Term,
    kind: *mut c_void,
) -> Option<&'a mut ZstdCtx> {
    let mut self_pid = Term::NIL;
    arinsal_nif::enif_self(env, &mut self_pid);
    let Some(ctx) = raw::zstd_ctx(env, kind, ctx_term).filter(|ctx| !ctx.handle.is_null()) else {
        arinsal_nif::enif_make_badarg(env);
        return None;
    };
    if arinsal_nif::enif_is_identical(self_pid, ctx.owner) == 0 {
        arinsal_nif::enif_raise_exception(env, intern(env, c"not_on_controlling_process"));
        return None;
    }
    Some(ctx)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:206-213 (make_badarg), OTP-29.1.1.
fn make_badarg(env: *mut ErlNifEnv) -> Term {
    let mut reason = Term::NIL;
    if arinsal_nif::enif_has_pending_exception(env, &mut reason) != 0 {
        return arinsal_nif::enif_raise_exception(env, reason);
    }
    arinsal_nif::enif_make_badarg(env)
}

fn init_ctx(env: *mut ErlNifEnv, kind: *mut c_void, handle: *mut c_void) -> Term {
    let context = raw::alloc_zstd_ctx(kind);
    let mut owner = Term::NIL;
    arinsal_nif::enif_self(env, &mut owner);
    raw::write_zstd_ctx(
        context,
        ZstdCtx {
            handle,
            dict: std::ptr::null_mut(),
            owner,
            in_use: 0,
        },
    );
    let result = arinsal_nif::enif_make_resource(env, context.cast());
    arinsal_nif::enif_release_resource(context.cast());
    result
}

// Port of erts/emulator/nifs/common/zstd_nif.c:146-163 (init_compress_nif), OTP-29.1.1.
extern "C" fn init_compress_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    init_ctx(env, compress_type(), raw::create_cctx())
}

// Port of erts/emulator/nifs/common/zstd_nif.c:165-182 (init_decompress_nif), OTP-29.1.1.
extern "C" fn init_decompress_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    init_ctx(env, decompress_type(), raw::create_dctx())
}

fn inspect_bin(env: *mut ErlNifEnv, term: Term) -> Option<ErlNifBinary> {
    let mut bin = ErlNifBinary::default();
    (arinsal_nif::enif_inspect_iolist_as_binary(env, term, &mut bin) != 0).then_some(bin)
}

fn load_dictionary(
    env: *mut ErlNifEnv,
    argv: &[Term],
    kind: *mut c_void,
    load: fn(*mut c_void, &[u8]) -> usize,
) -> Term {
    let ctx = get_zstd_context(env, argv[0], kind);
    let Some(bin) = ctx.as_ref().and_then(|_| inspect_bin(env, argv[1])) else {
        return make_badarg(env);
    };
    let ctx = ctx.unwrap();
    if !ctx.dict.is_null() {
        arinsal_nif::enif_free_env(ctx.dict);
        ctx.dict = std::ptr::null_mut();
    }
    let res = load(ctx.handle, raw::bin_bytes(&bin));
    if raw::is_error(res) {
        return make_zstd_error(env, res);
    }
    atoms().ok
}

// Port of erts/emulator/nifs/common/zstd_nif.c:215-237 (load_compress_dictionary_nif), OTP-29.1.1.
extern "C" fn load_compress_dictionary_nif(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    load_dictionary(env, args, compress_type(), raw::cctx_load_dictionary)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:239-262 (load_decompress_dictionary_nif), OTP-29.1.1.
extern "C" fn load_decompress_dictionary_nif(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    load_dictionary(env, args, decompress_type(), raw::dctx_load_dictionary)
}

fn ref_dictionary(
    env: *mut ErlNifEnv,
    argv: &[Term],
    ctx_kind: *mut c_void,
    dict_kind: *mut c_void,
    refer: fn(*mut c_void, *mut c_void) -> usize,
) -> Term {
    let ctx = get_zstd_context(env, argv[0], ctx_kind);
    let dict = ctx
        .as_ref()
        .and_then(|_| raw::zstd_dict(env, dict_kind, argv[1]));
    let (Some(ctx), Some(dict)) = (ctx, dict) else {
        return make_badarg(env);
    };
    let res = refer(ctx.handle, dict.ptr);
    if raw::is_error(res) {
        return make_zstd_error(env, res);
    }
    if !ctx.dict.is_null() {
        arinsal_nif::enif_clear_env(ctx.dict);
    } else {
        ctx.dict = arinsal_nif::enif_alloc_env();
    }
    let _ = arinsal_nif::enif_make_copy(ctx.dict, argv[1]);
    atoms().ok
}

// Port of erts/emulator/nifs/common/zstd_nif.c:264-289 (ref_compress_dictionary_nif), OTP-29.1.1.
extern "C" fn ref_compress_dictionary_nif(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    ref_dictionary(
        env,
        args,
        compress_type(),
        compress_dict_type(),
        raw::cctx_ref_cdict,
    )
}

// Port of erts/emulator/nifs/common/zstd_nif.c:291-316 (ref_decompress_dictionary_nif), OTP-29.1.1.
extern "C" fn ref_decompress_dictionary_nif(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    ref_dictionary(
        env,
        args,
        decompress_type(),
        decompress_dict_type(),
        raw::dctx_ref_ddict,
    )
}

// Port of erts/emulator/nifs/common/zstd_nif.c:318-356 (get_cparam), OTP-29.1.1.
fn get_cparam(env: *mut ErlNifEnv, key: Term) -> Option<C> {
    if atom_eq(env, key, c"compressionLevel") {
        Some(C::ZSTD_c_compressionLevel)
    } else if atom_eq(env, key, c"windowLog") {
        Some(C::ZSTD_c_windowLog)
    } else if atom_eq(env, key, c"hashLog") {
        Some(C::ZSTD_c_hashLog)
    } else if atom_eq(env, key, c"chainLog") {
        Some(C::ZSTD_c_chainLog)
    } else if atom_eq(env, key, c"searchLog") {
        Some(C::ZSTD_c_searchLog)
    } else if atom_eq(env, key, c"minMatch") {
        Some(C::ZSTD_c_minMatch)
    } else if atom_eq(env, key, c"targetLength") {
        Some(C::ZSTD_c_targetLength)
    } else if atom_eq(env, key, c"strategy") {
        Some(C::ZSTD_c_strategy)
    } else if atom_eq(env, key, c"targetCBlockSize") {
        Some(C::ZSTD_c_targetCBlockSize)
    } else if atom_eq(env, key, c"enableLongDistanceMatching") {
        Some(C::ZSTD_c_enableLongDistanceMatching)
    } else if atom_eq(env, key, c"ldmHashLog") {
        Some(C::ZSTD_c_ldmHashLog)
    } else if atom_eq(env, key, c"ldmMinMatch") {
        Some(C::ZSTD_c_ldmMinMatch)
    } else if atom_eq(env, key, c"ldmBucketSizeLog") {
        Some(C::ZSTD_c_ldmBucketSizeLog)
    } else if atom_eq(env, key, c"ldmHashRateLog") {
        Some(C::ZSTD_c_ldmHashRateLog)
    } else if atom_eq(env, key, c"contentSizeFlag") {
        Some(C::ZSTD_c_contentSizeFlag)
    } else if atom_eq(env, key, c"checksumFlag") {
        Some(C::ZSTD_c_checksumFlag)
    } else if atom_eq(env, key, c"dictIDFlag") {
        Some(C::ZSTD_c_dictIDFlag)
    } else {
        None
    }
}

fn invalid_key(env: *mut ErlNifEnv, key: Term) -> Term {
    arinsal_nif::enif_raise_exception(
        env,
        make_tuple2(
            env,
            atoms().badarg,
            make_tuple2(env, intern(env, c"invalid_key"), key),
        ),
    )
}

fn invalid_value(env: *mut ErlNifEnv, value: Term) -> Term {
    arinsal_nif::enif_raise_exception(
        env,
        make_tuple2(
            env,
            atoms().badarg,
            make_tuple2(env, intern(env, c"invalid_value"), value),
        ),
    )
}

fn is_boolean_param(param: C) -> bool {
    matches!(
        param,
        C::ZSTD_c_enableLongDistanceMatching
            | C::ZSTD_c_contentSizeFlag
            | C::ZSTD_c_checksumFlag
            | C::ZSTD_c_dictIDFlag
    )
}

// Port of erts/emulator/nifs/common/zstd_nif.c:358-442 (set_compress_parameter_nif), OTP-29.1.1.
extern "C" fn set_compress_parameter_nif(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    let Some(ctx) = get_zstd_context(env, args[0], compress_type()) else {
        return make_badarg(env);
    };
    let Some(param) = get_cparam(env, args[1]) else {
        return invalid_key(env, args[1]);
    };
    let value = if param == C::ZSTD_c_strategy {
        if atom_eq(env, args[2], c"default") {
            0
        } else if atom_eq(env, args[2], c"fast") {
            S::ZSTD_fast as i32
        } else if atom_eq(env, args[2], c"dfast") {
            S::ZSTD_dfast as i32
        } else if atom_eq(env, args[2], c"greedy") {
            S::ZSTD_greedy as i32
        } else if atom_eq(env, args[2], c"lazy") {
            S::ZSTD_lazy as i32
        } else if atom_eq(env, args[2], c"lazy2") {
            S::ZSTD_lazy2 as i32
        } else if atom_eq(env, args[2], c"btlazy2") {
            S::ZSTD_btlazy2 as i32
        } else if atom_eq(env, args[2], c"btopt") {
            S::ZSTD_btopt as i32
        } else if atom_eq(env, args[2], c"btultra") {
            S::ZSTD_btultra as i32
        } else if atom_eq(env, args[2], c"btultra2") {
            S::ZSTD_btultra2 as i32
        } else {
            return invalid_value(env, args[2]);
        }
    } else if is_boolean_param(param) {
        if arinsal_nif::enif_is_identical(args[2], atoms().true_) != 0 {
            1
        } else if arinsal_nif::enif_is_identical(args[2], atoms().false_) != 0 {
            0
        } else {
            return invalid_value(env, args[2]);
        }
    } else {
        let mut value = 0;
        if arinsal_nif::enif_get_int(env, args[2], &mut value) == 0 {
            return invalid_value(env, args[2]);
        }
        value
    };
    let res = raw::cctx_set_parameter(ctx.handle, param, value);
    if raw::is_error(res) {
        return make_zstd_error(env, res);
    }
    atoms().ok
}

// Port of erts/emulator/nifs/common/zstd_nif.c:444-497 (get_compress_parameter_nif), OTP-29.1.1.
extern "C" fn get_compress_parameter_nif(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    let Some(ctx) = get_zstd_context(env, args[0], compress_type()) else {
        return make_badarg(env);
    };
    let Some(param) = get_cparam(env, args[1]) else {
        return invalid_key(env, args[1]);
    };
    let mut value = 0;
    let res = raw::cctx_get_parameter(ctx.handle, param, &mut value);
    if raw::is_error(res) {
        return make_zstd_error(env, res);
    }
    if is_boolean_param(param) {
        // erts returns `res ? am_true : am_false`: the zstd return code, which is 0 on success.
        return if res != 0 {
            atoms().true_
        } else {
            atoms().false_
        };
    }
    if param == C::ZSTD_c_strategy {
        if value == 0 {
            return intern(env, c"default");
        }
        return match value {
            x if x == S::ZSTD_fast as i32 => intern(env, c"fast"),
            x if x == S::ZSTD_dfast as i32 => intern(env, c"dfast"),
            x if x == S::ZSTD_greedy as i32 => intern(env, c"greedy"),
            x if x == S::ZSTD_lazy as i32 => intern(env, c"lazy"),
            x if x == S::ZSTD_lazy2 as i32 => intern(env, c"lazy2"),
            x if x == S::ZSTD_btlazy2 as i32 => intern(env, c"btlazy2"),
            x if x == S::ZSTD_btopt as i32 => intern(env, c"btopt"),
            x if x == S::ZSTD_btultra as i32 => intern(env, c"btultra"),
            x if x == S::ZSTD_btultra2 as i32 => intern(env, c"btultra2"),
            _ => arinsal_nif::enif_make_badarg(env),
        };
    }
    arinsal_nif::enif_make_int(env, value)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:499-516 (set_pledged_src_size_nif), OTP-29.1.1.
extern "C" fn set_pledged_src_size_nif(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    let ctx = get_zstd_context(env, args[0], compress_type());
    let mut value = 0u64;
    if ctx.is_none() || arinsal_nif::enif_get_uint64(env, args[1], &mut value) == 0 {
        return make_badarg(env);
    }
    let res = raw::cctx_set_pledged_src_size(ctx.unwrap().handle, value);
    if raw::is_error(res) {
        return make_zstd_error(env, res);
    }
    atoms().ok
}

// Port of erts/emulator/nifs/common/zstd_nif.c:518-524 (get_dparam), OTP-29.1.1.
fn get_dparam(env: *mut ErlNifEnv, key: Term) -> Option<D> {
    atom_eq(env, key, c"windowLogMax").then_some(D::ZSTD_d_windowLogMax)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:526-554 (set_decompress_parameter_nif), OTP-29.1.1.
extern "C" fn set_decompress_parameter_nif(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    let ctx = get_zstd_context(env, args[0], decompress_type());
    let mut value = 0;
    if ctx.is_none() || arinsal_nif::enif_get_int(env, args[2], &mut value) == 0 {
        return make_badarg(env);
    }
    let Some(param) = get_dparam(env, args[1]) else {
        return invalid_key(env, args[1]);
    };
    let res = raw::dctx_set_parameter(ctx.unwrap().handle, param, value);
    if raw::is_error(res) {
        return make_zstd_error(env, res);
    }
    atoms().ok
}

// Port of erts/emulator/nifs/common/zstd_nif.c:556-584 (get_decompress_parameter_nif), OTP-29.1.1.
extern "C" fn get_decompress_parameter_nif(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
) -> Term {
    let args = raw::args(argc, argv);
    let Some(ctx) = get_zstd_context(env, args[0], decompress_type()) else {
        return make_badarg(env);
    };
    let Some(param) = get_dparam(env, args[1]) else {
        return invalid_key(env, args[1]);
    };
    let mut value = 0;
    let res = raw::dctx_get_parameter(ctx.handle, param, &mut value);
    if raw::is_error(res) {
        return make_zstd_error(env, res);
    }
    arinsal_nif::enif_make_int(env, value)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:586-672 (codec_nif), OTP-29.1.1.
fn codec_nif(
    ctx: &mut ZstdCtx,
    codec: fn(*mut c_void, &mut raw::ZSTD_outBuffer, &mut raw::ZSTD_inBuffer, i32) -> usize,
    env: *mut ErlNifEnv,
    input_term: Term,
    flush_term: Term,
    chunk_size: usize,
) -> Term {
    let mut flush = 0;
    if arinsal_nif::enif_get_int(env, flush_term, &mut flush) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let mut input = ErlNifBinary::default();
    if arinsal_nif::enif_inspect_binary(env, input_term, &mut input) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let mut output = ErlNifBinary::default();
    if arinsal_nif::enif_alloc_binary(chunk_size, &mut output) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let mut out_buffer = raw::ZSTD_outBuffer {
        dst: output.data.cast(),
        size: output.size,
        pos: 0,
    };
    let mut in_buffer = raw::ZSTD_inBuffer {
        src: input.data.cast(),
        size: input.size,
        pos: 0,
    };
    let mut remaining;
    loop {
        remaining = codec(ctx.handle, &mut out_buffer, &mut in_buffer, flush);
        if raw::is_error(remaining) {
            arinsal_nif::enif_release_binary(&mut output);
            return make_zstd_error(env, remaining);
        }
        if in_buffer.pos >= in_buffer.size || out_buffer.pos >= out_buffer.size {
            break;
        }
    }
    if arinsal_nif::enif_realloc_binary(&mut output, out_buffer.pos) == 0 {
        arinsal_nif::enif_release_binary(&mut output);
        return arinsal_nif::enif_raise_exception(env, atoms().error);
    }
    let percent = 1.max(100.min(in_buffer.pos / BYTES_PER_REDUCTION)) as i32;
    arinsal_nif::enif_consume_timeslice(env, percent);
    if flush != 0 && in_buffer.pos == in_buffer.size {
        let tag = if out_buffer.pos == out_buffer.size && remaining > 0 {
            atoms().flush
        } else {
            atoms().done
        };
        return make_tuple2(env, tag, arinsal_nif::enif_make_binary(env, &mut output));
    }
    if in_buffer.pos < in_buffer.size {
        make_tuple3(
            env,
            atoms().continue_,
            arinsal_nif::enif_make_sub_binary(
                env,
                input_term,
                in_buffer.pos,
                in_buffer.size - in_buffer.pos,
            ),
            arinsal_nif::enif_make_binary(env, &mut output),
        )
    } else {
        make_tuple2(
            env,
            atoms().continue_,
            arinsal_nif::enif_make_binary(env, &mut output),
        )
    }
}

fn compress_stream_callback(
    ctx: *mut c_void,
    out: &mut raw::ZSTD_outBuffer,
    input: &mut raw::ZSTD_inBuffer,
    flush: i32,
) -> usize {
    raw::compress_stream2(ctx, out, input, flush)
}

fn decompress_stream_callback(
    ctx: *mut c_void,
    out: &mut raw::ZSTD_outBuffer,
    input: &mut raw::ZSTD_inBuffer,
    _flush: i32,
) -> usize {
    raw::decompress_stream(ctx, out, input)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:685-710 (compress_stream_nif), OTP-29.1.1.
extern "C" fn compress_stream_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    if let Some(ctx) = get_zstd_context(env, args[0], compress_type()) {
        let result = codec_nif(
            ctx,
            compress_stream_callback,
            env,
            args[1],
            args[2],
            raw::cstream_out_size(),
        );
        if arinsal_nif::enif_is_exception(env, result) != 0 {
            raw::reset_compress_context(ctx);
        }
        return result;
    }
    make_badarg(env)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:723-783 (decompress_stream_nif), OTP-29.1.1.
extern "C" fn decompress_stream_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let mut chunk_size = raw::dstream_out_size();
    let Some(ctx) = get_zstd_context(env, args[0], decompress_type()) else {
        return make_badarg(env);
    };
    if ctx.in_use == 0 {
        let mut bin = ErlNifBinary::default();
        if arinsal_nif::enif_inspect_binary(env, args[1], &mut bin) == 0 {
            return arinsal_nif::enif_make_badarg(env);
        }
        if bin.size == 0 && arinsal_nif::enif_is_identical(args[2], atoms().true_) != 0 {
            return make_tuple2(
                env,
                atoms().done,
                arinsal_nif::enif_make_binary(env, &mut bin),
            );
        }
        let decompressed_size = raw::find_decompressed_size(raw::bin_bytes(&bin));
        if decompressed_size != raw::ZSTD_CONTENTSIZE_UNKNOWN as u64
            && decompressed_size != raw::ZSTD_CONTENTSIZE_ERROR as u64
            && decompressed_size < chunk_size as u64
        {
            chunk_size = decompressed_size as usize;
        }
        ctx.in_use = 1;
    }
    let result = codec_nif(
        ctx,
        decompress_stream_callback,
        env,
        args[1],
        args[2],
        chunk_size,
    );
    if arinsal_nif::enif_is_exception(env, result) != 0 {
        raw::reset_decompress_context(ctx);
    }
    result
}

// Port of erts/emulator/nifs/common/zstd_nif.c:785-794 (compress_reset_nif), OTP-29.1.1.
extern "C" fn compress_reset_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    if let Some(ctx) = get_zstd_context(env, args[0], compress_type()) {
        raw::reset_compress_context(ctx);
    }
    atoms().ok
}

// Port of erts/emulator/nifs/common/zstd_nif.c:796-805 (decompress_reset_nif), OTP-29.1.1.
extern "C" fn decompress_reset_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    if let Some(ctx) = get_zstd_context(env, args[0], decompress_type()) {
        raw::reset_decompress_context(ctx);
    }
    atoms().ok
}

// Port of erts/emulator/nifs/common/zstd_nif.c:807-816 (compress_close_nif), OTP-29.1.1.
extern "C" fn compress_close_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    if let Some(ctx) = get_zstd_context(env, args[0], compress_type()) {
        raw::close_compress_context(ctx);
    }
    atoms().ok
}

// Port of erts/emulator/nifs/common/zstd_nif.c:818-827 (decompress_close_nif), OTP-29.1.1.
extern "C" fn decompress_close_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    if let Some(ctx) = get_zstd_context(env, args[0], decompress_type()) {
        raw::close_decompress_context(ctx);
    }
    atoms().ok
}

fn create_dict(
    env: *mut ErlNifEnv,
    argv: &[Term],
    kind: *mut c_void,
    create: impl FnOnce(&[u8]) -> *mut c_void,
    invalid: &CStr,
) -> Term {
    if arinsal_nif::enif_is_binary(env, argv[0]) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let dict_env = arinsal_nif::enif_alloc_env();
    let binary_copy = arinsal_nif::enif_make_copy(dict_env, argv[0]);
    let mut bin = ErlNifBinary::default();
    let _ = arinsal_nif::enif_inspect_binary(dict_env, binary_copy, &mut bin);
    let ptr = create(raw::bin_bytes(&bin));
    if ptr.is_null() {
        arinsal_nif::enif_free_env(dict_env);
        return make_tuple2(env, atoms().error, intern(env, invalid));
    }
    let dictp = raw::alloc_zstd_dict(kind);
    raw::write_zstd_dict(dictp, raw::ZstdDict { ptr, env: dict_env });
    let result = arinsal_nif::enif_make_resource(env, dictp.cast());
    arinsal_nif::enif_release_resource(dictp.cast());
    result
}

// Port of erts/emulator/nifs/common/zstd_nif.c:837-872 (create_cdict_nif), OTP-29.1.1.
extern "C" fn create_cdict_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let mut level = 0;
    if arinsal_nif::enif_is_binary(env, args[0]) == 0
        || arinsal_nif::enif_get_int(env, args[1], &mut level) == 0
    {
        return arinsal_nif::enif_make_badarg(env);
    }
    create_dict(
        env,
        args,
        compress_dict_type(),
        |data| raw::create_cdict(data, level),
        c"invalid_compress_dict",
    )
}

// Port of erts/emulator/nifs/common/zstd_nif.c:880-912 (create_ddict_nif), OTP-29.1.1.
extern "C" fn create_ddict_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    create_dict(
        env,
        args,
        decompress_dict_type(),
        raw::create_ddict,
        c"invalid_decompress_dict",
    )
}

// Port of erts/emulator/nifs/common/zstd_nif.c:920-929 (getDictId_fromCDict_nif), OTP-29.1.1.
extern "C" fn getDictId_fromCDict_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(dict) = raw::zstd_dict(env, compress_dict_type(), args[0]) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    arinsal_nif::enif_make_uint(env, raw::dict_id_from_cdict(dict.ptr) as c_uint)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:931-940 (getDictId_fromDDict_nif), OTP-29.1.1.
extern "C" fn getDictId_fromDDict_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(dict) = raw::zstd_dict(env, decompress_dict_type(), args[0]) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    arinsal_nif::enif_make_uint(env, raw::dict_id_from_ddict(dict.ptr) as c_uint)
}

fn dict_id_of_iolist(env: *mut ErlNifEnv, term: Term, id: fn(&[u8]) -> u32) -> Term {
    let Some(bin) = inspect_bin(env, term) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    arinsal_nif::enif_make_uint(env, id(raw::bin_bytes(&bin)) as c_uint)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:942-951 (getDictId_fromDict_nif), OTP-29.1.1.
extern "C" fn getDictId_fromDict_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    dict_id_of_iolist(env, args[0], raw::dict_id_from_dict)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:953-962 (getDictId_fromFrame_nif), OTP-29.1.1.
extern "C" fn getDictId_fromFrame_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    dict_id_of_iolist(env, args[0], raw::dict_id_from_frame)
}

// Port of erts/emulator/nifs/common/zstd_nif.c:964-1006 (get_frame_header_nif), OTP-29.1.1.
extern "C" fn get_frame_header_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let keys = [
        intern(env, c"frameContentSize"),
        intern(env, c"windowSize"),
        intern(env, c"blockSizeMax"),
        intern(env, c"frameType"),
        intern(env, c"headerSize"),
        intern(env, c"dictID"),
        intern(env, c"checksumFlag"),
    ];
    let Some(bin) = inspect_bin(env, args[0]) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let (hdr, res) = raw::get_frame_header(raw::bin_bytes(&bin));
    if raw::is_error(res) {
        return make_zstd_error(env, res);
    }
    let values = [
        if hdr.frameContentSize == raw::ZSTD_CONTENTSIZE_UNKNOWN as u64 {
            atoms().undefined
        } else {
            arinsal_nif::enif_make_ulong(env, hdr.frameContentSize as c_ulong)
        },
        arinsal_nif::enif_make_ulong(env, hdr.windowSize as c_ulong),
        arinsal_nif::enif_make_uint(env, hdr.blockSizeMax),
        intern(
            env,
            if hdr.frameType == raw::ZSTD_FrameType_e::ZSTD_frame {
                c"ZSTD_frame"
            } else {
                c"ZSTD_skippableFrame"
            },
        ),
        arinsal_nif::enif_make_uint(env, hdr.headerSize),
        arinsal_nif::enif_make_uint(env, hdr.dictID),
        if hdr.checksumFlag != 0 {
            atoms().true_
        } else {
            atoms().false_
        },
    ];
    let mut map = Term::NIL;
    if arinsal_nif::enif_make_map_from_arrays(env, keys.as_ptr(), values.as_ptr(), 7, &mut map) == 0
    {
        return arinsal_nif::enif_make_badarg(env);
    }
    make_tuple2(env, atoms().ok, map)
}

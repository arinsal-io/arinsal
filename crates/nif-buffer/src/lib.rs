//! OTP 29.1.1 `prim_buffer` NIF library.
//!
//! Each buffer is an `enif` resource containing its binary accumulator, I/O queue, and lock.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c, OTP-29.1.1.

mod raw;
#[cfg(test)]
mod tests;

use std::ffi::{CStr, c_int, c_void};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use arinsal_nif::{
    ERL_NIF_DIRTY_JOB_CPU_BOUND, ERL_NIF_RT_CREATE, ERL_NIF_THR_NORMAL_SCHEDULER, ErlNifEntry,
    ErlNifEnv, ErlNifFunc,
};
use arinsal_term::Term;

const FIND_NIF_RESCHEDULE_SIZE: usize = 1 << 20;

static BUFFER_RESOURCE_TYPE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static AM_OK: AtomicU64 = AtomicU64::new(0);
static AM_ERROR: AtomicU64 = AtomicU64::new(0);
static AM_LOCK_ORDER_VIOLATION: AtomicU64 = AtomicU64::new(0);
static AM_ACQUIRED: AtomicU64 = AtomicU64::new(0);
static AM_BUSY: AtomicU64 = AtomicU64::new(0);
static AM_CONTINUE: AtomicU64 = AtomicU64::new(0);
static AM_OUT_OF_MEMORY: AtomicU64 = AtomicU64::new(0);
static AM_NOT_FOUND: AtomicU64 = AtomicU64::new(0);

/// `nif_funcs`.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:86-96 (nif_funcs), OTP-29.1.1.
static NIF_FUNCS: [ErlNifFunc; 9] = [
    ErlNifFunc::new(c"new", 0, new_nif, 0),
    ErlNifFunc::new(c"size", 1, size_nif, 0),
    ErlNifFunc::new(c"peek_head", 1, peek_head_nif, 0),
    ErlNifFunc::new(c"copying_read", 2, copying_read_nif, 0),
    ErlNifFunc::new(c"write", 2, write_nif, 0),
    ErlNifFunc::new(c"skip", 2, skip_nif, 0),
    ErlNifFunc::new(c"find_byte_index", 2, find_nif, 0),
    ErlNifFunc::new(c"try_lock", 1, trylock_nif, 0),
    ErlNifFunc::new(c"unlock", 1, unlock_nif, 0),
];

/// `ERL_NIF_INIT(prim_buffer, nif_funcs, load, NULL, upgrade, unload)`.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:98 (ERL_NIF_INIT), OTP-29.1.1.
static ENTRY: ErlNifEntry = ErlNifEntry::new(
    c"prim_buffer",
    &NIF_FUNCS,
    Some(load),
    Some(upgrade),
    Some(unload),
);

/// The entry of the statically linked `prim_buffer` library.
pub fn prim_buffer_nif_init() -> &'static ErlNifEntry {
    &ENTRY
}

const LOAD_ATOMS: [(&CStr, &AtomicU64); 8] = [
    (c"ok", &AM_OK),
    (c"error", &AM_ERROR),
    (c"lock_order_violation", &AM_LOCK_ORDER_VIOLATION),
    (c"acquired", &AM_ACQUIRED),
    (c"busy", &AM_BUSY),
    (c"continue", &AM_CONTINUE),
    (c"out_of_memory", &AM_OUT_OF_MEMORY),
    (c"not_found", &AM_NOT_FOUND),
];

/// The atoms and `gc_buffer` resource type shared by the callbacks.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:102-122 (load), OTP-29.1.1.
extern "C" fn load(env: *mut ErlNifEnv, priv_data: *mut *mut c_void, _load_info: Term) -> c_int {
    for (name, atom) in LOAD_ATOMS {
        atom.store(
            arinsal_nif::enif_make_atom(env, name.as_ptr()).word(),
            Ordering::Relaxed,
        );
    }
    let mut tried = 0;
    let resource_type = arinsal_nif::enif_open_resource_type(
        env,
        std::ptr::null(),
        c"gc_buffer".as_ptr(),
        Some(raw::gc_buffer),
        ERL_NIF_RT_CREATE,
        &mut tried,
    );
    BUFFER_RESOURCE_TYPE.store(resource_type, Ordering::Release);
    raw::put_priv(priv_data, std::ptr::null_mut());
    0
}

/// `prim_buffer` has no unload work.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:124-127 (unload), OTP-29.1.1.
extern "C" fn unload(_env: *mut ErlNifEnv, _priv_data: *mut c_void) {}

/// A buffer resource type can only be reinitialized from empty private data.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c:129-144 (upgrade), OTP-29.1.1.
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

fn get_uint64(env: *mut ErlNifEnv, term: Term) -> Option<u64> {
    let mut value = 0;
    (arinsal_nif::enif_get_uint64(env, term, &mut value) != 0).then_some(value)
}

fn get_int(env: *mut ErlNifEnv, term: Term) -> Option<c_int> {
    let mut value = 0;
    (arinsal_nif::enif_get_int(env, term, &mut value) != 0).then_some(value)
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:252-276 (new_nif), OTP-29.1.1.
extern "C" fn new_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    if !matches!(raw::args(argc, argv), Some([])) {
        return arinsal_nif::enif_make_badarg(env);
    }
    let buffer = raw::new_buffer(BUFFER_RESOURCE_TYPE.load(Ordering::Acquire));
    if raw::queue_is_null(buffer) {
        let result = arinsal_nif::enif_raise_exception(env, raw::atom(&AM_OUT_OF_MEMORY));
        arinsal_nif::enif_release_resource(buffer.cast());
        return result;
    }
    let result = arinsal_nif::enif_make_resource(env, buffer.cast());
    arinsal_nif::enif_release_resource(buffer.cast());
    result
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:278-300 (size_nif), OTP-29.1.1.
extern "C" fn size_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let Some([term]) = raw::args(argc, argv) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(buffer) = raw::get_buffer(env, *term, BUFFER_RESOURCE_TYPE.load(Ordering::Acquire))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    arinsal_nif::enif_make_uint64(env, raw::buffer_size(buffer) as u64)
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:302-334 (copying_read_nif), OTP-29.1.1.
extern "C" fn copying_read_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let Some([term, size_term]) = raw::args(argc, argv) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(size) = get_uint64(env, *size_term) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(buffer) = raw::get_buffer(env, *term, BUFFER_RESOURCE_TYPE.load(Ordering::Acquire))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !raw::enqueue_write_accumulator(buffer) {
        return arinsal_nif::enif_raise_exception(env, raw::atom(&AM_OUT_OF_MEMORY));
    }
    if raw::queue_size(buffer) < size as usize {
        return arinsal_nif::enif_make_badarg(env);
    }
    let (result, data) = raw::new_binary(env, size as usize);
    if size > 0 {
        raw::copy_from_queue(buffer, 0, 0, size as usize, data);
        raw::dequeue(buffer, size as usize);
    }
    result
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:336-364 (write_nif), OTP-29.1.1.
extern "C" fn write_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let Some([term, iolist]) = raw::args(argc, argv) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(buffer) = raw::get_buffer(env, *term, BUFFER_RESOURCE_TYPE.load(Ordering::Acquire))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(result) = raw::with_iovec(env, *iolist, |iovec, tail| {
        if !raw::combine_small_writes(buffer, iovec)
            && (!raw::enqueue_write_accumulator(buffer) || !raw::enqueue_iovec(buffer, iovec))
        {
            return arinsal_nif::enif_raise_exception(env, raw::atom(&AM_OUT_OF_MEMORY));
        }
        if arinsal_nif::enif_is_empty_list(env, tail) == 0 {
            return raw::schedule_nif(env, c"write".as_ptr(), 0, write_nif, [*term, tail]);
        }
        raw::atom(&AM_OK)
    }) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    result
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:366-388 (peek_head_nif), OTP-29.1.1.
extern "C" fn peek_head_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let Some([term]) = raw::args(argc, argv) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(buffer) = raw::get_buffer(env, *term, BUFFER_RESOURCE_TYPE.load(Ordering::Acquire))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !raw::enqueue_write_accumulator(buffer) {
        return arinsal_nif::enif_raise_exception(env, raw::atom(&AM_OUT_OF_MEMORY));
    }
    raw::peek_head(env, buffer).unwrap_or_else(|| arinsal_nif::enif_make_badarg(env))
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:390-413 (skip_nif), OTP-29.1.1.
extern "C" fn skip_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let Some([term, size_term]) = raw::args(argc, argv) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(size) = get_uint64(env, *size_term) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(buffer) = raw::get_buffer(env, *term, BUFFER_RESOURCE_TYPE.load(Ordering::Acquire))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !raw::enqueue_write_accumulator(buffer) {
        return arinsal_nif::enif_raise_exception(env, raw::atom(&AM_OUT_OF_MEMORY));
    }
    if raw::queue_size(buffer) < size as usize {
        return arinsal_nif::enif_make_badarg(env);
    }
    raw::dequeue(buffer, size as usize);
    raw::atom(&AM_OK)
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:415-485 (find_nif), OTP-29.1.1.
extern "C" fn find_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let Some([term, needle_term]) = raw::args(argc, argv) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(needle) = get_int(env, *needle_term) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(buffer) = raw::get_buffer(env, *term, BUFFER_RESOURCE_TYPE.load(Ordering::Acquire))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !raw::enqueue_write_accumulator(buffer) {
        return arinsal_nif::enif_raise_exception(env, raw::atom(&AM_OUT_OF_MEMORY));
    }
    if !(0..=255).contains(&needle) {
        return arinsal_nif::enif_make_badarg(env);
    }
    let size = raw::queue_size(buffer);
    if size > FIND_NIF_RESCHEDULE_SIZE / 100 && raw::thread_type() == ERL_NIF_THR_NORMAL_SCHEDULER {
        if size >= FIND_NIF_RESCHEDULE_SIZE {
            return raw::schedule_nif(
                env,
                c"find".as_ptr(),
                ERL_NIF_DIRTY_JOB_CPU_BOUND as c_int,
                find_nif,
                [*term, *needle_term],
            );
        }
        arinsal_nif::enif_consume_timeslice(
            env,
            ((size * 100) / FIND_NIF_RESCHEDULE_SIZE) as c_int,
        );
    }
    match raw::find_byte(buffer, needle as u8) {
        Some(index) => {
            let values = [raw::atom(&AM_OK), arinsal_nif::enif_make_uint64(env, index)];
            arinsal_nif::enif_make_tuple_from_array(env, values.as_ptr(), 2)
        }
        None => raw::atom(&AM_NOT_FOUND),
    }
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:489-501 (trylock_nif), OTP-29.1.1.
extern "C" fn trylock_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let Some([term]) = raw::args(argc, argv) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(buffer) = raw::get_buffer(env, *term, BUFFER_RESOURCE_TYPE.load(Ordering::Acquire))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if raw::try_lock(buffer) {
        raw::atom(&AM_ACQUIRED)
    } else {
        raw::atom(&AM_BUSY)
    }
}

// Port of erts/emulator/nifs/common/prim_buffer_nif.c:503-515 (unlock_nif), OTP-29.1.1.
extern "C" fn unlock_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let Some([term]) = raw::args(argc, argv) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(buffer) = raw::get_buffer(env, *term, BUFFER_RESOURCE_TYPE.load(Ordering::Acquire))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if raw::unlock(buffer) {
        raw::atom(&AM_OK)
    } else {
        arinsal_nif::enif_raise_exception(env, raw::atom(&AM_LOCK_ORDER_VIOLATION))
    }
}

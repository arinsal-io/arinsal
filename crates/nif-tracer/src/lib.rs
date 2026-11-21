//! OTP 29.1.1 `erl_tracer` NIF library, linked into the executable as a static NIF library.
//!
//! `erl_tracer_nif_init` returns the entry used by `erts_static_nif_tab`; Erlang loads it only
//! when `erl_tracer:on_load/0` calls `erlang:load_nif/2`.
// Port of erts/emulator/nifs/common/erl_tracer_nif.c, OTP-29.1.1.

mod raw;

use std::ffi::{CStr, c_int, c_void};
use std::sync::atomic::{AtomicU64, Ordering};

use arinsal_nif::{ErlNifBinary, ErlNifEntry, ErlNifEnv, ErlNifFunc};
use arinsal_term::Term;

static ATOM_CALL: AtomicU64 = AtomicU64::new(0);
static ATOM_COMMAND: AtomicU64 = AtomicU64::new(0);
static ATOM_CPU_TIMESTAMP: AtomicU64 = AtomicU64::new(0);
static ATOM_DISCARD: AtomicU64 = AtomicU64::new(0);
static ATOM_EXCEPTION_FROM: AtomicU64 = AtomicU64::new(0);
static ATOM_EXTRA: AtomicU64 = AtomicU64::new(0);
static ATOM_MATCH_SPEC_RESULT: AtomicU64 = AtomicU64::new(0);
static ATOM_MONOTONIC: AtomicU64 = AtomicU64::new(0);
static ATOM_OK: AtomicU64 = AtomicU64::new(0);
static ATOM_REMOVE: AtomicU64 = AtomicU64::new(0);
static ATOM_RETURN_FROM: AtomicU64 = AtomicU64::new(0);
static ATOM_SCHEDULER_ID: AtomicU64 = AtomicU64::new(0);
static ATOM_SEND: AtomicU64 = AtomicU64::new(0);
static ATOM_SEND_TO_NON_EXISTING_PROCESS: AtomicU64 = AtomicU64::new(0);
static ATOM_SEQ_TRACE: AtomicU64 = AtomicU64::new(0);
static ATOM_SPAWN: AtomicU64 = AtomicU64::new(0);
static ATOM_STRICT_MONOTONIC: AtomicU64 = AtomicU64::new(0);
static ATOM_TIMESTAMP: AtomicU64 = AtomicU64::new(0);
static ATOM_TRACE: AtomicU64 = AtomicU64::new(0);
static ATOM_TRACE_STATUS: AtomicU64 = AtomicU64::new(0);
static ATOM_TRACE_TS: AtomicU64 = AtomicU64::new(0);
static ATOM_TRUE: AtomicU64 = AtomicU64::new(0);
static ATOM_GC_MINOR_START: AtomicU64 = AtomicU64::new(0);
static ATOM_GC_MINOR_END: AtomicU64 = AtomicU64::new(0);
static ATOM_GC_MAJOR_START: AtomicU64 = AtomicU64::new(0);
static ATOM_GC_MAJOR_END: AtomicU64 = AtomicU64::new(0);

/// `nif_funcs`.
// Port of erts/emulator/nifs/common/erl_tracer_nif.c (nif_funcs), OTP-29.1.1.
static NIF_FUNCS: [ErlNifFunc; 2] = [
    ErlNifFunc::new(c"enabled", 3, enabled, 0),
    ErlNifFunc::new(c"trace", 5, trace, 0),
];

/// `ERL_NIF_INIT(erl_tracer, nif_funcs, load, NULL, upgrade, unload)`.
// Port of erts/emulator/nifs/common/erl_tracer_nif.c (ERL_NIF_INIT), OTP-29.1.1.
static ENTRY: ErlNifEntry = ErlNifEntry::new(
    c"erl_tracer",
    &NIF_FUNCS,
    Some(load),
    Some(upgrade),
    Some(unload),
);

/// The entry of the static `erl_tracer` library.
pub fn erl_tracer_nif_init() -> &'static ErlNifEntry {
    &ENTRY
}

fn atom(slot: &AtomicU64) -> Term {
    Term::from_immed_word(slot.load(Ordering::Acquire))
        .expect("erl_tracer load initialized its static atoms")
}

fn load_atom(env: *mut ErlNifEnv, slot: &AtomicU64, name: &'static CStr) {
    slot.store(
        arinsal_nif::enif_make_atom(env, name.as_ptr()).word(),
        Ordering::Release,
    );
}

/// Create the static atoms and clear `priv_data`.
// Port of erts/emulator/nifs/common/erl_tracer_nif.c (load), OTP-29.1.1.
extern "C" fn load(env: *mut ErlNifEnv, priv_data: *mut *mut c_void, _load_info: Term) -> c_int {
    load_atom(env, &ATOM_CALL, c"call");
    load_atom(env, &ATOM_COMMAND, c"command");
    load_atom(env, &ATOM_CPU_TIMESTAMP, c"cpu_timestamp");
    load_atom(env, &ATOM_DISCARD, c"discard");
    load_atom(env, &ATOM_EXCEPTION_FROM, c"exception_from");
    load_atom(env, &ATOM_EXTRA, c"extra");
    load_atom(env, &ATOM_MATCH_SPEC_RESULT, c"match_spec_result");
    load_atom(env, &ATOM_MONOTONIC, c"monotonic");
    load_atom(env, &ATOM_OK, c"ok");
    load_atom(env, &ATOM_REMOVE, c"remove");
    load_atom(env, &ATOM_RETURN_FROM, c"return_from");
    load_atom(env, &ATOM_SCHEDULER_ID, c"scheduler_id");
    load_atom(env, &ATOM_SEND, c"send");
    load_atom(
        env,
        &ATOM_SEND_TO_NON_EXISTING_PROCESS,
        c"send_to_non_existing_process",
    );
    load_atom(env, &ATOM_SEQ_TRACE, c"seq_trace");
    load_atom(env, &ATOM_SPAWN, c"spawn");
    load_atom(env, &ATOM_STRICT_MONOTONIC, c"strict_monotonic");
    load_atom(env, &ATOM_TIMESTAMP, c"timestamp");
    load_atom(env, &ATOM_TRACE, c"trace");
    load_atom(env, &ATOM_TRACE_STATUS, c"trace_status");
    load_atom(env, &ATOM_TRACE_TS, c"trace_ts");
    load_atom(env, &ATOM_TRUE, c"true");
    load_atom(env, &ATOM_GC_MINOR_START, c"gc_minor_start");
    load_atom(env, &ATOM_GC_MINOR_END, c"gc_minor_end");
    load_atom(env, &ATOM_GC_MAJOR_START, c"gc_major_start");
    load_atom(env, &ATOM_GC_MAJOR_END, c"gc_major_end");
    raw::put_priv(priv_data, std::ptr::null_mut());
    0
}

/// Refuse upgrades with private state, otherwise re-run `load`.
// Port of erts/emulator/nifs/common/erl_tracer_nif.c (upgrade), OTP-29.1.1.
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

/// `erl_tracer` has no unload work.
// Port of erts/emulator/nifs/common/erl_tracer_nif.c (unload), OTP-29.1.1.
extern "C" fn unload(_env: *mut ErlNifEnv, _priv_data: *mut c_void) {}

/// Select a trace action from tracer liveness and whether the tracer is its tracee.
// Port of erts/emulator/nifs/common/erl_tracer_nif.c (enabled), OTP-29.1.1.
extern "C" fn enabled(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 3);
    let ret = if arinsal_nif::enif_is_identical(argv[0], atom(&ATOM_TRACE_STATUS)) != 0 {
        atom(&ATOM_REMOVE)
    } else {
        atom(&ATOM_DISCARD)
    };

    let mut to_pid = Term::NIL;
    let mut to_port = Term::NIL;
    if arinsal_nif::enif_get_local_pid(env, argv[1], &mut to_pid) != 0 {
        if arinsal_nif::enif_is_process_alive(env, &to_pid) == 0 {
            return ret;
        }
    } else if arinsal_nif::enif_get_local_port(env, argv[1], &mut to_port) != 0 {
        if arinsal_nif::enif_is_port_alive(env, &to_port) == 0 {
            return ret;
        }
    } else {
        return ret;
    }

    if arinsal_nif::enif_is_identical(argv[1], argv[2]) != 0 {
        return atom(&ATOM_DISCARD);
    }
    atom(&ATOM_TRACE)
}

fn timestamp(env: *mut ErlNifEnv, value: Term) -> Option<Term> {
    if arinsal_nif::enif_is_identical(value, atom(&ATOM_MONOTONIC)) != 0 {
        let monotonic = arinsal_nif::enif_monotonic_time(3); // ERL_NIF_NSEC
        return Some(arinsal_nif::enif_make_int64(env, monotonic));
    }
    if arinsal_nif::enif_is_identical(value, atom(&ATOM_STRICT_MONOTONIC)) != 0 {
        let monotonic = arinsal_nif::enif_make_int64(env, arinsal_nif::enif_monotonic_time(3));
        let unique = arinsal_nif::enif_make_unique_integer(env, 2); // ERL_NIF_UNIQUE_MONOTONIC
        let terms = [monotonic, unique];
        return Some(arinsal_nif::enif_make_tuple_from_array(
            env,
            terms.as_ptr(),
            terms.len() as u32,
        ));
    }
    if arinsal_nif::enif_is_identical(value, atom(&ATOM_TIMESTAMP)) != 0 {
        return Some(arinsal_nif::enif_now_time(env));
    }
    if arinsal_nif::enif_is_identical(value, atom(&ATOM_CPU_TIMESTAMP)) != 0 {
        return Some(arinsal_nif::enif_cpu_time(env));
    }
    None
}

/// Build and deliver the trace message to the configured pid or port.
// Port of erts/emulator/nifs/common/erl_tracer_nif.c (trace), OTP-29.1.1.
extern "C" fn trace(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 5);
    let mut to_pid = Term::NIL;
    let mut to_port = Term::NIL;
    let mut is_port = false;
    if arinsal_nif::enif_get_local_pid(env, argv[1], &mut to_pid) == 0 {
        if arinsal_nif::enif_get_local_port(env, argv[1], &mut to_port) == 0 {
            debug_assert!(false, "enabled/3 validated tracer state");
            return atom(&ATOM_OK);
        }
        is_port = true;
    }

    let opts = argv[4];
    let mut opts_size = 0;
    if arinsal_nif::enif_get_map_size(env, opts, &mut opts_size) == 0 {
        opts_size = 0;
    }

    let mut tuple = [Term::NIL; 8];
    let mut tuple_size = 0;
    let mut value = Term::NIL;
    if opts_size != 0
        && arinsal_nif::enif_get_map_value(env, opts, atom(&ATOM_EXTRA), &mut value) != 0
    {
        tuple[tuple_size] = atom(&ATOM_TRACE);
        tuple_size += 1;
        tuple[tuple_size] = argv[2];
        tuple_size += 1;
        tuple[tuple_size] = argv[0];
        tuple_size += 1;
        tuple[tuple_size] = argv[3];
        tuple_size += 1;
        tuple[tuple_size] = value;
        tuple_size += 1;
    } else if arinsal_nif::enif_is_identical(argv[0], atom(&ATOM_SEQ_TRACE)) != 0 {
        tuple[tuple_size] = atom(&ATOM_SEQ_TRACE);
        tuple_size += 1;
        tuple[tuple_size] = argv[2];
        tuple_size += 1;
        tuple[tuple_size] = argv[3];
        tuple_size += 1;
    } else {
        tuple[tuple_size] = atom(&ATOM_TRACE);
        tuple_size += 1;
        tuple[tuple_size] = argv[2];
        tuple_size += 1;
        tuple[tuple_size] = argv[0];
        tuple_size += 1;
        tuple[tuple_size] = argv[3];
        tuple_size += 1;
    }

    value = Term::NIL;
    if opts_size != 0
        && arinsal_nif::enif_get_map_value(env, opts, atom(&ATOM_MATCH_SPEC_RESULT), &mut value)
            != 0
    {
        tuple[tuple_size] = value;
        tuple_size += 1;
    }
    value = Term::NIL;
    if opts_size != 0
        && arinsal_nif::enif_get_map_value(env, opts, atom(&ATOM_SCHEDULER_ID), &mut value) != 0
    {
        tuple[tuple_size] = value;
        tuple_size += 1;
    }
    value = Term::NIL;
    if opts_size != 0
        && arinsal_nif::enif_get_map_value(env, opts, atom(&ATOM_TIMESTAMP), &mut value) != 0
    {
        let Some(timestamp) = timestamp(env, value) else {
            debug_assert!(false, "timestamp option is an erl_tracer timestamp atom");
            return atom(&ATOM_OK);
        };
        tuple[tuple_size] = timestamp;
        tuple_size += 1;
        if arinsal_nif::enif_is_identical(tuple[0], atom(&ATOM_TRACE)) != 0 {
            tuple[0] = atom(&ATOM_TRACE_TS);
        }
    }

    let message = arinsal_nif::enif_make_tuple_from_array(env, tuple.as_ptr(), tuple_size as u32);
    if is_port {
        let mut binary = ErlNifBinary::default();
        let encoded = arinsal_nif::enif_term_to_binary(env, message, &mut binary);
        if encoded != 0 {
            let message = arinsal_nif::enif_make_binary(env, &mut binary);
            arinsal_nif::enif_port_command(env, &to_port, std::ptr::null_mut(), message);
            arinsal_nif::enif_release_binary(&mut binary);
        }
    } else {
        arinsal_nif::enif_send(env, &to_pid, std::ptr::null_mut(), message);
    }
    atom(&ATOM_OK)
}

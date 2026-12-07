//! Independent environments, time, and ETF.
use crate::raw::{cstr, deref, deref_mut, slice};
use crate::{ErlNifBinary, ErlNifEnv, put, terms};
use arinsal_term::{Term, TermBuilder, from_owned};
use std::ffi::{c_char, c_int, c_uint};
use std::hint::black_box;
use std::ptr;

#[inline(never)]
pub extern "C" fn enif_alloc_env() -> *mut ErlNifEnv {
    crate::raw::alloc_message_env()
}
#[inline(never)]
pub extern "C" fn enif_free_env(e: *mut ErlNifEnv) {
    crate::raw::free_message_env(e);
}
#[inline(never)]
pub extern "C" fn enif_clear_env(e: *mut ErlNifEnv) {
    crate::raw::clear_message_env(e);
}
#[inline(never)]
pub extern "C" fn enif_compare_monitors(a: *const [u8; 32], b: *const [u8; 32]) -> c_int {
    if a.is_null() || b.is_null() {
        return 0;
    };
    // SAFETY: The NIF caller or VM hook retains this storage for the callback.
    unsafe { (*a).cmp(&*b) as c_int }
}
#[inline(never)]
pub extern "C" fn enif_make_monitor_term(e: *mut ErlNifEnv, m: *const [u8; 32]) -> Term {
    if m.is_null() {
        return terms::enif_make_badarg(e);
    };
    // SAFETY: The NIF caller or VM hook retains this storage for the callback.
    let bytes = deref(m);
    let id = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
    // SAFETY: The NIF caller or VM hook retains this storage for the callback.
    let env = deref_mut(e);
    TermBuilder::new(&mut env.heap).local_ref(arinsal_erts_process::unique::ordinary_ref_words(id))
}

#[inline(never)]
pub extern "C" fn enif_term_to_binary(
    _e: *mut ErlNifEnv,
    value: Term,
    out: *mut ErlNifBinary,
) -> c_int {
    if out.is_null() {
        return 0;
    };
    let Ok(encoded) = arinsal_external::encode_term_to_binary(value) else {
        return 0;
    };
    if terms::enif_alloc_binary(encoded.len(), out) == 0 {
        return 0;
    };
    // SAFETY: The NIF caller or VM hook retains this storage for the callback.
    unsafe { ptr::copy_nonoverlapping(encoded.as_ptr(), (*out).data, encoded.len()) };
    1
}
#[inline(never)]
pub extern "C" fn enif_binary_to_term(
    e: *mut ErlNifEnv,
    data: *const u8,
    len: usize,
    out: *mut Term,
    opts: c_uint,
) -> usize {
    if data.is_null() || out.is_null() || !matches!(opts, 0 | 0x20000000) {
        return 0;
    };
    // SAFETY: The NIF caller or VM hook retains this storage for the callback.
    let bytes = slice(data, len);
    let Ok((owned, consumed)) = arinsal_etf::decode_prefix(bytes) else {
        return 0;
    };
    // ERL_NIF_BIN2TERM_SAFE: a term that would create an atom fails (binary_to_term/2 [safe]).
    if opts == 0x2000_0000 && has_new_atom(&owned) {
        return 0;
    }
    // SAFETY: The NIF caller or VM hook retains this storage for the callback.
    let env = deref_mut(e);
    let Ok(decoded) = from_owned(&owned, &mut env.heap) else {
        return 0;
    };
    put(out, decoded);
    consumed
}

/// Whether decoding `term` would create an atom (or a node name).
fn has_new_atom(term: &arinsal_etf::OwnedTerm) -> bool {
    use arinsal_etf::OwnedTerm as T;
    let new = |name: &str| arinsal_term::global_atoms().get(name).is_none();
    match term {
        T::Atom(name) => new(name),
        T::List { elems, tail } => elems.iter().any(has_new_atom) || has_new_atom(tail),
        T::Tuple(items) => items.iter().any(has_new_atom),
        T::Map(pairs) => pairs
            .iter()
            .any(|(k, v)| has_new_atom(k) || has_new_atom(v)),
        T::Pid { node, .. } | T::Port { node, .. } | T::Ref { node, .. } => new(node),
        T::Export {
            module, function, ..
        } => new(module) || new(function),
        T::Fun {
            module,
            pid,
            free_vars,
            ..
        } => new(module) || has_new_atom(pid) || free_vars.iter().any(has_new_atom),
        T::Record {
            module,
            name,
            fields,
            ..
        } => {
            new(module)
                || new(name)
                || fields
                    .iter()
                    .any(|(field, value)| new(field) || has_new_atom(value))
        }
        _ => false,
    }
}

fn freq(unit: c_int) -> Option<i128> {
    match unit {
        0 => Some(1),
        1 => Some(1_000),
        2 => Some(1_000_000),
        3 => Some(1_000_000_000),
        _ => None,
    }
}
#[inline(never)]
pub extern "C" fn enif_convert_time_unit(n: i64, from: c_int, to: c_int) -> i64 {
    let (Some(f), Some(t)) = (freq(from), freq(to)) else {
        return i64::MIN;
    };
    i64::try_from((n as i128 * t).div_euclid(f)).unwrap_or(i64::MIN)
}
/// Port of erts/emulator/beam/erl_nif.c (enif_monotonic_time, enif_time_offset,
/// enif_now_time), OTP-29.1.1: the clocks are the ones of `erlang:monotonic_time/0`,
/// `erlang:time_offset/0` and `erlang:now/0`.
fn convert_nanos(nanos: i128, unit: c_int) -> i64 {
    let Some(f) = freq(unit) else { return i64::MIN };
    i64::try_from((nanos * f).div_euclid(1_000_000_000)).unwrap_or(i64::MIN)
}
#[inline(never)]
pub extern "C" fn enif_monotonic_time(unit: c_int) -> i64 {
    convert_nanos(
        arinsal_erts_process::erl_time_sup::monotonic_time_nanos(),
        unit,
    )
}
#[inline(never)]
pub extern "C" fn enif_time_offset(unit: c_int) -> i64 {
    match arinsal_erts_process::erl_time_sup::time_offset_nanos_value() {
        Some(offset) => convert_nanos(offset, unit),
        None => i64::MIN,
    }
}
#[inline(never)]
pub extern "C" fn enif_now_time(e: *mut ErlNifEnv) -> Term {
    let Some(micros) = arinsal_erts_process::erl_time_sup::next_now_micros() else {
        return terms::enif_make_badarg(e);
    };
    let parts = [
        Term::small(micros / 1_000_000_000_000).unwrap(),
        Term::small((micros / 1_000_000) % 1_000_000).unwrap(),
        Term::small(micros % 1_000_000).unwrap(),
    ];
    terms::enif_make_tuple_from_array(e, parts.as_ptr(), 3)
}
#[inline(never)]
pub extern "C" fn enif_cpu_time(e: *mut ErlNifEnv) -> Term {
    unsafe extern "C" {
        fn arinsal_nif_cpu_micros() -> i64;
    }
    // SAFETY: the shim reads the OS process clock and owns no Rust state.
    let micros = unsafe { arinsal_nif_cpu_micros() };
    if micros < 0 {
        return terms::enif_make_badarg(e);
    }
    let parts = [
        Term::small(micros / 1_000_000_000).unwrap(),
        Term::small((micros / 1_000_000) % 1000).unwrap(),
        Term::small(micros % 1_000_000).unwrap(),
    ];
    terms::enif_make_tuple_from_array(e, parts.as_ptr(), 3)
}
// Port of erts/emulator/beam/erl_bif_unique.c (enif_make_unique_integer via
// erts_make_unique_integer): ERL_NIF_UNIQUE_POSITIVE is 1, ERL_NIF_UNIQUE_MONOTONIC is 2.
#[inline(never)]
pub extern "C" fn enif_make_unique_integer(e: *mut ErlNifEnv, properties: c_int) -> Term {
    let positive = properties & 1 != 0;
    if properties & 2 != 0 {
        let value = if positive {
            arinsal_erts_process::unique::next_unique_monotonic_positive()
        } else {
            arinsal_erts_process::unique::next_unique_monotonic()
        };
        let env = deref_mut(e);
        return TermBuilder::new(&mut env.heap).int_from_i128(value);
    }
    let value = arinsal_erts_process::unique::next_unique_integer(positive);
    let env = deref_mut(e);
    TermBuilder::new(&mut env.heap).int_from_i128(value)
}
#[inline(never)]
pub extern "C" fn enif_getenv(key: *const c_char, value: *mut c_char, size: *mut usize) -> c_int {
    if key.is_null() || size.is_null() {
        return -1;
    };
    // SAFETY: The NIF caller or VM hook retains this storage for the callback.
    let key = cstr(key).to_string_lossy();
    let Ok(s) = std::env::var(key.as_ref()) else {
        return 1;
    };
    let data = s.as_bytes();
    // SAFETY: The NIF caller or VM hook retains this storage for the callback.
    let cap = unsafe { *size };
    put(size, data.len() + 1);
    if cap < data.len() + 1 || value.is_null() {
        return -2;
    };
    // SAFETY: The NIF caller or VM hook retains this storage for the callback.
    unsafe {
        ptr::copy_nonoverlapping(data.as_ptr(), value.cast(), data.len());
        *value.add(data.len()) = 0
    };
    0
}
pub(crate) fn retain_exports() {
    let exports: &[usize] = &[
        enif_alloc_env as *const () as usize,
        enif_free_env as *const () as usize,
        enif_term_to_binary as *const () as usize,
        enif_binary_to_term as *const () as usize,
    ];
    black_box(exports);
}

/// The exported C symbols of this file's `enif_*` functions, which dynamically loaded NIF
/// libraries resolve by name. Static NIFs call the Rust items above directly.
// Port of erts/emulator/beam/erl_nif.h (the `enif_*` API of a NIF library), OTP-29.1.1.
mod dyn_export {
    use super::*;
    #[unsafe(no_mangle)]
    extern "C" fn enif_alloc_env() -> *mut ErlNifEnv {
        super::enif_alloc_env()
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_free_env(a0: *mut ErlNifEnv) {
        super::enif_free_env(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_clear_env(a0: *mut ErlNifEnv) {
        super::enif_clear_env(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_compare_monitors(a0: *const [u8; 32], a1: *const [u8; 32]) -> c_int {
        super::enif_compare_monitors(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_monitor_term(a0: *mut ErlNifEnv, a1: *const [u8; 32]) -> Term {
        super::enif_make_monitor_term(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_term_to_binary(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut ErlNifBinary,
    ) -> c_int {
        super::enif_term_to_binary(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_binary_to_term(
        a0: *mut ErlNifEnv,
        a1: *const u8,
        a2: usize,
        a3: *mut Term,
        a4: c_uint,
    ) -> usize {
        super::enif_binary_to_term(a0, a1, a2, a3, a4)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_convert_time_unit(a0: i64, a1: c_int, a2: c_int) -> i64 {
        super::enif_convert_time_unit(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_monotonic_time(a0: c_int) -> i64 {
        super::enif_monotonic_time(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_time_offset(a0: c_int) -> i64 {
        super::enif_time_offset(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_now_time(a0: *mut ErlNifEnv) -> Term {
        super::enif_now_time(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_cpu_time(a0: *mut ErlNifEnv) -> Term {
        super::enif_cpu_time(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_unique_integer(a0: *mut ErlNifEnv, a1: c_int) -> Term {
        super::enif_make_unique_integer(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_getenv(a0: *const c_char, a1: *mut c_char, a2: *mut usize) -> c_int {
        super::enif_getenv(a0, a1, a2)
    }
}

//! Term-oriented NIF entry points.
// Port of erts/emulator/beam/erl_nif.c, OTP-29.1.1.
use crate::raw::{
    binary_view, cons, cstr, deref_mut, float_view, list_iter, slice, tuple_view,
    write_empty_iolist_binary, write_inspected_binary,
};
use crate::{ErlNifBinary, ErlNifEnv, bits, put, term};
use arinsal_term::{
    Term, TermBuilder, TermKind, cmp, copy_term, exact_eq, global_atoms, internal_salted_hash,
    make_hash2, size_object,
};
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::hint::black_box;
use std::ptr;

fn env<'a>(p: *mut ErlNifEnv) -> &'a mut ErlNifEnv {
    // SAFETY: all NIF callbacks are passed a live host environment.
    deref_mut(p)
}
fn integer(t: Term) -> Option<i128> {
    if let Some(n) = t.as_small() {
        return Some(n as i128);
    }
    // SAFETY: caller keeps the term's heap live during inspection.
    arinsal_term::raw::bignum_to_i128(t)
}
fn atom_text(t: Term) -> Option<&'static str> {
    global_atoms().text(t.as_atom()?)
}
fn decode(bytes: &[u8], encoding: c_int) -> Option<String> {
    match encoding {
        1 => Some(bytes.iter().map(|b| char::from(*b)).collect()),
        2 => std::str::from_utf8(bytes).ok().map(str::to_owned),
        _ => None,
    }
}
fn encode(text: &str, encoding: c_int) -> Option<Vec<u8>> {
    match encoding {
        1 => text.chars().map(|c| u8::try_from(c as u32).ok()).collect(),
        2 => Some(text.as_bytes().to_vec()),
        _ => None,
    }
}
fn binary_bytes(t: Term) -> Option<&'static [u8]> {
    // SAFETY: the caller owns the term's live heap throughout this ABI call.
    let view = binary_view(t)?;
    if view.start_bit() % 8 != 0 || view.bit_len() % 8 != 0 {
        return None;
    }
    // SAFETY: the returned slice is used only during the live callback.
    Some(
        // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
        unsafe {
            std::slice::from_raw_parts(
                view.bytes().as_ptr().add(view.start_bit() / 8),
                view.bit_len() / 8,
            )
        },
    )
}
/// `ERL_ONHEAP_BINARY_LIMIT` (erl_bits.h).
const ERL_ONHEAP_BINARY_LIMIT: usize = 64;

fn built(
    e: &mut ErlNifEnv,
    f: impl FnOnce(&mut TermBuilder<'_, super::EnvHeap>) -> Result<Term, arinsal_term::TermError>,
) -> Term {
    f(&mut TermBuilder::new(&mut e.heap)).unwrap_or_else(|_| enif_make_badarg(e))
}
#[inline(never)]
pub extern "C" fn enif_priv_data(e: *mut ErlNifEnv) -> *mut c_void {
    // Port of erts/emulator/beam/erl_nif.c (enif_priv_data), OTP-29.1.1.
    env(e).module_nif().expect("a module NIF").priv_data()
}
#[inline(never)]
pub extern "C" fn enif_alloc(n: usize) -> *mut c_void {
    // Port of erts/emulator/beam/erl_nif.c (enif_alloc: erts_alloc_fnf ERTS_ALC_T_NIF), OTP-29.1.1.
    arinsal_alloc::typed::driver_alloc(n).cast()
}
#[inline(never)]
pub extern "C" fn enif_realloc(p: *mut c_void, n: usize) -> *mut c_void {
    arinsal_alloc::typed::driver_realloc(p.cast(), n).cast()
}
#[inline(never)]
pub extern "C" fn enif_free(p: *mut c_void) {
    arinsal_alloc::typed::driver_free(p.cast());
}

macro_rules! is_kind { ($name:ident, $($pat:pat_param)|+) => {
    #[inline(never)] pub extern "C" fn $name(_: *mut ErlNifEnv, t: Term) -> c_int { i32::from(matches!(t.classify(), $($pat)|+)) }
}; }
is_kind!(enif_is_atom, TermKind::Atom);
is_kind!(enif_is_ref, TermKind::Ref);
is_kind!(enif_is_fun, TermKind::Fun);
is_kind!(enif_is_pid, TermKind::Pid);
is_kind!(enif_is_port, TermKind::Port);
is_kind!(enif_is_map, TermKind::Map);
is_kind!(enif_is_tuple, TermKind::Tuple);
is_kind!(enif_is_number, TermKind::Number);
is_kind!(enif_is_list, TermKind::List | TermKind::Nil);
#[inline(never)]
pub extern "C" fn enif_is_empty_list(_: *mut ErlNifEnv, t: Term) -> c_int {
    i32::from(t == Term::NIL)
}
#[inline(never)]
pub extern "C" fn enif_is_binary(_: *mut ErlNifEnv, t: Term) -> c_int {
    // Port of erts/emulator/beam/erl_nif.c:1248-1251 (enif_is_binary), OTP-29.1.1:
    // `is_bitstring(term) && TAIL_BITS(bitstring_size(term)) == 0`. An unaligned
    // sub-binary whose size is a whole number of bytes is still a binary.
    i32::from(binary_view(t).is_some_and(|view| view.bit_len().is_multiple_of(8)))
}
#[inline(never)]
pub extern "C" fn enif_is_identical(a: Term, b: Term) -> c_int {
    i32::from(exact_eq(a, b))
}
#[inline(never)]
pub extern "C" fn enif_compare(a: Term, b: Term) -> c_int {
    // Port of erts/emulator/beam/erl_nif.c (enif_compare), OTP-29.1.1.
    cmp(a, b).signum() as c_int
}
#[inline(never)]
pub extern "C" fn enif_hash(kind: c_int, t: Term, salt: u64) -> u64 {
    match kind {
        1 => internal_salted_hash(t, salt),
        2 => (make_hash2(t) & ((1 << 27) - 1)) as u64,
        _ => 0,
    }
}
#[inline(never)]
pub extern "C" fn enif_term_size(t: Term) -> usize {
    size_object(t) * size_of::<u64>()
}
#[inline(never)]
pub extern "C" fn enif_term_type(_: *mut ErlNifEnv, t: Term) -> c_int {
    match t.classify() {
        TermKind::Atom => 1,
        TermKind::Bitstring => 2,
        // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
        TermKind::Number if t.as_small().is_none() && float_view(t).is_some() => 3,
        TermKind::Number => 5,
        TermKind::Fun => 4,
        TermKind::List | TermKind::Nil => 6,
        TermKind::Map => 7,
        TermKind::Pid => 8,
        TermKind::Port => 9,
        TermKind::Ref => 10,
        TermKind::Tuple => 11,
        _ => -1,
    }
}

#[inline(never)]
pub extern "C" fn enif_get_long(_: *mut ErlNifEnv, t: Term, out: *mut c_long) -> c_int {
    if let Some(n) = integer(t).and_then(|n| c_long::try_from(n).ok()) {
        if !out.is_null() {
            put(out, n)
        }
        1
    } else {
        0
    }
}
#[inline(never)]
pub extern "C" fn enif_get_int(_: *mut ErlNifEnv, t: Term, out: *mut c_int) -> c_int {
    if let Some(n) = integer(t).and_then(|n| c_int::try_from(n).ok()) {
        if !out.is_null() {
            put(out, n)
        }
        1
    } else {
        0
    }
}
#[inline(never)]
pub extern "C" fn enif_get_ulong(_: *mut ErlNifEnv, t: Term, out: *mut c_ulong) -> c_int {
    if let Some(n) = integer(t).and_then(|n| c_ulong::try_from(n).ok()) {
        if !out.is_null() {
            put(out, n)
        }
        1
    } else {
        0
    }
}
#[inline(never)]
pub extern "C" fn enif_get_uint(_: *mut ErlNifEnv, t: Term, out: *mut c_uint) -> c_int {
    if let Some(n) = integer(t).and_then(|n| c_uint::try_from(n).ok()) {
        if !out.is_null() {
            put(out, n)
        }
        1
    } else {
        0
    }
}
#[inline(never)]
pub extern "C" fn enif_get_double(_: *mut ErlNifEnv, t: Term, out: *mut f64) -> c_int {
    if let Some(n) =
        // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
        float_view(t)
    {
        if !out.is_null() {
            put(out, n.get())
        }
        1
    } else {
        0
    }
}
#[inline(never)]
pub extern "C" fn enif_make_long(e: *mut ErlNifEnv, n: c_long) -> Term {
    TermBuilder::new(&mut env(e).heap).int_from_i64(n)
}
#[inline(never)]
pub extern "C" fn enif_make_int(e: *mut ErlNifEnv, n: c_int) -> Term {
    enif_make_long(e, n as c_long)
}
#[inline(never)]
pub extern "C" fn enif_make_ulong(e: *mut ErlNifEnv, n: c_ulong) -> Term {
    TermBuilder::new(&mut env(e).heap).int_from_i128(n as i128)
}
#[inline(never)]
pub extern "C" fn enif_make_uint(e: *mut ErlNifEnv, n: c_uint) -> Term {
    enif_make_ulong(e, n as c_ulong)
}
#[inline(never)]
pub extern "C" fn enif_get_int64(e: *mut ErlNifEnv, t: Term, out: *mut i64) -> c_int {
    enif_get_long(e, t, out)
}
#[inline(never)]
pub extern "C" fn enif_get_uint64(e: *mut ErlNifEnv, t: Term, out: *mut u64) -> c_int {
    enif_get_ulong(e, t, out)
}
#[inline(never)]
pub extern "C" fn enif_make_int64(e: *mut ErlNifEnv, n: i64) -> Term {
    enif_make_long(e, n)
}
#[inline(never)]
pub extern "C" fn enif_make_uint64(e: *mut ErlNifEnv, n: u64) -> Term {
    enif_make_ulong(e, n)
}
#[inline(never)]
pub extern "C" fn enif_make_double(e: *mut ErlNifEnv, n: f64) -> Term {
    // Port of erts/emulator/beam/erl_nif.c:2203 (enif_make_double): NaN and infinity raise badarg.
    if !n.is_finite() {
        return enif_make_badarg(e);
    }
    TermBuilder::new(&mut env(e).heap).float(n)
}

#[inline(never)]
pub extern "C" fn enif_make_atom(e: *mut ErlNifEnv, name: *const c_char) -> Term {
    if name.is_null() {
        return enif_make_badarg(e);
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let bytes = cstr(name).to_bytes();
    enif_make_atom_len(e, bytes.as_ptr().cast(), bytes.len())
}
#[inline(never)]
pub extern "C" fn enif_make_atom_len(e: *mut ErlNifEnv, name: *const c_char, len: usize) -> Term {
    if name.is_null() {
        return enif_make_badarg(e);
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let bytes = slice(name.cast::<u8>(), len);
    let Some(s) = decode(bytes, 1) else {
        return enif_make_badarg(e);
    };
    global_atoms()
        .intern(&s)
        .map(Term::atom)
        .unwrap_or_else(|_| enif_make_badarg(e))
}
#[inline(never)]
pub extern "C" fn enif_make_existing_atom(
    e: *mut ErlNifEnv,
    name: *const c_char,
    out: *mut Term,
    enc: c_int,
) -> c_int {
    if name.is_null() {
        return 0;
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let bytes = cstr(name).to_bytes();
    enif_make_existing_atom_len(e, bytes.as_ptr().cast(), bytes.len(), out, enc)
}
#[inline(never)]
pub extern "C" fn enif_make_existing_atom_len(
    _: *mut ErlNifEnv,
    name: *const c_char,
    len: usize,
    out: *mut Term,
    enc: c_int,
) -> c_int {
    if name.is_null() {
        return 0;
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let bytes = slice(name.cast::<u8>(), len);
    let Some(s) = decode(bytes, enc) else {
        return 0;
    };
    if let Some(a) = global_atoms().get(&s) {
        if !out.is_null() {
            put(out, Term::atom(a))
        };
        1
    } else {
        0
    }
}
#[inline(never)]
pub extern "C" fn enif_make_new_atom(
    e: *mut ErlNifEnv,
    name: *const c_char,
    out: *mut Term,
    enc: c_int,
) -> c_int {
    if name.is_null() {
        return 0;
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let bytes = cstr(name).to_bytes();
    enif_make_new_atom_len(e, bytes.as_ptr().cast(), bytes.len(), out, enc)
}
#[inline(never)]
pub extern "C" fn enif_make_new_atom_len(
    _: *mut ErlNifEnv,
    name: *const c_char,
    len: usize,
    out: *mut Term,
    enc: c_int,
) -> c_int {
    if name.is_null() {
        return 0;
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let bytes = slice(name.cast::<u8>(), len);
    let Some(s) = decode(bytes, enc) else {
        return 0;
    };
    if let Ok(a) = global_atoms().intern(&s) {
        if !out.is_null() {
            put(out, Term::atom(a))
        };
        1
    } else {
        0
    }
}
#[inline(never)]
pub extern "C" fn enif_get_atom_length(
    _: *mut ErlNifEnv,
    t: Term,
    out: *mut c_uint,
    enc: c_int,
) -> c_int {
    let Some(bytes) = atom_text(t).and_then(|s| encode(s, enc)) else {
        return 0;
    };
    if !out.is_null() {
        put(out, bytes.len() as c_uint)
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_get_atom(
    _: *mut ErlNifEnv,
    t: Term,
    out: *mut c_char,
    len: c_uint,
    enc: c_int,
) -> c_int {
    let Some(bytes) = atom_text(t).and_then(|s| encode(s, enc)) else {
        return 0;
    };
    if out.is_null() || len as usize <= bytes.len() {
        return 0;
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast(), bytes.len());
        *out.add(bytes.len()) = 0
    };
    (bytes.len() + 1) as c_int
}
#[inline(never)]
pub extern "C" fn enif_get_atom_cache_index(_: *mut ErlNifEnv, t: Term, out: *mut c_uint) -> c_int {
    if let Some(a) = t.as_atom() {
        if !out.is_null() {
            put(out, a.0 % 2039)
        };
        1
    } else {
        0
    }
}
// Port of erts/emulator/beam/external.c:233 (erts_debug_max_atom_out_cache_index).
#[inline(never)]
pub extern "C" fn enif_max_atom_cache_index() -> c_uint {
    2038
}

#[inline(never)]
pub extern "C" fn enif_get_list_cell(
    _: *mut ErlNifEnv,
    t: Term,
    head: *mut Term,
    tail: *mut Term,
) -> c_int {
    if let Some((h, tl)) =
        // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
        cons(t)
    {
        // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
        unsafe {
            if !head.is_null() {
                *head = h
            };
            if !tail.is_null() {
                *tail = tl
            }
        };
        1
    } else {
        0
    }
}
#[inline(never)]
pub extern "C" fn enif_get_list_length(_: *mut ErlNifEnv, t: Term, out: *mut c_uint) -> c_int {
    let mut next = t;
    let mut n = 0u32;
    while let Some((_, tail)) =
        // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
        cons(next)
    {
        let Some(x) = n.checked_add(1) else { return 0 };
        n = x;
        next = tail
    }
    if next != Term::NIL {
        return 0;
    };
    if !out.is_null() {
        put(out, n)
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_get_tuple(
    _: *mut ErlNifEnv,
    t: Term,
    arity: *mut c_int,
    array: *mut *const Term,
) -> c_int {
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let Some(v) = tuple_view(t) else {
        return 0;
    };
    if !arity.is_null() {
        put(arity, v.len() as c_int)
    };
    if !array.is_null() {
        // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
        unsafe { *array = t.raw_ptr().add(1).cast() }
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_make_list_cell(e: *mut ErlNifEnv, h: Term, t: Term) -> Term {
    TermBuilder::new(&mut env(e).heap).cons(h, t)
}
#[inline(never)]
pub extern "C" fn enif_make_list_from_array(
    e: *mut ErlNifEnv,
    arr: *const Term,
    n: c_uint,
) -> Term {
    if arr.is_null() && n > 0 {
        return enif_make_badarg(e);
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let items = slice(arr, n as usize);
    TermBuilder::new(&mut env(e).heap).list_from_iter(items.iter().copied())
}
#[inline(never)]
pub extern "C" fn enif_make_tuple_from_array(
    e: *mut ErlNifEnv,
    arr: *const Term,
    n: c_uint,
) -> Term {
    if arr.is_null() && n > 0 {
        return enif_make_badarg(e);
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let items = slice(arr, n as usize);
    built(env(e), |b| b.tuple(items))
}
#[unsafe(no_mangle)]
pub extern "C" fn arinsal_nif_tuple(e: *mut ErlNifEnv, arr: *const Term, n: c_uint) -> Term {
    enif_make_tuple_from_array(e, arr, n)
}
#[unsafe(no_mangle)]
pub extern "C" fn arinsal_nif_list(e: *mut ErlNifEnv, arr: *const Term, n: c_uint) -> Term {
    enif_make_list_from_array(e, arr, n)
}
#[inline(never)]
pub extern "C" fn enif_make_reverse_list(e: *mut ErlNifEnv, mut t: Term, out: *mut Term) -> c_int {
    let mut result = Term::NIL;
    while let Some((h, tail)) =
        // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
        cons(t)
    {
        result = enif_make_list_cell(e, h, result);
        t = tail
    }
    if t != Term::NIL {
        return 0;
    };
    if !out.is_null() {
        put(out, result)
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_make_string(e: *mut ErlNifEnv, s: *const c_char, enc: c_int) -> Term {
    if s.is_null() {
        return enif_make_badarg(e);
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let b = cstr(s).to_bytes();
    enif_make_string_len(e, b.as_ptr().cast(), b.len(), enc)
}
#[inline(never)]
pub extern "C" fn enif_make_string_len(
    e: *mut ErlNifEnv,
    s: *const c_char,
    n: usize,
    enc: c_int,
) -> Term {
    if s.is_null() {
        return enif_make_badarg(e);
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let b = slice(s.cast::<u8>(), n);
    let Some(text) = decode(b, enc) else {
        return enif_make_badarg(e);
    };
    TermBuilder::new(&mut env(e).heap).string_to_list(&text)
}
#[inline(never)]
pub extern "C" fn enif_get_string_length(
    _: *mut ErlNifEnv,
    t: Term,
    out: *mut c_uint,
    enc: c_int,
) -> c_int {
    let mut count = 0u32;
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let mut iter = list_iter(t);
    for item in iter.by_ref() {
        let Some(n) = item.as_small() else { return 0 };
        if (enc == 1 && !(0..=255).contains(&n)) || (enc == 2 && char::from_u32(n as u32).is_none())
        {
            return 0;
        };
        count += if enc == 2 {
            char::from_u32(n as u32).unwrap().len_utf8() as u32
        } else {
            1
        };
    }
    if iter.tail() != Term::NIL {
        return 0;
    };
    if !out.is_null() {
        put(out, count)
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_get_string(
    e: *mut ErlNifEnv,
    t: Term,
    out: *mut c_char,
    len: c_uint,
    enc: c_int,
) -> c_int {
    let mut needed = 0;
    if len == 0 || out.is_null() {
        return 0;
    };
    if enif_get_string_length(e, t, &mut needed, enc) == 0 {
        put(out, 0);
        return 0;
    };
    let mut data = Vec::new();
    for item in
        // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
        list_iter(t)
    {
        let n = item.as_small().unwrap() as u32;
        if enc == 1 {
            data.push(n as u8)
        } else {
            let mut b = [0; 4];
            data.extend_from_slice(char::from_u32(n).unwrap().encode_utf8(&mut b).as_bytes())
        }
    }
    let mut copy = data.len().min(len as usize - 1);
    if enc == 2 && copy < data.len() {
        while copy > 0 && std::str::from_utf8(&data[..copy]).is_err() {
            copy -= 1;
        }
    }
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    unsafe {
        ptr::copy_nonoverlapping(data.as_ptr(), out.cast(), copy);
        *out.add(copy) = 0
    };
    if copy < data.len() {
        -((copy + 1) as c_int)
    } else {
        (copy + 1) as c_int
    }
}
#[inline(never)]
pub extern "C" fn enif_make_copy(e: *mut ErlNifEnv, t: Term) -> Term {
    copy_term(t, &mut env(e).heap)
}
#[inline(never)]
pub extern "C" fn enif_make_ref(e: *mut ErlNifEnv) -> Term {
    Term::local_ref_with_ids(
        &mut env(e).heap,
        arinsal_erts_process::unique::next_ref_words,
    )
    .unwrap_or_else(|| enif_make_badarg(e))
}
// Port of erts/emulator/beam/erl_nif.c:1791-1794 (enif_make_badarg), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_make_badarg(e: *mut ErlNifEnv) -> Term {
    let bad = Term::atom(global_atoms().get("badarg").expect("preloaded badarg"));
    enif_raise_exception(e, bad)
}
// Port of erts/emulator/beam/erl_nif.c:1796-1801 (enif_raise_exception: exception_thrown,
// `env->proc->fvalue = reason`, BIF_ERROR(env->proc, EXC_ERROR)), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_raise_exception(e: *mut ErlNifEnv, reason: Term) -> Term {
    let env = env(e);
    env.exception_thrown = true;
    let exc = env.heap.exc_mut();
    exc.fvalue = bits(reason);
    exc.freason = arinsal_term::exc::EXC_ERROR;
    Term::NON_VALUE
}
// Port of erts/emulator/beam/erl_nif.c:1803-1808 (enif_has_pending_exception), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_has_pending_exception(e: *mut ErlNifEnv, reason: *mut Term) -> c_int {
    let env = env(e);
    if env.exception_thrown && !reason.is_null() {
        put(reason, term(env.heap.exc().fvalue));
    }
    c_int::from(env.exception_thrown)
}
// Port of erts/emulator/beam/erl_nif.c:1288-1291 (enif_is_exception), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_is_exception(e: *mut ErlNifEnv, t: Term) -> c_int {
    c_int::from(env(e).exception_thrown && t.is_non_value())
}

// Port of erts/emulator/beam/erl_nif.c:1409 (enif_alloc_binary: `erts_bin_drv_alloc_fnf`,
// `ref_bin` is the Binary and `data` its `orig_bytes`), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_alloc_binary(size: usize, out: *mut ErlNifBinary) -> c_int {
    if out.is_null() {
        return 0;
    };
    let Some((ref_bin, data)) = crate::binref::alloc_block(size) else {
        return 0;
    };
    // SAFETY: The NIF caller provides ABI-valid storage.
    unsafe {
        // Only the fields erts writes: libraries built for API 2.4 have a smaller struct.
        (*out).size = size;
        (*out).data = data;
        (*out).ref_bin = ref_bin;
    };
    1
}
// Port of erts/emulator/beam/erl_nif.c:1424 (enif_realloc_binary), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_realloc_binary(bin: *mut ErlNifBinary, size: usize) -> c_int {
    let b = deref_mut(bin);
    if !b.ref_bin.is_null() {
        let new = crate::binref::realloc_block(b.ref_bin, size);
        if new.is_null() {
            return 0;
        }
        b.ref_bin = new;
        b.data = crate::binref::orig_bytes(new);
        b.size = size;
    } else {
        let old_data = b.data;
        let cpy_sz = size.min(b.size);
        if enif_alloc_binary(size, bin) == 0 {
            return 0;
        }
        // SAFETY: the old bytes stay readable (the NIF owns them) and the new Binary holds
        // `size >= cpy_sz` bytes.
        unsafe { ptr::copy_nonoverlapping(old_data, (*bin).data, cpy_sz) };
    }
    1
}
// Port of erts/emulator/beam/erl_nif.c:1451 (enif_release_binary: `erts_bin_release`),
// OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_release_binary(bin: *mut ErlNifBinary) {
    let b = deref_mut(bin);
    crate::binref::handle_free(b.ref_bin);
}
#[inline(never)]
pub extern "C" fn enif_inspect_binary(e: *mut ErlNifEnv, t: Term, out: *mut ErlNifBinary) -> c_int {
    // Port of erts/emulator/beam/erl_nif.c:1351 (ERTS_PIN_BITSTRING): a writable binary is
    // shrunk in place and can no longer be reallocated, so the inspected view stays valid
    // while the term is copied.
    arinsal_term::writable_finalize(t);
    let data = match binary_bytes(t) {
        Some(data) => data,
        None => {
            // Port of erts/emulator/beam/erl_nif.c:1357-1371 (enif_inspect_binary): a binary
            // that does not start on a byte boundary is copied to an aligned buffer owned
            // by the environment.
            // SAFETY: the caller owns the term's live heap throughout this ABI call.
            let Some(view) = binary_view(t) else {
                return 0;
            };
            if view.bit_len() % 8 != 0 || e.is_null() {
                return 0;
            }
            let Some(bytes) = arinsal_term::erl_bits::binary_bytes(t) else {
                return 0;
            };
            let env = env(e);
            env.scratch.push(bytes);
            let last = env.scratch.last().unwrap();
            // SAFETY: the buffer lives as long as the environment's scratch list, which only grows.
            slice(last.as_ptr(), last.len())
        }
    };
    if out.is_null() {
        return 0;
    };
    // Only the fields erts writes: libraries built for API 2.4 have a smaller struct.
    write_inspected_binary(out, data.as_ptr().cast_mut(), data.len());
    1
}
// Port of erts/emulator/beam/erl_nif.c:1698 (enif_make_binary), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_make_binary(e: *mut ErlNifEnv, bin: *mut ErlNifBinary) -> Term {
    let b = deref_mut(bin);
    if !b.ref_bin.is_null() {
        // SAFETY: `ref_bin` is the NIF's Binary; its count moves to the term.
        let owner = unsafe { crate::binref::owner_from_handle(b.ref_bin) };
        let env = env(e);
        let mut builder = TermBuilder::new(&mut env.heap);
        let term = if b.size <= ERL_ONHEAP_BINARY_LIMIT {
            // A heap binary, while a dummy BinRef keeps the Binary (and so `data`) readable
            // until the next minor collection.
            builder.heap_bits_with_dummy_bin_ref(owner, slice(b.data, b.size))
        } else {
            builder.wrap_refc_bitstring(owner, b.data, 0, b.size * 8)
        };
        // Our (possibly shared) ownership has been transferred to the term.
        b.ref_bin = ptr::null_mut();
        term
    } else {
        // A zero-length NIF binary may legally carry a null data pointer.
        let data = if b.data.is_null() {
            ptr::NonNull::<u8>::dangling().as_ptr()
        } else {
            b.data
        };
        let bytes = slice(data, b.size);
        TermBuilder::new(&mut env(e).heap).binary(bytes)
    }
}
// Port of erts/emulator/beam/erl_nif.c:1463 (enif_make_new_binary), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_make_new_binary(e: *mut ErlNifEnv, size: usize, out: *mut Term) -> *mut u8 {
    let Some(bit_len) = size.checked_mul(8) else {
        return ptr::null_mut();
    };
    if out.is_null() || bit_len > isize::MAX as usize {
        return ptr::null_mut();
    }

    let heap = &mut env(e).heap;
    heap.flush_env();
    let (binary, address) = TermBuilder::new(heap.proc_mut()).bitstring_with_address(bit_len);
    heap.cache_env();
    put(out, binary);
    address as *mut u8
}
#[inline(never)]
pub extern "C" fn enif_make_sub_binary(
    e: *mut ErlNifEnv,
    t: Term,
    pos: usize,
    size: usize,
) -> Term {
    let Some(start) = pos.checked_mul(8) else {
        return enif_make_badarg(e);
    };
    let Some(len) = size.checked_mul(8) else {
        return enif_make_badarg(e);
    };
    built(env(e), |b| b.extracted_sub_binary(t, start, len))
}
#[inline(never)]
pub extern "C" fn enif_inspect_iolist_as_binary(
    e: *mut ErlNifEnv,
    t: Term,
    out: *mut ErlNifBinary,
) -> c_int {
    // Port of erts/emulator/beam/erl_nif.c:1385-1407 (enif_inspect_iolist_as_binary), OTP-29.1.1.
    if out.is_null() {
        return 0;
    };
    if enif_inspect_binary(e, t, out) == 1 {
        return 1;
    };
    if t == Term::NIL {
        write_empty_iolist_binary(out);
        return 1;
    }
    let mut size = arinsal_term::erl_iolist::IolistSizeWalk::new(t);
    let Ok((true, _)) = size.step(usize::MAX) else {
        return 0;
    };
    let length = size.take_size();
    let mut data = vec![0_u8; length];
    let mut copy = arinsal_term::erl_iolist::IolistCopyWalk::new(t);
    let Ok((true, _)) = copy.step(&mut data, usize::MAX) else {
        return 0;
    };
    let env = env(e);
    env.scratch.push(data);
    let b = env.scratch.last().unwrap();
    write_inspected_binary(out, b.as_ptr().cast_mut(), b.len());
    1
}

#[inline(never)]
pub extern "C" fn enif_get_local_pid(_: *mut ErlNifEnv, t: Term, out: *mut Term) -> c_int {
    if t.as_pid().is_none() || out.is_null() {
        return 0;
    };
    put(out, t);
    1
}
#[inline(never)]
pub extern "C" fn enif_set_pid_undefined(out: *mut Term) {
    if !out.is_null() {
        put(out, undefined_pid())
    }
}
/// `am_undefined`, the value of an undefined `ErlNifPid` (erl_nif.c:1223).
fn undefined_pid() -> Term {
    Term::atom(arinsal_term::atoms::UNDEFINED)
}
#[inline(never)]
pub extern "C" fn enif_is_pid_undefined(pid: *const Term) -> c_int {
    i32::from(
        // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
        !pid.is_null() && unsafe { bits(*pid) } == bits(undefined_pid()),
    )
}
#[inline(never)]
pub extern "C" fn enif_get_local_port(_: *mut ErlNifEnv, t: Term, out: *mut Term) -> c_int {
    if t.as_port().is_none() || out.is_null() {
        return 0;
    };
    put(out, t);
    1
}
#[inline(never)]
pub extern "C" fn enif_consume_timeslice(e: *mut ErlNifEnv, percent: c_int) -> c_int {
    // Port of erts/emulator/beam/erl_nif.c:3341-3360 (enif_consume_timeslice), OTP-29.1.1:
    // a no-op on a dirty scheduler; otherwise BUMP_REDS of `percent` of CONTEXT_REDS, and 1
    // when the process has no reductions left.
    const CONTEXT_REDS: i32 = 4000;
    if super::is_scheduler() < 0 {
        return 0;
    }
    let percent = percent.clamp(1, 100);
    let env = env(e);
    if env.process_pid().is_none() {
        return 0;
    }
    let proc = env.heap.proc_mut();
    super::bump_reds(proc, ((CONTEXT_REDS + 99) / 100) * percent);
    c_int::from(proc.abi.fcalls == 0)
}
#[inline(never)]
pub extern "C" fn enif_make_new_map(e: *mut ErlNifEnv) -> Term {
    built(env(e), |b| b.flatmap_from_pairs(&[]))
}
#[inline(never)]
pub extern "C" fn enif_get_map_size(_: *mut ErlNifEnv, t: Term, out: *mut usize) -> c_int {
    let Ok(size) = arinsal_maps::size(t) else {
        return 0;
    };
    if !out.is_null() {
        put(out, size)
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_get_map_value(
    _: *mut ErlNifEnv,
    t: Term,
    key: Term,
    out: *mut Term,
) -> c_int {
    let Ok(Some(v)) = arinsal_maps::get(t, key) else {
        return 0;
    };
    if !out.is_null() {
        put(out, v)
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_make_map_put(
    e: *mut ErlNifEnv,
    t: Term,
    key: Term,
    val: Term,
    out: *mut Term,
) -> c_int {
    let Ok(m) = arinsal_maps::put(t, key, val, &mut env(e).heap) else {
        return 0;
    };
    if !out.is_null() {
        put(out, m)
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_make_map_update(
    e: *mut ErlNifEnv,
    t: Term,
    key: Term,
    val: Term,
    out: *mut Term,
) -> c_int {
    let Ok(m) = arinsal_maps::update(t, key, val, &mut env(e).heap) else {
        return 0;
    };
    if !out.is_null() {
        put(out, m)
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_make_map_remove(
    e: *mut ErlNifEnv,
    t: Term,
    key: Term,
    out: *mut Term,
) -> c_int {
    let Ok(m) = arinsal_maps::remove(t, key, &mut env(e).heap) else {
        return 0;
    };
    if !out.is_null() {
        put(out, m)
    };
    1
}
#[inline(never)]
pub extern "C" fn enif_make_map_from_arrays(
    e: *mut ErlNifEnv,
    keys: *const Term,
    vals: *const Term,
    n: usize,
    out: *mut Term,
) -> c_int {
    if (keys.is_null() || vals.is_null()) && n > 0 {
        return 0;
    };
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let k = slice(keys, n);
    // SAFETY: The NIF caller retains live term heaps and provides ABI-valid storage.
    let v = slice(vals, n);
    let pairs: Vec<_> = k.iter().copied().zip(v.iter().copied()).collect();
    let m = arinsal_maps::from_pairs(&pairs, &mut env(e).heap);
    // erl_nif.c (enif_make_map_from_arrays): duplicate keys make the call fail.
    if arinsal_maps::size(m).ok() != Some(n) {
        return 0;
    }
    if !out.is_null() {
        put(out, m)
    };
    1
}

/// Keep each export reachable from the executable link graph.
pub(crate) fn retain_exports() {
    let exports: &[usize] = &[
        enif_priv_data as *const () as usize,
        enif_alloc as *const () as usize,
        enif_free as *const () as usize,
        enif_realloc as *const () as usize,
        enif_get_int as *const () as usize,
        enif_get_long as *const () as usize,
        enif_get_uint as *const () as usize,
        enif_get_ulong as *const () as usize,
        enif_make_int as *const () as usize,
        enif_make_long as *const () as usize,
        enif_make_uint as *const () as usize,
        enif_make_ulong as *const () as usize,
        enif_inspect_binary as *const () as usize,
        enif_get_list_cell as *const () as usize,
        enif_make_atom as *const () as usize,
        enif_make_badarg as *const () as usize,
        enif_get_tuple as *const () as usize,
        enif_alloc_binary as *const () as usize,
        enif_release_binary as *const () as usize,
        enif_make_binary as *const () as usize,
        enif_make_new_binary as *const () as usize,
        enif_make_list_cell as *const () as usize,
        enif_make_list_from_array as *const () as usize,
        enif_make_tuple_from_array as *const () as usize,
        enif_make_new_map as *const () as usize,
        enif_get_map_value as *const () as usize,
        enif_make_map_from_arrays as *const () as usize,
        enif_inspect_iolist_as_binary as *const () as usize,
        enif_make_copy as *const () as usize,
        enif_raise_exception as *const () as usize,
    ];
    black_box(exports);
}

/// Format a live term for the C shim's `%T` conversion with the printf precision.
// Port of erts/emulator/beam/erl_printf_term.c (erts_printf_term) as reached through
// erts_vsnprintf in erl_nif.c (enif_vsnprintf), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn arinsal_nif_format_term(t: Term, precision: c_int) -> *mut c_char {
    let mut bytes = Vec::new();
    arinsal_term::printf_term::erts_printf_t(&mut bytes, t, precision);
    std::ffi::CString::new(bytes).map_or(ptr::null_mut(), std::ffi::CString::into_raw)
}
/// Release a `%T` formatted string returned to the C shim.
#[unsafe(no_mangle)]
pub extern "C" fn arinsal_nif_free_formatted(p: *mut c_char) {
    if !p.is_null() {
        // SAFETY: arinsal_nif_format_term allocated this CString.
        unsafe {
            drop(std::ffi::CString::from_raw(p));
        }
    }
}

/// The exported C symbols of this file's `enif_*` functions, which dynamically loaded NIF
/// libraries resolve by name. Static NIFs call the Rust items above directly.
// Port of erts/emulator/beam/erl_nif.h (the `enif_*` API of a NIF library), OTP-29.1.1.
mod dyn_export {
    use super::*;
    #[unsafe(no_mangle)]
    extern "C" fn enif_priv_data(a0: *mut ErlNifEnv) -> *mut c_void {
        super::enif_priv_data(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_alloc(a0: usize) -> *mut c_void {
        super::enif_alloc(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_realloc(a0: *mut c_void, a1: usize) -> *mut c_void {
        super::enif_realloc(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_free(a0: *mut c_void) {
        super::enif_free(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_is_empty_list(a0: *mut ErlNifEnv, a1: Term) -> c_int {
        super::enif_is_empty_list(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_is_binary(a0: *mut ErlNifEnv, a1: Term) -> c_int {
        super::enif_is_binary(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_is_identical(a0: Term, a1: Term) -> c_int {
        super::enif_is_identical(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_compare(a0: Term, a1: Term) -> c_int {
        super::enif_compare(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_hash(a0: c_int, a1: Term, a2: u64) -> u64 {
        super::enif_hash(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_term_size(a0: Term) -> usize {
        super::enif_term_size(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_term_type(a0: *mut ErlNifEnv, a1: Term) -> c_int {
        super::enif_term_type(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_long(a0: *mut ErlNifEnv, a1: Term, a2: *mut c_long) -> c_int {
        super::enif_get_long(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_int(a0: *mut ErlNifEnv, a1: Term, a2: *mut c_int) -> c_int {
        super::enif_get_int(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_ulong(a0: *mut ErlNifEnv, a1: Term, a2: *mut c_ulong) -> c_int {
        super::enif_get_ulong(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_uint(a0: *mut ErlNifEnv, a1: Term, a2: *mut c_uint) -> c_int {
        super::enif_get_uint(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_double(a0: *mut ErlNifEnv, a1: Term, a2: *mut f64) -> c_int {
        super::enif_get_double(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_long(a0: *mut ErlNifEnv, a1: c_long) -> Term {
        super::enif_make_long(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_int(a0: *mut ErlNifEnv, a1: c_int) -> Term {
        super::enif_make_int(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_ulong(a0: *mut ErlNifEnv, a1: c_ulong) -> Term {
        super::enif_make_ulong(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_uint(a0: *mut ErlNifEnv, a1: c_uint) -> Term {
        super::enif_make_uint(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_int64(a0: *mut ErlNifEnv, a1: Term, a2: *mut i64) -> c_int {
        super::enif_get_int64(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_uint64(a0: *mut ErlNifEnv, a1: Term, a2: *mut u64) -> c_int {
        super::enif_get_uint64(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_int64(a0: *mut ErlNifEnv, a1: i64) -> Term {
        super::enif_make_int64(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_uint64(a0: *mut ErlNifEnv, a1: u64) -> Term {
        super::enif_make_uint64(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_double(a0: *mut ErlNifEnv, a1: f64) -> Term {
        super::enif_make_double(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_atom(a0: *mut ErlNifEnv, a1: *const c_char) -> Term {
        super::enif_make_atom(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_atom_len(a0: *mut ErlNifEnv, a1: *const c_char, a2: usize) -> Term {
        super::enif_make_atom_len(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_existing_atom(
        a0: *mut ErlNifEnv,
        a1: *const c_char,
        a2: *mut Term,
        a3: c_int,
    ) -> c_int {
        super::enif_make_existing_atom(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_existing_atom_len(
        a0: *mut ErlNifEnv,
        a1: *const c_char,
        a2: usize,
        a3: *mut Term,
        a4: c_int,
    ) -> c_int {
        super::enif_make_existing_atom_len(a0, a1, a2, a3, a4)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_new_atom(
        a0: *mut ErlNifEnv,
        a1: *const c_char,
        a2: *mut Term,
        a3: c_int,
    ) -> c_int {
        super::enif_make_new_atom(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_new_atom_len(
        a0: *mut ErlNifEnv,
        a1: *const c_char,
        a2: usize,
        a3: *mut Term,
        a4: c_int,
    ) -> c_int {
        super::enif_make_new_atom_len(a0, a1, a2, a3, a4)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_atom_length(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut c_uint,
        a3: c_int,
    ) -> c_int {
        super::enif_get_atom_length(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_atom(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut c_char,
        a3: c_uint,
        a4: c_int,
    ) -> c_int {
        super::enif_get_atom(a0, a1, a2, a3, a4)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_atom_cache_index(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut c_uint,
    ) -> c_int {
        super::enif_get_atom_cache_index(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_max_atom_cache_index() -> c_uint {
        super::enif_max_atom_cache_index()
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_list_cell(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut Term,
        a3: *mut Term,
    ) -> c_int {
        super::enif_get_list_cell(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_list_length(a0: *mut ErlNifEnv, a1: Term, a2: *mut c_uint) -> c_int {
        super::enif_get_list_length(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_tuple(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut c_int,
        a3: *mut *const Term,
    ) -> c_int {
        super::enif_get_tuple(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_list_cell(a0: *mut ErlNifEnv, a1: Term, a2: Term) -> Term {
        super::enif_make_list_cell(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_list_from_array(
        a0: *mut ErlNifEnv,
        a1: *const Term,
        a2: c_uint,
    ) -> Term {
        super::enif_make_list_from_array(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_tuple_from_array(
        a0: *mut ErlNifEnv,
        a1: *const Term,
        a2: c_uint,
    ) -> Term {
        super::enif_make_tuple_from_array(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_reverse_list(a0: *mut ErlNifEnv, a1: Term, a2: *mut Term) -> c_int {
        super::enif_make_reverse_list(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_string(a0: *mut ErlNifEnv, a1: *const c_char, a2: c_int) -> Term {
        super::enif_make_string(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_string_len(
        a0: *mut ErlNifEnv,
        a1: *const c_char,
        a2: usize,
        a3: c_int,
    ) -> Term {
        super::enif_make_string_len(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_string_length(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut c_uint,
        a3: c_int,
    ) -> c_int {
        super::enif_get_string_length(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_string(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut c_char,
        a3: c_uint,
        a4: c_int,
    ) -> c_int {
        super::enif_get_string(a0, a1, a2, a3, a4)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_copy(a0: *mut ErlNifEnv, a1: Term) -> Term {
        super::enif_make_copy(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_ref(a0: *mut ErlNifEnv) -> Term {
        super::enif_make_ref(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_badarg(a0: *mut ErlNifEnv) -> Term {
        super::enif_make_badarg(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_raise_exception(a0: *mut ErlNifEnv, a1: Term) -> Term {
        super::enif_raise_exception(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_has_pending_exception(a0: *mut ErlNifEnv, a1: *mut Term) -> c_int {
        super::enif_has_pending_exception(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_is_exception(a0: *mut ErlNifEnv, a1: Term) -> c_int {
        super::enif_is_exception(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_alloc_binary(a0: usize, a1: *mut ErlNifBinary) -> c_int {
        super::enif_alloc_binary(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_realloc_binary(a0: *mut ErlNifBinary, a1: usize) -> c_int {
        super::enif_realloc_binary(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_release_binary(a0: *mut ErlNifBinary) {
        super::enif_release_binary(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_inspect_binary(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut ErlNifBinary,
    ) -> c_int {
        super::enif_inspect_binary(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_binary(a0: *mut ErlNifEnv, a1: *mut ErlNifBinary) -> Term {
        super::enif_make_binary(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_new_binary(a0: *mut ErlNifEnv, a1: usize, a2: *mut Term) -> *mut u8 {
        super::enif_make_new_binary(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_sub_binary(a0: *mut ErlNifEnv, a1: Term, a2: usize, a3: usize) -> Term {
        super::enif_make_sub_binary(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_inspect_iolist_as_binary(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut ErlNifBinary,
    ) -> c_int {
        super::enif_inspect_iolist_as_binary(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_local_pid(a0: *mut ErlNifEnv, a1: Term, a2: *mut Term) -> c_int {
        super::enif_get_local_pid(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_set_pid_undefined(a0: *mut Term) {
        super::enif_set_pid_undefined(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_is_pid_undefined(a0: *const Term) -> c_int {
        super::enif_is_pid_undefined(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_local_port(a0: *mut ErlNifEnv, a1: Term, a2: *mut Term) -> c_int {
        super::enif_get_local_port(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_consume_timeslice(a0: *mut ErlNifEnv, a1: c_int) -> c_int {
        super::enif_consume_timeslice(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_new_map(a0: *mut ErlNifEnv) -> Term {
        super::enif_make_new_map(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_map_size(a0: *mut ErlNifEnv, a1: Term, a2: *mut usize) -> c_int {
        super::enif_get_map_size(a0, a1, a2)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_get_map_value(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: Term,
        a3: *mut Term,
    ) -> c_int {
        super::enif_get_map_value(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_map_put(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: Term,
        a3: Term,
        a4: *mut Term,
    ) -> c_int {
        super::enif_make_map_put(a0, a1, a2, a3, a4)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_map_update(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: Term,
        a3: Term,
        a4: *mut Term,
    ) -> c_int {
        super::enif_make_map_update(a0, a1, a2, a3, a4)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_map_remove(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: Term,
        a3: *mut Term,
    ) -> c_int {
        super::enif_make_map_remove(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_make_map_from_arrays(
        a0: *mut ErlNifEnv,
        a1: *const Term,
        a2: *const Term,
        a3: usize,
        a4: *mut Term,
    ) -> c_int {
        super::enif_make_map_from_arrays(a0, a1, a2, a3, a4)
    }
    // The `is_kind!` predicates above.
    macro_rules! is_kind_export { ($($name:ident),+) => { $(
        #[unsafe(no_mangle)]
        extern "C" fn $name(a0: *mut ErlNifEnv, a1: Term) -> c_int {
            super::$name(a0, a1)
        }
    )+ }; }
    is_kind_export!(
        enif_is_atom,
        enif_is_ref,
        enif_is_fun,
        enif_is_pid,
        enif_is_port,
        enif_is_map,
        enif_is_tuple,
        enif_is_number,
        enif_is_list
    );
}

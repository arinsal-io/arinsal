//! Process configuration and introspection BIFs.
//! Process introspection port of `erts/emulator/beam/erl_bif_info.c`, OTP-29.1.1.

use crate::code_ix::{code_tables, erts_active_code_ix};
use crate::process::Message;
use crate::{Process, Vm, VmError};
use arinsal_sched::{Pid, Priority, RunCtx, Signal};
use arinsal_term::{
    Atom, HeapAlloc, HeapFactory, HeapFactoryBuilder, TemporaryTermBuffer, Term, TermBuilder,
    TermError, TermKind, global_atoms,
};
use std::mem::MaybeUninit;

#[path = "proc/raw.rs"]
mod process_info_raw;
use arinsal_alloc::typed::AllocBlock;

fn atom_name(term: Term) -> Option<String> {
    Some(global_atoms().text(term.as_atom()?)?.to_string())
}

/// The BIF body returns `THE_NON_VALUE` with `freason = BADARG`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
fn badarg() -> VmError {
    VmError::Freason(arinsal_term::exc::EXC_BADARG)
}

fn flag_value(process: &Process, name: &str) -> Option<Term> {
    if name == "error_handler" {
        crate::proc_create::raw::erts_psd_get_term(
            &process.psd,
            crate::proc_create::raw::ERTS_PSD_ERROR_HANDLER,
        )
    } else {
        process.cold.as_ref()?.flags.get(name)
    }
}

pub(crate) fn set_flag(process: &mut Process, name: &str, value: Term) -> Option<Term> {
    if name == "error_handler" {
        crate::proc_create::raw::erts_psd_set_term(
            &mut process.psd,
            crate::proc_create::raw::ERTS_PSD_ERROR_HANDLER,
            Some(value),
        )
    } else {
        process.cold_mut().flags.insert(name, value)
    }
}

pub(crate) fn list(term: Term) -> Option<Vec<Term>> {
    let mut result = Vec::new();
    for_each_list_item(term, |item| {
        result.push(item);
        true
    })
    .then_some(result)
}

/// Visit the heads of a proper list in order, without allocating. `visit` returns `false` to
/// stop. The result is `true` only when the list is proper and every head was visited.
// The walk is the one erts makes for `list_val` cells (erl_utils.h), OTP-29.1.1.
fn for_each_list_item(term: Term, mut visit: impl FnMut(Term) -> bool) -> bool {
    let mut current = term;
    while current.classify() == TermKind::List {
        // SAFETY: The caller's terms stay rooted for this BIF invocation.
        let Some((head, tail)) = (unsafe { current.cons_ref() }) else {
            return false;
        };
        if !visit(head) {
            return false;
        }
        current = tail;
    }
    current == Term::NIL
}

fn make_list(
    process: &mut Process,
    values: impl IntoIterator<Item = Term>,
) -> Result<Term, VmError> {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap)
        .list_from_iter(values)
        .map_err(|error| VmError::Unsupported(format!("process list allocation: {error:?}")))
}

pub(crate) fn make_tuple(process: &mut Process, values: &[Term]) -> Result<Term, VmError> {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap)
        .tuple(values)
        .map_err(|error| VmError::Unsupported(format!("process tuple allocation: {error:?}")))
}

/// One `erts_produce_heap(hfact, words, extra)` of `process_info`: a block of exactly `words`
/// words filled by `build` through a [`TermBuilder`]. On overflow, the factory releases the
/// current tail and uses `HAllocX`. `extra` is spare capacity if it needs a new fragment.
///
/// Port of `erts_produce_heap` (erts/emulator/beam/erl_message.h) and `erts_reserve_heap__`
/// (erl_message.c) on the process factory of `process_info_bif` (erl_bif_info.c), OTP-29.1.1.
fn info_produce<R>(
    factory: &mut HeapFactory,
    process: &mut Process,
    extra: usize,
    words: usize,
    build: impl FnOnce(&mut TermBuilder<'_, HeapFactoryBuilder<'_>>) -> R,
) -> R {
    factory.produce(&mut process.heap, words, extra, build)
}

fn process_info_term_error(error: TermError) -> VmError {
    VmError::Unsupported(format!("process info allocation: {error:?}"))
}

fn owned_term_words(term: &arinsal_etf::OwnedTerm) -> Result<usize, VmError> {
    let mut heap = arinsal_term::VecHeap::new();
    let value = arinsal_term::from_owned(term, &mut heap).map_err(|_| badarg())?;
    Ok(arinsal_term::size_object(value))
}

fn info_owned_term(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
    term: &arinsal_etf::OwnedTerm,
) -> Result<Term, VmError> {
    let words = owned_term_words(term)?;
    info_unreserve(reserve, words);
    info_produce(factory, process, *reserve, words, |block| {
        arinsal_term::from_owned(term, block.heap_alloc())
    })
    .map_err(process_info_term_error)
}

// Port of erts_bld_uint sizing/building used by process_info_aux, OTP-29.1.1.
fn info_uint(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: usize,
    value: usize,
) -> Term {
    if value <= arinsal_term::MAX_SMALL as usize {
        return Term::small(value as i64).unwrap();
    }
    info_produce(factory, process, reserve, 2, |block| {
        block.int_from_u64(value as u64)
    })
}

/// `ERTS_PI_UNRESERVE`: take `words` out of the words still reserved for the result.
fn info_unreserve(reserve: &mut usize, words: usize) {
    *reserve = reserve.saturating_sub(words);
}

/// `ERTS_MAX_HEAP_SIZE_MAP_SZ` (erl_gc.h): a four-key flat map and its key tuple.
const MAX_HEAP_SIZE_MAP_WORDS: usize = 2 * 4 + 1 + 3;

/// `ERTS_PROCESS_GC_INFO_MAX_SIZE` (erl_gc.h): eleven rows of cons, 2-tuple and a bignum.
const GC_INFO_MAX_WORDS: usize = 11 * (2 + 3 + 2);

const PROCESS_INFO_ARG_COUNT: usize = 41;
// Port of ERTS_PI_DEF_ARR_SZ in erl_bif_info.c: DEBUG keeps two entries; release keeps all args.
#[cfg(debug_assertions)]
const PROCESS_INFO_INLINE: usize = 2;
#[cfg(not(debug_assertions))]
const PROCESS_INFO_INLINE: usize = PROCESS_INFO_ARG_COUNT;

// Port of erts/emulator/beam/erl_process.h:2165-2171 (ERTS_PI_FLAG_*), OTP-29.1.1.
const ERTS_PI_FLAG_SINGELTON: i32 = 1 << 0;
const ERTS_PI_FLAG_ALWAYS_WRAP: i32 = 1 << 1;
const ERTS_PI_FLAG_WANT_MSGS: i32 = 1 << 2;
const ERTS_PI_FLAG_NEED_MSGQ: i32 = 1 << 3;
const ERTS_PI_FLAG_FORCE_SIG_SEND: i32 = 1 << 4;
const ERTS_PI_FLAG_KEY_TUPLE2: i32 = 1 << 6;

// Port of ERTS_PROC_LOCK_MAIN in erl_process_lock.h, OTP-29.1.1.
const ERTS_PROC_LOCK_MAIN: u8 = 1 << 0;

#[derive(Clone, Copy)]
struct ProcessInfoArg {
    atom: Term,
    reserve_size: usize,
    flags: i32,
    locks: u8,
}

const fn process_info_arg(
    atom: Term,
    reserve_size: usize,
    flags: i32,
    locks: u8,
) -> ProcessInfoArg {
    ProcessInfoArg {
        atom,
        reserve_size,
        flags,
        locks,
    }
}

// The table order is ERTS_PI_IX_* in erl_bif_info.c. The duplicate dictionary atom at index 38
// is the `{dictionary, Key}` lookup selector.
// Port of `pi_args[]` and `pi_ix2arg/pi_ix2rsz/pi_ix2flags/pi_ix2locks` in
// erts/emulator/beam/erl_bif_info.c:813-855, OTP-29.1.1.
const PI_ARGS: [ProcessInfoArg; PROCESS_INFO_ARG_COUNT] = [
    process_info_arg(
        Term::atom(arinsal_term::atoms::REGISTERED_NAME),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::CURRENT_FUNCTION),
        4,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::INITIAL_CALL),
        4,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(Term::atom(arinsal_term::atoms::STATUS), 0, 0, 0),
    process_info_arg(
        Term::atom(arinsal_term::atoms::MESSAGES),
        0,
        ERTS_PI_FLAG_WANT_MSGS | ERTS_PI_FLAG_NEED_MSGQ | ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::MESSAGE_QUEUE_LEN),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::LINKS),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::MONITORS),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::MONITORED_BY),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::DICTIONARY),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::TRAP_EXIT),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::ERROR_HANDLER),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::HEAP_SIZE),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::STACK_SIZE),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::MEMORY),
        0,
        ERTS_PI_FLAG_NEED_MSGQ | ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::GARBAGE_COLLECTION),
        5 * (3 + 2) + MAX_HEAP_SIZE_MAP_WORDS,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::GROUP_LEADER),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::REDUCTIONS),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(Term::atom(arinsal_term::atoms::PRIORITY), 0, 0, 0),
    process_info_arg(
        Term::atom(arinsal_term::atoms::TRACE),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::BINARY),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::SEQUENTIAL_TRACE_TOKEN),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::CATCHLEVEL),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::BACKTRACE),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::LAST_CALLS),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::TOTAL_HEAP_SIZE),
        0,
        ERTS_PI_FLAG_NEED_MSGQ | ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::SUSPENDING),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        0,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::MIN_HEAP_SIZE),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::MIN_BIN_VHEAP_SIZE),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::MAX_HEAP_SIZE),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::CURRENT_LOCATION),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::CURRENT_STACKTRACE),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::MESSAGE_QUEUE_DATA),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::GARBAGE_COLLECTION_INFO),
        GC_INFO_MAX_WORDS,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::MAGIC_REF),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::FULLSWEEP_AFTER),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::PARENT),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::ASYNC_DIST),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::DICTIONARY),
        3,
        ERTS_PI_FLAG_FORCE_SIG_SEND | ERTS_PI_FLAG_KEY_TUPLE2,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::LABEL),
        0,
        ERTS_PI_FLAG_FORCE_SIG_SEND,
        ERTS_PROC_LOCK_MAIN,
    ),
    process_info_arg(
        Term::atom(arinsal_term::atoms::PRIORITY_MESSAGES),
        0,
        0,
        ERTS_PROC_LOCK_MAIN,
    ),
];

const PROCESS_INFO_ARG_NAMES: [&str; PROCESS_INFO_ARG_COUNT] = [
    "registered_name",
    "current_function",
    "initial_call",
    "status",
    "messages",
    "message_queue_len",
    "links",
    "monitors",
    "monitored_by",
    "dictionary",
    "trap_exit",
    "error_handler",
    "heap_size",
    "stack_size",
    "memory",
    "garbage_collection",
    "group_leader",
    "reductions",
    "priority",
    "trace",
    "binary",
    "sequential_trace_token",
    "catchlevel",
    "backtrace",
    "last_calls",
    "total_heap_size",
    "suspending",
    "min_heap_size",
    "min_bin_vheap_size",
    "max_heap_size",
    "current_location",
    "current_stacktrace",
    "message_queue_data",
    "garbage_collection_info",
    "magic_ref",
    "fullsweep_after",
    "parent",
    "async_dist",
    "dictionary",
    "label",
    "priority_messages",
];

const PROCESS_INFO_1_ARGS: [u8; 17] = [0, 1, 2, 3, 5, 6, 9, 10, 11, 18, 16, 25, 12, 13, 17, 15, 26];

/// Append one selector to the caller's `process_info_bif` arrays.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_bif), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn pi_setup_append(
    index: i32,
    extra: Term,
    item_ix: &mut *mut i32,
    def_item_ix: *mut i32,
    item_extra: &mut *mut Term,
    def_item_extra: *mut Term,
    size: &mut usize,
    len: &mut usize,
    flags: &mut i32,
    locks: &mut u8,
    reserve_size: &mut usize,
    item_block: &mut Option<AllocBlock>,
    extra_block: &mut Option<AllocBlock>,
) {
    if *len >= *size {
        process_info_raw::pi_setup_grow(
            item_ix,
            def_item_ix,
            item_extra,
            def_item_extra,
            size,
            *len,
            PROCESS_INFO_INLINE,
            item_block,
            extra_block,
        );
    }
    process_info_raw::pi_store_item(*item_ix, *len, index);
    let arg = PI_ARGS[index as usize];
    *locks |= pi_ix2locks(index as usize);
    *flags |= pi_ix2flags(index as usize);
    *reserve_size += pi_ix2rsz(index as usize) + 3 + 2;
    if arg.flags & ERTS_PI_FLAG_KEY_TUPLE2 != 0 {
        assert_ne!(extra, Term::NON_VALUE);
        if (*item_extra).is_null() {
            process_info_raw::pi_setup_init_extra(
                item_extra,
                def_item_extra,
                *size,
                PROCESS_INFO_INLINE,
                extra_block,
            );
        }
        process_info_raw::pi_store_extra(*item_extra, *len, extra);
    }
    *len += 1;
}

/// Fill selector arrays and scalar outputs in the caller's frame.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_bif), OTP-29.1.1.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn process_info_setup(
    item: Option<Term>,
    def_items: *mut i32,
    def_extras: *mut Term,
    item_ix: &mut *mut i32,
    item_extra: &mut *mut Term,
    len: &mut usize,
    flags: &mut i32,
    locks: &mut u8,
    reserve_size: &mut usize,
    item_block: &mut Option<AllocBlock>,
    extra_block: &mut Option<AllocBlock>,
) -> Result<(), VmError> {
    let def_item_ix = def_items;
    let def_item_extra = def_extras;
    *item_ix = def_item_ix;
    *item_extra = std::ptr::null_mut();
    *len = 0;
    *flags = 0;
    *locks = 0;
    *reserve_size = 0;
    let mut size = PROCESS_INFO_INLINE;

    let Some(item) = item else {
        for index in PROCESS_INFO_1_ARGS {
            pi_setup_append(
                i32::from(index),
                Term::NON_VALUE,
                item_ix,
                def_item_ix,
                item_extra,
                def_item_extra,
                &mut size,
                len,
                flags,
                locks,
                reserve_size,
                item_block,
                extra_block,
            );
        }
        return Ok(());
    };

    if item.as_atom().is_some() || tuple2(item).is_some() {
        let mut extra = Term::NON_VALUE;
        let index = info_arg_index(item, &mut extra);
        if index < 0 {
            return Err(badarg());
        }
        let arg = PI_ARGS[index as usize];
        process_info_raw::pi_store_item(*item_ix, 0, index);
        *len = 1;
        *locks = pi_ix2locks(index as usize);
        *reserve_size = 3 + arg.reserve_size;
        *flags = pi_ix2flags(index as usize) | ERTS_PI_FLAG_SINGELTON;
        if item.as_atom().is_none() {
            *flags |= ERTS_PI_FLAG_ALWAYS_WRAP;
        }
        if arg.flags & ERTS_PI_FLAG_KEY_TUPLE2 != 0 {
            *item_extra = def_item_extra;
            process_info_raw::pi_store_extra(*item_extra, 0, extra);
        }
        return Ok(());
    }

    if item != Term::NIL && item.classify() != TermKind::List {
        return Err(badarg());
    }
    *flags = ERTS_PI_FLAG_ALWAYS_WRAP;
    let mut invalid = false;
    let proper = for_each_list_item(item, |key| {
        let mut extra = Term::NON_VALUE;
        let index = info_arg_index(key, &mut extra);
        if index < 0 {
            invalid = true;
            return false;
        }
        pi_setup_append(
            index,
            extra,
            item_ix,
            def_item_ix,
            item_extra,
            def_item_extra,
            &mut size,
            len,
            flags,
            locks,
            reserve_size,
            item_block,
            extra_block,
        );
        true
    });
    if !proper || invalid {
        return Err(badarg());
    }
    Ok(())
}

// Port of erts/emulator/beam/erl_bif_info.c:908 (`pi_arg2ix`), OTP-29.1.1.
fn info_arg_index(selector: Term, extra: &mut Term) -> i32 {
    match selector.as_atom() {
        Some(arinsal_term::atoms::REGISTERED_NAME) => 0,
        Some(arinsal_term::atoms::CURRENT_FUNCTION) => 1,
        Some(arinsal_term::atoms::INITIAL_CALL) => 2,
        Some(arinsal_term::atoms::STATUS) => 3,
        Some(arinsal_term::atoms::MESSAGES) => 4,
        Some(arinsal_term::atoms::MESSAGE_QUEUE_LEN) => 5,
        Some(arinsal_term::atoms::LINKS) => 6,
        Some(arinsal_term::atoms::MONITORS) => 7,
        Some(arinsal_term::atoms::MONITORED_BY) => 8,
        Some(arinsal_term::atoms::DICTIONARY) => 9,
        Some(arinsal_term::atoms::TRAP_EXIT) => 10,
        Some(arinsal_term::atoms::ERROR_HANDLER) => 11,
        Some(arinsal_term::atoms::HEAP_SIZE) => 12,
        Some(arinsal_term::atoms::STACK_SIZE) => 13,
        Some(arinsal_term::atoms::MEMORY) => 14,
        Some(arinsal_term::atoms::GARBAGE_COLLECTION) => 15,
        Some(arinsal_term::atoms::GROUP_LEADER) => 16,
        Some(arinsal_term::atoms::REDUCTIONS) => 17,
        Some(arinsal_term::atoms::PRIORITY) => 18,
        Some(arinsal_term::atoms::TRACE) => 19,
        Some(arinsal_term::atoms::BINARY) => 20,
        Some(arinsal_term::atoms::SEQUENTIAL_TRACE_TOKEN) => 21,
        Some(arinsal_term::atoms::CATCHLEVEL) => 22,
        Some(arinsal_term::atoms::BACKTRACE) => 23,
        Some(arinsal_term::atoms::LAST_CALLS) => 24,
        Some(arinsal_term::atoms::TOTAL_HEAP_SIZE) => 25,
        Some(arinsal_term::atoms::SUSPENDING) => 26,
        Some(arinsal_term::atoms::MIN_HEAP_SIZE) => 27,
        Some(arinsal_term::atoms::MIN_BIN_VHEAP_SIZE) => 28,
        Some(arinsal_term::atoms::MAX_HEAP_SIZE) => 29,
        Some(arinsal_term::atoms::CURRENT_LOCATION) => 30,
        Some(arinsal_term::atoms::CURRENT_STACKTRACE) => 31,
        Some(arinsal_term::atoms::MESSAGE_QUEUE_DATA) => 32,
        Some(arinsal_term::atoms::GARBAGE_COLLECTION_INFO) => 33,
        Some(arinsal_term::atoms::MAGIC_REF) => 34,
        Some(arinsal_term::atoms::FULLSWEEP_AFTER) => 35,
        Some(arinsal_term::atoms::PARENT) => 36,
        Some(arinsal_term::atoms::ASYNC_DIST) => 37,
        Some(arinsal_term::atoms::LABEL) => 39,
        Some(arinsal_term::atoms::PRIORITY_MESSAGES) => 40,
        _ => {
            if let Some((key, _)) = dictionary_lookup(selector) {
                *extra = key;
                return 38;
            }
            -1
        }
    }
}

// Port of pi_ix2flags, pi_ix2rsz and pi_ix2locks in erl_bif_info.c, OTP-29.1.1.
#[inline(always)]
fn pi_ix2flags(index: usize) -> i32 {
    PI_ARGS.get(index).map_or(0, |arg| arg.flags)
}

#[inline(always)]
fn pi_ix2rsz(index: usize) -> usize {
    PI_ARGS.get(index).map_or(0, |arg| arg.reserve_size)
}

#[inline(always)]
fn pi_ix2locks(index: usize) -> u8 {
    PI_ARGS.get(index).map_or(0, |arg| arg.locks)
}

/// Scheduler priority named by a `priority` process flag value.
pub(crate) fn scheduler_priority(name: &str) -> Option<Priority> {
    match name {
        "max" => Some(Priority::Max),
        "high" => Some(Priority::High),
        "normal" => Some(Priority::Normal),
        "low" => Some(Priority::Low),
        _ => None,
    }
}

/// The process's user priority (`process_flag(priority, _)`).
pub(crate) fn user_priority(process: &Process) -> Priority {
    flag_value(process, "priority")
        .and_then(atom_name)
        .as_deref()
        .and_then(scheduler_priority)
        .unwrap_or(Priority::Normal)
}

// Port of erts/emulator/beam/bif.c:2028-2145 (process_flag_2), OTP-29.1.1.
pub(crate) fn flag(process: &mut Process, name: Atom, value: Term) -> Result<Term, VmError> {
    let previous = match name {
        arinsal_term::atoms::TRAP_EXIT => {
            let enabled = if value == Term::atom(arinsal_term::atoms::TRUE) {
                true
            } else if value == Term::atom(arinsal_term::atoms::FALSE) {
                false
            } else {
                return Err(badarg());
            };
            let old = process.trap_exit();
            process.set_trap_exit(enabled);
            Term::atom(if old {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            })
        }
        arinsal_term::atoms::ERROR_HANDLER => {
            if value.as_atom().is_none() {
                return Err(badarg());
            }
            set_flag(process, "error_handler", value)
                .unwrap_or_else(|| Term::atom(arinsal_term::atoms::ERROR_HANDLER))
        }
        arinsal_term::atoms::PRIORITY => {
            if !["low", "normal", "high", "max"]
                .iter()
                .any(|n| value == crate::atom_cache::put(n))
            {
                return Err(badarg());
            }
            set_flag(process, "priority", value)
                .unwrap_or_else(|| Term::atom(arinsal_term::atoms::NORMAL))
        }
        arinsal_term::atoms::MESSAGE_QUEUE_DATA => {
            if value != Term::atom(arinsal_term::atoms::ON_HEAP)
                && value != Term::atom(arinsal_term::atoms::OFF_HEAP)
            {
                return Err(badarg());
            }
            // Port of erts/emulator/beam/erl_message.c:1054 (message queue data flag), OTP-29.1.1.
            let previous = flag_value(process, "message_queue_data")
                .unwrap_or_else(|| Term::atom(arinsal_term::atoms::ON_HEAP));
            set_flag(process, "message_queue_data", value);
            process.set_off_heap_msgq(value == Term::atom(arinsal_term::atoms::OFF_HEAP));
            previous
        }
        // Port of erts/emulator/beam/bif.c:2031-2041 (process_flag_2, am_async_dist), OTP-29.1.1.
        arinsal_term::atoms::ASYNC_DIST => {
            let on = if value == Term::atom(arinsal_term::atoms::TRUE) {
                true
            } else if value == Term::atom(arinsal_term::atoms::FALSE) {
                false
            } else {
                return Err(badarg());
            };
            let old = process.heap.has_flag(arinsal_term::pflags::F_ASYNC_DIST);
            process
                .heap
                .set_flag(arinsal_term::pflags::F_ASYNC_DIST, on);
            Term::atom(if old {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            })
        }
        arinsal_term::atoms::SAVE_CALLS => {
            return save_calls_flag(process, value);
        }
        arinsal_term::atoms::FULLSWEEP_AFTER
        | arinsal_term::atoms::MIN_HEAP_SIZE
        | arinsal_term::atoms::MIN_BIN_VHEAP_SIZE => {
            let n = value.as_small().filter(|n| *n >= 0).ok_or_else(badarg)?;
            let normalized = match name {
                arinsal_term::atoms::FULLSWEEP_AFTER => n.min(u16::MAX as i64),
                arinsal_term::atoms::MIN_HEAP_SIZE => {
                    crate::natives::sys::normalize_spawn_heap_minimum(
                        process.runtime(),
                        Some(n as usize),
                        false,
                    ) as i64
                }
                arinsal_term::atoms::MIN_BIN_VHEAP_SIZE => {
                    crate::natives::sys::normalize_spawn_heap_minimum(
                        process.runtime(),
                        Some(n as usize),
                        true,
                    ) as i64
                }
                _ => n,
            };
            // The previous values are the process's own (erts p->max_gen_gcs, p->min_heap_size,
            // p->min_vheap_size), not a flag map.
            let previous_fullsweep = process.heap.fullsweep_after();
            let previous_min_heap = process.heap.min_heap_size_words();
            let previous_min_bin_vheap = process.heap.min_bin_vheap_size();
            match name {
                arinsal_term::atoms::FULLSWEEP_AFTER => {
                    process.heap.set_fullsweep_after(normalized as u16);
                    Term::small(i64::from(previous_fullsweep)).unwrap()
                }
                arinsal_term::atoms::MIN_HEAP_SIZE => {
                    process.heap.set_min_heap_size(normalized as usize);
                    Term::small(previous_min_heap as i64).unwrap()
                }
                arinsal_term::atoms::MIN_BIN_VHEAP_SIZE => {
                    process.heap.set_min_bin_vheap_size(normalized as u64);
                    Term::small(previous_min_bin_vheap as i64).unwrap()
                }
                _ => return Err(badarg()),
            }
        }
        // Handled in `call` so the limit is stored on the scheduler runtime.
        arinsal_term::atoms::MAX_HEAP_SIZE => return Err(badarg()),
        _ => return Err(badarg()),
    };
    Ok(previous)
}

/// `process_info_bif` around `erts_process_info`: `erts_factory_proc_init(&hfact, c_p)`,
/// the items, then `erts_factory_close`.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_bif), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn process_info(
    src: InfoSource<'_>,
    process: &mut Process,
    pid: Pid,
    item_ix: *const i32,
    item_extra: *const Term,
    len: usize,
    flags: i32,
    locks: u8,
    reserve_size: usize,
    status: Term,
    charge: bool,
) -> Result<Term, VmError> {
    let mut factory = HeapFactory::proc_init(&mut process.heap);
    let result = process_info_with_factory(
        &mut factory,
        src,
        process,
        pid,
        item_ix,
        item_extra,
        len,
        flags,
        locks,
        reserve_size,
        status,
        charge,
    );
    factory.close(&mut process.heap);
    result.map(|(term, _)| term)
}

/// Port of `erts_process_info` (erts/emulator/beam/erl_bif_info.c), OTP-29.1.1: `process` is
/// the caller and holds the result, built through `factory` (`hfact`: `process_info_bif`'s
/// `erts_factory_proc_init` or `handle_process_info`'s self-contained message factory);
/// `src` is the process read (`rp` in erts). `reserve_size` is the words the factory was
/// sized for.
#[allow(clippy::too_many_arguments)]
fn process_info_with_factory(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    process: &mut Process,
    pid: Pid,
    item_ix: *const i32,
    item_extra: *const Term,
    len: usize,
    flags: i32,
    locks: u8,
    reserve_size: usize,
    status: Term,
    charge: bool,
) -> Result<(Term, i32), VmError> {
    // `process_info_bif` snapshots these only when the matching indexed item is read.
    let mut info_reds = 0i32;
    let mut reserve = reserve_size;
    if flags & ERTS_PI_FLAG_SINGELTON != 0 {
        let result = process_info_aux(
            factory,
            src,
            process,
            pid,
            process_info_raw::pi_item(item_ix, 0),
            process_info_raw::pi_extra(item_extra, 0),
            locks,
            flags & ERTS_PI_FLAG_ALWAYS_WRAP != 0,
            status,
            &mut reserve,
            &mut info_reds,
        );
        if charge {
            charge_info_reductions(process, info_reds);
        }
        return result.map(|term| (term, info_reds));
    }

    // `part_res` is indexed by the process-info argument index, like erts' ERTS_PI_ARGS array.
    let mut part_res = [Term::NON_VALUE; PROCESS_INFO_ARG_COUNT];
    if flags & ERTS_PI_FLAG_WANT_MSGS != 0 {
        part_res[4] = process_info_aux(
            factory,
            src,
            process,
            pid,
            4,
            Term::NON_VALUE,
            locks,
            flags & ERTS_PI_FLAG_ALWAYS_WRAP != 0,
            status,
            &mut reserve,
            &mut info_reds,
        )?;
    }

    for item in (0..len).rev() {
        let index = process_info_raw::pi_item(item_ix, item);
        if index == 38 || part_res[index] != Term::NON_VALUE {
            continue;
        }
        part_res[index] = process_info_aux(
            factory,
            src,
            process,
            pid,
            index,
            Term::NON_VALUE,
            locks,
            flags & ERTS_PI_FLAG_ALWAYS_WRAP != 0,
            status,
            &mut reserve,
            &mut info_reds,
        )?;
    }

    let mut result = Term::NIL;
    for item in (0..len).rev() {
        let index = process_info_raw::pi_item(item_ix, item);
        let pair = if index == 38 {
            process_info_aux(
                factory,
                src,
                process,
                pid,
                index,
                process_info_raw::pi_extra(item_extra, item),
                locks,
                flags & ERTS_PI_FLAG_ALWAYS_WRAP != 0,
                status,
                &mut reserve,
                &mut info_reds,
            )?
        } else {
            let pair = part_res[index];
            if index == 0 && pair == Term::NIL && flags & ERTS_PI_FLAG_ALWAYS_WRAP == 0 {
                continue;
            }
            pair
        };
        info_unreserve(&mut reserve, 2);
        result = info_produce(factory, process, reserve, 2, |block| {
            block.cons(pair, result)
        });
    }
    if charge {
        charge_info_reductions(process, info_reds);
    }
    Ok((result, info_reds))
}

/// The process `process_info_aux` reads (`rp` in erts). The result is always built on the
/// caller, whose heap is the factory (`hfact`); `Caller` is the case `rp == c_p`.
/// `CallerForOther` is `rp == c_p` answering another process's request signal: erts sets
/// `ERTS_PI_FLAG_REQUEST_FOR_OTHER` on the request (erl_bif_info.c:1483, `send_signal`).
#[derive(Clone, Copy)]
enum InfoSource<'a> {
    Caller,
    CallerForOther,
    Other(&'a Process),
}

impl<'a> InfoSource<'a> {
    /// The source for reading, given the caller.
    fn read<'b>(self, caller: &'b Process) -> &'b Process
    where
        'a: 'b,
    {
        match self {
            InfoSource::Caller | InfoSource::CallerForOther => caller,
            InfoSource::Other(rp) => rp,
        }
    }
}

/// Items another process answers from its state while its signal queues are empty, without a
/// request signal. erts sends a request for items flagged `ERTS_PI_FLAG_FORCE_SIG_SEND`
/// (`pi_args` in erl_bif_info.c:813-855).
fn remote_readable_ix(item_ix: usize) -> bool {
    item_ix < PI_ARGS.len() && pi_ix2flags(item_ix) & ERTS_PI_FLAG_FORCE_SIG_SEND == 0
}

/// One indexed item of `process_info`, including its key/value tuple.
/// The executor, the light BIF and the remote read all call this, so there is one arm table.
/// `heap_size` and `total_heap_size` are the snapshot of `rp` taken before the signal drain.
/// A foreign `src` answers only items without `ERTS_PI_FLAG_FORCE_SIG_SEND`.
// Port of erts/emulator/beam/erl_bif_info.c:1555-2330 (process_info_aux), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn process_info_aux(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    process: &mut Process,
    pid: Pid,
    item_ix: usize,
    extra: Term,
    locks: u8,
    always_wrap: bool,
    status: Term,
    reserve: &mut usize,
    info_reds: &mut i32,
) -> Result<Term, VmError> {
    *info_reds = info_reds.saturating_add(1);
    // Port of the `ERTS_PI_UNRESERVE(reserve_size, pi_ix2rsz(item_ix))` that starts `process_info_aux`
    // (erl_bif_info.c), OTP-29.1.1.
    info_unreserve(reserve, pi_ix2rsz(item_ix));
    let key = PI_ARGS[item_ix].atom;
    // erl_bif_info.c's ERTS_ENABLE_LOCK_CHECK assertions: ordinary items need MAIN; status,
    // priority and suspending may be read with only MAIN or no item lock.
    if matches!(item_ix, 3 | 18 | 26) {
        debug_assert_eq!(locks & !ERTS_PROC_LOCK_MAIN, 0);
    } else {
        debug_assert_eq!(locks, ERTS_PROC_LOCK_MAIN);
    }
    // Callers check `remote_readable_ix` for a foreign source before the lock.
    debug_assert!(!matches!(src, InfoSource::Other(_)) || remote_readable_ix(item_ix));
    if item_ix == 38 {
        // Port of erts/emulator/beam/erl_bif_info.c:852, OTP-29.1.1.
        let value = process
            .dictionary
            .as_ref()
            .and_then(|dictionary| dictionary.get(extra))
            .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED));
        // Port of erts/emulator/beam/erl_bif_info.c:2288 (ERTS_PI_IX_DICTIONARY_LOOKUP), OTP-29.1.1.
        let value = if process
            .self_pid()
            .is_some_and(|pid| crate::trace::is_sensitive(process, pid))
        {
            Term::atom(arinsal_term::atoms::UNDEFINED)
        } else {
            value
        };
        let tuple_key = info_produce(factory, process, *reserve, 3, |block| {
            block.tuple2(PI_ARGS[9].atom, extra)
        });
        info_unreserve(reserve, 3);
        return Ok(info_produce(factory, process, *reserve, 3, |block| {
            block.tuple2(tuple_key, value)
        }));
    }
    // Port of erts/emulator/beam/erl_bif_info.c:1622 (`switch (item_ix)`), OTP-29.1.1.
    let value = match item_ix {
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:6768 (message queue info), OTP-29.1.1.
        5 => Term::small(src.read(process).inbox.len() as i64).ok_or_else(badarg)?,
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:6794 (messages process info), OTP-29.1.1.
        // Port of erts/emulator/beam/erl_bif_info.c:1692 (ERTS_PI_IX_MESSAGES), OTP-29.1.1.
        4 => process_info_item_messages(factory, process, reserve)?,
        // Port of erts/emulator/beam/erl_bif_info.c:1964 (ERTS_PI_IX_DICTIONARY), OTP-29.1.1.
        9 => process_info_item_dictionary(factory, process, reserve)?,
        // Port of erts/emulator/beam/erl_bif_info.c:1974 (ERTS_PI_IX_TRAP_EXIT), OTP-29.1.1.
        10 => Term::atom(if src.read(process).trap_exit() {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        }),
        12 => {
            let value = src.read(process).heap.heap_size_words();
            info_uint(factory, process, *reserve, value)
        }
        // Port of erts/emulator/beam/erl_message.c:1006 (message queue data info), OTP-29.1.1.
        25 => {
            let rp = src.read(process);
            let mut value = rp.heap.total_heap_size_words();
            // Port of erts/emulator/beam/erl_bif_info.c:2021-2044, OTP-29.1.1.
            if rp.cold.as_ref().is_some_and(|cold| !cold.off_heap_msgq) {
                value = value.saturating_add(rp.inbox.attached_message_words());
            }
            info_uint(factory, process, *reserve, value)
        }
        13 => Term::small(src.read(process).observed_stack_words() as i64).ok_or_else(badarg)?,
        14 => Term::small(
            (std::mem::size_of::<Process>()
                + process.heap.total_heap_size_words() * 8
                + src.read(process).inbox.memory_bytes()
                + process
                    .dictionary
                    .as_ref()
                    .map_or(0, |dictionary| dictionary.memory_bytes())) as i64,
        )
        .ok_or_else(badarg)?,
        17 => {
            // Port of erts/emulator/beam/beam_common.c:2394 (`erts_current_reductions`)
            // and erl_bif_info.c:2115, OTP-29.1.1: the caller itself adds `REDS_IN - FCALLS`
            // of the running slice, which the context switch has not folded into `reds` yet.
            let rp = src.read(process);
            let inflight = if matches!(src, InfoSource::Caller | InfoSource::CallerForOther) {
                // `- virtual_reds`: what ERTS_VBUMP_REDS took is not the process's own work.
                u64::try_from(
                    rp.x.reds_in()
                        .saturating_sub(rp.heap.abi.fcalls)
                        .saturating_sub(i32::try_from(rp.sched_virtual_reds()).unwrap_or(i32::MAX)),
                )
                .unwrap_or(0)
            } else {
                0
            };
            Term::small(
                rp.reductions_used
                    .saturating_add(inflight)
                    .min(i64::MAX as u64) as i64,
            )
            .ok_or_else(badarg)?
        }
        3 => {
            // Suspend count wins over the waiting/runnable/running atom the
            // caller (local BIF or remote request) passed in.
            let rp = src.read(process);
            match (rp.runtime.as_ref(), src) {
                // Port of erts/emulator/beam/erl_process.c:9304 (erts_process_state2status),
                // OTP-29.1.1: another process is classified from its state word.
                (Some(runtime), InfoSource::Other(_)) => {
                    crate::atom_cache::put(runtime.remote_status(pid))
                }
                (Some(runtime), InfoSource::Caller | InfoSource::CallerForOther)
                    if runtime.suspend_active(pid) =>
                {
                    crate::atom_cache::put(runtime.remote_status(pid))
                }
                _ => status,
            }
        }
        16 => src
            .read(process)
            .group_leader_pid(pid)
            .to_term()
            .unwrap_or(Term::NIL),
        6 => process_info_item_links(factory, process, reserve, info_reds)?,
        7 => process_info_item_monitors(factory, process, reserve, pid, info_reds)?,
        8 => process_info_item_monitored_by(factory, process, reserve, pid, info_reds)?,
        // The queue mode is the process's own (erts p->sig_qs.flags FS_OFF_HEAP_MSGQ).
        32 => Term::atom(
            if src
                .read(process)
                .cold
                .as_ref()
                .is_some_and(|cold| cold.off_heap_msgq)
            {
                arinsal_term::atoms::OFF_HEAP
            } else {
                arinsal_term::atoms::ON_HEAP
            },
        ),
        // Port of erts/emulator/beam/erl_bif_info.c:2271 (`rp->flags & F_ASYNC_DIST`),
        // OTP-29.1.1.
        37 => Term::atom(
            if src
                .read(process)
                .heap
                .has_flag(arinsal_term::pflags::F_ASYNC_DIST)
            {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            },
        ),
        11 | 18 => {
            // The flag name is needed as text for the process flag table, and the defaults
            // are per name; only these arms read it.
            let text = PROCESS_INFO_ARG_NAMES[item_ix];
            flag_value(src.read(process), text).unwrap_or_else(|| match text {
                "priority" => Term::atom(arinsal_term::atoms::NORMAL),
                "error_handler" => Term::atom(arinsal_term::atoms::ERROR_HANDLER),
                "save_calls" => Term::atom(arinsal_term::atoms::FALSE),
                _ => Term::small(0).unwrap(),
            })
        }
        23 => process_info_item_backtrace(factory, process, *reserve)?,
        20 => process_info_item_binary(factory, process, *reserve),
        22 => Term::small(0).unwrap(),
        2 => process_info_item_initial_call(factory, src, process, *reserve)?,
        1 => process_info_item_current_function(factory, process, reserve, src)?,
        30 => process_info_item_current_location(factory, process, reserve, src)?,
        31 => {
            // Port of erl_bif_info.c:2400 (`include_i = (p != rp || REQUEST_FOR_OTHER)`): a
            // target answering a request includes its own `i` (where it waits or yielded).
            let include_i = !matches!(src, InfoSource::Caller);
            current_stacktrace(factory, process, reserve, include_i)
        }
        15 => process_info_item_garbage_collection(factory, src, process, *reserve)?,
        33 => process_info_item_garbage_collection_info(factory, src, process, *reserve),
        // Port of erts/emulator/beam/erl_bif_info.c:2183 (ERTS_PI_IX_LAST_CALLS), OTP-29.1.1.
        24 => match crate::trace::saved_calls(src.read(process)) {
            None => Term::atom(arinsal_term::atoms::FALSE),
            Some(calls) => {
                let mut needed = calls.len().checked_mul(6).ok_or_else(badarg)?;
                *reserve = reserve.checked_add(needed).ok_or_else(badarg)?;
                let mut list = Term::NIL;
                // Consed from the tail: newest first, so the list starts with the oldest.
                for call in calls.iter() {
                    let has_tuple = matches!(call, crate::trace::SavedCall::Export(..));
                    let words = if has_tuple { 6 } else { 2 };
                    needed -= words;
                    info_unreserve(reserve, words);
                    list = info_produce(factory, process, *reserve, words, |block| {
                        let item = match call {
                            crate::trace::SavedCall::Send => Term::atom(arinsal_term::atoms::SEND),
                            crate::trace::SavedCall::Receive => {
                                Term::atom(arinsal_term::atoms::RECEIVE)
                            }
                            crate::trace::SavedCall::Timeout => {
                                Term::atom(arinsal_term::atoms::TIMEOUT)
                            }
                            crate::trace::SavedCall::Export(export) => {
                                let Some((module, function, arity)) =
                                    crate::trace::saved_export_mfa(*export)
                                else {
                                    return Err(TermError::BadArg);
                                };
                                block.tuple3(
                                    Term::atom(module),
                                    Term::atom(function),
                                    Term::small(i64::from(arity)).ok_or(TermError::BadArg)?,
                                )
                            }
                        };
                        Ok(block.cons(item, list))
                    })
                    .map_err(process_info_term_error)?;
                }
                if needed > 0 {
                    info_unreserve(reserve, needed);
                }
                list
            }
        },
        21 => {
            let token = crate::seq_trace::token_of(src.read(process));
            let words = token
                .as_ref()
                .map_or(0, crate::seq_trace::Token::heap_words);
            info_produce(factory, process, *reserve, words, |block| {
                token.as_ref().map_or(
                    Ok(Term::NIL),
                    |token| Ok(token.build_on(block.heap_alloc())),
                )
            })
            .map_err(process_info_term_error)?
        }
        26 => suspending_term(factory, process, reserve)?,
        19 => Term::small(trace_mask(src.read(process), pid) as i64).unwrap(),
        0 => process_info_item_registered_name(src.read(process), pid)?,
        35 => {
            Term::small(i64::from(src.read(process).heap.fullsweep_after())).ok_or_else(badarg)?
        }
        27 => {
            // Port of erts/emulator/beam/erl_process.h (`p->min_heap_size`), OTP-29.1.1.
            Term::small(src.read(process).heap.min_heap_size_words() as i64).ok_or_else(badarg)?
        }
        28 => Term::small(src.read(process).heap.min_bin_vheap_size() as i64).ok_or_else(badarg)?,
        29 => {
            let limit = stored_max_heap(src.read(process));
            max_heap_map_factory(factory, process, limit)?
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2256 (ERTS_PI_IX_PARENT), OTP-29.1.1.
        36 => {
            let rp = src.read(process);
            match (
                rp.parent,
                rp.cold.as_ref().and_then(|c| c.parent_external.clone()),
            ) {
                (Some(parent), _) => parent
                    .to_term()
                    .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED)),
                (None, Some(external)) => info_owned_term(factory, process, reserve, &external)?,
                (None, None) => Term::atom(arinsal_term::atoms::UNDEFINED),
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2274-2323 (magic_ref, label,
        // priority_messages), OTP-29.1.1. No magic references live on this heap.
        34 => Term::NIL,
        39 => process_info_item_label(process)?,
        40 => process_info_item_priority_messages(src.read(process))?,
        _ => return Err(badarg()),
    };
    if item_ix == 0 && value == Term::NIL && !always_wrap {
        return Ok(Term::NIL);
    }
    // Port of erts/emulator/beam/erl_bif_info.c:2329-2334 (`pi_ix2arg` then TUPLE2), OTP-29.1.1.
    info_unreserve(reserve, 3);
    Ok(info_produce(factory, process, *reserve, 3, |block| {
        block.tuple2(key, value)
    }))
}

#[inline(never)]
fn process_info_item_messages(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
) -> Result<Term, VmError> {
    let sensitive = process
        .self_pid()
        .is_some_and(|pid| crate::trace::is_sensitive(process, pid));
    if sensitive {
        return Ok(Term::NIL);
    }
    process.inbox.prep_msgq_for_inspection(process.runtime);
    let messages = process.inbox.terms_for_inspection();
    let mut result = Term::NIL;
    for message in messages.into_iter().rev() {
        let copy_words = arinsal_term::size_object(message);
        let words = copy_words.checked_add(2).ok_or_else(badarg)?;
        info_unreserve(reserve, words);
        result = info_produce(factory, process, *reserve, words, |block| {
            let copied = block.copy_struct(message, copy_words)?;
            Ok(block.cons(copied, result))
        })
        .map_err(process_info_term_error)?;
    }
    Ok(result)
}

#[inline(never)]
fn process_info_item_dictionary(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
) -> Result<Term, VmError> {
    let sensitive = process
        .self_pid()
        .is_some_and(|pid| crate::trace::is_sensitive(process, pid));
    let entries = process
        .dictionary
        .as_ref()
        .filter(|_| !sensitive)
        // erts_dictionary_copy scans ascending buckets and conses each copied entry.
        .map(|dictionary| dictionary.entries_reversed())
        .unwrap_or_default();
    let mut result = Term::NIL;
    for (key, value) in entries.into_iter().rev() {
        let key_words = arinsal_term::size_object(key);
        let value_words = arinsal_term::size_object(value);
        let words = key_words
            .checked_add(value_words)
            .and_then(|words| words.checked_add(5))
            .ok_or_else(badarg)?;
        info_unreserve(reserve, words);
        result = info_produce(factory, process, *reserve, words, |block| {
            let key = block.copy_struct(key, key_words)?;
            let value = block.copy_struct(value, value_words)?;
            let tuple = block.tuple2(key, value);
            Ok(block.cons(tuple, result))
        })
        .map_err(process_info_term_error)?;
    }
    Ok(result)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ProcessInfoLinkInfo {
    entity: Term,
    named: i32,
    kind: u32,
    node: Term,
    pid: Term,
}

#[inline(never)]
fn process_info_item_links(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
    info_reds: &mut i32,
) -> Result<Term, VmError> {
    // Port of MonitorInfoCollection and collect_one_link in
    // erts/emulator/beam/erl_bif_info.c:528-590, OTP-29.1.1. The link arm uses the same 32-byte
    // records and grows its scratch array by MI_INC (50) only when the first eligible link arrives.
    const MI_INC: usize = 50;
    let mut links = Vec::<ProcessInfoLinkInfo>::new();
    let mut heap_words = 0usize;
    let kind_port = crate::monitor_link::node_type::LINK_PORT;
    let mut external = Vec::new();
    for node in process.links.iter() {
        if node.unlinking() != 0 {
            continue;
        }
        if let Some(pid) = node.external_pid() {
            // collect_one_link: `2 + NC_HEAP_SIZE(entity)` for the external pid.
            external.push(pid);
            heap_words += 2 + 4;
            continue;
        }
        let entity = if node.kind() == kind_port {
            Term::port(crate::proc_create::port_of_link_key(node.other()))
        } else {
            Pid::from_data(node.other()).to_term()
        };
        if let Some(entity) = entity {
            if links.len() == links.capacity() {
                links.reserve_exact(MI_INC);
            }
            links.push(ProcessInfoLinkInfo {
                entity,
                named: 0,
                kind: node.kind(),
                node: Term::NIL,
                pid: Term::NIL,
            });
            // collect_one_link adds `2 + NC_HEAP_SIZE(entity)`; pid and port terms are
            // immediate in Arinsal, so NC_HEAP_SIZE is zero.
            heap_words += 2;
        }
    }

    *info_reds = info_reds.saturating_add((links.len() / 4) as i32);
    *reserve += heap_words;
    *info_reds = info_reds.saturating_add((external.len() / 4) as i32);
    let mut result = Term::NIL;
    for link in links {
        info_unreserve(reserve, 2);
        result = info_produce(factory, process, *reserve, 2, |block| {
            block.cons(link.entity, result)
        });
    }
    for pid in external {
        info_unreserve(reserve, 6);
        result = info_produce(factory, process, *reserve, 6, |block| {
            let node = arinsal_term::Node::new(arinsal_term::Atom(pid.sysname), pid.creation);
            let entity = block.external_pid(node, pid.number, pid.serial);
            block.cons(entity, result)
        });
    }
    Ok(result)
}

#[inline(never)]
fn process_info_item_monitors(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
    _pid: Pid,
    info_reds: &mut i32,
) -> Result<Term, VmError> {
    enum Object {
        Term(Term),
        Remote(crate::dist::RemoteObject),
        NameNode(Term, Term),
    }
    let mut process_objects = process
        .monitors
        .iter()
        .filter_map(|monitor| match monitor.origin_state() {
            Some(crate::proc_create::OriginMonitor::Process(_)) => {
                Pid::from_data(monitor.other()).to_term().map(Object::Term)
            }
            Some(crate::proc_create::OriginMonitor::Distributed) if !monitor.spawn_pending() => {
                crate::dist::remote_object(monitor.info()).map(Object::Remote)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    process_objects.reverse();
    let mut entries = process_objects
        .into_iter()
        .map(|object| (Term::atom(arinsal_term::atoms::PROCESS), object))
        .collect::<Vec<_>>();
    let mut port_objects = process
        .monitors
        .iter()
        .filter_map(|monitor| match monitor.origin_state() {
            Some(crate::proc_create::OriginMonitor::Port {
                name: Some(name), ..
            }) => Some(Object::NameNode(
                Term::atom(*name),
                crate::atom_cache::put(crate::node_tables::this_node().0),
            )),
            Some(crate::proc_create::OriginMonitor::Port {
                port_id: Some(id), ..
            }) => Term::port(*id).map(Object::Term),
            _ => None,
        })
        .collect::<Vec<_>>();
    port_objects.reverse();
    entries.extend(
        port_objects
            .into_iter()
            .map(|object| (Term::atom(arinsal_term::atoms::PORT), object)),
    );
    *info_reds = info_reds.saturating_add((entries.len() / 4) as i32);

    let mut result = Term::NIL;
    for (kind, object) in entries.into_iter().rev() {
        let object_words = match &object {
            Object::Term(_) => 0,
            Object::Remote(remote) => remote.heap_words(),
            Object::NameNode(..) => 3,
        };
        let words = object_words.checked_add(5).ok_or_else(badarg)?;
        info_unreserve(reserve, words);
        result = info_produce(factory, process, *reserve, words, |block| {
            let object = match &object {
                Object::Term(term) => *term,
                Object::Remote(remote) => remote.build(block.heap_alloc())?,
                Object::NameNode(name, node) => block.tuple2(*name, *node),
            };
            let pair = block.tuple2(kind, object);
            Ok(block.cons(pair, result))
        })
        .map_err(process_info_term_error)?;
    }
    Ok(result)
}

#[inline(never)]
fn process_info_item_monitored_by(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
    _pid: Pid,
    info_reds: &mut i32,
) -> Result<Term, VmError> {
    enum Item {
        Term(Term),
        ExternalPid(arinsal_sched::ExternalPid),
        Magic(arinsal_term::MagicBin),
    }
    let mut items = process
        .lt_monitors
        .iter()
        .filter_map(|monitor| {
            let term = if monitor.kind() == crate::monitor_link::node_type::MONITOR_PORT {
                Term::port(monitor.other())
            } else {
                Pid::from_data(monitor.other()).to_term()
            };
            term.map(Item::Term)
        })
        .collect::<Vec<_>>();
    for monitor in process
        .monitors
        .iter()
        .filter(|monitor| monitor.is_target())
    {
        match monitor.info().external_origin() {
            Some(origin) => {
                items.push(Item::ExternalPid(origin.watcher));
            }
            None => {
                if let Some(pid) = Pid::from_data(monitor.other()).to_term() {
                    items.push(Item::Term(pid));
                }
            }
        }
    }
    items.reverse();
    if let Some(cold) = process.cold.as_ref() {
        items.extend(
            cold.resource_monitors
                .values()
                .filter_map(|monitor| monitor.resource_ref())
                .map(Item::Magic),
        );
    }
    *info_reds = info_reds.saturating_add((items.len() / 4) as i32);

    let mut result = Term::NIL;
    for item in items.into_iter().rev() {
        let words = match &item {
            Item::Term(_) => 2,
            Item::ExternalPid(_) => 6,
            Item::Magic(_) => 5,
        };
        info_unreserve(reserve, words);
        result = info_produce(factory, process, *reserve, words, |block| {
            let term = match &item {
                Item::Term(term) => *term,
                Item::ExternalPid(pid) => crate::dist::external_pid_term(block.heap_alloc(), *pid)
                    .map_err(|_| TermError::BadArg)?,
                Item::Magic(owner) => block.magic_ref(owner.clone()),
            };
            Ok(block.cons(term, result))
        })
        .map_err(process_info_term_error)?;
    }
    Ok(result)
}

#[inline(never)]
fn process_info_item_backtrace(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: usize,
) -> Result<Term, VmError> {
    let text = backtrace_text(process)?;
    let words = if text.len() <= 64 {
        2 + text.len().div_ceil(8)
    } else {
        8
    };
    info_produce(factory, process, reserve, words, |block| {
        block.binary(&text)
    })
    .map_err(process_info_term_error)
}

#[inline(never)]
fn process_info_item_binary(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: usize,
) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c:2135-2160, OTP-29.1.1.
    let entries = process.heap.off_heap_binary_info();
    let words: usize = entries
        .iter()
        .map(|(pointer, bytes, references)| {
            6 + uint_words(*pointer) + uint_words(*bytes) + uint_words(*references)
        })
        .sum();
    info_produce(factory, process, reserve, words, |block| {
        let mut list = Term::NIL;
        for (pointer, bytes, references) in entries.into_iter().rev() {
            let pointer = block.int_from_u64(pointer as u64);
            let bytes = block.int_from_u64(bytes as u64);
            let references = block.int_from_u64(references as u64);
            let tuple = block.tuple3(pointer, bytes, references);
            list = block.cons(tuple, list);
        }
        list
    })
}

#[inline(never)]
fn process_info_item_initial_call(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    process: &mut Process,
    reserve: usize,
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/erl_bif_info.c:1649-1654 (`ERTS_PI_IX_INITIAL_CALL`): read
    // `rp->u.initial` as words and preserve the stored terms as-is.
    let initial = src.read(process).initial;
    let arity = Term::small(initial.arity as i64).ok_or_else(badarg)?;
    Ok(info_produce(factory, process, reserve, 4, |block| {
        block.tuple3(
            crate::native_hooks::from_raw(initial.module),
            crate::native_hooks::from_raw(initial.function),
            arity,
        )
    }))
}

#[inline(never)]
fn process_info_item_current_function(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
    src: InfoSource<'_>,
) -> Result<Term, VmError> {
    current_function(factory, process, reserve, src, false)
}

#[inline(never)]
fn process_info_item_current_location(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
    src: InfoSource<'_>,
) -> Result<Term, VmError> {
    current_function(factory, process, reserve, src, true)
}

use crate::beam_ranges::{erts_lookup_function_info, erts_set_current_function};

/// Port of erts/emulator/beam/erl_bif_info.c:2341 (`current_function`), OTP-29.1.1.
///
/// `full_info` is 0 for `current_function` and 1 for `current_location`. A request answered
/// by the target (`CallerForOther`) carries `ERTS_PI_FLAG_REQUEST_FOR_OTHER`, so it reports
/// `rp->current` / `rp->i` rather than the continuation on the stack.
fn current_function(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
    src: InfoSource<'_>,
    full_info: bool,
) -> Result<Term, VmError> {
    let (mut current, i) = {
        let rp = src.read(process);
        (
            rp.heap.abi.current as *const arinsal_term::ErtsCodeMfa,
            rp.heap.abi.i as usize,
        )
    };
    let mut write_current = false;
    let mut current_info = std::mem::MaybeUninit::uninit();
    let fi = if current.is_null() {
        let fi = erts_lookup_function_info(&mut current_info, i, full_info);
        current = fi.mfa;
        write_current = true;
        fi
    } else if full_info {
        let fi = erts_lookup_function_info(&mut current_info, i, full_info);
        if fi.present() {
            fi
        } else {
            erts_set_current_function(&mut current_info, current)
        }
    } else {
        erts_set_current_function(&mut current_info, current)
    };
    if matches!(src, InfoSource::Caller) {
        // process_info is a heavy BIF: the continuation on E is the caller, which is what
        // this item has historically returned for a process inspecting itself.
        let return_address = crate::raw::beam_common_ffi::printable_return_address(
            std::ptr::from_ref(&process.heap.abi),
            process.heap.abi.stop,
        );
        let mut caller = std::mem::MaybeUninit::uninit();
        let caller = erts_lookup_function_info(&mut caller, return_address, full_info);
        if caller.present() {
            *fi = *caller;
            current = caller.mfa;
            write_current = true;
        }
    }
    if write_current && !matches!(src, InfoSource::Other(_)) {
        process.heap.abi.current = current.cast();
    }
    if current.is_null() && !fi.present() {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    }
    if full_info {
        // erl_bif_info.c:2384 / utils.c:3430 (`erts_build_mfa_item`): names come from `fi.mfa`.
        Ok(info_produce(
            factory,
            process,
            *reserve,
            fi.needed,
            |block| {
                let hp = block.heap_alloc().alloc_halloc(fi.needed);
                let mut frame = Term::NIL;
                crate::stacktrace::erts_build_mfa_item(
                    fi,
                    hp,
                    Term::atom(arinsal_term::atoms::TRUE),
                    &mut frame,
                    Term::NIL,
                );
                frame
            },
        ))
    } else if !current.is_null() {
        // erl_bif_info.c:2388: TUPLE3 from `rp->current` after the writes above.
        let mfa_ref = crate::natives::raw::code_mfa(current as usize);
        let arity = Term::small(mfa_ref.arity as i64).ok_or_else(badarg)?;
        Ok(info_produce(factory, process, *reserve, 4, |block| {
            block.tuple3(
                crate::native_hooks::from_raw(mfa_ref.module),
                crate::native_hooks::from_raw(mfa_ref.function),
                arity,
            )
        }))
    } else {
        let mfa = fi.mfa();
        let arity = Term::small(mfa.arity as i64).ok_or_else(badarg)?;
        Ok(info_produce(factory, process, *reserve, 4, |block| {
            block.tuple3(
                crate::native_hooks::from_raw(mfa.module),
                crate::native_hooks::from_raw(mfa.function),
                arity,
            )
        }))
    }
}

/// Port of `ERTS_PI_IX_GARBAGE_COLLECTION` in erts/emulator/beam/erl_bif_info.c
/// (`process_info_aux`), OTP-29.1.1: the `max_heap_size` map is one factory allocation and the
/// five rows are one more, `5 * (3 + 2)` words.
#[inline(never)]
fn process_info_item_garbage_collection(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    process: &mut Process,
    reserve: usize,
) -> Result<Term, VmError> {
    let rp = src.read(process);
    let stored = stored_max_heap(rp);
    let min_bin_vheap_size = rp.heap.min_bin_vheap_size();
    let min_heap_size = rp.heap.min_heap_size_words();
    let fullsweep_after = rp.heap.fullsweep_after();
    let minor_gcs = rp.heap.minor_gcs();
    let limit = max_heap_map_factory(factory, process, stored)?;
    let min_bin_vheap_size = Term::small(min_bin_vheap_size as i64).unwrap();
    let min_heap_size = Term::small(min_heap_size as i64).ok_or_else(badarg)?;
    let fullsweep_after = Term::small(i64::from(fullsweep_after)).unwrap();
    let minor_gcs = Term::small(i64::from(minor_gcs)).unwrap();
    info_produce(factory, process, reserve, 5 * (3 + 2), |block| {
        let mut rows = [Term::NIL; 5];
        for (row, (name, value)) in rows.iter_mut().zip([
            (Term::atom(arinsal_term::atoms::MAX_HEAP_SIZE), limit),
            (
                Term::atom(arinsal_term::atoms::MIN_BIN_VHEAP_SIZE),
                min_bin_vheap_size,
            ),
            (
                Term::atom(arinsal_term::atoms::MIN_HEAP_SIZE),
                min_heap_size,
            ),
            (
                Term::atom(arinsal_term::atoms::FULLSWEEP_AFTER),
                fullsweep_after,
            ),
            // Port of DECL_AM(minor_gcs) in erl_bif_info.c's process_info_aux: OTP interns this
            // per item while the other four row keys are predeclared atoms.
            (crate::atom_cache::put("minor_gcs"), minor_gcs),
        ]) {
            *row = block.tuple2(name, value);
        }
        block.list_from_slice(&rows)
    })
    .map_err(process_info_term_error)
}

/// The six sizes `monitor_long_gc_session` and `monitor_large_heap_session` report, in tag order:
/// `old_heap_block_size`, `heap_block_size`, `mbuf_size`, `stack_size`, `old_heap_size`,
/// `heap_size`. Port of erts/emulator/beam/erl_trace.c (monitor_large_heap_session,
/// monitor_long_gc_session), OTP-29.1.1.
pub(crate) fn monitor_heap_sizes(process: &Process) -> [(&'static str, usize); 6] {
    let sized = process.heap.gc_info_words();
    [
        ("old_heap_block_size", sized.old_heap_block_size),
        ("heap_block_size", sized.heap_block_size),
        ("mbuf_size", sized.mbuf_size),
        ("stack_size", process.observed_stack_words()),
        ("old_heap_size", sized.old_heap_size),
        ("heap_size", sized.heap_size),
    ]
}

/// The sizing pass of `erts_process_gc_info(p, &sz, NULL, ...)`: words of the info list.
// Port of erts/emulator/beam/erl_gc.c:3650-3728 (`erts_process_gc_info`) and
// erts/emulator/beam/utils.c:691-721 (`erts_bld_atom_uword_2tup_list`), OTP-29.1.1.
pub(crate) fn process_gc_info_words(
    process: &Process,
    extra_heap_size: usize,
    extra_old_heap_size: usize,
) -> usize {
    gc_info_entries(&process.heap, extra_heap_size, extra_old_heap_size)
        .iter()
        .map(|(_, value)| 5 + uint_words(*value))
        .sum()
}

/// The build pass of `erts_process_gc_info(p, NULL, &hp, ...)`: `hp` is a block of at least
/// [`process_gc_info_words`] words. The rows are consed last to first, each tuple immediately
/// followed by its cell, as `erts_bld_atom_uword_2tup_list` lays them out.
// Port of erts/emulator/beam/erl_gc.c:3650-3728 (`erts_process_gc_info`) and
// erts/emulator/beam/utils.c:691-721 (`erts_bld_atom_uword_2tup_list`), OTP-29.1.1.
pub(crate) fn build_process_gc_info(
    builder: &mut TermBuilder<'_, TemporaryTermBuffer>,
    process: &Process,
    extra_heap_size: usize,
    extra_old_heap_size: usize,
) -> Term {
    let entries = gc_info_entries(&process.heap, extra_heap_size, extra_old_heap_size);
    build_gc_info_list(builder, entries)
}

// Port of erts/emulator/beam/utils.c (`erts_bld_atom_uword_2tup_list`), OTP-29.1.1.
fn build_gc_info_list<H: HeapAlloc>(
    builder: &mut TermBuilder<'_, H>,
    entries: [(Term, usize); 11],
) -> Term {
    let mut res = Term::NIL;
    for (key, value) in entries.into_iter().rev() {
        let value = builder.int_from_u64(value as u64);
        let tuple = builder.tuple2(key, value);
        res = builder.cons(tuple, res);
    }
    res
}

/// `erts_process_gc_info` for `reached_max_heap_size`; its term lives in an ERTS_ALC_T_TMP
/// allocation until both the GC trace event and logger message have copied it.
// Port of erts/emulator/beam/erl_gc.c:3650-3728 (`erts_process_gc_info`), OTP-29.1.1.
pub(crate) fn process_gc_info(
    process: &Process,
    extra_heap_size: usize,
    extra_old_heap_size: usize,
) -> (TemporaryTermBuffer, Term) {
    let words = process_gc_info_words(process, extra_heap_size, extra_old_heap_size);
    let mut heap = TemporaryTermBuffer::new(words).expect("erts_alloc ERTS_ALC_T_TMP");
    let message = build_process_gc_info(
        &mut TermBuilder::new(&mut heap),
        process,
        extra_heap_size,
        extra_old_heap_size,
    );
    (heap, message)
}

// Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, ERTS_PI_IX_GARBAGE_COLLECTION_INFO)
// and erl_gc.c (erts_process_gc_info), OTP-29.1.1.
#[inline(never)]
fn process_info_item_garbage_collection_info(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    process: &mut Process,
    reserve: usize,
) -> Term {
    let words = process_gc_info_words(src.read(process), 0, 0);
    info_produce(factory, process, reserve, words, |block| {
        // On a self query, producing the block can change both HEAP_TOP and MBUF_SIZE.
        let heap = match src {
            InfoSource::Caller | InfoSource::CallerForOther => block.heap_alloc().process_heap(),
            InfoSource::Other(rp) => &rp.heap,
        };
        let entries = gc_info_entries(heap, 0, 0);
        build_gc_info_list(block, entries)
    })
}

fn uint_words(value: usize) -> usize {
    if value <= arinsal_term::MAX_SMALL as usize {
        0
    } else {
        2
    }
}

// Port of erts/emulator/beam/erl_gc.c (`erts_process_gc_info` tags and values), OTP-29.1.1.
fn gc_info_entries(
    heap: &arinsal_term::ProcessHeap,
    extra_heap_size: usize,
    extra_old_heap_size: usize,
) -> [(Term, usize); 11] {
    use arinsal_term::atoms;

    // The four ERTS_DECL_AM tags are resolved in order before either heap read.
    let tags = [
        Term::atom(atoms::OLD_HEAP_BLOCK_SIZE),
        Term::atom(atoms::HEAP_BLOCK_SIZE),
        Term::atom(atoms::MBUF_SIZE),
        Term::atom(atoms::RECENT_SIZE),
        Term::atom(atoms::STACK_SIZE),
        Term::atom(atoms::OLD_HEAP_SIZE),
        Term::atom(atoms::HEAP_SIZE),
        crate::atom_cache::put("bin_vheap_size"),
        crate::atom_cache::put("bin_vheap_block_size"),
        crate::atom_cache::put("bin_old_vheap_size"),
        crate::atom_cache::put("bin_old_vheap_block_size"),
    ];
    let sizes = heap.gc_info_words();
    let values = [
        sizes.old_heap_block_size + extra_old_heap_size,
        sizes.heap_block_size + extra_heap_size,
        sizes.mbuf_size,
        sizes.recent_size,
        sizes.stack_size,
        sizes.old_heap_size,
        sizes.heap_size,
        heap.bin_vheap_used() as usize,
        heap.bin_vheap_block_size() as usize,
        heap.bin_old_vheap_used() as usize,
        heap.bin_old_vheap_block_size() as usize,
    ];
    std::array::from_fn(|index| (tags[index], values[index]))
}

#[inline(never)]
fn process_info_item_registered_name(process: &Process, pid: Pid) -> Result<Term, VmError> {
    Ok({
        let runtime = process.runtime.as_ref().ok_or_else(badarg)?;
        match runtime
            .scheduler()
            .map_err(|_| badarg())?
            .registered_atom_index(pid)
        {
            Some(index) => Term::atom(arinsal_term::Atom(index)),
            None => Term::NIL,
        }
    })
}

#[inline(never)]
fn process_info_item_label(process: &mut Process) -> Result<Term, VmError> {
    Ok({
        let label_key = Term::atom(arinsal_term::atoms::DOLLARPROCESSLABEL);
        process
            .dictionary
            .as_ref()
            .and_then(|dictionary| dictionary.get(label_key))
            .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED))
    })
}

#[inline(never)]
fn process_info_item_priority_messages(process: &Process) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/erl_bif_info.c:2320 (ERTS_PI_IX_PRIORITY_MESSAGES), OTP-29.1.1.
    Ok(Term::atom(
        if process.inbox.flags() & crate::receive::FS_PRIO_MQ != 0 {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        },
    ))
}

/// `term2list_dsprintf`: the term printed with `%T` into a list of bytes.
// Port of erts/emulator/beam/bif.c (term2list_dsprintf), OTP-29.1.1.
pub(crate) fn term2list_dsprintf(process: &mut Process, term: Term) -> Result<Term, VmError> {
    let bytes = super::sys::printf_t(term, -1)
        .into_iter()
        .map(|byte| Term::small(i64::from(byte)).unwrap());
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .list_from_iter(bytes)
        .map_err(|error| VmError::Unsupported(format!("term2list_dsprintf allocation: {error:?}")))
}

/// Latin-1 integer list to bytes; `None` when longer than `max` or not a proper list.
fn intlist_to_buf(term: Term, max: usize) -> Option<Vec<u8>> {
    // Port of erts/emulator/beam/bif.c:4525 (list_to_pid_1), OTP-29.1.1:
    // erts allocates its fixed 65-byte temporary buffer before walking the list.
    let mut buf = Vec::with_capacity(max + 1);
    let mut current = term;
    while current.classify() == TermKind::List {
        if buf.len() >= max {
            return None;
        }
        // SAFETY: The charlist remains on the caller's heap for this BIF.
        let (head, tail) = unsafe { current.cons_ref()? };
        let byte = head.as_small().filter(|&n| (0..=255).contains(&n))? as u8;
        buf.push(byte);
        current = tail;
    }
    (current == Term::NIL).then_some(buf)
}

fn parse_uint(bytes: &[u8], i: &mut usize) -> Option<u64> {
    if *i >= bytes.len() || !bytes[*i].is_ascii_digit() {
        return None;
    }
    let mut value = 0u64;
    while *i < bytes.len() && bytes[*i].is_ascii_digit() {
        // erts parses into Uint, so decimal overflow wraps at the machine-word width.
        value = value
            .wrapping_mul(10)
            .wrapping_add(u64::from(bytes[*i] - b'0'));
        *i += 1;
    }
    Some(value)
}

// Port of erts/emulator/beam/bif.c:4525 (list_to_pid_1), OTP-29.1.1.
pub(crate) fn list_to_pid(_process: &mut Process, chars: Term) -> Result<Term, VmError> {
    let buf = intlist_to_buf(chars, 64).ok_or_else(badarg)?;
    let mut i = 0;
    if buf.get(i) != Some(&b'<') {
        return Err(badarg());
    }
    i += 1;
    let a = parse_uint(&buf, &mut i).ok_or_else(badarg)?;
    if buf.get(i) != Some(&b'.') {
        return Err(badarg());
    }
    i += 1;
    let b = parse_uint(&buf, &mut i).ok_or_else(badarg)?;
    if buf.get(i) != Some(&b'.') {
        return Err(badarg());
    }
    i += 1;
    let c = parse_uint(&buf, &mut i).ok_or_else(badarg)?;
    if buf.get(i) != Some(&b'>') || i + 1 != buf.len() {
        return Err(badarg());
    }
    // Channel 0 is this node. Other channels need a connected dist entry.
    if a != 0 {
        return Err(badarg());
    }
    if b >= (1 << 28) || c > u32::MAX as u64 {
        return Err(badarg());
    }
    Term::pid(b as u32, c as u32).ok_or_else(badarg)
}

// Port of erts/emulator/beam/bif.c:4608 (list_to_port_1), OTP-29.1.1.
pub(crate) fn list_to_port(chars: Term) -> Result<Term, VmError> {
    let buf = intlist_to_buf(chars, 6 + 11 + 21 + 1).ok_or_else(badarg)?;
    if !buf.starts_with(b"#Port<") {
        return Err(badarg());
    }
    let mut i = 6;
    let node = parse_uint(&buf, &mut i).ok_or_else(badarg)?;
    if buf.get(i) != Some(&b'.') {
        return Err(badarg());
    }
    i += 1;
    let num = parse_uint(&buf, &mut i).ok_or_else(badarg)?;
    if buf.get(i) != Some(&b'>') || i + 1 != buf.len() {
        return Err(badarg());
    }
    if node != 0 {
        return Err(badarg());
    }
    if num >= (1_u64 << 60) {
        return Err(badarg());
    }
    Term::port(num).ok_or_else(badarg)
}

// Port of erts/emulator/beam/bif.c:4705 (list_to_ref_1), OTP-29.1.1.
pub(crate) fn list_to_ref(process: &mut Process, chars: Term) -> Result<Term, VmError> {
    // `#Ref<` + up to 4×(10 digits + `.`) + `\0` bound from OTP.
    let buf = intlist_to_buf(chars, 5 + 4 * 11 + 1).ok_or_else(badarg)?;
    if !buf.starts_with(b"#Ref<") {
        return Err(badarg());
    }
    let mut i = 5;
    let mut ints = Vec::new();
    loop {
        let value = parse_uint(&buf, &mut i).ok_or_else(badarg)?;
        if value > u32::MAX as u64 {
            return Err(badarg());
        }
        ints.push(value as u32);
        if buf.get(i) == Some(&b'>') {
            break;
        }
        if buf.get(i) != Some(&b'.') {
            return Err(badarg());
        }
        i += 1;
        if ints.len() > 3 {
            return Err(badarg());
        }
    }
    if i + 1 != buf.len() || ints.len() < 2 {
        return Err(badarg());
    }
    let channel = ints[0];
    if channel != 0 {
        return Err(badarg());
    }
    // Print order is reversed; rebuild as `[n0, n1, n2]`.
    let mut refn = [0u32; 3];
    let n = ints.len() - 1;
    if n != 3 {
        return Err(badarg());
    }
    for (slot, value) in ints[1..].iter().rev().enumerate() {
        refn[slot] = *value;
    }
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    // erts_magic_ref_lookup_bin: numbers of a saved magic reference give that reference.
    let saved = ((refn[1] & (1 << 17)) != 0)
        .then(|| arinsal_term::MagicBin::lookup_saved_numbers(refn))
        .flatten();
    if let Some(owner) = saved {
        return Ok(TermBuilder::new(&mut heap).magic_ref(owner));
    }
    Ok(Term::local_ref(&mut heap, refn))
}

fn dictionary_lookup(selector: Term) -> Option<(Term, Term)> {
    let (tag, key) = tuple2(selector)?;
    (tag == Term::atom(arinsal_term::atoms::DICTIONARY)).then_some((key, selector))
}

/// `module:function/arity + offset` of a code address, as `print_function_from_pc` prints it.
fn function_from_pc(pc: usize) -> Option<String> {
    let mfa = crate::beam_ranges::erts_find_function_from_pc(pc)?;
    let (module, function, arity) = crate::native_bridge::mfa_names(mfa);
    Some(format!(
        "{module}:{function}/{arity} + {}",
        pc - crate::native_bridge::erts_codemfa_to_code(mfa)
    ))
}

/// The process's code address: erts `c_p->i`. A process woken in native code handles its
/// signals before the native entry takes `native_pc`; its position is then still in `c_p->i`.
fn native_position(process: &Process) -> Option<usize> {
    process
        .native_pc()
        .or_else(|| Some(process.heap.abi.i as usize).filter(|&pc| pc != 0))
}

/// `module:function/arity + offset` of a native code address.
fn pc_description(word: Term, native: bool) -> String {
    let address = word.tagged_word() as usize;
    let is_native = native || arinsal_term::is_cp(address as u64);
    if is_native && let Some(text) = function_from_pc(address) {
        return text;
    }
    "unknown function".into()
}

/// The text of `process_info(Pid, backtrace)`: program counter and the stack, innermost first.
// Port of erts/emulator/beam/erl_process.c:14896 (erts_stack_dump), :14911
// (erts_program_counter_info), :14970 (stack_element_dump), OTP-29.1.1.
// The `backtrace` item is always answered by the target while it handles the request
// signal (`ERTS_PI_FLAG_FORCE_SIG_SEND`), so the target is in a running state when
// `erts_program_counter_info` reads it and prints neither `arity = N` nor the registers.
fn backtrace_text(process: &mut Process) -> Result<Vec<u8>, VmError> {
    if process
        .self_pid()
        .is_some_and(|pid| crate::trace::is_sensitive(process, pid))
    {
        return Ok(Vec::new());
    }
    Ok(backtrace_with(process))
}

fn backtrace_with(process: &Process) -> Vec<u8> {
    use std::io::Write as _;
    let mut text: Vec<u8> = Vec::new();
    // Port of erts/emulator/beam/erl_process.c:14916 (erts_program_counter_info prints p->i)
    // and bif.h:322 (`p->i = beam_bif_export_trap`), OTP-29.1.1. A trapped BIF is not inside
    // the caller's native function; the PC is the export-trap entry.
    let export_trap = process.heap.abi.i as usize == crate::bif_traps::bif_export_trap_pc();
    let native_pc = process
        .native_pc()
        .filter(|pc| {
            arinsal_term::is_cp(*pc as u64)
                && crate::beam_ranges::erts_find_function_from_pc(*pc).is_some()
        })
        .or_else(|| {
            let pc = process.native_call_pc;
            (pc != 0
                && arinsal_term::is_cp(pc as u64)
                && crate::beam_ranges::erts_find_function_from_pc(pc).is_some())
            .then_some(pc)
        });
    let dirty_continuation = crate::erl_nfunc_sched::trampoline_mfa(process);
    // Port of erts/emulator/beam/erl_process.c:14956 (print_function_from_pc), OTP-29.1.1.
    let (address, description) = if let Some((module, function, arity)) = dirty_continuation {
        // erts has already set p->i to the scheduled dirty continuation while it waits to run;
        // that continuation has no code address here.
        (0, format!("{module}:{function}/{arity} + 0"))
    } else {
        match native_pc {
            Some(pc) => (pc, pc_description(Term::NIL, true)),
            None => (0, "unknown function".to_owned()),
        }
    };
    let description = match native_pc {
        Some(pc) if dirty_continuation.is_none() => function_from_pc(pc).unwrap_or(description),
        _ => description,
    };
    if export_trap {
        let _ = writeln!(
            text,
            "Program counter: {:#018x} (unknown function)",
            crate::bif_traps::bif_export_trap_pc()
        );
    } else {
        let _ = writeln!(text, "Program counter: {address:#018x} ({description})");
    }
    let base = process.heap.heap_cursor().1 as usize;
    let mut yreg = 0usize;
    for index in 0..process.heap.stack_words() {
        let Some(word) = process.heap.stack_get(index) else {
            continue;
        };
        let raw = word.tagged_word() as usize;
        let native_return = arinsal_term::is_cp(raw as u64);
        // Port of erts/emulator/beam/erl_process.c:14938-14953
        // (erts_internal_fun_description_from_pc), OTP-29.1.1: the exit bridge is the
        // return address of a process's first call, erts' `beam_normal_exit`.
        let normal_exit = raw == crate::native_bridge::bridge_return_address();
        // A trace frame's return address is a CP of no function
        // (erts_internal_fun_description_from_pc).
        let trace_frame = crate::trace::TraceFrameKind::of(raw).is_some();
        if native_return || normal_exit || trace_frame {
            let slot = base.wrapping_add(index * 8);
            let description = if normal_exit {
                "<terminate process normally>".into()
            } else {
                pc_description(word, native_return)
            };
            let _ = writeln!(
                text,
                "\n{slot:#018x} Return addr {raw:#018x} ({description})"
            );
            yreg = 0;
            continue;
        }
        let _ = write!(text, "{:<8} ", format!("y({yreg})"));
        yreg += 1;
        if word.classify() == TermKind::Catch {
            // Port of erts/emulator/beam/erl_process.c:14992-14995 (stack_element_dump), OTP-29.1.1:
            // the catch's handler pc and its function.
            let pc = crate::stacktrace::native_catch_address(word).unwrap_or(0);
            let description = function_from_pc(pc).unwrap_or_else(|| "unknown function".into());
            let _ = writeln!(text, "Catch {pc:#018x} ({description})");
        } else {
            // stack_element_dump: `%T\n` with the default print budget.
            text.extend(super::sys::printf_t(word, -1));
            text.push(b'\n');
        }
    }
    text
}

fn current_stacktrace(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
    include_i: bool,
) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c:2397-2404 (current_stacktrace), OTP-29.1.1:
    // erts reads the runtime-wide limit, shared by every scheduler.
    let depth = crate::erl_init::erts_backtrace_depth();
    crate::stacktrace::build_for_process_info(factory, process, depth, include_i, reserve)
}

pub(crate) fn live(process: &Process, pid: Pid) -> Result<bool, VmError> {
    Ok(process
        .runtime
        .as_ref()
        .ok_or_else(badarg)?
        .scheduler()?
        .lookup(pid))
}

/// Charge the reductions of one `process_info` call (erl_bif_info.c:1601 and :1424, BUMP_REDS),
/// after its values are built, so this call's bump is visible to the next `process_info`.
// FCALLS is the live counter from native code and from the executor alike (`fold_fcalls`).
fn charge_info_reductions(process: &mut Process, info_reds: i32) {
    process.heap.abi.fcalls = process.heap.abi.fcalls.saturating_sub(info_reds);
}

// Port of erts/emulator/beam/erl_bif_info.c:1555 (process_info_2), OTP-29.1.1.
pub(crate) fn process_info_call(
    process: &mut Process,
    target: Term,
    item: Option<Term>,
) -> Result<Term, VmError> {
    let mut def_items_storage = MaybeUninit::<[i32; PROCESS_INFO_INLINE]>::uninit();
    let mut def_extras_storage = MaybeUninit::<[Term; PROCESS_INFO_INLINE]>::uninit();
    let def_items = def_items_storage.as_mut_ptr().cast::<i32>();
    let def_extras = def_extras_storage.as_mut_ptr().cast::<Term>();
    let mut item_ix = std::ptr::null_mut();
    let mut item_extra = std::ptr::null_mut();
    let mut item_block = None;
    let mut extra_block = None;
    let mut len = 0;
    let mut flags = 0;
    let mut locks = 0;
    let mut reserve_size = 0;
    process_info_setup(
        item,
        def_items,
        def_extras,
        &mut item_ix,
        &mut item_extra,
        &mut len,
        &mut flags,
        &mut locks,
        &mut reserve_size,
        &mut item_block,
        &mut extra_block,
    )?;
    // Port of erts/emulator/beam/erl_bif_info.c:1355 (`c_p->common.id == pid`), OTP-29.1.1.
    // The BIF process is `c_p`, not `esdp->current_process`.
    if target.tagged_word() == process.heap.abi.self_pid {
        locks |= ERTS_PROC_LOCK_MAIN;
        let pid = process.self_pid().ok_or_else(badarg)?;
        match Process::pi_maybe_flush_signals(process)? {
            crate::process::FlushSignals::Done => {}
            crate::process::FlushSignals::Yield => {
                crate::bif_traps::vbump_all_reds(process);
                return Err(VmError::TrapExport(crate::ExportTrap::new(
                    crate::bif_table::trap_export(if item.is_none() {
                        crate::bif_table::BIF_ERLANG_PROCESS_INFO_1
                    } else {
                        crate::bif_table::BIF_ERLANG_PROCESS_INFO_2
                    }),
                    match item {
                        None => vec![target],
                        Some(item) => vec![target, item],
                    },
                )));
            }
            crate::process::FlushSignals::Exiting => {
                return Process::erts_bif_chk_exited(process)
                    .map(|()| Term::atom(arinsal_term::atoms::UNDEFINED));
            }
        }
        let result = process_info(
            InfoSource::Caller,
            process,
            pid,
            item_ix,
            item_extra,
            len,
            flags,
            locks,
            reserve_size,
            Term::atom(arinsal_term::atoms::RUNNING),
            true,
        )?;
        // process_info_bif reads c_p->state after factory close and reduction charging.
        Process::erts_bif_chk_exited(process)?;
        return Ok(result);
    }
    let readable = flags & ERTS_PI_FLAG_FORCE_SIG_SEND == 0;
    let pid = Pid::from_term(target).ok_or_else(badarg)?;
    // erts publishes no pending signal before the sig-free try-lock
    // (erl_bif_info.c:1381-1417); a held monitor goes out with the next signal to its target.
    if readable {
        let runtime = process.runtime.ok_or_else(badarg)?;
        let scheduler = runtime.scheduler()?;
        let read = scheduler.inspect_signal_free(pid, |target| {
            Some(process_info(
                InfoSource::Other(target),
                process,
                pid,
                item_ix,
                item_extra,
                len,
                flags,
                locks,
                reserve_size,
                Term::atom(arinsal_term::atoms::RUNNING),
                true,
            ))
        });
        match read {
            Ok(Some(result)) => {
                let term = result?;
                // Port of erl_bif_info.c:1439-1443: a result about another process is returned
                // through `ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN` when we have incoming signals.
                if process
                    .signal_probe()
                    .is_some_and(|probe| probe.has_incoming_signals())
                {
                    return Err(crate::natives::sys::handle_signals_from_return(
                        process, target, term,
                    ));
                }
                return Ok(term);
            }
            Ok(None) | Err(arinsal_sched::SignalFreeError::Busy) => {}
            Err(arinsal_sched::SignalFreeError::NoProcess) => {
                return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
            }
        }
    }
    let items = match item {
        Some(item) => Some(Message::copy_from(item)?),
        None => None,
    };
    // Port of erts/emulator/beam/erl_bif_info.c:1491-1500 (erts_proc_sig_send_process_info_request,
    // then ERTS_BIF_PREP_TRAP1(erts_await_result, ref)), OTP-29.1.1.
    let id = process.next_ref();
    let signal = arinsal_sched::Signal::ProcessInfo(Box::new(arinsal_sched::ProcessInfoRequest {
        id,
        items,
    }));
    arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        let probe = process
            .signal_probe()
            .copied()
            .expect("a running process has its signal probe");
        esdp.with_c_p(&probe, process, |process, ctx| {
            match ctx.signal(pid, signal) {
                Ok(()) => {
                    crate::signals::elevate_for_signal_request(process, ctx, pid, None)?;
                    let reference = crate::signals::reference(process, id);
                    Err(VmError::TrapExport(crate::ExportTrap::new(
                        crate::natives::sys::await_result_export(),
                        vec![reference],
                    )))
                }
                Err(error) if error.error() == arinsal_sched::Error::NoProcess => {
                    Ok(Term::atom(arinsal_term::atoms::UNDEFINED))
                }
                Err(error) if error.error() == arinsal_sched::Error::Capacity => {
                    Err(VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))
                }
                Err(error) => Err(VmError::Unsupported(format!(
                    "process_info request: {error}"
                ))),
            }
        })
    })
    .unwrap_or_else(|| Err(VmError::Unsupported("process_info scheduler data".into())))
}

pub(crate) fn collect_heap(
    process: &mut Process,
    major: bool,
    keep: &mut [Term],
) -> arinsal_term::GcStats {
    if !process.heap.gc_enabled() {
        process.gc_deferred = true;
        return arinsal_term::GcStats::default();
    }
    // A requested major sweep must not change the process's own `fullsweep_after`.
    let fullsweep_after = process.heap.fullsweep_after();
    if major {
        process.heap.set_fullsweep_after(0);
    }
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8257 (message queue GC scan), OTP-29.1.1.
    // erl_process.c execute_sys_tasks runs with the process switched out: `c_p->arity`.
    let live = crate::process::switched_out_live(process);
    let collected = process.collect_arg_reg(live, keep, 0);
    process.heap.set_fullsweep_after(fullsweep_after);
    let stats = collected;
    // Port of erts/emulator/beam/erl_gc.c:922-932 (`garbage_collect` updates
    // `esdp->gc_info`), OTP-29.1.1: a `garbage_collect` system task is a collection.
    crate::natives::sys::after_collection(process, stats.collections, stats.words_reclaimed);
    stats
}

fn gc_message(process: &mut Process, request_id: Term, ok: bool) -> Result<Term, VmError> {
    make_tuple(
        process,
        &[
            Term::atom(arinsal_term::atoms::GARBAGE_COLLECT),
            request_id,
            Term::atom(if ok {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            }),
        ],
    )
}

pub(crate) fn set_group_leader(process: &mut Process, leader: Pid) -> Result<(), VmError> {
    let term = leader.to_term().ok_or_else(badarg)?;
    set_flag(process, "group_leader", term);
    process.group_leader = Some(leader);
    process.cold_mut().group_leader = Some(leader);
    Ok(())
}

/// Build the `{garbage_collect, RequestId, true}` system-task reply after collection.
///
/// Port of erts/emulator/beam/erl_process.c (`notify_sys_task_executed`), OTP-29.1.1: the
/// reply is built in the reply message's own heap fragment after the collection, so the
/// target's young heap holds only the survivors and no request reference before it.
pub(crate) fn fulfill_collect(process: &mut Process, request_id: Message) -> Message {
    process.heap.begin_detached();
    let reply = request_id
        .decode_into(process)
        .and_then(|request_id| gc_message(process, request_id, true))
        .and_then(Message::copy_from)
        .expect("a queued garbage_collect task has a valid request id and heap allocation");
    process.heap.end_detached();
    reply
}

/// Answer a `process_info` request signal on the target.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5312 (handle_process_info), OTP-29.1.1.
fn handle_process_info(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    id: u64,
    items: Option<Message>,
) -> Result<(Term, i32), VmError> {
    let item = match items {
        Some(message) => Some(message.decode_into(process)?),
        None => None,
    };
    let mut def_items_storage = MaybeUninit::<[i32; PROCESS_INFO_INLINE]>::uninit();
    let mut def_extras_storage = MaybeUninit::<[Term; PROCESS_INFO_INLINE]>::uninit();
    let def_items = def_items_storage.as_mut_ptr().cast::<i32>();
    let def_extras = def_extras_storage.as_mut_ptr().cast::<Term>();
    let mut item_ix = std::ptr::null_mut();
    let mut item_extra = std::ptr::null_mut();
    let mut item_block = None;
    let mut extra_block = None;
    let mut len = 0;
    let mut flags = 0;
    let mut locks = 0;
    let mut item_reserve_size = 0;
    process_info_setup(
        item,
        def_items,
        def_extras,
        &mut item_ix,
        &mut item_extra,
        &mut len,
        &mut flags,
        &mut locks,
        &mut item_reserve_size,
        &mut item_block,
        &mut extra_block,
    )?;
    locks |= ERTS_PROC_LOCK_MAIN;
    // Port of erts/emulator/beam/erl_bif_info.c:1658-1686 (ERTS_PI_IX_STATUS) with
    // erl_process.c:9305 (erts_process_state2status), OTP-29.1.1. The handler is the
    // target itself, executing: RUNNING, RUNNING_SYS, DIRTY_RUNNING and
    // DIRTY_RUNNING_SYS are all `running`. A process queued on a dirty run queue but
    // not executing is `runnable` (ERTS_PSFLG_DIRTY_ACTIVE_SYS). A process scheduled
    // only to serve signals (ERTS_PSFLG_RUNNING_SYS) with no Erlang work
    // (ERTS_PSFLG_ACTIVE), no further signals and no system task is `waiting`: the
    // requester would have seen it waiting had it looked itself. erts clears
    // ERTS_PSFLG_SIG_Q when it takes the last signal of the middle queue
    // (erl_proc_sig_queue.c:7017); an empty middle queue is that state here.
    let state = ctx.proc_state().load(std::sync::atomic::Ordering::Acquire);
    let status = Term::atom(if ctx.dirty_running() {
        arinsal_term::atoms::RUNNING
    } else if ctx.dirty_queued() {
        arinsal_term::atoms::RUNNABLE
    } else if state & arinsal_sched::psflg::RUNNING_SYS != 0
        && state
            & (arinsal_sched::psflg::ACTIVE
                | arinsal_sched::psflg::NMSG_SIG_IN_Q
                | arinsal_sched::psflg::SYS_TASKS)
            == 0
        && process.sig_cont_empty()
    {
        arinsal_term::atoms::WAITING
    } else {
        arinsal_term::atoms::RUNNING
    });
    let pid = ctx.pid();
    // Port of erl_proc_sig_queue.c (handle_process_info): `reserve_size = 3 +
    // sizeof(oref_thing)/sizeof(Eterm) + pisig->reserve_size`, a message buffer under a
    // self-contained message factory, then the reference and `{Ref, Res}` from it.
    let oref_words = 3;
    let reserve_size = 3 + oref_words + item_reserve_size;
    let mut factory = HeapFactory::selfcontained_message_init(&mut process.heap, reserve_size);
    let reply = process_info_with_factory(
        &mut factory,
        InfoSource::CallerForOther,
        process,
        pid,
        item_ix,
        item_extra,
        len,
        flags,
        locks,
        reserve_size,
        status,
        false,
    )
    .map(|(info, info_reds)| {
        let reply = info_produce(&mut factory, process, 0, oref_words + 3, |block| {
            let reference = block.local_ref(arinsal_sched::unique::ordinary_ref_words(id));
            block.tuple2(reference, info)
        });
        (reply, info_reds.saturating_mul(4).saturating_add(8))
    });
    factory.close(&mut process.heap);
    reply
}

/// Answer a request signal on the target process.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c:6794 (handle_process_info)
/// and the group-leader / RPC handlers beside it, OTP-29.1.1.
pub(crate) fn fulfill_request(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    id: u64,
    op: crate::signals::RemoteOp,
) -> Result<(Term, i32), VmError> {
    if let crate::signals::RemoteOp::Info { items } = op {
        return handle_process_info(process, ctx, id, items);
    }
    let reference = crate::signals::reference(process, id);
    match op {
        crate::signals::RemoteOp::Info { .. } => unreachable!("answered above"),
        crate::signals::RemoteOp::GroupLeader { leader } => {
            set_group_leader(process, leader)?;
            Ok((
                make_tuple(process, &[reference, Term::atom(arinsal_term::atoms::TRUE)])?,
                1,
            ))
        }
        crate::signals::RemoteOp::Collect { .. }
        | crate::signals::RemoteOp::CopyLiteralArea { .. } => Err(VmError::Unsupported(
            "garbage_collect and copy-literal-area tasks are answered by reply_request".into(),
        )),
        crate::signals::RemoteOp::SystemTaskTest { request_id } => {
            let request_id = request_id.decode_into(process)?;
            Ok((
                make_tuple(
                    process,
                    &[
                        crate::atom_cache::put("system_task_test"),
                        request_id,
                        Term::atom(arinsal_term::atoms::TRUE),
                    ],
                )?,
                0,
            ))
        }
        crate::signals::RemoteOp::PrioSig { .. } => Err(VmError::Unsupported(
            "priority signal task has no reply".into(),
        )),
        crate::signals::RemoteOp::FreeEtsFixation { .. } => {
            unreachable!("ETS fixation system tasks do not request replies")
        }
        crate::signals::RemoteOp::CheckProcessCode {
            module,
            async_request,
            kill,
        } => {
            // Port of erts/emulator/beam/beam_bif_load.c:593-613 and erl_process.c:10866
            // (`erts_check_process_code` of `st->arg[0]`), OTP-29.1.1: the module atom is
            // looked up on the active code index when the task runs, not when it is queued.
            let (references, reds) = crate::natives::code::check_process_code(process, &module);
            if kill && references {
                let reason = Message::copy_from(Term::atom(arinsal_term::atoms::KILL))?;
                ctx.signal(ctx.pid(), Signal::Exit(Box::new(reason)))
                    .map_err(|error| VmError::Unsupported(format!("CPC kill signal: {error}")))?;
            }
            let result = Term::atom(if references {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            });
            if let Some(request) = async_request {
                let request = request.decode_into(process)?;
                Ok((
                    make_tuple(
                        process,
                        &[
                            Term::atom(arinsal_term::atoms::CHECK_PROCESS_CODE),
                            request,
                            result,
                        ],
                    )?,
                    reds,
                ))
            } else {
                Ok((make_tuple(process, &[reference, result])?, reds))
            }
        }
    }
}

pub(crate) fn failure_reply(
    process: &mut Process,
    id: u64,
    op: crate::signals::RemoteOp,
) -> Result<Term, VmError> {
    let reference = crate::signals::reference(process, id);
    match op {
        crate::signals::RemoteOp::Info { .. } => make_tuple(
            process,
            &[reference, Term::atom(arinsal_term::atoms::UNDEFINED)],
        ),
        crate::signals::RemoteOp::GroupLeader { .. } => make_tuple(
            process,
            &[reference, Term::atom(arinsal_term::atoms::BADARG)],
        ),
        crate::signals::RemoteOp::PrioSig { .. } => Err(VmError::Unsupported(
            "priority signal task has no reply".into(),
        )),
        crate::signals::RemoteOp::FreeEtsFixation { .. } => {
            unreachable!("ETS fixation system tasks have no failure reply")
        }
        crate::signals::RemoteOp::Collect { request_id, .. } => {
            let request_id = request_id.decode_into(process)?;
            gc_message(process, request_id, false)
        }
        crate::signals::RemoteOp::CopyLiteralArea { .. } => Err(VmError::Unsupported(
            "copy-literal-area failure is answered by fail_sys_task".into(),
        )),
        crate::signals::RemoteOp::SystemTaskTest { request_id } => {
            let request_id = request_id.decode_into(process)?;
            make_tuple(
                process,
                &[
                    crate::atom_cache::put("system_task_test"),
                    request_id,
                    Term::atom(arinsal_term::atoms::FALSE),
                ],
            )
        }
        crate::signals::RemoteOp::CheckProcessCode { async_request, .. } => {
            let result = Term::atom(arinsal_term::atoms::FALSE);
            if let Some(request) = async_request {
                let request = request.decode_into(process)?;
                make_tuple(
                    process,
                    &[
                        Term::atom(arinsal_term::atoms::CHECK_PROCESS_CODE),
                        request,
                        result,
                    ],
                )
            } else {
                make_tuple(process, &[reference, result])
            }
        }
    }
}

/// `erts_internal:process_flag/3`.
// Port of erts/emulator/beam/bif.c:2262 (erts_internal_process_flag_3), OTP-29.1.1.
pub(crate) fn process_flag_3(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    target: Term,
    flag: Term,
    value: Term,
) -> Result<Term, VmError> {
    if Pid::from_term(target) == Some(ctx.pid()) {
        return Ok(process_flag_aux(process, flag, value));
    }
    let Some(pid) = Pid::from_term(target) else {
        return Ok(Term::atom(arinsal_term::atoms::BADTYPE));
    };
    let args = ProcessFlag3Args {
        flag: Message::copy_from(flag)?,
        value: Message::copy_from(value)?,
    };
    match crate::process::erts_proc_sig_send_rpc_request(
        process,
        ctx,
        pid,
        true,
        exec_process_flag_3,
        Some(crate::process::RpcArg::ProcessFlag3(args)),
    )? {
        Some(res) => Ok(res),
        None => Ok(Term::atom(arinsal_term::atoms::BADTYPE)),
    }
}

/// `ErtsProcessFlag3Args`.
pub(crate) struct ProcessFlag3Args {
    flag: Message,
    value: Message,
}

// Port of erts/emulator/beam/bif.c:1897 (process_flag_aux), OTP-29.1.1.
fn process_flag_aux(process: &mut Process, flag: Term, value: Term) -> Term {
    // Port of erts/emulator/beam/bif.c:1908 (`flag == am_save_calls`), OTP-29.1.1.
    if flag == Term::atom(arinsal_term::atoms::SAVE_CALLS) {
        save_calls_flag(process, value).unwrap_or_else(|_| Term::atom(arinsal_term::atoms::BADARG))
    } else {
        Term::atom(arinsal_term::atoms::BADARG)
    }
}

/// `erts_internal:group_leader/3`.
// Port of erts/emulator/beam/bif.c:4898 (erts_internal_group_leader_3), OTP-29.1.1.
pub(crate) fn group_leader_3(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    leader: Term,
    target: Term,
    reference: Term,
) -> Result<Term, VmError> {
    let (Some(leader), Some(pid)) = (Pid::from_term(leader), Pid::from_term(target)) else {
        return Err(badarg());
    };
    // Port of erts/emulator/beam/bif.c:4898 (erts_internal_group_leader_3) and
    // erl_proc_sig_queue.c (erts_proc_sig_send_group_leader), OTP-29.1.1.
    let id = crate::signals::ref_id(reference).ok_or_else(badarg)?;
    let signal = arinsal_sched::Signal::GroupLeader(Box::new(arinsal_sched::GroupLeaderRequest {
        id,
        leader,
    }));
    match ctx.signal(pid, signal) {
        Ok(()) => {
            crate::signals::elevate_for_signal_request(process, ctx, pid, None)?;
            Ok(Term::atom(arinsal_term::atoms::OK))
        }
        // `!res`: destroy_sig_group_leader. A target that is gone (no longer in the process
        // table) gets no signal and the caller no reply; an exiting target answers `badarg`
        // from its exit handling (erts_proc_exit_handle_signal, ERTS_SIG_Q_OP_GROUP_LEADER).
        Err(error) if error.error() == arinsal_sched::Error::NoProcess => {
            Ok(Term::atom(arinsal_term::atoms::OK))
        }
        Err(error) => Err(VmError::Unsupported(format!(
            "group_leader request: {error}"
        ))),
    }
}

// Port of erts/emulator/beam/erl_bif_info.c:4133 (erts_internal_process_display_2),
// OTP-29.1.1.
pub(crate) fn process_display_call(
    module: &str,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    target: Term,
    display: Term,
) -> Result<Term, VmError> {
    let internal = module == "erts_internal";
    if display != Term::atom(arinsal_term::atoms::BACKTRACE) {
        return if internal {
            Ok(Term::atom(arinsal_term::atoms::BADOPT))
        } else {
            Err(badarg())
        };
    }
    let Some(pid) = Pid::from_term(target) else {
        return if internal {
            Ok(Term::atom(arinsal_term::atoms::BADARG))
        } else {
            Err(badarg())
        };
    };
    if pid == ctx.pid() {
        return Ok(process_display(process, ctx, None, None, None));
    }
    match crate::process::erts_proc_sig_send_rpc_request(
        process,
        ctx,
        pid,
        true,
        process_display,
        None,
    )? {
        Some(res) => Ok(res),
        None if internal => Ok(Term::atom(arinsal_term::atoms::BADARG)),
        None => Err(badarg()),
    }
}

/// Whether `c_p` is exiting (`ERTS_PROC_IS_EXITING`).
fn proc_is_exiting(ctx: &mut RunCtx<'_, crate::Process>) -> bool {
    ctx.proc_state().load(std::sync::atomic::Ordering::Acquire) & arinsal_sched::psflg::EXITING != 0
}

// Port of erts/emulator/beam/erl_bif_info.c:4116 (process_display), OTP-29.1.1.
fn process_display(
    c_p: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    _arg: Option<crate::process::RpcArg>,
    redsp: Option<&mut i32>,
    _bpp: Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Term {
    let _ = c_p;
    if let Some(redsp) = redsp {
        *redsp = 1;
    }
    if proc_is_exiting(ctx) {
        return Term::atom(arinsal_term::atoms::BADARG);
    }
    // erts_stack_dump(ERTS_PRINT_STDERR, NULL, c_p)
    eprintln!("process {:?}: backtrace", ctx.pid());
    Term::atom(arinsal_term::atoms::TRUE)
}

// Port of erts/emulator/beam/bif.c:2245 (exec_process_flag_3), OTP-29.1.1: `arg` is
// `ErtsProcessFlag3Args`.
fn exec_process_flag_3(
    c_p: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    arg: Option<crate::process::RpcArg>,
    _redsp: Option<&mut i32>,
    _bpp: Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Term {
    let Some(crate::process::RpcArg::ProcessFlag3(args)) = arg else {
        unreachable!("process_flag/3 rpc carries ErtsProcessFlag3Args");
    };
    if proc_is_exiting(ctx) {
        return Term::atom(arinsal_term::atoms::BADARG);
    }
    let flag = args
        .flag
        .decode_into(c_p)
        .expect("a process_flag RPC argument has a valid term layout");
    let value = args
        .value
        .decode_into(c_p)
        .expect("a process_flag RPC argument has a valid term layout");
    process_flag_aux(c_p, flag, value)
}

/// Replaces the saved-call buffer and returns the previous size.
// Port of erts/emulator/beam/bif.c:1907-1950 (process_flag save_calls), OTP-29.1.1.
pub(crate) fn save_calls_flag(process: &mut Process, value: Term) -> Result<Term, VmError> {
    // `process_flag_aux` sets this before validating `save_calls`; process_flag/2 then raises
    // BADARG with the value as error_info.
    process.heap.abi.exc.fvalue = crate::native_hooks::raw(Term::atom(arinsal_term::atoms::NONE));
    let n = value
        .as_small()
        .filter(|n| (0..=10_000).contains(n))
        .ok_or(VmError::Freason(
            arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO,
        ))?;
    let old = crate::trace::set_save_calls(process, n as usize);
    set_flag(
        process,
        "save_calls",
        Term::small(n).expect("bounded save_calls size"),
    );
    Ok(Term::small(old as i64).expect("bounded old save_calls size"))
}

// Port of erts/emulator/beam/erl_process.c:9013
// (`erts_internal_suspend_process_2`), OTP-29.1.1.
pub(crate) fn suspend_process(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    target: Term,
    options: Term,
) -> Result<Term, VmError> {
    let (result, requested) = suspend_core(process, ctx.pid(), target, options)?;
    if let Some(target_pid) = requested {
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:3192-3233
        // (`erts_proc_sig_send_sync_suspend`), OTP-29.1.1: prioritize the target after queuing
        // the synchronous or tagged suspend reply request.
        crate::signals::elevate_for_signal_request(process, ctx, target_pid, None)?;
    }
    Ok(result)
}

/// The body of `erts_internal_suspend_process_2` for the running process `me`. The pid is set
/// when a reply request was queued, which asks for the target's signal handling priority to be
/// raised.
fn suspend_core(
    process: &mut Process,
    me: Pid,
    target: Term,
    options: Term,
) -> Result<(Term, Option<Pid>), VmError> {
    use arinsal_term::atoms;
    if Pid::from_term(target) == Some(me) {
        return Ok((Term::atom(atoms::BADARG), None));
    }
    let Some(target_pid) = Pid::from_term(target) else {
        return Ok((Term::atom(atoms::BADARG), None));
    };
    let parsed = match parse_suspend_options(options) {
        None => return Ok((Term::atom(atoms::BADOPT), None)),
        Some(parsed) => parsed,
    };
    let outcome = match crate::suspend::suspend_remote(
        process,
        me,
        target_pid,
        parsed.unless_suspending,
        parsed.asynchronous,
    ) {
        Err(()) => return Ok((Term::atom(atoms::SYSTEM_LIMIT), None)),
        Ok(outcome) => outcome,
    };
    // Port of erts/emulator/beam/erl_process.c:9061-9163, OTP-29.1.1: a synchronous suspend on a
    // monitor that is not active yet, and every tagged asynchronous suspend, is answered by a
    // reply message once the target handled the request queued behind the suspend.
    let result = Term::atom(if outcome.changed {
        atoms::TRUE
    } else {
        atoms::FALSE
    });
    let reference = if outcome.sync {
        let id = arinsal_sched::unique::next_ref_id();
        Some(crate::signals::reference(process, id))
    } else {
        None
    };
    let mut requested = None;
    if let Some(tag) = reference.or(parsed.tag) {
        let default = if reference.is_some() {
            result
        } else {
            Term::atom(atoms::SUSPENDED)
        };
        crate::suspend::send_sync_suspend(
            process,
            me,
            target_pid,
            tag,
            default,
            reference.is_none(),
        )?;
        requested = Some(target_pid);
    }
    if outcome.noproc && !parsed.asynchronous {
        return Ok((Term::atom(atoms::BADARG), requested));
    }
    Ok((reference.unwrap_or(result), requested))
}

struct SuspendOptions {
    unless_suspending: bool,
    asynchronous: bool,
    tag: Option<Term>,
}

fn parse_suspend_options(options: Term) -> Option<SuspendOptions> {
    let mut unless_suspending = false;
    let mut asynchronous = false;
    let mut tag = None;
    let mut current = options;
    while current.classify() == TermKind::List {
        // SAFETY: The option list stays rooted for this BIF call.
        let (head, tail) = unsafe { current.cons_ref() }?;
        current = tail;
        if head == Term::atom(arinsal_term::atoms::UNLESS_SUSPENDING) {
            unless_suspending = true;
        } else if head == Term::atom(arinsal_term::atoms::ASYNCHRONOUS) {
            asynchronous = true;
        } else if let Some((key, value)) = tuple2(head)
            && key == Term::atom(arinsal_term::atoms::ASYNCHRONOUS)
        {
            asynchronous = true;
            tag = Some(value);
        } else {
            return None;
        }
    }
    if current != Term::NIL {
        return None;
    }
    Some(SuspendOptions {
        unless_suspending,
        asynchronous,
        tag,
    })
}

pub(crate) fn trace_session_id(process: &Process, session: Term) -> Option<u64> {
    let owned = arinsal_term::to_owned(session).ok()?;
    match &owned {
        arinsal_etf::OwnedTerm::MagicRef(handle) => crate::trace::session_from_magic_ref(handle),
        arinsal_etf::OwnedTerm::Ref { ids, .. } if ids.len() >= 2 => {
            Some(ids[0] as u64 | (u64::from(ids[1]) << 32))
        }
        arinsal_etf::OwnedTerm::Tuple(fields) => match fields.as_slice() {
            [arinsal_etf::OwnedTerm::MagicRef(handle), _] => {
                crate::trace::session_from_magic_ref(handle)
            }
            [arinsal_etf::OwnedTerm::Ref { ids, .. }, _] if ids.len() >= 2 => {
                Some(ids[0] as u64 | (u64::from(ids[1]) << 32))
            }
            [
                arinsal_etf::OwnedTerm::Atom(name),
                arinsal_etf::OwnedTerm::Int(weak_id),
            ] => crate::trace::session_id(process, name, *weak_id),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn trace_session_object(
    process: &Process,
    session: Term,
) -> Option<crate::trace::raw::SessionRef> {
    crate::trace::session_object_from_term(process, session)
}

/// Whether `limit` is the default `max_heap_size` (the process keeps no field for it).
pub(crate) fn is_default_max_heap(limit: crate::process::MaxHeap) -> bool {
    limit.size == 0 && limit.kill && limit.log && !limit.include_shared_binaries
}

pub(crate) fn tuple2(term: Term) -> Option<(Term, Term)> {
    if term.classify() != TermKind::Tuple {
        return None;
    }
    // SAFETY: The tuple stays rooted for this BIF call.
    let tuple = unsafe { term.tuple_ref() }?;
    if tuple.len() != 2 {
        return None;
    }
    Some((tuple.get(0)?, tuple.get(1)?))
}

// Port of erts/emulator/beam/erl_gc.c:3824 (`erts_max_heap_size`) and
// erl_gc.c:3807 (`erts_max_heap_size_map`), OTP-29.1.1.
pub(crate) fn max_heap_flag(process: &mut Process, value: Term) -> Result<Term, VmError> {
    let limit = parse_max_heap(value).map_err(|()| badarg())?;
    // The floor is the process's own min_heap_size (erts p->min_heap_size).
    let floor = process.heap.min_heap_size_words() as u64;
    if limit.size != 0 && limit.size < floor {
        return Err(badarg());
    }
    let previous = stored_max_heap(process);
    process.cold_mut().max_heap = limit;
    max_heap_map(process, previous)
}

fn stored_max_heap(process: &Process) -> crate::process::MaxHeap {
    process
        .cold
        .as_ref()
        .map(|cold| cold.max_heap)
        .unwrap_or_default()
}

fn max_heap_map(process: &mut Process, limit: crate::process::MaxHeap) -> Result<Term, VmError> {
    let (keys, values) = max_heap_map_terms(limit)?;
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    max_heap_map_into(&mut heap, &keys, &values)
        .map_err(|error| VmError::Unsupported(format!("max heap map allocation: {error:?}")))
}

fn max_heap_map_factory(
    factory: &mut HeapFactory,
    process: &mut Process,
    limit: crate::process::MaxHeap,
) -> Result<Term, VmError> {
    let (keys, values) = max_heap_map_terms(limit)?;
    info_produce(factory, process, 0, MAX_HEAP_SIZE_MAP_WORDS, |block| {
        block.flatmap_from_arrays(&keys, &values)
    })
    .map_err(process_info_term_error)
}

fn max_heap_map_into<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    keys: &[Term; 4],
    values: &[Term; 4],
) -> Result<Term, TermError> {
    TermBuilder::new(heap).flatmap_from_arrays(keys, values)
}

fn max_heap_map_terms(limit: crate::process::MaxHeap) -> Result<([Term; 4], [Term; 4]), VmError> {
    let size = Term::small(i64::try_from(limit.size).map_err(|_| badarg())?).ok_or_else(badarg)?;
    // Port of erts/emulator/beam/erl_gc.c:3807 (`erts_max_heap_size_map`), OTP-29.1.1.
    // Its fixed C arrays are already in flatmap atom order; the key tuple and map share one
    // factory reservation in `erts_map_from_ks_and_vs`.
    let keys = [
        Term::atom(arinsal_term::atoms::ERROR_LOGGER),
        Term::atom(arinsal_term::atoms::INCLUDE_SHARED_BINARIES),
        Term::atom(arinsal_term::atoms::KILL),
        Term::atom(arinsal_term::atoms::SIZE),
    ];
    let values = [
        Term::atom(if limit.log {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        }),
        Term::atom(if limit.include_shared_binaries {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        }),
        Term::atom(if limit.kill {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        }),
        size,
    ];
    Ok((keys, values))
}

pub(crate) fn parse_max_heap(value: Term) -> Result<crate::process::MaxHeap, ()> {
    parse_max_heap_from(value, crate::process::MaxHeap::default())
}

/// Parse a `max_heap_size` value; keys absent from a map keep `base`'s settings.
pub(crate) fn parse_max_heap_from(
    value: Term,
    base: crate::process::MaxHeap,
) -> Result<crate::process::MaxHeap, ()> {
    let mut limit = base;
    if let Some(size) = value.as_small() {
        if size < 0 {
            return Err(());
        }
        limit.size = size as u64;
        return Ok(limit);
    }
    if value.classify() != TermKind::Map {
        return Err(());
    }
    // SAFETY: The flag map stays rooted in the caller's registers.
    let map = unsafe { value.flatmap_ref() }.ok_or(())?;
    let size = map.get(Term::atom(arinsal_term::atoms::SIZE)).ok_or(())?;
    let size = size.as_small().filter(|size| *size >= 0).ok_or(())?;
    limit.size = size as u64;
    let boolean = |key: &str| -> Result<Option<bool>, ()> {
        match map.get(crate::atom_cache::put(key)) {
            None => Ok(None),
            Some(term) if term == Term::atom(arinsal_term::atoms::TRUE) => Ok(Some(true)),
            Some(term) if term == Term::atom(arinsal_term::atoms::FALSE) => Ok(Some(false)),
            Some(_) => Err(()),
        }
    };
    if let Some(kill) = boolean("kill")? {
        limit.kill = kill;
    }
    if let Some(log) = boolean("error_logger")? {
        limit.log = log;
    }
    if let Some(include) = boolean("include_shared_binaries")? {
        limit.include_shared_binaries = include;
    }
    Ok(limit)
}

fn suspending_term(
    factory: &mut HeapFactory,
    process: &mut Process,
    reserve: &mut usize,
) -> Result<Term, VmError> {
    let rows = process
        .runtime
        .as_ref()
        .map(|_| crate::suspend::suspending_of(process))
        .unwrap_or_default();
    let extra = rows.len().checked_mul(6).ok_or_else(badarg)?;
    *reserve = reserve.checked_add(extra).ok_or_else(badarg)?;
    let mut result = Term::NIL;
    for (target, active, outstanding) in rows {
        let target = target.to_term().unwrap_or(Term::NIL);
        let active = Term::small(i64::from(active)).ok_or_else(badarg)?;
        let outstanding = Term::small(i64::from(outstanding)).ok_or_else(badarg)?;
        info_unreserve(reserve, 6);
        result = info_produce(factory, process, *reserve, 6, |block| {
            let tuple = block.tuple3(target, active, outstanding);
            block.cons(tuple, result)
        });
    }
    Ok(result)
}

fn trace_mask(process: &Process, pid: Pid) -> u64 {
    crate::trace::flags(process, pid)
}

// Port of erts/emulator/beam/erl_process.h:1740 (F_TRACE_FLAG), OTP-29.1.1.
// Timestamp type occupies the low 3 bits (`ERTS_TRACE_TS_TYPE_BITS`).
pub(crate) fn trace_flag_bit(name: &str) -> Option<u64> {
    let bit = |n: u32| 1u64 << (3 + n);
    Some(match name {
        "send" => crate::trace::SEND,
        "receive" => crate::trace::RECEIVE,
        "set_on_spawn" => crate::trace::SET_ON_SPAWN,
        "set_on_first_spawn" => crate::trace::SET_ON_FIRST_SPAWN,
        "set_on_link" => crate::trace::SET_ON_LINK,
        "set_on_first_link" => bit(6),
        "call" => crate::trace::CALL,
        "procs" => crate::trace::PROCS,
        "running" => crate::trace::RUNNING,
        "garbage_collection" => crate::trace::GC,
        "arity" => crate::trace::ARITY,
        "return_to" => crate::trace::RETURN_TO,
        "silent" => crate::trace::SILENT,
        "scheduler_id" => crate::trace::SCHEDULER_ID,
        "running_ports" => crate::trace::RUNNING_PORTS,
        "running_procs" => crate::trace::RUNNING_PROCS,
        "ports" => crate::trace::PORTS,
        "exiting" => bit(21),
        "timestamp" => crate::trace::TIMESTAMP,
        "strict_monotonic_timestamp" => crate::trace::STRICT_MONOTONIC_TIMESTAMP,
        "monotonic_timestamp" => crate::trace::MONOTONIC_TIMESTAMP,
        "all" => {
            crate::trace::SEND
                | crate::trace::RECEIVE
                | crate::trace::SET_ON_SPAWN
                | crate::trace::SET_ON_FIRST_SPAWN
                | crate::trace::SET_ON_LINK
                | bit(6)
                | crate::trace::CALL
                | crate::trace::PROCS
                | crate::trace::RUNNING
                | crate::trace::GC
                | crate::trace::RETURN_TO
                | crate::trace::ARITY
                | crate::trace::SILENT
                | bit(18)
                | crate::trace::SCHEDULER_ID
                | bit(21)
                | crate::trace::RUNNING_PORTS
                | crate::trace::PORTS
                | crate::trace::TIMESTAMP
                | crate::trace::MONOTONIC_TIMESTAMP
                | crate::trace::STRICT_MONOTONIC_TIMESTAMP
        }
        _ => return None,
    })
}

// Port of erts/emulator/beam/erl_bif_trace.c:890 (erts_internal_trace_3), OTP-29.1.1.
pub(crate) fn trace(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    spec: Term,
    how: Term,
    flags: Term,
) -> Result<Term, VmError> {
    // A tracer module may have been loaded by another scheduler just now.
    let on = if how == Term::atom(arinsal_term::atoms::TRUE) {
        true
    } else if how == Term::atom(arinsal_term::atoms::FALSE) {
        false
    } else {
        return Err(badarg());
    };
    let mut mask = 0u64;
    let mut tracer = if session == 0 {
        crate::trace::Tracer::Pid(ctx.pid())
    } else {
        match crate::trace::session_tracer(process, session).ok_or_else(badarg)? {
            crate::trace::Tracer::Default => crate::trace::Tracer::Pid(ctx.pid()),
            tracer => tracer,
        }
    };
    for flag in list(flags).ok_or_else(badarg)? {
        if let Some(name) = atom_name(flag) {
            mask |= trace_flag_bit(&name).ok_or_else(badarg)?;
            continue;
        }
        // SAFETY: A `{tracer, _}` option stays rooted in the caller heap.
        let tuple = unsafe { flag.tuple_ref() }.ok_or_else(badarg)?;
        let name = tuple.get(0).and_then(atom_name).ok_or_else(badarg)?;
        if name != "tracer" || !matches!(tuple.len(), 2 | 3) {
            return Err(badarg());
        }
        // Port of erts/emulator/beam/erl_bif_trace.c:1010-1030 (parse_trace_flags): a session's
        // tracer is fixed at creation, so `{tracer, _}` is only valid for the legacy session.
        if session != 0
            && !matches!(
                crate::trace::session_tracer(process, session),
                Some(crate::trace::Tracer::Default)
            )
        {
            return Err(badarg());
        }
        if tuple.len() == 3 {
            tracer = module_tracer(
                tuple.get(1).ok_or_else(badarg)?,
                tuple.get(2).ok_or_else(badarg)?,
            )?;
            continue;
        }
        let target = tuple.get(1).ok_or_else(badarg)?;
        if let Some((module, state)) = tuple2(target) {
            tracer = module_tracer(module, state)?;
            continue;
        }
        if let Some(pid) = Pid::from_term(target) {
            if !live(process, pid)? {
                return Err(badarg());
            }
            tracer = crate::trace::Tracer::Pid(pid);
        } else if target.as_port().is_some() {
            let id = target.as_port().unwrap();
            if !process
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.ports.contains(id))
            {
                return Err(badarg());
            }
            tracer = crate::trace::Tracer::Port(id);
        } else {
            return Err(badarg());
        }
    }
    let process_mask = mask & !(crate::trace::PORTS | crate::trace::RUNNING_PORTS);
    const PORT_FLAGS: u64 = crate::trace::SEND
        | crate::trace::RECEIVE
        | crate::trace::TIMESTAMP
        | crate::trace::STRICT_MONOTONIC_TIMESTAMP
        | crate::trace::MONOTONIC_TIMESTAMP
        | crate::trace::SILENT
        | crate::trace::RUNNING_PORTS
        | crate::trace::PORTS
        | crate::trace::SCHEDULER_ID;
    let port_mask = mask & PORT_FLAGS;
    // Port of erts/emulator/beam/erl_bif_trace.c:853-863 and 1103-1108 (start_trace), OTP-29.1.1:
    // a tracee keeps a live tracer; such tracees are skipped and not counted.
    let apply = |process: &mut Process, ctx: &mut RunCtx<'_, crate::Process>, pid: Pid| {
        crate::trace::start_trace(process, ctx, session, pid, on, process_mask, &tracer)
    };
    let matches = if let Some(pid) = Pid::from_term(spec) {
        if !live(process, pid)? {
            return Err(badarg());
        }
        if !apply(process, ctx, pid) {
            // Port of erts/emulator/beam/erl_bif_trace.c:1172-1176 (already_traced), OTP-29.1.1.
            if let Some(runtime) = process.runtime {
                let group_leader = process
                    .group_leader_pid(ctx.pid())
                    .to_term()
                    .unwrap_or(Term::NIL);
                crate::utils::send_error_to_logger_str(
                    runtime,
                    ctx.pid(),
                    group_leader,
                    "** can only have one tracer per process\n",
                );
            }
            return Err(badarg());
        }
        1
    } else if spec.as_port().is_some() {
        let id = spec.as_port().unwrap();
        let known = process
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.ports.contains(id));
        if !known {
            return Err(badarg());
        }
        if on && crate::trace::traced_port_by_other(process, session, id, &tracer) {
            return Err(badarg());
        }
        crate::trace::configure_port(process, session, id, on, port_mask, tracer.clone());
        1
    } else {
        match atom_name(spec).as_deref() {
            Some(spec_name @ ("all" | "processes" | "existing" | "existing_processes")) => {
                // Port of erts/emulator/beam/erl_bif_trace.c:1085-1143 (erts_internal_trace_3),
                // OTP-29.1.1. `all` and `processes` also cover processes created later.
                let pids = live_pids(process)?;
                let mut count = 0;
                for pid in pids {
                    count += usize::from(apply(process, ctx, pid));
                }
                if matches!(spec_name, "all" | "processes") {
                    crate::trace::configure_new_processes(
                        process,
                        session,
                        on,
                        process_mask,
                        tracer.clone(),
                    );
                }
                if matches!(spec_name, "all" | "existing") {
                    let mut ports: Vec<u64> = Vec::new();
                    ports.extend(
                        process
                            .runtime
                            .as_ref()
                            .map(|runtime| runtime.ports.ids())
                            .unwrap_or_default(),
                    );
                    for port in &ports {
                        crate::trace::configure_port(
                            process,
                            session,
                            *port,
                            on,
                            port_mask,
                            tracer.clone(),
                        );
                    }
                    count += ports.len();
                }
                if spec_name == "all" {
                    crate::trace::configure_new_ports(
                        process,
                        session,
                        on,
                        port_mask,
                        tracer.clone(),
                    );
                }
                count
            }
            Some("new" | "new_processes") => {
                crate::trace::configure_new_processes(
                    process,
                    session,
                    on,
                    process_mask,
                    tracer.clone(),
                );
                if atom_name(spec).as_deref() == Some("new") {
                    crate::trace::configure_new_ports(
                        process,
                        session,
                        on,
                        port_mask,
                        tracer.clone(),
                    );
                }
                0
            }
            Some("ports" | "existing_ports") => {
                let mut ports: Vec<u64> = Vec::new();
                ports.extend(
                    process
                        .runtime
                        .as_ref()
                        .map(|runtime| runtime.ports.ids())
                        .unwrap_or_default(),
                );
                for port in &ports {
                    crate::trace::configure_port(
                        process,
                        session,
                        *port,
                        on,
                        port_mask,
                        tracer.clone(),
                    );
                }
                if atom_name(spec).as_deref() == Some("ports") {
                    crate::trace::configure_new_ports(
                        process,
                        session,
                        on,
                        port_mask,
                        tracer.clone(),
                    );
                }
                ports.len()
            }
            Some("new_ports") => {
                crate::trace::configure_new_ports(process, session, on, port_mask, tracer.clone());
                0
            }
            _ => return Err(badarg()),
        }
    };
    // Port of erts/emulator/beam/erl_bif_trace.c:890-1168 (erts_internal_trace_3), OTP-29.1.1.
    Term::small(matches as i64).ok_or_else(badarg)
}

// Port of erts/emulator/beam/erl_bif_trace.c:1232-1276 (trace_session_create), OTP-29.1.1.
pub(crate) fn trace_session_create(
    process: &mut Process,
    name: Term,
    tracer_term: Term,
    options: Term,
) -> Result<Term, VmError> {
    if name.as_atom().is_none() || options != Term::NIL {
        return Err(badarg());
    }
    let tracer = if tracer_term == Term::atom(arinsal_term::atoms::UNDEFINED) {
        crate::trace::Tracer::Default
    } else if let Some(pid) = Pid::from_term(tracer_term) {
        if !live(process, pid)? {
            return Err(badarg());
        }
        crate::trace::Tracer::Pid(pid)
    } else if let Some(id) = tracer_term.as_port() {
        if !process
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.ports.contains(id))
        {
            return Err(badarg());
        }
        crate::trace::Tracer::Port(id)
    } else if let Some((module, state)) = tuple2(tracer_term) {
        module_tracer(module, state)?
    } else {
        return Err(badarg());
    };
    let name = atom_name(name).ok_or_else(badarg)?;
    let (session, weak_id) = crate::trace::create_session(process, name.clone(), tracer);
    let handle = crate::trace::session_handle(process, session);
    let reference =
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap)).magic_ref(handle);
    let name = Term::atom(global_atoms().intern(&name).map_err(|_| badarg())?);
    let weak_id = Term::small(weak_id).ok_or_else(badarg)?;
    let weak_ref = make_tuple(process, &[name, weak_id])?;
    make_tuple(process, &[reference, weak_ref])
}

// Port of erts/emulator/beam/erl_trace.c:3017-3060 (load_tracer_nif), OTP-29.1.1.
fn module_tracer(module: Term, state: Term) -> Result<crate::trace::Tracer, VmError> {
    let module = atom_name(module).ok_or_else(badarg)?;
    if !crate::natives::nif::has_tracer_nifs(&module) {
        return Err(badarg());
    }
    let state = arinsal_term::to_owned(state).map_err(|_| badarg())?;
    Ok(crate::trace::Tracer::Module { module, state })
}

fn trace_flag_names() -> &'static [(&'static str, u64)] {
    &[
        ("running_procs", crate::trace::RUNNING_PROCS),
        ("running_ports", crate::trace::RUNNING_PORTS),
        ("ports", crate::trace::PORTS),
        ("scheduler_id", crate::trace::SCHEDULER_ID),
        ("silent", crate::trace::SILENT),
        ("return_to", crate::trace::RETURN_TO),
        ("arity", crate::trace::ARITY),
        ("garbage_collection", crate::trace::GARBAGE_COLLECTION),
        ("exiting", crate::trace::EXITING),
        ("running", crate::trace::RUNNING),
        ("set_on_first_link", crate::trace::FIRST_LINK),
        ("set_on_link", crate::trace::SET_ON_LINK),
        ("set_on_first_spawn", crate::trace::SET_ON_FIRST_SPAWN),
        ("procs", crate::trace::PROCS),
        ("call", crate::trace::CALL),
        ("set_on_spawn", crate::trace::SET_ON_SPAWN),
        ("receive", crate::trace::RECEIVE),
        ("send", crate::trace::SEND),
        ("monotonic_timestamp", crate::trace::MONOTONIC_TIMESTAMP),
        (
            "strict_monotonic_timestamp",
            crate::trace::STRICT_MONOTONIC_TIMESTAMP,
        ),
        ("timestamp", crate::trace::TIMESTAMP),
    ]
}

fn process_trace_flag_names() -> impl Iterator<Item = (&'static str, u64)> {
    trace_flag_names()
        .iter()
        .copied()
        .filter(|(_, bit)| *bit & (crate::trace::PORTS | crate::trace::RUNNING_PORTS) == 0)
}

fn port_trace_flag_names() -> impl Iterator<Item = (&'static str, u64)> {
    const PORT_FLAGS: u64 = crate::trace::SEND
        | crate::trace::RECEIVE
        | crate::trace::TIMESTAMP
        | crate::trace::STRICT_MONOTONIC_TIMESTAMP
        | crate::trace::MONOTONIC_TIMESTAMP
        | crate::trace::SILENT
        | crate::trace::RUNNING_PORTS
        | crate::trace::PORTS
        | crate::trace::SCHEDULER_ID;
    trace_flag_names()
        .iter()
        .copied()
        .filter(|(_, bit)| *bit & PORT_FLAGS != 0)
}

fn trace_tracer_term(process: &mut Process, tracer: crate::trace::Tracer) -> Result<Term, VmError> {
    Ok(match tracer {
        crate::trace::Tracer::Default => Term::NIL,
        crate::trace::Tracer::Pid(pid) => pid.to_term().unwrap_or(Term::NIL),
        crate::trace::Tracer::Port(id) => Term::port(id).unwrap_or(Term::NIL),
        crate::trace::Tracer::Module { module, state, .. } => {
            let module = Term::atom(global_atoms().intern(&module).map_err(|_| badarg())?);
            let state = arinsal_term::from_owned(
                &state,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .map_err(|_| badarg())?;
            make_tuple(process, &[module, state])?
        }
    })
}

fn trace_session_refs_term(
    process: &mut Process,
    refs: Vec<(String, i64)>,
) -> Result<Term, VmError> {
    let refs = refs
        .into_iter()
        .map(|(name, weak_id)| {
            let name = Term::atom(global_atoms().intern(&name).expect("session name atom"));
            let weak_id = if weak_id < 0 {
                Term::atom(arinsal_term::atoms::DEFAULT)
            } else {
                Term::small(weak_id).ok_or_else(badarg)?
            };
            make_tuple(process, &[name, weak_id])
        })
        .collect::<Result<Vec<_>, _>>()?;
    make_list(process, refs)
}

// Port of erts/emulator/beam/erl_bif_trace.c:1403-1465, OTP-29.1.1.
pub(crate) fn trace_session_info(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    spec: Term,
    item: Term,
) -> Result<Term, VmError> {
    if atom_name(spec).as_deref() == Some("system") {
        if atom_name(item).as_deref() != Some("all") {
            return Err(badarg());
        }
        let runtime = process.runtime.as_ref().ok_or_else(badarg)?;
        let state = runtime
            .session_monitors
            .lock()
            .unwrap()
            .iter()
            .find(|(owner, _)| *owner == session)
            .map(|(_, state)| state.clone());
        let options = state.map_or_else(Vec::new, |state| {
            crate::natives::erts_debug::monitor_options_for_trace_info(&state.options)
        });
        let options = arinsal_term::from_owned(
            &arinsal_etf::OwnedTerm::list(options),
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .map_err(|_| badarg())?;
        return make_tuple(process, &[spec, options]);
    }
    if atom_name(spec).as_deref() == Some("on_load") {
        if atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace_bp::on_load_patterns_of(process)
                .into_iter()
                .filter_map(|(session, _)| crate::trace::session_ref(process, session))
                .collect();
            let refs = trace_session_refs_term(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        return trace_info_on_load(process, session, item);
    }
    if let Some(event) = atom_name(spec)
        && matches!(event.as_str(), "send" | "receive")
    {
        if atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace::event_session_refs(process, &event);
            let refs = trace_session_refs_term(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        if atom_name(item).as_deref() != Some("match_spec") {
            return Err(badarg());
        }
        let (enabled, match_spec) = crate::trace::event_match_spec(process, session, &event);
        let value = if !enabled {
            Term::atom(arinsal_term::atoms::FALSE)
        } else if let Some(match_spec) = match_spec {
            arinsal_term::from_owned(
                &match_spec,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .map_err(|_| badarg())?
        } else {
            Term::atom(arinsal_term::atoms::TRUE)
        };
        return make_tuple(process, &[item, value]);
    }
    if session == 0
        && atom_name(spec).as_deref() == Some("any")
        && atom_name(item).as_deref() == Some("session")
    {
        // Port of erts/emulator/beam/erl_bif_trace.c:2427-2468
        // (trace_info_sessions), OTP-29.1.1.
        let refs = crate::trace::session_refs(process)
            .into_iter()
            .map(|(name, weak_id)| {
                let name = Term::atom(global_atoms().intern(&name).expect("session name atom"));
                let weak_id = if weak_id < 0 {
                    Term::atom(arinsal_term::atoms::DEFAULT)
                } else {
                    Term::small(weak_id).ok_or_else(badarg)?
                };
                make_tuple(process, &[name, weak_id])
            })
            .collect::<Result<Vec<_>, _>>()?;
        let refs = make_list(process, refs)?;
        return make_tuple(process, &[item, refs]);
    }
    if matches!(atom_name(spec).as_deref(), Some("new" | "new_processes")) {
        if atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace::new_process_session_refs(process);
            let refs = trace_session_refs_term(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        let flags = crate::trace::new_process_flags(process, session);
        let value = match atom_name(item).as_deref() {
            Some("flags") => make_list(
                process,
                process_trace_flag_names()
                    .filter(|(_, bit)| flags & bit != 0)
                    .map(|(name, _)| crate::atom_cache::put(name)),
            )?,
            Some("tracer") => crate::trace::new_process_tracer(process, session)
                .map(|tracer| trace_tracer_term(process, tracer))
                .transpose()?
                .unwrap_or(Term::NIL),
            _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        };
        return make_tuple(process, &[item, value]);
    }
    if atom_name(spec).as_deref() == Some("new_ports") {
        if atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace::new_port_session_refs(process);
            let refs = trace_session_refs_term(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        let flags = crate::trace::new_port_flags(process, session);
        let value = match atom_name(item).as_deref() {
            Some("flags") => make_list(
                process,
                port_trace_flag_names()
                    .filter(|(_, bit)| flags & bit != 0)
                    .map(|(name, _)| crate::atom_cache::put(name)),
            )?,
            Some("tracer") => crate::trace::new_port_tracer(process, session)
                .map(|tracer| trace_tracer_term(process, tracer))
                .transpose()?
                .unwrap_or(Term::NIL),
            _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        };
        return make_tuple(process, &[item, value]);
    }
    if let Some(mfa) = trace_mfa(spec) {
        return trace_info_function(process, ctx, session, mfa, item);
    }
    if let Some(port) = spec.as_port() {
        if !crate::port::is_live(process, port) {
            return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
        }
        if session == 0 && atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace::port_session_refs(process, port)
                .into_iter()
                .map(|(name, weak_id)| {
                    let name = Term::atom(global_atoms().intern(&name).expect("session name atom"));
                    let weak_id = if weak_id < 0 {
                        Term::atom(arinsal_term::atoms::DEFAULT)
                    } else {
                        Term::small(weak_id).ok_or_else(badarg)?
                    };
                    make_tuple(process, &[name, weak_id])
                })
                .collect::<Result<Vec<_>, _>>()?;
            let refs = make_list(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        let flags = crate::trace::port_flags(process, session, port);
        let value = match atom_name(item).as_deref() {
            Some("flags") => make_list(
                process,
                port_trace_flag_names()
                    .filter(|(_, bit)| flags & bit != 0)
                    .map(|(name, _)| crate::atom_cache::put(name)),
            )?,
            Some("tracer") => crate::trace::port_tracer(process, session, port)
                .map(|tracer| trace_tracer_term(process, tracer))
                .transpose()?
                .unwrap_or(Term::NIL),
            _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        };
        return make_tuple(process, &[item, value]);
    }
    let Some(pid) = Pid::from_term(spec) else {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    };
    if !live(process, pid)? {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    }
    if session == 0 && atom_name(item).as_deref() == Some("session") {
        let refs = crate::trace::process_session_refs(process, pid);
        let refs = trace_session_refs_term(process, refs)?;
        return make_tuple(process, &[item, refs]);
    }
    let flags = crate::trace::trace_info_flags(process, session, pid);
    let value = match atom_name(item).as_deref() {
        Some("flags") => make_list(
            process,
            process_trace_flag_names()
                .filter(|(_, bit)| flags & bit != 0)
                .map(|(name, _)| crate::atom_cache::put(name)),
        )?,
        Some("tracer") => {
            crate::trace::process_tracer(process, session, pid).map_or(Term::NIL, |tracer| {
                match tracer {
                    crate::trace::Tracer::Pid(pid) => pid
                        .to_term()
                        .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED)),
                    crate::trace::Tracer::Default => Term::NIL,
                    crate::trace::Tracer::Port(id) => {
                        Term::port(id).unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED))
                    }
                    crate::trace::Tracer::Module { module, state, .. } => {
                        let module =
                            Term::atom(global_atoms().intern(&module).expect("tracer module atom"));
                        let state = arinsal_term::from_owned(
                            &state,
                            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
                        )
                        .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::UNDEFINED));
                        make_tuple(process, &[module, state])
                            .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::UNDEFINED))
                    }
                }
            })
        }
        _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
    };
    make_tuple(process, &[item, value])
}

pub(crate) fn trace_info(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    spec: Term,
    item: Term,
) -> Result<Term, VmError> {
    if atom_name(spec).as_deref() == Some("on_load") {
        return trace_info_on_load(process, 0, item);
    }
    if let Some(event) = atom_name(spec)
        && matches!(event.as_str(), "send" | "receive")
    {
        if atom_name(item).as_deref() != Some("match_spec") {
            return Err(badarg());
        }
        let (enabled, match_spec) = crate::trace::event_match_spec(process, 0, &event);
        let value = if !enabled {
            Term::atom(arinsal_term::atoms::FALSE)
        } else if let Some(match_spec) = match_spec {
            arinsal_term::from_owned(
                &match_spec,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .map_err(|_| badarg())?
        } else {
            Term::atom(arinsal_term::atoms::TRUE)
        };
        return make_tuple(process, &[item, value]);
    }
    if matches!(atom_name(spec).as_deref(), Some("new" | "new_processes")) {
        let flags = crate::trace::new_process_flags(process, 0);
        let value = match atom_name(item).as_deref() {
            Some("flags") => make_list(
                process,
                process_trace_flag_names()
                    .filter(|(_, bit)| flags & bit != 0)
                    .map(|(name, _)| crate::atom_cache::put(name)),
            )?,
            Some("tracer") => crate::trace::new_process_tracer(process, 0)
                .map(|tracer| trace_tracer_term(process, tracer))
                .transpose()?
                .unwrap_or(Term::NIL),
            _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        };
        return make_tuple(process, &[item, value]);
    }
    if atom_name(spec).as_deref() == Some("new_ports") {
        let flags = crate::trace::new_port_flags(process, 0);
        let value = match atom_name(item).as_deref() {
            Some("flags") => make_list(
                process,
                port_trace_flag_names()
                    .filter(|(_, bit)| flags & bit != 0)
                    .map(|(name, _)| crate::atom_cache::put(name)),
            )?,
            Some("tracer") => crate::trace::new_port_tracer(process, 0)
                .map(|tracer| trace_tracer_term(process, tracer))
                .transpose()?
                .unwrap_or(Term::NIL),
            _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        };
        return make_tuple(process, &[item, value]);
    }
    if let Some(mfa) = trace_mfa(spec) {
        return trace_info_function(process, ctx, 0, mfa, item);
    }
    if let Some(port) = spec.as_port() {
        if !crate::port::is_live(process, port) {
            return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
        }
        if atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace::port_session_refs(process, port)
                .into_iter()
                .map(|(name, weak_id)| {
                    let name = Term::atom(global_atoms().intern(&name).expect("session name atom"));
                    let weak_id = if weak_id < 0 {
                        Term::atom(arinsal_term::atoms::DEFAULT)
                    } else {
                        Term::small(weak_id).ok_or_else(badarg)?
                    };
                    make_tuple(process, &[name, weak_id])
                })
                .collect::<Result<Vec<_>, _>>()?;
            let refs = make_list(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        let flags = crate::trace::port_flags(process, 0, port);
        let value = match atom_name(item).as_deref() {
            Some("flags") => make_list(
                process,
                port_trace_flag_names()
                    .filter(|(_, bit)| flags & bit != 0)
                    .map(|(name, _)| crate::atom_cache::put(name)),
            )?,
            Some("tracer") => crate::trace::port_tracer(process, 0, port)
                .map(|tracer| trace_tracer_term(process, tracer))
                .transpose()?
                .unwrap_or(Term::NIL),
            _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        };
        return make_tuple(process, &[item, value]);
    }
    let Some(pid) = Pid::from_term(spec) else {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    };
    if !live(process, pid)? {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    }
    let flags = crate::trace::trace_info_flags(process, 0, pid);
    let value = match atom_name(item).as_deref() {
        Some("flags") => {
            let list = process_trace_flag_names()
                .filter(|(_, bit)| flags & bit != 0)
                .map(|(name, _)| crate::atom_cache::put(name));
            let list_term = make_list(process, list)?;
            make_tuple(
                process,
                &[Term::atom(arinsal_term::atoms::FLAGS), list_term],
            )?
        }
        Some("tracer") => {
            let tracer = match crate::trace::tracer(process, pid) {
                Some(crate::trace::Tracer::Pid(pid)) => pid
                    .to_term()
                    .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED)),
                Some(crate::trace::Tracer::Default) => Term::NIL,
                Some(crate::trace::Tracer::Port(id)) => {
                    Term::port(id).unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED))
                }
                Some(crate::trace::Tracer::Module { module, state, .. }) => {
                    let module =
                        Term::atom(global_atoms().intern(&module).expect("tracer module atom"));
                    let state = arinsal_term::from_owned(
                        &state,
                        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
                    )
                    .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::UNDEFINED));
                    make_tuple(process, &[module, state])
                        .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::UNDEFINED))
                }
                None => Term::NIL,
            };
            make_tuple(process, &[Term::atom(arinsal_term::atoms::TRACER), tracer])?
        }
        _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
    };
    Ok(value)
}

/// The tracer of a `{meta, Tracer}` or `{meta, Module, State}` trace_pattern flag.
// Port of erts/emulator/beam/erl_trace.c:3090-3129 (erts_term_to_tracer), OTP-29.1.1.
fn meta_tracer_from_term(flag: Term) -> Result<crate::trace::Tracer, VmError> {
    // SAFETY: The flag list stays rooted for this BIF call.
    let tuple = unsafe { flag.tuple_ref() }.ok_or_else(badarg)?;
    let fields = (0..tuple.len())
        .map(|index| tuple.get(index).ok_or_else(badarg))
        .collect::<Result<Vec<_>, _>>()?;
    let from_state = |term: Term| {
        if let Some(pid) = Pid::from_term(term) {
            Ok(crate::trace::Tracer::Pid(pid))
        } else if let Some(id) = term.as_port() {
            Ok(crate::trace::Tracer::Port(id))
        } else {
            Err(badarg())
        }
    };
    match fields.as_slice() {
        [prefix, tracer] if atom_name(*prefix).as_deref() == Some("meta") => from_state(*tracer),
        [prefix, module, state]
            if atom_name(*prefix).as_deref() == Some("meta") && module.as_atom().is_some() =>
        {
            module_tracer(*module, *state)
        }
        _ => Err(badarg()),
    }
}

/// `trace_info({M,F,A}, Key)` of a session.
// Port of erts/emulator/beam/erl_bif_trace.c:1913-1960 (trace_info_func) and 2132-2290
// (trace_info_func_epilogue), OTP-29.1.1.
fn trace_info_function(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    (module, function, arity): (String, String, u8),
    item: Term,
) -> Result<Term, VmError> {
    use crate::trace_bp::{
        GOT_COUNT, GOT_GLOBAL, GOT_LOCAL, GOT_MEMORY, GOT_META, GOT_TIME, WANT_COUNT, WANT_MEMORY,
        WANT_META, WANT_TIME, WANT_TRACE,
    };
    let key = atom_name(item).unwrap_or_default();
    // Port of erts/emulator/beam/erl_bif_trace.c:1913-1960 (trace_info_func: erts_find_function
    // and the active export entry), OTP-29.1.1.
    let bp_function = bp_functions(&module, &function, Some(arity))
        .into_iter()
        .find(|candidate| candidate.function == function && candidate.module == module)
        .unwrap_or(crate::trace_bp::BpFunction {
            module: module.clone(),
            function: function.clone(),
            arity,
            entry: 0,
            exported: false,
            local_ci: 0,
            export_ci: 0,
        });
    if key == "session" {
        // Port of erts/emulator/beam/erl_bif_trace.c:2427-2468 (trace_info_sessions), OTP-29.1.1.
        if !function_exists(&module, &function, arity) {
            return make_tuple(process, &[item, Term::atom(arinsal_term::atoms::UNDEFINED)]);
        }
        let refs = crate::trace_bp::sessions_for_function(process, &bp_function)
            .into_iter()
            .filter_map(|session| crate::trace::session_ref(process, session))
            .collect();
        let refs = trace_session_refs_term(process, refs)?;
        return make_tuple(process, &[item, refs]);
    }
    let want = match key.as_str() {
        "traced" | "match_spec" => WANT_TRACE,
        "meta" | "meta_match_spec" => WANT_META,
        "call_count" => WANT_COUNT,
        "call_time" => WANT_TIME,
        "call_memory" => WANT_MEMORY,
        "all" => WANT_TRACE | WANT_META | WANT_COUNT | WANT_TIME | WANT_MEMORY,
        _ => return Err(badarg()),
    };
    // A function that does not exist reports `undefined`, an untraced one `false`.
    if !function_exists(&module, &function, arity) {
        return make_tuple(process, &[item, Term::atom(arinsal_term::atoms::UNDEFINED)]);
    }
    let mut info = crate::trace_bp::function_info(process, session, &bp_function, want, false);
    if info.counters_active {
        // erts stages the breakpoint data without the active counters and waits for a code
        // barrier per phase, so no scheduler updates a counter while it is collected.
        // Port of erts/emulator/beam/erl_bif_trace.c:1960-2070 (trace_info_func,
        // trace_info_finisher phases 0-2), OTP-29.1.1.
        // Resumed after the last barrier, the caller builds the result again
        // (bif_trace_info_finish_trap).
        let finish = process.runtime.and_then(|runtime| {
            let mut pending = runtime
                .trace_finish
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending
                .take_if(|finish| {
                    finish.resume_pid == Some(ctx.pid())
                        && finish.stages.is_empty()
                        && finish.result.is_none()
                })
                .map(|boxed| *boxed)
        });
        let counters = if let Some(finish) = finish {
            (finish.timem_time, finish.timem_memory)
        } else {
            crate::trace_bp::prepare_timem_info(process, session, bp_function.local_ci, want);
            let finish = crate::trace_bp::TraceFinish::timem(bp_function.clone(), session);
            let finish = advance_timem_trace_finish(process, ctx, finish)?;
            (finish.timem_time.clone(), finish.timem_memory.clone())
        };
        info = crate::trace_bp::function_info(process, session, &bp_function, want, false);
        if let Some(time) = counters.0 {
            info.time = Some(time);
        }
        if let Some(memory) = counters.1 {
            info.memory = Some(memory);
        }
    }
    if info.got == 0 {
        return make_tuple(process, &[item, Term::atom(arinsal_term::atoms::FALSE)]);
    }
    let owned = |process: &mut Process, term: &arinsal_etf::OwnedTerm| {
        arinsal_term::from_owned(
            term,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .map_err(|_| badarg())
    };
    let (traced, mut match_spec) = if info.got & GOT_GLOBAL != 0 {
        (Term::atom(arinsal_term::atoms::GLOBAL), Term::NIL)
    } else if info.got & GOT_LOCAL != 0 {
        (Term::atom(arinsal_term::atoms::LOCAL), Term::NIL)
    } else {
        (
            Term::atom(arinsal_term::atoms::FALSE),
            Term::atom(arinsal_term::atoms::FALSE),
        )
    };
    if let Some(spec) = &info.local_ms {
        match_spec = owned(process, spec)?;
    }
    let tracer_term = |process: &mut Process, tracer: crate::trace::Tracer| match tracer {
        crate::trace::Tracer::Default => Ok(Term::atom(arinsal_term::atoms::FALSE)),
        tracer => trace_tracer_term(process, tracer),
    };
    let meta_match_spec = |process: &mut Process| -> Result<Term, VmError> {
        if info.got & GOT_META == 0 {
            return Ok(Term::atom(arinsal_term::atoms::FALSE));
        }
        match &info.meta_ms {
            Some(spec) => owned(process, spec),
            None => Ok(Term::NIL),
        }
    };
    let call_count = |process: &mut Process| {
        if info.got & GOT_COUNT == 0 {
            return Term::atom(arinsal_term::atoms::FALSE);
        }
        arinsal_term::TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
            .int_from_i64(info.count as i64)
    };
    // Port of erts/emulator/beam/beam_bp.c:1664-1736 (erts_build_timem_info).
    let call_time = |process: &mut Process| -> Result<Term, VmError> {
        let Some(entries) = info.time.as_ref().filter(|_| info.got & GOT_TIME != 0) else {
            return Ok(Term::atom(arinsal_term::atoms::FALSE));
        };
        let mut tuples = Vec::new();
        for (pid, count, nanos) in entries {
            let micros = nanos / 1000;
            let tuple = make_tuple(
                process,
                &[
                    pid.to_term().ok_or_else(badarg)?,
                    Term::small(*count).ok_or_else(badarg)?,
                    Term::small(micros / 1_000_000).ok_or_else(badarg)?,
                    Term::small(micros % 1_000_000).ok_or_else(badarg)?,
                ],
            )?;
            tuples.push(tuple);
        }
        make_list(process, tuples)
    };
    let call_memory = |process: &mut Process| -> Result<Term, VmError> {
        let Some(entries) = info.memory.as_ref().filter(|_| info.got & GOT_MEMORY != 0) else {
            return Ok(Term::atom(arinsal_term::atoms::FALSE));
        };
        let mut tuples = Vec::new();
        for (pid, count, words) in entries {
            let words = arinsal_term::TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(
                &mut process.heap,
            ))
            .int_from_i64(*words);
            let tuple = make_tuple(
                process,
                &[
                    pid.to_term().ok_or_else(badarg)?,
                    Term::small(*count).ok_or_else(badarg)?,
                    words,
                ],
            )?;
            tuples.push(tuple);
        }
        make_list(process, tuples)
    };
    let value = match key.as_str() {
        "traced" => traced,
        "match_spec" => match_spec,
        "meta" => {
            // Backwards compatibility: no meta tracer is `[]`.
            match tracer_term(process, info.meta.clone())? {
                term if term == Term::atom(arinsal_term::atoms::FALSE) => Term::NIL,
                term => term,
            }
        }
        "meta_match_spec" => meta_match_spec(process)?,
        "call_count" => call_count(process),
        "call_time" => call_time(process)?,
        "call_memory" => call_memory(process)?,
        _ => {
            let meta = tracer_term(process, info.meta.clone())?;
            let meta_match_spec = meta_match_spec(process)?;
            let call_count = call_count(process);
            let call_time = call_time(process)?;
            let call_memory = call_memory(process)?;
            let entries = [
                ("traced", traced),
                ("match_spec", match_spec),
                ("meta", meta),
                ("meta_match_spec", meta_match_spec),
                ("call_memory", call_memory),
                ("call_time", call_time),
                ("call_count", call_count),
            ];
            let mut pairs = Vec::new();
            for (key, value) in entries {
                pairs.push(make_tuple(process, &[crate::atom_cache::put(key), value])?);
            }
            make_list(process, pairs)?
        }
    };
    make_tuple(process, &[item, value])
}

/// Count the functions of the current code of the selected modules.
// Port of erts/emulator/beam/erl_bif_trace.c:1594-1640 (erts_set_trace_pattern), OTP-29.1.1.
fn matched_functions(module: &str, function: &str, arity: Option<u8>) -> usize {
    code_tables(erts_active_code_ix())
        .modules
        .iter()
        .enumerate()
        .filter(|(id, loaded)| {
            (module == "_" || loaded.name == module)
                && code_tables(erts_active_code_ix()).loaded.get(&loaded.name) == Some(id)
        })
        .flat_map(|(_, loaded)| loaded.functions.iter())
        .filter(|(_, name, n)| {
            (function == "_" || *name == function) && arity.is_none_or(|a| a == *n)
        })
        .count()
}

fn function_exists(module: &str, function: &str, arity: u8) -> bool {
    let atoms = arinsal_term::global_atoms();
    let bif_export = atoms
        .get(module)
        .zip(atoms.get(function))
        .and_then(|(module, function)| {
            crate::export::active_export_entry((module, function, u32::from(arity)))
        })
        .is_some_and(|export| export.bif_number() >= 0);
    matched_functions(module, function, Some(arity)) > 0
        || bif_export
        || arinsal_spec::bif_lookup(module, function, arity).is_some()
}

fn trace_mfa(spec: Term) -> Option<(String, String, u8)> {
    let owned = arinsal_term::to_owned(spec).ok()?;
    let arinsal_etf::OwnedTerm::Tuple(fields) = &owned else {
        return None;
    };
    let [
        arinsal_etf::OwnedTerm::Atom(module),
        arinsal_etf::OwnedTerm::Atom(function),
        arity,
    ] = fields.as_slice()
    else {
        return None;
    };
    let arinsal_etf::OwnedTerm::Int(arity) = arity else {
        return None;
    };
    Some((module.clone(), function.clone(), u8::try_from(*arity).ok()?))
}

// Port of erts/emulator/beam/erl_bif_trace.c:303-315 (trace_pattern), OTP-29.1.1.
/// Validate a trace match specification like `db_match_set_compile`.
// Port of erts/emulator/beam/erl_db_util.c:1212-1232 (erts_match_set_compile freason), OTP-29.1.1.
/// `event` is `Some(receive)` for send and receive event patterns, `None` for call patterns.
fn compile_trace_pattern(pattern: Term, event: Option<bool>) -> Result<(), VmError> {
    let compiled = match event {
        Some(receive) => {
            arinsal_ets::match_spec::MatchProgram::compile_trace_event(pattern, receive)
        }
        None => arinsal_ets::match_spec::MatchProgram::compile_trace(pattern),
    };
    match compiled {
        Ok(_) => Ok(()),
        Err(arinsal_ets::EtsError::Term(arinsal_term::TermError::SystemLimit)) => {
            Err(VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))
        }
        Err(_) => Err(badarg()),
    }
}

/// `trace_info(on_load, Key)` of a session.
// Port of erts/emulator/beam/erl_bif_trace.c:2292-2420 (trace_info_on_load), OTP-29.1.1.
fn trace_info_on_load(process: &mut Process, session: u64, item: Term) -> Result<Term, VmError> {
    let Some(state) = crate::trace_bp::on_load_pattern(process, session) else {
        return make_tuple(process, &[item, Term::atom(arinsal_term::atoms::FALSE)]);
    };
    let flags = state.flags;
    let owned = |process: &mut Process, term: &Option<arinsal_etf::OwnedTerm>| match term {
        Some(term) => arinsal_term::from_owned(
            term,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .map_err(|_| badarg()),
        None => Ok(Term::NIL),
    };
    let traced = if !flags.breakpoint {
        Term::atom(arinsal_term::atoms::GLOBAL)
    } else if flags.local {
        Term::atom(arinsal_term::atoms::LOCAL)
    } else {
        Term::atom(arinsal_term::atoms::FALSE)
    };
    let bool_atom = |value: bool| {
        Term::atom(if value {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        })
    };
    let value = match atom_name(item).as_deref() {
        Some("traced") => traced,
        Some("match_spec") => {
            if !flags.breakpoint || flags.local {
                owned(process, &state.match_spec)?
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            }
        }
        Some("meta") => {
            if flags.meta {
                match state.meta_tracer.clone() {
                    crate::trace::Tracer::Default => Term::atom(arinsal_term::atoms::FALSE),
                    tracer => trace_tracer_term(process, tracer)?,
                }
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            }
        }
        Some("meta_match_spec") => {
            if flags.meta {
                owned(process, &state.meta_match_spec)?
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            }
        }
        Some("call_count") => bool_atom(flags.call_count),
        Some("call_time") => bool_atom(flags.call_time),
        Some("call_memory") => bool_atom(flags.call_memory),
        Some("all") => {
            let mut match_spec = if flags.local || !flags.breakpoint {
                Term::NIL
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            };
            if state.match_spec.is_some() {
                match_spec = owned(process, &state.match_spec)?;
            }
            let mut meta_match_spec = if flags.meta {
                Term::NIL
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            };
            if state.meta_match_spec.is_some() {
                meta_match_spec = owned(process, &state.meta_match_spec)?;
            }
            let meta = if flags.meta {
                match state.meta_tracer.clone() {
                    crate::trace::Tracer::Default => Term::atom(arinsal_term::atoms::FALSE),
                    tracer => trace_tracer_term(process, tracer)?,
                }
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            };
            let entries = [
                ("traced", traced),
                ("match_spec", match_spec),
                ("meta", meta),
                ("meta_match_spec", meta_match_spec),
                ("call_count", bool_atom(flags.call_count)),
            ];
            let mut pairs = Vec::new();
            for (key, value) in entries {
                pairs.push(make_tuple(process, &[crate::atom_cache::put(key), value])?);
            }
            make_list(process, pairs)?
        }
        _ => return Err(badarg()),
    };
    make_tuple(process, &[item, value])
}

/// Runs a trace BIF holding the code modification permission. A caller that is not given
/// the permission is suspended and retries the call once it is handed over
/// (`ERTS_BIF_YIELDn(BIF_TRAP_EXPORT(bif), args..)`); a caller
/// suspended between the code barriers of a breakpoint update continues it instead.
// Port of erts/emulator/beam/erl_bif_trace.c:302-331, 889-918, 1386-1435 (seize, yield and
// release around trace_pattern, trace, trace_info), OTP-29.1.1.
pub(crate) fn with_code_mod_permission(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    bif_number: usize,
    args: &[Term],
    body: impl FnOnce(&mut Vm, &mut Process, &mut RunCtx<'_, crate::Process>) -> Result<Term, VmError>,
) -> Result<Term, VmError> {
    let pid = ctx.pid();
    let runtime = process.runtime;
    // `trace_info_state` and `finish_bp` are node state in erl_bif_trace.c. The caller
    // retries only after its runtime-owned finisher has completed all barrier stages.
    let skip_seize = runtime.is_some_and(|runtime| {
        let finish = runtime
            .trace_finish
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish.as_ref().is_some_and(|finish| {
            finish.resume_pid == Some(pid) && finish.stages.is_empty() && finish.result.is_none()
        })
    });
    if !skip_seize
        && let Some(runtime) = &runtime
        && !crate::natives::code::try_seize_code_mod_permission(runtime, process, pid)
    {
        return Err(crate::natives::bif::erts_bif_yield(
            process, bif_number, args,
        ));
    }
    let result = body(vm, process, ctx);
    let pending_result = runtime.and_then(|runtime| {
        let finish = runtime
            .trace_finish
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish
            .as_ref()
            .filter(|finish| finish.resume_pid == Some(pid))
            .map(|finish| (finish.result, finish.result_term))
    });
    let pending = pending_result.is_some();
    if matches!(result, Err(VmError::Yield)) && pending {
        // Port of erl_bif_trace.c:516 (`ERTS_BIF_YIELD_RETURN`) when `finish.result` is
        // the match count, else `ERTS_BIF_YIELDn` so `trace_info` rebuilds after resume.
        if let Some((Some(n), result_term)) = pending_result {
            return Err(crate::natives::code::erts_bif_yield_return(
                process,
                result_term.unwrap_or(Term::small(n).ok_or_else(badarg)?),
            ));
        }
        return Err(crate::natives::bif::erts_bif_yield(
            process, bif_number, args,
        ));
    }
    if !pending && let Some(runtime) = &runtime {
        crate::natives::code::release_code_mod_permission(runtime);
    }
    result
}

/// Finishes one node-owned trace operation after each code barrier. OTP stores these
/// continuations in `finish_bp` / `trace_info_state`, not in the suspended process.
// Port of erts/emulator/beam/erl_bif_trace.c:535-590 (`smp_bp_finisher`) and 2052-2100
// (`trace_info_finisher`), OTP-29.1.1.
fn resume_trace_finish(data: *mut ()) {
    let runtime = crate::code_ix::later_data::<crate::process::Runtime>(data);
    let mut pending = runtime
        .trace_finish
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(finish) = pending.as_deref_mut() else {
        return;
    };
    if let Some(stage) = finish.stages.pop_front() {
        dispatch_finish_stage_runtime(runtime, finish, stage);
        if !finish.stages.is_empty() {
            schedule_smp_bp_finisher(runtime, &finish.barrier);
            return;
        }
    }
    let (pid, yield_return, caller_exiting, destroy_session) = (
        finish.resume_pid,
        finish.result.is_some(),
        finish.caller_exiting,
        finish.destroy_session.clone(),
    );
    if yield_return || caller_exiting || destroy_session.is_some() {
        pending.take();
    }
    drop(pending);

    if let Some(session) = destroy_session {
        crate::trace::finish_destroy_session(runtime, &session);
        crate::natives::code::release_code_mod_permission(runtime);
        if let Some(pid) = pid
            && !caller_exiting
        {
            crate::natives::code::resume_suspended(runtime, pid);
        }
        return;
    }

    // `trace_info_trap_destructor` leaves the finisher alive until its last barrier, then
    // releases the permission instead of returning into a caller that exited in the meantime.
    if yield_return || caller_exiting {
        crate::natives::code::release_code_mod_permission(runtime);
    }
    if !caller_exiting && let Some(pid) = pid {
        crate::natives::code::resume_suspended(runtime, pid);
    }
}

/// Port of erl_bif_trace.c:537-539 (`erts_schedule_code_barrier(&finish_bp.barrier, ...)`).
fn schedule_smp_bp_finisher(
    runtime: &crate::process::Runtime,
    barrier: &crate::code_ix::ErtsCodeBarrier,
) {
    let Ok(scheduler) = runtime.scheduler() else {
        return;
    };
    crate::code_ix::erts_schedule_code_barrier(
        scheduler,
        barrier,
        resume_trace_finish,
        std::ptr::from_ref(runtime).cast_mut().cast(),
    );
}

/// Starts `smp_bp_finisher` for a destructor that has no process to suspend or resume.
pub(crate) fn schedule_trace_finish_aux(
    runtime: &'static crate::process::Runtime,
    finish: crate::trace_bp::TraceFinish,
) {
    let mut pending = runtime
        .trace_finish
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    debug_assert!(pending.is_none());
    *pending = Some(Box::new(finish));
    let finish = pending
        .as_deref()
        .expect("aux trace finisher was installed");
    schedule_smp_bp_finisher(runtime, &finish.barrier);
}

/// [`advance_trace_finish`] for an update that only waits for code barriers.
fn wait_code_barriers(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    finish: crate::trace_bp::TraceFinish,
) -> Result<crate::trace_bp::TraceFinish, VmError> {
    debug_assert!(
        finish
            .stages
            .iter()
            .all(|stage| *stage == crate::trace_bp::FinishStage::Wait)
    );
    let mut vm = Vm {};
    park_trace_finish(&mut vm, process, ctx, finish)
}

/// Runs the stages of a breakpoint update, each after a code barrier. Yields with the
/// update parked in the caller while it waits; `smp_bp_finisher` runs the stages.
// Port of erts/emulator/beam/erl_bif_trace.c:535-590 (smp_bp_finisher) and 2052-2100
// (trace_info_finisher), OTP-29.1.1.
fn advance_trace_finish(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    finish: crate::trace_bp::TraceFinish,
    _barrier_passed: bool,
) -> Result<crate::trace_bp::TraceFinish, VmError> {
    park_trace_finish(vm, process, ctx, finish)
}

fn park_trace_finish(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    mut finish: crate::trace_bp::TraceFinish,
) -> Result<crate::trace_bp::TraceFinish, VmError> {
    if let Some(runtime) = process.runtime {
        finish.resume_pid = Some(ctx.pid());
        finish.caller_exiting = false;
        crate::suspend::suspend_self(process);
        let mut pending = runtime
            .trace_finish
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(pending.is_none());
        *pending = Some(Box::new(finish));
        let finish = pending.as_deref().expect("trace finisher was installed");
        crate::code_ix::erts_schedule_code_barrier_from_ctx(
            ctx,
            &finish.barrier,
            resume_trace_finish,
            std::ptr::from_ref(runtime).cast_mut().cast(),
        );
        return Err(VmError::Yield);
    }
    // No scheduler: erts_blocking_code_barrier between stages.
    loop {
        ctx.block_thread_progress(std::time::Duration::ZERO);
        let Some(stage) = finish.stages.pop_front() else {
            return Ok(finish);
        };
        dispatch_finish_stage(vm, process, &mut finish, stage);
    }
}

/// Runs one stage with the runner of the finisher that owns it: `trace_info_finisher`
/// phases for the call-counter stages, `erts_finish_breakpointing` for the rest.
fn dispatch_finish_stage(
    vm: &mut Vm,
    process: &Process,
    finish: &mut crate::trace_bp::TraceFinish,
    stage: crate::trace_bp::FinishStage,
) {
    if matches!(
        stage,
        crate::trace_bp::FinishStage::TimemCommitBack
            | crate::trace_bp::FinishStage::TimemConsolidate
    ) {
        run_timem_finish_stage(process, finish, stage);
    } else {
        run_finish_stage(vm, process, &finish.functions, stage);
    }
}

/// [`dispatch_finish_stage`] from `smp_bp_finisher` (node-global `finish_bp`).
fn dispatch_finish_stage_runtime(
    runtime: &crate::process::Runtime,
    finish: &mut crate::trace_bp::TraceFinish,
    stage: crate::trace_bp::FinishStage,
) {
    if matches!(
        stage,
        crate::trace_bp::FinishStage::TimemCommitBack
            | crate::trace_bp::FinishStage::TimemConsolidate
    ) {
        run_timem_finish_stage_runtime(runtime, finish, stage);
    } else {
        run_finish_stage_runtime(runtime, &finish.functions, stage);
    }
}

/// Runs the three stages of `trace_info_finisher` without needing the module assembler.
// Port of erts/emulator/beam/erl_bif_trace.c:2052-2100 (trace_info_finisher), OTP-29.1.1.
fn advance_timem_trace_finish(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    finish: crate::trace_bp::TraceFinish,
) -> Result<crate::trace_bp::TraceFinish, VmError> {
    let mut vm = Vm {};
    park_trace_finish(&mut vm, process, ctx, finish)
}

// Port of erts/emulator/beam/erl_bif_trace.c:2065-2078 (trace_info_finisher), OTP-29.1.1.
fn run_timem_finish_stage(
    process: &Process,
    finish: &mut crate::trace_bp::TraceFinish,
    stage: crate::trace_bp::FinishStage,
) {
    if let (Some(session), Some(function)) = (finish.timem_session, finish.functions.first()) {
        match stage {
            crate::trace_bp::FinishStage::TimemCommitBack => {
                (finish.timem_time_base, finish.timem_memory_base) =
                    crate::trace_bp::collect_timem_info(process, session, function.local_ci);
                crate::trace_bp::commit_staged(process);
            }
            crate::trace_bp::FinishStage::TimemConsolidate => {
                (finish.timem_time, finish.timem_memory) = crate::trace_bp::consolidate_timem_info(
                    process,
                    session,
                    function.local_ci,
                    finish.timem_time_base.take(),
                    finish.timem_memory_base.take(),
                );
            }
            _ => unreachable!("not a trace_info_finisher stage"),
        }
    }
}

fn run_timem_finish_stage_runtime(
    runtime: &crate::process::Runtime,
    finish: &mut crate::trace_bp::TraceFinish,
    stage: crate::trace_bp::FinishStage,
) {
    if let (Some(session), Some(function)) = (finish.timem_session, finish.functions.first()) {
        match stage {
            crate::trace_bp::FinishStage::TimemCommitBack => {
                (finish.timem_time_base, finish.timem_memory_base) =
                    crate::trace_bp::collect_timem_info_runtime(
                        runtime,
                        session,
                        function.local_ci,
                    );
                crate::trace_bp::commit_staged_runtime(runtime);
            }
            crate::trace_bp::FinishStage::TimemConsolidate => {
                (finish.timem_time, finish.timem_memory) =
                    crate::trace_bp::consolidate_timem_info_runtime(
                        runtime,
                        session,
                        function.local_ci,
                        finish.timem_time_base.take(),
                        finish.timem_memory_base.take(),
                    );
            }
            _ => unreachable!("not a trace_info_finisher stage"),
        }
    }
}

// Port of erts/emulator/beam/erl_bif_trace.c:2842-2935 (erts_finish_breakpointing), OTP-29.1.1.
fn run_finish_stage(
    vm: &mut Vm,
    process: &Process,
    functions: &[crate::trace_bp::BpFunction],
    stage: crate::trace_bp::FinishStage,
) {
    use crate::trace_bp::FinishStage;
    match stage {
        FinishStage::Install => {
            vm.refresh_trace_functions(crate::trace_bp::node_of(process), functions, true);
        }
        FinishStage::Commit => crate::trace_bp::commit_staged(process),
        FinishStage::Uninstall => {
            vm.refresh_trace_functions(crate::trace_bp::node_of(process), functions, false);
        }
        FinishStage::Consolidate => crate::trace_bp::consolidate_staged(process, functions),
        FinishStage::Free => crate::trace_bp::free_breakpoints(process),
        FinishStage::TimemCommitBack | FinishStage::TimemConsolidate => {
            unreachable!("call-counter phases are handled by run_timem_finish_stage")
        }
        FinishStage::Wait => {}
    }
}

fn run_finish_stage_runtime(
    runtime: &crate::process::Runtime,
    functions: &[crate::trace_bp::BpFunction],
    stage: crate::trace_bp::FinishStage,
) {
    use crate::trace_bp::FinishStage;
    match stage {
        FinishStage::Install => {
            Vm {}.refresh_trace_functions(&runtime.breakpoints, functions, true);
        }
        FinishStage::Commit => crate::trace_bp::commit_staged_runtime(runtime),
        FinishStage::Uninstall => {
            Vm {}.refresh_trace_functions(&runtime.breakpoints, functions, false);
        }
        FinishStage::Consolidate => crate::trace_bp::consolidate_staged_runtime(runtime, functions),
        FinishStage::Free => crate::trace_bp::free_breakpoints_runtime(runtime),
        FinishStage::TimemCommitBack | FinishStage::TimemConsolidate => {
            unreachable!("call-counter phases are handled by run_timem_finish_stage")
        }
        FinishStage::Wait => {}
    }
}

/// Records that a finisher's caller exited; the queued barriers retain and finish its state.
// Port of erts/emulator/beam/erl_bif_trace.c:2016-2050 (`trace_info_trap_destructor`) and
// 535-590 (`smp_bp_finisher`), OTP-29.1.1.
pub(crate) fn trace_finish_process_exit(process: &Process) {
    let Some(runtime) = process.runtime else {
        return;
    };
    let Some(pid) = process.self_pid() else {
        return;
    };
    let release_permission = {
        let mut pending = runtime
            .trace_finish
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(finish) = pending
            .as_deref_mut()
            .filter(|finish| finish.resume_pid == Some(pid))
        else {
            return;
        };
        finish.caller_exiting = true;
        if finish.stages.is_empty() && finish.destroy_session.is_none() {
            let release_permission = finish.result.is_none();
            pending.take();
            release_permission
        } else {
            false
        }
    };
    if release_permission {
        crate::natives::code::release_code_mod_permission(runtime);
    }
}

/// Destroy a session while the BIF holds code modification permission.
// Port of erts/emulator/beam/erl_bif_trace.c:1278-1316 (erts_internal_trace_session_destroy_1), OTP-29.1.1.
pub(crate) fn trace_session_destroy(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: crate::trace::raw::SessionRef,
) -> Result<Term, VmError> {
    let Some(runtime) = process.runtime else {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    };
    if !crate::trace::begin_destroy_session(runtime, session.get()) {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    }
    let functions = bp_functions("_", "_", None);
    let functions = crate::trace_bp::stage_clear_session(process, session.key(), &functions);
    let mut finish = crate::trace_bp::TraceFinish::destroy_session(functions, session.clone());
    finish.result = Some(1);
    finish.result_term = Some(Term::atom(arinsal_term::atoms::TRUE));
    let _finish = advance_trace_finish(vm, process, ctx, finish, false)?;
    crate::trace::finish_destroy_session(runtime, &session);
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}

pub(crate) fn trace_pattern(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    spec: Term,
    pattern: Term,
    flags: Term,
) -> Result<Term, VmError> {
    // Patch the current code of every module, including loads this scheduler's VM has not seen.
    if let Some(event) = atom_name(spec)
        && matches!(event.as_str(), "send" | "receive")
    {
        // Port of erts/emulator/beam/erl_bif_trace.c:484-502 and 2800-2828,
        // OTP-29.1.1. Event patterns are session state, not MFA breakpoints.
        let owned_flags = arinsal_term::to_owned(flags).map_err(|_| badarg())?;
        let empty_flags = match &owned_flags {
            arinsal_etf::OwnedTerm::Nil => true,
            arinsal_etf::OwnedTerm::List { elems, tail } => {
                elems.is_empty() && **tail == arinsal_etf::OwnedTerm::Nil
            }
            _ => false,
        };
        if !empty_flags {
            return Err(badarg());
        }
        let (enabled, match_spec) = if pattern == Term::atom(arinsal_term::atoms::FALSE) {
            (false, None)
        } else {
            let mut match_spec = None;
            if pattern != Term::atom(arinsal_term::atoms::TRUE) && pattern != Term::NIL {
                compile_trace_pattern(pattern, Some(event == "receive"))?;
                let owned = arinsal_term::to_owned(pattern).map_err(|_| badarg())?;
                match_spec = Some(owned);
            }
            (true, match_spec)
        };
        crate::trace::set_event_pattern(process, session, &event, enabled, match_spec);
        // stage_trace_event_pattern is neither local nor global: the commit and consolidate
        // stages wait, plus the initial barrier.
        let finish =
            wait_code_barriers(process, ctx, crate::trace_bp::TraceFinish::wait(3, Some(1)))?;
        return Term::small(finish.result.unwrap_or(1)).ok_or_else(badarg);
    }
    let flag_values = list(flags).ok_or_else(badarg)?;
    // Port of erts/emulator/beam/erl_bif_trace.c:344-420 (trace_pattern flag list), OTP-29.1.1.
    let session_tracer_nil = matches!(
        crate::trace::session_tracer(process, session),
        None | Some(crate::trace::Tracer::Default)
    );
    let mut names: Vec<String> = Vec::new();
    let mut meta_tracer: Option<crate::trace::Tracer> = None;
    let mut is_global = false;
    for flag in flag_values {
        if flag.classify() == TermKind::Tuple && session_tracer_nil {
            meta_tracer = Some(meta_tracer_from_term(flag)?);
            names.push("meta".into());
            continue;
        }
        let name = atom_name(flag).ok_or_else(badarg)?;
        match name.as_str() {
            "local" | "call_count" | "call_time" | "call_memory" if !is_global => {}
            "meta" if !is_global => {
                if meta_tracer.is_none() {
                    meta_tracer = Some(match crate::trace::session_tracer(process, session) {
                        None | Some(crate::trace::Tracer::Default) => {
                            crate::trace::Tracer::Pid(process.self_pid().ok_or_else(badarg)?)
                        }
                        Some(tracer) => tracer,
                    });
                }
            }
            "global" if names.is_empty() => is_global = true,
            _ => return Err(badarg()),
        }
        names.push(name);
    }
    // Port of erts/emulator/beam/erl_bif_trace.c:334-475 (trace_pattern), OTP-29.1.1.
    let trace_flags = crate::trace_bp::TracePatternFlags {
        breakpoint: names.iter().any(|name| name != "global"),
        local: names.iter().any(|name| name == "local"),
        meta: names.iter().any(|name| name == "meta"),
        call_count: names.iter().any(|name| name == "call_count"),
        call_time: names.iter().any(|name| name == "call_time"),
        call_memory: names.iter().any(|name| name == "call_memory"),
    };
    let mut match_spec = None;
    let on = if pattern == Term::atom(arinsal_term::atoms::FALSE) {
        crate::trace_bp::BreakOp::Nop
    } else if pattern == Term::atom(arinsal_term::atoms::TRUE) || pattern == Term::NIL {
        crate::trace_bp::BreakOp::Set
    } else if pattern == Term::atom(arinsal_term::atoms::RESTART) {
        crate::trace_bp::BreakOp::Restart
    } else if pattern == Term::atom(arinsal_term::atoms::PAUSE) {
        crate::trace_bp::BreakOp::Pause
    } else {
        compile_trace_pattern(pattern, None)?;
        let owned = arinsal_term::to_owned(pattern).map_err(|_| badarg())?;
        match_spec = Some(owned);
        crate::trace_bp::BreakOp::Set
    };
    if match_spec.is_some()
        && !trace_flags.local
        && !trace_flags.meta
        && (trace_flags.call_count || trace_flags.call_time || trace_flags.call_memory)
    {
        return Err(badarg());
    }
    if atom_name(spec).as_deref() == Some("on_load") {
        // Port of erts/emulator/beam/erl_bif_trace.c:465-468, OTP-29.1.1.
        crate::trace_bp::change_on_load(
            process,
            session,
            on,
            trace_flags,
            match_spec,
            &meta_tracer.unwrap_or_default(),
        );
        return Ok(Term::small(0).expect("zero matches"));
    }
    let owned_spec = arinsal_term::to_owned(spec).map_err(|_| badarg())?;
    let arinsal_etf::OwnedTerm::Tuple(spec_fields) = &owned_spec else {
        return Err(badarg());
    };
    let [
        arinsal_etf::OwnedTerm::Atom(module),
        arinsal_etf::OwnedTerm::Atom(function),
        arity_term,
    ] = spec_fields.as_slice()
    else {
        return Err(badarg());
    };
    // Port of erts/emulator/beam/erl_bif_trace.c:480-488: a wildcard may only be followed by
    // wildcards.
    if (module == "_"
        && (function != "_" || !matches!(arity_term, arinsal_etf::OwnedTerm::Atom(a) if a == "_")))
        || (function == "_" && !matches!(arity_term, arinsal_etf::OwnedTerm::Atom(a) if a == "_"))
    {
        return Err(badarg());
    }
    let module = module.clone();
    let function = function.clone();
    let arity = if matches!(arity_term, arinsal_etf::OwnedTerm::Atom(name) if name == "_") {
        None
    } else {
        let arinsal_etf::OwnedTerm::Int(arity) = arity_term else {
            return Err(badarg());
        };
        Some(u8::try_from(*arity).map_err(|_| badarg())?)
    };
    let functions = bp_functions(&module, &function, arity);
    // Port of erts/emulator/beam/erl_bif_trace.c:2661-2725 (erts_set_trace_pattern): the count
    // is of the matched functions; only clearing, pausing and restarting skip the ones that
    // have no breakpoint.
    let matched = functions.len();
    let matched_exported = functions
        .iter()
        .filter(|function| function.exported)
        .count();
    let functions = if on == crate::trace_bp::BreakOp::Set {
        functions
    } else {
        crate::trace_bp::with_breakpoints(process, functions)
    };
    // Port of erts/emulator/beam/erl_bif_trace.c:507-515, 535-570 and 2842-2925 (trace_pattern,
    // smp_bp_finisher, erts_finish_breakpointing), OTP-29.1.1: the caller stays suspended while
    // the breakpoints are staged, installed, committed, uninstalled and consolidated, with a
    // code barrier before each stage.
    crate::trace_bp::stage_trace_pattern(
        process,
        session,
        &functions,
        match_spec.clone(),
        match_spec,
        on,
        trace_flags,
        &meta_tracer.unwrap_or_default(),
    );
    // Port of erts/emulator/beam/erl_bif_trace.c:2712-2716, OTP-29.1.1: breakpoints count the
    // matched functions, global tracing the matched export entries.
    let count = if trace_flags.breakpoint {
        matched
    } else {
        matched_exported
    };
    let finish = crate::trace_bp::TraceFinish::breakpoints(
        functions,
        on != crate::trace_bp::BreakOp::Nop,
        count as i64,
    );
    let finish = advance_trace_finish(vm, process, ctx, finish, false)?;
    let count = finish.result.unwrap_or(count as i64);
    Term::small(count).ok_or_else(badarg)
}

/// `&ep->info` of the active export entry of `module:function/arity`, zero without one.
// Port of erts/emulator/beam/beam_bp.c:262-310 (erts_bp_match_export), OTP-29.1.1.
fn export_info(module: &str, function: &str, arity: u8) -> usize {
    crate::beamasm_integration::existing_mfa(module, function, u32::from(arity))
        .and_then(crate::export::active_export_entry)
        .map_or(0, |ep| std::ptr::from_ref(&ep.info) as usize)
}

/// The functions of the current code of the selected modules.
// Port of erts/emulator/beam/beam_bp.c:183-260 (erts_bp_match_functions), OTP-29.1.1.
pub(crate) fn bp_functions(
    module: &str,
    function: &str,
    arity: Option<u8>,
) -> Vec<crate::trace_bp::BpFunction> {
    let mut functions = Vec::new();
    let mut positions = std::collections::HashMap::new();
    for (id, loaded) in code_tables(erts_active_code_ix())
        .modules
        .iter()
        .enumerate()
    {
        if (module != "_" && loaded.name != module)
            || code_tables(erts_active_code_ix()).loaded.get(&loaded.name) != Some(&id)
        {
            continue;
        }
        for (entry, name, function_arity) in &loaded.functions {
            if (function != "_" && *name != function)
                || arity.is_some_and(|requested| requested != *function_arity)
            {
                continue;
            }
            let key = (loaded.name.clone(), (*name).to_owned(), *function_arity);
            let index = functions.len();
            positions.insert(key, index);
            let exported = loaded
                .exports
                .iter()
                .any(|export| export.function == *name && export.arity == *function_arity);
            functions.push(crate::trace_bp::BpFunction {
                module: loaded.name.clone(),
                function: (*name).to_owned(),
                arity: *function_arity,
                entry: entry + 1,
                exported,
                local_ci: crate::beamasm_integration::erts_code_hdr_function(id, entry + 1)
                    .unwrap_or(0),
                export_ci: if exported {
                    export_info(&loaded.name, name, *function_arity)
                } else {
                    0
                },
            });
        }
    }

    // Port of erts/emulator/beam/beam_bp.c (erts_bp_match_export), OTP-29.1.1:
    // the active export table includes BIF exports even when their defining BEAM module is
    // not loaded. Keep a loaded function entry when both tables name the same MFA.
    for bif in arinsal_spec::BIFS.iter().filter(|bif| {
        (module == "_" || bif.module == module)
            && (function == "_" || bif.name == function)
            && arity.is_none_or(|requested| requested == bif.arity)
    }) {
        let key = (bif.module.to_owned(), bif.name.to_owned(), bif.arity);
        if let Some(&index) = positions.get(&key) {
            functions[index].exported = true;
            functions[index].export_ci = export_info(bif.module, bif.name, bif.arity);
        } else {
            positions.insert(key, functions.len());
            functions.push(crate::trace_bp::BpFunction {
                module: bif.module.to_owned(),
                function: bif.name.to_owned(),
                arity: bif.arity,
                // BIF exports have no interpreted code entry to patch.
                entry: 0,
                exported: true,
                local_ci: 0,
                export_ci: export_info(bif.module, bif.name, bif.arity),
            });
        }
    }

    functions
}

fn live_pids(process: &Process) -> Result<Vec<Pid>, VmError> {
    let runtime = process.runtime.as_ref().ok_or_else(badarg)?;
    let mut pids = runtime.process_pids();
    pids.sort_by_key(|pid| crate::process::pid_table_index(*pid));
    Ok(pids)
}

/// `erts_internal:processes_next/1`.
// Port of erts/emulator/beam/bif.c:4107 (erts_internal_processes_next_1) and erl_ptab.c:1473
// (erts_ptab_processes_next), OTP-29.1.1. The cursor is the next process-table index, so
// exiting processes do not invalidate a scan that is already in progress.
pub(crate) extern "C" fn processes_next_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [cursor] = crate::bif_table::bif_args::<1>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let result = processes_next(process, cursor);
    crate::natives::bif::bif_ret(c_p, i, result)
}

fn processes_next(process: &mut Process, cursor: Term) -> Result<Term, VmError> {
    let index = u32::try_from(cursor.as_small().ok_or_else(badarg)?).map_err(|_| badarg())?;
    let reds_left = u32::try_from(process.heap.abi.fcalls.max(1)).unwrap_or(1);
    let max_pids = reds_left;
    let limit = index
        .saturating_add(max_pids.saturating_mul(25))
        .min(arinsal_term::ptab::process_table_layout().max());
    if index == limit && index != 0 {
        return Ok(Term::atom(arinsal_term::atoms::NONE));
    }
    if index > limit {
        return Err(badarg());
    }
    let runtime = process.runtime.as_ref().ok_or_else(badarg)?;
    let scheduler = runtime.scheduler()?;
    let (pids, scan_end) = scheduler.pids_in_table_range(index, limit, max_pids as usize);
    let pid_terms = pids
        .iter()
        .map(|pid| pid.to_term().ok_or_else(badarg))
        .collect::<Result<Vec<_>, _>>()?;
    let scanned = ((scan_end.saturating_sub(index) / 25) + 1).min(reds_left);
    // BUMP_REDS on FCALLS; the slice folds it (`fold_fcalls`).
    process.heap.abi.fcalls -= i32::try_from(scanned).unwrap_or(i32::MAX);
    let next = Term::small(i64::from(scan_end)).ok_or_else(badarg)?;
    let batch = make_list(process, pid_terms)?;
    make_tuple(process, &[next, batch])
}

/// Text that `print_process_info` writes for the running process, as returned by the
/// `{process_dump}` trace match specification action.
// Port of erts/emulator/beam/break.c:236-420 (print_process_info) and
// erts/emulator/beam/erl_db_util.c:2756-2765 (matchProcessDump), OTP-29.1.1.
pub(crate) fn process_dump(
    _vm: Option<&Vm>,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
) -> Result<Vec<u8>, VmError> {
    use arinsal_term::raw::{Cons, Tuple};
    use std::io::Write as _;
    let names = [
        "registered_name",
        "current_function",
        "message_queue_len",
        "links",
        "dictionary",
        "reductions",
        "priority",
    ];
    let items = names
        .iter()
        .map(|name| crate::atom_cache::put(name))
        .collect::<Vec<_>>();
    let items = make_list(process, items)?;
    let mut def_items_storage = MaybeUninit::<[i32; PROCESS_INFO_INLINE]>::uninit();
    let mut def_extras_storage = MaybeUninit::<[Term; PROCESS_INFO_INLINE]>::uninit();
    let def_items = def_items_storage.as_mut_ptr().cast::<i32>();
    let def_extras = def_extras_storage.as_mut_ptr().cast::<Term>();
    let mut item_ix = std::ptr::null_mut();
    let mut item_extra = std::ptr::null_mut();
    let mut item_block = None;
    let mut extra_block = None;
    let mut len = 0;
    let mut flags = 0;
    let mut locks = 0;
    let mut reserve_size = 0;
    process_info_setup(
        Some(items),
        def_items,
        def_extras,
        &mut item_ix,
        &mut item_extra,
        &mut len,
        &mut flags,
        &mut locks,
        &mut reserve_size,
        &mut item_block,
        &mut extra_block,
    )?;
    locks |= ERTS_PROC_LOCK_MAIN;
    let pid = ctx.pid();
    let info = process_info(
        InfoSource::Caller,
        process,
        pid,
        item_ix,
        item_extra,
        len,
        flags,
        locks,
        reserve_size,
        Term::atom(arinsal_term::atoms::RUNNING),
        false,
    )?;
    // The values of `process_info` stay on the process heap, like the terms break.c prints.
    let mut values = std::collections::HashMap::new();
    let mut rest = info;
    while let Ok(cell) = Cons::try_from(rest) {
        if let Ok(pair) = Tuple::try_from(cell.head())
            && pair.arity() == 2
            && let Some(key) = pair.get(0).and_then(Term::as_atom)
            && let Some(name) = global_atoms().text(key)
            && let Some(value) = pair.get(1)
        {
            values.insert(name.to_string(), value);
        }
        rest = cell.tail();
    }
    // erts_print `%T` has no precision: the default print budget.
    let print = |term: Term| super::sys::printf_t(term, -1);
    let pid = print(ctx.pid().to_term().ok_or_else(badarg)?);
    let mfa = |term: Option<&Term>| -> Vec<u8> {
        match term.and_then(|term| Tuple::try_from(*term).ok()) {
            Some(fields) if fields.arity() == 3 => {
                let mut text = print(fields.get(0).unwrap_or(Term::NIL));
                text.push(b':');
                text.extend(print(fields.get(1).unwrap_or(Term::NIL)));
                text.push(b'/');
                text.extend(print(fields.get(2).unwrap_or(Term::NIL)));
                text
            }
            _ => Vec::new(),
        }
    };
    let mut text: Vec<u8> = Vec::new();
    // The process dumps itself while it runs.
    text.extend_from_slice(b"=proc:");
    text.extend(&pid);
    text.push(b'\n');
    let _ = writeln!(text, "State: Running");
    if let Some(name) = values.get("registered_name")
        && name.as_atom().is_some()
    {
        text.extend_from_slice(b"Name: ");
        text.extend(print(*name));
        text.push(b'\n');
    }
    text.extend_from_slice(b"Spawned as: ");
    text.extend(mfa(values.get("current_function")));
    text.push(b'\n');
    // `process_info(parent)` reports `undefined`, which erts prints as `[]`.
    let parent = "[]";
    let _ = writeln!(text, "Spawned by: {parent}");
    text.extend_from_slice(b"Message queue length: ");
    text.extend(
        values
            .get("message_queue_len")
            .map(|t| print(*t))
            .unwrap_or_default(),
    );
    text.push(b'\n');
    let _ = writeln!(
        text,
        "Number of heap fragments: {}",
        process.heap.fragment_count()
    );
    let _ = writeln!(
        text,
        "Heap fragment data: {}",
        process.heap.fragment_words()
    );
    if let Some(links) = values.get("links")
        && Cons::try_from(*links).is_ok()
    {
        text.extend_from_slice(b"Link list: [");
        let mut rest = *links;
        let mut first = true;
        while let Ok(cell) = Cons::try_from(rest) {
            if !first {
                text.extend_from_slice(b", ");
            }
            first = false;
            text.extend(print(cell.head()));
            rest = cell.tail();
        }
        text.extend_from_slice(b"]\n");
    }
    if let Some(dictionary) = values.get("dictionary")
        && *dictionary != Term::NIL
    {
        text.extend_from_slice(b"Dictionary: ");
        text.extend(print(*dictionary));
        text.push(b'\n');
    }
    text.extend_from_slice(b"Reductions: ");
    text.extend(
        values
            .get("reductions")
            .map(|t| print(*t))
            .unwrap_or_default(),
    );
    text.push(b'\n');
    let heap = process.heap.heap_size_words();
    let old_heap = process.heap.old_heap_words();
    let _ = writeln!(text, "Stack+heap: {heap}");
    let _ = writeln!(text, "OldHeap: {old_heap}");
    let _ = writeln!(text, "Heap unused: {}", process.heap.free_words());
    let _ = writeln!(
        text,
        "OldHeap unused: {}",
        old_heap.saturating_sub(process.heap.old_used_words())
    );
    let bin_vheap = process.heap.off_heap_binary_bytes() / 8;
    // Port of erts/emulator/beam/erl_process.c (default bin_vheap_sz), OTP-29.1.1.
    const BIN_VHEAP_SIZE: u64 = 46_422;
    let _ = writeln!(text, "BinVHeap: {bin_vheap}");
    let _ = writeln!(text, "OldBinVHeap: 0");
    let _ = writeln!(
        text,
        "BinVHeap unused: {}",
        BIN_VHEAP_SIZE.saturating_sub(bin_vheap)
    );
    let _ = writeln!(text, "OldBinVHeap unused: {BIN_VHEAP_SIZE}");
    let memory = std::mem::size_of::<Process>()
        + process.heap.total_heap_size_words() * 8
        + process
            .dictionary
            .as_ref()
            .map_or(0, |dictionary| dictionary.memory_bytes());
    let _ = writeln!(text, "Memory: {memory}");
    let _ = writeln!(text, "Stack dump:");
    let _ = write!(
        text,
        "Program counter: {:#018x} (",
        native_position(process).unwrap_or(0)
    );
    text.extend(mfa(values.get("current_function")));
    text.extend_from_slice(b")\n\n");
    let priority = match values
        .get("priority")
        .and_then(|priority| priority.as_atom())
        .and_then(|priority| global_atoms().text(priority))
    {
        Some(priority) => priority.to_uppercase(),
        None => "NORMAL".into(),
    };
    let _ = writeln!(
        text,
        "Internal State: ACT_PRIO_{priority} | USR_PRIO_{priority} | PRQ_PRIO_{priority} | ACTIVE | RUNNING"
    );
    Ok(text)
}

#[cfg(test)]
mod tests {
    use arinsal_difftest::{CallResult, RefErl};

    #[test]
    fn process_info_other_reports_the_waiting_bif_location_like_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping process_info current_location differential test");
            return;
        };
        let source = r#"
-module(process_info_location_diff).
-export([run/0]).

run() ->
    Parent = self(),
    Pid = spawn(fun() -> Parent ! child_ready, process_info_looper(Parent) end),
    receive child_ready -> ok end,
    Result = pio_current_location(Pid, 10000),
    exit(Pid, kill),
    Result.

pio_current_location(_, 0) -> true;
pio_current_location(Pid, N) ->
    erlang:yield(),
    {current_location, Where} = process_info(Pid, current_location),
    case Where of
        {erlang, process_info, 2, []} -> pio_current_location(Pid, N - 1);
        {erts_internal, await_result, 1, Loc} when is_list(Loc) ->
            pio_current_location(Pid, N - 1);
        {process_info_location_diff, process_info_looper, 1, Loc} when is_list(Loc) ->
            pio_current_location(Pid, N - 1);
        {process_info_location_diff, '-run/0-fun-0-', 1, Loc} when is_list(Loc) ->
            pio_current_location(Pid, N - 1);
        _ -> false
    end.

process_info_looper(Parent) ->
    process_info(Parent, current_location),
    process_info_looper(Parent).
"#;
        let beam = reference
            .compile_named("process_info_location_diff", source, &[])
            .unwrap();
        reference.load("process_info_location_diff", &beam).unwrap();
        let expected = reference.call("process_info_location_diff", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("process_info_location_diff", "run", &[], 4)
            .unwrap();
        assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn suspend_process_self_and_non_pid_return_badarg_atom() {
        let mut process = crate::Process::new();
        let me = arinsal_sched::Pid::new(1, 0);
        let self_pid = me.to_term().expect("self pid");
        let (self_bad, _) =
            super::suspend_core(&mut process, me, self_pid, arinsal_term::Term::NIL)
                .expect("self suspend");
        similar_asserts::assert_eq!(
            self_bad,
            arinsal_term::Term::atom(arinsal_term::atoms::BADARG)
        );
        let (not_pid, _) = super::suspend_core(
            &mut process,
            me,
            arinsal_term::Term::atom(arinsal_term::atoms::TRUE),
            arinsal_term::Term::NIL,
        )
        .expect("atom suspend");
        similar_asserts::assert_eq!(
            not_pid,
            arinsal_term::Term::atom(arinsal_term::atoms::BADARG)
        );
    }
}

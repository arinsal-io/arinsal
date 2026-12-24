//! The `process_info` item table and the parsing of its selector argument.
//! Port of erts/emulator/beam/erl_bif_info.c (`pi_args`, `pi_arg2ix`, `process_info_bif` setup), OTP-29.1.1.

use super::raw;
use super::tuple2;
use crate::erl_gc::ERTS_MAX_HEAP_SIZE_MAP_SZ as MAX_HEAP_SIZE_MAP_WORDS;
use crate::process_lock::{ERTS_PROC_LOCK_MAIN, ErtsProcLocks};
use arinsal_alloc::typed::AllocBlock;
use arinsal_term::{Term, TermKind};

/// Visit the heads of a proper list in order, without allocating. `visit` returns `false` to
/// stop. The result is `true` only when the list is proper and every head was visited.
// Port of erts/emulator/beam/erl_term.h (is_list, list_val, CAR, CDR), OTP-29.1.1.
fn for_each_list_item(term: Term, mut visit: impl FnMut(Term) -> bool) -> bool {
    let mut current = term;
    while let Some((head, tail)) = crate::lists::split(current) {
        if !visit(head) {
            return false;
        }
        current = tail;
    }
    current == Term::NIL
}

/// `ERTS_PROCESS_GC_INFO_MAX_SIZE` (erl_gc.h): eleven rows of cons, 2-tuple and a bignum.
const GC_INFO_MAX_WORDS: usize = 11 * (2 + 3 + 2);

pub(super) const PROCESS_INFO_ARG_COUNT: usize = 41;

// Port of ERTS_PI_DEF_ARR_SZ in erl_bif_info.c: DEBUG keeps two entries; release keeps all args.
#[cfg(debug_assertions)]
pub(super) const PROCESS_INFO_INLINE: usize = 2;

#[cfg(not(debug_assertions))]
pub(super) const PROCESS_INFO_INLINE: usize = PROCESS_INFO_ARG_COUNT;

// Port of erts/emulator/beam/erl_process.h:2165-2171 (ERTS_PI_FLAG_*), OTP-29.1.1.
pub(super) const ERTS_PI_FLAG_SINGELTON: i32 = 1 << 0;

pub(super) const ERTS_PI_FLAG_ALWAYS_WRAP: i32 = 1 << 1;

pub(super) const ERTS_PI_FLAG_WANT_MSGS: i32 = 1 << 2;

pub(crate) const ERTS_PI_FLAG_NEED_MSGQ: i32 = 1 << 3;

pub(super) const ERTS_PI_FLAG_FORCE_SIG_SEND: i32 = 1 << 4;

pub(super) const ERTS_PI_FLAG_REQUEST_FOR_OTHER: i32 = 1 << 5;

const ERTS_PI_FLAG_KEY_TUPLE2: i32 = 1 << 6;

#[derive(Clone, Copy)]
pub(super) struct ProcessInfoArg {
    pub(super) atom: Term,
    reserve_size: usize,
    flags: i32,
    locks: ErtsProcLocks,
}

const fn process_info_arg(
    atom: Term,
    reserve_size: usize,
    flags: i32,
    locks: ErtsProcLocks,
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
pub(super) const PI_ARGS: [ProcessInfoArg; PROCESS_INFO_ARG_COUNT] = [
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
    locks: &mut ErtsProcLocks,
    reserve_size: &mut usize,
    item_block: &mut Option<AllocBlock>,
    extra_block: &mut Option<AllocBlock>,
) {
    if *len >= *size {
        raw::pi_setup_grow(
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
    raw::pi_store_item(*item_ix, *len, index);
    let arg = PI_ARGS[index as usize];
    *locks |= pi_ix2locks(index as usize);
    *flags |= pi_ix2flags(index as usize);
    *reserve_size += pi_ix2rsz(index as usize) + 3 + 2;
    if arg.flags & ERTS_PI_FLAG_KEY_TUPLE2 != 0 {
        assert_ne!(extra, Term::NON_VALUE);
        if (*item_extra).is_null() {
            raw::pi_setup_init_extra(
                item_extra,
                def_item_extra,
                *size,
                PROCESS_INFO_INLINE,
                extra_block,
            );
        }
        raw::pi_store_extra(*item_extra, *len, extra);
    }
    *len += 1;
}

/// Fill selector arrays and scalar outputs in the caller's frame.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_bif), OTP-29.1.1.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn process_info_setup(
    item: Option<Term>,
    def_items: *mut i32,
    def_extras: *mut Term,
    item_ix: &mut *mut i32,
    item_extra: &mut *mut Term,
    len: &mut usize,
    flags: &mut i32,
    locks: &mut ErtsProcLocks,
    reserve_size: &mut usize,
    item_block: &mut Option<AllocBlock>,
    extra_block: &mut Option<AllocBlock>,
) -> bool {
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
        return true;
    };

    let is_atom = item.as_atom().is_some();
    if is_atom || tuple2(item).is_some() {
        let mut extra = Term::NON_VALUE;
        let index = info_arg_index(item, &mut extra);
        if index < 0 {
            return false;
        }
        let arg = PI_ARGS[index as usize];
        raw::pi_store_item(*item_ix, 0, index);
        *len = 1;
        *locks = arg.locks;
        *reserve_size = 3 + arg.reserve_size;
        *flags = arg.flags | ERTS_PI_FLAG_SINGELTON;
        if !is_atom {
            *flags |= ERTS_PI_FLAG_ALWAYS_WRAP;
        }
        if arg.flags & ERTS_PI_FLAG_KEY_TUPLE2 != 0 {
            *item_extra = def_item_extra;
            raw::pi_store_extra(*item_extra, 0, extra);
        }
        return true;
    }

    if item != Term::NIL && item.classify() != TermKind::List {
        return false;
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
    proper && !invalid
}

// Port of erts/emulator/beam/erl_bif_info.c:908 (`pi_arg2ix`), OTP-29.1.1.
#[inline(always)]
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
        _ => info_arg_dictionary_key(selector, extra),
    }
}

/// The `default:` arm of `pi_arg2ix`: a `{dictionary, Key}` item.
#[cold]
#[inline(never)]
fn info_arg_dictionary_key(selector: Term, extra: &mut Term) -> i32 {
    if let Some((key, _)) = dictionary_lookup(selector) {
        *extra = key;
        return 38;
    }
    -1
}

// Port of pi_ix2flags, pi_ix2rsz and pi_ix2locks in erl_bif_info.c, OTP-29.1.1.
#[inline(always)]
pub(super) fn pi_ix2flags(index: usize) -> i32 {
    PI_ARGS.get(index).map_or(0, |arg| arg.flags)
}

#[inline(always)]
pub(super) fn pi_ix2rsz(index: usize) -> usize {
    PI_ARGS.get(index).map_or(0, |arg| arg.reserve_size)
}

#[inline(always)]
fn pi_ix2locks(index: usize) -> ErtsProcLocks {
    PI_ARGS.get(index).map_or(0, |arg| arg.locks)
}

fn dictionary_lookup(selector: Term) -> Option<(Term, Term)> {
    let (tag, key) = tuple2(selector)?;
    (tag == Term::atom(arinsal_term::atoms::DICTIONARY)).then_some((key, selector))
}

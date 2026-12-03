//! Process configuration and introspection BIFs.
//! Process introspection port of `erts/emulator/beam/erl_bif_info.c`, OTP-29.1.1.

use crate::process::Message;
use crate::{Process, VmError};
use arinsal_sched::{Pid, Priority, RunCtx, Signal};
use arinsal_term::{
    HeapAlloc, HeapFactory, HeapFactoryBuilder, TemporaryTermBuffer, Term, TermBuilder, TermError,
    TermKind, global_atoms,
};
use std::mem::MaybeUninit;

#[path = "proc/raw.rs"]
mod process_info_raw;
use arinsal_alloc::typed::AllocBlock;

/// The BIF body returns `THE_NON_VALUE` with `freason = BADARG`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
fn badarg() -> VmError {
    VmError::Freason(arinsal_term::exc::EXC_BADARG)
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

pub(crate) fn make_list(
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
        return Term::make_small(value as i64);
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
pub(crate) const ERTS_PI_FLAG_NEED_MSGQ: i32 = 1 << 3;
const ERTS_PI_FLAG_FORCE_SIG_SEND: i32 = 1 << 4;
const ERTS_PI_FLAG_REQUEST_FOR_OTHER: i32 = 1 << 5;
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

    let is_atom = item.as_atom().is_some();
    if is_atom || tuple2(item).is_some() {
        let mut extra = Term::NON_VALUE;
        let index = info_arg_index(item, &mut extra);
        if index < 0 {
            return Err(badarg());
        }
        let arg = PI_ARGS[index as usize];
        process_info_raw::pi_store_item(*item_ix, 0, index);
        *len = 1;
        *locks = arg.locks;
        *reserve_size = 3 + arg.reserve_size;
        *flags = arg.flags | ERTS_PI_FLAG_SINGELTON;
        if !is_atom {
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
#[inline]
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

/// Read `ERTS_PSFLGS_GET_USR_PRIO(p->state)` for the process.
pub(crate) fn user_priority(process: &Process) -> Priority {
    let state = process
        .heap
        .abi
        .state
        .load(std::sync::atomic::Ordering::Relaxed);
    Priority::from_index(arinsal_sched::psflg::usr_prio(state) as u8)
}

/// The `am_*` result for a process's user priority.
// Port of erts/emulator/beam/erl_process.c (erts_get_process_priority), OTP-29.1.1.
pub(crate) fn priority_term(priority: Priority) -> Term {
    use arinsal_term::atoms;
    Term::atom(match priority {
        Priority::Max => atoms::MAX,
        Priority::High => atoms::HIGH,
        Priority::Normal => atoms::NORMAL,
        Priority::Low => atoms::LOW,
    })
}

/// `process_info_bif` around `erts_process_info`: `erts_factory_proc_init(&hfact, c_p)`,
/// the items, then `erts_factory_close`.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_bif), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn process_info(
    src: InfoSource<'_>,
    process: &mut Process,
    item_ix: *const i32,
    item_extra: *const Term,
    len: usize,
    flags: i32,
    locks: u8,
    reserve_size: usize,
    charge: bool,
) -> Result<Term, VmError> {
    let mut factory = HeapFactory::proc_init(&mut process.heap);
    let mut reds = 0;
    let result = process_info_with_factory(
        &mut factory,
        src,
        process,
        item_ix,
        item_extra,
        len,
        flags,
        locks,
        reserve_size,
        &mut reds,
    );
    factory.close(&mut process.heap);
    if charge {
        charge_info_reductions(process, reds);
    }
    result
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
    item_ix: *const i32,
    item_extra: *const Term,
    len: usize,
    flags: i32,
    locks: u8,
    reserve_size: usize,
    info_reds: &mut i32,
) -> Result<Term, VmError> {
    let mut msgq_len = -1;
    let mut reserve = reserve_size;
    if flags & ERTS_PI_FLAG_SINGELTON != 0 {
        let extra = process_info_extra(factory, process, item_extra, 0, flags, &mut reserve)?;
        return process_info_aux(
            factory,
            src,
            process,
            process_info_raw::pi_item(item_ix, 0),
            extra,
            locks,
            &mut msgq_len,
            flags,
            &mut reserve,
            info_reds,
        );
    }

    // `part_res` is indexed by the process-info argument index, like erts' ERTS_PI_ARGS array.
    let mut part_res = [Term::NON_VALUE; PROCESS_INFO_ARG_COUNT];
    if flags & ERTS_PI_FLAG_WANT_MSGS != 0 {
        part_res[4] = process_info_aux(
            factory,
            src,
            process,
            4,
            Term::NON_VALUE,
            locks,
            &mut msgq_len,
            flags,
            &mut reserve,
            info_reds,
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
            index,
            Term::NON_VALUE,
            locks,
            &mut msgq_len,
            flags,
            &mut reserve,
            info_reds,
        )?;
    }

    let mut result = Term::NIL;
    for item in (0..len).rev() {
        let index = process_info_raw::pi_item(item_ix, item);
        let pair = if index == 38 {
            let extra =
                process_info_extra(factory, process, item_extra, item, flags, &mut reserve)?;
            process_info_aux(
                factory,
                src,
                process,
                index,
                extra,
                locks,
                &mut msgq_len,
                flags,
                &mut reserve,
                info_reds,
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
    Ok(result)
}

// Port of erts/emulator/beam/erl_bif_info.c (erts_process_info), OTP-29.1.1.
fn process_info_extra(
    factory: &mut HeapFactory,
    process: &mut Process,
    item_extra: *const Term,
    index: usize,
    flags: i32,
    reserve: &mut usize,
) -> Result<Term, VmError> {
    let extra = process_info_raw::pi_extra(item_extra, index);
    if flags & ERTS_PI_FLAG_REQUEST_FOR_OTHER != 0 && extra.is_pointer() {
        let words = arinsal_term::size_object(extra);
        info_unreserve(reserve, words);
        info_produce(factory, process, *reserve, words, |block| {
            block.copy_struct(extra, words)
        })
        .map_err(process_info_term_error)
    } else {
        Ok(extra)
    }
}

/// The process `process_info_aux` reads (`rp` in erts). The result is always built on the
/// caller, whose heap is the factory (`hfact`); `Caller` is the case `rp == c_p`.
/// `CallerForOther` is `rp == c_p` answering another process's request signal: erts sets
/// `ERTS_PI_FLAG_REQUEST_FOR_OTHER` on the request (erl_bif_info.c:1483, `send_signal`).
#[derive(Clone, Copy)]
enum InfoSource<'a> {
    Caller,
    CallerForOther(&'a RunCtx<'a, Process>),
    Other(&'a Process),
}

impl<'a> InfoSource<'a> {
    /// The source for reading, given the caller.
    fn read<'b>(self, caller: &'b Process) -> &'b Process
    where
        'a: 'b,
    {
        match self {
            InfoSource::Caller | InfoSource::CallerForOther(_) => caller,
            InfoSource::Other(rp) => rp,
        }
    }

    /// Read `rp->common.id` for the items that need a process identifier.
    fn pid(self, caller: &Process) -> Pid {
        Pid::from_internal(arinsal_term::raw::term_from_bits(
            self.read(caller).heap.abi.self_pid,
        ))
    }
}

/// Items another process answers from its state while its signal queues are empty, without a
/// request signal. erts sends a request for items flagged `ERTS_PI_FLAG_FORCE_SIG_SEND`
/// (`pi_args` in erl_bif_info.c:813-855).
fn remote_readable_ix(item_ix: usize) -> bool {
    item_ix < PI_ARGS.len() && pi_ix2flags(item_ix) & ERTS_PI_FLAG_FORCE_SIG_SEND == 0
}

/// One indexed item of `process_info`, including its key/value tuple.
// Port of erts/emulator/beam/erl_bif_info.c:1555-2330 (process_info_aux), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn process_info_aux(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    process: &mut Process,
    item_ix: usize,
    extra: Term,
    locks: u8,
    msgq_len: &mut isize,
    flags: i32,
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
        let words = if flags & ERTS_PI_FLAG_REQUEST_FOR_OTHER != 0 && value.is_pointer() {
            arinsal_term::size_object(value)
        } else {
            0
        };
        let (tuple_key, value) = info_produce(factory, process, *reserve, words + 3, |block| {
            let value = if words == 0 {
                value
            } else {
                block.copy_struct(value, words)?
            };
            Ok((block.tuple2(PI_ARGS[9].atom, extra), value))
        })
        .map_err(process_info_term_error)?;
        info_unreserve(reserve, 3);
        return Ok(info_produce(factory, process, *reserve, 3, |block| {
            block.tuple2(tuple_key, value)
        }));
    }
    // Port of erts/emulator/beam/erl_bif_info.c:1622 (`switch (item_ix)`), OTP-29.1.1.
    let value = match item_ix {
        // Port of erts/emulator/beam/erl_bif_info.c:1742 (process_info_aux), OTP-29.1.1.
        5 => {
            let mut len = *msgq_len;
            if len < 0 {
                len = src.read(process).heap.abi.sig_qs.mq_len;
            }
            debug_assert!(len >= 0);
            info_uint(factory, process, *reserve, len as usize)
        }
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:6794 (messages process info), OTP-29.1.1.
        // Port of erts/emulator/beam/erl_bif_info.c:1692 (ERTS_PI_IX_MESSAGES), OTP-29.1.1.
        4 => process_info_item_messages(factory, process, msgq_len, flags, reserve, info_reds)?,
        // Port of erts/emulator/beam/erl_bif_info.c:1964 (ERTS_PI_IX_DICTIONARY), OTP-29.1.1.
        9 => process_info_item_dictionary(factory, process, *reserve, info_reds)?,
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
            // ERTS_PI_FLAG_FORCE_SIG_SEND: read in the context of `rp` itself, which may cache
            // the decode size of its undecoded messages.
            debug_assert!(!matches!(src, InfoSource::Other(_)));
            let rp = &mut *process;
            let mut value = rp.heap.total_heap_size_words();
            // Port of erts/emulator/beam/erl_bif_info.c:2021-2044, OTP-29.1.1.
            if rp.message_queue_data() == crate::process::MessageQueueData::OnHeap {
                let runtime = rp.runtime;
                value = value.saturating_add(rp.inbox.attached_message_words(runtime));
                *info_reds = info_reds.saturating_add((rp.heap.abi.sig_qs.mq_len / 4) as i32);
            }
            info_uint(factory, process, *reserve, value)
        }
        13 => Term::small(src.read(process).observed_stack_words() as i64).ok_or_else(badarg)?,
        // Port of erts/emulator/beam/erl_bif_info.c:2060 (ERTS_PI_IX_MEMORY), OTP-29.1.1.
        14 => {
            let rp = src.read(process);
            let size = crate::erl_process_dump::erts_process_memory(rp);
            *info_reds = info_reds.saturating_add((rp.heap.abi.sig_qs.mq_len / 4) as i32);
            info_uint(factory, process, *reserve, size)
        }
        17 => {
            // Port of erts/emulator/beam/beam_common.c:2394 (`erts_current_reductions`)
            // and erl_bif_info.c:2115, OTP-29.1.1: the caller itself adds `REDS_IN - FCALLS`
            // of the running slice, which the context switch has not folded into `reds` yet.
            let rp = src.read(process);
            let inflight = if matches!(src, InfoSource::Caller | InfoSource::CallerForOther(_)) {
                // `- virtual_reds`: what ERTS_VBUMP_REDS took is not the process's own work.
                u64::try_from(
                    rp.reds_in()
                        .saturating_sub(rp.heap.abi.fcalls)
                        .saturating_sub(i32::try_from(rp.sched_virtual_reds()).unwrap_or(i32::MAX)),
                )
                .unwrap_or(0)
            } else {
                0
            };
            Term::small(
                rp.heap
                    .abi
                    .reds
                    .saturating_add(inflight)
                    .min(i64::MAX as u64) as i64,
            )
            .ok_or_else(badarg)?
        }
        3 => {
            let rp = src.read(process);
            let runtime = rp.runtime;
            let pid = src.pid(process);
            match src {
                // Port of erts/emulator/beam/erl_process.c:9304 (erts_process_state2status),
                // OTP-29.1.1: another process is classified from its state word.
                InfoSource::Other(_) => crate::atom_cache::put(runtime.remote_status(pid)),
                InfoSource::Caller | InfoSource::CallerForOther(_)
                    if runtime.suspend_active(pid) =>
                {
                    crate::atom_cache::put(runtime.remote_status(pid))
                }
                InfoSource::CallerForOther(ctx) => request_status(ctx),
                InfoSource::Caller => Term::atom(arinsal_term::atoms::RUNNING),
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2107 (ERTS_PI_IX_GROUP_LEADER).
        16 => {
            let leader = src.read(process).heap.abi.group_leader;
            if leader.is_immed() {
                leader
            } else {
                let words = arinsal_term::size_object(leader);
                info_produce(factory, process, *reserve, words, |block| {
                    block.copy_struct(leader, words)
                })
                .map_err(process_info_term_error)?
            }
        }
        6 => process_info_item_links(factory, process, reserve, info_reds)?,
        7 => process_info_item_monitors(factory, process, reserve, src.pid(process), info_reds)?,
        8 => {
            process_info_item_monitored_by(factory, process, reserve, src.pid(process), info_reds)?
        }
        // The queue mode is the process's own (erts p->sig_qs.flags FS_OFF_HEAP_MSGQ).
        32 => src.read(process).message_queue_data().to_term(),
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
        11 => crate::proc_create::raw::erts_psd_get_term(
            &src.read(process).psd,
            crate::proc_create::raw::ERTS_PSD_ERROR_HANDLER,
        )
        .unwrap_or_else(|| Term::atom(arinsal_term::atoms::ERROR_HANDLER)),
        18 => priority_term(user_priority(src.read(process))),
        23 => process_info_item_backtrace(factory, process, *reserve)?,
        20 => process_info_item_binary(factory, process, *reserve, false),
        // Port of erts/emulator/beam/beam_common.c (catchlevel), OTP-29.1.1.
        22 => Term::make_small(src.read(process).heap.abi.catches as i64),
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
            // erl_bif_info.c (ERTS_PI_IX_SEQUENTIAL_TRACE_TOKEN): `copy_struct` of
            // `SEQ_TRACE_TOKEN(rp)`.
            let token = crate::seq_trace::token_of(src.read(process));
            let words = arinsal_term::size_object(token);
            info_produce(factory, process, *reserve, words, |block| {
                arinsal_term::copy_struct(token, block.heap_alloc(), words)
            })
            .map_err(process_info_term_error)?
        }
        26 => suspending_term(factory, process, reserve)?,
        19 => Term::small(crate::trace::flags(src.read(process), src.pid(process)) as i64).unwrap(),
        0 => process_info_item_registered_name(src.read(process), src.pid(process))?,
        35 => {
            Term::small(i64::from(src.read(process).heap.fullsweep_after())).ok_or_else(badarg)?
        }
        27 => {
            // Port of erts/emulator/beam/erl_process.h (`p->min_heap_size`), OTP-29.1.1.
            Term::small(src.read(process).heap.min_heap_size_words() as i64).ok_or_else(badarg)?
        }
        28 => Term::small(src.read(process).heap.min_bin_vheap_size() as i64).ok_or_else(badarg)?,
        29 => {
            let limit = src.read(process).max_heap();
            max_heap_map_factory(factory, process, limit)?
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2256 (ERTS_PI_IX_PARENT), OTP-29.1.1.
        36 => {
            let rp = src.read(process);
            match (rp.parent, rp.parent_external.clone()) {
                (Some(parent), _) => parent
                    .to_term()
                    .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED)),
                (None, Some(external)) => info_owned_term(factory, process, reserve, &external)?,
                (None, None) => Term::atom(arinsal_term::atoms::UNDEFINED),
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2274-2283 (ERTS_PI_IX_MAGIC_REF), OTP-29.1.1.
        34 => {
            *info_reds = info_reds.saturating_add(10);
            process_info_item_binary(factory, process, 0, true)
        }
        39 => process_info_item_label(factory, process, flags, *reserve)?,
        40 => process_info_item_priority_messages(src.read(process))?,
        _ => return Err(badarg()),
    };
    if item_ix == 0 && value == Term::NIL && flags & ERTS_PI_FLAG_ALWAYS_WRAP == 0 {
        return Ok(Term::NIL);
    }
    // Port of erts/emulator/beam/erl_bif_info.c:2329-2334 (`pi_ix2arg` then TUPLE2), OTP-29.1.1.
    info_unreserve(reserve, 3);
    Ok(factory.produce_tuple2(&mut process.heap, *reserve, key, value))
}

#[inline(never)]
// Port of erts/emulator/beam/erl_bif_info.c:1689 (ERTS_PI_IX_MESSAGES), OTP-29.1.1.
fn process_info_item_messages(
    factory: &mut HeapFactory,
    process: &mut Process,
    msgq_len: &mut isize,
    flags: i32,
    reserve: &mut usize,
    info_reds: &mut i32,
) -> Result<Term, VmError> {
    let sensitive = process
        .self_pid()
        .is_some_and(|pid| crate::trace::is_sensitive(process, pid));
    if process.heap.abi.sig_qs.mq_len == 0 || sensitive {
        *msgq_len = 0;
        return Ok(Term::NIL);
    }
    let info_on_self = flags & ERTS_PI_FLAG_REQUEST_FOR_OTHER == 0;
    let self_on_heap =
        info_on_self && process.message_queue_data() == crate::process::MessageQueueData::OnHeap;
    let (mut messages, heap_need) = process
        .inbox
        .prep_msgq_for_inspection(process.runtime, self_on_heap);
    *msgq_len = messages.len() as isize;
    *reserve += heap_need + messages.len() * 2;
    *info_reds = info_reds.saturating_add((messages.len() / 4) as i32);
    let mut result = Term::NIL;
    for (message, copy_words) in messages.iter().rev() {
        let words = copy_words + 2;
        info_unreserve(reserve, words);
        result = info_produce(factory, process, *reserve, words, |block| {
            let copied = if copy_words == 0 {
                message
            } else {
                block.copy_struct(message, copy_words)?
            };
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
    reserve: usize,
    info_reds: &mut i32,
) -> Result<Term, VmError> {
    let sensitive = process
        .self_pid()
        .is_some_and(|pid| crate::trace::is_sensitive(process, pid));
    let Some(dictionary) = process.dictionary.as_ref().filter(|_| !sensitive) else {
        return Ok(Term::NIL);
    };
    let result = super::erl_process_dict::erts_dictionary_copy(
        factory,
        &mut process.heap,
        dictionary,
        reserve,
    )
    .map_err(process_info_term_error)?;
    *info_reds = info_reds.saturating_add((dictionary.len() / 4) as i32);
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
        let entity = Some(node.other());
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
            let entity = block
                .copy_struct(pid, 4)
                .expect("an external PID occupies four heap words");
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
                Some(Object::Term(monitor.other()))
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
                Term::atom(name),
                crate::atom_cache::put(crate::node_tables::this_node().0),
            )),
            Some(crate::proc_create::OriginMonitor::Port {
                port_id: Some(id), ..
            }) => Some(Object::Term(id)),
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
        ExternalPid(Term),
        Magic(arinsal_term::MagicBin),
    }
    let mut items = process
        .lt_monitors
        .iter()
        .filter_map(|monitor| match monitor.kind() {
            crate::monitor_link::node_type::MONITOR_SUSPEND => None,
            crate::monitor_link::node_type::MONITOR_RESOURCE => {
                arinsal_nif::monitored_resource_ref(monitor).map(Item::Magic)
            }
            _ => Some(Item::Term(monitor.other())),
        })
        .collect::<Vec<_>>();
    for monitor in process
        .monitors
        .iter()
        .filter(|monitor| monitor.is_target())
    {
        match monitor.info().external_origin() {
            Some(origin) => {
                items.push(Item::ExternalPid(origin.watcher()));
            }
            None => {
                if let Some(pid) = Some(monitor.other()) {
                    items.push(Item::Term(pid));
                }
            }
        }
    }
    items.reverse();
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
                Item::ExternalPid(pid) => block.copy_struct(*pid, 4)?,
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
    magic: bool,
) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c (ERTS_PI_IX_BINARY, ERTS_PI_IX_MAGIC_REF),
    // OTP-29.1.1.
    let words = process.heap.process_info_bin_list_words(magic);
    info_produce(factory, process, reserve, words, |block| {
        block.heap_alloc().build_process_info_bin_list(magic)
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
    let initial = src.read(process).initial_mfa().ok_or_else(badarg)?;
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
    let stored = rp.max_heap();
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
            InfoSource::Caller | InfoSource::CallerForOther(_) => block.heap_alloc().process_heap(),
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
        let runtime = process.runtime;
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
// Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, ERTS_PI_IX_LABEL), OTP-29.1.1.
fn process_info_item_label(
    factory: &mut HeapFactory,
    process: &mut Process,
    flags: i32,
    reserve: usize,
) -> Result<Term, VmError> {
    let label_key = Term::atom(arinsal_term::atoms::DOLLARPROCESSLABEL);
    let label = process
        .dictionary
        .as_ref()
        .and_then(|dictionary| dictionary.get(label_key))
        .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED));
    let words = if flags & ERTS_PI_FLAG_REQUEST_FOR_OTHER != 0 && label.is_pointer() {
        arinsal_term::size_object(label)
    } else {
        0
    };
    info_produce(factory, process, reserve, words, |block| {
        if words == 0 {
            Ok(label)
        } else {
            block.copy_struct(label, words)
        }
    })
    .map_err(process_info_term_error)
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
    let dirty_continuation =
        crate::erl_nfunc_sched::trampoline_mfa(&process.psd, process.heap.abi.i as usize);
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
        let Some(word) = process.stack_get(index) else {
            continue;
        };
        let raw = word.tagged_word() as usize;
        let native_return = arinsal_term::is_cp(raw as u64);
        // Port of erts/emulator/beam/erl_process.c:14938-14953
        // (erts_internal_fun_description_from_pc), OTP-29.1.1: `beam_normal_exit` is the
        // return address of a process's first call.
        let normal_exit = raw == crate::beam_jit_main::beam_normal_exit();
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
    Ok(process.runtime.scheduler()?.lookup(pid))
}

/// Charge the reductions of one `process_info` call (erl_bif_info.c:1601 and :1424, BUMP_REDS),
/// after its values are built, so this call's bump is visible to the next `process_info`.
// FCALLS is the live counter from native code and from the executor alike (`fold_fcalls`).
fn charge_info_reductions(process: &mut Process, info_reds: i32) {
    process.heap.abi.fcalls = (process.heap.abi.fcalls - info_reds.min(i32::MAX / 2)).max(0);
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
    let caller_is_target = target.tagged_word() == process.heap.abi.self_pid;
    if caller_is_target {
        match Process::pi_maybe_flush_signals(process)? {
            crate::process::FlushSignals::Done => {}
            crate::process::FlushSignals::Yield => {
                use crate::bif_table::{BIF_ERLANG_PROCESS_INFO_1, BIF_ERLANG_PROCESS_INFO_2};
                return Err(match item {
                    None => {
                        super::bif::erts_bif_yield(process, BIF_ERLANG_PROCESS_INFO_1, &[target])
                    }
                    Some(item) => super::bif::erts_bif_yield(
                        process,
                        BIF_ERLANG_PROCESS_INFO_2,
                        &[target, item],
                    ),
                });
            }
            crate::process::FlushSignals::Exiting => {
                return Ok(Process::erts_bif_exited(process));
            }
        }
        locks |= ERTS_PROC_LOCK_MAIN;
        let result = process_info(
            InfoSource::Caller,
            process,
            item_ix,
            item_extra,
            len,
            flags,
            locks,
            reserve_size,
            true,
        )?;
        // Port of erl_bif_info.c:1426-1437 (process_info_bif): read the process word after
        // closing the factory and charging reductions. Wait for an exiting process through
        // the signal path below.
        let state = process
            .heap
            .abi
            .state
            .load(std::sync::atomic::Ordering::Acquire);
        if state & (arinsal_sched::psflg::EXITING | arinsal_sched::psflg::FREE) == 0 {
            return Ok(result);
        }
        if state & arinsal_sched::psflg::FREE != 0 {
            return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
        }
    }
    let readable = !caller_is_target && flags & ERTS_PI_FLAG_FORCE_SIG_SEND == 0;
    let pid = Pid::from_term(target).ok_or_else(badarg)?;
    // erts publishes no pending signal before the sig-free try-lock
    // (erl_bif_info.c:1381-1417); a held monitor goes out with the next signal to its target.
    if readable {
        let runtime = process.runtime;
        let scheduler = runtime.scheduler()?;
        let read = scheduler.erts_try_lock_sig_free_proc(
            pid,
            arinsal_sched::psflg::RUNNING,
            |target| target.sig_cont().is_empty(),
            |target, state| {
                if state & arinsal_sched::psflg::EXITING != 0 {
                    return None;
                }
                Some(process_info(
                    InfoSource::Other(target),
                    process,
                    item_ix,
                    item_extra,
                    len,
                    flags,
                    locks,
                    reserve_size,
                    true,
                ))
            },
        );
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
    // Port of erts/emulator/beam/erl_bif_info.c:1491-1500 (erts_proc_sig_send_process_info_request,
    // then ERTS_BIF_PREP_TRAP1(erts_await_result, ref)), OTP-29.1.1.
    let id = process.next_ref();
    let reference = crate::signals::reference(process, id);
    crate::proc_create::raw::fetch_signals(process);
    process.msgq_set_save_end();
    let requester = process.self_pid().expect("running process");
    let signal = process_info_raw::with_pi_args(item_ix, item_extra, len, |items, extras| {
        Signal::ProcessInfo(arinsal_sched::ProcessInfoRequest::new(
            requester,
            reference,
            items,
            extras,
            flags | ERTS_PI_FLAG_REQUEST_FOR_OTHER,
            reserve_size,
        ))
    });
    arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        let probe = process
            .signal_probe()
            .copied()
            .expect("a running process has its signal probe");
        esdp.with_c_p(&probe, process, |process, ctx| {
            match ctx.signal(pid, signal) {
                Ok(()) => {
                    crate::signals::maybe_elevate_sig_handling_prio(process, ctx.esdp(), pid, None);
                    Err(VmError::TrapExport(crate::ExportTrap::new(
                        crate::natives::sys::await_result_export(),
                        vec![reference],
                    )))
                }
                Err(error) => {
                    process.msgq_set_save_first();
                    match error.error() {
                        arinsal_sched::Error::NoProcess => {
                            Ok(Term::atom(arinsal_term::atoms::UNDEFINED))
                        }
                        arinsal_sched::Error::Capacity => {
                            Err(VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))
                        }
                    }
                }
            }
        })
    })
    .unwrap_or_else(|| Err(VmError::Unsupported("process_info scheduler data".into())))
}

/// Answer a `process_info` request signal on the target.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5312 (handle_process_info), OTP-29.1.1.
pub(crate) fn handle_process_info(
    process: &mut Process,
    ctx: &RunCtx<'_, Process>,
    request: arinsal_sched::ProcessInfoRequest,
) -> i32 {
    let mut reds = 0;
    let esdp = ctx.esdp();
    let from = ctx.pid();
    arinsal_sched::erts_proc_lookup(esdp, request.requester(), |recipient| {
        // `mp = erts_alloc_message(0, NULL)`.
        let mut node = arinsal_sched::erts_alloc_message(0);
        node.set_from(from.into());
        let reserve_size = 6 + request.reserve_size();
        let mut factory = HeapFactory::selfcontained_message_init(reserve_size);
        let items = request.items();
        let item_extra = request.extras().map_or(std::ptr::null(), <[Term]>::as_ptr);
        let info = process_info_with_factory(
            &mut factory,
            InfoSource::CallerForOther(ctx),
            process,
            items.as_ptr(),
            item_extra,
            items.len(),
            request.flags(),
            ERTS_PROC_LOCK_MAIN,
            reserve_size,
            &mut reds,
        )
        .expect("validated process_info request");
        let mut reply = info_produce(&mut factory, process, 0, 6, |block| {
            let reference = block
                .copy_struct(request.reference(), 3)
                .expect("ordinary reference fits in its reservation");
            block.tuple2(reference, info)
        });
        let fragment = factory.trim_and_close(&mut reply);
        // `ERL_MESSAGE_TERM(mp) = reply`, `mp->data.heap_frag = hfrag`
        // (erl_proc_sig_queue.c, handle_process_info).
        let message = node.message_words_mut();
        message.term = reply;
        message.data = Some(arinsal_term::message::MessageData::heap_frag(fragment));
        let _ = arinsal_sched::erts_queue_proc_message(esdp, recipient.proc_ref(), node);
    });
    reds.min(i32::MAX / 8) * 4 + 8
}

// Port of erts/emulator/beam/erl_bif_info.c:1658-1686 (ERTS_PI_IX_STATUS), OTP-29.1.1.
fn request_status(ctx: &RunCtx<'_, Process>) -> Term {
    use arinsal_sched::psflg;
    use arinsal_term::atoms;

    let state = ctx.proc_state().load(std::sync::atomic::Ordering::Relaxed);
    let status = if ctx.dirty_running() {
        atoms::RUNNING
    } else if ctx.dirty_queued() {
        atoms::RUNNABLE
    } else if state & psflg::RUNNING_SYS != 0
        && state & (psflg::ACTIVE | psflg::SIG_Q | psflg::NMSG_SIG_IN_Q) == 0
        && (state & psflg::SYS_TASKS == 0 || !erts_have_non_prio_elev_sys_tasks(ctx))
    {
        // The final process-info request clears SIG_Q before this read. Plain
        // messages still in the middle queue do not make this process runnable.
        atoms::WAITING
    } else {
        atoms::RUNNING
    };
    Term::atom(status)
}

// Port of erts/emulator/beam/erl_process.c:7169 (erts_have_non_prio_elev_sys_tasks), OTP-29.1.1.
fn erts_have_non_prio_elev_sys_tasks(ctx: &RunCtx<'_, Process>) -> bool {
    let tasks = ctx.lock_sys_task_qs();
    tasks.sys_task_qs.as_ref().is_some_and(|queues| {
        let mut qmask = queues.qmask();
        while qmask != 0 {
            let prio = qmask.trailing_zeros() as usize;
            if queues
                .queue(prio)
                .any(|task| !matches!(task.op, crate::signals::RemoteOp::PrioSig { .. }))
            {
                return true;
            }
            qmask &= !(1 << prio);
        }
        false
    })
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
        flag: Message::copy_term(flag),
        value: Message::copy_term(value),
    };
    match crate::process::erts_proc_sig_send_rpc_request(
        process,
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
        save_calls_flag(process, value)
    } else {
        Term::atom(arinsal_term::atoms::BADARG)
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
    match crate::process::erts_proc_sig_send_rpc_request(process, pid, true, process_display, None)?
    {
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
pub(crate) fn save_calls_flag(process: &mut Process, value: Term) -> Term {
    // `process_flag_aux` sets this before validating `save_calls`; process_flag/2 then raises
    // BADARG with the value as error_info.
    process.heap.abi.exc.fvalue = crate::native_hooks::raw(Term::atom(arinsal_term::atoms::NONE));
    let Some(n) = value.as_small().filter(|n| (0..=10_000).contains(n)) else {
        return Term::atom(arinsal_term::atoms::BADARG);
    };
    let old = crate::trace::set_save_calls(process, n as usize);
    Term::make_small(old as i64)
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
        crate::signals::maybe_elevate_sig_handling_prio(process, ctx.esdp(), target_pid, None);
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
        let reference = crate::signals::reference(process, id);
        crate::proc_create::raw::fetch_signals(process);
        process.msgq_set_save_end();
        Some(reference)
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
        if crate::suspend::send_sync_suspend(
            process,
            me,
            target_pid,
            tag,
            default,
            reference.is_none(),
        )? {
            requested = Some(target_pid);
        }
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
    let defaults = crate::natives::sys::system_max_heap(process.runtime());
    let Ok(limit) = parse_max_heap_from(value, defaults) else {
        return Ok(crate::natives::bif::erts_bif_prep_error(
            process,
            arinsal_term::exc::EXC_BADARG,
        ));
    };
    // The floor is the process's own min_heap_size (erts p->min_heap_size).
    let floor = process.heap.min_heap_size_words() as u64;
    if limit.size != 0 && limit.size < floor {
        return Ok(crate::natives::bif::erts_bif_prep_error(
            process,
            arinsal_term::exc::EXC_BADARG,
        ));
    }
    let previous = process.max_heap();
    let mut factory = HeapFactory::proc_init(&mut process.heap);
    let previous = max_heap_map_factory(&mut factory, process, previous);
    factory.close(&mut process.heap);
    let previous = previous?;
    process.set_max_heap(limit);
    Ok(previous)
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

/// Parse a `max_heap_size` value; keys absent from a map keep `base`'s settings.
// Port of erts/emulator/beam/erl_gc.c (`erts_max_heap_size`), OTP-29.1.1.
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
    let size = arinsal_maps::get(value, Term::atom(arinsal_term::atoms::SIZE))
        .map_err(|_| ())?
        .ok_or(())?;
    let size = size.as_small().filter(|size| *size >= 0).ok_or(())?;
    limit.size = size as u64;
    let boolean = |key: &str| -> Result<Option<bool>, ()> {
        match arinsal_maps::get(value, crate::atom_cache::put(key)).map_err(|_| ())? {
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
    let rows = crate::suspend::suspending_of(process);
    let extra = rows.len().checked_mul(6).ok_or_else(badarg)?;
    *reserve = reserve.checked_add(extra).ok_or_else(badarg)?;
    let mut result = Term::NIL;
    for (target, active, outstanding) in rows {
        let target = target.to_term().unwrap_or(Term::NIL);
        let active = Term::small(active as i64).ok_or_else(badarg)?;
        let outstanding = Term::small(outstanding as i64).ok_or_else(badarg)?;
        info_unreserve(reserve, 6);
        result = info_produce(factory, process, *reserve, 6, |block| {
            let tuple = block.tuple3(target, active, outstanding);
            block.cons(tuple, result)
        });
    }
    Ok(result)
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
    let runtime = process.runtime;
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
pub(crate) fn process_dump(process: &mut Process) -> Result<Vec<u8>, VmError> {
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
    let info = process_info(
        InfoSource::Caller,
        process,
        item_ix,
        item_extra,
        len,
        flags,
        locks,
        reserve_size,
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
    let pid = print(
        process
            .self_pid()
            .and_then(Pid::to_term)
            .ok_or_else(badarg)?,
    );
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
    let memory = crate::erl_process_dump::erts_process_memory(process);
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
        let mut process = crate::Process::new(crate::boot::test_runtime());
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

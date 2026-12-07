//! Raw positive StackTrace and ftrace package layout.
// Port of erts/emulator/beam/error.h:222-230 and beam_common.c:880-1055, OTP-29.1.1.

use arinsal_term::{
    ErtsCodeMfa, ProcessHeap, Term, atoms, map1_at, neg_bignum_prefix_at, tuple2_at,
};
use std::ffi::c_void;

#[repr(C)]
struct StackTraceLayout {
    header: u64,
    freason: u64,
    pc: *const c_void,
    current: *const ErtsCodeMfa,
    depth: i32,
    max_depth: i32,
    trace: [usize; 0],
}

pub(crate) const STACKTRACE_TRACE_OFFSET_WORDS: usize =
    std::mem::offset_of!(StackTraceLayout, trace) / std::mem::size_of::<u64>();
const _: () = assert!(STACKTRACE_TRACE_OFFSET_WORDS == 5);

/// The live `struct StackTrace` allocated in the process heap or TMP area.
#[derive(Clone, Copy)]
pub(crate) struct StackTrace(*mut StackTraceLayout);

impl StackTrace {
    /// Read the StackTrace embedded in the runtime-owned ftrace tuple.
    // Port of erts/emulator/beam/beam_common.c:1079-1087 (get_trace_from_exc), OTP-29.1.1.
    pub(crate) fn from_exception(exc: Term) -> Option<Self> {
        if exc == Term::NIL {
            return None;
        }
        let big = exception_word(exc, 1);
        debug_assert_eq!(big & 3, 2);
        let ptr = big.wrapping_sub(2) as *mut StackTraceLayout;
        debug_assert!(matches!(load_word(ptr.cast(), 0) & 63, 0x08 | 0x0c));
        Some(Self(ptr))
    }

    /// A negative header means raise/3 supplied the complete symbolic trace.
    // Port of erts/emulator/beam/beam_common.c:1117-1125 (is_raised_exc), OTP-29.1.1.
    pub(crate) fn is_raised(self) -> bool {
        load_word(self.0.cast(), 0) & 63 == 0x0c
    }

    /// The original exception flags in a saved stacktrace.
    pub(crate) fn freason(self) -> u64 {
        // SAFETY: Both save_stacktrace and raise_3 initialize freason before publishing ftrace.
        unsafe { ptr::addr_of!((*self.0).freason).read() }
    }

    /// The function saved at the point of failure.
    pub(crate) fn current(self) -> *const ErtsCodeMfa {
        // SAFETY: save_stacktrace and raise_3 initialize current before publishing ftrace.
        unsafe { ptr::addr_of!((*self.0).current).read() }
    }

    /// Initialize the bignum header, exception word and depth in the HAlloc block.
    // Port of erts/emulator/beam/beam_common.c:880-893 (save_stacktrace), OTP-29.1.1.
    pub(crate) fn initialize(start: *mut u64, freason: u64, max_depth: usize) -> Self {
        let digits = STACKTRACE_TRACE_OFFSET_WORDS - 1 + max_depth;
        let ptr = start.cast::<StackTraceLayout>();
        // SAFETY: HAlloc reserved `5 + max_depth` aligned words. The C layout stores four
        // fixed digit words after the bignum header and `max_depth` continuation words.
        unsafe {
            ptr::addr_of_mut!((*ptr).header).write(((digits as u64) << 6) | 0x08);
            ptr::addr_of_mut!((*ptr).freason).write(freason);
            ptr::addr_of_mut!((*ptr).depth).write(0);
            ptr::addr_of_mut!((*ptr).max_depth).write(max_depth as i32);
        }
        Self(ptr)
    }

    /// `make_big((Eterm *) s)` when packaging the initialized trace.
    #[inline(always)]
    pub(crate) fn boxed(self) -> Term {
        boxed_term(self.0.cast())
    }

    /// Initialize the fields used by `erts_save_stacktrace` in a TMP `StackTrace` block.
    // Port of erts/emulator/beam/erl_bif_info.c:2428-2437, OTP-29.1.1.
    pub(crate) fn initialize_temporary(
        buffer: &mut crate::raw::tmp::TmpBuf<u64>,
        max_depth: usize,
    ) -> Self {
        let ptr = buffer.as_mut_ptr().cast::<StackTraceLayout>();
        // SAFETY: the caller reserved `5 + max_depth` TMP words, matching
        // `offsetof(StackTrace, trace) + sizeof(ErtsCodePtr) * max_depth`.
        unsafe {
            ptr::addr_of_mut!((*ptr).pc).write(std::ptr::null());
            ptr::addr_of_mut!((*ptr).depth).write(0);
            ptr::addr_of_mut!((*ptr).max_depth).write(max_depth as i32);
        }
        Self(ptr)
    }

    /// Set the PC field in the allocated `StackTrace`.
    #[inline(always)]
    pub(crate) fn set_pc(self, pc: usize) {
        // SAFETY: `self` came from `allocate` and the heap allocation remains live.
        unsafe { ptr::addr_of_mut!((*self.0).pc).write(pc as *const c_void) };
    }

    /// Read the PC seed used by `gather_stacktrace`.
    #[inline(always)]
    pub(crate) fn pc(self) -> usize {
        // SAFETY: `self` came from `allocate` and the field was initialized there.
        unsafe { ptr::addr_of!((*self.0).pc).read() as usize }
    }

    /// Set the current function metadata pointer.
    #[inline(always)]
    pub(crate) fn set_current(self, current: *const ErtsCodeMfa) {
        // SAFETY: `self` came from `allocate` and the heap allocation remains live.
        unsafe { ptr::addr_of_mut!((*self.0).current).write(current) };
    }

    /// The number of saved continuation pointers.
    #[inline(always)]
    pub(crate) fn depth(self) -> usize {
        // SAFETY: `self` came from `allocate` and the field was initialized there.
        unsafe { ptr::addr_of!((*self.0).depth).read() as usize }
    }

    /// The capacity for saved continuation pointers.
    #[inline(always)]
    pub(crate) fn max_depth(self) -> usize {
        // SAFETY: `self` came from `allocate` and the field was initialized there.
        unsafe { ptr::addr_of!((*self.0).max_depth).read() as usize }
    }

    /// The most recent saved continuation pointer.
    #[inline(always)]
    pub(crate) fn trace(self, index: usize) -> usize {
        // SAFETY: callers use an index below the initialized depth in this live allocation.
        unsafe {
            self.0
                .cast::<u64>()
                .add(STACKTRACE_TRACE_OFFSET_WORDS + index)
                .read() as usize
        }
    }

    /// Append one continuation pointer and publish its new depth in the C fields.
    #[inline(always)]
    pub(crate) fn push(self, address: usize) {
        let depth = self.depth();
        debug_assert!(depth < self.max_depth());
        // SAFETY: `depth < max_depth` and allocate reserved every trace slot.
        unsafe {
            self.0
                .cast::<u64>()
                .add(STACKTRACE_TRACE_OFFSET_WORDS + depth)
                .write(address as u64);
            ptr::addr_of_mut!((*self.0).depth).write((depth + 1) as i32);
        }
    }
}

/// Reads the argument term (or explicit trace list) from a saved exception.
// Port of erts/emulator/beam/beam_common.c:1099-1106 (get_args_from_exc), OTP-29.1.1.
pub(crate) fn get_args_from_exc(exc: Term) -> Term {
    crate::native_hooks::from_raw(exception_word(exc, 2))
}

/// Reads error metadata from a saved exception.
// Port of erts/emulator/beam/beam_common.c:1108-1115 (get_error_info_from_exc), OTP-29.1.1.
pub(crate) fn get_error_info_from_exc(exc: Term) -> Term {
    crate::native_hooks::from_raw(exception_word(exc, 3))
}

fn exception_word(exc: Term, index: usize) -> u64 {
    debug_assert_eq!(exc.word() & 3, 2);
    let tuple = exc.word().wrapping_sub(2) as *const u64;
    debug_assert_eq!(load_word(tuple, 0), 3 << 6);
    load_word(tuple, index)
}

/// Allocate a BIF error-info flatmap and its trailing key tuple in one HAlloc.
// Port of erts/emulator/beam/beam_common.c:1000-1012 (save_stacktrace) and
// erl_term.h:1326-1346 (MAP1, MAP2), OTP-29.1.1.
#[inline(always)]
pub(crate) fn format_error_info(
    heap: &mut ProcessHeap,
    format_module: Term,
    cause: Option<Term>,
) -> Term {
    const MAP_HEADER_FLATMAP: u64 = 0x12c;
    let module_key = Term::atom(atoms::MODULE);
    let hp = if let Some(cause) = cause {
        let hp = heap.alloc_halloc(8);
        let keys = tuple2_at(hp.wrapping_add(5), Term::atom(atoms::CAUSE), module_key);
        store_word(hp, 0, MAP_HEADER_FLATMAP);
        store_word(hp, 1, 2);
        store_word(hp, 2, keys.word());
        store_word(hp, 3, cause.word());
        store_word(hp, 4, format_module.word());
        hp
    } else {
        return map1_at(heap.alloc_halloc(6), module_key, format_module);
    };
    boxed_term(hp)
}

/// Write `{StackTrace, Args, ErrorInfo}` into the second HAlloc block.
// Port of erts/emulator/beam/beam_common.c:1036-1052, OTP-29.1.1.
#[inline(always)]
pub(crate) fn package(hp: &mut *mut u64, stack_trace: Term, args: Term, error_info: Term) -> Term {
    let error_info = if error_info.is_non_value() {
        Term::NIL
    } else {
        store_word(*hp, 0, 2 << 6);
        store_word(*hp, 1, Term::atom(arinsal_term::atoms::ERROR_INFO).word());
        store_word(*hp, 2, error_info.word());
        let entry = boxed_term(*hp);
        *hp = (*hp).wrapping_add(3);
        store_word(*hp, 0, entry.word());
        store_word(*hp, 1, Term::NIL.word());
        let list = list_term(*hp);
        *hp = (*hp).wrapping_add(2);
        list
    };

    store_word(*hp, 0, 3 << 6);
    store_word(*hp, 1, stack_trace.word());
    store_word(*hp, 2, args.word());
    store_word(*hp, 3, error_info.word());
    boxed_term(*hp)
}

#[inline(always)]
fn store_word(hp: *mut u64, index: usize, value: u64) {
    // SAFETY: callers reserve the emitted tuple or frame in HAlloc and write only its words.
    unsafe { hp.add(index).write(value) };
}

#[inline(always)]
fn boxed_term(ptr: *mut u64) -> Term {
    crate::native_hooks::from_raw((ptr as u64) | 0x02)
}

#[inline(always)]
fn list_term(ptr: *mut u64) -> Term {
    crate::native_hooks::from_raw((ptr as u64) | 0x01)
}

/// Validate and store the explicit trace used by `raise/3` in one HAlloc block.
// Port of erts/emulator/beam/bif.c:1549-1696 (`raise_3`), OTP-29.1.1.
// This is the raw heap-writing part of the BIF body and runs in its call frame.
#[inline(always)]
pub(crate) fn raise_3_store(heap: &mut ProcessHeap, reason: u64, stacktrace: Term) -> Option<Term> {
    use arinsal_term::raw::{Cons, Tuple};

    let mut list = stacktrace;
    let mut depth: i32 = 0;
    let mut must_copy = false;
    // `stacktrace` and everything reached from it are terms, so erts' `is_list` applies.
    while let Some(cons) = Cons::list_val(list) {
        let Ok(tuple) = Tuple::try_from(cons.head()) else {
            return None;
        };
        let location = match tuple.arity() {
            2 => {
                if tuple.get(0)?.fun_arity().is_some() {
                    must_copy = true;
                    Term::NIL
                } else {
                    return None;
                }
            }
            3 => {
                let first = tuple.get(0)?;
                if first.fun_arity().is_some() {
                    tuple.get(2)?
                } else if first.as_atom().is_some()
                    && tuple.get(1).and_then(Term::as_atom).is_some()
                {
                    must_copy = true;
                    Term::NIL
                } else {
                    return None;
                }
            }
            4 => {
                if !(tuple.get(0).and_then(Term::as_atom).is_some()
                    && tuple.get(1).and_then(Term::as_atom).is_some())
                {
                    return None;
                }
                tuple.get(3)?
            }
            _ => return None,
        };
        if Cons::list_val(location).is_none() && location != Term::NIL {
            return None;
        }
        list = cons.tail();
        depth = depth.wrapping_add(1);
    }
    if list != Term::NIL {
        return None;
    }

    // `erts_backtrace_depth < depth`: at depth 0 one element is still kept, for consistency
    // with the stacktraces generated automatically.
    let backtrace_depth = crate::erl_init::erts_backtrace_depth();
    if backtrace_depth < depth {
        depth = backtrace_depth;
        if depth == 0 {
            depth = 1;
        }
        must_copy = true;
    }
    let cnt;
    if must_copy {
        cnt = depth;
        heap.abi.ftrace = Term::NIL.word();
    } else {
        // No need to copy the stacktrace.
        cnt = 0;
        heap.abi.ftrace = stacktrace.word();
    }
    let mut tail_slot = std::ptr::addr_of_mut!(heap.abi.ftrace);
    let allocation_words = STACKTRACE_TRACE_OFFSET_WORDS + 4 + (2 + 6) * (cnt as usize + 1);
    let mut hp = heap.alloc_halloc(allocation_words);
    let hp_end = hp.wrapping_add(allocation_words);
    let stack = neg_bignum_prefix_at(hp, STACKTRACE_TRACE_OFFSET_WORDS - 1, [reason, 0, 0, 0]);
    hp = hp.wrapping_add(STACKTRACE_TRACE_OFFSET_WORDS);

    if must_copy {
        let mut source = stacktrace.word();
        for _ in 0..depth {
            let source_cell = source.wrapping_sub(1) as *const u64;
            let original = load_word(source_cell, 0);
            let source_tail = load_word(source_cell, 1);
            let tuple = original.wrapping_sub(2) as *const u64;
            let arity = (load_word(tuple, 0) >> 6) as usize;
            let mut frame = original;

            if arity == 2 {
                store_word(hp, 0, 3 << 6);
                store_word(hp, 1, load_word(tuple, 1));
                store_word(hp, 2, load_word(tuple, 2));
                store_word(hp, 3, Term::NIL.word());
                frame = boxed_term(hp).word();
                hp = hp.wrapping_add(4);
            } else if arity == 3
                && crate::native_hooks::from_raw(load_word(tuple, 1))
                    .as_atom()
                    .is_some()
            {
                store_word(hp, 0, 4 << 6);
                store_word(hp, 1, load_word(tuple, 1));
                store_word(hp, 2, load_word(tuple, 2));
                store_word(hp, 3, load_word(tuple, 3));
                store_word(hp, 4, Term::NIL.word());
                frame = boxed_term(hp).word();
                hp = hp.wrapping_add(5);
            }

            store_word(hp, 0, frame);
            store_word(hp, 1, Term::NIL.word());
            store_tail(tail_slot, list_term(hp).word());
            tail_slot = hp.wrapping_add(1);
            hp = hp.wrapping_add(2);
            source = source_tail;
        }
    }

    store_word(hp, 0, 3 << 6);
    store_word(hp, 1, stack.word());
    store_word(hp, 2, heap.abi.ftrace);
    store_word(hp, 3, Term::NIL.word());
    let ftrace = boxed_term(hp);
    hp = hp.wrapping_add(4);
    heap.abi.ftrace = ftrace.word();
    heap.hrelease(hp_end, hp);
    Some(ftrace)
}

#[inline(always)]
fn load_word(base: *const u64, index: usize) -> u64 {
    // SAFETY: callers read initialized words of a live internal ftrace, or cons and tuple
    // words proved initialized by raise_3's validation. HAlloc does not move the heap.
    unsafe { base.add(index).read() }
}

#[inline(always)]
fn store_tail(slot: *mut u64, value: u64) {
    // SAFETY: the slot is initially `ProcessHeap.abi.ftrace`, then a CDR word in an HAlloc cell.
    unsafe { slot.write(value) };
}

use std::ptr;

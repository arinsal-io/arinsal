//! Raw positive StackTrace and ftrace package layout.
// Port of erts/emulator/beam/error.h:222-230 and beam_common.c:880-1055, OTP-29.1.1.

use arinsal_term::{
    ErtsCodeMfa, ProcessHeap, Term, atoms, neg_bignum_prefix_at, release_halloc_tail, tuple2_at,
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
        let hp = heap.alloc_halloc(6);
        let keys = hp.wrapping_add(4);
        store_word(keys, 0, 1 << 6);
        store_word(keys, 1, module_key.word());
        store_word(hp, 0, MAP_HEADER_FLATMAP);
        store_word(hp, 1, 1);
        store_word(hp, 2, boxed_term(keys).word());
        store_word(hp, 3, format_module.word());
        hp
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
pub(crate) fn raise_3_store(heap: &mut ProcessHeap, reason: u64, stacktrace: Term) -> Option<Term> {
    use arinsal_term::raw::{Cons, Tuple};

    let mut list = stacktrace;
    let mut depth = 0usize;
    let mut must_copy = false;
    while let Ok(cons) = Cons::try_from(list) {
        let Ok(tuple) = Tuple::try_from(cons.head()) else {
            return None;
        };
        let location = match tuple.arity() {
            2 => {
                if tuple
                    .get(0)
                    .is_some_and(|term| term.classify() == arinsal_term::TermKind::Fun)
                {
                    must_copy = true;
                    Term::NIL
                } else {
                    return None;
                }
            }
            3 => {
                let first = tuple.get(0)?;
                if first.classify() == arinsal_term::TermKind::Fun {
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
        if !matches!(
            location.classify(),
            arinsal_term::TermKind::List | arinsal_term::TermKind::Nil
        ) {
            return None;
        }
        list = cons.tail();
        depth += 1;
    }
    if list != Term::NIL {
        return None;
    }

    let max_depth = crate::erl_init::erts_backtrace_depth();
    if max_depth < depth {
        depth = max_depth.max(1);
        must_copy = true;
    }
    let copied_depth = if must_copy { depth } else { 0 };
    heap.abi.ftrace = if must_copy {
        Term::NIL.word()
    } else {
        stacktrace.word()
    };
    let mut tail_slot = std::ptr::addr_of_mut!(heap.abi.ftrace);
    let allocation_words = STACKTRACE_TRACE_OFFSET_WORDS + 4 + 8 * (copied_depth + 1);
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
    release_halloc_tail(heap, hp_end, hp);
    Some(ftrace)
}

#[inline(always)]
fn load_word(base: *const u64, index: usize) -> u64 {
    // SAFETY: the validation pass proved these source cons and tuple words initialized, and
    // HAlloc does not move the process heap while this BIF copies them.
    unsafe { base.add(index).read() }
}

#[inline(always)]
fn store_tail(slot: *mut u64, value: u64) {
    // SAFETY: the slot is initially `ProcessHeap.abi.ftrace`, then a CDR word in an HAlloc cell.
    unsafe { slot.write(value) };
}

use std::ptr;

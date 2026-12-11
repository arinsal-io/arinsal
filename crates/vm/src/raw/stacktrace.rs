//! Raw positive StackTrace and ftrace package layout.
// Port of erts/emulator/beam/error.h:222-230 and beam_common.c:880-1055, OTP-29.1.1.

use arinsal_term::raw::Uninit;
use arinsal_term::{ErtsCodeMfa, HeapReservation, ProcessHeap, Term, atoms};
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
        let big = exception_term(exc, 1).word();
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
    pub(crate) fn initialize(hp: Uninit<'_>, freason: u64, max_depth: usize) -> Self {
        let digits = STACKTRACE_TRACE_OFFSET_WORDS - 1 + max_depth;
        let stack = hp.pos_bignum_prefix_at(digits, [freason]);
        let ptr = stack.word().wrapping_sub(2) as *mut StackTraceLayout;
        // SAFETY: HAlloc reserved `5 + max_depth` aligned words. The C layout stores four
        // fixed digit words after the bignum header and `max_depth` continuation words.
        unsafe {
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
    exception_term(exc, 2)
}

/// Reads error metadata from a saved exception.
// Port of erts/emulator/beam/beam_common.c:1108-1115 (get_error_info_from_exc), OTP-29.1.1.
pub(crate) fn get_error_info_from_exc(exc: Term) -> Term {
    exception_term(exc, 3)
}

fn exception_term(exc: Term, index: usize) -> Term {
    debug_assert_eq!(exc.word() & 3, 2);
    let tuple = exc.word().wrapping_sub(2) as *const u64;
    debug_assert_eq!(load_word(tuple, 0), 3 << 6);
    crate::raw::beam_common_ffi::read_term(tuple.cast(), index)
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
    let module_key = Term::atom(atoms::MODULE);
    if let Some(cause) = cause {
        heap.halloc(8)
            .map2_at(Term::atom(atoms::CAUSE), cause, module_key, format_module)
    } else {
        heap.halloc(6).map1_at(module_key, format_module)
    }
}

/// Write `{StackTrace, Args, ErrorInfo}` into the second HAlloc block.
// Port of erts/emulator/beam/beam_common.c:1036-1052, OTP-29.1.1.
#[inline(always)]
pub(crate) fn package(mut hp: Uninit<'_>, stack_trace: Term, args: Term, error_info: Term) -> Term {
    let error_info = if error_info.is_non_value() {
        Term::NIL
    } else {
        let entry = hp
            .take(3)
            .tuple2_at(Term::atom(atoms::ERROR_INFO), error_info);
        hp.take(2).cons_at(entry, Term::NIL)
    };

    hp.tuple3_at(stack_trace, args, error_info)
}

#[inline(always)]
fn boxed_term(ptr: *mut u64) -> Term {
    arinsal_term::raw::make_boxed(ptr)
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
        heap.abi.ftrace = Term::NIL;
    } else {
        // No need to copy the stacktrace.
        cnt = 0;
        heap.abi.ftrace = stacktrace;
    }
    let mut trace = heap.abi.ftrace;
    let mut tail_slot = &raw mut trace;
    let allocation_words = STACKTRACE_TRACE_OFFSET_WORDS + 4 + (2 + 6) * (cnt as usize + 1);
    let mut hp = HeapReservation::new(heap, allocation_words);
    let stack = hp
        .take(STACKTRACE_TRACE_OFFSET_WORDS)
        .neg_bignum_prefix_at(STACKTRACE_TRACE_OFFSET_WORDS - 1, [reason, 0, 0, 0]);

    if must_copy {
        let mut source = stacktrace;
        for _ in 0..depth {
            let source_cell = source.word().wrapping_sub(1) as *const Term;
            let read = crate::raw::beam_common_ffi::read_term;
            let original = read(source_cell, 0);
            let tuple = original.word().wrapping_sub(2) as *const u64;
            let arity = (load_word(tuple, 0) >> 6) as usize;
            let tuple = tuple.cast::<Term>();
            let frame = if arity == 2 {
                hp.take(4)
                    .tuple3_at(read(tuple, 1), read(tuple, 2), Term::NIL)
            } else if arity == 3 && read(tuple, 1).is_atom() {
                hp.take(5)
                    .tuple4_at(read(tuple, 1), read(tuple, 2), read(tuple, 3), Term::NIL)
            } else {
                original
            };
            let cell = hp.take(2).cons_at(frame, Term::NIL);
            store_tail(tail_slot, cell);
            tail_slot = (cell.word().wrapping_sub(1) as *mut Term).wrapping_add(1);
            source = read(source_cell, 1);
        }
    }

    let ftrace = hp.take(4).tuple3_at(stack, trace, Term::NIL);
    hp.finish();
    heap.abi.ftrace = ftrace;
    Some(ftrace)
}

#[inline(always)]
fn load_word(base: *const u64, index: usize) -> u64 {
    // SAFETY: callers read initialized words of a live internal ftrace, or cons and tuple
    // words proved initialized by raise_3's validation. HAlloc does not move the heap.
    unsafe { base.add(index).read() }
}

#[inline(always)]
fn store_tail(slot: *mut Term, value: Term) {
    // SAFETY: the slot is initially the trace root, then a CDR word in an HAlloc cell.
    unsafe { slot.write(value) };
}

use std::ptr;

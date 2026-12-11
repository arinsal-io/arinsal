//! Raw words in the compiled match program.
// Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1.

use super::MatchProg;
use arinsal_alloc::ethread::ethr_install_exit_handler;
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_spec::erl_bif_table::Bif;
use arinsal_term::{HeapAlloc, HeapFactory, MagicBin, ProcessHeap, Term};
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::ethread::{ErtsTsdKey, erts_tsd_get, erts_tsd_key_create, erts_tsd_set};
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};

// Port of erts/emulator/beam/erl_db_util.c (db_match_compile), OTP-29.1.1.
pub(super) fn make_match_program(header: MatchProg, text: &[u64]) -> MagicBin {
    let word_align = std::mem::align_of::<u64>();
    let bytes = std::mem::size_of_val(text);
    let orig_size = arinsal_term::MAGIC_BIN_DATA_OFFSET + std::mem::size_of::<MatchProg>() + bytes;
    let owner = MagicBin::with_uninit_trailing_and_refn(
        header,
        bytes,
        word_align,
        orig_size,
        arinsal_erts_process::unique::next_ref_words(),
    );
    let address = owner
        .trailing_ptr::<MatchProg>(word_align)
        .expect("match program words");
    // SAFETY: the unpublished binary owns this aligned span of bytes, sized for all the text.
    unsafe {
        address
            .cast::<u64>()
            .copy_from_nonoverlapping(text.as_ptr(), text.len())
    };
    owner
}

/// Read a compiled DMC word while `pc` remains in the live program allocation.
#[inline(always)]
pub(super) fn word_at(pc: *const u64) -> u64 {
    // SAFETY: the DMC compiler emits every operand and inline literal before the program ends.
    unsafe { *pc }
}

/// Read an `Eterm` through db_prog_match's `ep` or `esp` cursor.
#[inline(always)]
pub(super) fn term_at(pointer: *const u64) -> Term {
    // SAFETY: `ep` points into a live object or root slot; `esp` points into PamState's stack.
    term(unsafe { *pointer })
}

// Port of erts/emulator/beam/erl_db_util.c (db_prog_match, matchCall2/3), OTP-29.1.1.
#[inline(always)]
pub(super) fn bif_arg_at(pointer: *const u64) -> Term {
    // SAFETY: the compiler pushes all BIF operands onto the live expression stack. Keep
    // the loads word-sized, as in erts: adjacent operands arrive via separate word stores.
    term(unsafe { pointer.read_volatile() })
}

/// Write one expression-stack term.
#[inline(always)]
pub(super) fn write_term(pointer: *mut u64, value: Term) {
    // SAFETY: `esp` points into the stack region sized by the DMC compiler.
    unsafe { *pointer = value.word() };
}

/// Mutably borrow the top expression-stack term.
#[inline(always)]
pub(super) fn term_mut<'a>(pointer: *mut u64) -> &'a mut Term {
    // SAFETY: `esp - 1` is the live top slot; its unique mutable borrow lasts for this operation.
    unsafe { &mut *pointer.cast::<Term>() }
}

/// Save a `const Eterm*` cursor in db_prog_match's pointer stack.
#[inline(always)]
pub(super) fn write_pointer(pointer: *mut u64, value: *const u64) {
    // SAFETY: `sp` points into the stack region sized by the DMC compiler.
    unsafe { *pointer.cast::<*const u64>() = value };
}

/// Restore a cursor from db_prog_match's pointer stack.
#[inline(always)]
pub(super) fn pointer_at(pointer: *const u64) -> *const u64 {
    // SAFETY: `sp - 1` contains a cursor saved by `write_pointer`.
    unsafe { *pointer.cast::<*const u64>() }
}

/// Borrow `n` consecutive expression-stack terms for a heap builder.
#[inline(always)]
pub(super) fn terms<'a>(pointer: *const u64, n: usize) -> &'a [Term] {
    // SAFETY: the DMC stack analysis reserves each live range before it is emitted.
    unsafe { std::slice::from_raw_parts(pointer.cast::<Term>(), n) }
}

/// Reverse `n` terms at the top of db_prog_match's expression stack.
#[inline(always)]
pub(super) fn reverse_terms(pointer: *mut u64, n: usize) {
    // SAFETY: the DMC stack analysis reserves each live range before it is emitted.
    unsafe { std::slice::from_raw_parts_mut(pointer.cast::<Term>(), n).reverse() };
}

// Port of erts/emulator/beam/erl_db_util.c (db_prog_match: matchMkHashMap), OTP-29.1.1.
pub(super) fn match_mk_hashmap(heap: &mut ProcessHeap, pairs: &[[Term; 2]]) -> Term {
    let leaves = heap.alloc_halloc(2 * pairs.len()).cast::<[Term; 2]>();
    let mut random = || arinsal_erts_process::sched_random::erts_sched_local_random(0);
    // SAFETY: the live PAM arguments and the HAlloc block are disjoint. The committed
    // leaf words stay live while the factory allocates the map nodes.
    let leaves = unsafe {
        ptr::copy_nonoverlapping(pairs.as_ptr(), leaves, pairs.len());
        std::slice::from_raw_parts(leaves, pairs.len())
    };
    let mut factory = HeapFactory::proc_init(heap);
    let mut block = factory.open(heap);
    // SAFETY: these leaf conses are now on build_proc's heap (or an attached fragment).
    let map = unsafe { arinsal_term::raw::hashmap_from_array(leaves, &mut block, &mut random) };
    factory.park(block);
    factory.close(heap);

    let n = arinsal_maps::size(map).expect("constructed hashmap");
    if n > 32 {
        return map;
    }

    // Duplicate keys can bring the result below MAP_SMALL_MAP_LIMIT.
    let key_words = n + usize::from(n != 0);
    let mut factory = HeapFactory::proc_init(heap);
    let mut block = factory.open(heap);
    let hp = block.alloc_halloc(key_words + 3 + n);
    let flatmap = hp.wrapping_add(key_words);
    let keys = if n == 0 {
        arinsal_term::global_empty_tuple()
    } else {
        boxed_term(hp)
    };
    // SAFETY: the factory reserved the tuple, flatmap header and values as one block.
    // The iterator reads the live hashmap and yields exactly n pairs.
    unsafe {
        if n != 0 {
            hp.write((n as u64) << 6);
        }
        // MAP_HEADER_FLATMAP, erl_map.h.
        flatmap.write(0x12c);
        flatmap.add(1).write(n as u64);
        flatmap.add(2).write(keys.word());
        for (i, (key, value)) in arinsal_term::hashmap_pairs(map)
            .expect("constructed hashmap")
            .enumerate()
        {
            hp.add(1 + i).write(key.word());
            flatmap.add(3 + i).write(value.word());
        }
    }
    let flatmap = boxed_term(flatmap);
    let unique = arinsal_term::raw::validate_and_sort_flatmap(flatmap);
    debug_assert!(unique);
    factory.park(block);
    factory.close(heap);
    flatmap
}

/// Form the boxed term used by `make_boxed(ep)` after `matchMap`.
#[inline(always)]
pub(super) fn boxed_term(pointer: *const u64) -> Term {
    // SAFETY: matchMap sets `ep` to the validated boxed map object.
    unsafe { Term::from_raw_bits(pointer as u64 | 2) }
}

/// Compare an object with the inline literal at `pc` in a compiled DMC program.
#[inline(always)]
pub(super) fn boxed_words_equal(term: Term, pc: *const u64, words: usize) -> bool {
    // SAFETY: the compiler emits the whole object immediately after the match instruction.
    let literal = unsafe { std::slice::from_raw_parts(pc, words) };
    arinsal_term::raw::boxed_object_words_equal(term, literal)
}

/// Interpret a DMC word emitted from a live term in the program heap.
#[inline(always)]
pub(super) fn term(word: u64) -> Term {
    // SAFETY: DMC stores only tagged terms rooted by the MatchProgram heap.
    unsafe { Term::from_raw_bits(word) }
}

/// The `bif` operand of `matchCall0..3`.
// Port of erts/emulator/beam/erl_db_util.c (db_prog_match matchCall0..3), OTP-29.1.1.
#[inline(always)]
pub(super) fn guard_entry(word: u64) -> Bif {
    crate::bif_table::bif_at(word as usize)
}

/// `(*bif)(build_proc, bif_args, NULL)`: the guard BIF runs on the pseudo process, `build_proc`
/// being `psp`, and returns its term (`THE_NON_VALUE` for `BIF_ERROR`).
// Port of erts/emulator/beam/erl_db_util.c (db_prog_match matchCall0..3), OTP-29.1.1.
#[inline(always)]
pub(super) fn call_bif(bif: Bif, build_proc: &mut ProcessHeap, bif_args: *mut u64) -> Term {
    // `Process.heap` is its first field and `ProcessHeap.abi` the `ProcessHeader` BIFs take.
    let c_p = std::ptr::from_mut(build_proc).cast::<arinsal_term::NativeAbi>();
    crate::native_hooks::from_raw(bif(c_p, bif_args, 0))
}

/// `ERTS_DEFAULT_MS_HEAP_SIZE`: words of the run heap embedded in the pseudo process.
const ERTS_DEFAULT_MS_HEAP_SIZE: usize = 128;

/// `ErtsMatchPseudoProcess`: the empty process a match program builds its terms on (in heap
/// fragments, its heap being NULL) and the run heap holding the program's variables, then its
/// stack (`u.heap`), the embedded `default_heap` unless the program needs more.
// Port of erts/emulator/beam/erl_db_util.c:443-449 (ErtsMatchPseudoProcess), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsMatchPseudoProcess {
    process: crate::Process,
    /// `u.heap` / `u.variables`.
    heap: *mut u64,
    default_heap: [MaybeUninit<u64>; ERTS_DEFAULT_MS_HEAP_SIZE],
}

const _: () = assert!(std::mem::align_of::<ErtsMatchPseudoProcess>() <= 8);

static MATCH_PSEUDO_PROCESS_KEY: InitOnceStatic<ErtsTsdKey> = InitOnceStatic::new();

/// Set up the match pseudo process key before any match program can run.
// Port of erts/emulator/beam/erl_db_util.c:545 (match_pseudo_process_init), OTP-29.1.1.
pub(super) fn match_pseudo_process_init() {
    MATCH_PSEUDO_PROCESS_KEY.init(erts_tsd_key_create("erts_match_pseudo_process_key"));
    ethr_install_exit_handler(destroy_match_pseudo_process);
}

// Port of erts/emulator/beam/erl_db_util.c:532 (destroy_match_pseudo_process), OTP-29.1.1.
fn destroy_match_pseudo_process() {
    let key = *MATCH_PSEUDO_PROCESS_KEY.get();
    if let Some(mpsp) = NonNull::new(erts_tsd_get(key).cast::<ErtsMatchPseudoProcess>()) {
        // SAFETY: this is the exiting thread's pseudo process, and its last match run is over.
        unsafe {
            cleanup_match_pseudo_process(mpsp.as_ptr(), false);
            crate::erl_process::proc_ref::raw::erts_cleanup_empty_process_at(
                &raw mut (*mpsp.as_ptr()).process,
            );
        }
        arinsal_alloc::typed::erts_free(ErtsAlcType::DB_MS_PSDO_PROC, mpsp.cast());
        erts_tsd_set(key, ptr::null_mut());
    }
}

/// `cleanup_match_pseudo_process(mpsp, keep_heap)`: free what the last run built, and unless
/// `keep_heap`, a run heap allocated for a large program.
///
/// # Safety
/// `mpsp` is this thread's live pseudo process and no term built on it is used afterwards.
// Port of erts/emulator/beam/erl_db_util.c:455 (cleanup_match_pseudo_process), OTP-29.1.1.
unsafe fn cleanup_match_pseudo_process(mpsp: *mut ErtsMatchPseudoProcess, keep_heap: bool) {
    // SAFETY: the caller owns `mpsp` on this thread.
    let mpsp = unsafe { &mut *mpsp };
    if mpsp.process.heap.has_mbuf_or_off_heap() {
        mpsp.process.heap.erts_cleanup_empty_process();
    }
    if !keep_heap {
        let default_heap = mpsp.default_heap.as_mut_ptr().cast::<u64>();
        if mpsp.heap != default_heap {
            arinsal_alloc::typed::erts_free(
                ErtsAlcType::DB_MS_RUN_HEAP,
                NonNull::new(mpsp.heap).expect("run heap").cast(),
            );
            mpsp.heap = default_heap;
        } else if cfg!(debug_assertions) {
            mpsp.default_heap.fill(MaybeUninit::new(0xdeadbeefdeadbeef));
        }
    }
}

/// `create_match_pseudo_process()`.
// Port of erts/emulator/beam/erl_db_util.c:487 (create_match_pseudo_process), OTP-29.1.1.
fn create_match_pseudo_process() -> *mut ErtsMatchPseudoProcess {
    let size = std::mem::size_of::<ErtsMatchPseudoProcess>();
    let mpsp = arinsal_alloc::typed::erts_alloc_fnf(ErtsAlcType::DB_MS_PSDO_PROC, size)
        .unwrap_or_else(|_| {
            arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::DB_MS_PSDO_PROC, size)
        })
        .cast::<ErtsMatchPseudoProcess>()
        .as_ptr();
    // SAFETY: the block is sized and word aligned for the struct (asserted above) and private
    // to this thread; the process is set up in place at its final address, then `u.heap` is
    // pointed at the embedded default heap.
    unsafe {
        let slot = &mut *(&raw mut (*mpsp).process).cast::<std::mem::MaybeUninit<crate::Process>>();
        crate::erl_process::proc_ref::raw::erts_init_empty_process_at(slot, |slot| {
            slot.write(crate::Process::write_heap(
                arinsal_term::ProcessHeap::empty_process(),
            ))
        });
        (&raw mut (*mpsp).heap).write((&raw mut (*mpsp).default_heap).cast::<u64>());
    }
    mpsp
}

/// `get_match_pseudo_process(c_p, heap_size)`: this thread's pseudo process, cleaned up from
/// its last run, with a run heap of at least `heap_words` words.
// Port of erts/emulator/beam/erl_db_util.c:498 (get_match_pseudo_process), OTP-29.1.1.
pub(super) fn get_match_pseudo_process(
    c_p: Option<&crate::Process>,
    heap_words: usize,
) -> MatchPseudoProcessPtr {
    // `esdp = c_p ? c_p->scheduler_data : erts_get_scheduler_data()`.
    let get = |esdp: &crate::ErtsSchedulerData| get_match_pseudo_process_on(Some(esdp), heap_words);
    match c_p {
        Some(c_p) => crate::erts_proc_sched_data_addr(c_p.scheduler_data().addr(), get)
            .unwrap_or_else(|| get_match_pseudo_process_on(None, heap_words)),
        None => get_match_pseudo_process_on(
            crate::sched_data_key::erts_get_scheduler_data_ref(),
            heap_words,
        ),
    }
}

// Port of erts/emulator/beam/erl_db_util.c:504 (get_match_pseudo_process), OTP-29.1.1.
#[inline]
fn get_match_pseudo_process_on(
    esdp: Option<&crate::ErtsSchedulerData>,
    heap_words: usize,
) -> MatchPseudoProcessPtr {
    let key = *MATCH_PSEUDO_PROCESS_KEY.get();
    let mpsp = esdp.map_or_else(
        || erts_tsd_get(key).cast(),
        |esdp| esdp.match_pseudo_process().get(),
    );
    let mpsp = if mpsp.is_null() {
        debug_assert!(erts_tsd_get(key).is_null());
        let mpsp = create_match_pseudo_process();
        if let Some(esdp) = esdp {
            esdp.match_pseudo_process().set(mpsp);
        }
        // SAFETY: the process has just been initialized and belongs to this thread.
        unsafe { (*mpsp).process.scheduler_data().set_scheduler(esdp) };
        erts_tsd_set(key, mpsp.cast());
        mpsp
    } else {
        debug_assert_eq!(erts_tsd_get(key).cast(), mpsp);
        // SAFETY: the pseudo process belongs to this thread and its last run is over.
        unsafe {
            let addr = (*mpsp).process.scheduler_data().addr();
            debug_assert!(
                crate::erts_proc_sched_data_addr(addr, |bound| {
                    esdp.is_some_and(|esdp| ptr::eq(esdp, bound))
                })
                .unwrap_or(esdp.is_none())
            );
            cleanup_match_pseudo_process(mpsp, false);
        }
        mpsp
    };
    if heap_words > ERTS_DEFAULT_MS_HEAP_SIZE {
        let bytes = heap_words * std::mem::size_of::<u64>();
        let heap = arinsal_alloc::typed::erts_alloc_fnf(ErtsAlcType::DB_MS_RUN_HEAP, bytes)
            .unwrap_or_else(|_| {
                arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::DB_MS_RUN_HEAP, bytes)
            });
        // SAFETY: the pseudo process belongs to this thread; the run heap is the default one
        // after the cleanup above.
        unsafe { (*mpsp).heap = heap.cast::<u64>().as_ptr() };
    }
    MatchPseudoProcessPtr {
        mpsp: NonNull::new(mpsp).expect("pseudo process"),
    }
}

/// The `mpsp` [`get_match_pseudo_process`] returned, used by one traversal on this thread.
pub(super) struct MatchPseudoProcessPtr {
    mpsp: NonNull<ErtsMatchPseudoProcess>,
}

impl MatchPseudoProcessPtr {
    /// The pseudo process, for one run of the program.
    #[inline(always)]
    pub(super) fn get_mut(&mut self) -> &mut ErtsMatchPseudoProcess {
        // SAFETY: the pseudo process belongs to this thread and lives until the thread exits;
        // db_prog_match does not nest on a thread, so this is its only borrow while the
        // handle is mutably borrowed.
        unsafe { self.mpsp.as_mut() }
    }
}

/// `mpsp->u.variables`: match bytecode writes a binding before reading it.
pub(super) struct MatchBindings<'a>(&'a mut [MaybeUninit<Term>]);

impl MatchBindings<'_> {
    #[inline(always)]
    pub(super) fn write(&mut self, index: usize, term: Term) {
        self.0[index].write(term);
    }

    #[inline(always)]
    pub(super) fn read(&self, index: usize) -> Term {
        // SAFETY: the match compiler emits a binding before any read of it in this clause.
        unsafe { self.0[index].assume_init() }
    }
}

impl ErtsMatchPseudoProcess {
    /// `cleanup_match_pseudo_process(mpsp, true)`: free what the last run built, keeping the
    /// run heap.
    // Port of erts/emulator/beam/erl_db_util.c:3118 (db_prog_match), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn cleanup_keep_heap(&mut self) {
        // SAFETY: `self` is this thread's pseudo process, exclusively borrowed; the caller is
        // done with the terms the run built.
        unsafe { cleanup_match_pseudo_process(self, true) }
    }

    /// `psp`, the pointer `esdp->current_process` takes while the program runs.
    // Port of erts/emulator/beam/erl_db_util.c (db_prog_match, `psp = &mpsp->process`),
    // OTP-29.1.1.
    #[inline(always)]
    pub(super) fn proc_ptr(&self) -> crate::erl_process::ProcPtr {
        crate::CP::bif_p(std::ptr::from_ref(&self.process).cast_mut().cast()).proc_ptr()
    }

    /// The process the program builds on (`build_proc = psp`), the `num_bindings` variables
    /// (`u.variables`) and the stack after them (`u.heap + stack_offset`), of a program whose
    /// `heap_size` [`get_match_pseudo_process`] was given.
    #[inline(always)]
    pub(super) fn parts(
        &mut self,
        num_bindings: usize,
    ) -> (&mut arinsal_term::ProcessHeap, MatchBindings<'_>, *mut u64) {
        let heap = self.heap;
        // SAFETY: `u.heap` holds at least `num_bindings + stack_need` words (sized by
        // get_match_pseudo_process) and is disjoint from the process struct; `Term` is a
        // transparent word. The stack is reached through the raw pointer only.
        let variables = unsafe { std::slice::from_raw_parts_mut(heap.cast(), num_bindings) };
        (
            &mut self.process.heap,
            MatchBindings(variables),
            heap.wrapping_add(num_bindings),
        )
    }
}

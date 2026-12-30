//! Raw words in the compiled match program.
// Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1.

use super::dmc::DMC_DEFAULT_SIZE;
use super::{MatchProg, MatchProgram};
use crate::db::EtsError;
use arinsal_alloc::ethread::ethr_install_exit_handler;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, erts_alloc, erts_free};
use arinsal_spec::erl_bif_table::Bif;
use arinsal_term::message::{FragmentMut, NodeFragment};
use arinsal_term::raw::Tuple;
use arinsal_term::raw::heap_frag::MbufList;
use arinsal_term::{
    Header, HeapAlloc, HeapFactory, MagicBin, ProcessHeap, Term, TermBuilder, WStack, atoms,
};
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::ethread::{ErtsTsdKey, erts_tsd_get, erts_tsd_key_create, erts_tsd_set};
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};

// SAFETY: the published match program owns its fragments until the last reference is
// released. Its saved program and constants are immutable after publication.
unsafe impl Send for MatchProg {}
// SAFETY: shared readers only read the program's immutable fragments and the DMC text.
unsafe impl Sync for MatchProg {}

// Port of erts/emulator/beam/erl_db_util.c:1178 (erts_match_set_compile_trace), OTP-29.1.1.
pub(super) fn save_trace_source(program: &mut MatchProgram, source: Term, session: u64) {
    // SAFETY: the trace compiler has just allocated this program with one reference and
    // has yet to publish it. The payload is a MatchProg, initialized by db_match_compile.
    let data = unsafe { program.0.payload_ptr_unchecked::<MatchProg>().as_mut() };
    data.saved_program = dmc_private_copy(&mut data.saved_program_buf, source);
    data.trace_session = session;
}

// Port of erts/emulator/beam/erl_db_util.c:373 (DMCVariable, DMCHeap), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DmcVariable {
    pub is_bound: bool,
    pub is_in_body: bool,
}

pub(super) struct DmcHeap {
    vars_def: [DmcVariable; DMC_DEFAULT_SIZE],
    vars: Option<NonNull<DmcVariable>>,
    size: usize,
}

impl DmcHeap {
    pub(super) fn new() -> Self {
        Self {
            vars_def: [DmcVariable::default(); DMC_DEFAULT_SIZE],
            vars: None,
            size: DMC_DEFAULT_SIZE,
        }
    }

    // Port of erts/emulator/beam/erl_db_util.c:4104 (dmc_one_term), OTP-29.1.1.
    pub(super) fn alloc_compacted(&mut self, size: usize) {
        debug_assert!(self.vars.is_none());
        let bytes = size * std::mem::size_of::<DmcVariable>();
        let vars = erts_alloc(ErtsAlcType::DB_MS_CMPL_HEAP, bytes).cast::<DmcVariable>();
        // SAFETY: this allocation has room for size variables and all-zero is a valid entry.
        unsafe { vars.as_ptr().write_bytes(0, size) };
        self.vars = Some(vars);
        self.size = size;
    }
}

impl std::ops::Deref for DmcHeap {
    type Target = [DmcVariable];

    #[inline]
    fn deref(&self) -> &Self::Target {
        if let Some(vars) = self.vars {
            // SAFETY: the heap owns this array of initialized variable entries.
            unsafe { std::slice::from_raw_parts(vars.as_ptr(), self.size) }
        } else {
            &self.vars_def
        }
    }
}

impl std::ops::DerefMut for DmcHeap {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        if let Some(vars) = self.vars {
            // SAFETY: this is the only mutable access to the initialized variable array.
            unsafe { std::slice::from_raw_parts_mut(vars.as_ptr(), self.size) }
        } else {
            &mut self.vars_def
        }
    }
}

impl Drop for DmcHeap {
    fn drop(&mut self) {
        if let Some(vars) = self.vars {
            erts_free(ErtsAlcType::DB_MS_CMPL_HEAP, vars.cast());
        }
    }
}

// Port of erts/emulator/beam/erl_db_util.c:4065 (dmc_one_term) and :5769 (match_compact),
// OTP-29.1.1.
pub(super) fn match_compact(
    matches: &mut [Term],
    guards: &mut [Term],
    bodies: &mut [Term],
) -> Result<(NodeFragment, WStack<usize, DMC_DEFAULT_SIZE>), EtsError> {
    let heads = matches.len();
    let size = heads
        + matches
            .iter()
            .chain(guards.iter())
            .chain(bodies.iter())
            .map(|&term| arinsal_term::size_object(term))
            .sum::<usize>();
    let mut buffer = NodeFragment::new_message_buffer(size);
    let mut heap = buffer.fragment_mut();
    let roots = heap.alloc_halloc(heads);
    for i in 0..heads {
        for term in [&mut matches[i], &mut guards[i], &mut bodies[i]] {
            *term = arinsal_term::copy_struct(*term, &mut heap, arinsal_term::size_object(*term));
        }
        write_heap_word(roots, i, matches[i].word());
    }

    let mut variables = WStack::with_allocator(ErtsAlcType::DB_MC_STK);
    let used = heap.used();
    // SAFETY: the copied clauses and their root array initialize the used prefix. The fragment
    // is private to the compiler, and scanning only rewrites immediate atom words.
    let words = unsafe { std::slice::from_raw_parts_mut(roots, used) };
    for_each_variable(words, |_, n| {
        if !variables.as_slice().contains(&n) {
            variables.push(n);
        }
        Ok(())
    })?;
    variables.as_mut_slice().sort_unstable();
    for_each_variable(words, |word, n| {
        let index = variables.iter().position(|&old| old == n).unwrap();
        let atom = arinsal_term::global_atoms()
            .intern(&format!("${index}"))
            .map_err(|_| EtsError::SystemLimit)?;
        *word = Term::atom(atom).word();
        Ok(())
    })?;
    for (dst, &word) in matches.iter_mut().zip(words.iter()) {
        // SAFETY: the prefix stores the original or rewritten tagged head terms.
        *dst = unsafe { Term::from_raw_bits(word) };
    }
    Ok((buffer, variables))
}

fn for_each_variable(
    words: &mut [u64],
    mut visit: impl FnMut(&mut u64, usize) -> Result<(), EtsError>,
) -> Result<(), EtsError> {
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        if word & 3 == 0 && arinsal_term::raw::header_is_thing(word) {
            i += Header::from_bits(word).header_arity();
        } else if let Some(n) = Term::from_immed_word(word).and_then(super::variable) {
            visit(&mut words[i], n)?;
        }
        i += 1;
    }
    Ok(())
}

/// Term words of the compiler's `ERTS_ALC_T_DB_TMP` clause array.
// Port of erts/emulator/beam/erl_db_hash.c:3177 (analyze_pattern), OTP-29.1.1.
pub(in crate::db) fn match_spec_term_array(block: &mut AllocBlock, words: usize) -> &mut [Term] {
    let ptr = block.as_mut_ptr().cast::<Term>();
    // SAFETY: the caller owns this DB_TMP allocation with room for all three arrays.
    unsafe {
        for i in 0..words {
            ptr.add(i).write(Term::NIL);
        }
        std::slice::from_raw_parts_mut(ptr, words)
    }
}

/// Copy a DMC operand into a separate message buffer, prepended to `context.save`.
// Port of erts/emulator/beam/erl_db_util.c:4194 (dmc_private_copy), OTP-29.1.1.
pub(super) fn dmc_private_copy(save: &mut MbufList, value: Term) -> Term {
    if value.is_immed() {
        return value;
    }
    let size = arinsal_term::size_object(value);
    let mut buffer = NodeFragment::new_message_buffer(size);
    let copy = arinsal_term::copy_struct(value, &mut buffer.fragment_mut(), size);
    save.prepend(buffer.into_mbuf());
    copy
}

// Port of erts/emulator/beam/erl_db_util.c:4209 (do_emit_constant), OTP-29.1.1.
pub(super) fn do_emit_constant(save: &mut MbufList, value: Term) -> Term {
    if value.is_immed() {
        return value;
    }
    let size = my_size_object(value, false);
    if size == 0 {
        return Tuple::try_from(value)
            .ok()
            .and_then(|tuple| tuple.get(1))
            .unwrap_or_else(arinsal_term::global_empty_tuple);
    }
    let mut buffer = NodeFragment::new_message_buffer(size);
    let copy = my_copy_struct(value, false, &mut buffer.fragment_mut());
    save.prepend(buffer.into_mbuf());
    copy
}

// The flatmap compiler passes a stack-local unary tuple wrapping the keys to do_emit_constant.
// Port of erts/emulator/beam/erl_db_util.c:4458 (dmc_map), OTP-29.1.1.
pub(super) fn emit_constant_keys(save: &mut MbufList, keys: Tuple<'_>) -> Term {
    let mut buffer = NodeFragment::new_message_buffer(my_tuple_size(keys));
    let copy = my_copy_tuple(keys, &mut buffer.fragment_mut());
    save.prepend(buffer.into_mbuf());
    copy
}

fn my_tuple_size(tuple: Tuple<'_>) -> usize {
    1 + tuple.arity()
        + tuple
            .elements()
            .map(|term| my_size_object(term, false))
            .sum::<usize>()
}

// Port of erts/emulator/beam/erl_db_util.c:5838 (my_size_object), OTP-29.1.1.
fn my_size_object(value: Term, is_hashmap_node: bool) -> usize {
    if let Some((head, tail)) = super::cons(value) {
        return 2 + my_size_object(head, false) + my_size_object(tail, false);
    }
    if let Ok(tuple) = Tuple::try_from(value) {
        if is_hashmap_node {
            return my_tuple_size(tuple);
        }
        if tuple.arity() == 1 {
            return my_tuple_size(Tuple::try_from(tuple.get(0).unwrap()).unwrap());
        }
        if tuple.arity() == 2 && tuple.get(0) == Some(Term::atom(atoms::CONST)) {
            return arinsal_term::size_object(tuple.get(1).unwrap());
        }
        unreachable!("DMC checked the constant tuple expression");
    }
    if let Some(keys) = value.flatmap_keys_tuple() {
        let keys = Tuple::try_from(keys).unwrap();
        let n = keys.arity();
        return my_tuple_size(keys)
            + 3
            + n
            + (0..n)
                .map(|i| my_size_object(boxed_word(value, 3 + i), false))
                .sum::<usize>();
    }
    if value.is_hashmap() {
        let header = Header::from_bits(arinsal_term::raw::boxed_header(value).unwrap());
        let first = 1 + header.header_arity();
        let n = header.hamt_bitmap().count_ones() as usize;
        return first
            + n
            + (0..n)
                .map(|i| my_size_object(boxed_word(value, first + i), true))
                .sum::<usize>();
    }
    arinsal_term::size_object(value)
}

fn my_copy_tuple(tuple: Tuple<'_>, dst: &mut FragmentMut<'_>) -> Term {
    if tuple.arity() == 0 {
        return arinsal_term::global_empty_tuple();
    }
    let hp = dst.alloc_halloc(1 + tuple.arity());
    write_heap_word(hp, 0, (tuple.arity() as u64) << 6);
    for (i, element) in tuple.elements().enumerate() {
        let copy = my_copy_struct(element, false, dst);
        write_heap_word(hp, 1 + i, copy.word());
    }
    boxed_term(hp)
}

// Port of erts/emulator/beam/erl_db_util.c:5916 (my_copy_struct), OTP-29.1.1.
fn my_copy_struct(value: Term, is_hashmap_node: bool, dst: &mut FragmentMut<'_>) -> Term {
    if let Some((head, tail)) = super::cons(value) {
        let head = my_copy_struct(head, false, dst);
        let tail = my_copy_struct(tail, false, dst);
        return TermBuilder::new(dst).cons(head, tail);
    }
    if let Ok(tuple) = Tuple::try_from(value) {
        if is_hashmap_node {
            return my_copy_tuple(tuple, dst);
        }
        if tuple.arity() == 1 {
            return my_copy_tuple(Tuple::try_from(tuple.get(0).unwrap()).unwrap(), dst);
        }
        if tuple.arity() == 2 && tuple.get(0) == Some(Term::atom(atoms::CONST)) {
            let term = tuple.get(1).unwrap();
            return arinsal_term::copy_struct(term, dst, arinsal_term::size_object(term));
        }
        unreachable!("DMC checked the constant tuple expression");
    }
    if let Some(keys) = value.flatmap_keys_tuple() {
        let keys = Tuple::try_from(keys).unwrap();
        let n = keys.arity();
        let keys = my_copy_tuple(keys, dst);
        let hp = dst.alloc_halloc(n + 3);
        write_heap_word(hp, 0, arinsal_term::raw::boxed_header(value).unwrap());
        write_heap_word(hp, 1, n as u64);
        write_heap_word(hp, 2, keys.word());
        for i in 0..n {
            let copy = my_copy_struct(boxed_word(value, 3 + i), false, dst);
            write_heap_word(hp, 3 + i, copy.word());
        }
        let map = boxed_term(hp);
        if n != 0 {
            arinsal_term::raw::usort_flatmap_in_place(map);
        }
        return map;
    }
    if value.is_hashmap() {
        let header = Header::from_bits(arinsal_term::raw::boxed_header(value).unwrap());
        let first = 1 + header.header_arity();
        let n = header.hamt_bitmap().count_ones() as usize;
        let hp = dst.alloc_halloc(first + n);
        write_heap_word(hp, 0, header.bits());
        if first == 2 {
            write_heap_word(hp, 1, raw_boxed_word(value, 1));
        }
        for i in 0..n {
            let copy = my_copy_struct(boxed_word(value, first + i), true, dst);
            write_heap_word(hp, first + i, copy.word());
        }
        return boxed_term(hp);
    }
    arinsal_term::copy_struct(value, dst, arinsal_term::size_object(value))
}

#[inline]
fn boxed_word(term: Term, index: usize) -> Term {
    // SAFETY: the requested flatmap value or HAMT child is a tagged term.
    unsafe { Term::from_raw_bits(raw_boxed_word(term, index)) }
}

#[inline]
fn raw_boxed_word(term: Term, index: usize) -> u64 {
    // SAFETY: the compiler reads the size or fields of a live map bounded by its header.
    unsafe { term.raw_ptr().add(index).read() }
}

#[inline]
fn write_heap_word(hp: *mut u64, index: usize, word: u64) {
    // SAFETY: the compiler just reserved a contiguous heap object covering this index.
    unsafe { hp.add(index).write(word) };
}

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

/// The program header and the text that follows it in the same binary.
// Port of erts/emulator/beam/erl_db_util.c:2172 (Binary2MatchProg in db_prog_match), OTP-29.1.1.
#[inline(always)]
pub(super) fn binary_to_match_prog(owner: &MatchProgram) -> (&MatchProg, *const u64) {
    // SAFETY: MatchProgram owns a compiled program binary and checks its payload type
    // when it is loaded from a continuation.
    let program = unsafe { owner.0.payload_ptr_unchecked::<MatchProg>() }.as_ptr();
    let text = program.wrapping_add(1).cast();
    // SAFETY: owner retains the program allocation for the returned borrow.
    (unsafe { &*program }, text)
}

/// Copy the argument into the `matchPushExpr` reservation.
// Port of erts/emulator/beam/erl_db_util.c:2638 (matchPushExpr), OTP-29.1.1.
#[inline(always)]
pub(super) fn copy_match_expr(
    term: Term,
    size: usize,
    hp: &mut *mut u64,
    build_proc: &mut ProcessHeap,
    contiguous_tuple: bool,
) -> Term {
    // SAFETY: hp was reserved for size_object(term). The contiguous flag is supplied only
    // for a live unpacked DbTerm, whose tuple and all descendant words are consecutive.
    unsafe {
        if contiguous_tuple {
            let tuple = (term.tagged_word() & !7) as *const u64;
            let words = std::slice::from_raw_parts(tuple, size);
            boxed_term(arinsal_term::raw::copy_shallow_x(
                words,
                hp,
                &mut build_proc.abi.off_heap,
            ))
        } else {
            arinsal_term::raw::copy_struct_at(term, size, hp, build_proc)
        }
    }
}

/// Read a compiled DMC word while `pc` remains in the live program allocation.
#[inline(always)]
pub(super) fn word_at(pc: *const u64) -> u64 {
    // SAFETY: the DMC compiler emits every operand and inline literal before the program ends.
    unsafe { *pc }
}

/// Read the opcode of the instruction at `pc`.
#[inline(always)]
pub(super) fn op_at(pc: *const u64) -> u64 {
    let op = word_at(pc);
    // SAFETY: a program is only made from the text of the DMC compiler. Its first word and each
    // word after an instruction are opcodes, and every jump leads to such a word.
    unsafe { std::hint::assert_unchecked(op <= super::dmc::MATCH_CURRENT_STACKTRACE) };
    op
}

/// Read an `Eterm` through db_prog_match's `ep` or `esp` cursor.
#[inline(always)]
pub(super) fn term_at(pointer: *const u64) -> Term {
    // SAFETY: `ep` points into a live object or root slot; `esp` points into PamState's stack.
    term(unsafe { *pointer })
}

/// One of several adjacent terms below `esp`, read with a load of its own.
// Port of erts/emulator/beam/erl_db_util.c (db_prog_match, matchCall2/3, matchMkTuple),
// OTP-29.1.1.
#[inline(always)]
pub(super) fn stack_term_at(pointer: *const u64) -> Term {
    // SAFETY: the compiler pushes all operands onto the live expression stack. Keep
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

/// A map of more than 32 pairs for an expression of a match program. Out of line, whatever a profile
/// says: the build and the sort behind it are larger than the instruction loop of `db_prog_match`,
/// and inside it they take the registers of a scan that builds no map.
// Port of erts/emulator/beam/erl_db_util.c (db_prog_match: matchMkHashMap), OTP-29.1.1.
#[inline(never)]
pub(super) fn match_mk_hashmap(heap: &mut ProcessHeap, pairs: &[[Term; 2]]) -> Term {
    if pairs.is_empty() {
        return arinsal_maps::erts_empty_map();
    }
    let leaves = heap
        .alloc_halloc_with_extra(2 * pairs.len(), super::pam::HEAP_XTRA)
        .cast::<[Term; 2]>();
    let mut random = || arinsal_erts_process::sched_random::erts_sched_local_random(0);
    // SAFETY: the live PAM arguments and the HAlloc block are disjoint. The committed
    // leaf words stay live while the factory allocates the map nodes.
    let leaves = unsafe {
        ptr::copy_nonoverlapping(pairs.as_ptr(), leaves, pairs.len());
        std::slice::from_raw_parts(leaves, pairs.len())
    };
    let mut factory = HeapFactory::proc_init(heap);
    // SAFETY: these leaf conses are now on build_proc's heap (or an attached fragment).
    let map = unsafe {
        arinsal_term::raw::hashmap_from_array(leaves, false, &mut factory, &mut random)
            .expect("duplicates accepted")
    };
    factory.erts_factory_close();

    let n = arinsal_maps::size(map).expect("constructed hashmap");
    if n > 32 {
        return map;
    }

    // Duplicate keys can bring the result below MAP_SMALL_MAP_LIMIT.
    let key_words = n + 1;
    let mut factory = HeapFactory::proc_init(heap);
    let hp = factory.produce_heap(key_words + 3 + n, 0);
    let flatmap = hp.wrapping_add(key_words);
    let keys = boxed_term(hp);
    // SAFETY: the factory reserved the tuple, flatmap header and values as one block.
    // The iterator reads the live hashmap and yields exactly n pairs.
    unsafe {
        hp.write((n as u64) << 6);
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
    factory.erts_factory_close();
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

/// The internal reference emitted after `matchEqRef`, `make_internal_ref(pc)`, and its words.
// Port of erts/emulator/beam/erl_db_util.c (db_prog_match matchEqRef), OTP-29.1.1.
#[inline(always)]
pub(super) fn inline_ref(pc: *const u64) -> (Term, usize) {
    let words = arinsal_term::raw::boxed_object_word_count(word_at(pc))
        .expect("compiled match literal has a valid boxed header");
    (arinsal_term::raw::make_boxed(pc.cast_mut()), words)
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
pub(super) fn call_bif(bif: Bif, build_proc: &mut ProcessHeap, bif_args: *mut Term) -> Term {
    // `Process.heap` is its first field and `ProcessHeap.abi` the `ProcessHeader` BIFs take.
    let c_p = std::ptr::from_mut(build_proc).cast::<arinsal_term::NativeAbi>();
    bif(c_p, bif_args, arinsal_term::ErtsCodePtr::NULL)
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
#[inline(always)]
unsafe fn cleanup_match_pseudo_process(mpsp: *mut ErtsMatchPseudoProcess, keep_heap: bool) {
    // SAFETY: the caller owns `mpsp` on this thread.
    let mpsp = unsafe { &mut *mpsp };
    mpsp.cleanup();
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
fn create_match_pseudo_process() -> NonNull<ErtsMatchPseudoProcess> {
    let size = std::mem::size_of::<ErtsMatchPseudoProcess>();
    let mpsp = arinsal_alloc::typed::erts_alloc_fnf(ErtsAlcType::DB_MS_PSDO_PROC, size)
        .unwrap_or_else(|_| {
            arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::DB_MS_PSDO_PROC, size)
        })
        .cast::<ErtsMatchPseudoProcess>();
    let process = mpsp.as_ptr();
    // SAFETY: the block is sized and word aligned for the struct (asserted above) and private
    // to this thread; the process is set up in place at its final address, then `u.heap` is
    // pointed at the embedded default heap.
    unsafe {
        let slot =
            &mut *(&raw mut (*process).process).cast::<std::mem::MaybeUninit<crate::Process>>();
        crate::erl_process::proc_ref::raw::erts_init_empty_process_at(slot, |slot| {
            slot.write(crate::Process::write_heap(
                arinsal_term::ProcessHeap::empty_process(),
            ))
        });
        (&raw mut (*process).heap).write((&raw mut (*process).default_heap).cast::<u64>());
    }
    mpsp
}

/// `get_match_pseudo_process(c_p, heap_size)`: this thread's pseudo process, cleaned up from
/// its last run, with a run heap of at least `heap_size` bytes.
// Port of erts/emulator/beam/erl_db_util.c:498 (get_match_pseudo_process), OTP-29.1.1.
#[inline(always)]
pub(super) fn get_match_pseudo_process(
    c_p: Option<&crate::Process>,
    heap_size: usize,
) -> MatchPseudoProcessPtr {
    // `esdp = c_p ? c_p->scheduler_data : erts_get_scheduler_data()`.
    let esdp = match c_p {
        Some(c_p) => c_p.scheduler_data().get(),
        None => crate::sched_data_key::erts_get_scheduler_data_ref(),
    };
    let mpsp = esdp.map_or_else(
        || erts_tsd_get(*MATCH_PSEUDO_PROCESS_KEY.get()).cast(),
        |esdp| esdp.match_pseudo_process().get(),
    );
    let mpsp = if let Some(mpsp) = NonNull::new(mpsp) {
        debug_assert_eq!(
            erts_tsd_get(*MATCH_PSEUDO_PROCESS_KEY.get()).cast(),
            mpsp.as_ptr()
        );
        // SAFETY: the pseudo process belongs to this thread and its last run is over.
        unsafe {
            let addr = (*mpsp.as_ptr()).process.scheduler_data().addr();
            debug_assert!(
                crate::erts_proc_sched_data_addr(addr, |bound| {
                    esdp.is_some_and(|esdp| ptr::eq(esdp, bound))
                })
                .unwrap_or(esdp.is_none())
            );
            cleanup_match_pseudo_process(mpsp.as_ptr(), false);
        }
        mpsp
    } else {
        let key = *MATCH_PSEUDO_PROCESS_KEY.get();
        debug_assert!(erts_tsd_get(key).is_null());
        let mpsp = create_match_pseudo_process();
        if let Some(esdp) = esdp {
            esdp.match_pseudo_process().set(mpsp.as_ptr());
        }
        // SAFETY: the process has just been initialized and belongs to this thread.
        unsafe {
            (*mpsp.as_ptr())
                .process
                .scheduler_data()
                .set_scheduler(esdp)
        };
        erts_tsd_set(key, mpsp.as_ptr().cast());
        mpsp
    };
    if heap_size > ERTS_DEFAULT_MS_HEAP_SIZE * std::mem::size_of::<u64>() {
        let heap = arinsal_alloc::typed::erts_alloc_fnf(ErtsAlcType::DB_MS_RUN_HEAP, heap_size)
            .unwrap_or_else(|_| {
                arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::DB_MS_RUN_HEAP, heap_size)
            });
        // SAFETY: the pseudo process belongs to this thread; the run heap is the default one
        // after the cleanup above.
        unsafe { (*mpsp.as_ptr()).heap = heap.cast::<u64>().as_ptr() };
    }
    MatchPseudoProcessPtr { mpsp }
}

/// The `mpsp` [`get_match_pseudo_process`] returned for the runs of one program on this thread. A
/// run of another program takes the pseudo process over, with its run heap, so none may begin
/// before the last run through this handle.
pub(super) struct MatchPseudoProcessPtr {
    mpsp: NonNull<ErtsMatchPseudoProcess>,
}

impl MatchPseudoProcessPtr {
    /// The pseudo process, for one run of the program.
    #[inline(always)]
    pub(super) fn get_mut(&mut self) -> &mut ErtsMatchPseudoProcess {
        // SAFETY: the pseudo process belongs to this thread and lives until the thread exits. A
        // match program calls guard BIFs only, and a scan of a table does no more between two
        // rows than locking, unpacking a row and building on the caller's heap. None of them
        // runs a match program, so this is the only borrow while the handle is borrowed.
        unsafe { self.mpsp.as_mut() }
    }
}

/// `mpsp->u.variables`: match bytecode writes a binding before reading it.
pub(super) struct MatchBindings<'a>(&'a mut [MaybeUninit<Term>]);

impl MatchBindings<'_> {
    #[inline(always)]
    pub(super) fn write(&mut self, index: usize, term: Term) {
        debug_assert!(index < self.0.len());
        // SAFETY: the compiler limits all binding operands to the program's num_bindings.
        unsafe { self.0.get_unchecked_mut(index).write(term) };
    }

    #[inline(always)]
    pub(super) fn read(&self, index: usize) -> Term {
        debug_assert!(index < self.0.len());
        // SAFETY: the operand is a compiler-checked binding initialized by this clause.
        unsafe { self.0.get_unchecked(index).assume_init() }
    }
}

impl ErtsMatchPseudoProcess {
    /// `cleanup_match_pseudo_process(mpsp, true)`: free what a run of the program built.
    // Port of erts/emulator/beam/erl_db_util.c:455 (cleanup_match_pseudo_process), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn cleanup(&mut self) {
        if self.process.heap.has_mbuf_or_off_heap() {
            self.process.heap.erts_cleanup_empty_process();
        }
    }

    /// The local pseudo process (`psp`), the `num_bindings` variables
    /// (`u.variables`) and the stack after them (`u.heap + stack_offset`), of a program whose
    /// `heap_size` [`get_match_pseudo_process`] was given. The last run has been cleaned up.
    #[inline(always)]
    pub(super) fn parts(
        &mut self,
        prog: &MatchProg,
    ) -> (crate::erl_process::ProcPtr, MatchBindings<'_>, *mut u64) {
        let heap = self.heap;
        // `erts_debug_verify_clean_empty_process`.
        debug_assert!(!self.process.heap.has_mbuf_or_off_heap());
        debug_assert!(
            prog.heap_size <= size_of_val(&self.default_heap)
                || !ptr::eq(heap, self.default_heap.as_ptr().cast()),
            "the run heap was given to another program"
        );
        // SAFETY: `u.heap` holds at least `num_bindings + stack_need` words: it was sized by
        // get_match_pseudo_process for this program, and no other has run since. It is disjoint
        // from the process struct; `Term` is a transparent word. The stack is reached through the
        // raw pointer only.
        let variables =
            unsafe { std::slice::from_raw_parts_mut(heap.cast(), prog.num_bindings as usize) };
        (
            crate::CP::bif_p((&raw mut self.process).cast()).proc_ptr(),
            MatchBindings(variables),
            heap.wrapping_byte_add(prog.stack_offset),
        )
    }
}

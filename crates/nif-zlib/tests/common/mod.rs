//! Calls the `zlib`/`zstd` NIFs of the static libraries as the emulator does: the library is
//! loaded through its `ErlNifEntry` and every call runs between pre_nif and post_nif.
#![allow(dead_code)]

use std::sync::OnceLock;

use arinsal_etf::OwnedTerm as O;
use arinsal_nif::{ErlNifEntry, NifLibrary};
use arinsal_term::{ProcessHeap, Term, from_owned, to_owned};

fn load(entry: &'static ErlNifEntry, module: &str) -> NifLibrary {
    arinsal_vm::ensure_nif_exports();
    arinsal_difftest::start_nif_test_scheduler();
    let image = arinsal_nif::static_nif_image(entry, module).unwrap();
    let library = image.commit(Term::NIL).unwrap();
    library.commit_standalone_types();
    library
}

/// The loaded static `zlib` library.
pub fn library() -> &'static NifLibrary {
    static LIBRARY: OnceLock<NifLibrary> = OnceLock::new();
    LIBRARY.get_or_init(|| load(arinsal_nif_zlib::zlib_nif_init(), "zlib"))
}

/// The loaded static `zstd` library.
pub fn zstd_library() -> &'static NifLibrary {
    static LIBRARY: OnceLock<NifLibrary> = OnceLock::new();
    LIBRARY.get_or_init(|| load(arinsal_nif_zlib::zstd_nif_init(), "zstd"))
}

/// Whether the library has `name/arity`.
pub fn has(name: &str, arity: u32) -> bool {
    library().lookup(name, arity as usize).is_some()
}

fn default_pid() -> Option<Term> {
    Term::pid(1, 0)
}

/// `function(terms...)` run by the process whose id is `pid`: `enif_self` reads the id of
/// `env->proc`, so the test process carries it as the emulator's process does.
pub fn call_as_process(
    function: &arinsal_nif::NifFunction,
    heap: &mut ProcessHeap,
    terms: &[Term],
    pid: Option<Term>,
) -> Term {
    heap.abi.self_pid = pid.map_or(0, Term::word);
    function.call(heap, terms)
}

/// `name(terms...)` on the heap of `heap` as process `pid`.
pub fn call_terms_as(
    heap: &mut ProcessHeap,
    name: &str,
    terms: &[Term],
    pid: Option<Term>,
) -> Result<Term, O> {
    let function = library()
        .lookup(name, terms.len())
        .unwrap_or_else(|| panic!("zlib:{name}/{}", terms.len()));
    let result = call_as_process(function, heap, terms, pid);
    if result.is_non_value() {
        let reason = arinsal_term::raw::term_from_bits(heap.abi.exc.fvalue);
        heap.abi.exc.freason = 0;
        return Err(to_owned(reason).unwrap());
    }
    Ok(result)
}

/// `name(args...)` with owned arguments and result, as process `pid`.
pub fn call_owned_as(
    heap: &mut ProcessHeap,
    name: &str,
    args: &[O],
    pid: Option<O>,
) -> Result<O, O> {
    // erl_start sizes the process table (erts_ptab_init_table) before any pid word exists:
    // the pid words below are encoded with the layout that boot installs.
    arinsal_difftest::start_nif_test_scheduler();
    let terms = args
        .iter()
        .map(|arg| from_owned(arg, &mut *heap).unwrap())
        .collect::<Vec<_>>();
    let caller = pid.map(|pid| from_owned(&pid, &mut *heap).unwrap());
    call_terms_as(heap, name, &terms, caller.or_else(default_pid))
        .map(|term| to_owned(term).unwrap())
}

/// `name(args...)` on a fresh heap as the default test process.
pub fn call(name: &str, args: &[O]) -> Result<O, O> {
    let mut heap = ProcessHeap::with_words(1 << 20);
    call_owned_as(&mut heap, name, args, None)
}

/// `name(args...)` as process `pid`.
pub fn call_as(name: &str, args: &[O], pid: Option<O>) -> Result<O, O> {
    let mut heap = ProcessHeap::with_words(1 << 20);
    call_owned_as(&mut heap, name, args, pid)
}

fn call_terms_on(
    library: &NifLibrary,
    heap: &mut ProcessHeap,
    name: &str,
    terms: &[Term],
    pid: Option<Term>,
) -> Result<Term, O> {
    let function = library
        .lookup(name, terms.len())
        .unwrap_or_else(|| panic!("{}:{name}/{}", library.module_name(), terms.len()));
    let result = call_as_process(function, heap, terms, pid);
    if result.is_non_value() {
        let reason = arinsal_term::raw::term_from_bits(heap.abi.exc.fvalue);
        heap.abi.exc.freason = 0;
        return Err(to_owned(reason).unwrap());
    }
    Ok(result)
}

/// `zstd:name(args...)` with owned arguments and result, as process `pid`.
pub fn zstd_call_owned_as(
    heap: &mut ProcessHeap,
    name: &str,
    args: &[O],
    pid: Option<O>,
) -> Result<O, O> {
    // Boot sizes the process table before any pid word exists (erts_ptab_init_table).
    arinsal_difftest::start_nif_test_scheduler();
    let terms = args
        .iter()
        .map(|arg| from_owned(arg, &mut *heap).unwrap())
        .collect::<Vec<_>>();
    let caller = pid.map(|pid| from_owned(&pid, &mut *heap).unwrap());
    call_terms_on(
        zstd_library(),
        heap,
        name,
        &terms,
        caller.or_else(default_pid),
    )
    .map(|term| to_owned(term).unwrap())
}

/// `zstd:name(args...)` on a fresh heap as the default test process.
pub fn zstd_call(name: &str, args: &[O]) -> Result<O, O> {
    let mut heap = ProcessHeap::with_words(1 << 20);
    zstd_call_owned_as(&mut heap, name, args, None)
}

/// `zstd:name(args...)` as process `pid`.
pub fn zstd_call_as(name: &str, args: &[O], pid: Option<O>) -> Result<O, O> {
    let mut heap = ProcessHeap::with_words(1 << 20);
    zstd_call_owned_as(&mut heap, name, args, pid)
}

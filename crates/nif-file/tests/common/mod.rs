//! Calls the `prim_file` NIFs of the static library as the emulator does: the library is
//! loaded through its `ErlNifEntry` and every call runs between pre_nif and post_nif.
#![allow(dead_code)]

use std::sync::OnceLock;

use arinsal_etf::OwnedTerm as O;
use arinsal_nif::NifLibrary;
use arinsal_term::{ProcessHeap, Term, from_owned, to_owned};

/// The call raised `badarg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Badarg;

/// The loaded static `prim_file` library.
pub fn library() -> &'static NifLibrary {
    arinsal_vm::ensure_nif_exports();
    static LIBRARY: OnceLock<NifLibrary> = OnceLock::new();
    LIBRARY.get_or_init(|| {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let image =
            arinsal_nif::static_nif_image(arinsal_nif_file::prim_file_nif_init(), "prim_file")
                .unwrap();
        // prim_file:on_load passes the erts_prim_file pid as load_info (prim_file.erl:121).
        let library = image.commit(Term::pid_from_pixdata(0)).unwrap();
        library.commit_standalone_types();
        library
    })
}

/// Whether the library has `name/arity`.
pub fn has(name: &str, arity: u32) -> bool {
    (0..)
        .map_while(|index| library().function(index))
        .any(|function| function.name == name && function.arity == arity)
}

pub fn process_heap(words: usize) -> ProcessHeap {
    library();
    ProcessHeap::with_words(words)
}

/// `name(terms...)` on the heap of `heap`.
pub fn call_terms(heap: &mut ProcessHeap, name: &str, terms: &[Term]) -> Result<Term, Badarg> {
    let function = (0..)
        .map_while(|index| library().function(index))
        .find(|function| function.name == name && function.arity as usize == terms.len())
        .unwrap_or_else(|| panic!("prim_file:{name}/{}", terms.len()));
    let result = function.call(heap, terms);
    if result.is_non_value() {
        heap.abi.exc.freason = 0;
        return Err(Badarg);
    }
    Ok(result)
}

/// `name(args...)` with owned arguments and result.
pub fn call_owned(heap: &mut ProcessHeap, name: &str, args: &[O]) -> Result<O, Badarg> {
    let terms = args
        .iter()
        .map(|arg| from_owned(arg, &mut *heap).unwrap())
        .collect::<Vec<_>>();
    call_terms(heap, name, &terms).map(|term| to_owned(term).unwrap())
}

/// `name(args...)` on a fresh heap.
pub fn call(name: &str, args: &[O]) -> Result<O, Badarg> {
    let mut heap = process_heap(2048);
    call_owned(&mut heap, name, args)
}

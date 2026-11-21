//! OTP 29.1.1 `zlib` and `zstd` NIFs backed by stock zlib and zstd 1.5.7.
//!
//! `zlib` is a static NIF library (`ERL_NIF_INIT(zlib, ...)`): [`zlib_nif_init`] is the
//! `erts_static_nif_tab` entry and the bodies are C-ABI `enif` functions. Handles are
//! `gc_zlib` resources.
//!
//! The `zstd` NIFs take their arguments as terms. Their resources are magic references
//! and `enif_self` is the scheduler thread's current process ([`set_scheduler_caller`]), or the
//! process a dirty `zstd` job pins with [`with_caller`].

use std::cell::Cell;
use std::sync::Arc;

use arinsal_bifs::{BifError, BifFn, Ctx};
#[cfg(test)]
use arinsal_etf::OwnedTerm as O;
use arinsal_term::{HeapAlloc, Node, Term};

mod raw;
mod zlib;
mod zstd;

pub use zlib::zlib_nif_init;

#[cfg(test)]
pub(crate) type Outcome = Result<O, Fault>;

thread_local! {
    static CALLER: Cell<Option<Option<Term>>> = const { Cell::new(None) };
}

static SCHEDULER_CALLER: std::sync::OnceLock<fn() -> Option<Term>> = std::sync::OnceLock::new();

/// Name the function that reports the process a scheduler thread runs.
///
/// This is `enif_self` for the `zstd` NIFs: `BifFn` has no process identity, so the NIF reads
/// the scheduler's current process (erts' `esdp->current_process`) when it needs it, instead
/// of the scheduler storing the pid on every slice. The function returns an immediate local
/// pid term, `None` outside a scheduler.
pub fn set_scheduler_caller(current: fn() -> Option<Term>) {
    let _ = SCHEDULER_CALLER.set(current);
}

/// Pin the process that runs built-in compression NIFs on this thread, overriding the
/// scheduler's current process until the previous pin is restored.
pub fn set_caller(pid: Option<Term>) {
    CALLER.with(|caller| caller.set(Some(pid)));
}

/// Run `f` with `pid` pinned as the calling process, then restore the previous pin.
pub fn with_caller<R>(pid: Option<Term>, f: impl FnOnce() -> R) -> R {
    let previous = CALLER.with(|pinned| pinned.replace(Some(pid)));
    let result = f();
    CALLER.with(|pinned| pinned.set(previous));
    result
}

/// The calling process: the pinned one, else the scheduler thread's current process.
pub(crate) fn caller() -> Option<Term> {
    CALLER
        .with(Cell::get)
        .unwrap_or_else(|| SCHEDULER_CALLER.get().and_then(|current| current()))
}

#[cfg(test)]
#[derive(Debug)]
pub(crate) enum Fault {
    Badarg,
    Reason(O),
}

#[cfg(test)]
pub(crate) fn atom(name: &str) -> O {
    O::atom(name)
}

struct Heap<'a, H: HeapAlloc + ?Sized>(&'a mut H);
impl<H: HeapAlloc + ?Sized> HeapAlloc for Heap<'_, H> {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        self.0.alloc(words)
    }
    fn retain_binary(&mut self, value: Arc<arinsal_term::RefcBinary>) {
        self.0.retain_binary(value)
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_term::OwnedBinaryRef>,
    ) {
        HeapAlloc::link_bin_ref(self.0, bin_ref, writable, overhead_words, owner)
    }
    fn retain_writable_binary(&mut self, value: Arc<arinsal_term::WritableBinary>) {
        self.0.retain_writable_binary(value)
    }
    fn supports_writable_binary(&self) -> bool {
        self.0.supports_writable_binary()
    }
    fn add_bin_vheap(&mut self, words: u64) {
        self.0.add_bin_vheap(words)
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<arinsal_term::WritableBinary>,
        apparent_size_bits: usize,
    ) {
        self.0
            .retain_writable_binary_with_apparent_size(binary, apparent_size_bits)
    }
    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        self.0
            .update_writable_binary_overhead(source, old_size_bits, new_size_bits)
    }
    fn link_external_binary(
        &mut self,
        bin_ref: *mut u64,
        binary: Arc<arinsal_term::ExternalBinary>,
    ) {
        self.0.link_external_binary(bin_ref, binary)
    }
    fn supports_external_binary(&self) -> bool {
        self.0.supports_external_binary()
    }
    fn link_node(&mut self, thing: *mut u64, value: Node) {
        self.0.link_node(thing, value)
    }
    fn link_magic_ref(&mut self, thing: *mut u64, value: arinsal_term::MagicBin) {
        self.0.link_magic_ref(thing, value)
    }
    fn supports_magic(&self) -> bool {
        self.0.supports_magic()
    }
}

/// Invoke a registered NIF with the VM caller PID for resource ownership checks.
/// `caller` must be a local PID term. `None` is reserved for the frozen `BifFn`
/// compatibility path. A `zstd` NIF runs with `caller` as its [`set_caller`] process.
pub fn call_with_pid(
    ctx: &mut Ctx<'_>,
    module: &str,
    name: &str,
    args: &[Term],
    caller: Option<Term>,
) -> Result<Term, BifError> {
    if module == "zstd" {
        let function = u8::try_from(args.len())
            .ok()
            .and_then(|arity| zstd::lookup(name, arity))
            .ok_or(BifError::Unsupported("unknown NIF"))?;
        let previous = CALLER.with(|pinned| pinned.replace(Some(caller)));
        let result = function(ctx, args);
        CALLER.with(|pinned| pinned.set(previous));
        result
    } else {
        let _ = (ctx, name);
        Err(BifError::Unsupported("unknown NIF module"))
    }
}

/// Return the implementation of a `zstd` NIF entry. `zlib` is a static NIF library.
pub fn lookup(module: &str, name: &str, arity: u8) -> Option<BifFn> {
    match module {
        "zstd" => zstd::lookup(name, arity),
        _ => None,
    }
}

/// `zstd` NIF entries in `nif_funcs` order: name, arity and whether erts flags the entry
/// `ERL_NIF_DIRTY_JOB_CPU_BOUND`.
pub(crate) const ZSTD_NIF_FUNCS: [(&str, u8, bool); 24] = [
    ("init_compress_nif", 0, false),
    ("init_decompress_nif", 0, false),
    ("load_compress_dictionary_nif", 2, true),
    ("ref_compress_dictionary_nif", 2, false),
    ("set_compress_parameter_nif", 3, false),
    ("get_compress_parameter_nif", 2, false),
    ("set_pledged_src_size_nif", 2, false),
    ("load_decompress_dictionary_nif", 2, true),
    ("ref_decompress_dictionary_nif", 2, false),
    ("set_decompress_parameter_nif", 3, false),
    ("get_decompress_parameter_nif", 2, false),
    ("compress_stream_nif", 3, false),
    ("decompress_stream_nif", 3, false),
    ("compress_reset_nif", 1, false),
    ("decompress_reset_nif", 1, false),
    ("compress_close_nif", 1, false),
    ("decompress_close_nif", 1, false),
    ("create_cdict_nif", 2, true),
    ("create_ddict_nif", 1, true),
    ("getDictId_fromCDict_nif", 1, false),
    ("getDictId_fromDDict_nif", 1, false),
    ("getDictId_fromDict_nif", 1, false),
    ("getDictId_fromFrame_nif", 1, false),
    ("get_frame_header_nif", 1, false),
];

/// Whether the built-in `zstd` NIF `name/arity` runs on a dirty CPU scheduler
/// (`ERL_NIF_DIRTY_JOB_CPU_BOUND` in erts' `nif_funcs`).
pub fn dirty_cpu(module: &str, name: &str, arity: u8) -> bool {
    module == "zstd"
        && ZSTD_NIF_FUNCS
            .iter()
            .any(|&(entry, entry_arity, dirty)| dirty && entry == name && entry_arity == arity)
}

#[cfg(test)]
mod tests;

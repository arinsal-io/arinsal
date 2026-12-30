//! Global literals: terms that are never modified or deleted, built once in shared literal
//! chunks (the empty tuple and map, the bitstring of every atom name, `os_type`, `os_version`, the
//! distribution flag record and the `".erl"` suffix).
//!
//! Port of erts/emulator/beam/erl_global_literals.c and .h, OTP-29.1.1. One lock,
//! `global_literal_lock`, is taken in [`global_literal_allocate`] and released in
//! [`GlobalLiteralBuild::register`]; it protects the bump pointer of the newest chunk while a
//! literal is built. Readers of the `ERTS_GLOBAL_LIT_*` slots take no lock, and the words of a
//! chunk are written without any lock through the stable chunk pointer. The chunks form a
//! linked list, newest first, that the crash dump walks without the lock.
use crate::HeapAlloc;
use crate::Term;
use crate::raw::{OffHeapHeader, halloc_uninit};
use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf};
use arinsal_thr_progress::erts_cache_aligned;
use std::pin::Pin;
use std::sync::Once;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// `GLOBAL_LITERAL_INITIAL_SIZE`, in words.
const GLOBAL_LITERAL_INITIAL_SIZE: usize = 1 << 16;
/// `GLOBAL_LITERAL_EXPAND_SIZE`, in words.
const GLOBAL_LITERAL_EXPAND_SIZE: usize = 512;

// The global constant literals (`ERTS_WRITE_UNLIKELY(ERTS_GLOBAL_LIT_*)`); 0 is THE_NON_VALUE.
static ERTS_GLOBAL_LIT_OS_TYPE: AtomicU64 = AtomicU64::new(0);
static ERTS_GLOBAL_LIT_OS_VERSION: AtomicU64 = AtomicU64::new(0);
static ERTS_GLOBAL_LIT_DFLAGS_RECORD: AtomicU64 = AtomicU64::new(0);
static ERTS_GLOBAL_LIT_ERL_FILE_SUFFIX: AtomicU64 = AtomicU64::new(0);
static ERTS_GLOBAL_LIT_EMPTY_TUPLE: AtomicU64 = AtomicU64::new(0);
static ERTS_GLOBAL_LIT_EMPTY_MAP: AtomicU64 = AtomicU64::new(0);

#[allow(unsafe_code)]
mod raw;
use raw as chunk;
use raw::read;

erts_cache_aligned! {
    /// `global_literal_lock`: protects the newest chunk and its bump pointer from concurrent
    /// access from [`global_literal_allocate`] to [`GlobalLiteralBuild::register`].
    static GLOBAL_LITERAL_LOCK: ErtsMtx = ErtsMtx::new();
}

erts_cache_aligned! {
    /// `global_literal_chunk`: the newest chunk, 0 before `init_global_literals`; each chunk links
    /// to the next older one. Written under [`GLOBAL_LITERAL_LOCK`], read by the crash dump
    /// without it.
    static GLOBAL_LITERAL_CHUNK: AtomicUsize = AtomicUsize::new(0);
}

/// `expand_shared_global_literal_area(heap_size)`: link a new chunk of `heap_size` words in
/// front of the list.
// Port of erl_global_literals.c (expand_shared_global_literal_area), OTP-29.1.1.
fn expand_shared_global_literal_area(heap_size: usize) {
    let bytes = (chunk::HEADER_WORDS + heap_size) * size_of::<u64>();
    let base = erts_alloc_fnf(ErtsAlcType::LITERAL, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::LITERAL, bytes))
        .as_ptr() as usize;
    #[cfg(any(feature = "validate-terms", debug_assertions))]
    crate::validate::note_stable_range(chunk::start(base), heap_size * size_of::<u64>());
    chunk::set_end(base, chunk::start(base));
    chunk::set_chunk_end(base, chunk::start(base) + heap_size * size_of::<u64>());
    chunk::set_off_heap(base, 0);
    chunk::set_next(base, GLOBAL_LITERAL_CHUNK.load(Ordering::Relaxed));
    GLOBAL_LITERAL_CHUNK.store(base, Ordering::Relaxed);
}

/// A literal under construction: the words reserved by [`global_literal_allocate`] with the
/// lock held. Implements [`HeapAlloc`] so terms are built with the ordinary builders.
pub struct GlobalLiteralBuild {
    _held: EthrMutexGuard<'static>,
    /// `global_literal_chunk` at allocation time.
    chunk: usize,
    reserved: usize,
    used: usize,
}

/// Allocate space for a global literal of at most `heap_size` words; the caller must call
/// [`GlobalLiteralBuild::register`] when done.
// Port of erl_global_literals.c (erts_global_literal_allocate), OTP-29.1.1.
pub fn global_literal_allocate(heap_size: usize) -> GlobalLiteralBuild {
    let held = Pin::static_ref(&*GLOBAL_LITERAL_LOCK).lock();
    let current = GLOBAL_LITERAL_CHUNK.load(Ordering::Relaxed);
    assert_ne!(current, 0, "init_global_literals ran");
    if (chunk::chunk_end(current) - chunk::end(current)) / size_of::<u64>() < heap_size {
        expand_shared_global_literal_area(heap_size + GLOBAL_LITERAL_EXPAND_SIZE);
    }
    GlobalLiteralBuild {
        _held: held,
        chunk: GLOBAL_LITERAL_CHUNK.load(Ordering::Relaxed),
        reserved: heap_size,
        used: 0,
    }
}

impl GlobalLiteralBuild {
    /// Register `term`, built in this allocation, as a global literal and release the lock.
    // Port of erl_global_literals.c (erts_global_literal_register). Arinsal literals are
    // recognised by address range, so there is no tag to set; the build size is the words
    // actually used.
    pub fn register(self, term: Term) -> Term {
        let start = chunk::end(self.chunk);
        debug_assert!(
            term.is_immed()
                || (term.bits() & !7 >= start as u64
                    && (term.bits() & !7) < (start + self.used * size_of::<u64>()) as u64)
        );
        chunk::set_end(self.chunk, start + self.used * size_of::<u64>());
        term
    }
}

impl HeapAlloc for GlobalLiteralBuild {
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        let base = chunk::end(self.chunk) as *mut u64;
        crate::erl_vm_h::hrelease_bump(base, &mut self.used, endp, ptr);
    }

    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let needed = self.used.checked_add(words)?;
        if needed > self.reserved {
            return None;
        }
        let ptr = (chunk::end(self.chunk) as *mut u64).wrapping_add(self.used);
        self.used = needed;
        Some(ptr)
    }

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        _overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        // `literal_ohp = &area.off_heap`: the chunk's own off-heap list.
        OffHeapHeader::from_ptr(bin_ref).set_next(chunk::off_heap(self.chunk));
        chunk::set_off_heap(self.chunk, bin_ref as usize);
        if let Some(owner) = owner {
            std::mem::forget(owner);
        }
    }

    fn supports_writable_binary(&self) -> bool {
        true
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        let mut head = chunk::off_heap(self.chunk);
        crate::heap::link_magic_thing(&mut head, thing, owner);
        chunk::set_off_heap(self.chunk, head);
    }

    fn supports_magic(&self) -> bool {
        true
    }

    fn link_node(&mut self, thing: *mut u64, node: crate::Node) {
        let mut head = chunk::off_heap(self.chunk);
        crate::heap::link_node_thing(&mut head, thing, node);
        chunk::set_off_heap(self.chunk, head);
    }
}

/// Iterate the global literal areas newest first as `(start, end)` word addresses; pass the
/// `start` of the previous area, `None` to begin. Only the crash dump calls this, and takes
/// no lock: every other managed thread is blocked.
// Port of erl_global_literals.c (erts_global_literal_iterate_area).
pub fn global_literal_iterate_area(prev: Option<usize>) -> Option<(usize, usize)> {
    let next = match prev {
        Some(start) => chunk::next(start - 8 * chunk::HEADER_WORDS),
        None => GLOBAL_LITERAL_CHUNK.load(Ordering::Relaxed),
    };
    (next != 0).then(|| (chunk::start(next), chunk::end(next)))
}

static INIT: Once = Once::new();

/// Create the first global literal chunk and the empty tuple and map.
///
/// erts runs `init_global_literals` once from `erl_init`, before `init_atom_table`. Here the
/// atom table setup (`global_atoms`) calls it, and so must any code that runs without it (a
/// test building its own atom table); the `Once` is the process-lifetime guard of a VM that
/// can boot more than once in one process. Readers of a slot never call it.
// Port of erl_global_literals.c (init_global_literals, init_empty_tuple), OTP-29.1.1.
pub fn init_global_literals() {
    INIT.call_once(|| {
        expand_shared_global_literal_area(GLOBAL_LITERAL_INITIAL_SIZE);
        init_empty_tuple();
        init_empty_map();
    });
}

// Port of erts/emulator/beam/erl_global_literals.c (init_empty_tuple), OTP-29.1.1.
fn init_empty_tuple() {
    let mut build = global_literal_allocate(2);
    let tuple = raw::init_empty_tuple(halloc_uninit(&mut build, 2));
    let tuple = build.register(tuple);
    ERTS_GLOBAL_LIT_EMPTY_TUPLE.store(tuple.bits(), Ordering::Relaxed);
}

// Extends erl_global_literals.c (init_empty_tuple) with the flatmap layout of erl_map.h.
fn init_empty_map() {
    let mut build = global_literal_allocate(3);
    let mut block = crate::TermBuilder::new(&mut build).reserve_boxed_words(3, 0);
    block.write_header(crate::MAP_HEADER_FLATMAP);
    block.write_header(0);
    block.write_term(global_empty_tuple());
    let map = block.finish();
    let map = build.register(map);
    ERTS_GLOBAL_LIT_EMPTY_MAP.store(map.bits(), Ordering::Relaxed);
}

/// `ERTS_GLOBAL_LIT_EMPTY_TUPLE`.
#[inline(always)]
pub fn global_empty_tuple() -> Term {
    read(&ERTS_GLOBAL_LIT_EMPTY_TUPLE)
}

/// `ERTS_GLOBAL_LIT_EMPTY_MAP`, an immutable three-word flatmap.
#[inline(always)]
pub fn global_empty_map() -> Term {
    read(&ERTS_GLOBAL_LIT_EMPTY_MAP)
}

/// `ERTS_GLOBAL_LIT_ERL_FILE_SUFFIX`: the list `".erl"`.
#[inline(always)]
pub fn global_erl_file_suffix() -> Term {
    read(&ERTS_GLOBAL_LIT_ERL_FILE_SUFFIX)
}

/// `ERTS_GLOBAL_LIT_OS_TYPE`.
#[inline(always)]
pub fn global_os_type() -> Term {
    read(&ERTS_GLOBAL_LIT_OS_TYPE)
}

/// `ERTS_GLOBAL_LIT_OS_VERSION`.
#[inline(always)]
pub fn global_os_version() -> Term {
    read(&ERTS_GLOBAL_LIT_OS_VERSION)
}

/// `ERTS_GLOBAL_LIT_DFLAGS_RECORD`.
#[inline(always)]
pub fn global_dflags_record() -> Term {
    read(&ERTS_GLOBAL_LIT_DFLAGS_RECORD)
}

/// `ERTS_GLOBAL_LIT_ERL_FILE_SUFFIX = suffix` (`beamfile_init`).
pub fn set_global_erl_file_suffix(term: Term) {
    ERTS_GLOBAL_LIT_ERL_FILE_SUFFIX.store(term.bits(), Ordering::Relaxed);
}

/// `ERTS_GLOBAL_LIT_OS_TYPE = tuple` (`os_info_init`).
pub fn set_global_os_type(term: Term) {
    ERTS_GLOBAL_LIT_OS_TYPE.store(term.bits(), Ordering::Relaxed);
}

/// `ERTS_GLOBAL_LIT_OS_VERSION = tuple` (`os_info_init`).
pub fn set_global_os_version(term: Term) {
    ERTS_GLOBAL_LIT_OS_VERSION.store(term.bits(), Ordering::Relaxed);
}

/// `ERTS_GLOBAL_LIT_DFLAGS_RECORD = tuple` (`init_dist`).
pub fn set_global_dflags_record(term: Term) {
    ERTS_GLOBAL_LIT_DFLAGS_RECORD.store(term.bits(), Ordering::Relaxed);
}

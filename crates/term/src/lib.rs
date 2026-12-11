//! OTP 29 tagged words and heap-backed runtime terms.
//! Port of erts/emulator/beam/erl_term.h, OTP-29.1.1.
extern crate self as arinsal_term;

mod atom;
mod bignum;
mod bignum_div;
mod bits;
pub mod code_ix;
pub mod dist_ext;
use raw::copy;
pub mod erl_bits;
pub mod erl_code_staged;
pub mod erl_hl_timer;
mod erl_init;
mod erl_init_nif_atoms;
pub mod erl_iolist;
pub mod erl_nfunc_sched;
pub mod erl_proc_sig_queue;
pub mod erl_process_dict;
pub mod erl_process_lock;
pub mod erl_process_psd;
pub mod erl_process_sys_task;
pub mod erl_term;
pub mod exc;
mod fun;
mod gc;
mod global_literals;
mod hamt;
mod hamt_yield;
mod hash;
mod heap;
mod identity;
mod index_table;
mod internal_hash;
mod literal;
mod magic;
pub mod message;
pub mod monitor_link;
mod node_table;
mod ops;
#[cfg(any(test, feature = "test-support"))]
mod owned;
mod process_heap;
pub mod ptab;
pub mod raw;
mod record;
pub mod record_table;
pub mod stack;
pub mod validate;
mod views;

pub use arinsal_alloc::raw::OwnedBinaryRef;
pub use arinsal_erts_process::sched_random::erts_sched_local_random_no_scheduler;
pub use atom::{
    Atom, AtomEncoding, AtomEntryRef, AtomError, AtomRec, AtomTable, DEFAULT_ATOM_TABLE_LIMIT,
    HashInfo, IndexInfo, atoms, erts_is_atom_utf8_bytes, global_atoms, init_atom_table,
    set_atom_table_limit,
};
pub use bignum::{BIG_ARITY_FLOAT_MAX, big_to_double, double_to_big};
pub use bits::{
    BinaryOwner, BinarySpan, RefcBinary, SUB_BITS_MUTABLE, SUB_BITS_VOLATILE, binary_memory_bytes,
    binary_owner, binary_span, bitstring_magic_binary, is_match_context, is_writable_binary,
    match_position, set_match_position, sub_bits_flags, writable_bytes_mut, writable_capacity,
    writable_extend_private, writable_finalize, writable_resize_private,
};
pub use copy::{
    ShCopy, copy_ets_element, copy_flat_tuple, copy_shallow, copy_shared, copy_shared_calculate,
    copy_shared_perform, copy_struct, copy_struct_litopt, copy_term, copy_term_litopt,
    nc_heap_size, shallow_copyable, size_shared, store_nc,
};
pub use erl_init::{ExitMode, erts_exit, intern_erl_init_atoms, intern_erl_init_atoms_into};
pub use erl_init_nif_atoms::{intern_erl_init_on_load_atoms, intern_erl_init_on_load_atoms_into};
pub use fun::{
    ERTS_ADDRESSV_SIZE, ERTS_NUM_CODE_IX, ERTS_SAVE_CALLS_CODE_IX, EXPORT_INFO_OFFSET,
    EXPORT_MFA_OFFSET, EXPORT_TRAMPOLINE_OP_OFFSET, ErtsCodeInfo, ErtsCodeMfa, ErtsDispatchable,
    ExportEntry, ExportTrampoline, FunEntry, FunRef, OP_CALL_BIF_W, OP_CALL_ERROR_HANDLER,
    OP_CALL_NIF_WWW, OP_I_DEBUG_BREAKPOINT, OP_I_GENERIC_BREAKPOINT, TRAMPOLINE_NONE,
    beam_unloaded_fun, export_get_or_make_stub, export_lambda, fun_entry_get_or_make_stub,
    local_fun_header, set_fun_dispatch_fragments,
};
pub use gc::{
    FragmentAlloc, GcRootRange, GcRootSet, GcStats, MaxHeapCollectionCheck, MoveRange,
    erts_next_heap_size, erts_system_monitor_long_gc, gc_cost, heap_sizes, normalize_heap_minimum,
    offset_heap, offset_off_heap_head, spawned_heap_words,
};
pub use global_literals::{
    GlobalLiteralBuild, global_dflags_record, global_empty_tuple, global_erl_file_suffix,
    global_literal_allocate, global_literal_iterate_area, global_os_type, global_os_version,
    init_global_literals, set_global_dflags_record, set_global_erl_file_suffix, set_global_os_type,
    set_global_os_version,
};
pub use hamt::{
    HxNode, alloc_terms, boxed_object_words, build_hamt_from_unique,
    build_hamt_from_unique_with_random, flatmap_keys, hashmap_from_ks_and_vs,
    hashmap_from_ks_and_vs_extra, hashmap_from_ks_and_vs_extra_with_random,
    hashmap_from_ks_and_vs_with_random, hashmap_from_unsorted_array,
    hashmap_from_unsorted_array_with_random, hashmap_key_hash, hashmap_leaves,
    hashmap_leaves_hashed, hashmap_node_children, hashmap_pairs, swizzle_map_hash,
};
pub use hamt_yield::{HashmapBuild, MapNodeChildren, MapReverseIter, hashmap_leaf_pair};
pub use hash::{
    ErtsMakeHash2Context, HASH2_ITERATIONS_PER_RED, make_hash, make_hash2, phash, phash2,
    phash2_range, trapping_make_hash2,
};
pub use heap::{
    BinaryRef, CP_WORDS, ConsHeapChain, ConsListBuilder, DummyHeapFactory,
    ERTS_STC_FLG_SHADOW_PROC, ErlOffHeap, ErtsFrameLayout, ErtsSignalPrivQueues, FrameLayout,
    HAllocReservation, HeapAlloc, HeapBlockBuilder, HeapFactory, HeapFactoryBuilder,
    HeapFactoryMark, HeapFragsFactory, HeapReservation, HeapReservationState, IovecSegment,
    LiteralArea, LiteralFragments, MfaLocation, NO_FRAME_POINTER_SHIFT, NativeAbi, NifCallSaved,
    OffHeapThing, ProcessHeap, S_REDZONE, S_RESERVED, StackWord, TemporaryHeap,
    TemporaryHeapFactory, TemporaryTermBuffer, TermBuilder, Tuple3Chain, TupleBuilder, VecHeap,
    erts_cp_size, erts_debug_foreach_off_heap, erts_extracted_bitstring_size, erts_frame_layout,
    flat_key_cmp, heap_bits_size, make_tuple, map1_at, map2_at, map3_at, move_literal_entries,
    native_record_literal_words, neg_bignum_prefix_at, pflags, pos_bignum_prefix_at, psflg, pxsflg,
    s_redzone, s_reserved, set_erts_frame_layout, tuple_in, tuple2_at, tuple3_at, tuple4_at,
    write_heap_bitstring,
};
pub use identity::{Identity, RefKind};
pub use index_table::{
    Hash, HashBucket, HashEntry, HashFunctions, HashValue, IndexEntry, IndexSlot, IndexTable,
};
pub use internal_hash::{immediate_internal_hash, internal_hash, internal_salted_hash};
pub use literal::{
    ErtsLiteralArea, LiteralAreaOwner, LiteralAreas, copy_literal_areas, is_literal_address,
    literal_area,
};
pub use raw::{ErtsCodePtr, cp_val, is_cp, make_cp};

pub use node_table::{
    ConnState, DistEntryHead, DistEntryRw, ERL_NODE_SYSNAME_OFFSET, ERST_INTERNAL_CHANNEL_NO,
    ERTS_ATOM_CACHE_SIZE, ErlNode, ErtsAtomCache, ErtsDistCache, Node, erts_init_node_table,
    erts_this_node_addr, find_node_refc, node_entry_identity, node_table_dist_entries,
    node_table_entries, node_table_len, set_this_node, this_node, this_node_dist_entry_addr,
};
pub use node_table::{
    erts_node_table_info, node_tab_delete_delay, set_node_tab_delete_delay, try_delete_node,
};
pub use ops::{
    cmp, cmp_compound, cmp_exact, exact_eq, exact_eq_after_word_mismatch, flat_size,
    integer_magnitude_cmp, loose_eq, size_object, size_object_litopt, small_add, small_mul,
    small_sub, term_contains,
};
#[cfg(any(test, feature = "test-support"))]
pub use owned::{from_owned, to_owned};
pub use process_heap::{ProcessHeapCursor, ProcessHeapHandle};
pub use raw::magic_bin::{
    ExclusiveMagicPayload, MAGIC_BIN_DATA_OFFSET, MagicBin, MagicBinPtr, MagicDestructor,
    MagicPayload, MagicRef, ZeroCountMagicBin,
};
pub use raw::{cons_at, erts_bin_bytes_to_list};
pub use record::{
    RecordRef, RecordSnapshot, record_map_pairs, term_sequence, term_sequence_frames,
    term_sequence_small,
};
pub use record_table::{
    RecordLayout, delete_module_record_definitions, erts_record_init_table, find_record_definition,
    put_record_definition,
};
pub use stack::{EStack, WStack};
pub use views::{BigRef, FlatMapRef, FloatRef, ListIter};

use std::fmt;

/// A runtime term is exactly one 64-bit tagged word. Pointer-bearing terms are
/// valid only while their owning heap remains alive and unmoved.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Term(pub(crate) u64);

// Port of erts/emulator/beam/erl_term.h (header field widths), OTP-29.1.1.
const HEADER_ARITY_OFFS: u32 = 6;
const HEADER_SUBTAG_MASK: u64 = 0x3c;
const MAP_HEADER_TAG_SZ: u32 = 2;
const MAP_HEADER_ARITY_SZ: u32 = 8;

/// One heap header word with the layout defined by `erl_term.h`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header(u64);

impl Header {
    /// Interpret a word already identified as a header.
    #[inline(always)]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Return the header word for heap storage.
    #[inline(always)]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Decode the arity of a tuple header.
    // Port of erts/emulator/beam/erl_term.h (arityval), OTP-29.1.1.
    #[inline(always)]
    pub const fn arityval(self) -> usize {
        (self.0 >> HEADER_ARITY_OFFS) as usize
    }

    /// Return the four-bit header subtag in its tagged position.
    // Port of erts/emulator/beam/erl_term.h (thing_subtag), OTP-29.1.1.
    #[inline(always)]
    pub const fn thing_subtag(self) -> u64 {
        self.0 & HEADER_SUBTAG_MASK
    }

    /// Decode the fixed payload size, in words.
    // Port of erts/emulator/beam/erl_term.h (header_arity), OTP-29.1.1.
    #[inline(always)]
    pub const fn header_arity(self) -> usize {
        match self.thing_subtag() {
            MAP => ((self.0 >> (HEADER_ARITY_OFFS + MAP_HEADER_TAG_SZ)) & 0xff) as usize,
            FUN => 1, // ERL_FUN_SIZE - 1: the entry pointer.
            _ => self.arityval(),
        }
    }

    /// Decode the two-bit map header type.
    // Port of erts/emulator/beam/erl_term.h (MAP_HEADER_TYPE), OTP-29.1.1.
    #[inline(always)]
    pub const fn map_kind(self) -> u64 {
        (self.0 >> HEADER_ARITY_OFFS) & 3
    }

    /// Decode the bitmap of occupied HAMT slots.
    // Port of erts/emulator/beam/erl_term.h (MAP_HEADER_VAL), OTP-29.1.1.
    #[inline(always)]
    pub const fn hamt_bitmap(self) -> u16 {
        (self.0 >> (HEADER_ARITY_OFFS + MAP_HEADER_TAG_SZ + MAP_HEADER_ARITY_SZ)) as u16
    }

    // Port of erts/emulator/beam/erl_term.h (is_hashmap_header), OTP-29.1.1.
    #[inline(always)]
    const fn is_hashmap_head(self) -> bool {
        const HEAD_BIT: u64 = MAP_HEADER_TAG_HAMT_HEAD_ARRAY << HEADER_ARITY_OFFS;
        self.0 & (HEADER_SUBTAG_MASK | HEAD_BIT) == MAP | HEAD_BIT
    }

    // Port of erts/emulator/beam/erl_fun.h (fun_num_free), OTP-29.1.1.
    #[inline(always)]
    const fn fun_num_free(self) -> usize {
        ((self.0 >> 16) & 0xff) as usize
    }

    // Port of erts/emulator/beam/erl_map.h (MAKE_MAP_HEADER), OTP-29.1.1.
    #[inline(always)]
    const fn make_map_header(kind: u64, arity: u64, bitmap: u16) -> Self {
        let fields = (((bitmap as u64) << MAP_HEADER_ARITY_SZ | arity) << MAP_HEADER_TAG_SZ) | kind;
        Self((fields << HEADER_ARITY_OFFS) | MAP)
    }
}

/// A BIF's failure return: no term has this word (erts `THE_NON_VALUE`, erl_term.h).
pub const THE_NON_VALUE: u64 = 0;

/// Small integer lower bound (60-bit signed payload).
pub const MIN_SMALL: i64 = -(1_i64 << 59);
/// Small integer upper bound (60-bit signed payload).
pub const MAX_SMALL: i64 = (1_i64 << 59) - 1;
/// Reserved header subtag for a future shared term (ADR 0003).
pub const SHARED_SUBTAG: u64 = 0x04;

pub(crate) const ARITY: u64 = 0x00;

pub(crate) const POS_BIG: u64 = 0x08;
pub(crate) const NEG_BIG: u64 = 0x0c;
pub(crate) const REF: u64 = 0x10;
pub(crate) const FUN: u64 = 0x14;
pub(crate) const FLOAT: u64 = 0x18;
pub(crate) const RECORD: u64 = 0x1c;
pub(crate) const HEAP_BITS: u64 = 0x20;
pub(crate) const SUB_BITS: u64 = 0x24;
pub(crate) const BIN_REF: u64 = 0x28;
pub(crate) const MAP: u64 = 0x2c;
// Port of erts/emulator/beam/erl_term.h (MAP_HEADER_TAG_*), OTP-29.1.1.
const MAP_HEADER_TAG_FLATMAP_HEAD: u64 = 0;
const MAP_HEADER_TAG_HAMT_NODE_BITMAP: u64 = 1;
const MAP_HEADER_TAG_HAMT_HEAD_ARRAY: u64 = 2;
const MAP_HEADER_TAG_HAMT_HEAD_BITMAP: u64 = 3;
/// Flatmap header: map subtag, type 0, arity field 1 (`0x12c`).
// Port of erts/emulator/beam/erl_map.h:185 (MAP_HEADER_FLATMAP), OTP-29.1.1.
pub(crate) const MAP_HEADER_FLATMAP: u64 =
    Header::make_map_header(MAP_HEADER_TAG_FLATMAP_HEAD, 1, 0).bits();
pub(crate) const EXTERNAL_PID: u64 = 0x30;
pub(crate) const EXTERNAL_PORT: u64 = 0x34;
pub(crate) const EXTERNAL_REF: u64 = 0x38;
/// `ERTS_REF_THING_HEADER`: ordinary and magic refs share this header on 64-bit little endian.
// Port of erts/emulator/beam/erl_term.h:998 (ERTS_REF_THING_HEADER), OTP-29.1.1.
pub(crate) const REF_THING_HEADER: u64 = (2 << 6) | REF;
/// Internal reference carrying its creator PID in two trailing 32-bit numbers.
// Port of erts/emulator/beam/erl_term.h:999 (ERTS_PID_REF_THING_HEADER), OTP-29.1.1.
pub(crate) const PID_REF_THING_HEADER: u64 = (3 << 6) | REF;
// Port of erts/emulator/beam/erl_term.h:794 (ERTS_ORDINARY_REF_MARKER), OTP-29.1.1.
pub(crate) const ORDINARY_REF_MARKER: u32 = u32::MAX;

/// Whether a REF thing is an `ErtsMRefThing`: the low half of word one is the ordinary
/// marker or the low bits of the aligned magic binary pointer.
// Port of erts/emulator/beam/erl_term.h:1017-1019 (is_magic_ref_thing_with_hdr), OTP-29.1.1.
#[inline]
pub(crate) const fn is_magic_ref_thing_with_hdr(header: u64, word1: u64) -> bool {
    header == REF_THING_HEADER && word1 as u32 != ORDINARY_REF_MARKER
}

/// Coarse type tag, ordered according to Erlang term order.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum TermKind {
    /// Integer or float.
    Number,
    /// Atom.
    Atom,
    /// Reference.
    Ref,
    /// Function.
    Fun,
    /// Port.
    Port,
    /// Process identifier.
    Pid,
    /// Tuple.
    Tuple,
    /// Native record.
    Record,
    /// Map.
    Map,
    /// Empty list.
    Nil,
    /// Cons cell.
    List,
    /// Bitstring.
    Bitstring,
    /// Internal bin ref, never exposed as an Erlang value.
    BinRef,
    /// Catch tag used by the interpreter.
    Catch,
    /// Header or invalid word.
    Invalid,
}

/// Construction failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TermError {
    /// The value or encoding exceeds a runtime limit.
    SystemLimit,
    /// A value is invalid for this constructor.
    BadArg,
}

impl Term {
    /// The empty list immediate.
    pub const NIL: Self = Self(0x3b);
    /// Tagged small integer if the 60-bit payload is in range.
    #[inline]
    pub const fn small(value: i64) -> Option<Self> {
        if value < MIN_SMALL || value > MAX_SMALL {
            None
        } else {
            Some(Self::make_small(value))
        }
    }
    /// Tag a signed value already known to fit in a small integer.
    // Port of erts/emulator/beam/erl_term.h:271 (make_small), OTP-29.1.1.
    #[inline]
    pub const fn make_small(value: i64) -> Self {
        Self(((value as u64) << 4) + 0x0f)
    }
    /// Tagged atom index.
    #[inline]
    pub const fn atom(atom: Atom) -> Self {
        Self(((atom.0 as u64) << 6) | 0x0b)
    }
    /// Tagged catch stack entry.
    #[inline]
    pub const fn catch(index: u64) -> Self {
        Self((index << 6) | 0x1b)
    }
    /// Local pid from its number (28 bits) and serial (32 bits).
    ///
    /// Port of erts/emulator/beam/erl_node_container_utils.h:123 (make_internal_pid)
    /// and erl_term.h:655 (make_pid_data), OTP-29.1.1.
    #[inline]
    pub fn pid(number: u32, serial: u32) -> Option<Self> {
        if number > ptab::MAX_INTERNAL_PID_NUMBER {
            None
        } else {
            Some(Self::pid_from_data(
                ((serial as u64) << ptab::PID_NUM_SIZE) | number as u64,
            ))
        }
    }
    /// Local pid from its 60-bit process-table data.
    #[inline]
    pub fn pid_from_data(data: u64) -> Self {
        Self::pid_from_pixdata(
            ptab::process_table_layout().data2pixdata(data & ptab::PTAB_ID_DATA_MASK),
        )
    }
    /// Local pid word from its permuted table data (`pixdata`).
    ///
    /// Port of erts/emulator/beam/erl_term.h (make_internal_pid), OTP-29.1.1.
    #[inline]
    pub const fn pid_from_pixdata(pixdata: u64) -> Self {
        Self((pixdata << 4) | 3)
    }
    /// Local port word from its pixdata, as `ERTS_PTAB_INVALID_ID(_TAG_IMMED1_PORT)` builds it.
    #[inline]
    pub const fn port_from_pixdata(pixdata: u64) -> Self {
        Self((pixdata << 4) | 7)
    }
    /// Local port from its 60-bit port number (port-table data).
    ///
    /// Port of erts/emulator/beam/erl_node_container_utils.h:250 (make_internal_port), OTP-29.1.1.
    #[inline]
    pub fn port(id: u64) -> Option<Self> {
        if id > ptab::PTAB_ID_DATA_MASK {
            None
        } else {
            Some(Self((ptab::port_table_layout().data2pixdata(id) << 4) | 7))
        }
    }
    /// Return the tagged bits inside this crate.
    #[inline]
    pub(crate) const fn bits(self) -> u64 {
        self.0
    }
    /// `THE_NON_VALUE`: what a BIF returns when it failed or trapped (erl_term.h). No Erlang
    /// term has this word, so it cannot be mistaken for a value.
    pub const NON_VALUE: Self = Self(THE_NON_VALUE);
    /// Whether this is [`Term::NON_VALUE`].
    #[inline]
    pub const fn is_non_value(self) -> bool {
        self.0 == THE_NON_VALUE
    }
    /// The tagged word of this term. Reading the bits is safe; only rebuilding a term from
    /// them needs [`Term::from_raw_bits`].
    #[inline]
    pub const fn word(self) -> u64 {
        self.0
    }
    /// Return the tagged word as an opaque integer.
    ///
    /// Pointer-bearing values still require their heap to remain alive before
    /// the word is passed to code that may dereference it.
    #[inline]
    pub const fn tagged_word(self) -> u64 {
        self.0
    }
    /// Expose the raw tagged word, which may contain a heap address.
    ///
    /// # Safety
    /// Pointer-bearing terms must not outlive their heap or be reused as an
    /// address without ensuring the heap stays alive and unmoved.
    #[inline]
    pub const unsafe fn raw_bits(self) -> u64 {
        self.0
    }
    /// Reconstruct a term from its raw 64-bit representation.
    ///
    /// # Safety
    /// Pointer-bearing terms must refer to live storage owned by the caller.
    #[inline]
    pub const unsafe fn from_raw_bits(bits: u64) -> Self {
        Self(bits)
    }
    /// Whether this is a local pid (`is_internal_pid`).
    #[inline]
    pub const fn is_pid(self) -> bool {
        self.0 & 15 == 3
    }
    /// Whether this is a local port identifier (`is_internal_port`).
    #[inline]
    pub const fn is_port(self) -> bool {
        self.0 & 15 == 7
    }
    /// An immediate term from its tagged word, when `bits` is one (primary tag 3). Immediates
    /// hold no address, so no storage has to outlive the term.
    #[inline]
    pub const fn from_immed_word(bits: u64) -> Option<Self> {
        if bits & 3 == 3 {
            Some(Self(bits))
        } else {
            None
        }
    }
    /// Extract a small integer.
    #[inline]
    pub const fn as_small(self) -> Option<i64> {
        if self.0 & 15 == 15 {
            Some((self.0 as i64) >> 4)
        } else {
            None
        }
    }
    /// Extract an atom index.
    #[inline]
    pub const fn as_atom(self) -> Option<Atom> {
        if self.is_atom() {
            Some(Atom((self.0 >> 6) as u32))
        } else {
            None
        }
    }

    /// Tests the immediate atom tag without decoding its index.
    #[inline]
    pub const fn is_atom(self) -> bool {
        self.0 & 63 == 11
    }
    /// Extract a local pid's number and serial.
    ///
    /// Port of erts/emulator/beam/erl_node_container_utils.h:134 (internal_pid_number,
    /// internal_pid_serial), OTP-29.1.1.
    #[inline]
    pub fn as_pid(self) -> Option<(u32, u32)> {
        let data = self.as_pid_data()?;
        Some((
            (data & ptab::MAX_INTERNAL_PID_NUMBER as u64) as u32,
            (data >> ptab::PID_NUM_SIZE) as u32,
        ))
    }
    /// Extract a local pid's 60-bit process-table data.
    #[inline]
    pub fn as_pid_data(self) -> Option<u64> {
        if self.0 & 15 == 3 {
            Some(ptab::process_table_layout().pixdata2data(self.0 >> 4))
        } else {
            None
        }
    }
    /// Extract a local port number.
    ///
    /// Port of erts/emulator/beam/erl_node_container_utils.h:205 (internal_port_number), OTP-29.1.1.
    #[inline]
    pub fn as_port(self) -> Option<u64> {
        if self.0 & 15 == 7 {
            Some(ptab::port_table_layout().pixdata2data(self.0 >> 4))
        } else {
            None
        }
    }
    /// Whether this is an immediate (primary tag 3).
    ///
    /// Port of erts/emulator/beam/erl_term.h:179 (is_immed), OTP-29.1.1.
    #[inline]
    pub const fn is_immed(self) -> bool {
        self.0 & 3 == 3
    }
    /// Whether this is a heap pointer, including a cons pointer.
    #[inline]
    pub const fn is_pointer(self) -> bool {
        self.0 & 3 == 1 || self.0 & 3 == 2
    }
    /// Whether this is a hashmap head or an internal HAMT bitmap node.
    pub fn is_hashmap(self) -> bool {
        self.header()
            .is_some_and(|h| h & 63 == MAP && h & 0xc0 != 0)
    }
    /// Whether this is a hashmap head, as required by the map BIFs' HAMT entry paths.
    // Port of erts/emulator/beam/erl_term.h:1305-1307 (is_hashmap), OTP-29.1.1.
    #[inline]
    pub fn is_hashmap_head(self) -> bool {
        self.header()
            .is_some_and(|header| Header::from_bits(header).is_hashmap_head())
    }
    /// Whether this has a map header, including internal bitmap nodes.
    // Port of erts/emulator/beam/erl_term.h:1316-1317 (is_map), OTP-29.1.1.
    #[inline]
    pub fn is_map(self) -> bool {
        self.header().is_some_and(|h| h & 63 == MAP)
    }
    /// Whether this is a flatmap head (`is_flatmap`).
    pub fn is_flatmap(self) -> bool {
        self.header()
            .is_some_and(|h| h & 63 == MAP && h & 0xc0 == 0)
    }
    /// Classify a valid term without allocating.
    pub fn classify(self) -> TermKind {
        if self.as_small().is_some() {
            return TermKind::Number;
        }
        if self.as_atom().is_some() {
            return TermKind::Atom;
        }
        match self.0 & 3 {
            1 => TermKind::List,
            2 => match self.header().unwrap_or(0) & 63 {
                ARITY => TermKind::Tuple,
                POS_BIG | NEG_BIG | FLOAT => TermKind::Number,
                REF | EXTERNAL_REF => TermKind::Ref,
                FUN => TermKind::Fun,
                EXTERNAL_PORT => TermKind::Port,
                EXTERNAL_PID => TermKind::Pid,
                RECORD => TermKind::Record,
                MAP => TermKind::Map,
                HEAP_BITS | SUB_BITS => TermKind::Bitstring,
                BIN_REF => TermKind::BinRef,
                _ => TermKind::Invalid,
            },
            3 => match self.0 & 63 {
                0x3b => TermKind::Nil,
                0x1b => TermKind::Catch,
                _ if self.0 & 15 == 3 => TermKind::Pid,
                _ if self.0 & 15 == 7 => TermKind::Port,
                _ => TermKind::Invalid,
            },
            _ => TermKind::Invalid,
        }
    }
    /// Read a boxed header. The term must still belong to a live, stable heap.
    #[inline]
    pub fn header(self) -> Option<u64> {
        raw::boxed_header(self)
    }
    /// Return the number of 64-bit digits in a boxed bignum.
    #[inline]
    pub fn bignum_digit_count(self) -> Option<usize> {
        let header = self.header()?;
        match header & 63 {
            POS_BIG | NEG_BIG => Some((header >> 6) as usize),
            _ => None,
        }
    }
    /// Whether this boxed integer is a negative bignum.
    #[inline]
    pub fn is_negative_bignum(self) -> bool {
        self.header().is_some_and(|header| header & 63 == NEG_BIG)
    }
    /// Read the value of a boxed float without materializing an owned term.
    #[inline]
    pub fn float_value(self) -> Option<f64> {
        let header = self.header()?;
        if header & 63 != FLOAT {
            return None;
        }
        let data = (self.0 & !7) as *const u64;
        Some(f64::from_bits(crate::heap::load(data.wrapping_add(1))))
    }
    /// `is_internal_ref(x)`: a boxed ref thing (ordinary, pid or magic) of this node.
    // Port of erts/emulator/beam/erl_term.h (is_internal_ref), OTP-29.1.1.
    #[inline(always)]
    pub fn is_internal_ref(self) -> bool {
        self.header().is_some_and(|header| header & 63 == REF)
    }
    /// `is_big(x)`: a boxed positive or negative bignum.
    // Port of erts/emulator/beam/big.h (is_big), OTP-29.1.1.
    #[inline(always)]
    pub fn is_big(self) -> bool {
        self.bignum_digit_count().is_some()
    }
    /// Whether a boxed term is an internal magic reference.
    #[inline]
    pub fn is_magic_ref(self) -> bool {
        self.magic_word().is_some()
    }
    /// The owner pointer word of a magic reference thing.
    #[inline]
    pub(crate) fn magic_word(self) -> Option<u64> {
        if self.header() != Some(REF_THING_HEADER) {
            return None;
        }
        // SAFETY: a REF thing of arity two has an initialized word one.
        let word1 = unsafe { *self.raw_ptr().add(1) };
        is_magic_ref_thing_with_hdr(REF_THING_HEADER, word1).then_some(word1)
    }
    /// Access a raw heap pointer. Caller must ensure its owner is live and
    /// prevent concurrent mutation or movement for the duration of access.
    ///
    /// # Safety
    /// The pointer must belong to a live, stable heap allocation.
    #[inline]
    pub unsafe fn raw_ptr(self) -> *const u64 {
        (self.0 & !7) as *const u64
    }
    /// The tuple's elements, valid for the lifetime of the owning heap.
    ///
    /// # Safety
    /// The heap must outlive the returned view and must not move.
    #[inline]
    pub unsafe fn tuple_ref<'a>(self) -> Option<TupleRef<'a>> {
        let h = self.header()?;
        if h & 63 != ARITY {
            return None;
        }
        let len = (h >> 6) as usize;
        // SAFETY: Header arity describes this live allocation; caller holds heap stable.
        let elements = unsafe { std::slice::from_raw_parts(self.raw_ptr().add(1), len) };
        Some(TupleRef { elements })
    }
    /// The cons cell's head and tail.
    ///
    /// # Safety
    /// The heap must remain live and unmoved.
    #[inline]
    pub unsafe fn cons_ref(self) -> Option<(Term, Term)> {
        // A list pointer denotes two initialized words on a live heap (the caller's contract).
        raw::Cons::try_from(self).ok().map(raw::Cons::pair)
    }
    // Port of erts/emulator/beam/erl_term.h:199,219 (_unchecked_make_boxed,
    // _unchecked_make_list), OTP-29.1.1. The untagged word address is aligned.
    #[inline]
    pub(crate) fn from_ptr(ptr: *mut u64, tag: u64) -> Self {
        Self((ptr as u64).wrapping_add(tag))
    }
}

/// A borrowed tuple element array.
pub struct TupleRef<'a> {
    elements: &'a [u64],
}
impl<'a> TupleRef<'a> {
    /// The element words, for scans that borrow past this view.
    #[inline]
    pub fn words(&self) -> &'a [u64] {
        self.elements
    }
}
impl TupleRef<'_> {
    /// Number of elements.
    pub fn len(&self) -> usize {
        self.elements.len()
    }
    /// Whether empty.
    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }
    /// Read an element.
    #[inline]
    pub fn get(&self, index: usize) -> Option<Term> {
        self.elements.get(index).copied().map(Term)
    }
    /// Read a tuple element without copying the tuple's element array.
    #[inline]
    pub fn element(&self, index: usize) -> Option<Term> {
        self.get(index)
    }
    /// Iterate elements in order.
    pub fn iter(&self) -> impl Iterator<Item = Term> + '_ {
        self.elements.iter().copied().map(Term)
    }
}

impl fmt::Debug for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(n) = self.as_small() {
            return write!(f, "{n}");
        }
        if let Some(atom) = self.as_atom() {
            return write!(
                f,
                "{}",
                global_atoms().text(atom).unwrap_or("<unknown atom>")
            );
        }
        if *self == Term::NIL {
            return write!(f, "[]");
        }
        write!(f, "<{:?}:0x{:x}>", self.classify(), self.0)
    }
}
impl fmt::Display for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn header_arity_uses_the_layout_for_each_subtag() {
        let tuple = Header::from_bits(0x140);
        assert_eq!(tuple.thing_subtag(), ARITY);
        assert_eq!(tuple.arityval(), 5);
        assert_eq!(tuple.header_arity(), 5);

        let fun = Header::from_bits(0x00a5_0714);
        assert_eq!(fun.thing_subtag(), FUN);
        assert_eq!(fun.header_arity(), 1);
        assert_eq!(fun.fun_num_free(), 0xa5);

        let bitmap = 0x8021;
        let node = hamt::node_bitmap_header(bitmap);
        let head = hamt::head_bitmap_header(bitmap);
        assert_eq!(node.bits(), 0x8021_006c);
        assert_eq!(head.bits(), 0x8021_01ec);
        assert_eq!(node.thing_subtag(), MAP);
        assert_eq!(node.map_kind(), MAP_HEADER_TAG_HAMT_NODE_BITMAP);
        assert_eq!(head.map_kind(), MAP_HEADER_TAG_HAMT_HEAD_BITMAP);
        assert_eq!(node.header_arity(), 0);
        assert_eq!(head.header_arity(), 1);
        assert_eq!(head.hamt_bitmap(), 0x8021);
        assert!(!Header::from_bits(0x80).is_hashmap_head());
        assert!(!node.is_hashmap_head());
        assert!(head.is_hashmap_head());
        assert!(hamt::HEAD_ARRAY_HEADER.is_hashmap_head());
    }
}

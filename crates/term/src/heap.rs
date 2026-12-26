//! Port of erts/emulator/beam/erl_process.h (process heap and stack fields), OTP-29.1.1.
use crate::erl_vm_h::{allocation_oom, hrelease_bump};
use crate::raw::OffHeapHeader;
use crate::{
    Atom, BIN_REF, ERTS_STC_FLG_SHADOW_PROC, ErlOffHeap, ErtsSignalPrivQueues, HeapAlloc,
    HeapWithOffHeap, NativeAbi, Node, PFlags, Term, TermBuilder, TermError, pflags, s_redzone,
};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use std::cell::UnsafeCell;

const LITERAL_HEAP_BIT: usize = MAPPED_WORDS;
const MAPPED_WORDS: usize = 1 << (usize::BITS - 1);

/// What an off-heap list node is: erts' list holds refc/writable binaries, magic references
/// and external things alike, told apart by the thing word.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OffHeapKind {
    /// A `BinRef` (`ProcBin`).
    BinRef,
    /// A magic reference thing (`ErtsMRefThing`).
    Magic,
    /// An external pid, port or reference thing (`ExternalThing`).
    Node,
}

/// The kind of an off-heap list node. A forwarded node keeps its type in the header of its copy.
#[inline]
pub(crate) fn off_heap_node_kind(node: usize) -> OffHeapKind {
    let mut header = OffHeapHeader::at(node).thing_word();
    if header & 3 == 2 {
        header = OffHeapHeader::at(((header & !3) as *const u64).addr()).thing_word();
    }
    match header & 63 {
        crate::REF => OffHeapKind::Magic,
        BIN_REF => OffHeapKind::BinRef,
        _ => OffHeapKind::Node,
    }
}

/// An off-heap list node as `insert_offheap` sees it.
// Port of erts/emulator/beam/erl_node_tables.c (insert_offheap: `thing_subtag` of each header),
// OTP-29.1.1.
pub enum OffHeapThing<'a> {
    /// `BIN_REF_SUBTAG`: "No need to".
    BinRef,
    /// `REF_SUBTAG`: a magic reference and its magic binary.
    Magic(&'a crate::MagicRef),
    /// An external pid, port or reference: the node table entry it references.
    External {
        /// `u.ext->node->sysname`.
        sysname: Atom,
        /// `u.ext->node->creation`.
        creation: u32,
    },
}

pub use crate::raw::copy::erts_debug_foreach_off_heap;

/// Whether an off-heap list node is a `BinRef`.
#[inline]
pub(crate) fn off_heap_node_is_bin_ref(node: usize) -> bool {
    off_heap_node_kind(node) == OffHeapKind::BinRef
}

/// Link an external thing at the head of an off-heap list, which takes over `node`'s counted
/// reference. External things add nothing to the list's overhead.
// Port of erts/emulator/beam/external.c (erts_ref_node_entry; `ohp->first = ...`), OTP-29.1.1.
pub(crate) fn link_node_thing(head: &mut usize, thing: *mut u64, node: Node) {
    let header = OffHeapHeader::from_ptr(thing);
    header.set_external_node(node.into_raw());
    header.set_next(*head);
    *head = thing as usize;
}

/// Link a magic reference thing at the head of an off-heap list, which takes over `owner`'s
/// counted reference, and charge `mb->orig_size` to the list's overhead.
// Port of erts/emulator/beam/erl_bif_unique.h (erts_mk_magic_ref: `ohp->first`,
// `OH_OVERHEAD`), OTP-29.1.1.
pub(crate) fn link_magic_thing(
    head: &mut usize,
    overhead: &mut u64,
    thing: *mut u64,
    owner: crate::MagicBin,
) {
    let words = (owner.orig_size() / 8) as u64;
    let header = OffHeapHeader::from_ptr(thing);
    header.set_opaque(crate::MagicBin::into_raw(owner) as u64);
    header.set_next(*head);
    *head = thing as usize;
    *overhead = overhead.saturating_add(words);
}

/// `MBUF(p)`, `MSO(p)` and `HEAP_TOP(p)` as `erts_nif_call_function` found them.
pub struct NifCallSaved {
    mbuf: crate::raw::heap_frag::MbufList,
    off_heap: ErlOffHeap,
    htop: *mut u64,
}

/// A process heap with an upward bump pointer and a downward stack pointer.
#[repr(C)]
pub struct ProcessHeap {
    /// The fixed native ABI fields share storage with this heap's cursors.
    pub abi: NativeAbi,
}

/// `ERTS_INVALID_HFRAG_PTR` (erl_gc.h) as the address the marks hold.
const INVALID_HFRAG: usize = crate::raw::heap_frag::INVALID_HFRAG_PTR;

/// Off-heap owners of temporary inline storage (`ErlOffHeap`).
// Port of erts/emulator/beam/erl_message.h (`ErlOffHeap`), OTP-29.1.1.
#[repr(transparent)]
#[derive(Default)]
pub(crate) struct OffHeapLists(pub(crate) ErlOffHeap);

const _: () = assert!(std::mem::size_of::<OffHeapLists>() == std::mem::size_of::<ErlOffHeap>());

impl Drop for OffHeapLists {
    fn drop(&mut self) {
        crate::gc::release_off_heap_chain(self.0.first);
    }
}

impl ProcessHeap {
    /// Release process-owned heap storage after the exit phases have finished.
    // Port of erts/emulator/beam/erl_gc.c:2101-2148 (erts_deallocate_young_generation) and
    // erl_process.c:13394-13482 (delete_process), OTP-29.1.1.
    pub fn clear_for_exit(&mut self) {
        crate::raw::clear_for_exit(self);
    }

    /// Visit the used heap-fragment areas of the saved messages (`p->msg_frag`) until `visit`
    /// returns `true`; whether it did.
    // Port of erts/emulator/beam/beam_bif_load.c (erts_check_copy_literals_gc_need: the
    // `p->msg_frag` walk), OTP-29.1.1.
    pub fn for_each_saved_message_fragment(&self, visit: impl FnMut(&[u64]) -> bool) -> bool {
        crate::message::saved_message_fragments(self.abi.msg_frag, visit)
    }

    /// Byte offset of `c_p->mbuf` in the heap, which starts `c_p`.
    // Port of erts/emulator/beam/erl_process.h (`mbuf`), OTP-29.1.1.
    pub const MBUF_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, mbuf);
    /// Byte offset of `c_p->mbuf_sz` in the heap, for the native GC-desired test.
    // Port of erts/emulator/beam/erl_gc.h:132-139 (ERTS_IS_GC_DESIRED), OTP-29.1.1.
    pub const MBUF_SZ_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, mbuf_sz);
    /// Byte offset of the process off-heap overhead field.
    pub const OFF_HEAP_OVERHEAD_OFFSET: usize = std::mem::offset_of!(ProcessHeap, abi)
        + std::mem::offset_of!(NativeAbi, off_heap)
        + std::mem::offset_of!(ErlOffHeap, overhead);
    /// Byte offset of `old_heap` in the heap, which starts `c_p`.
    pub const OLD_HEAP_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, old_heap);
    /// Byte offset of `old_htop` in the heap, which starts `c_p`.
    pub const OLD_HTOP_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, old_htop);
    /// Byte offset of `bin_old_vheap` in the heap, which starts `c_p`.
    pub const BIN_OLD_VHEAP_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, bin_old_vheap);
    /// Byte offset of `bin_vheap_sz` in the heap, which starts `c_p`.
    pub const BIN_VHEAP_SIZE_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, bin_vheap_sz);
    /// Byte offset of `c_p->common.id` in the heap, which starts `c_p`.
    pub const COMMON_ID_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, common.id);
    /// Byte offset of `c_p->state` in the heap, which starts `c_p`.
    pub const STATE_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, state);
    /// Byte offset of `c_p->def_arg_reg[5]` in the heap, which starts `c_p`.
    pub const DEF_ARG_REG5_OFFSET: usize = std::mem::offset_of!(ProcessHeap, abi)
        + std::mem::offset_of!(NativeAbi, def_arg_reg)
        + 5 * std::mem::size_of::<Term>();
    /// Byte offset of `c_p->sig_qs.save` in the heap, which starts `c_p`.
    pub const SIGQ_SAVE_OFFSET: usize = std::mem::offset_of!(ProcessHeap, abi)
        + std::mem::offset_of!(NativeAbi, sig_qs)
        + std::mem::offset_of!(ErtsSignalPrivQueues, save);

    /// Byte offset of `c_p->flags` ([`crate::pflags`]) in the heap, which starts `c_p`.
    pub const FLAGS_OFFSET: usize =
        std::mem::offset_of!(ProcessHeap, abi) + std::mem::offset_of!(NativeAbi, flags);

    /// `!(c_p->flags & F_DISABLE_GC)`: collection may run.
    #[inline(always)]
    pub fn gc_enabled(&self) -> bool {
        !self.abi.flags.intersects(pflags::F_DISABLE_GC)
    }

    /// Clear (`true`) or set (`false`) `F_DISABLE_GC`.
    #[inline(always)]
    pub fn set_gc_enabled(&mut self, enabled: bool) {
        self.set_flag(pflags::F_DISABLE_GC, !enabled);
    }

    /// `c_p->flags & F_FORCE_GC`: the next collection opportunity collects.
    #[inline(always)]
    pub fn force_gc(&self) -> bool {
        self.abi.flags.intersects(pflags::F_FORCE_GC)
    }

    /// Set or clear `F_FORCE_GC`.
    #[inline(always)]
    pub fn set_force_gc(&mut self, on: bool) {
        self.set_flag(pflags::F_FORCE_GC, on);
    }

    /// Set or clear one `F_*` bit of `c_p->flags`.
    #[inline(always)]
    pub fn set_flag(&mut self, flag: PFlags, on: bool) {
        if on {
            self.abi.flags |= flag;
        } else {
            self.abi.flags &= !flag;
        }
    }

    /// Whether `flag` (an `F_*` bit) is set in `c_p->flags`.
    #[inline(always)]
    pub fn has_flag(&self, flag: PFlags) -> bool {
        self.abi.flags.intersects(flag)
    }

    /// Create a heap with 64 words, including stack space.
    pub fn new() -> Self {
        Self::with_words(64)
    }
    /// Create a heap of the specified word capacity.
    pub fn with_words(words: usize) -> Self {
        let mut heap = Self::empty_fields();
        let base = crate::raw::heap_words::heap_alloc(ErtsAlcType::HEAP, words);
        heap.set_young_heap(base, words);
        heap.abi.htop = base;
        heap.abi.stop = heap.abi.hend;
        heap.abi.high_water = base;
        heap
    }

    /// The fields of a heap that owns no block, for the constructors.
    #[inline(always)]
    fn empty_fields() -> Self {
        Self {
            abi: NativeAbi::default(),
        }
    }

    /// The heap fields of the invalid-PID process in a NIF message environment.
    // Port of erts/emulator/beam/erl_nif.c (setup_nif_env), OTP-29.1.1.
    pub fn nif_phony_process() -> std::mem::ManuallyDrop<Self> {
        static PHONY_HEAP: [u64; 32] = [0; 32];
        let start = PHONY_HEAP.as_ptr().cast_mut();
        let end = start.wrapping_add(s_redzone());
        let mut process = Self::empty_fields();
        *process.abi.common.id.get_mut() = crate::ptab::INVALID_PID.tagged_word();
        process.abi.heap = start;
        process.abi.htop = start;
        process.abi.hend = end;
        process.abi.stop = end;
        std::mem::ManuallyDrop::new(process)
    }

    /// The heap fields of a process `erts_init_empty_process` sets up: no heap block
    /// (`p->heap = NULL`), so HAlloc builds in heap fragments.
    // Port of erts/emulator/beam/erl_process.c:13205 (erts_init_empty_process), OTP-29.1.1.
    pub fn empty_process() -> Self {
        Self::empty_fields()
    }

    /// Free the off-heap objects and heap fragments of an empty process.
    // Port of erts/emulator/beam/erl_process.c:13373 (erts_cleanup_empty_process:
    // erts_cleanup_offheap_list of `off_heap.first` and `wrt_bins`, free_message_buffer of
    // `mbuf`), OTP-29.1.1.
    pub fn erts_cleanup_empty_process(&mut self) {
        crate::gc::release_off_heap_chain(self.abi.off_heap.first);
        self.abi.off_heap = ErlOffHeap::default();
        crate::gc::release_off_heap_chain(std::mem::take(&mut self.abi.wrt_bins));
        drop(self.abi.mbuf.take());
        self.abi.mbuf_sz = 0;
    }

    /// Whether an empty process holds heap fragments or off-heap objects
    /// (`p->mbuf || p->off_heap.first`).
    // Port of erts/emulator/beam/erl_db_util.c (cleanup_match_pseudo_process), OTP-29.1.1.
    pub fn has_mbuf_or_off_heap(&self) -> bool {
        !self.abi.mbuf.is_empty() || self.abi.off_heap.first != 0
    }

    /// Free an independent NIF environment's off-heap objects and fragments.
    // Port of erts/emulator/beam/erl_nif.c (enif_clear_env), OTP-29.1.1.
    #[inline]
    pub fn clear_nif_message_heap(&mut self) {
        // The phony process has no heap of its own, so every off-heap object it holds is in a
        // fragment.
        if self.abi.mbuf.is_empty() {
            debug_assert!(self.abi.off_heap.first == 0 && self.abi.wrt_bins == 0);
            return;
        }
        crate::gc::release_off_heap_chain(self.abi.off_heap.first);
        self.abi.off_heap = ErlOffHeap::default();
        crate::gc::release_off_heap_chain(std::mem::take(&mut self.abi.wrt_bins));
        drop(self.abi.mbuf.take());
        self.abi.mbuf_sz = 0;
    }

    /// Empty cached heap state of an initialized dirty shadow process.
    // Port of erts/emulator/beam/erl_process.c (erts_init_empty_process), OTP-29.1.1.
    pub fn empty_dirty_shadow() -> Self {
        let mut shadow = Self::empty_fields();
        shadow.abi.static_flags = ERTS_STC_FLG_SHADOW_PROC;
        shadow
    }

    /// Copy the heap cursors and backing-block references cached by `c_p` into its shadow.
    // Port of erts/emulator/beam/erl_nfunc_sched.h (erts_cache_dirty_shadow_proc), OTP-29.1.1.
    pub fn dirty_shadow_view(&self) -> Self {
        let mut shadow = Self::empty_dirty_shadow();
        *shadow.abi.common.id.get_mut() = self
            .abi
            .common
            .id
            .load(std::sync::atomic::Ordering::Relaxed);
        shadow.cache_dirty_shadow(self);
        shadow
    }

    /// Refresh the shadow's heap state after its fragments have moved to the real process.
    // Port of erts/emulator/beam/erl_nfunc_sched.h:249-273 (erts_cache_dirty_shadow_proc),
    // OTP-29.1.1.
    pub fn cache_dirty_shadow(&mut self, process: &Self) {
        self.abi.htop = process.abi.htop;
        self.abi.stop = process.abi.stop;
        self.abi.heap = process.abi.heap;
        self.abi.hend = process.abi.hend;
        self.abi.abandoned_heap = process.abi.abandoned_heap;
        self.abi.heap_sz = process.abi.heap_sz;
        self.abi.high_water = process.abi.high_water;
        // Beyond erts (map token): the shadow runs no Erlang code, so it holds no
        // token; a copy would let two process structures name the same block as unique.
        self.abi.uniq_map = 0;
        self.abi.old_heap = process.abi.old_heap;
        self.abi.old_htop = process.abi.old_htop;
        self.abi.old_hend = process.abi.old_hend;
    }

    /// Number of words consumed by heap objects.
    pub fn used_words(&self) -> usize {
        self.htop_index()
    }
    /// Return the current heap top and stack boundary for a VM-local bump cursor.
    /// The pointers remain valid until this heap collects or grows.
    pub fn heap_cursor(&self) -> (*mut u64, *mut u64) {
        (self.abi.htop, self.abi.stop)
    }
    /// `HEAP_LIMIT(p)`: the address `HAlloc` may fill the young heap up to.
    // Port of erts/emulator/beam/erl_process.h:990-998 (HEAP_LIMIT), OTP-29.1.1.
    #[inline(always)]
    pub fn heap_limit(&self) -> *mut u64 {
        self.abi.heap.wrapping_add(self.heap_limit_words())
    }
    /// `MBUF(p)` as `(fragment, mem, used_size, alloc_size)`, or `None` without heap fragments.
    // Port of erts/emulator/beam/erl_process.h (MBUF), OTP-29.1.1.
    #[inline(always)]
    pub fn mbuf_head(&self) -> Option<(*mut crate::message::HeapFragment, *mut u64, usize, usize)> {
        let bp = self.abi.mbuf.head()?;
        Some((bp.as_ptr(), bp.mem(), bp.used_size(), bp.alloc_size()))
    }
    /// Set `MBUF(p)->used_size` and move `p->mbuf_sz` by the same amount.
    // Port of erts/emulator/beam/erl_nif.c:573-590 (flush_env, the heap fragment arm),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn set_mbuf_head_used(&mut self, used: usize) {
        let bp = self
            .abi
            .mbuf
            .head()
            .expect("flush_env with a heap fragment");
        debug_assert!(used <= bp.alloc_size());
        self.abi.mbuf_sz = (self.abi.mbuf_sz + used).wrapping_sub(bp.used_size());
        bp.set_used_size(used);
    }
    /// Return the start and end of the young heap allocation.
    pub fn heap_bounds(&self) -> (*mut u64, *mut u64) {
        (self.abi.heap, self.abi.hend)
    }
    /// Publish an allocated young generation in `Process` after allocation or resizing.
    pub(crate) fn set_young_heap(&mut self, base: *mut u64, words: usize) {
        self.abi.heap = base;
        self.abi.hend = base.wrapping_add(words);
        self.abi.heap_sz = words;
    }

    /// Detach the old generation when a major collection or process exit will free it.
    pub(crate) fn take_old_heap(&mut self) -> *mut u64 {
        self.abi.old_htop = std::ptr::null_mut();
        self.abi.old_hend = std::ptr::null_mut();
        std::mem::replace(&mut self.abi.old_heap, std::ptr::null_mut())
    }
    /// Mature boundary as an index in the current young heap.
    pub(crate) fn high_water_index(&self) -> usize {
        (self.abi.high_water as usize).wrapping_sub(self.abi.heap as usize) >> 3
    }
    /// Set the mature boundary after collection.
    pub(crate) fn set_high_water_index(&mut self, index: usize) {
        self.abi.high_water = self.abi.heap.wrapping_add(index);
    }
    /// Everything on the young heap counts as moved by the last collection from now on.
    pub fn raise_high_water(&mut self) {
        self.abi.high_water = self.abi.htop;
    }
    /// Return the address of the young-heap high-water boundary.
    pub fn high_water_ptr(&self) -> *mut u64 {
        self.abi.high_water
    }
    /// Commit a VM-local cursor before collection or another heap allocator runs.
    pub fn set_heap_top(&mut self, top: *mut u64) {
        let base = self.abi.heap as usize;
        let address = top as usize;
        // The cursor is the BIF's own bump of the native HTOP (erts stores `HEAP_TOP` unchecked),
        // so the range test is a debug check, not a release cost on every light BIF.
        debug_assert!(
            address >= base && address <= base + self.stop_index() * 8,
            "heap top={address:#x} base={base:#x} stop={:#x} end={:#x}",
            base + self.stop_index() * 8,
            self.abi.hend as usize,
        );
        debug_assert_eq!((address - base) % 8, 0);
        self.set_htop_index((address - base) / 8);
    }
    /// The young heap top as a word index from the heap base.
    #[inline(always)]
    pub(crate) fn htop_index(&self) -> usize {
        (self.abi.htop as usize).wrapping_sub(self.abi.heap as usize) >> 3
    }
    /// Sets the young heap top from a word index.
    #[inline(always)]
    pub(crate) fn set_htop_index(&mut self, index: usize) {
        self.abi.htop = self.abi.heap.wrapping_add(index);
    }
    /// The stack pointer as a word index from the heap base.
    #[inline(always)]
    pub(crate) fn stop_index(&self) -> usize {
        (self.abi.stop as usize).wrapping_sub(self.abi.heap as usize) >> 3
    }
    /// Sets the stack pointer from a word index.
    #[inline(always)]
    pub(crate) fn set_stop_index(&mut self, index: usize) {
        self.abi.stop = self.abi.heap.wrapping_add(index);
    }
    /// The young heap top as an address, `c_p->htop`.
    #[inline(always)]
    pub fn heap_top_addr(&self) -> usize {
        self.abi.htop as usize
    }
    /// Young heap top as a word index.
    #[inline]
    pub fn heap_top_index(&self) -> usize {
        self.htop_index()
    }
    /// Stack pointer as a word index.
    #[inline]
    pub fn stack_index(&self) -> usize {
        self.stop_index()
    }
    /// Capacity of the heap fragments in words (`mbuf_sz`), as [`ProcessHeap::gc_desired`]
    /// compares it.
    #[inline]
    pub fn mbuf_size(&self) -> usize {
        self.abi.mbuf_sz
    }
    /// Address of the word at `index` in the young heap block.
    #[inline]
    pub fn word_address(&self, index: usize) -> *mut u64 {
        self.abi.heap.wrapping_add(index)
    }
    /// Commit the native Erlang stack pointer before collection or interpretation.
    pub fn set_stack_pointer(&mut self, stop: *mut u64) {
        let base = self.abi.heap as usize;
        let address = stop as usize;
        assert!(address >= base && address <= self.abi.hend as usize);
        assert_eq!((address - base) % 8, 0);
        let index = (address - base) / 8;
        assert!(index >= self.htop_index());
        self.set_stop_index(index);
    }
    /// Reserve stack words from the high end.
    pub fn reserve_stack(&mut self, words: usize) -> bool {
        if words > self.free_words() {
            return false;
        }
        self.set_stop_index(self.stop_index() - (words));
        true
    }
    /// Start of `erts_nif_call_function` for a process: the heap fragments and the off-heap
    /// list the call allocates are separate from the process's own.
    // Port of erts/emulator/beam/erl_nif.c:5440-5452 (erts_nif_call_function, `p != NULL`),
    // OTP-29.1.1: `orig_hf = MBUF(p); orig_oh = MSO(p); orig_htop = HEAP_TOP(p);
    // MBUF(p) = NULL; clear_offheap(&MSO(p));`.
    pub fn begin_nif_call(&mut self) -> NifCallSaved {
        NifCallSaved {
            mbuf: self.abi.mbuf.take(),
            off_heap: std::mem::take(&mut self.abi.off_heap),
            htop: self.abi.htop,
        }
    }

    /// End of `erts_nif_call_function`: free what the call allocated and restore the saved
    /// process state. `p->mbuf_sz` keeps the words the call allocated (nothing in erts
    /// subtracts them), so `MBUF_SIZE(p)` stays an upper bound of the fragment sizes.
    // Port of erts/emulator/beam/erl_nif.c:5460-5473 (erts_nif_call_function, `p != NULL`),
    // OTP-29.1.1: `erts_cleanup_offheap(&MSO(p)); free_message_buffer(MBUF(p));
    // MBUF(p) = orig_hf; MSO(p) = orig_oh; HEAP_TOP(p) = orig_htop;`.
    pub fn end_nif_call(&mut self, saved: NifCallSaved) {
        crate::gc::release_off_heap_chain(self.abi.off_heap.first);
        drop(std::mem::replace(&mut self.abi.mbuf, saved.mbuf));
        self.abi.off_heap = saved.off_heap;
        self.abi.htop = saved.htop;
    }
    /// The heap fragments of `c_p->mbuf`, newest first, as `(mem, used_size)`.
    #[inline]
    pub(crate) fn mbufs(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.abi
            .mbuf
            .iter()
            .map(|bp| (bp.mem() as usize, bp.used_size()))
    }

    /// `[mem, mem + used_size)` of the newest heap fragment, empty without one.
    #[inline]
    pub(crate) fn newest_fragment(&self) -> (u64, u64) {
        self.mbufs().next().map_or((0, 0), |(mem, used)| {
            (mem as u64, (mem + used * size_of::<u64>()) as u64)
        })
    }

    /// `p->off_heap.first`, then `bp->off_heap.first` of each fragment of `p->mbuf`: the lists
    /// `insert_process` hands to `insert_offheap` as `HEAP_REF`.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_process), OTP-29.1.1.
    pub fn debug_off_heap_lists(&self) -> impl Iterator<Item = usize> + '_ {
        std::iter::once(self.abi.off_heap.first)
            .chain(self.abi.mbuf.iter().map(|bp| bp.off_heap_first()))
    }

    /// Every area of young objects outside the young heap block, as `(start address, used
    /// words)`: the `mbuf` fragments and the abandoned heap.
    pub(crate) fn heap_frag_areas(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.mbufs()
            .chain(self.abandoned_heap().map(|heap| (heap.start, heap.used)))
    }

    /// Whether `address` lies in the used words of a heap fragment area
    /// ([`ProcessHeap::heap_frag_areas`]).
    pub(crate) fn in_heap_frag_area(&self, address: usize) -> bool {
        self.heap_frag_areas()
            .any(|(start, used)| address >= start && address < start.saturating_add(used * 8))
    }

    /// Link a standalone message buffer to this process's `mbuf`.
    // Port of erts/emulator/beam/erl_message.c:563 (erts_link_mbuf_to_proc), OTP-29.1.1.
    pub fn link_message_buffer(&mut self, mut fragment: crate::message::NodeFragment) {
        let last = fragment.fragment_mut().save_fragment_chain(self);
        self.abi.mbuf.prepend_with_tail(fragment.into_mbuf(), last);
    }

    /// Flush the heap a dirty job built directly into this process's free heap window.
    // Port of erts/emulator/beam/erl_nfunc_sched.h (erts_flush_dirty_shadow_proc), OTP-29.1.1.
    pub fn flush_dirty_shadow(&mut self, source: &mut ProcessHeap) {
        debug_assert!(source.abi.static_flags.intersects(ERTS_STC_FLG_SHADOW_PROC));
        debug_assert_eq!(source.abi.stop, self.abi.stop);
        debug_assert_eq!(source.abi.heap, self.abi.heap);
        debug_assert_eq!(source.abi.hend, self.abi.hend);
        debug_assert_eq!(source.abi.abandoned_heap, self.abi.abandoned_heap);
        debug_assert_eq!(source.abi.heap_sz, self.abi.heap_sz);
        debug_assert_eq!(source.abi.high_water, self.abi.high_water);
        debug_assert_eq!(source.abi.old_heap, self.abi.old_heap);
        debug_assert_eq!(source.abi.old_htop, self.abi.old_htop);
        debug_assert_eq!(source.abi.old_hend, self.abi.old_hend);
        debug_assert!(self.abi.htop <= source.abi.htop && source.abi.htop <= self.abi.stop);

        self.abi.htop = source.abi.htop;
        self.abi.mbuf.prepend(source.abi.mbuf.take());
        self.abi.mbuf_sz += source.abi.mbuf_sz;
        source.abi.mbuf_sz = 0;
        self.absorb_fragment_owners(source);
    }

    /// Words of message data held by a standalone message heap: the used part of its block
    /// and of each heap fragment.
    // Port of erts/emulator/beam/erl_message.h (erts_msg_attached_data_size), OTP-29.1.1.
    pub fn message_data_size(&self) -> usize {
        self.mbufs()
            .map(|(_, used)| used)
            .fold(self.htop_index(), usize::saturating_add)
    }

    /// Link the off-heap objects of a message fragment into this process's off-heap list
    /// and add its virtual binary heap overhead.
    // Port of erts/emulator/beam/erl_message.c:980-990 (erts_save_message_in_proc) and
    // erl_gc.c:2524 (OH_OVERHEAD in erts_copy_one_frag), OTP-29.1.1.
    pub(crate) fn absorb_fragment_owners(&mut self, source: &mut ProcessHeap) {
        self.abi.off_heap.overhead = self
            .abi
            .off_heap
            .overhead
            .saturating_add(source.abi.off_heap.overhead);
        source.abi.off_heap.overhead = 0;
        Self::prepend_bin_ref_chain(
            &mut self.abi.off_heap.first,
            std::mem::take(&mut source.abi.off_heap.first),
        );
        Self::prepend_bin_ref_chain(
            &mut self.abi.wrt_bins,
            std::mem::take(&mut source.abi.wrt_bins),
        );
        self.abi.bin_old_vheap = self
            .abi
            .bin_old_vheap
            .saturating_add(std::mem::take(&mut source.abi.bin_old_vheap));
    }

    /// Transfer one message fragment's off-heap list and its overhead.
    // Port of erts/emulator/beam/erl_message.c:980-990 (erts_save_message_in_proc), OTP-29.1.1.
    pub(crate) fn absorb_message_off_heap(&mut self, source: ErlOffHeap) {
        Self::prepend_bin_ref_chain(&mut self.abi.off_heap.first, source.first);
        self.abi.off_heap.overhead = self.abi.off_heap.overhead.saturating_add(source.overhead);
    }

    fn prepend_bin_ref_chain(head: &mut usize, prefix: usize) {
        if prefix == 0 {
            return;
        }
        let mut tail = prefix;
        loop {
            let next = OffHeapHeader::at(tail).next();
            if next == 0 {
                break;
            }
            tail = next;
        }
        OffHeapHeader::at(tail).set_next(*head);
        *head = prefix;
    }
    /// Number of off-heap binary owners retained by this process.
    pub fn off_heap_count(&self) -> usize {
        Self::bin_ref_chain_count(self.abi.off_heap.first)
            + Self::bin_ref_chain_count(self.abi.wrt_bins)
    }

    fn bin_ref_chain_count(mut head: usize) -> usize {
        let mut count = 0;
        while head != 0 {
            count += usize::from(off_heap_node_is_bin_ref(head));
            head = OffHeapHeader::at(head).next();
        }
        count
    }

    /// Number of bytes in the process's retained non-writable binaries.
    pub fn off_heap_binary_bytes(&self) -> u64 {
        let mut bytes = 0u64;
        let mut head = self.abi.off_heap.first;
        while head != 0 {
            let header = OffHeapHeader::at(head);
            if off_heap_node_is_bin_ref(head) {
                bytes = bytes.saturating_add(header.bin_ref_capacity());
            }
            head = header.next();
        }
        bytes
    }

    /// Size the process-info list of binary references or magic references.
    // Port of erts/emulator/beam/erl_bif_info.c (erts_bld_bin_list, bld_magic_ref_bin_list),
    // OTP-29.1.1.
    pub fn process_info_bin_list_words(&self, magic: bool) -> usize {
        crate::raw::process_info_bin_list(self, magic, None).0
    }

    /// Return one `(identity, byte length, refcount)` per retained binary reference.
    pub fn off_heap_binary_info(&self) -> Vec<(usize, usize, usize)> {
        let mut info = Vec::new();
        crate::raw::for_each_process_info_binary(self, false, |binary, size| {
            info.push((
                binary,
                size,
                crate::raw::process_info_binary_refcount(binary, false),
            ));
        });
        info
    }

    /// Minimum virtual binary heap capacity, in machine words.
    pub fn min_bin_vheap_size(&self) -> u64 {
        self.abi.min_vheap_size
    }

    /// Current young virtual binary heap usage, in machine words.
    pub fn bin_vheap_used(&self) -> u64 {
        self.abi.off_heap.overhead
    }

    /// Current old virtual binary heap usage, in machine words.
    pub fn bin_old_vheap_used(&self) -> u64 {
        self.abi.bin_old_vheap
    }

    /// Old virtual binary heap usage plus off-heap overhead used by `max_heap_size`.
    // Port of erts/emulator/beam/erl_gc.c:3730 (`has_reached_max_heap_size`), OTP-29.1.1.
    pub fn max_heap_off_heap_words(&self) -> u64 {
        self.abi.bin_old_vheap + self.abi.off_heap.overhead
    }

    /// Current young virtual binary heap block size, in machine words.
    pub fn bin_vheap_block_size(&self) -> u64 {
        self.abi.bin_vheap_sz
    }

    /// Current old virtual binary heap block size, in machine words.
    pub fn bin_old_vheap_block_size(&self) -> u64 {
        self.abi.bin_old_vheap_sz
    }

    /// Initialize the binary virtual heap at the process's normalized minimum.
    // Port of erts/emulator/beam/erl_process.c:12563,12606 (erl_create_process), OTP-29.1.1.
    pub fn init_bin_vheap_size(&mut self, words: u64) {
        self.abi.min_vheap_size = words;
        self.abi.bin_vheap_sz = words;
        self.abi.bin_old_vheap_sz = words;
    }

    /// Whether off-heap binary overhead has reached the young virtual heap limit.
    // Port of erts/emulator/beam/erl_gc.h:132-139 (ERTS_IS_GC_DESIRED), OTP-29.1.1.
    #[inline(always)]
    pub fn bin_vheap_gc_due(&self) -> bool {
        self.abi.off_heap.overhead > self.abi.bin_vheap_sz
    }

    /// Whether the code after a light BIF collects because of the heap fragments, if the BIF puts
    /// `words` more words there. The code for x86-64 compares the words with the free bytes.
    // Port of erts/emulator/beam/jit/x86/instr_bif.cpp and jit/arm/instr_bif.cpp
    // (emit_call_light_bif_shared: ERTS_IS_GC_DESIRED_INTERNAL), OTP-29.1.1.
    #[inline]
    pub fn fragments_gc_due(&self, words: usize) -> bool {
        let free = self.abi.stop.addr() as isize - self.abi.htop.addr() as isize;
        let fragments = (self.abi.mbuf_sz + words) as isize;
        if cfg!(target_arch = "x86_64") {
            free < fragments + 3
        } else {
            free >> 3 < fragments
        }
    }

    /// A BIF disables collection to trap: keep its `live_hf_end` as `c_p->live_hf_end`.
    // Port of erts/emulator/beam/erl_gc.c:428-436 (erts_gc_after_bif_call_lhf: the first trap
    // with F_DISABLE_GC saves live_hf_end), OTP-29.1.1.
    pub fn save_live_frags_mark(&mut self, live_hf_end: usize) {
        if self.abi.live_hf_end == INVALID_HFRAG {
            self.abi.live_hf_end = live_hf_end;
        }
    }

    /// The `live_hf_end` `garbage_collect` works with: the argument its caller passed
    /// (`ERTS_INVALID_HFRAG_PTR` for every caller but `erts_gc_after_bif_call_lhf`), replaced
    /// by `c_p->live_hf_end` when a trapped BIF saved one. The fragments in front of it on
    /// `c_p->mbuf` are completely live.
    // Port of erts/emulator/beam/erl_gc.c:418-478 (erts_gc_after_bif_call_lhf) and
    // erl_gc.c:796-798, 935 (garbage_collect: `else if (p->live_hf_end != INVALID)` and the
    // reset at the end), OTP-29.1.1.
    pub(crate) fn gc_live_hf_end(
        &mut self,
        live_hf_end: usize,
    ) -> Option<*mut crate::raw::heap_frag::ErlHeapFragment> {
        let saved = std::mem::replace(&mut self.abi.live_hf_end, INVALID_HFRAG);
        let mark = if self.has_abandoned_heap() {
            INVALID_HFRAG
        } else if saved != INVALID_HFRAG {
            saved
        } else {
            live_hf_end
        };
        (mark != INVALID_HFRAG).then_some(mark as *mut crate::raw::heap_frag::ErlHeapFragment)
    }
}
impl Default for ProcessHeap {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ProcessHeap {
    fn drop(&mut self) {
        if self.abi.static_flags.intersects(ERTS_STC_FLG_SHADOW_PROC) {
            // erl_process.c (erts_cleanup_empty_process): the real process owns the heaps.
            crate::gc::release_off_heap_chain(self.abi.off_heap.first);
            crate::gc::release_off_heap_chain(self.abi.wrt_bins);
        } else {
            self.clear_for_exit();
        }
    }
}
enum HeapChunk {
    Ordinary(Vec<UnsafeCell<u64>>),
    Literal(crate::literal::LiteralChunk),
}

impl HeapChunk {
    fn new(words: usize, literal: bool) -> Option<Self> {
        if literal {
            crate::literal::allocate_chunk(words).map(Self::Literal)
        } else {
            Some(Self::Ordinary(Vec::with_capacity(words)))
        }
    }

    fn as_ptr(&self) -> *const UnsafeCell<u64> {
        match self {
            Self::Ordinary(chunk) => chunk.as_ptr(),
            Self::Literal(chunk) => chunk.as_ptr().cast(),
        }
    }

    fn capacity(&self) -> usize {
        match self {
            Self::Ordinary(chunk) => chunk.capacity(),
            Self::Literal(chunk) => chunk.capacity(),
        }
    }

    fn truncate(&mut self, words: usize) {
        if let Self::Ordinary(chunk) = self {
            chunk.truncate(words);
        }
    }

    fn initialize_until(&mut self, start: usize, end: usize) -> bool {
        match self {
            Self::Ordinary(chunk) => {
                chunk.resize_with(end, || UnsafeCell::new(0));
                true
            }
            Self::Literal(chunk) => chunk.initialize_words(start, end),
        }
    }
}

/// Growable heap whose separately allocated chunks never move.
pub struct VecHeap {
    // Each chunk reserves its full capacity up front and never grows past it, so words
    // handed out stay put; only words actually allocated are initialized.
    chunks: Vec<HeapChunk>,
    off_heap: ErlOffHeap,
    used: usize,
    total_used: usize,
    chunk_words: usize,
}

impl VecHeap {
    /// Create a standalone heap.
    pub fn new() -> Self {
        Self::with_initial_chunk_words(1024)
    }

    /// Create a growable heap whose first chunk has `words` capacity.
    pub fn with_initial_chunk_words(words: usize) -> Self {
        let words = words.max(1);
        Self {
            chunks: Vec::new(),
            off_heap: ErlOffHeap::default(),
            used: 0,
            total_used: 0,
            chunk_words: words,
        }
    }

    /// Number of chunks the heap holds.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Clear allocated values and reuse the first chunk at the given initial capacity.
    pub fn reset(&mut self, initial_chunk_words: usize) {
        while self.chunks.len() > 1 {
            let chunk = self.chunks.pop().unwrap();
            #[cfg(any(feature = "validate-terms", debug_assertions))]
            crate::validate::forget_stable_range(chunk.as_ptr() as usize);
            drop(chunk);
        }
        crate::gc::release_off_heap_chain(self.off_heap.first);
        self.off_heap = ErlOffHeap::default();
        self.used = 0;
        self.total_used = 0;
        let literal = self.chunk_words & LITERAL_HEAP_BIT;
        self.chunk_words = initial_chunk_words.max(1) | literal;
    }
    /// Create a stable heap for module literal terms.
    pub fn new_literal() -> Self {
        let mut heap = Self::new();
        heap.chunk_words |= LITERAL_HEAP_BIT;
        heap
    }
    fn with_literal_chunk_words(words: usize) -> Self {
        let mut heap = Self::with_initial_chunk_words(words);
        heap.chunk_words |= LITERAL_HEAP_BIT;
        heap
    }
    fn is_literal_area(&self) -> bool {
        self.chunk_words & LITERAL_HEAP_BIT != 0
    }
    fn next_chunk_words(&self) -> usize {
        self.chunk_words & !LITERAL_HEAP_BIT
    }
    /// Number of allocated words.
    /// `off_heap.first` of the heap: the chain of its off-heap things.
    pub fn off_heap_first(&self) -> usize {
        self.off_heap.first
    }

    pub fn used_words(&self) -> usize {
        self.total_used
    }
    /// Whether a pointer belongs to any allocation in this area.
    pub fn contains(&self, ptr: *const u64) -> bool {
        let address = ptr as usize;
        self.chunks.iter().any(|chunk| {
            address >= chunk.as_ptr() as usize
                && address < (chunk.as_ptr() as usize + chunk.capacity() * 8)
        })
    }
    /// Address ranges occupied by initialized or reserved heap chunks.
    pub fn pointer_ranges(&self) -> Vec<(usize, usize)> {
        self.chunks
            .iter()
            .map(|chunk| {
                let start = chunk.as_ptr() as usize;
                (start, start.saturating_add(chunk.capacity() * 8))
            })
            .collect()
    }

    /// Move the loader's staging heap into one `ErtsLiteralArea`, relocating its table entries.
    // Port of erts/emulator/beam/beam_file.c (beamfile_move_literals), OTP-29.1.1.
    pub fn move_literals<'a>(
        mut self,
        roots: impl Iterator<Item = &'a mut Term>,
    ) -> crate::LiteralAreaOwner {
        assert!(!self.is_literal_area());
        let mut fragments = self.chunks.iter().map(|chunk| match chunk {
            HeapChunk::Ordinary(words) => (words.as_ptr() as usize, words.len()),
            HeapChunk::Literal(_) => unreachable!("loader fragments use ordinary heap storage"),
        });
        crate::gc::move_literals(
            self.total_used,
            &mut fragments,
            &mut self.off_heap.first,
            roots,
        )
    }
}

/// `move_literal_entries`: moves the fragments of each literal into one `ErtsLiteralArea` and
/// relocates each literal's root (`erts_move_multi_frags`). The fragments keep no off-heap
/// objects afterwards; the caller frees them (`free_literal_fragment`).
// Port of erts/emulator/beam/beam_file.c:2001-2028 (move_literal_entries) and copy.c
// (erts_move_multi_frags), OTP-29.1.1.
pub fn move_literal_entries(
    entries: &mut [(crate::LiteralFragments, &mut Term)],
) -> crate::LiteralAreaOwner {
    let words = entries.iter().map(|(frags, _)| frags.used_frag_sz()).sum();
    let fragments: Vec<(usize, usize)> = entries
        .iter()
        .flat_map(|(frags, _)| frags.areas())
        .collect();
    let mut off_heap = 0;
    let area = crate::gc::move_literals(
        words,
        fragments.into_iter(),
        &mut off_heap,
        entries.iter_mut().map(|(_, root)| &mut **root),
    );
    for (frags, _) in entries.iter() {
        frags.forget_off_heap();
    }
    area
}

impl Default for VecHeap {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for VecHeap {
    fn drop(&mut self) {
        crate::gc::release_off_heap_chain(self.off_heap.first);
        #[cfg(any(feature = "validate-terms", debug_assertions))]
        for chunk in &self.chunks {
            crate::validate::forget_stable_range(chunk.as_ptr() as usize);
        }
    }
}
impl HeapAlloc for VecHeap {
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        if ptr == endp {
            return;
        }
        let chunk = self
            .chunks
            .last_mut()
            .expect("HRelease of an allocated block");
        let used = self.used;
        hrelease_bump(chunk.as_ptr().cast(), &mut self.used, endp, ptr);
        self.total_used -= used - self.used;
        // `move_literals` walks every initialized word of an ordinary chunk.
        chunk.truncate(self.used);
    }
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let needed = self.used.checked_add(words)?;
        if self.chunks.is_empty() || needed > self.chunks.last()?.capacity() {
            let size = self.next_chunk_words().max(words);
            // erts hands out heap words uninitialized (erl_alloc.c); reserving without
            // zeroing keeps a short-lived heap from touching its whole first chunk.
            self.chunks
                .push(HeapChunk::new(size, self.is_literal_area())?);
            self.used = 0;
            let literal_bit = self.chunk_words & LITERAL_HEAP_BIT;
            self.chunk_words = self.next_chunk_words().saturating_mul(2) | literal_bit;
            // g_asan: literal areas and other VecHeaps stay address-stable.
            #[cfg(any(feature = "validate-terms", debug_assertions))]
            if let Some(chunk) = self.chunks.last() {
                crate::validate::note_stable_range(chunk.as_ptr() as usize, chunk.capacity() * 8);
            }
        }
        let chunk = self.chunks.last_mut()?;
        let end = self.used + words;
        // Within the reserved capacity: the buffer does not move.
        if !chunk.initialize_until(self.used, end) {
            return None;
        }
        let ptr = chunk
            .as_ptr()
            .wrapping_add(self.used)
            .cast::<u64>()
            .cast_mut();
        self.used += words;
        self.total_used += words;
        Some(ptr)
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        OffHeapHeader::from_ptr(bin_ref).set_next(self.off_heap.first);
        self.off_heap.first = bin_ref as usize;
        if let Some(owner) = owner {
            std::mem::forget(owner);
        }
        self.off_heap.overhead = self.off_heap.overhead.saturating_add(overhead_words);
    }
    fn add_bin_vheap(&mut self, _words: u64) {}
    fn supports_writable_binary(&self) -> bool {
        true
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.off_heap.first, thing, node);
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        link_magic_thing(
            &mut self.off_heap.first,
            &mut self.off_heap.overhead,
            thing,
            owner,
        );
    }
    fn supports_magic(&self) -> bool {
        true
    }
}

impl HeapWithOffHeap for VecHeap {
    #[inline]
    fn off_heap(&mut self) -> &mut ErlOffHeap {
        &mut self.off_heap
    }
}

/// A single fixed-size heap block served by `temp_alloc` and released with its off-heap owners.
///
/// Port of `db_alloc_tmp_uncompressed` / `db_free_tmp_uncompressed` in
/// `erts/emulator/beam/erl_db_util.c`, OTP-29.1.1: one temporary allocation holds the tuple
/// words, and its independent off-heap chain is cleaned before the allocation is freed.
pub struct TemporaryHeap {
    block: AllocBlock,
    capacity: usize,
    used: usize,
    off_heap: ErlOffHeap,
}

impl TemporaryHeap {
    /// Allocate one `ERTS_ALC_T_TMP` block with capacity for `words` heap words.
    pub fn new(words: usize) -> Self {
        let allocation_words = words.checked_add(2).unwrap_or_else(|| {
            arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::TMP, usize::MAX)
        });
        let mut block = AllocBlock::new(ErtsAlcType::TMP, allocation_words);
        block.as_mut_slice()[..2].fill(0);
        block.as_mut_slice()[1] = words as u64;
        #[cfg(any(feature = "validate-terms", debug_assertions))]
        crate::validate::note_stable_range(block.as_mut_ptr() as usize, allocation_words * 8);
        Self {
            block,
            capacity: words,
            used: 0,
            off_heap: ErlOffHeap::default(),
        }
    }

    /// Number of words reserved from the block.
    pub fn used_words(&self) -> usize {
        self.used
    }

    /// Words remaining in this fixed temporary block.
    pub fn remaining_words(&self) -> usize {
        self.capacity - self.used
    }
}

impl Drop for TemporaryHeap {
    fn drop(&mut self) {
        self.block.as_mut_slice()[0] = self.off_heap.first as u64;
        crate::gc::release_off_heap_chain(self.off_heap.first);
        #[cfg(any(feature = "validate-terms", debug_assertions))]
        crate::validate::forget_stable_range(self.block.as_mut_ptr() as usize);
    }
}

impl HeapAlloc for TemporaryHeap {
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        let base = self.block.as_mut_ptr().wrapping_add(2);
        hrelease_bump(base, &mut self.used, endp, ptr);
    }

    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let end = self.used.checked_add(words)?;
        if end > self.capacity {
            return None;
        }
        let ptr = self.block.as_mut_ptr().wrapping_add(2 + self.used);
        self.used = end;
        Some(ptr)
    }

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        OffHeapHeader::from_ptr(bin_ref).set_next(self.off_heap.first);
        self.off_heap.first = bin_ref as usize;
        if let Some(owner) = owner {
            std::mem::forget(owner);
        }
        self.off_heap.overhead = self.off_heap.overhead.saturating_add(overhead_words);
    }

    fn add_bin_vheap(&mut self, _words: u64) {}

    fn supports_writable_binary(&self) -> bool {
        true
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.off_heap.first, thing, node);
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        link_magic_thing(
            &mut self.off_heap.first,
            &mut self.off_heap.overhead,
            thing,
            owner,
        );
    }

    fn supports_magic(&self) -> bool {
        true
    }
}

/// Exact-size `ERTS_ALC_T_TMP` term storage with no heap-fragment header.
// Port of the raw TMP buffer in erts/emulator/beam/erl_gc.c:3790-3792 (`reached_max_heap_size`),
// OTP-29.1.1.
pub struct TemporaryTermBuffer {
    block: AllocBlock,
    capacity: usize,
    used: usize,
}

impl TemporaryTermBuffer {
    /// Allocate exactly `words` term words from `ERTS_ALC_T_TMP`.
    pub fn new(words: usize) -> Self {
        #[cfg_attr(
            not(any(feature = "validate-terms", debug_assertions)),
            allow(unused_mut)
        )]
        let mut block = AllocBlock::new(ErtsAlcType::TMP, words);
        #[cfg(any(feature = "validate-terms", debug_assertions))]
        crate::validate::note_stable_range(block.as_mut_ptr() as usize, words * 8);
        Self {
            block,
            capacity: words,
            used: 0,
        }
    }
}

impl Drop for TemporaryTermBuffer {
    fn drop(&mut self) {
        #[cfg(any(feature = "validate-terms", debug_assertions))]
        crate::validate::forget_stable_range(self.block.as_mut_ptr() as usize);
    }
}

impl HeapAlloc for TemporaryTermBuffer {
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        let base = self.block.as_mut_ptr();
        hrelease_bump(base, &mut self.used, endp, ptr);
    }

    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let end = self.used.checked_add(words)?;
        if end > self.capacity {
            return None;
        }
        let ptr = self.block.as_mut_ptr().wrapping_add(self.used);
        self.used = end;
        Some(ptr)
    }

    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        let Some(required) = self
            .used
            .checked_add(words)
            .and_then(|n| n.checked_add(extra))
        else {
            allocation_oom(words, extra);
        };
        if required > self.capacity {
            allocation_oom(words, extra);
        }
        self.alloc(words)
            .unwrap_or_else(|| allocation_oom(words, extra))
    }

    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        Some(self.alloc_halloc_with_extra(words, extra))
    }

    fn link_node(&mut self, _thing: *mut u64, _node: Node) {
        unreachable!("process_gc_info does not allocate node terms");
    }
}

/// Immutable module literals. Address-range checks avoid consuming a pointer tag bit.
pub struct LiteralArea {
    heap: VecHeap,
}
impl LiteralArea {
    /// Create an empty literal area.
    pub fn new() -> Self {
        Self {
            heap: VecHeap::new_literal(),
        }
    }
    /// Reserve a first chunk sized for a known literal graph.
    pub fn with_capacity_words(words: usize) -> Self {
        Self {
            heap: VecHeap::with_literal_chunk_words(words),
        }
    }
    /// Build literals before publishing the area to readers.
    pub fn builder(&mut self) -> TermBuilder<'_, VecHeap> {
        TermBuilder::new(&mut self.heap)
    }
    /// Copy a term and all of its children into this unpublished area, preserving sharing and
    /// copying the literals it references.
    pub fn copy_from(&mut self, term: Term) -> Result<Term, TermError> {
        Ok(crate::copy_shared(
            term,
            &mut self.heap,
            true,
            &crate::LiteralAreas::empty(),
        ))
    }
    /// Number of initialized words in this area.
    pub fn used_words(&self) -> usize {
        self.heap.used_words()
    }
    /// Check whether a tagged pointer lies in this area's allocations.
    pub fn is_literal(&self, term: Term) -> bool {
        term.is_pointer() && self.heap.contains((term.bits() & !7) as *const u64)
    }
    /// Address ranges used by the literal-reference collector's pointer checks.
    pub fn pointer_ranges(&self) -> Vec<(usize, usize)> {
        self.heap.pointer_ranges()
    }

    /// Finish an area built with a single, pre-sized allocation.
    // Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_put), OTP-29.1.1.
    pub fn finish(mut self) -> crate::LiteralAreaOwner {
        assert_eq!(self.heap.chunks.len(), 1);
        let Some(HeapChunk::Literal(chunk)) = self.heap.chunks.pop() else {
            unreachable!("literal allocation has a literal-area header");
        };
        crate::LiteralAreaOwner::from_chunk(
            chunk,
            self.heap.total_used,
            std::mem::take(&mut self.heap.off_heap.first),
        )
    }
}
impl Default for LiteralArea {
    fn default() -> Self {
        Self::new()
    }
}

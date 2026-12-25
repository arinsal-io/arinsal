//! The binaries a process references, for `process_info(Pid, binary)` and its reference counts.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (`process_info_aux`), OTP-29.1.1.

use super::copy::BlockHeap;
use super::heap_frag;
use super::load;
use crate::{HeapAlloc, ProcessHeap, Term};

// Port of erts/emulator/beam/erl_bif_info.c (erts_bld_bin_list, bld_magic_ref_bin_list),
// OTP-29.1.1. Each BinRef and magic reference keeps its binary alive through both passes.
pub(crate) fn process_info_bin_list(
    process: &ProcessHeap,
    magic: bool,
    mut builder: Option<&mut crate::TermBuilder<'_, BlockHeap<'_>>>,
) -> (usize, Term) {
    let mut words = 0;
    let mut list = Term::NIL;
    for_each_process_info_binary(process, magic, |binary, size| {
        words += 6
            + 2 * usize::from(binary as u64 > crate::MAX_SMALL as u64)
            + 2 * usize::from(size as u64 > crate::MAX_SMALL as u64);
        if let Some(builder) = builder.as_deref_mut() {
            let count = Term::make_small(process_info_binary_refcount(binary, magic) as i64);
            let address = builder.int_from_u64(binary as u64);
            let size = builder.int_from_u64(size as u64);
            let row = builder.tuple3(address, size, count);
            list = builder.cons(row, list);
        }
    });
    (words, list)
}

pub(crate) fn for_each_process_info_binary(
    process: &ProcessHeap,
    magic: bool,
    mut visit: impl FnMut(usize, usize),
) {
    let ordinary_heads = [process.abi.off_heap.first, process.abi.wrt_bins]
        .into_iter()
        .chain(
            heap_frag::iter(process.abi.mbuf.as_ptr()).map(|fragment| fragment.off_heap_first()),
        );
    let heads = ordinary_heads.take(if magic { 1 } else { usize::MAX });
    for mut head in heads {
        while head != 0 {
            use crate::heap::{OffHeapKind, off_heap_node_kind};
            let kind = off_heap_node_kind(head);
            if (magic && kind == OffHeapKind::Magic) || (!magic && kind == OffHeapKind::BinRef) {
                let address = usize::try_from(load(head + 8)).unwrap();
                let size = if magic {
                    // SAFETY: this live magic reference holds the count for the binary header.
                    let binary =
                        unsafe { &*std::ptr::with_exposed_provenance::<crate::MagicRef>(address) };
                    binary.orig_size()
                } else {
                    usize::try_from(load(address + 24)).unwrap()
                };
                visit(address, size);
            }
            head = usize::try_from(load(head + 16)).unwrap();
        }
    }
}

pub(crate) fn process_info_binary_refcount(address: usize, magic: bool) -> usize {
    if magic {
        // SAFETY: called during a live process off-heap walk, which holds this magic binary.
        unsafe { &*std::ptr::with_exposed_provenance::<crate::MagicRef>(address) }.refc()
    } else {
        // SAFETY: the live BinRef retains an aligned Binary.intern.refc word.
        unsafe {
            &*std::ptr::with_exposed_provenance::<std::sync::atomic::AtomicUsize>(address + 16)
        }
        .load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl crate::HeapFactoryBuilder<'_> {
    /// Build the sized list of binary references or magic references in this factory block.
    // Port of erts/emulator/beam/erl_bif_info.c (process_info_aux), OTP-29.1.1.
    pub fn build_process_info_bin_list(&mut self, magic: bool) -> Term {
        let words = self.words_left().expect("bounded factory block");
        if words == 0 {
            return Term::NIL;
        }
        let start = self
            .alloc_halloc(words)
            .cast::<std::mem::MaybeUninit<u64>>();
        // SAFETY: the factory reserved exactly this block and no other reader uses its words.
        let memory = unsafe { std::slice::from_raw_parts_mut(start, words) };
        let mut block = BlockHeap::over_uninit(memory);
        let mut builder = crate::TermBuilder::new(&mut block);
        let (used, list) = process_info_bin_list(self.process_heap(), magic, Some(&mut builder));
        debug_assert_eq!(used, words);
        list
    }
}

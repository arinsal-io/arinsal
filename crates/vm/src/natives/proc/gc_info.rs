//! The `garbage_collection` and `garbage_collection_info` items of `process_info`, and the gc info list.
//! Port of erts/emulator/beam/erl_gc.c (`erts_process_gc_info`) and erl_bif_info.c (`process_info_aux`), OTP-29.1.1.

use super::info::{InfoSource, info_produce};
use crate::Process;
use arinsal_term::{HeapAlloc, HeapFactory, TemporaryTermBuffer, Term, TermBuilder};

/// Port of `ERTS_PI_IX_GARBAGE_COLLECTION` in erts/emulator/beam/erl_bif_info.c
/// (`process_info_aux`), OTP-29.1.1: the `max_heap_size` map is one factory allocation and the
/// five rows are one more, `5 * (3 + 2)` words.
#[inline(never)]
pub(super) fn process_info_item_garbage_collection(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    p: &mut crate::CP<'_>,
    reserve: usize,
) -> Term {
    let rp = src.read(p.process());
    let stored = rp.max_heap();
    let min_bin_vheap_size = rp.heap.min_bin_vheap_size();
    let min_heap_size = rp.heap.min_heap_size_words();
    let fullsweep_after = rp.heap.fullsweep_after();
    let minor_gcs = rp.heap.minor_gcs();
    let limit = crate::erl_gc::erts_max_heap_size_map(factory, p.heap_mut(), stored);
    let min_bin_vheap_size = Term::small(min_bin_vheap_size as i64).unwrap();
    let min_heap_size = Term::small(min_heap_size as i64).expect("a small integer");
    let fullsweep_after = Term::small(i64::from(fullsweep_after)).unwrap();
    let minor_gcs = Term::small(i64::from(minor_gcs)).unwrap();
    info_produce(factory, p, reserve, 5 * (3 + 2), |block| {
        let mut rows = [Term::NIL; 5];
        for (row, (name, value)) in rows.iter_mut().zip([
            (Term::atom(arinsal_term::atoms::MAX_HEAP_SIZE), limit),
            (
                Term::atom(arinsal_term::atoms::MIN_BIN_VHEAP_SIZE),
                min_bin_vheap_size,
            ),
            (
                Term::atom(arinsal_term::atoms::MIN_HEAP_SIZE),
                min_heap_size,
            ),
            (
                Term::atom(arinsal_term::atoms::FULLSWEEP_AFTER),
                fullsweep_after,
            ),
            // Port of DECL_AM(minor_gcs) in erl_bif_info.c's process_info_aux: OTP interns this
            // per item while the other four row keys are predeclared atoms.
            (crate::atom_cache::put("minor_gcs"), minor_gcs),
        ]) {
            *row = block.tuple2(name, value);
        }
        block.list_from_slice(&rows)
    })
}

/// The six sizes `monitor_long_gc_session` and `monitor_large_heap_session` report, in tag order:
/// `old_heap_block_size`, `heap_block_size`, `mbuf_size`, `stack_size`, `old_heap_size`,
/// `heap_size`. Port of erts/emulator/beam/erl_trace.c (monitor_large_heap_session,
/// monitor_long_gc_session), OTP-29.1.1.
pub(crate) fn monitor_heap_sizes(process: &Process) -> [(&'static str, usize); 6] {
    let sized = process.heap.gc_info_words();
    [
        ("old_heap_block_size", sized.old_heap_block_size),
        ("heap_block_size", sized.heap_block_size),
        ("mbuf_size", sized.mbuf_size),
        ("stack_size", process.observed_stack_words()),
        ("old_heap_size", sized.old_heap_size),
        ("heap_size", sized.heap_size),
    ]
}

/// The values of the list `erts_process_gc_info` makes, in the order of its rows.
///
/// erts reads them once to size the list and once to build it, and walks the message queue both
/// times. Here they are read once and give both; nothing between the two passes changes them,
/// except where [`process_info_item_garbage_collection_info`] says so.
pub(crate) struct ProcessGcInfo([usize; 11]);

impl ProcessGcInfo {
    // Port of erts/emulator/beam/erl_gc.c:3650-3728 (`erts_process_gc_info`), OTP-29.1.1.
    pub(crate) fn new(
        process: &Process,
        extra_heap_size: usize,
        extra_old_heap_size: usize,
    ) -> Self {
        let heap = &process.heap;
        let msgq_words = on_heap_msgq_words(heap);
        Self::with_msgq_words(heap, msgq_words, extra_heap_size, extra_old_heap_size)
    }

    /// `values` for a queue with [`on_heap_msgq_words`] of `msgq_words`.
    fn with_msgq_words(
        heap: &arinsal_term::ProcessHeap,
        msgq_words: usize,
        extra_heap_size: usize,
        extra_old_heap_size: usize,
    ) -> Self {
        let sizes = heap.gc_info_words();
        Self([
            sizes.old_heap_block_size + extra_old_heap_size,
            sizes.heap_block_size + extra_heap_size,
            sizes.mbuf_size + msgq_words,
            sizes.recent_size,
            sizes.stack_size,
            sizes.old_heap_size,
            sizes.heap_size,
            heap.bin_vheap_used() as usize,
            heap.bin_vheap_block_size() as usize,
            heap.bin_old_vheap_used() as usize,
            heap.bin_old_vheap_block_size() as usize,
        ])
    }

    /// The words of the list: `erts_bld_atom_uword_2tup_list` with `szp`.
    // Port of erts/emulator/beam/utils.c:691-721 (`erts_bld_atom_uword_2tup_list`), OTP-29.1.1.
    pub(crate) fn words(&self) -> usize {
        self.0.iter().map(|value| 5 + uint_words(*value)).sum()
    }

    /// The list, in a block of at least [`Self::words`] words. The rows are consed last to
    /// first, each tuple immediately followed by its cell, as `erts_bld_atom_uword_2tup_list`
    /// lays them out.
    // Port of erts/emulator/beam/utils.c:691-721 (`erts_bld_atom_uword_2tup_list`), OTP-29.1.1.
    pub(crate) fn build<H: HeapAlloc>(self, builder: &mut TermBuilder<'_, H>) -> Term {
        use arinsal_term::atoms;

        // The four ERTS_DECL_AM tags are resolved in order.
        let tags = [
            Term::atom(atoms::OLD_HEAP_BLOCK_SIZE),
            Term::atom(atoms::HEAP_BLOCK_SIZE),
            Term::atom(atoms::MBUF_SIZE),
            Term::atom(atoms::RECENT_SIZE),
            Term::atom(atoms::STACK_SIZE),
            Term::atom(atoms::OLD_HEAP_SIZE),
            Term::atom(atoms::HEAP_SIZE),
            crate::atom_cache::put("bin_vheap_size"),
            crate::atom_cache::put("bin_vheap_block_size"),
            crate::atom_cache::put("bin_old_vheap_size"),
            crate::atom_cache::put("bin_old_vheap_block_size"),
        ];
        let mut res = Term::NIL;
        for (tag, value) in tags.into_iter().zip(self.0).rev() {
            let value = builder.int_from_u64(value as u64);
            let tuple = builder.tuple2(tag, value);
            res = builder.cons(tuple, res);
        }
        res
    }
}

/// `erts_process_gc_info` for `reached_max_heap_size`; its term lives in an ERTS_ALC_T_TMP
/// allocation until both the GC trace event and logger message have copied it.
// Port of erts/emulator/beam/erl_gc.c:3741-3754 (`reached_max_heap_size`), OTP-29.1.1.
pub(crate) fn process_gc_info(
    process: &Process,
    extra_heap_size: usize,
    extra_old_heap_size: usize,
) -> (TemporaryTermBuffer, Term) {
    let info = ProcessGcInfo::new(process, extra_heap_size, extra_old_heap_size);
    let mut heap = TemporaryTermBuffer::new(info.words());
    let message = info.build(&mut TermBuilder::new(&mut heap));
    (heap, message)
}

// Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, ERTS_PI_IX_GARBAGE_COLLECTION_INFO)
// and erl_gc.c (erts_process_gc_info), OTP-29.1.1.
#[inline(never)]
pub(super) fn process_info_item_garbage_collection_info(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    p: &mut crate::CP<'_>,
    reserve: usize,
) -> Term {
    let heap = &src.read(p.process()).heap;
    let msgq_words = on_heap_msgq_words(heap);
    let words = ProcessGcInfo::with_msgq_words(heap, msgq_words, 0, 0).words();
    info_produce(factory, p, reserve, words, |block| {
        // On a self query, producing the block can change both HEAP_TOP and MBUF_SIZE.
        let heap = match src {
            InfoSource::Caller | InfoSource::CallerForOther => block.heap_alloc().process_heap(),
            InfoSource::Other(rp) => &rp.heap,
        };
        ProcessGcInfo::with_msgq_words(heap, msgq_words, 0, 0).build(block)
    })
}

fn uint_words(value: usize) -> usize {
    if value <= arinsal_term::MAX_SMALL as usize {
        0
    } else {
        2
    }
}

/// What `erts_process_gc_info` adds to `mbuf_size`: messages of an on-heap queue count as part
/// of the heap, so the fragments still attached to a message of the private queues belong to
/// it. The caller has the MAIN lock of the process.
// Port of erts/emulator/beam/erl_gc.c (`erts_process_gc_info`, the FS_ON_HEAP_MSGQ loop),
// OTP-29.1.1.
fn on_heap_msgq_words(heap: &arinsal_term::ProcessHeap) -> usize {
    let queues = &heap.abi.sig_qs;
    if queues.flags & arinsal_term::ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ == 0 {
        return 0;
    }
    let mut words = 0;
    crate::SigContRef::<crate::Event>::new(queues).foreach_sig_privqs(|mp| {
        if !crate::RecvMarker::is_marker_node(mp.cast())
            && !arinsal_term::message::sigtag::is_signal(crate::OwnedSignal::tag_of(mp))
            && !crate::OwnedSignal::message_words_mut_of(mp).combined()
        {
            words += crate::erl_proc_sig_queue::queues::erts_msg_attached_data_size(mp);
        }
    });
    words
}

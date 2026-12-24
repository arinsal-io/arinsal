//! The yielding allocator block scan behind `erts_alcu_gather_alloc_histograms` and
//! `erts_alcu_gather_carrier_info`: the scanner types, the per-aux-work-thread queue data, the
//! yielded scan step and the building and sending of the result. The scanner queue links are in
//! `raw`.
//!
//! Port of erts/emulator/beam/erl_alloc_util.c (blockscan, gather_ahist, gather_cinfo) and
//! erl_alloc_util.h (ErtsAlcuBlockscanYieldData), OTP-29.1.1.

use super::raw;
use super::uint_words;
use crate::process::Message;
use arinsal_term::{Term, TermBuilder, atoms};

/// Schedule a yielding allocation-histogram scan (`erts_alcu_gather_alloc_histograms`).
// Port of erts/emulator/beam/erl_alloc_util.c:7959-7998 (`erts_alcu_gather_alloc_histograms`),
// OTP-29.1.1.
pub(crate) fn erts_alcu_gather_alloc_histograms(
    allocator: &'static str,
    aux_work_tid: usize,
    hist_width: usize,
    hist_start: u64,
    flags: i64,
    iref: crate::natives::erl_alloc::alloc_info::ErtsIRefStorage,
) -> i64 {
    let Some(blockscan) = arinsal_alloc::typed::BlockscanState::new(allocator, aux_work_tid) else {
        return 0;
    };
    let proc = crate::erts_get_scheduler_data(crate::erts_current_proc_ref)
        .expect("gather_alloc_histograms runs on a scheduler");
    let scanner = Box::new(BlockscanScanner {
        scanner_queue: None,
        blockscan,
        iref,
        proc,
        kind: BlockscanKind::Ahist(GatherAhistData {
            histograms: std::collections::HashMap::new(),
            hist_slot_start: hist_start,
            hist_slot_count: hist_width,
            flags,
            unscanned_size: 0,
            finish: None,
        }),
    });
    raw::blockscan_dispatch(scanner, aux_work_tid);
    1
}

/// Schedule a yielding carrier-info scan (`erts_alcu_gather_carrier_info`).
// Port of erts/emulator/beam/erl_alloc_util.c:8289-8328 (`erts_alcu_gather_carrier_info`),
// OTP-29.1.1.
pub(crate) fn erts_alcu_gather_carrier_info(
    allocator: &'static str,
    aux_work_tid: usize,
    hist_width: usize,
    hist_start: u64,
    _flags: i64,
    iref: crate::natives::erl_alloc::alloc_info::ErtsIRefStorage,
) -> i64 {
    let Some(blockscan) = arinsal_alloc::typed::BlockscanState::new(allocator, aux_work_tid) else {
        return 0;
    };
    let proc = crate::erts_get_scheduler_data(crate::erts_current_proc_ref)
        .expect("gather_carrier_info runs on a scheduler");
    let allocator_atom = crate::atom_cache::put(allocator);
    let scanner = Box::new(BlockscanScanner {
        scanner_queue: None,
        blockscan,
        iref,
        proc,
        kind: BlockscanKind::Cinfo(GatherCinfoData {
            allocator_atom,
            info_list: Vec::new(),
            // Port of erl_alloc_util.c:8321 (`gather_state->hist_slot_start = hist_start * 2`).
            hist_slot_start: hist_start.saturating_mul(2),
            hist_slot_count: hist_width,
            finish: None,
        }),
    });
    raw::blockscan_dispatch(scanner, aux_work_tid);
    1
}

const GATHER_AHIST_FLAG_PER_PID: i64 = 1 << 0;
const GATHER_AHIST_FLAG_PER_PORT: i64 = 1 << 1;
const GATHER_AHIST_FLAG_PER_MFA: i64 = 1 << 2;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum HistOrigin {
    Atom(u32),
    Immed(Term),
    Mfa(Term, Term, usize),
}

struct GatherAhistFinishState {
    frag: arinsal_term::message::NodeFragment,
    entries: Vec<(HistOrigin, Term, Vec<u64>)>,
    result_list: Term,
}

// Port of erts/emulator/beam/erl_alloc_util.c:7674-7694 (`gather_ahist_t`), OTP-29.1.1.
struct GatherAhistData {
    // Standard HashMap uses the system allocator, avoiding the scanned erts allocators
    // (erl_alloc_util.c:7730).
    histograms: std::collections::HashMap<(HistOrigin, usize), Vec<u64>>,
    hist_slot_start: u64,
    hist_slot_count: usize,
    flags: i64,
    unscanned_size: usize,
    finish: Option<GatherAhistFinishState>,
}

struct GatherCinfoFinishState {
    frag: arinsal_term::message::NodeFragment,
    alloc_atoms: [Term; arinsal_alloc::ALLOCATOR_COUNT],
    result_list: Term,
}

// Port of erts/emulator/beam/erl_alloc_util.c:8018-8035 (`gather_cinfo_t`), OTP-29.1.1.
struct GatherCinfoData {
    allocator_atom: Term,
    // Standard Vec uses the system allocator, avoiding the scanned erts allocators
    // (erl_alloc_util.c:8048). Push during scan + pop during finish mirrors C's LIFO head list.
    info_list: Vec<arinsal_alloc::CarrierInfoNode>,
    hist_slot_start: u64,
    hist_slot_count: usize,
    finish: Option<GatherCinfoFinishState>,
}

enum BlockscanKind {
    Ahist(GatherAhistData),
    Cinfo(GatherCinfoData),
}

// Port of erts/emulator/beam/erl_alloc_util.c:7093-7126 (`blockscan_t`), OTP-29.1.1.
pub(super) struct BlockscanScanner {
    pub(super) scanner_queue: Option<std::ptr::NonNull<Self>>,
    blockscan: arinsal_alloc::typed::BlockscanState,
    iref: crate::natives::erl_alloc::alloc_info::ErtsIRefStorage,
    proc: crate::ProcRef,
    kind: BlockscanKind,
}

impl BlockscanScanner {
    #[inline]
    fn is_exiting(&self) -> bool {
        self.proc
            .proc_state()
            .read_acqb()
            .intersects(crate::psflg::EXITING)
    }
}

/// Per-aux-work-thread yielding allocator blockscan queue (`awdp->yield.alcu_blockscan`).
// Port of erts/emulator/beam/erl_alloc_util.h:269-274 (`ErtsAlcuBlockscanYieldData`), OTP-29.1.1.
pub(crate) struct ErtsAlcuBlockscanYieldData {
    later_op: std::cell::UnsafeCell<arinsal_thr_progress::ErtsThrPrgrLaterOp>,
    pub(super) queue: std::cell::RefCell<raw::BlockscanYieldQueue>,
}

impl ErtsAlcuBlockscanYieldData {
    // Port of erts/emulator/beam/erl_alloc_util.c:7559-7563 (`erts_alcu_blockscan_init`), OTP-29.1.1.
    pub(crate) fn new() -> Self {
        Self {
            later_op: std::cell::UnsafeCell::new(arinsal_thr_progress::ErtsThrPrgrLaterOp::new()),
            queue: std::cell::RefCell::new(raw::BlockscanYieldQueue::default()),
        }
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c:7476-7489 (`continue_scan_after_thr_prgr`), OTP-29.1.1.
fn continue_scan_after_thr_prgr(_arg: *mut ()) {
    crate::erl_process::with_current_alcu_blockscan(|aux_work_data, yield_data| {
        let mut queue = yield_data.queue.borrow_mut();
        let next_op = queue.pending_next_op.take();
        if let Some(scanner) = queue.current_mut() {
            scanner.blockscan.set_next_op(next_op);
        }
        drop(queue);
        crate::erl_process::erts_more_yield_aux_work(aux_work_data);
    });
}

// Port of erts/emulator/beam/erl_alloc_util.c:7491-7515 (`next_scanner_after_thr_prgr`), OTP-29.1.1.
fn next_scanner_after_thr_prgr(_arg: *mut ()) {
    crate::erl_process::with_current_alcu_blockscan(|aux_work_data, yield_data| {
        let finished = yield_data.queue.borrow_mut().advance();
        drop(finished);
        crate::erl_process::erts_more_yield_aux_work(aux_work_data);
    });
}

/// Drive one yielded step of the current allocator blockscan job on this aux-work thread.
/// Returns `true` if `ERTS_SSI_AUX_WORK_YIELD` must remain set for the next tick.
// Port of erts/emulator/beam/erl_alloc_util.c:7517-7557 (`erts_handle_yielded_alcu_blockscan`),
// OTP-29.1.1.
pub(crate) fn erts_handle_yielded_alcu_blockscan(
    esdp: Option<&crate::ErtsSchedulerData>,
    _aux_work_data: &arinsal_erts_process::ErtsAuxWorkData,
    yield_data: &ErtsAlcuBlockscanYieldData,
) -> bool {
    let mut queue = yield_data.queue.borrow_mut();
    let Some(scanner) = queue.current_mut() else {
        return false;
    };
    let Some(next_op) = scanner.blockscan.next_op() else {
        return false;
    };
    let more = if next_op == arinsal_alloc::BlockscanOp::Finish {
        blockscan_finish(scanner)
    } else {
        let exiting = scanner.is_exiting();
        match &mut scanner.kind {
            BlockscanKind::Ahist(data) => {
                let flags = data.flags;
                let hist_slot_start = data.hist_slot_start;
                let hist_slot_count = data.hist_slot_count;
                let histograms = &mut data.histograms;
                scanner.blockscan.step_sweep(
                    exiting,
                    |tag, block_size| {
                        gather_ahist_update(
                            histograms,
                            flags,
                            hist_slot_start,
                            hist_slot_count,
                            tag,
                            block_size,
                        );
                    },
                    &mut data.unscanned_size,
                )
            }
            BlockscanKind::Cinfo(data) => {
                let hist_slot_start = data.hist_slot_start;
                let hist_slot_count = data.hist_slot_count;
                let info_list = &mut data.info_list;
                scanner.blockscan.step_sweep_carriers(
                    exiting,
                    hist_slot_start,
                    hist_slot_count,
                    |node| info_list.push(node),
                )
            }
        }
    };

    if more {
        if esdp.is_none() {
            // Regular aux thread; keep going without waiting for thread progress.
            return true;
        }
        // Normal scheduler: wait for thread progress before re-linking dummy carriers or freeing.
        queue.pending_next_op = scanner.blockscan.take_next_op();
        drop(queue);
        crate::erts_schedule_thr_prgr_later_op(
            continue_scan_after_thr_prgr,
            std::ptr::null_mut(),
            yield_data.later_op.get(),
        );
        false
    } else {
        if esdp.is_none() {
            let finished = queue.advance();
            let has_next = queue.current_mut().is_some();
            drop(queue);
            drop(finished);
            return has_next;
        }
        let _ = scanner.blockscan.take_next_op();
        drop(queue);
        crate::erts_schedule_thr_prgr_later_op(
            next_scanner_after_thr_prgr,
            std::ptr::null_mut(),
            yield_data.later_op.get(),
        );
        false
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c:7286-7296 (`blockscan_finish`), OTP-29.1.1.
fn blockscan_finish(scanner: &mut BlockscanScanner) -> bool {
    if scanner.is_exiting() {
        match &mut scanner.kind {
            BlockscanKind::Ahist(data) => gather_ahist_abort(data),
            BlockscanKind::Cinfo(data) => gather_cinfo_abort(data),
        }
        return false;
    }
    scanner
        .blockscan
        .set_current_op(arinsal_alloc::BlockscanOp::Finish);
    match &mut scanner.kind {
        BlockscanKind::Ahist(data) => gather_ahist_finish(&scanner.iref, &scanner.proc, data),
        BlockscanKind::Cinfo(data) => gather_cinfo_finish(&scanner.iref, &scanner.proc, data),
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c:7696-7745 (`gather_ahist_update`), OTP-29.1.1.
fn gather_ahist_update(
    histograms: &mut std::collections::HashMap<(HistOrigin, usize), Vec<u64>>,
    flags: i64,
    hist_slot_start: u64,
    hist_slot_count: usize,
    tag: arinsal_alloc::AlcuAtag,
    block_size: usize,
) {
    let origin = if tag.term != arinsal_term::THE_NON_VALUE {
        if let Some(immed) = Term::from_immed_word(tag.term) {
            if (immed.is_pid() && (flags & GATHER_AHIST_FLAG_PER_PID) != 0)
                || (immed.is_port() && (flags & GATHER_AHIST_FLAG_PER_PORT) != 0)
            {
                HistOrigin::Immed(immed)
            } else {
                HistOrigin::Atom(tag.id_atom_index())
            }
        } else if arinsal_term::is_cp(tag.term) {
            if let Some(mfa) = crate::beam_ranges::erts_find_function_from_pc(tag.term as usize) {
                if (flags & GATHER_AHIST_FLAG_PER_MFA) != 0 {
                    HistOrigin::Mfa(mfa.module, mfa.function, mfa.arity)
                } else {
                    HistOrigin::Immed(mfa.module)
                }
            } else {
                HistOrigin::Atom(tag.id_atom_index())
            }
        } else {
            HistOrigin::Atom(tag.id_atom_index())
        }
    } else {
        HistOrigin::Atom(tag.id_atom_index())
    };
    let v = (block_size as u64) / hist_slot_start;
    let slot = if v == 0 {
        0
    } else {
        (64 - v.leading_zeros() as usize).min(hist_slot_count - 1)
    };
    let counts = histograms
        .entry((origin, tag.type_number()))
        .or_insert_with(|| vec![0u64; hist_slot_count]);
    counts[slot] += 1;
}

// Port of erts/emulator/beam/erl_alloc_util.c:7804-7868 (`gather_ahist_append_result`), OTP-29.1.1.
fn gather_ahist_append_result(
    finish: &mut GatherAhistFinishState,
    origin: HistOrigin,
    type_atom: Term,
    counts: &[u64],
    slot_terms: &mut Vec<Term>,
) {
    slot_terms.clear();
    let mut alloc = finish.frag.fragment_mut();
    let mut builder = TermBuilder::new(&mut alloc);
    for &count in counts {
        slot_terms.push(builder.int_from_u64(count));
    }
    let hist_tuple = builder.tuple(slot_terms);
    let identity = match origin {
        HistOrigin::Atom(idx) => Term::atom(arinsal_term::Atom(idx)),
        HistOrigin::Immed(term) => term,
        HistOrigin::Mfa(module, function, arity) => {
            builder.tuple3(module, function, Term::make_small(arity as i64))
        }
    };
    let tag_tuple = builder.tuple3(identity, type_atom, hist_tuple);
    finish.result_list = builder.cons(tag_tuple, finish.result_list);
}

// Port of erts/emulator/beam/erl_alloc_util.c:7870-7901 (`gather_ahist_send`), OTP-29.1.1.
fn gather_ahist_send(
    iref: &crate::natives::erl_alloc::alloc_info::ErtsIRefStorage,
    proc: &crate::ProcRef,
    data: &mut GatherAhistData,
) {
    let mut finish = data
        .finish
        .take()
        .expect("gather_ahist_send called after building_result");
    let result_tuple = {
        let mut alloc = finish.frag.fragment_mut();
        let mut builder = TermBuilder::new(&mut alloc);
        let task_ref = iref.make_ref(&mut builder);
        let unscanned_term = builder.int_from_u64(data.unscanned_size as u64);
        builder.tuple3(task_ref, unscanned_term, finish.result_list)
    };
    let mp = Message::from_message_buffer(finish.frag);
    let from = Term::atom(arinsal_term::atoms::SYSTEM);
    crate::erts_queue_message(proc, 0, mp, result_tuple, from, None);
}

// Port of erts/emulator/beam/erl_alloc_util.c:7903-7937 (`gather_ahist_finish`), OTP-29.1.1.
fn gather_ahist_finish(
    iref: &crate::natives::erl_alloc::alloc_info::ErtsIRefStorage,
    proc: &crate::ProcRef,
    data: &mut GatherAhistData,
) -> bool {
    if data.finish.is_none() {
        let entries: Vec<(HistOrigin, Term, Vec<u64>)> = data
            .histograms
            .drain()
            .map(|((origin, type_num), counts)| {
                let type_atom = arinsal_alloc::typed::ErtsAlcType::description_by_number(type_num)
                    .map(crate::atom_cache::put)
                    .unwrap_or_else(|| Term::atom(atoms::UNDEFINED));
                (origin, type_atom, counts)
            })
            .collect();
        let mut hsz = 4 + iref.heap_size() + uint_words(data.unscanned_size as u64);
        for (origin, _, counts) in &entries {
            hsz += 2 + 4 + (1 + data.hist_slot_count);
            if matches!(origin, HistOrigin::Mfa(_, _, _)) {
                hsz += 4;
            }
            for &count in counts {
                hsz += uint_words(count);
            }
        }
        data.finish = Some(GatherAhistFinishState {
            frag: arinsal_term::message::NodeFragment::new_message_buffer(hsz),
            entries,
            result_list: Term::NIL,
        });
    }

    let finish = data.finish.as_mut().expect("finish state initialized");
    let budget = arinsal_alloc::BLOCKSCAN_REDUCTIONS as usize;
    let mut slot_terms = Vec::with_capacity(data.hist_slot_count);
    let mut processed = 0usize;
    while processed < budget {
        let Some((origin, type_atom, counts)) = finish.entries.pop() else {
            break;
        };
        gather_ahist_append_result(finish, origin, type_atom, &counts, &mut slot_terms);
        processed += 1;
    }
    if !finish.entries.is_empty() {
        return true;
    }

    gather_ahist_send(iref, proc, data);
    false
}

// Port of erts/emulator/beam/erl_alloc_util.c:7946-7957 (`gather_ahist_abort`), OTP-29.1.1.
fn gather_ahist_abort(data: &mut GatherAhistData) {
    // Drops any partially-built message buffer (erts_factory_undo) and remaining histogram entries.
    data.finish = None;
    data.histograms.clear();
}

// Port of erts/emulator/beam/erl_alloc_util.c:8111-8204 (`gather_cinfo_append_result`), OTP-29.1.1.
fn gather_cinfo_append_result(
    finish: &mut GatherCinfoFinishState,
    allocator_atom: Term,
    info: arinsal_alloc::CarrierInfoNode,
    slot_terms: &mut Vec<Term>,
) {
    slot_terms.clear();
    let mut alloc = finish.frag.fragment_mut();
    let mut builder = TermBuilder::new(&mut alloc);

    let mut block_list = Term::NIL;
    for ix in 0..arinsal_alloc::ALLOCATOR_COUNT {
        let count = info.alloc_count[ix];
        let size = info.alloc_size[ix];
        if count > 0 {
            let block_count = builder.int_from_u64(count as u64);
            let block_size = builder.int_from_u64(size as u64);
            let alloc_tuple = builder.tuple3(finish.alloc_atoms[ix], block_count, block_size);
            block_list = builder.cons(alloc_tuple, block_list);
        }
    }

    for &count in &info.free_histogram {
        slot_terms.push(builder.int_from_u64(count as u64));
    }
    let histogram_tuple = builder.tuple(slot_terms);

    let carrier_size = builder.int_from_u64(info.carrier_size as u64);
    let unscanned_size = builder.int_from_u64(info.unscanned_size as u64);
    let in_pool = if info.in_pool {
        Term::atom(atoms::TRUE)
    } else {
        Term::atom(atoms::FALSE)
    };
    let carrier_tuple = builder.tuple(&[
        allocator_atom,
        in_pool,
        carrier_size,
        unscanned_size,
        block_list,
        histogram_tuple,
    ]);

    finish.result_list = builder.cons(carrier_tuple, finish.result_list);
}

// Port of erts/emulator/beam/erl_alloc_util.c:8206-8232 (`gather_cinfo_send`), OTP-29.1.1.
fn gather_cinfo_send(
    iref: &crate::natives::erl_alloc::alloc_info::ErtsIRefStorage,
    proc: &crate::ProcRef,
    data: &mut GatherCinfoData,
) {
    let mut finish = data
        .finish
        .take()
        .expect("gather_cinfo_send called after building_result");
    let result_tuple = {
        let mut alloc = finish.frag.fragment_mut();
        let mut builder = TermBuilder::new(&mut alloc);
        let task_ref = iref.make_ref(&mut builder);
        builder.tuple2(task_ref, finish.result_list)
    };
    let mp = Message::from_message_buffer(finish.frag);
    let from = Term::atom(arinsal_term::atoms::SYSTEM);
    crate::erts_queue_message(proc, 0, mp, result_tuple, from, None);
}

// Port of erts/emulator/beam/erl_alloc_util.c:8234-8271 (`gather_cinfo_finish`), OTP-29.1.1.
fn gather_cinfo_finish(
    iref: &crate::natives::erl_alloc::alloc_info::ErtsIRefStorage,
    proc: &crate::ProcRef,
    data: &mut GatherCinfoData,
) -> bool {
    if data.finish.is_none() {
        // `ERTS_ALC_A2AD(ix + ERTS_ALC_A_MIN)`: slot 0 is `sys_alloc`.
        let mut names = std::iter::once("sys_alloc").chain(arinsal_alloc::ALLOCATOR_NAMES);
        let alloc_atoms = std::array::from_fn(|_| {
            crate::atom_cache::put(names.next().expect("one name per statistics slot"))
        });
        let mut hsz = 3 + iref.heap_size();
        for info in &data.info_list {
            // Free block histogram (empty tuple uses static global_empty_tuple = 0 heap words).
            if data.hist_slot_count > 0 {
                hsz += 1 + data.hist_slot_count;
                for &count in &info.free_histogram {
                    hsz += uint_words(count as u64);
                }
            }
            // Per-type block list: cons (2) + 3-tuple (4) + integer words.
            for ix in 0..arinsal_alloc::ALLOCATOR_COUNT {
                let count = info.alloc_count[ix];
                let size = info.alloc_size[ix];
                if count > 0 {
                    hsz += 2 + 4 + uint_words(count as u64) + uint_words(size as u64);
                }
            }
            // Carrier 6-tuple (7) + carrier_size + unscanned_size + outer cons (2).
            hsz += 7
                + uint_words(info.carrier_size as u64)
                + uint_words(info.unscanned_size as u64)
                + 2;
        }
        data.finish = Some(GatherCinfoFinishState {
            frag: arinsal_term::message::NodeFragment::new_message_buffer(hsz),
            alloc_atoms,
            result_list: Term::NIL,
        });
    }

    let finish = data.finish.as_mut().expect("finish state initialized");
    let budget = arinsal_alloc::BLOCKSCAN_REDUCTIONS as usize;
    let mut slot_terms = Vec::with_capacity(data.hist_slot_count);
    let mut processed = 0usize;
    while processed < budget {
        let Some(current) = data.info_list.pop() else {
            break;
        };
        gather_cinfo_append_result(finish, data.allocator_atom, current, &mut slot_terms);
        processed += 1;
    }
    if !data.info_list.is_empty() {
        return true;
    }

    gather_cinfo_send(iref, proc, data);
    false
}

// Port of erts/emulator/beam/erl_alloc_util.c:8273-8287 (`gather_cinfo_abort`), OTP-29.1.1.
fn gather_cinfo_abort(data: &mut GatherCinfoData) {
    // Drops any partially-built message buffer (erts_factory_undo) and remaining carrier nodes.
    data.finish = None;
    data.info_list.clear();
}

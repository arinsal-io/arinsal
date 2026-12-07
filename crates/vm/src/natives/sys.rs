//! VM-facing system native bindings: statistics and literal retirement.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (`statistics_1`, `system_info_1`)
//! and erl_proc_sig_queue.c (`handle_cla`), OTP-29.1.1.

use crate::Process;
use crate::erl_init::{BIN_VH_MIN_SIZE, ERTS_MAX_GEN_GCS, H_MAX_FLAGS, H_MAX_SIZE, H_MIN_SIZE};
use crate::natives::bif::{erts_bif_prep_error, erts_bif_prep_trap_ret, erts_bif_yield_ret};
use crate::process::{Message, MessageNode, MessageNodePtr, MessageQueue, SaveField};
use crate::{Event, Pid, SavedNMSignals, Signal, YieldAdjMsgQOwner};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::LiteralAreas;
use arinsal_term::erl_term::{TagValDef, tag_val_def, tuple_arity, tuple_element};
use arinsal_term::exc::EXC_BADARG;
use arinsal_term::raw::{Cons, Tuple2};
use arinsal_term::{
    HeapAlloc, HeapReservation, ProcessHeapHandle, Term, TermBuilder, global_atoms, pflags,
};
use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering};

static BIF_RETURN_TRAP_EXPORT: OnceLock<arinsal_term::ExportEntry> = OnceLock::new();
static BIF_HANDLE_SIGNALS_RETURN_EXPORT: OnceLock<arinsal_term::ExportEntry> = OnceLock::new();
static AWAIT_EXIT_TRAP_EXPORT: OnceLock<arinsal_term::ExportEntry> = OnceLock::new();
static DELAY_TRAP_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> = OnceLock::new();
static SYSTEM_FLAG_SCHEDULER_WALL_TIME_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static GATHER_SCHED_WALL_TIME_RESULT_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static AWAIT_SCHED_WALL_TIME_MODIFICATIONS_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static AWAIT_MICROSTATE_MODIFICATIONS_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static GATHER_MICROSTATE_RESULT_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static AWAIT_RESULT_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> = OnceLock::new();

/// Initialize the hidden and public continuation exports owned by `bif.c`.
// Port of erts/emulator/beam/bif.c (erts_init_bif), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_hidden_export(
        &BIF_RETURN_TRAP_EXPORT,
        "erlang",
        "bif_return_trap",
        2,
        crate::bif_table::bif!(bif_return_trap_2),
    );
    crate::bif_traps::init_hidden_export(
        &BIF_HANDLE_SIGNALS_RETURN_EXPORT,
        "erlang",
        "bif_handle_signals_return",
        2,
        crate::bif_table::bif!(bif_handle_signals_return_2),
    );
    crate::bif_traps::init_hidden_export(
        &AWAIT_EXIT_TRAP_EXPORT,
        "erts_internal",
        "await_exit",
        0,
        crate::bif_table::bif!(await_exit_trap_0),
    );
    // Port of erts/emulator/beam/erl_init.c:319 (`erts_export_put(erlang, delay_trap, 2)`),
    // OTP-29.1.1. This is the preloaded Erlang trap target, not a native BIF export.
    crate::bif_traps::init_export_ref(&DELAY_TRAP_EXPORT, "erlang", "delay_trap", 2);
    crate::bif_traps::init_export_ref(
        &SYSTEM_FLAG_SCHEDULER_WALL_TIME_EXPORT,
        "erts_internal",
        "system_flag_scheduler_wall_time",
        1,
    );
    crate::bif_traps::init_export_ref(
        &GATHER_SCHED_WALL_TIME_RESULT_EXPORT,
        "erts_internal",
        "gather_sched_wall_time_result",
        1,
    );
    crate::bif_traps::init_export_ref(
        &AWAIT_SCHED_WALL_TIME_MODIFICATIONS_EXPORT,
        "erts_internal",
        "await_sched_wall_time_modifications",
        2,
    );
    crate::bif_traps::init_export_ref(
        &AWAIT_MICROSTATE_MODIFICATIONS_EXPORT,
        "erts_internal",
        "await_microstate_accounting_modifications",
        3,
    );
    crate::bif_traps::init_export_ref(
        &GATHER_MICROSTATE_RESULT_EXPORT,
        "erts_internal",
        "gather_microstate_accounting_result",
        2,
    );
    crate::bif_traps::init_export_ref(&AWAIT_RESULT_EXPORT, "erts_internal", "await_result", 1);
}

/// The `Export *erts_delay_trap` target installed by `erts_export_put`.
pub(crate) fn delay_trap_export() -> &'static arinsal_term::ExportEntry {
    DELAY_TRAP_EXPORT
        .get()
        .copied()
        .expect("delay_trap export initialized by erl_init")
}

pub(crate) fn bif_return_trap_export() -> &'static arinsal_term::ExportEntry {
    BIF_RETURN_TRAP_EXPORT
        .get()
        .expect("bif_return_trap_export initialized by erl_init")
}

pub(crate) fn await_result_export() -> &'static arinsal_term::ExportEntry {
    AWAIT_RESULT_EXPORT
        .get()
        .copied()
        .expect("await_result export initialized by erl_init")
}

pub(crate) fn bif_handle_signals_return_export() -> &'static arinsal_term::ExportEntry {
    BIF_HANDLE_SIGNALS_RETURN_EXPORT
        .get()
        .expect("bif_handle_signals_return_export initialized by erl_init")
}

/// The hidden `erts_internal:await_exit/0` trap export installed by `erts_init_bif`.
// Port of erts/emulator/beam/bif.c:5550-5551, OTP-29.1.1.
pub(crate) fn await_exit_trap_export() -> &'static arinsal_term::ExportEntry {
    AWAIT_EXIT_TRAP_EXPORT
        .get()
        .expect("await_exit_trap_export initialized by erl_init")
}

/// Handle incoming signals after `exit/2` sent a terminating signal to its own process.
// Port of erts/emulator/beam/bif.c:1699-1715 (`erts_internal_await_exit_trap`), OTP-29.1.1.
pub(crate) extern "C" fn await_exit_trap_0(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let mut reds = p.heap().abi.fcalls;
    let max_reds = reds;
    let mut state = p.heap().abi.state.load(Ordering::Relaxed);
    crate::proc_create::raw::handle_incoming(p.as_ptr(), &mut state, &mut reds, max_reds, true);
    crate::natives::bif::bump_reds(p, reds.max(0));
    if state & crate::psflg::EXITING != 0 {
        return p.erts_bif_exited().word();
    }
    crate::bif_traps::vbump_all_reds(p);
    let regs = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
    crate::natives::bif::erts_bif_prep_trap(p, regs, await_exit_trap_export(), &[]);
    arinsal_term::THE_NON_VALUE
}

pub(crate) fn system_flag_scheduler_wall_time_export() -> &'static arinsal_term::ExportEntry {
    SYSTEM_FLAG_SCHEDULER_WALL_TIME_EXPORT
        .get()
        .copied()
        .expect("system_flag_scheduler_wall_time initialized by erl_init")
}

fn gather_sched_wall_time_result_export() -> &'static arinsal_term::ExportEntry {
    GATHER_SCHED_WALL_TIME_RESULT_EXPORT
        .get()
        .copied()
        .expect("gather_sched_wall_time_result export initialized by erl_init")
}

fn await_sched_wall_time_modifications_export() -> &'static arinsal_term::ExportEntry {
    AWAIT_SCHED_WALL_TIME_MODIFICATIONS_EXPORT
        .get()
        .copied()
        .expect("await_sched_wall_time_modifications export initialized by erl_init")
}

pub(crate) fn await_microstate_modifications_export() -> &'static arinsal_term::ExportEntry {
    AWAIT_MICROSTATE_MODIFICATIONS_EXPORT
        .get()
        .copied()
        .expect("await_microstate_accounting_modifications initialized by erl_init")
}

pub(crate) fn gather_microstate_result_export() -> &'static arinsal_term::ExportEntry {
    GATHER_MICROSTATE_RESULT_EXPORT
        .get()
        .copied()
        .expect("gather_microstate_accounting_result initialized by erl_init")
}

#[path = "alloc_atoms.rs"]
mod alloc_atoms;
#[path = "alloc_info.rs"]
pub(crate) mod alloc_info;

// Header subtags from arinsal_term/src/lib.rs. They are crate-private there.

/// Handle `ERTS_SIG_Q_TYPE_CLA` from the first non-message signal in the middle queue.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8128 (`handle_cla`), OTP-29.1.1.
pub(crate) fn handle_cla(
    p: &mut crate::CP<'_>,
    signal: SaveField,
    node: MessageNodePtr,
    limit: i32,
    delayed: &mut SavedNMSignals<Event>,
) -> i32 {
    const REDS_FACTOR: i32 = 4;
    const SCAN_FACTOR: usize = 128;
    const COPY_FACTOR: usize = SCAN_FACTOR / 8;
    let mut cnt = 1;
    let mut nmsgs = 0;
    let mut progress = p.msgq().with_signal_at(signal, |event, _| {
        let Signal::LiteralAreaCopy(request) = &mut event.payload else {
            unreachable!("ADJ_MSGQ/CLA carries a literal-copy request");
        };
        request.yield_data.take()
    });
    let mut field = p.msgq().first_field();
    let cont = p.sig_cont_mut().first_field();
    if p.msgq().tag_at(field).is_none() {
        field = cont;
    }
    let mut end = signal;
    let mut stretch_yield_limit = false;
    if let Some(yp) = progress.as_mut() {
        if yp.next.in_msgq == 0 {
            debug_assert_eq!(yp.last.in_msgq, 0);
            stretch_yield_limit = true;
            field = signal;
        } else {
            debug_assert_ne!(yp.last.in_msgq, 0);
            field = yp.next.prev_next();
            p.msgq().remove_yield_marker(&mut yp.next);
            end = yp.last.prev_next();
        }
    }

    // `la = ERTS_COPY_LITERAL_AREA()`: the collector sends `init` only while it has an
    // area to copy, so a missing one is erts' `ASSERT(0)` case and is answered `ok`.
    let area = arinsal_term::copy_literal_areas();
    if !area.has_purge_area() {
        debug_assert!(false, "CLA signal without a literal area to copy");
        let node = p.sig_cont_mut().remove_nm_sig(node, None);
        destroy_adj_msgq_yield_markers(&mut p.msgq(), &mut progress);
        send_cla_reply(
            p.process().self_pid().expect("a running process has a pid"),
            node,
            Term::atom(arinsal_term::atoms::OK),
        );
        return cnt;
    }
    while field != end {
        nmsgs += 1;
        if nmsgs == 25 {
            cnt += 1;
            nmsgs = 0;
        }
        let tag = p.msgq().tag_at(field).expect("node before the CLA end");
        if !arinsal_term::message::sigtag::is_signal(tag) {
            let (scanned, copied) = p.msgq().copy_message_literals(field, &area);
            cnt += (scanned / SCAN_FACTOR) as i32;
            if copied != 0 {
                cnt += (scanned / SCAN_FACTOR + copied / COPY_FACTOR) as i32;
            }
        }
        let next = p.msgq().next_of(field).expect("node before the CLA end");
        field = if p.msgq().tag_at(next).is_none() {
            cont
        } else {
            next
        };
        if cnt > limit && field != end {
            let yp = progress.get_or_insert_with(YieldAdjMsgQOwner::default);
            p.msgq().insert_yield_marker_at(field, &mut yp.next);
            let last = (yp.last.in_msgq == 0).then_some(&mut yp.last);
            let node = p.sig_cont_mut().remove_nm_sig(node, last);
            save_delayed_cla(delayed, node, progress);
            return cnt;
        }
    }

    let node = p.sig_cont_mut().remove_nm_sig(node, None);
    let reds = erts_check_copy_literals_gc_need_max_reds(p.process());
    cnt += 1;
    let result = if reds > crate::process::CONTEXT_REDS {
        arinsal_term::atoms::CHECK_GC
    } else if stretch_yield_limit || cnt + reds * REDS_FACTOR <= limit {
        let (has_roots, scan_reds) = if p.heap().gc_enabled() {
            {
                let (heap, dictionary, _) = p.rootset_mut();
                check_copy_literal_area_gc_need(heap, dictionary.as_ref(), &area)
            }
        } else {
            // erts_check_copy_literals_gc_need defers the scan while GC is disabled.
            (true, crate::process::CONTEXT_REDS)
        };
        cnt += scan_reds * REDS_FACTOR;
        if has_roots {
            arinsal_term::atoms::NEED_GC
        } else {
            arinsal_term::atoms::OK
        }
    } else {
        let yp = progress.get_or_insert_with(YieldAdjMsgQOwner::default);
        if yp.last.in_msgq != 0 {
            p.msgq().remove_yield_marker(&mut yp.last);
        }
        save_delayed_cla(delayed, node, progress);
        return cnt;
    };
    destroy_adj_msgq_yield_markers(&mut p.msgq(), &mut progress);
    send_cla_reply(
        p.process().self_pid().expect("a running process has a pid"),
        node,
        Term::atom(result),
    );
    cnt.min(REDS_FACTOR * crate::process::CONTEXT_REDS)
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (save_delayed_nm_signal), OTP-29.1.1.
fn save_delayed_cla(
    delayed: &mut SavedNMSignals<Event>,
    mut node: MessageNode,
    progress: Option<YieldAdjMsgQOwner>,
) {
    let Signal::LiteralAreaCopy(request) = &mut node.payload else {
        unreachable!("a delayed CLA keeps its request");
    };
    request.yield_data = progress;
    delayed.push(node);
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_move_msgq_off_heap),
// OTP-29.1.1.
pub(crate) fn handle_move_msgq_off_heap(
    entries: &mut MessageQueue<'_>,
    state: &AtomicU32,
    signal: SaveField,
    node: MessageNodePtr,
    limit: i32,
    delayed: &mut SavedNMSignals<Event>,
) -> i32 {
    use arinsal_term::ErtsSignalPrivQueues as SigQs;
    debug_assert_ne!(entries.flags() & SigQs::FS_OFF_HEAP_MSGQ_CHNG, 0);
    let mut progress = entries.with_signal_at(signal, |event, _| {
        let Signal::MoveMsgqOffHeap(progress) = &mut event.payload else {
            unreachable!("off-heap queue adjustment");
        };
        progress.take()
    });
    let mut cnt = 1;
    if entries.flags() & SigQs::FS_OFF_HEAP_MSGQ == 0 {
        state.fetch_and(!crate::psflg::OFF_HEAP_MSGQ, Ordering::Relaxed);
    } else {
        let mut field = entries.first_field();
        let cont = entries.middle_queue().first_field();
        if entries.tag_at(field).is_none() {
            field = cont;
        }
        let mut end = signal;
        if let Some(markers) = progress.as_mut() {
            field = markers.next.prev_next();
            entries.remove_yield_marker(&mut markers.next);
            end = markers.last.prev_next();
        }

        let mut nmsgs = 0;
        while field != end {
            nmsgs += 1;
            if nmsgs == 25 {
                cnt += 1;
                nmsgs = 0;
            }
            let tag = entries
                .tag_at(field)
                .expect("node before off-heap adjustment");
            if !arinsal_term::message::sigtag::is_signal(tag) {
                cnt += (entries.move_message_off_heap(field) / 16) as i32;
            }
            let next = entries
                .next_of(field)
                .expect("node before off-heap adjustment");
            field = if entries.tag_at(next).is_none() {
                cont
            } else {
                next
            };
            if cnt > limit && field != end {
                let markers = progress.get_or_insert_with(YieldAdjMsgQOwner::default);
                entries.insert_yield_marker_at(field, &mut markers.next);
                let last = (markers.last.in_msgq == 0).then_some(&mut markers.last);
                let mut node = entries.middle_queue().remove_nm_sig(node, last);
                let Signal::MoveMsgqOffHeap(saved) = &mut node.payload else {
                    unreachable!("off-heap queue adjustment");
                };
                *saved = progress;
                delayed.push(node);
                return cnt;
            }
        }
    }
    let node = entries.middle_queue().remove_nm_sig(node, None);
    destroy_adj_msgq_yield_markers(entries, &mut progress);
    drop(node);
    *entries.flags_mut() &= !SigQs::FS_OFF_HEAP_MSGQ_CHNG;
    cnt.min(4 * crate::process::CONTEXT_REDS)
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_move_msgq_off_heap: exiting),
// OTP-29.1.1.
pub(crate) fn handle_move_msgq_off_heap_exiting(
    entries: &mut MessageQueue<'_>,
    mut node: MessageNode,
) {
    let Signal::MoveMsgqOffHeap(progress) = &mut node.payload else {
        unreachable!("off-heap queue adjustment");
    };
    destroy_adj_msgq_yield_markers(entries, progress);
    drop(node);
    *entries.flags_mut() &= !arinsal_term::ErtsSignalPrivQueues::FS_OFF_HEAP_MSGQ_CHNG;
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (destroy_adj_msgq_yield_markers), OTP-29.1.1.
fn destroy_adj_msgq_yield_markers(
    entries: &mut MessageQueue<'_>,
    progress: &mut Option<YieldAdjMsgQOwner>,
) {
    if let Some(mut yp) = progress.take() {
        let yp = &mut *yp;
        for marker in [&mut yp.next, &mut yp.last] {
            if marker.in_msgq != 0 {
                entries.remove_yield_marker(marker);
            }
        }
    }
}

/// `erts_proc_sig_send_cla_request(c_p, to, req_id)`: one combined block holds the copy of
/// the request id `{Area, init, To}` in its heap fragment, room for the reply 3-tuple after it, and `ErtsCLAData` as the signal data. A target that is gone gets the signal back
/// at once as the reply (`send_cla_reply(c_p, sig, c_p->common.id, req_id_cpy, am_ok)`).
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_cla_request) and
// beam_bif_load.c (erts_literal_area_collector_send_copy_request_3), OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_cla_request(sender: &crate::Process, to: Pid, req_id: Term) {
    use arinsal_term::message::sigtag;
    let requester = sender.pid();
    let req_id_sz = arinsal_term::size_object(req_id);
    // The request id, then the room to overwrite with the reply 3-tuple.
    let hsz = req_id_sz + 4;
    let mut node = crate::signal_event_node_with_fragment(
        sigtag::make_tag(sigtag::OP_ADJ_MSGQ, sigtag::TYPE_CLA, 0),
        Signal::LiteralAreaCopy(Box::new(crate::LiteralAreaCopyRequest {
            request_id: Term::NIL,
            requester,
            yield_data: None,
        })),
        hsz,
    );
    let request_id = arinsal_term::copy_struct(
        req_id,
        &mut node.heap_fragment().expect("a combined CLA signal"),
        req_id_sz,
    );
    let Signal::LiteralAreaCopy(cla) = &mut node.payload else {
        unreachable!("the node was built as a CLA request");
    };
    cla.request_id = request_id;
    node.set_from(requester.into());
    if let Err(error) = crate::erts_proc_sig_send_signal_node(sender, to, node, sigtag::OP_ADJ_MSGQ)
    {
        send_cla_reply(
            requester,
            error.into_node(),
            Term::atom(arinsal_term::atoms::OK),
        );
    }
}

/// The CLA signal becomes the reply `{copy_literals, ReqId, Result}` to its requester: the
/// tuple is built in the room left in its heap fragment, and the node is the message.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (send_cla_reply), OTP-29.1.1.
fn send_cla_reply(sender: Pid, mut node: MessageNode, result: Term) {
    debug_assert!(result.is_immed());
    node.clear_next();
    let Signal::LiteralAreaCopy(cla) = &node.payload else {
        unreachable!("CLA reply reuses the request node");
    };
    let (requester, request_id) = (cla.requester, cla.request_id);
    let reply = {
        let mut hp = node.heap_fragment().expect("a combined CLA signal");
        arinsal_term::TermBuilder::new(&mut hp).tuple3(
            Term::atom(arinsal_term::atoms::COPY_LITERALS),
            request_id,
            result,
        )
    };
    node.convert_to_message(arinsal_term::message::MessageWords {
        data: Some(arinsal_term::message::MessageData::combined()),
        term: reply,
        token: Term::atom(arinsal_term::atoms::UNDEFINED),
    });
    node.set_from(sender.into());
    let scheduler = crate::erl_process::erts_scheduler();
    match scheduler.send_node(requester, node) {
        Ok(()) | Err(crate::Error::NoProcess) => {}
        Err(error) => panic!("literal-copy reply has no send error except NoProcess: {error}"),
    }
}

/// Handle an already unlinked CLA while exiting.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_cla: exiting), OTP-29.1.1.
pub(crate) fn handle_cla_exiting(
    entries: &mut MessageQueue<'_>,
    sender: Pid,
    mut node: MessageNode,
) {
    let Signal::LiteralAreaCopy(copy) = &mut node.payload else {
        unreachable!("CLA exit handling consumes the request");
    };
    destroy_adj_msgq_yield_markers(entries, &mut copy.yield_data);
    send_cla_reply(sender, node, Term::atom(arinsal_term::atoms::OK));
}

/// Collect the active literal area and return the system task's reduction cost.
// Port of erts/emulator/beam/beam_bif_load.c:1119 (erts_copy_literals_gc) and
// erl_gc.c:1136 (erts_garbage_collect_literals), OTP-29.1.1.
pub(crate) fn copy_literal_area(c_p: *mut Process, fcalls: i32) -> i32 {
    crate::proc_create::raw::garbage_collect_literals(c_p, fcalls)
}

// Return whether the scan found a literal root and the reductions charged by erts.
// Port of erts/emulator/beam/beam_bif_load.c:1012-1113 (`erts_check_copy_literals_gc_need`), OTP-29.1.1.
/// Scan the fields that can still reference the retiring area after checking the queues.
// Port of erts/emulator/beam/beam_bif_load.c:1006 (erts_check_copy_literals_gc_need), OTP-29.1.1.
pub(crate) fn check_copy_literal_area_gc_need(
    heap: &mut arinsal_term::ProcessHeap,
    dictionary: Option<&super::erl_process_dict::ProcDict>,
    area: &LiteralAreas,
) -> (bool, i32) {
    let exception_value = crate::native_hooks::from_raw(heap.abi.exc.fvalue);
    if area.contains(exception_value) {
        heap.abi.exc.freason = arinsal_beamasm::exc::EXC_NULL;
        heap.abi.exc.fvalue = 0;
        heap.abi.ftrace = 0;
    }
    let mut scanned = 1_usize;
    let (found, words) = heap.copy_literal_stack_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) = heap.copy_literal_young_heap_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) = heap.copy_literal_abandoned_heap_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) = heap.copy_literal_old_heap_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    if let Some(dictionary) = dictionary {
        let buckets = dictionary.buckets();
        scanned = scanned.saturating_add(buckets.len());
        if buckets.iter().copied().any(|bucket| area.contains(bucket)) {
            return (true, literal_scan_reds(scanned));
        }
    }
    let (found, words) = heap.copy_literal_heap_fragments_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) =
        Process::copy_literal_message_fragments_reference(heap, |term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let abi = &heap.abi;
    let roots =
        crate::proc_create::raw::arg_reg(abi.arity, abi.max_arg_reg, abi.arg_reg, &abi.def_arg_reg);
    scanned = scanned.saturating_add(roots.len());
    if roots.iter().copied().any(|term| area.contains(term)) {
        return (true, literal_scan_reds(scanned));
    }
    (false, literal_scan_reds(scanned))
}

fn literal_scan_reds(scanned: usize) -> i32 {
    scanned
        .saturating_sub(1)
        .div_euclid(512)
        .saturating_add(1)
        .min(crate::process::CONTEXT_REDS as usize) as i32
}

/// Estimate the root scan in `ERTS_CLA_SCAN_WORDS_PER_RED`, capped at one over the slice limit.
// Port of erts/emulator/beam/beam_bif_load.c:976 (`erts_check_copy_literals_gc_need_max_reds`), OTP-29.1.1.
fn erts_check_copy_literals_gc_need_max_reds(process: &Process) -> i32 {
    let words = 1_usize
        .saturating_add(process.heap.literal_scan_words())
        .saturating_add(
            process
                .dictionary()
                .as_ref()
                .map_or(0, |dictionary| dictionary.buckets().len()),
        );
    words
        .div_ceil(512)
        .min((crate::process::CONTEXT_REDS + 1) as usize) as i32
}

/// `erlang:display/1`.
// Port of erts/emulator/beam/bif.c:4144 (display_1), OTP-29.1.1.
pub(crate) extern "C" fn display_1(_c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [term] = crate::bif_table::bif_args::<1>(reg);
    display(term).word()
}

/// `erlang:display_string/2`: every failure is `BIF_ERROR(BIF_P, BADARG)`.
// Port of erts/emulator/beam/bif.c:4192 (display_string_2), OTP-29.1.1.
pub(crate) extern "C" fn display_string_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let args = crate::bif_table::bif_args::<2>(reg);
    match display_string(&args) {
        Ok(()) => crate::native_hooks::raw(Term::atom(arinsal_term::atoms::TRUE)),
        Err(()) => crate::natives::bif::bif_badarg(c_p),
    }
}

/// `erts_internal:term_to_string/2`.
// Port of erts/emulator/beam/bif.c:4156 (erts_internal_term_to_string_2), OTP-29.1.1.
pub(crate) extern "C" fn term_to_string_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [term, precision] = crate::bif_table::bif_args::<2>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    let limit = if precision == Term::atom(arinsal_term::atoms::UNDEFINED) {
        i32::MAX
    } else if let Some(limit) = precision
        .as_small()
        .filter(|&n| n > 1 && n < i64::from(i32::MAX))
    {
        limit as i32
    } else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    let rendered = printf_t(term, limit);
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
        .bytes_to_list(&rendered)
        .word()
}

/// `erlang:system_flag/2`; the scheduler-data items reach `esdp` through
/// `erts_proc_sched_data(c_p)`.
// Port of erts/emulator/beam/bif.c:4972 (system_flag_2), OTP-29.1.1.
pub(crate) extern "C" fn system_flag_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let args = crate::bif_table::bif_args::<2>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::erts_proc_sched_data(p, |p, esdp| system_flag(p, esdp, &args))
        .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)")
        .word()
}

/// `erts_internal:scheduler_wall_time/1`: any term other than `true` disables accounting;
/// the previous flag is returned.
// Port of erts/emulator/beam/bif.c:5306 (erts_internal_scheduler_wall_time_1), OTP-29.1.1.
pub(crate) extern "C" fn scheduler_wall_time_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [enable] = crate::bif_table::bif_args::<1>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::erts_proc_sched_data(p, |p, esdp| {
        set_scheduler_wall_enabled(p, esdp, atom_name(enable) == Some("true"))
    })
    .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)")
    .word()
}

/// `erlang:bif_return_trap/2`, the continuation of `ERTS_BIF_YIELD_RETURN`.
// Port of erts/emulator/beam/bif.c:5431-5450 (bif_return_trap), OTP-29.1.1.
pub(crate) extern "C" fn bif_return_trap_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [value, tag] = crate::bif_table::bif_args::<2>(reg);
    bif_return_trap(p, value, tag).word()
}

fn bif_return_trap(p: &mut crate::CP<'_>, value: Term, tag: Term) -> Term {
    if tag == Term::atom(arinsal_term::atoms::MULTI_SCHEDULING) {
        let state = crate::erts_is_multi_scheduling_blocked();
        if state == "enabled" {
            erts_bif_prep_error(p, arinsal_term::exc::EXC_UNDEF)
        } else {
            crate::atom_cache::put(state)
        }
    } else {
        value
    }
}

/// `erlang:bif_handle_signals_return/2`, the trap export of `ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN`.
// Port of erts/emulator/beam/bif.c:5452-5498 (`bif_handle_signals_return`) and bif.h:527-528,
// OTP-29.1.1.
pub(crate) extern "C" fn bif_handle_signals_return_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [from, value] = crate::bif_table::bif_args::<2>(reg);
    crate::CP::bif_p(c_p)
        .bif_handle_signals_return(from, value)
        .word()
}

/// `ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN`: `BIF_TRAP2` to `bif_handle_signals_return/2`.
// Port of erts/emulator/beam/bif.h:527-528, OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn handle_signals_from_return(c_p: &mut crate::CP<'_>, from: Term, value: Term) -> Term {
    crate::natives::bif::erts_bif_prep_trap_ret(
        c_p,
        bif_handle_signals_return_export(),
        &[from, value],
    )
}

// Port of erts/emulator/beam/bif.c:4144 (display_1) and :4156
// (erts_internal_term_to_string_2), OTP-29.1.1.
// boot_loop2: init formats fatal boot errors before io_lib is available.
fn display(term: Term) -> Term {
    display_match_spec(term);
    Term::atom(arinsal_term::atoms::TRUE)
}

/// `erts_dsprintf(dsbufp, "%.*T", precision, term)`: the term printed into a buffer.
// Port of erts/emulator/beam/erl_printf_term.c (erts_printf_term) through erl_printf.c
// (erts_dsprintf), OTP-29.1.1.
pub(crate) fn printf_t(term: Term, precision: i32) -> Vec<u8> {
    let mut out = Vec::new();
    arinsal_term::printf_term::erts_printf_t(&mut out, term, precision);
    out
}

/// `erts_printf("%.*T\n", INT_MAX, term)`: `write_f_add_cr` ends the line with CR LF.
pub(crate) fn display_match_spec(term: Term) {
    let mut rendered = printf_t(term, i32::MAX);
    rendered.extend_from_slice(b"\r\n");
    // `erts_printf` does not report a failed write.
    let _ = std::io::stdout().lock().write_all(&rendered);
}

/// `erts_print(ERTS_PRINT_STDOUT, NULL, ...)`: stdout through `write_f_add_cr`, which turns
/// each `\n` into CR LF.
// Port of erts/emulator/beam/erl_printf.c (erts_print, write_f_add_cr), OTP-29.1.1.
pub(crate) fn erts_print_stdout(text: &[u8]) {
    let mut out = Vec::with_capacity(text.len() + text.len() / 16);
    for &byte in text {
        if byte == b'\n' {
            out.push(b'\r');
        }
        out.push(byte);
    }
    // `erts_print` does not report a failed write.
    let _ = std::io::stdout().lock().write_all(&out);
}

// Port of erts/emulator/beam/bif.c:4192 (display_string_2) and
// erts/emulator/beam/utils.c:2945 (erts_unicode_list_to_buf_len, erts_unicode_list_to_buf),
// OTP-29.1.1.
// boot_loop1: logger_simple_h writes directly to stdout after a boot failure.
fn display_string(args: &[Term]) -> Result<(), ()> {
    fn write_bytes(destination: &str, bytes: &[u8]) -> Result<(), ()> {
        match destination {
            "stdout" => std::io::stdout().lock().write_all(bytes),
            "stderr" => std::io::stderr().lock().write_all(bytes),
            _ => return Err(()),
        }
        .map_err(|_| ())
    }

    let destination = args[0]
        .as_atom()
        .and_then(|atom| global_atoms().text(atom))
        .filter(|dest| matches!(*dest, "stdout" | "stderr"))
        .ok_or(())?;

    let string = args[1];
    if string == Term::NIL || Cons::list_val(string).is_some() {
        let mut bytes = Vec::new();
        let mut current = string;
        while current != Term::NIL {
            let cell = Cons::list_val(current).ok_or(())?;
            let codepoint = cell.head().as_small().ok_or(())?;
            let ch = u32::try_from(codepoint)
                .ok()
                .and_then(char::from_u32)
                .ok_or(())?;
            let mut buf = [0_u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            current = cell.tail();
        }
        write_bytes(destination, &bytes)
    } else if let Some(result) =
        arinsal_term::erl_bits::with_aligned_bytes(string, |bytes| write_bytes(destination, bytes))
    {
        result
    } else {
        Err(())
    }
}

/// The `system_info/1` items that need only the calling process, as erts computes them from
/// `c_p` and globals: the light BIF path runs them without leaving the generated code.
/// `None` means the item is not one of them (the scheduler path or the BIF table answers).
// Port of erts/emulator/beam/erl_bif_info.c (system_info_1), OTP-29.1.1.
pub(crate) fn system_info_process_item(p: &mut crate::CP<'_>, name: &str) -> Option<Term> {
    match Some(name) {
        Some("alloc_util_allocators") => Some(allocator_names(p)),
        Some("allocator") => Some(all_allocator_options(p)),
        // Port of erts/emulator/beam/erl_bif_info.c:2942, OTP-29.1.1.
        Some("process_count") => Some(non_neg(p, process_count() as u64)),
        // Port of erts/emulator/beam/erl_bif_info.c:2946, OTP-29.1.1.
        Some("port_count") => Some(non_neg(p, crate::port::erts_port().live_count() as u64)),
        // Port of erts/emulator/beam/erl_bif_info.c:3521, OTP-29.1.1.
        Some("atom_count") => Some(non_neg(p, global_atoms().len() as u64)),
        // Port of erts/emulator/beam/erl_gc.c:243-291 (erts_init_gc) and :353-381
        // (erts_heap_sizes), OTP-29.1.1.
        Some("heap_sizes") => Some(heap_sizes(p)),
        // Port of erts/emulator/beam/erl_bif_info.c:3518 (atom_limit), OTP-29.1.1.
        Some("atom_limit") => Some(non_neg(p, global_atoms().limit() as u64)),
        // Port of erts/emulator/beam/erl_bif_info.c:3408-3411, OTP-29.1.1.
        Some("scheduling_statistics") => Some(scheduling_statistics_term(p, false)),
        Some("total_scheduling_statistics") => Some(scheduling_statistics_term(p, true)),
        // Port of erts/emulator/beam/erl_bif_info.c:3418 (dist_buf_busy_limit), OTP-29.1.1:
        // `erts_dist_buf_busy_limit` in bytes (+zdbbl, set before the node is alive).
        Some("dist_buf_busy_limit") => {
            let limit = crate::node_tables::lock().distribution_buffer_busy_limit;
            Some(non_neg(p, limit))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:3426 (delayed_node_table_gc) and
        // erl_node_tables.c (erts_delayed_node_table_gc), OTP-29.1.1: the live delay, which
        // `erts_debug:set_internal_state(node_tab_delayed_delete, _)` changes.
        Some("delayed_node_table_gc") => Some(match crate::node_tables::delayed_node_table_gc() {
            crate::node_tables::NODE_TAB_DELAY_GC_INFINITY => {
                Term::atom(arinsal_term::atoms::INFINITY)
            }
            secs => non_neg(p, secs),
        }),
        // Port of erts/emulator/beam/erl_bif_info.c:3524-3529, OTP-29.1.1.
        Some("tolerant_timeofday") => Some(Term::atom(arinsal_term::atoms::DISABLED)),
        // Port of erts/emulator/beam/erl_bif_info.c:3515, OTP-29.1.1.
        Some("ets_count") => Some(non_neg(
            p,
            crate::erl_process::erts_scheduler_if_started()
                .map(|scheduler| scheduler.erts_ets_table_count())
                .unwrap_or(0) as u64,
        )),
        // Port of erts/emulator/beam/erl_bif_info.c:3547-3548, OTP-29.1.1.
        Some("system_logger") => Some(system_logger(p.process())),
        Some("debug_compiled") => Some(Term::atom(arinsal_term::atoms::FALSE)),
        // Port of erts/emulator/beam/erl_bif_info.c (system_info_1), OTP-29.1.1.
        Some("port_tasks") => Some(Term::atom(arinsal_term::atoms::TRUE)),
        Some("io_thread" | "lock_counting") => Some(Term::atom(arinsal_term::atoms::FALSE)),
        Some("literal_test") => Some(crate::atom_cache::put("range")),
        Some("reader_groups_map") => Some(cpu_groups_map_info(p)),
        Some("decentralized_counter_groups_map") => {
            Some(super::erl_cpu_topology::decentralized_counter_groups_map(p))
        }
        Some("dist_ctrl") => Some(dist_ctrl_info(p)),
        Some("modified_timing_level") => Some(
            crate::erl_init::modified_timing_level()
                .and_then(|level| Term::small(i64::from(level)))
                .unwrap_or_else(|| crate::atom_cache::put("undefined")),
        ),
        Some("halt_flush_timeout") => Some(
            arinsal_args::active_emulator_flags()
                .ignored
                .iter()
                .find(|flag| flag.name == "+zhft")
                .and_then(|flag| flag.value.as_deref())
                .and_then(|timeout| timeout.parse::<i64>().ok())
                .filter(|timeout| *timeout >= 0)
                .and_then(Term::small)
                .unwrap_or_else(|| crate::atom_cache::put("infinity")),
        ),
        // Port of erts/emulator/beam/erl_bif_info.c:3487-3511 (system_info_1, compile_info), OTP-29.1.1.
        Some("compile_info") => Some(compile_info(p)),
        // Port of erts/emulator/beam/erl_bif_info.c:3563-3634 (system_info_1, embedded_3pps), OTP-29.1.1.
        Some("embedded_3pps") => Some(embedded_3pps(p)),
        // Port of erts/emulator/beam/erl_bif_info.c:3445-3447 and utils.c:3261 (erts_get_emu_args), OTP-29.1.1.
        Some("emu_args") => Some(emu_args(p)),
        Some("thread_progress") => {
            crate::thread_progress_debug_print_state();
            Some(Term::atom(arinsal_term::atoms::TRUE))
        }
        Some("update_cpu_info") => Some(crate::atom_cache::put(
            if arinsal_alloc::cpuinfo::update_cpu_info() {
                "changed"
            } else {
                "unchanged"
            },
        )),
        // Port of erts/emulator/beam/erl_bif_info.c:3448-3449, OTP-29.1.1.
        // Arinsal's loaded BEAM select instructions use the jump-table dispatch path.
        Some("beam_jump_table") => Some(Term::atom(arinsal_term::atoms::TRUE)),
        // Port of erts/emulator/beam/erl_bif_info.c:3370-3376, OTP-29.1.1.
        Some("lock_checking") => Some(Term::atom(arinsal_term::atoms::FALSE)),
        // Port of erts/emulator/beam/erl_bif_info.c:2888-2889, OTP-29.1.1.
        Some("ets_always_compress") => Some(Term::atom(arinsal_term::atoms::FALSE)),
        // Port of erts/emulator/beam/erl_bif_info.c:3412 (taints), OTP-29.1.1.
        Some("taints") => Some(crate::ddll::taint_term(p)),
        // Port of erts/emulator/beam/erl_bif_info.c:3235-3248 (driver_version, nif_version), OTP-29.1.1.
        Some("driver_version") => Some(crate::ddll::text_term(
            p,
            &format!(
                "{}.{}",
                crate::drv::layout::ERL_DRV_EXTENDED_MAJOR_VERSION,
                crate::drv::layout::ERL_DRV_EXTENDED_MINOR_VERSION
            ),
        )),
        Some("nif_version") => Some(crate::ddll::text_term(p, "2.18")),
        Some("threads") => Some(Term::atom(arinsal_term::atoms::TRUE)),
        Some("check_io") => Some(check_io_info(p)),
        // Port of erts/emulator/beam/erl_bif_info.c:3222 (system_info_1 cpu_quota), OTP-29.1.1.
        Some("cpu_quota") => {
            let quota = arinsal_alloc::cpuinfo::cpu_info().quota;
            Some(if quota > 0 {
                non_neg(p, quota as u64)
            } else {
                crate::atom_cache::put("unknown")
            })
        }
        Some("ethread_info") => Some(ethread_info(p)),
        // Port of erts/emulator/beam/erl_bif_info.c (system_info_1) and
        // erts/lib_src/common/ethr_aux.c (ethr_no_used_tse), OTP-29.1.1. Arinsal does not
        // allocate ETHR thread-specific event objects, so its used-event count is zero.
        Some("ethread_used_tse") => Some(non_neg(p, 0)),
        Some("max_integer") => Some(max_integer(p)),
        // Port of erts/emulator/beam/erl_bif_info.c:3179 (system_info_1), OTP-29.1.1.
        Some("creation") => Some(non_neg(p, u64::from(crate::node_tables::this_node().1))),
        // Port of erts/emulator/beam/erl_bif_info.c:3258-3347 (system_info_1), OTP-29.1.1.
        Some("schedulers" | "schedulers_total" | "run_queues") => {
            Some(non_neg(p, crate::erts_no_schedulers() as u64))
        }
        Some(
            name @ ("schedulers_online"
            | "schedulers_active"
            | "schedulers_state"
            | "all_schedulers_state"
            | "dirty_cpu_schedulers"
            | "dirty_cpu_schedulers_online"
            | "dirty_io_schedulers"),
        ) => Some(schedulers_state(p, name)),
        // Port of erts/emulator/beam/erl_bif_info.c:3032-3037 (thread_pool_size), OTP-29.1.1.
        Some("thread_pool_size") => Some(non_neg(p, crate::drv::erts_async_max_threads() as u64)),
        // Port of erts/emulator/beam/erl_bif_info.c (system_info_1 garbage_collection), OTP-29.1.1:
        // the four tuples in the order erts conses them.
        Some("garbage_collection") => {
            let max_heap = Term::make_small(H_MAX_SIZE.load(Ordering::Relaxed) as i64);
            let max_heap = tuple(
                p,
                &[Term::atom(arinsal_term::atoms::MAX_HEAP_SIZE), max_heap],
            );
            let bin_vheap =
                heap_min_info(p, arinsal_term::atoms::MIN_BIN_VHEAP_SIZE, &BIN_VH_MIN_SIZE);
            let heap = heap_min_info(p, arinsal_term::atoms::MIN_HEAP_SIZE, &H_MIN_SIZE);
            let sweep = tagged(
                p,
                "fullsweep_after",
                u64::from(ERTS_MAX_GEN_GCS.load(Ordering::Relaxed)),
            );
            Some(cons_list(p, &[max_heap, bin_vheap, heap, sweep]))
        }
        Some("fullsweep_after") => {
            let value = ERTS_MAX_GEN_GCS.load(Ordering::Relaxed);
            Some(tagged(p, "fullsweep_after", u64::from(value)))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2884-2885, OTP-29.1.1.
        Some("trace_control_word") => {
            Some(crate::natives::erl_db_util::db_get_trace_control_word())
        }
        Some("min_heap_size") => Some(heap_min_info(
            p,
            arinsal_term::atoms::MIN_HEAP_SIZE,
            &H_MIN_SIZE,
        )),
        Some("min_bin_vheap_size") => Some(heap_min_info(
            p,
            arinsal_term::atoms::MIN_BIN_VHEAP_SIZE,
            &BIN_VH_MIN_SIZE,
        )),
        Some("max_heap_size") => {
            let value = crate::erl_gc::max_heap_size();
            Some(max_heap_map(p, value))
        }
        Some("multi_scheduling") => Some(crate::atom_cache::put(
            crate::erts_is_multi_scheduling_blocked(),
        )),
        // Port of erts/emulator/beam/erl_bif_info.c:3390 (multi_scheduling_blockers), OTP-29.1.1.
        Some(name @ ("multi_scheduling_blockers" | "normal_multi_scheduling_blockers")) => {
            let normal = name.starts_with("normal");
            Some(multi_scheduling_blockers(p, normal))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:3251 and
        // erts/emulator/beam/erl_cpu_topology.c:662-692, OTP-29.1.1.
        Some("scheduler_bind_type") => {
            let bind_type = super::erl_cpu_topology::scheduler_bind_type();
            let atom_name = match bind_type {
                "default_bind" => "thread_no_node_processor_spread",
                "spread" | "s" => "spread",
                "processor_spread" | "ps" => "processor_spread",
                "thread_spread" | "ts" => "thread_spread",
                "thread_no_node_processor_spread" | "tnnps" => "thread_no_node_processor_spread",
                "no_node_processor_spread" | "nnps" => "no_node_processor_spread",
                "no_node_thread_spread" | "nnts" => "no_node_thread_spread",
                "no_spread" | "ns" => "no_spread",
                _ => "unbound",
            };
            Some(crate::atom_cache::put(atom_name))
        }
        Some("scheduler_bindings") => {
            let bindings =
                crate::erts_proc_sched_data_ref(p.process(), crate::erts_get_schedulers_binds)
                    .expect("system_info runs on a scheduler");
            let values = bindings
                .into_iter()
                .map(|cpu| {
                    cpu.map_or_else(
                        || crate::atom_cache::put("unbound"),
                        |cpu| small(cpu as i64),
                    )
                })
                .collect::<Vec<_>>();
            Some(tuple(p, &values))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:3352-3353, OTP-29.1.1.
        Some("port_parallelism") => Some(Term::atom(
            if arinsal_args::active_scheduler_options()
                .0
                .port_parallelism
                .unwrap_or(false)
            {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            },
        )),
        Some("sequential_tracer") => Some(crate::seq_trace::system_tracer_info(p)),
        _ => None,
    }
}

/// Heap words required by `erts_bld_uint` for an unsigned 64-bit value.
// Port of erts/emulator/beam/utils.c (erts_bld_uint), OTP-29.1.1.
#[inline]
fn uint_words(value: u64) -> usize {
    2 * usize::from(value > arinsal_term::MAX_SMALL as u64)
}

/// Heap words required by `erts_bld_sint64` for a signed 64-bit value.
// Port of erts/emulator/beam/utils.c (erts_bld_sint64), OTP-29.1.1.
#[inline]
pub(crate) fn sint_words(value: i64) -> usize {
    2 * usize::from(Term::small(value).is_none())
}

/// Heap words required for a flatmap with `size` entries (`1..=32`): key tuple + flatmap object.
// Port of erts/emulator/beam/erl_map.h (MAP_HEADER_FLATMAP_SZ), OTP-29.1.1.
#[inline]
pub(crate) const fn flatmap_words(size: usize) -> usize {
    2 * size + 4
}

#[inline]
fn bool_atom(value: bool) -> Term {
    Term::atom(if value {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    })
}

/// Build a Unicode codepoint list onto `Term::NIL` using `2 * text.chars().count()` words.
// Port of erts/emulator/beam/utils.c (buf_to_intlist / erts_bld_string), OTP-29.1.1.
fn bld_char_list<H: HeapAlloc + ?Sized>(builder: &mut TermBuilder<'_, H>, text: &str) -> Term {
    let mut list = Term::NIL;
    for ch in text.chars().rev() {
        list = builder.cons(Term::make_small(ch as i64), list);
    }
    list
}

/// Prepend byte-valued small integers onto `tail` using `2 * bytes.len()` words.
// Port of erts/emulator/beam/utils.c (buf_to_intlist), OTP-29.1.1.
fn bld_bytes_list<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    bytes: &[u8],
    mut tail: Term,
) -> Term {
    for &byte in bytes.iter().rev() {
        tail = builder.cons(Term::make_small(i64::from(byte)), tail);
    }
    tail
}

/// Prepend `{key, value}` onto `tail` using `5` words (`TUPLE2` + `CONS`).
// Port of erts/emulator/beam/utils.c (erts_bld_2tup_list), OTP-29.1.1.
#[inline]
fn bld_kv_cons<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    key: Term,
    value: Term,
    tail: Term,
) -> Term {
    let pair = builder.tuple2(key, value);
    builder.cons(pair, tail)
}

/// Build a tuple directly in reserved heap words without a `Result` error path.
// Port of erts/emulator/beam/utils.c (erts_bld_tuplev), OTP-29.1.1.
fn bld_tuple<H: HeapAlloc + ?Sized>(builder: &mut TermBuilder<'_, H>, elems: &[Term]) -> Term {
    if elems.is_empty() {
        return arinsal_term::global_empty_tuple();
    }
    let mut block = builder.reserve_boxed_words(1 + elems.len(), 0);
    block.write_header((elems.len() as u64) << 6);
    for &elem in elems {
        block.write_term(elem);
    }
    block.finish()
}

/// Build a flatmap directly in `flatmap_words(N)` reserved heap words (`1 <= N <= 32`).
// Port of erts/emulator/beam/erl_map.c:673 (erts_map_from_ks_and_vs), OTP-29.1.1.
pub(crate) fn bld_flatmap<const N: usize, H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    mut pairs: [(Term, Term); N],
) -> Term {
    // Port of erts/emulator/beam/erl_map.h:185 (MAP_HEADER_FLATMAP), OTP-29.1.1.
    const MAP_HEADER_FLATMAP: u64 = 0x12c;
    debug_assert!((1..=32).contains(&N));
    pairs.sort_by(|a, b| arinsal_term::flat_key_cmp(a.0, b.0).cmp(&0));
    debug_assert!(
        pairs
            .windows(2)
            .all(|w| arinsal_term::flat_key_cmp(w[0].0, w[1].0) < 0)
    );
    let mut block = builder.reserve_boxed_words(flatmap_words(N), 0);
    block.write_header((N as u64) << 6);
    for (key, _) in pairs {
        block.write_term(key);
    }
    let key_tuple = block.term_at(0);
    block.write_header(MAP_HEADER_FLATMAP);
    block.write_header(N as u64);
    block.write_term(key_tuple);
    for (_, value) in pairs {
        block.write_term(value);
    }
    block.finish_at(N + 1)
}

// Port of erts/emulator/beam/erl_bif_info.c:3487-3511 (system_info_1, compile_info), OTP-29.1.1.
fn compile_info(p: &mut crate::CP<'_>) -> Term {
    let ldflags = option_env!("CARGO_ENCODED_RUSTFLAGS").unwrap_or("");
    let cflags = std::env::consts::ARCH;
    let config_h = if cfg!(debug_assertions) {
        "debug_assertions"
    } else {
        "optimized"
    };
    let hsz = 3 * (2 + 3)
        + 2 * (ldflags.chars().count() + cflags.chars().count() + config_h.chars().count());
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    let text = bld_char_list(&mut builder, config_h);
    res = bld_kv_cons(&mut builder, crate::atom_cache::put("config_h"), text, res);
    let text = bld_char_list(&mut builder, cflags);
    res = bld_kv_cons(&mut builder, crate::atom_cache::put("cflags"), text, res);
    let text = bld_char_list(&mut builder, ldflags);
    res = bld_kv_cons(&mut builder, crate::atom_cache::put("ldflags"), text, res);
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_bif_info.c:3563-3634 (system_info_1, embedded_3pps), OTP-29.1.1.
fn embedded_3pps(p: &mut crate::CP<'_>) -> Term {
    const INCLUDED: &[&str] = &["ryu", "zstd", "zlib"];
    const EXCLUDED: &[&str] = &["asmjit", "pcre2", "STL"];
    let hsz = 2 * (INCLUDED.len() + EXCLUDED.len()) + flatmap_words(2);
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut included = Term::NIL;
    for name in INCLUDED.iter().rev() {
        included = builder.cons(crate::atom_cache::put(name), included);
    }
    let mut excluded = Term::NIL;
    for name in EXCLUDED.iter().rev() {
        excluded = builder.cons(crate::atom_cache::put(name), excluded);
    }
    let map = bld_flatmap(
        &mut builder,
        [
            (crate::atom_cache::put("included"), included),
            (crate::atom_cache::put("excluded"), excluded),
        ],
    );
    debug_assert_eq!(hp.cursor(), hp.limit());
    map
}

// Port of erts/emulator/beam/erl_bif_info.c:3445-3447 and
// erts/emulator/beam/utils.c:3261 (erts_get_emu_args), OTP-29.1.1.
fn emu_args(p: &mut crate::CP<'_>) -> Term {
    let args = arinsal_args::active_emu_args();
    let hsz: usize = args
        .iter()
        .map(|value| 2 * (value.chars().count() + 1))
        .sum();
    if hsz == 0 {
        return Term::NIL;
    }
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for value in args.iter().rev() {
        let arg = bld_char_list(&mut builder, value);
        res = builder.cons(arg, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_gc.c (erts_heap_sizes), OTP-29.1.1.
fn heap_sizes(p: &mut crate::CP<'_>) -> Term {
    let sizes = arinsal_term::heap_sizes();
    let mut reservation = HeapReservation::new(p.heap_mut(), 2 * sizes.len());
    let mut builder = TermBuilder::new(&mut reservation);
    let mut list = Term::NIL;
    for &size in sizes.iter().rev() {
        // The capped 64-bit erts table fits in small terms.
        list = builder.cons(Term::make_small(size as i64), list);
    }
    debug_assert_eq!(reservation.cursor(), reservation.limit());
    list
}

// Port of erts/emulator/beam/erl_alloc.c:2805 (erts_alloc_util_allocators), OTP-29.1.1.
fn allocator_names(p: &mut crate::CP<'_>) -> Term {
    // Names are interned from the highest allocator down, as erl_alloc.c does.
    alloc_atoms::note_alloc_util_allocator_names();
    const NAMES: &[&str] = &[
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
    ];
    let mut hp = HeapReservation::new(p.heap_mut(), 2 * NAMES.len());
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for name in NAMES.iter().rev() {
        res = builder.cons(crate::atom_cache::put(name), res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_bif_info.c:2943 (system_info process_count), OTP-29.1.1.
fn process_count() -> usize {
    crate::erl_process::erts_scheduler_if_started().map_or(1, |scheduler| scheduler.process_count())
}

// Port of erts/emulator/beam/erl_bif_info.c:2950-2979 (system_info_1: info/procs/loaded/dist),
// OTP-29.1.1.
pub(crate) fn system_info_dump(p: &mut crate::CP<'_>, selector: &str) -> Term {
    let dump = match selector {
        "info" => format!("Arinsal emulator\nProcesses: {}\n", process_count()),
        "procs" => {
            let pids = crate::process::process_pids();
            let mut dump = String::new();
            for pid in pids {
                use std::fmt::Write as _;
                let _ = writeln!(dump, "{pid:?}");
            }
            dump
        }
        "loaded" => {
            let mut dump = String::new();
            let ix = crate::code_ix::erts_active_code_ix();
            for module in crate::module::modules(ix).filter(|module| module.curr().is_some()) {
                use std::fmt::Write as _;
                let name = global_atoms().text(module.module).unwrap_or_default();
                let _ = writeln!(dump, "{name}");
            }
            dump
        }
        "dist" => {
            let mut dump = String::new();
            for (_, dep) in crate::node_tables::dist_entries() {
                let entry = dep.lock();
                if entry.connected {
                    use std::fmt::Write as _;
                    let _ = writeln!(dump, "{} ({})", entry.name, entry.connection_id);
                }
            }
            dump
        }
        _ => unreachable!("system_info_dump only handles info and procs"),
    };
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).new_binary_from_data(dump.as_bytes())
}

pub(crate) fn system_logger(_process: &Process) -> Term {
    crate::erl_trace::erts_get_system_logger()
}

/// `erts_set_system_logger(am_logger)` of the dispatcher after a bad logger pid.
pub(crate) fn reset_system_logger() {
    crate::erl_trace::erts_set_system_logger(Term::atom(arinsal_term::atoms::LOGGER));
}

// Port of erts/emulator/beam/erl_trace.c (erts_get_system_logger, erts_set_system_logger), OTP-29.1.1.

// Port of erts/emulator/beam/erl_alloc.c:1708-1840 (handle_args), OTP-29.1.1.
fn allocator_global_settings(
    flags: &[arinsal_args::IgnoredFlag],
) -> (i64, i64, i64, &'static str, i64, u64, bool) {
    let (mut amcbf, mut rmcbf, mut mcs) = (4 * 1024 * 1024, 20, 10);
    let (mut lock_memory, mut ycs, mut mmc, mut sac) = ("no", 1024 * 1024, u64::MAX, true);
    for flag in flags {
        let Some(value) = flag.value.as_deref() else {
            continue;
        };
        let Some(amount) = parse_flag_integer(value) else {
            match flag.name.as_str() {
                "+Mlpm" => lock_memory = if value == "all" { "all" } else { "no" },
                "+Musac" => sac = value == "true",
                _ => {}
            }
            continue;
        };
        match flag.name.as_str() {
            "+MMamcbf" => amcbf = amount.saturating_mul(1024).min(i64::MAX as u64) as i64,
            "+MMrmcbf" => rmcbf = amount.min(i64::MAX as u64) as i64,
            "+MMmcs" => mcs = amount.min(i64::MAX as u64) as i64,
            "+Muycs" => ycs = amount.saturating_mul(1024).min(i64::MAX as u64) as i64,
            "+Mummc" => mmc = amount,
            _ => {}
        }
    }
    (amcbf, rmcbf, mcs, lock_memory, ycs, mmc, sac)
}

// Port of erts/emulator/beam/erl_alloc.c (erts_alloc_init, handle_au_arg), OTP-29.1.1.
fn allocator_reply_spec(
    name: &str,
    configured: &arinsal_args::ActiveAllocatorOptions,
) -> Option<AllocatorSystemInfo> {
    let schedulers = configured
        .schedulers
        .and_then(|count| usize::try_from(count).ok())
        .filter(|count| *count > 0)
        .unwrap_or_else(|| arinsal_alloc::cpuinfo::default_schedulers().0);
    let mut spec = default_allocator(name, schedulers)?;
    apply_allocator_overrides(&mut spec, name, &configured.flags, schedulers);
    Some(spec)
}

// Port of erts/emulator/beam/erl_alloc.c:2903 (erts_allocator_options),
// erts/emulator/beam/erl_alloc_util.c (erts_alcu_info_options, erts_alcu_au_info_options),
// erts/emulator/sys/common/erl_mseg.c (erts_mseg_info_options) and
// erts/emulator/sys/common/erl_mmap.c (erts_mmap_info_options), OTP-29.1.1.
fn all_allocator_options(p: &mut crate::CP<'_>) -> Term {
    alloc_atoms::note_allocator_catalog();
    let active = arinsal_args::active_allocator_options();
    let (amcbf, rmcbf, mcs, _lock_memory, ycs, mmc, sac) = allocator_global_settings(&active.flags);
    let lock_memory = if arinsal_alloc::typed::lock_all_physical_memory() {
        "all"
    } else {
        "no"
    };
    let stat = arinsal_alloc::sys_alloc_stat();
    let mmap_opts = arinsal_alloc::mmap::default_mapper().info_options();
    let schedulers = active
        .schedulers
        .and_then(|count| usize::try_from(count).ok())
        .filter(|count| *count > 0)
        .unwrap_or_else(|| arinsal_alloc::cpuinfo::default_schedulers().0);

    const ALLOC_UTIL_NAMES: [&str; 10] = [
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
    ];
    let mut util_specs = Vec::with_capacity(ALLOC_UTIL_NAMES.len());
    let mut use_mseg = false;
    for name in ALLOC_UTIL_NAMES {
        if let Some(mut spec) = default_allocator(name, schedulers) {
            apply_allocator_overrides(&mut spec, name, &active.flags, schedulers);
            spec.enabled = arinsal_alloc::typed::allocator_is_enabled(name);
            if spec.enabled {
                use_mseg = true;
            }
            util_specs.push((name, spec));
        }
    }
    let mut test = default_allocator("test_alloc", schedulers).unwrap();
    apply_allocator_overrides(&mut test, "test_alloc", &active.flags, schedulers);
    test.enabled = arinsal_alloc::typed::allocator_is_enabled("test_alloc");
    if test.enabled {
        use_mseg = true;
    }

    // Port of erts/emulator/beam/erl_alloc.c:3010-3027 (`features`), OTP-29.1.1.
    let mut names = Vec::with_capacity(15);
    if arinsal_alloc::typed::allocator_is_enabled("sys_alloc") {
        names.push("sys_alloc");
    }
    for (name, spec) in &util_specs {
        if spec.enabled {
            names.push(*name);
        }
    }
    if test.enabled {
        names.push("test_alloc");
    }
    if use_mseg {
        names.push("mseg_alloc");
    }
    names.push("sys_aligned_alloc");
    names.push("literal_mmap");
    let glibc_version = allocator_glibc_version();

    // Pass 1: exact heap size, as erts_allocator_options does with szp.
    let mut hsz = 5; // outer 4-tuple
    if let Some((major, minor)) = glibc_version {
        hsz += 4 + sint_words(major) + sint_words(minor);
    }
    hsz += 2 * names.len(); // features list
    // settings list entries: sys_alloc + util_specs + test_alloc + [mseg_alloc] + alloc_util
    // + erts_mmap + lock_physical_memory
    let settings_count = 5 + usize::from(use_mseg) + util_specs.len();
    hsz += 5 * settings_count;
    hsz += sys_alloc_options_size(&stat);
    for (_, spec) in &util_specs {
        hsz += if spec.enabled {
            allocator_options_size(spec, true, None)
        } else {
            5 // [{e, false}]
        };
    }
    hsz += if test.enabled {
        allocator_options_size(&test, true, None)
    } else {
        5 // [{e, false}]
    };
    if use_mseg {
        hsz += 15 + sint_words(amcbf) + sint_words(rmcbf) + sint_words(mcs); // mseg_alloc
    }
    hsz += 15 + uint_words(mmc) + sint_words(ycs); // alloc_util
    hsz += mmap_options_size(&mmap_opts);

    // Pass 2: single HAlloc and direct build.
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);

    let mut settings = Term::NIL;
    settings = bld_kv_cons(
        &mut builder,
        crate::atom_cache::put("lock_physical_memory"),
        crate::atom_cache::put(lock_memory),
        settings,
    );
    let mmap_term = bld_mmap_options(&mut builder, &mmap_opts);
    settings = bld_kv_cons(
        &mut builder,
        crate::atom_cache::put("erts_mmap"),
        mmap_term,
        settings,
    );
    let au_term = bld_alloc_util_options(&mut builder, ycs, mmc, sac);
    settings = bld_kv_cons(
        &mut builder,
        crate::atom_cache::put("alloc_util"),
        au_term,
        settings,
    );
    if use_mseg {
        let mseg_term = {
            let mut list = Term::NIL;
            let mcs_term = builder.int_from_i64(mcs);
            list = bld_kv_cons(&mut builder, crate::atom_cache::put("mcs"), mcs_term, list);
            let rmcbf_term = builder.int_from_i64(rmcbf);
            list = bld_kv_cons(
                &mut builder,
                crate::atom_cache::put("rmcbf"),
                rmcbf_term,
                list,
            );
            let amcbf_term = builder.int_from_i64(amcbf);
            bld_kv_cons(
                &mut builder,
                crate::atom_cache::put("amcbf"),
                amcbf_term,
                list,
            )
        };
        settings = bld_kv_cons(
            &mut builder,
            crate::atom_cache::put("mseg_alloc"),
            mseg_term,
            settings,
        );
    }
    let test_term = if test.enabled {
        bld_allocator_options(&mut builder, &test, true, None)
    } else {
        bld_kv_cons(
            &mut builder,
            crate::atom_cache::put("e"),
            Term::atom(arinsal_term::atoms::FALSE),
            Term::NIL,
        )
    };
    settings = bld_kv_cons(
        &mut builder,
        crate::atom_cache::put("test_alloc"),
        test_term,
        settings,
    );
    for (name, spec) in util_specs.iter().rev() {
        let opts = if spec.enabled {
            bld_allocator_options(&mut builder, spec, true, None)
        } else {
            bld_kv_cons(
                &mut builder,
                crate::atom_cache::put("e"),
                Term::atom(arinsal_term::atoms::FALSE),
                Term::NIL,
            )
        };
        settings = bld_kv_cons(&mut builder, crate::atom_cache::put(name), opts, settings);
    }
    let sys_term = bld_sys_alloc_options(&mut builder, &stat);
    settings = bld_kv_cons(
        &mut builder,
        crate::atom_cache::put("sys_alloc"),
        sys_term,
        settings,
    );

    let mut features = Term::NIL;
    for name in names.iter().rev() {
        features = builder.cons(crate::atom_cache::put(name), features);
    }

    let (malloc, malloc_version) = match glibc_version {
        Some((major, minor)) => {
            let minor_term = builder.int_from_i64(minor);
            let tail = builder.cons(minor_term, Term::NIL);
            let major_term = builder.int_from_i64(major);
            let version = builder.cons(major_term, tail);
            (crate::atom_cache::put("glibc"), version)
        }
        None => (Term::atom(arinsal_term::atoms::UNDEFINED), Term::NIL),
    };

    let res = builder.tuple4(malloc, malloc_version, features, settings);
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_alloc.c:2947-2972 (erts_allocator_options sys_alloc), OTP-29.1.1.
fn sys_alloc_options_size(stat: &arinsal_alloc::SysAllocStat) -> usize {
    let mut hsz = 10; // {e, true}, {m, libc}
    if stat.trim_threshold >= 0 {
        hsz += 5 + sint_words(i64::from(stat.trim_threshold));
    }
    if stat.top_pad >= 0 {
        hsz += 5 + sint_words(i64::from(stat.top_pad));
    }
    hsz
}

fn bld_sys_alloc_options<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    stat: &arinsal_alloc::SysAllocStat,
) -> Term {
    let mut list = Term::NIL;
    if stat.top_pad >= 0 {
        let tp = builder.int_from_i64(i64::from(stat.top_pad));
        list = bld_kv_cons(builder, crate::atom_cache::put("tp"), tp, list);
    }
    if stat.trim_threshold >= 0 {
        let tt = builder.int_from_i64(i64::from(stat.trim_threshold));
        list = bld_kv_cons(builder, crate::atom_cache::put("tt"), tt, list);
    }
    list = bld_kv_cons(
        builder,
        crate::atom_cache::put("m"),
        crate::atom_cache::put("libc"),
        list,
    );
    bld_kv_cons(
        builder,
        crate::atom_cache::put("e"),
        Term::atom(arinsal_term::atoms::TRUE),
        list,
    )
}

// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_au_info_options), OTP-29.1.1.
fn bld_alloc_util_options<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    ycs: i64,
    mmc: u64,
    sac: bool,
) -> Term {
    let mut list = Term::NIL;
    list = bld_kv_cons(builder, crate::atom_cache::put("sac"), bool_atom(sac), list);
    let ycs_term = builder.int_from_i64(ycs);
    list = bld_kv_cons(builder, crate::atom_cache::put("ycs"), ycs_term, list);
    let mmc_term = builder.int_from_u64(mmc);
    bld_kv_cons(builder, crate::atom_cache::put("mmc"), mmc_term, list)
}

// Port of erts/emulator/sys/common/erl_mmap.c (erts_mmap_info_options), OTP-29.1.1.
fn mmap_options_size(options: &arinsal_alloc::mmap::MmapOptions) -> usize {
    let mut hsz = 5 + uint_words(options.scs as u64);
    if let Some(sc) = options.supercarrier {
        hsz += 15 + uint_words(sc.scrfsd as u64);
    }
    hsz
}

fn bld_mmap_options<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    options: &arinsal_alloc::mmap::MmapOptions,
) -> Term {
    let mut list = Term::NIL;
    if let Some(sc) = options.supercarrier {
        let scrfsd = builder.int_from_u64(sc.scrfsd as u64);
        list = bld_kv_cons(builder, crate::atom_cache::put("scrfsd"), scrfsd, list);
        list = bld_kv_cons(
            builder,
            crate::atom_cache::put("scrpm"),
            bool_atom(sc.scrpm),
            list,
        );
        list = bld_kv_cons(
            builder,
            crate::atom_cache::put("sco"),
            bool_atom(sc.sco),
            list,
        );
    }
    let scs = builder.int_from_u64(options.scs as u64);
    bld_kv_cons(builder, crate::atom_cache::put("scs"), scs, list)
}

// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_info_options), OTP-29.1.1.
fn allocator_options_size(
    spec: &AllocatorSystemInfo,
    global: bool,
    pool_options: Option<&arinsal_alloc::alloc_util::AllocUtilOptions>,
) -> usize {
    let mut hsz = 21 * 5; // 20 base entries + `as`
    if spec.atags > 1 {
        hsz += uint_words(spec.atags);
    }
    hsz += uint_words(spec.sbct)
        + uint_words(spec.asbcst)
        + uint_words(spec.rsbcst)
        + uint_words(spec.rsbcmt)
        + uint_words(spec.rmbcmt)
        + uint_words(spec.mmbcs)
        + uint_words(spec.mmmbc)
        + uint_words(spec.mmsbc)
        + uint_words(spec.lmbcs)
        + uint_words(spec.smbcs);
    if let Some(opts) = pool_options {
        hsz += uint_words(opts.acful as u64)
            + uint_words(opts.acul as u64)
            + uint_words(opts.acnl as u64)
            + uint_words(opts.acfml as u64);
    }
    if let Some(mbsd) = spec.mbsd
        && (global || spec.shared_profile)
    {
        hsz += 5 + uint_words(mbsd);
    }
    hsz
}

fn bld_allocator_options<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    spec: &AllocatorSystemInfo,
    global: bool,
    pool_options: Option<&arinsal_alloc::alloc_util::AllocUtilOptions>,
) -> Term {
    let mut list = Term::NIL;
    let strategy = if global || spec.shared_profile {
        spec.global_strategy
    } else {
        spec.strategy
    };
    list = bld_kv_cons(
        builder,
        crate::atom_cache::put("as"),
        crate::atom_cache::put(strategy),
        list,
    );
    if let Some(mbsd) = spec.mbsd
        && (global || spec.shared_profile)
    {
        let v = builder.int_from_u64(mbsd);
        list = bld_kv_cons(builder, crate::atom_cache::put("mbsd"), v, list);
    }
    let mut cp_buf = [0u8; 4];
    let cp_term = pool_options.and_then(|opts| opts.cpool).map_or_else(
        || Term::atom(arinsal_term::atoms::UNDEFINED),
        |cp| crate::atom_cache::put(cp.encode_utf8(&mut cp_buf)),
    );
    list = bld_kv_cons(builder, crate::atom_cache::put("cp"), cp_term, list);
    for (key, value) in [
        ("acfml", pool_options.map_or(0, |opts| opts.acfml as u64)),
        ("acnl", pool_options.map_or(0, |opts| opts.acnl as u64)),
        ("acul", pool_options.map_or(0, |opts| opts.acul as u64)),
        ("acful", pool_options.map_or(0, |opts| opts.acful as u64)),
    ] {
        let v = builder.int_from_u64(value);
        list = bld_kv_cons(builder, crate::atom_cache::put(key), v, list);
    }
    list = bld_kv_cons(
        builder,
        crate::atom_cache::put("mbcgs"),
        Term::make_small(10),
        list,
    );
    for (key, value) in [
        ("smbcs", spec.smbcs),
        ("lmbcs", spec.lmbcs),
        ("mmsbc", spec.mmsbc),
        ("mmmbc", spec.mmmbc),
        ("mmbcs", spec.mmbcs),
        ("rmbcmt", spec.rmbcmt),
        ("rsbcmt", spec.rsbcmt),
        ("rsbcst", spec.rsbcst),
        ("asbcst", spec.asbcst),
        ("sbct", spec.sbct),
    ] {
        let v = builder.int_from_u64(value);
        list = bld_kv_cons(builder, crate::atom_cache::put(key), v, list);
    }
    list = bld_kv_cons(
        builder,
        crate::atom_cache::put("ramv"),
        Term::atom(arinsal_term::atoms::FALSE),
        list,
    );
    let atags = if spec.atags > 1 {
        builder.int_from_u64(spec.atags)
    } else {
        bool_atom(spec.atags == 1)
    };
    list = bld_kv_cons(builder, crate::atom_cache::put("atags"), atags, list);
    list = bld_kv_cons(
        builder,
        crate::atom_cache::put("t"),
        bool_atom(spec.thread_specific),
        list,
    );
    bld_kv_cons(
        builder,
        crate::atom_cache::put("e"),
        bool_atom(spec.enabled),
        list,
    )
}

/// First two elements of `erts_allocator_options`: `{glibc, [major, minor]}` when the C
/// headers define `__GLIBC__`, otherwise `{undefined, []}`.
// Port of erts/emulator/beam/erl_alloc.c:3029-3054, OTP-29.1.1.
fn allocator_glibc_version() -> Option<(i64, i64)> {
    let major = option_env!("ARINSAL_GLIBC_MAJOR")?.parse::<i64>().ok()?;
    let minor = option_env!("ARINSAL_GLIBC_MINOR")?.parse::<i64>().ok()?;
    Some((major, minor))
}

#[derive(Clone, Copy)]
struct AllocatorSystemInfo {
    enabled: bool,
    thread_specific: bool,
    scheduler_divisor: u64,
    shared_profile: bool,
    base_mmbcs: u64,
    base_lmbcs: u64,
    base_smbcs: u64,
    mmbcs_explicit: bool,
    lmbcs_explicit: bool,
    smbcs_explicit: bool,
    atags: u64,
    ramv: bool,
    strategy: &'static str,
    global_strategy: &'static str,
    sbct: u64,
    asbcst: u64,
    rsbcst: u64,
    rsbcmt: u64,
    rmbcmt: u64,
    mmbcs: u64,
    mmmbc: u64,
    mmsbc: u64,
    lmbcs: u64,
    smbcs: u64,
    mbcgs: u64,
    mbsd: Option<u64>,
}

// Port of erts/emulator/beam/erl_alloc.c:221-425 (default allocator initializers), OTP-29.1.1.
fn default_allocator(name: &str, schedulers: usize) -> Option<AllocatorSystemInfo> {
    let mbc = (128 * 1024 / schedulers.clamp(1, 4)) as u64;
    let lbc = 10 * 1024 * 1024 / schedulers.clamp(1, 2) as u64;
    let sbc = (1024 * 1024 / schedulers.clamp(1, 4)) as u64;
    let mut value = AllocatorSystemInfo {
        enabled: true,
        thread_specific: true,
        scheduler_divisor: schedulers.clamp(1, 4) as u64,
        shared_profile: false,
        base_mmbcs: 0,
        base_lmbcs: 0,
        base_smbcs: 0,
        mmbcs_explicit: false,
        lmbcs_explicit: false,
        smbcs_explicit: false,
        atags: 0,
        ramv: false,
        strategy: "aoffcbf",
        global_strategy: "aoffcbf",
        sbct: 512 * 1024,
        asbcst: 4_145_152,
        rsbcst: 20,
        rsbcmt: 80,
        rmbcmt: 50,
        mmbcs: mbc,
        mmmbc: u64::MAX,
        mmsbc: 256,
        lmbcs: lbc,
        smbcs: sbc,
        mbcgs: 10,
        mbsd: None,
    };
    match name {
        "temp_alloc" => {
            value.strategy = "af";
            value.global_strategy = "gf";
            value.rsbcst = 90;
            value.rmbcmt = 100;
            value.mmbcs = 128 * 1024;
            value.lmbcs = 10 * 1024 * 1024;
            value.smbcs = 1024 * 1024;
            value.mbsd = Some(3);
        }
        "sl_alloc" => {
            value.rsbcst = 80;
            value.rmbcmt = 50;
        }
        "std_alloc" | "ets_alloc" | "fix_alloc" => {}
        "ll_alloc" => {
            value.sbct = u64::MAX;
            value.asbcst = 0;
            value.rsbcst = 0;
            value.rsbcmt = 0;
            value.rmbcmt = 0;
            value.mmbcs = 2 * 1024 * 1024 / schedulers.clamp(1, 4) as u64;
            value.mmsbc = 0;
        }
        "eheap_alloc" => {
            value.rsbcst = 50;
            value.mmbcs = 512 * 1024 / schedulers.clamp(1, 4) as u64;
        }
        "literal_alloc" => {
            value.thread_specific = false;
            value.strategy = "aobf";
            value.global_strategy = "aobf";
            value.sbct = u64::MAX;
            value.asbcst = 0;
            value.rsbcst = 0;
            value.rsbcmt = 0;
            value.rmbcmt = 0;
            value.mmbcs = 1024 * 1024;
            value.mmsbc = 0;
            value.lmbcs = 10 * 1024 * 1024;
            value.smbcs = 1024 * 1024;
        }
        "binary_alloc" | "driver_alloc" => {
            value.atags = 1;
            value.rsbcst = 20;
            value.rmbcmt = 50;
        }
        "test_alloc" => {
            value.enabled = false;
            value.atags = 1;
            value.strategy = "aoffcbf";
            value.global_strategy = "aoffcbf";
            value.sbct = 16 * 1024;
            value.mmbcs = 0;
            value.lmbcs = value.sbct / schedulers.clamp(1, 2) as u64;
            value.smbcs = value.sbct / schedulers.clamp(1, 4) as u64;
            value.rsbcst = 20;
            value.rsbcmt = 80;
            value.rmbcmt = 50;
        }
        _ => return None,
    }
    value.base_mmbcs = value.mmbcs;
    value.base_lmbcs = value.lmbcs;
    value.base_smbcs = value.smbcs;
    Some(value)
}

// Port of erts/emulator/beam/erl_alloc.c:1283-1554 (handle_au_arg), OTP-29.1.1.
fn apply_allocator_overrides(
    spec: &mut AllocatorSystemInfo,
    name: &str,
    flags: &[arinsal_args::IgnoredFlag],
    schedulers: usize,
) {
    for flag in flags {
        let Some(value) = flag.value.as_deref() else {
            continue;
        };
        let Some(rest) = flag.name.strip_prefix("+M") else {
            continue;
        };
        if rest == "ea" {
            match value {
                "min" | "max" => {
                    if matches!(
                        name,
                        "binary_alloc"
                            | "std_alloc"
                            | "ets_alloc"
                            | "eheap_alloc"
                            | "ll_alloc"
                            | "driver_alloc"
                            | "fix_alloc"
                            | "sl_alloc"
                    ) {
                        spec.enabled = value == "max";
                    }
                }
                "r9c" | "r10b" | "r11b" => apply_allocator_preset(spec, name, value, schedulers),
                _ => {}
            }
            continue;
        }
        let applies = if rest.starts_with('u') {
            matches!(
                name,
                "binary_alloc"
                    | "std_alloc"
                    | "ets_alloc"
                    | "eheap_alloc"
                    | "ll_alloc"
                    | "driver_alloc"
                    | "fix_alloc"
                    | "sl_alloc"
            )
        } else {
            rest.chars().next().is_some_and(|prefix| match prefix {
                'T' => name == "temp_alloc",
                'S' => name == "sl_alloc",
                'D' => name == "std_alloc",
                'L' => name == "ll_alloc",
                'H' => name == "eheap_alloc",
                'E' => name == "ets_alloc",
                'F' => name == "fix_alloc",
                'I' => name == "literal_alloc",
                'B' => name == "binary_alloc",
                'R' => name == "driver_alloc",
                'Z' => name == "test_alloc",
                _ => false,
            })
        };
        if !applies {
            continue;
        }
        let switch = &rest[1..];
        match switch {
            "e" => spec.enabled = value == "true",
            "t" => {
                let was_thread_specific = spec.thread_specific;
                spec.thread_specific = value == "true";
                if value == "false" && was_thread_specific {
                    if matches!(
                        name,
                        "sl_alloc"
                            | "std_alloc"
                            | "ll_alloc"
                            | "eheap_alloc"
                            | "ets_alloc"
                            | "fix_alloc"
                            | "binary_alloc"
                            | "driver_alloc"
                    ) {
                        if !spec.mmbcs_explicit {
                            spec.mmbcs = spec.mmbcs.saturating_mul(spec.scheduler_divisor);
                        }
                        if !spec.lmbcs_explicit {
                            spec.lmbcs = 10 * 1024 * 1024;
                        }
                        if !spec.smbcs_explicit {
                            spec.smbcs = 1024 * 1024;
                        }
                        spec.global_strategy = "gf";
                        spec.mbsd = Some(3);
                        spec.shared_profile = true;
                    }
                } else if value == "true" && !was_thread_specific && spec.shared_profile {
                    if !spec.mmbcs_explicit {
                        spec.mmbcs = spec.base_mmbcs;
                    }
                    if !spec.lmbcs_explicit {
                        spec.lmbcs = spec.base_lmbcs;
                    }
                    if !spec.smbcs_explicit {
                        spec.smbcs = spec.base_smbcs;
                    }
                }
            }
            "ramv" => spec.ramv = value == "true",
            "atags" => {
                spec.atags = match value {
                    "true" => 1,
                    "code" => 2,
                    _ => 0,
                }
            }
            "sbct" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.sbct = number.saturating_mul(1024)
                }
            }
            "asbcst" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.asbcst = number.saturating_mul(1024)
                }
            }
            "rsbcst" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.rsbcst = number.min(100)
                }
            }
            "rsbcmt" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.rsbcmt = number.min(100)
                }
            }
            "rmbcmt" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.rmbcmt = number.min(100)
                }
            }
            "mmbcs" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.mmbcs = number.saturating_mul(1024);
                    spec.mmbcs_explicit = true;
                }
            }
            "mmmbc" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.mmmbc = number
                }
            }
            "mmsbc" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.mmsbc = number
                }
            }
            "lmbcs" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.lmbcs = number.saturating_mul(1024);
                    spec.lmbcs_explicit = true;
                }
            }
            "smbcs" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.smbcs = number.saturating_mul(1024);
                    spec.smbcs_explicit = true;
                }
            }
            "mbcgs" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.mbcgs = number
                }
            }
            "mbsd" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.mbsd = Some(number.max(1))
                }
            }
            "as" => {
                let strategy = match value {
                    "bf" => "bf",
                    "aobf" => "aobf",
                    "gf" => "gf",
                    "af" => "af",
                    "aoff" => "aoff",
                    "aoffcbf" => "aoffcbf",
                    "aoffcaobf" => "aoffcaobf",
                    "ageffcaoff" => "ageffcaoff",
                    "ageffcbf" => "ageffcbf",
                    "ageffcaobf" => "ageffcaobf",
                    "chaosff" if name == "test_alloc" => "chaosff",
                    _ => spec.strategy,
                };
                spec.strategy = strategy;
                spec.global_strategy = strategy;
            }
            _ => {}
        }
    }
}

// Port of erts/emulator/beam/erl_alloc.c:1749-1772 (handle_args +Mea), OTP-29.1.1.
fn apply_allocator_preset(
    spec: &mut AllocatorSystemInfo,
    name: &str,
    preset: &str,
    schedulers: usize,
) {
    if !matches!(
        name,
        "binary_alloc"
            | "std_alloc"
            | "ets_alloc"
            | "eheap_alloc"
            | "ll_alloc"
            | "driver_alloc"
            | "fix_alloc"
            | "sl_alloc"
            | "temp_alloc"
    ) {
        return;
    }
    let default_name = if name == "fix_alloc" {
        "driver_alloc"
    } else {
        name
    };
    if let Some(defaults) = default_allocator(default_name, schedulers) {
        *spec = defaults;
    }
    if name != "temp_alloc" {
        spec.thread_specific = false;
        spec.ramv = false;
        spec.mmbcs = spec.mmbcs.saturating_mul(spec.scheduler_divisor);
        spec.lmbcs = 5 * 1024 * 1024;
        spec.shared_profile = true;
    }
    if name == "driver_alloc"
        || preset == "r9c"
            && matches!(
                name,
                "sl_alloc" | "std_alloc" | "binary_alloc" | "ets_alloc"
            )
    {
        spec.enabled = false;
    }
}

fn parse_flag_integer(value: &str) -> Option<u64> {
    let value = value.trim_start();
    let value = value.strip_prefix('+').unwrap_or(value);
    let digits = value
        .bytes()
        .take_while(u8::is_ascii_digit)
        .collect::<Vec<_>>();
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0_u64, |number, digit| {
        number.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
    })
}

fn dist_ctrl_info(p: &mut crate::CP<'_>) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c:2984-3012 (system_info_1 dist_ctrl), OTP-29.1.1:
    // enumerate the distribution table under its membership lock, HAlloc i*(3+2) once, and
    // build `{dep->sysname, dep->cid}` pairs directly.
    let entries = crate::node_tables::dist_entries()
        .into_iter()
        .filter_map(|(_, dep)| {
            let entry = dep.lock();
            // `{dep->sysname, dep->cid}`: the controlling port or process.
            let cid = entry
                .dist
                .as_ref()
                .filter(|_| entry.connected)
                .and_then(|state| state.port_id.or_else(|| state.owner.to_term()))?;
            Some((crate::atom_cache::put(&entry.name), cid))
        })
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return Term::NIL;
    }
    let mut hp = HeapReservation::new(p.heap_mut(), entries.len() * 5);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for (node, cid) in entries.into_iter().rev() {
        res = bld_kv_cons(&mut builder, node, cid, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_bif_info.c:3549-3553 (system_info_1, max_integer), OTP-29.1.1.
fn max_integer(p: &mut crate::CP<'_>) -> Term {
    // Port of erts/emulator/beam/erl_term.h (POS_BIG_SUBTAG = 0x08), OTP-29.1.1.
    const POS_BIG: u64 = 0x08;
    let arity = arinsal_term::erl_term::BIG_ARITY_MAX;
    let mut hp = HeapReservation::new(p.heap_mut(), 1 + arity);
    let mut block = TermBuilder::new(&mut hp).reserve_boxed_words(1 + arity, 0);
    block.write_header(((arity as u64) << 6) | POS_BIG);
    for _ in 0..arity {
        block.write_header(u64::MAX);
    }
    let res = block.finish();
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_bif_info.c:5484 (erts_get_ethread_info), OTP-29.1.1.
fn ethread_info(p: &mut crate::CP<'_>) -> Term {
    enum Entry<'a> {
        Pair(&'a str, &'a str),
        Atomic {
            label: &'a str,
            impl_name: &'a str,
            prefix: &'a str,
            ops_c_order: &'a [&'a str],
        },
    }

    impl Entry<'_> {
        fn words(&self) -> usize {
            match *self {
                Self::Pair(label, value) => 2 + 3 + 2 * (label.len() + value.len()),
                Self::Atomic {
                    label,
                    impl_name,
                    prefix,
                    ops_c_order,
                } => {
                    let ops_words: usize = ops_c_order
                        .iter()
                        .map(|op| 2 + 2 * (prefix.len() + op.len() + 2))
                        .sum();
                    2 + 4 + 2 * (label.len() + impl_name.len()) + ops_words
                }
            }
        }

        fn build<H: HeapAlloc + ?Sized>(&self, builder: &mut TermBuilder<'_, H>) -> Term {
            match *self {
                Self::Pair(label, value) => {
                    let a = bld_bytes_list(builder, label.as_bytes(), Term::NIL);
                    let b = bld_bytes_list(builder, value.as_bytes(), Term::NIL);
                    builder.tuple2(a, b)
                }
                Self::Atomic {
                    label,
                    impl_name,
                    prefix,
                    ops_c_order,
                } => {
                    let a = bld_bytes_list(builder, label.as_bytes(), Term::NIL);
                    let b = bld_bytes_list(builder, impl_name.as_bytes(), Term::NIL);
                    // `erts_bld_cons` of `ethr_native_*_ops()`: the C array is consed in order
                    // so the last HAVE name becomes the head of the Erlang list.
                    let mut ops = Term::NIL;
                    for &op in ops_c_order {
                        let tail = bld_bytes_list(builder, b"()", Term::NIL);
                        let tail = bld_bytes_list(builder, op.as_bytes(), tail);
                        let name = bld_bytes_list(builder, prefix.as_bytes(), tail);
                        ops = builder.cons(name, ops);
                    }
                    builder.tuple3(a, b, ops)
                }
            }
        }
    }

    // Native-atomic impl selected the way `ethread.h` includes a backend (OTP-29.1.1):
    // unless `ETHR_PREFER_GCC_NATIVE_IMPLS`, x86_64 takes `x86_64/ethread.h` → `i386/ethread.h`;
    // other arches take `gcc/ethread.h`.
    #[cfg(target_arch = "x86_64")]
    let entries: Vec<Entry<'_>> = {
        // i386/atomic.h HAVE_* names, in `ethr_atomics.c` `native_atomic32_ops` order.
        const I386_ATOMIC_OPS: &[&str] = &[
            "cmpxchg_mb",
            "xchg_mb",
            "set",
            "set_relb",
            "set_mb",
            "add_return_mb",
            "read",
            "add_mb",
            "inc_mb",
            "dec_mb",
        ];
        // i386/ethr_dw_atomic.h: only `ETHR_HAVE_ETHR_NATIVE_DW_ATOMIC_CMPXCHG_MB`.
        // su_dw read/set exist only when `ETHR_SIZEOF_PTR == 4`.
        const I386_DW_OPS: &[&str] = &["cmpxchg_mb"];
        let have_dw = crate::sys_time::ethr_x86_have_dw_cmpxchg();
        let sse2 = if crate::sys_time::ethr_x86_have_sse2() {
            "yes"
        } else {
            "no"
        };
        // `erts_get_ethread_info` conses from the tail: membar tuples first, then
        // rw-spinlocks, spinlocks, DW, 64-bit, 32-bit. Display order is the reverse.
        vec![
            Entry::Atomic {
                label: "32-bit native atomics",
                impl_name: "ethread",
                prefix: "ethr_native_atomic32_",
                ops_c_order: I386_ATOMIC_OPS,
            },
            Entry::Atomic {
                label: "64-bit native atomics",
                impl_name: "ethread",
                prefix: "ethr_native_atomic64_",
                ops_c_order: I386_ATOMIC_OPS,
            },
            Entry::Atomic {
                label: "Double word native atomics",
                impl_name: if have_dw { "ethread" } else { "no" },
                prefix: "ethr_native_dw_atomic_",
                ops_c_order: if have_dw { I386_DW_OPS } else { &[] },
            },
            Entry::Pair("Native spinlocks", "ethread"),
            Entry::Pair("Native rw-spinlocks", "ethread"),
            // ETHR_X86_MEMBAR_H__: `ETHR_X86_OUT_OF_ORDER` is undefined by default.
            Entry::Pair("x86_64 OOO", "no"),
            Entry::Pair("sse2", sse2),
        ]
    };
    #[cfg(not(target_arch = "x86_64"))]
    let (su_dw_ops, entries_holder);
    #[cfg(not(target_arch = "x86_64"))]
    let entries: Vec<Entry<'_>> = {
        // gcc/ethr_atomic.h HAVE_* names, in `ethr_atomics.c` array order, cons-reversed.
        const GCC_ATOMIC_OPS: &[&str] = &[
            "cmpxchg",
            "cmpxchg_acqb",
            "set",
            "set_relb",
            "add_return",
            "add_return_acqb",
            "add_return_relb",
            "read",
            "read_acqb",
            "and_retold",
            "and_retold_acqb",
            "and_retold_relb",
            "or_retold",
            "or_retold_acqb",
            "or_retold_relb",
        ];
        // `ethread_header_config.h` (configure) probe results, as masks of the operand sizes
        // (4|8|16) the builtin compiles and links for. Apple clang inlines the 16-byte `__atomic`
        // ops; gcc on aarch64 turns them into libatomic calls, so its probe fails and only the
        // `__sync` compare-and-swap covers the double word.
        const APPLE: bool = cfg!(target_vendor = "apple");
        const HAVE_ATOMIC_BUILTINS: u8 = if APPLE { 28 } else { 12 };
        const HAVE_SYNC_VAL_CAS: u8 = 28;
        // gcc/ethread.h: ETHR_GCC_MB_MOD_VERSIONS__ = MASK & ~ETHR_HAVE___atomic_compare_exchange_n.
        const MB_MOD_VERSIONS: u8 = 28 & !HAVE_ATOMIC_BUILTINS;
        const DW: u8 = 16; // 2 * ETHR_SIZEOF_PTR
        let have_atomic_dw = HAVE_ATOMIC_BUILTINS & DW != 0;
        let have_sync_dw = HAVE_SYNC_VAL_CAS & DW != 0;
        // gcc/ethr_dw_atomic.h: ETHR_NATIVE_DW_ATOMIC_IMPL.
        let dw_impl = match (have_sync_dw, have_atomic_dw) {
            (true, true) => "gcc_atomic_and_sync_builtins",
            (false, true) => "gcc_atomic_builtins",
            _ => "gcc_sync_builtins",
        };
        // `native_su_dw_atomic_ops` order of `ethr_atomics.c`.
        let mut ops: Vec<&str> = Vec::new();
        if have_atomic_dw {
            ops.extend(["cmpxchg", "cmpxchg_acqb"]);
        }
        if have_sync_dw && MB_MOD_VERSIONS & DW != 0 {
            ops.push("cmpxchg_mb");
        }
        if have_atomic_dw {
            ops.extend(["set", "set_relb", "read", "read_acqb"]);
        }
        su_dw_ops = ops;
        // ethr_optimized_fallbacks.h: ETHR_HAVE_PTHREAD_SPIN_LOCK (absent on Apple) selects
        // "pthread" before the native-atomics spinlock.
        let spinlock_impl = if APPLE { "native-atomics" } else { "pthread" };
        entries_holder = (dw_impl, spinlock_impl);
        vec![
            Entry::Atomic {
                label: "32-bit native atomics",
                impl_name: "gcc_atomic_and_sync_builtins",
                prefix: "ethr_native_atomic32_",
                ops_c_order: GCC_ATOMIC_OPS,
            },
            Entry::Atomic {
                label: "64-bit native atomics",
                impl_name: "gcc_atomic_and_sync_builtins",
                prefix: "ethr_native_atomic64_",
                ops_c_order: GCC_ATOMIC_OPS,
            },
            Entry::Atomic {
                label: "Double word native atomics",
                impl_name: entries_holder.0,
                prefix: "ethr_native_su_dw_atomic_",
                ops_c_order: &su_dw_ops,
            },
            Entry::Pair("Native spinlocks", entries_holder.1),
            Entry::Pair("Native rw-spinlocks", "native-atomics"),
        ]
    };

    let hsz: usize = entries.iter().map(Entry::words).sum();
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for entry in entries.iter().rev() {
        let tup = entry.build(&mut builder);
        res = builder.cons(tup, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

pub(crate) fn memory_areas(p: &mut crate::CP<'_>) -> Term {
    // Port of erts/emulator/beam/erl_alloc.c:2580 (erts_allocated_areas), OTP-29.1.1:
    // gather all sizes before interning the area-name atoms for the return list.
    let code = crate::load::code_table_bytes();
    let (reserved_atom_space, atom_space) = global_atoms().text_space_sizes();
    let atom_table = global_atoms().table_sz();
    alloc_atoms::note_allocated_areas();
    // `external_alloc` is the data no alloc_util allocator holds, which `erlang:memory/0` adds
    // to `total` (the JIT keeps its code outside the allocators).
    let areas: [(&str, &[u64]); 19] = [
        ("sys_misc", &[0]),
        ("static", &[0]),
        ("atom_space", &[reserved_atom_space, atom_space]),
        ("atom_table", &[atom_table]),
        ("module_table", &[code.module_table]),
        ("export_table", &[code.export_table]),
        ("export_list", &[code.export_list]),
        ("register_table", &[0]),
        ("fun_table", &[code.fun_table]),
        ("fun_list", &[code.fun_list]),
        ("module_refs", &[code.module_refs]),
        ("loaded_code", &[code.loaded_code]),
        ("dist_table", &[0]),
        ("node_table", &[0]),
        ("bif_timer", &[0]),
        (
            "process_table",
            &[crate::erl_process::erts_scheduler_if_started()
                .map_or(0, |scheduler| scheduler.process_table_bytes())],
        ),
        ("port_table", &[crate::port::erts_port().memory_bytes()]),
        (
            "ets_misc",
            &[crate::db::erts_get_ets_misc_mem_size() as u64],
        ),
        ("external_alloc", &[code.loaded_code]),
    ];
    let mut entries = Vec::with_capacity(areas.len());
    for (name, values) in areas {
        let mut fields = vec![atom_term(name)];
        for value in values {
            fields.push(non_neg(p, *value));
        }
        entries.push(tuple(p, &fields));
    }
    cons_list(p, &entries)
}

fn atom_term(name: &str) -> Term {
    crate::atom_cache::put(name)
}

/// `erlang:memory/0` for the process: the formulas of erts_memory.
// Port of erts/emulator/beam/erl_alloc.c:2190 (erts_memory) and erlang.erl (`memory/0`),
// OTP-29.1.1: totals are sums of allocator block sizes, not of carriers.
pub(crate) fn memory_values() -> [(&'static str, u64); 9] {
    let code_tables = crate::load::code_table_bytes();
    let blocks =
        |allocator: &str| arinsal_alloc::typed::allocator_blocks_bytes(allocator).unwrap_or(0);
    // The temporary allocator is skipped (erts_memory: "Often not thread safe").
    let mut total = arinsal_alloc::typed::allocator_names()
        .iter()
        .filter(|name| **name != "temp_alloc")
        .fold(0_u64, |sum, name| sum.saturating_add(blocks(name)));
    // `external_alloc`: JIT code is not held by an alloc_util allocator.
    total = total.saturating_add(code_tables.loaded_code);
    let (fix_allocated, fix_used) = fix_process_bytes();
    let process_table = crate::erl_process::erts_scheduler_if_started()
        .map_or(0, |scheduler| scheduler.process_table_bytes());
    let base = blocks("eheap_alloc").saturating_add(process_table);
    let processes = base.saturating_add(fix_allocated);
    let processes_used = base.saturating_add(fix_used);
    let (reserved_atom_space, atom_space) = global_atoms().text_space_sizes();
    let atom_table = global_atoms().table_sz();
    let atom = atom_table.saturating_add(reserved_atom_space);
    let atom_used = atom_table.saturating_add(atom_space);
    let code = code_tables
        .module_table
        .saturating_add(code_tables.export_table)
        .saturating_add(code_tables.export_list)
        .saturating_add(code_tables.fun_table)
        .saturating_add(code_tables.fun_list)
        .saturating_add(code_tables.module_refs)
        .saturating_add(code_tables.loaded_code);
    [
        ("total", total),
        ("processes", processes),
        ("processes_used", processes_used),
        ("system", total.saturating_sub(processes)),
        ("atom", atom),
        ("atom_used", atom_used),
        ("binary", blocks("binary_alloc")),
        ("code", code),
        ("ets", blocks("ets_alloc")),
    ]
}

/// Bytes of fixed-size process, monitor, and message-reference allocations, as in `erts_memory`.
// Port of erts/emulator/beam/erl_alloc.c:2452-2469 (`add_fix_values` for PROC, MONITOR, and MSG_REF),
// OTP-29.1.1.
pub(crate) fn fix_process_bytes() -> (u64, u64) {
    let instances = arinsal_alloc::typed::instance_count("fix_alloc").unwrap_or(0);
    [
        arinsal_alloc::typed::ErtsAlcType::PROC,
        arinsal_alloc::typed::ErtsAlcType::MONITOR,
        arinsal_alloc::typed::ErtsAlcType::MSG_REF,
    ]
    .into_iter()
    .flat_map(|allocation_type| {
        (0..instances)
            .filter_map(move |instance| arinsal_alloc::typed::fix_bytes(allocation_type, instance))
    })
    .fold((0u64, 0u64), |(allocated, used), (a, u)| {
        (
            allocated.wrapping_add(a as u64),
            used.wrapping_add(u as u64),
        )
    })
}

pub(crate) fn statistics(
    p: &mut crate::CP<'_>,
    esdp: Option<&crate::ErtsSchedulerData>,
    key: Term,
) -> Term {
    let Some(name) = atom_name(key) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    match name {
        "runtime" => {
            let (total, delta) = super::erl_time_sup::erts_runtime_elapsed_both();
            clock_statistics_pair(p, total, delta)
        }
        "wall_clock" => {
            let (total, delta) =
                super::erl_time_sup::erts_wall_clock_elapsed_both(esdp.map(|esdp| &**esdp));
            clock_statistics_pair(p, total, delta)
        }
        "reductions" => {
            // Port of erts/emulator/beam/erl_bif_info.c (statistics_1), OTP-29.1.1.
            let (total, delta) = crate::erts_get_total_reductions_with_diff();
            pair(p, total, delta)
        }
        "exact_reductions" => {
            let (total, delta) = crate::erts_get_exact_reductions_with_diff(
                esdp.expect("statistics runs on a scheduler"),
            );
            pair(p, total, delta)
        }
        "context_switches" => {
            let total = crate::erts_get_total_context_switches();
            // Port of erts/emulator/beam/erl_bif_info.c:4230, OTP-29.1.1.
            pair(p, total, 0)
        }
        "io" => io_counters(p),
        "run_queue" => non_neg(p, crate::erts_run_queues_len(false, false).iter().sum()),
        "total_run_queue_lengths" | "total_run_queue_lengths_all" => {
            let all = name == "total_run_queue_lengths_all";
            non_neg(p, crate::erts_run_queues_len(false, all).iter().sum())
        }
        "run_queue_lengths" | "run_queue_lengths_all" => {
            let all = name == "run_queue_lengths_all";
            int_list(p, &crate::erts_run_queues_len(false, all))
        }
        "active_tasks" | "active_tasks_all" => {
            let all = name == "active_tasks_all";
            int_list(p, &crate::erts_run_queues_len(true, all))
        }
        "total_active_tasks" | "total_active_tasks_all" => {
            let all = name == "total_active_tasks_all";
            non_neg(p, crate::erts_run_queues_len(true, all).iter().sum())
        }
        "run_queues" => int_tuple(p, &crate::erts_run_queues_len(false, true)),
        "scheduler_wall_time" => scheduler_wall(p, esdp, false),
        "scheduler_wall_time_all" => scheduler_wall(p, esdp, true),
        "microstate_accounting" => microstate(p, esdp),
        _ => erts_bif_prep_error(p, EXC_BADARG),
    }
}

fn system_flag(p: &mut crate::CP<'_>, esdp: &crate::ErtsSchedulerData, args: &[Term]) -> Term {
    // Port of erts/emulator/beam/bif.c:4972 (system_flag_2), OTP-29.1.1.
    let Some(name) = atom_name(args[0]) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    match name {
        "multi_scheduling" => multi_scheduling(p, esdp, args[1]),
        "schedulers_online" | "dirty_cpu_schedulers_online" => schedulers_online(
            p,
            esdp,
            args[0],
            args[1],
            name == "dirty_cpu_schedulers_online",
        ),
        "fullsweep_after" => fullsweep_after(p, args[1]),
        "min_heap_size" => heap_minimum(p, esdp, args[1], &H_MIN_SIZE),
        "min_bin_vheap_size" => heap_minimum(p, esdp, args[1], &BIN_VH_MIN_SIZE),
        "max_heap_size" => max_heap_flag(p, esdp, args[1]),
        "debug_flags" => Term::atom(arinsal_term::atoms::TRUE),
        "backtrace_depth" => backtrace_depth(p, args[1]),
        "trace_control_word" => crate::natives::erl_db_util::db_set_trace_control_word(args[1])
            .unwrap_or_else(|| erts_bif_prep_error(p, EXC_BADARG)),
        "sequential_tracer" => crate::seq_trace::set_system_tracer(p, args[1]),
        "reset_seq_trace" => {
            crate::seq_trace::clear_all(esdp);
            Term::atom(arinsal_term::atoms::TRUE)
        }
        "scheduler_wall_time" => {
            // Port of erts/emulator/beam/bif.c:5174-5176 (system_flag_2), OTP-29.1.1.
            // The export owns the per-process reference count and calls the erts_internal
            // scheduler-wall-time BIF only when the node-wide reference count changes.
            if args[1] != Term::atom(arinsal_term::atoms::TRUE)
                && args[1] != Term::atom(arinsal_term::atoms::FALSE)
            {
                return erts_bif_prep_error(p, EXC_BADARG);
            }
            erts_bif_prep_trap_ret(p, system_flag_scheduler_wall_time_export(), &[args[1]])
        }
        "microstate_accounting" => set_microstate(p, esdp, args[1]),
        "outstanding_system_requests_limit" => outstanding_limit(p, args[1]),
        "scheduling_statistics" => scheduling_statistics(p, esdp, args[1]),
        // Port of erts/emulator/beam/bif.c (system_flag_2, am_time_offset) and
        // erl_time_sup.c (erts_finalize_time_offset), OTP-29.1.1.
        "time_offset" if atom_name(args[1]) == Some("finalize") => crate::atom_cache::put(
            crate::natives::erl_time_sup::erts_finalize_time_offset().as_atom_str(),
        ),
        "scheduler_bind_type" => {
            // Port of erts/emulator/beam/bif.c:5284 and
            // erts/emulator/beam/erl_cpu_topology.c:714, OTP-29.1.1.
            warn_deprecated_scheduler_bind(p);
            crate::natives::erl_cpu_topology::bind_schedulers(p, args[1])
        }
        "cpu_topology" => {
            // Port of erts/emulator/beam/bif.c:5276 and
            // erts/emulator/beam/erl_cpu_topology.c:1348, OTP-29.1.1.
            warn_deprecated_cpu_topology(p);
            crate::natives::erl_cpu_topology::set_cpu_topology(p, args[1])
        }
        "internal_cpu_topology" => {
            // Port of erts/emulator/beam/bif.c:5272 and
            // erts/emulator/beam/erl_cpu_topology.c:1348, OTP-29.1.1.
            crate::natives::erl_cpu_topology::set_cpu_topology(p, args[1])
        }
        "erts_alloc" => erts_alloc_flag(p, args[1]),
        // Port of erts/emulator/beam/bif.c (system_flag_2, am_system_logger), OTP-29.1.1:
        // `erts_set_system_logger` answers THE_NON_VALUE for an invalid logger.
        "system_logger" => match crate::erl_trace::erts_set_system_logger(args[1]) {
            Term::NON_VALUE => erts_bif_prep_error(p, EXC_BADARG),
            previous => previous,
        },
        _ => erts_bif_prep_error(p, EXC_BADARG),
    }
}

/// The cpu_topology selectors are answered by the system_info BIF body on OTP's direct path.
// Port of erts/emulator/beam/erl_bif_info.c:2520-2546 (info_1_tuple) and system_info_1, OTP-29.1.1.
pub(crate) fn system_info_topology_item(p: &mut crate::CP<'_>, selector: Term) -> Option<Term> {
    if atom_name(selector) == Some("cpu_topology") {
        return crate::natives::erl_cpu_topology::system_info_topology_item(p, selector);
    }
    let (name, kind) = Tuple2::try_from(selector).ok()?.pair();
    match (atom_name(name)?, atom_name(kind)?) {
        // Port of erts/emulator/beam/erl_bif_info.c:2520-2526 (`sizeof(Eterm)` / `sizeof(UWord)`).
        ("wordsize", "internal") => Some(Term::make_small(std::mem::size_of::<Term>() as i64)),
        ("wordsize", "external") => Some(Term::make_small(std::mem::size_of::<usize>() as i64)),
        ("wordsize", _) => Some(erts_bif_prep_error(p, EXC_BADARG)),
        ("cpu_topology", _) => {
            crate::natives::erl_cpu_topology::system_info_topology_item(p, selector)
        }
        _ => None,
    }
}

/// `erts_fake_scheduler_bindings`: bind-order sort of the used topology, as a tuple of logical ids.
// Port of erts/emulator/beam/erl_cpu_topology.c:840 (erts_fake_scheduler_bindings), OTP-29.1.1.
pub(crate) fn fake_scheduler_bindings(p: &mut crate::CP<'_>, how: &str) -> Term {
    if how == "unbound" {
        return Term::atom(arinsal_term::atoms::FALSE);
    }
    let entries = super::erl_cpu_topology::used_cpudata();
    let Some(sorted) = arinsal_alloc::cpuinfo::cpu_bind_ordered_entries(&entries, how) else {
        return super::bif::erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    if sorted.is_empty() {
        return Term::atom(arinsal_term::atoms::FALSE);
    }
    let hsz = 1 + sorted.len();
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut block = TermBuilder::new(&mut hp).reserve_boxed_words(hsz, 0);
    block.write_header((sorted.len() as u64) << 6);
    for entry in &sorted {
        block.write_term(Term::make_small(i64::from(entry.logical)));
    }
    let res = block.finish();
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

/// `erlang:system_info(reader_groups_map)`.
// Port of erts/emulator/beam/erl_cpu_topology.c:1853-1869 and :1710-1721, OTP-29.1.1.
fn cpu_groups_map_info(p: &mut crate::CP<'_>) -> Term {
    super::erl_cpu_topology::reader_groups_map(p)
}

// Port of erts/emulator/beam/bif.c (system_flag_2: `erts_send_warning_to_logger_str` with
// the caller's group leader), OTP-29.1.1.
fn send_deprecation_warning(p: &mut crate::CP<'_>, text: &str) {
    let Some(pid) = p.process().self_pid() else {
        return;
    };
    let group_leader = p.heap().abi.group_leader;
    crate::utils::send_warning_to_logger_str(pid, group_leader, text);
}

fn warn_deprecated_scheduler_bind(p: &mut crate::CP<'_>) {
    send_deprecation_warning(
        p,
        "A call to erlang:system_flag(scheduler_bind_type, _) was\nmade. The scheduler_bind_type argument is deprecated and\nscheduled for removal in Erlang/OTP 18. For more\ninformation see the erlang:system_flag/2 documentation.\n",
    );
}

fn warn_deprecated_cpu_topology(p: &mut crate::CP<'_>) {
    send_deprecation_warning(
        p,
        "A call to erlang:system_flag(cpu_topology, _) was made.\nThe cpu_topology argument is deprecated and scheduled\nfor removal in Erlang/OTP 18. For more information\nsee the erlang:system_flag/2 documentation.\n",
    );
}

// Port of erts/emulator/beam/erl_alloc.c:3445 (`erts_alloc_set_dyn_param`), OTP-29.1.1.
fn erts_alloc_flag(p: &mut crate::CP<'_>, value: Term) -> Term {
    if tuple_arity(value) != Some(3) {
        return erts_bif_prep_error(p, EXC_BADARG);
    }
    let (Some(allocator), Some(parameter), Some(integer)) = (
        tuple_element(value, 0).and_then(atom_name),
        tuple_element(value, 1).and_then(atom_name),
        tuple_element(value, 2),
    ) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    if !matches!(tag_val_def(integer), TagValDef::Small | TagValDef::Big) {
        return erts_bif_prep_error(p, EXC_BADARG);
    }
    const ALLOCATORS: &[&str] = &[
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
        "sys_alloc",
        "test_alloc",
    ];
    if !ALLOCATORS.contains(&allocator) {
        return erts_bif_prep_error(p, EXC_BADARG);
    }
    // Only enabled alloc_util allocators accept dynamic parameters, and only `sbct`.
    // Port of erts/emulator/beam/erl_alloc.c:3445 (`erts_alloc_set_dyn_param`), OTP-29.1.1.
    let enabled = arinsal_alloc::typed::allocator_info_entry(allocator)
        .is_some_and(|info| info.enabled && info.alloc_util);
    if !enabled || parameter != "sbct" {
        return Term::atom(arinsal_term::atoms::NOTSUP);
    }
    let Some(amount) = arinsal_arith::big::term_to_uint(integer) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let accepted = usize::try_from(amount)
        .ok()
        .and_then(|amount| arinsal_alloc::typed::try_set_dyn_sbct(allocator, amount));
    if accepted != Some(true) {
        return Term::atom(arinsal_term::atoms::NOTSUP);
    }
    Term::atom(arinsal_term::atoms::OK)
}

fn set_scheduler_wall_enabled(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    enable: bool,
) -> Term {
    erts_sched_wall_time_request(p, esdp, Some(enable), false, false)
}

/// The request shared by `reply_sched_wall_time` on every regular scheduler.
// Port of erts/emulator/beam/erl_process.c (ErtsSchedWallTimeReq), OTP-29.1.1.
struct ErtsSchedWallTimeReq {
    refc: AtomicUsize,
    set: bool,
    enable: bool,
    proc: crate::ProcRef,
    ref_ids: [u32; 3],
    req_sched: usize,
    want_dirty_cpu: bool,
    want_dirty_io: bool,
}

#[inline]
fn wall_time_row_words(snapshot: crate::SchedulerWallTimeSnapshot) -> usize {
    4 + uint_words(snapshot.working_ns / 1_000) + uint_words(snapshot.total_ns / 1_000)
}

fn bld_wall_time_row<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    snapshot: crate::SchedulerWallTimeSnapshot,
) -> Term {
    let working = builder.int_from_u64(snapshot.working_ns / 1_000);
    let total = builder.int_from_u64(snapshot.total_ns / 1_000);
    builder.tuple3(
        Term::make_small(i64::from(snapshot.scheduler)),
        working,
        total,
    )
}

/// Builds one scheduler's reply via `erts_alloc_message_heap` and queues it directly.
// Port of erts/emulator/beam/erl_process.c:1209 (reply_sched_wall_time), OTP-29.1.1.
fn reply_sched_wall_time(esdp: &crate::ErtsSchedulerData, request: &ErtsSchedWallTimeReq) {
    if request.set {
        esdp.set_wall_time_enabled(request.enable);
    }

    const REF_WORDS: usize = 3; // ERTS_REF_THING_SIZE
    let current = (esdp.scheduler_id() == Some(request.req_sched))
        .then(|| request.proc.ptr().as_non_null().as_ptr());
    let from = Term::atom(arinsal_term::atoms::SYSTEM);
    let queue = |node, locks| {
        let _ = crate::erts_queue_message(esdp, &request.proc, locks, node);
    };

    if request.set {
        Message::alloc_message_heap(
            &request.proc,
            current,
            from,
            REF_WORDS,
            |hp| Term::local_ref(hp, request.ref_ids),
            queue,
        );
    } else if !esdp.scheduler_wall_time_enabled() {
        let sz = REF_WORDS + 3;
        Message::alloc_message_heap(
            &request.proc,
            current,
            from,
            sz,
            |hp| {
                let reference = Term::local_ref(hp, request.ref_ids);
                TermBuilder::new(hp).tuple2(reference, Term::atom(arinsal_term::atoms::UNDEFINED))
            },
            queue,
        );
    } else {
        let snapshot = esdp.scheduler_wall_time_snapshot();
        if esdp.scheduler_id() == Some(request.req_sched)
            && (request.want_dirty_cpu || request.want_dirty_io)
        {
            let dirty = esdp.dirty_scheduler_wall_time_snapshots(request.want_dirty_io);
            let sz = REF_WORDS
                + 3
                + (2 + wall_time_row_words(snapshot))
                + dirty
                    .iter()
                    .map(|row| 2 + wall_time_row_words(*row))
                    .sum::<usize>();
            Message::alloc_message_heap(
                &request.proc,
                current,
                from,
                sz,
                |hp| {
                    let reference = Term::local_ref(hp, request.ref_ids);
                    let mut builder = TermBuilder::new(hp);
                    let mut list = Term::NIL;
                    for row in dirty.into_iter().rev() {
                        let row_term = bld_wall_time_row(&mut builder, row);
                        list = builder.cons(row_term, list);
                    }
                    let row_term = bld_wall_time_row(&mut builder, snapshot);
                    list = builder.cons(row_term, list);
                    builder.tuple2(reference, list)
                },
                queue,
            );
        } else {
            let sz = REF_WORDS + 3 + wall_time_row_words(snapshot);
            Message::alloc_message_heap(
                &request.proc,
                current,
                from,
                sz,
                |hp| {
                    let reference = Term::local_ref(hp, request.ref_ids);
                    let mut builder = TermBuilder::new(hp);
                    let row_term = bld_wall_time_row(&mut builder, snapshot);
                    builder.tuple2(reference, row_term)
                },
                queue,
            );
        }
    }
}

/// Requests one `reply_sched_wall_time` per normal scheduler and traps to the preloaded gatherer.
// Port of erts/emulator/beam/erl_process.c:1375 (erts_sched_wall_time_request), OTP-29.1.1.
fn erts_sched_wall_time_request(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    set: Option<bool>,
    want_dirty_cpu: bool,
    want_dirty_io: bool,
) -> Term {
    let previous = esdp.scheduler_wall_time_enabled();
    if set.is_none() && !previous {
        return Term::atom(arinsal_term::atoms::UNDEFINED);
    }

    // Port of erts/emulator/beam/erl_process.c:1396 (erts_sched_wall_time_request), OTP-29.1.1.
    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
    let ref_ids = reference
        .local_ref_numbers()
        .expect("erts_make_ref returns an ordinary local reference");
    let scheduler_count = esdp.scheduler_count();
    let request = ErtsSchedWallTimeReq {
        refc: AtomicUsize::new(scheduler_count),
        set: set.is_some(),
        enable: set.unwrap_or(false),
        proc: crate::erts_current_proc_ref(esdp),
        ref_ids,
        req_sched: esdp
            .scheduler_id()
            .expect("scheduler wall-time request runs on a normal scheduler"),
        want_dirty_cpu,
        want_dirty_io,
    };
    wall_time_raw::request_replies(esdp, request);

    if set.is_some() {
        erts_bif_prep_trap_ret(
            p,
            await_sched_wall_time_modifications_export(),
            &[reference, bool_atom(previous)],
        )
    } else {
        erts_bif_prep_trap_ret(p, gather_sched_wall_time_result_export(), &[reference])
    }
}

#[path = "sys/wall_time_raw.rs"]
mod wall_time_raw;

fn multi_scheduling_blockers(p: &mut crate::CP<'_>, normal: bool) -> Term {
    crate::erts_multi_scheduling_blockers(normal, |max_entries, pids| {
        if max_entries == 0 {
            return Term::NIL;
        }
        let mut reservation = HeapReservation::new(p.heap_mut(), 2 * max_entries);
        let mut list = Term::NIL;
        for pid in pids {
            let pid = pid.to_term().expect("a blocker is a local pid");
            list = TermBuilder::new(&mut reservation).cons(pid, list);
        }
        list
    })
}

#[cfg(test)]
fn parse_scheduler_pair(value: &str, cpus: usize) -> Option<(usize, usize)> {
    let (total, online) = value
        .split_once(':')
        .map_or((value, None), |(a, b)| (a, Some(b)));
    arinsal_args::resolve_scheduler_count(
        Some(arinsal_args::SchedulerCount {
            total: total.parse().ok()?,
            online: online.map(str::parse).transpose().ok()?,
        }),
        cpus,
    )
}

fn multi_scheduling(p: &mut crate::CP<'_>, esdp: &crate::ErtsSchedulerData, value: Term) -> Term {
    // Port of erts/emulator/beam/bif.c:4976-5010 (system_flag_2) and
    // erl_process.c:8484-8665 (erts_block_multi_scheduling), OTP-29.1.1.
    let (on, normal) = match atom_name(value) {
        Some("block") => (true, false),
        Some("unblock") => (false, false),
        Some("block_normal") => (true, true),
        Some("unblock_normal") => (false, true),
        _ => return erts_bif_prep_error(p, EXC_BADARG),
    };
    let result = crate::erts_block_multi_scheduling(p, esdp, on, normal, false);
    match result {
        crate::SchedulerSuspendResult::DoneMschedBlocked => crate::atom_cache::put("blocked"),
        crate::SchedulerSuspendResult::DoneNmschedBlocked => {
            crate::atom_cache::put("blocked_normal")
        }
        crate::SchedulerSuspendResult::YieldDoneMschedBlocked => {
            crate::bif_traps::vbump_all_reds(p);
            erts_bif_prep_trap_ret(
                p,
                bif_return_trap_export(),
                &[
                    crate::atom_cache::put("blocked"),
                    crate::atom_cache::put("multi_scheduling"),
                ],
            )
        }
        crate::SchedulerSuspendResult::YieldDoneNmschedBlocked => {
            crate::bif_traps::vbump_all_reds(p);
            erts_bif_prep_trap_ret(
                p,
                bif_return_trap_export(),
                &[
                    crate::atom_cache::put("blocked_normal"),
                    crate::atom_cache::put("multi_scheduling"),
                ],
            )
        }
        crate::SchedulerSuspendResult::Done => crate::atom_cache::put("enabled"),
        crate::SchedulerSuspendResult::YieldRestart => erts_bif_yield_ret(
            p,
            crate::bif_table::BIF_ERLANG_SYSTEM_FLAG_2,
            &[crate::atom_cache::put("multi_scheduling"), value],
        ),
        crate::SchedulerSuspendResult::YieldDone => {
            crate::bif_traps::vbump_all_reds(p);
            erts_bif_prep_trap_ret(
                p,
                bif_return_trap_export(),
                &[
                    crate::atom_cache::put("enabled"),
                    crate::atom_cache::put("multi_scheduling"),
                ],
            )
        }
        crate::SchedulerSuspendResult::Invalid => erts_bif_prep_error(p, EXC_BADARG),
    }
}

/// Release the selected multi-scheduling block if `process` still holds it.
///
/// Port of erts/emulator/beam/erl_process.c:14318-14353 (erts_continue_exit_process,
/// ERTS_CONTINUE_EXIT_BLCKD_MSHED / _NMSHED), OTP-29.1.1.
pub(crate) fn release_multi_scheduling_blocks(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    normal: bool,
) -> bool {
    let flag = if normal {
        pflags::F_HAVE_BLCKD_NMSCHED
    } else {
        pflags::F_HAVE_BLCKD_MSCHED
    };
    if !p.heap().has_flag(flag) {
        return false;
    }
    match crate::erts_block_multi_scheduling(p, esdp, false, normal, true) {
        crate::SchedulerSuspendResult::Done
        | crate::SchedulerSuspendResult::DoneMschedBlocked
        | crate::SchedulerSuspendResult::DoneNmschedBlocked => p.heap_mut().set_flag(flag, false),
        result => unreachable!("exiting multi-scheduling blocker returned {result:?}"),
    }
    true
}

// Port of erts/emulator/beam/bif.c:5015,5178 (system_flag_2), OTP-29.1.1.
fn schedulers_online(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    flag: Term,
    value: Term,
    dirty: bool,
) -> Term {
    use crate::SchedulerSuspendResult;

    let Some(requested) = value.as_small() else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let mut previous = 0;
    match crate::erts_set_schedulers_online(p, esdp, requested, &mut previous, dirty) {
        SchedulerSuspendResult::Done => small(previous as i64),
        SchedulerSuspendResult::YieldRestart => erts_bif_yield_ret(
            p,
            crate::bif_table::BIF_ERLANG_SYSTEM_FLAG_2,
            &[flag, value],
        ),
        SchedulerSuspendResult::YieldDone => {
            crate::natives::raw::erts_vbump_all_reds(p.as_ptr());
            erts_bif_prep_trap_ret(p, bif_return_trap_export(), &[small(previous as i64), flag])
        }
        SchedulerSuspendResult::Invalid => erts_bif_prep_error(p, EXC_BADARG),
        _ => unreachable!("online scheduler changes do not return multi-scheduling state"),
    }
}

fn fullsweep_after(p: &mut crate::CP<'_>, value: Term) -> Term {
    let Some(requested) = value.as_small().filter(|n| *n >= 0) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let stored = u16::try_from(requested).unwrap_or(u16::MAX);
    let previous = ERTS_MAX_GEN_GCS.swap(u32::from(stored), Ordering::Relaxed);
    Term::small(i64::from(previous)).unwrap()
}

fn heap_minimum(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    value: Term,
    slot: &AtomicI32,
) -> Term {
    let previous = slot.load(Ordering::Relaxed);
    let Some(requested) = value.as_small().filter(|n| *n >= 0) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    crate::erts_thr_progress_block_with_main_released(esdp, || {
        let rounded = arinsal_term::erts_next_heap_size(requested as usize, 0) as i32;
        slot.store(rounded, Ordering::Relaxed);
    });
    Term::make_small(i64::from(previous))
}

// Port of erts/emulator/beam/erl_bif_info.c (system_info_1, heap minima), OTP-29.1.1.
fn heap_min_info(p: &mut crate::CP<'_>, name: arinsal_term::Atom, slot: &AtomicI32) -> Term {
    let value = Term::make_small(i64::from(slot.load(Ordering::Relaxed)));
    tuple(p, &[Term::atom(name), value])
}

// Port of erts/emulator/beam/bif.c (system_flag_2, am_backtrace_depth), OTP-29.1.1.
fn backtrace_depth(p: &mut crate::CP<'_>, value: Term) -> Term {
    let Some(requested) = value.as_small().filter(|n| *n >= 0) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    // `MAX_BACKTRACE_SIZE` (error.h).
    let requested = requested.min(64) as i32;
    let previous = crate::erl_init::set_erts_backtrace_depth(requested);
    Term::make_small(i64::from(previous))
}

// Port of erts/emulator/beam/bif.c (system_flag_2, am_outstanding_system_requests_limit), OTP-29.1.1.
fn outstanding_limit(p: &mut crate::CP<'_>, value: Term) -> Term {
    let Some(requested) = value.as_small().filter(|n| *n > 0) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some(previous) =
        crate::natives::code::erts_set_outstanding_system_requests_limit(requested as u64)
    else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    Term::make_small(previous as i64)
}

// Port of erts/emulator/beam/bif.c:5258-5271 (system_flag_2), OTP-29.1.1.
fn scheduling_statistics(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    value: Term,
) -> Term {
    let Some(action) =
        atom_name(value).filter(|value| matches!(*value, "enable" | "disable" | "clear"))
    else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    if matches!(action, "enable" | "disable") {
        esdp.with_thread_progress_blocked(|| crate::sched_stat::modify(action));
    } else {
        crate::sched_stat::modify(action);
    }
    Term::atom(arinsal_term::atoms::TRUE)
}

// Port of erts/emulator/beam/erl_process.c:11977-12008 (erts_sched_stat_term), OTP-29.1.1.
fn scheduling_statistics_term(p: &mut crate::CP<'_>, total: bool) -> Term {
    let names = [
        "process_max",
        "process_high",
        "process_normal",
        "process_low",
        "port",
    ];
    let stats = crate::sched_stat::snapshot(total);
    let mut rows = Vec::with_capacity(names.len());
    for (name, (executed, migrated)) in names.into_iter().zip(stats) {
        let executed = non_neg(p, executed);
        let migrated = non_neg(p, migrated);
        rows.push(tuple(
            p,
            &[crate::atom_cache::put(name), executed, migrated],
        ));
    }
    cons_list(p, &rows)
}

fn max_heap_flag(p: &mut crate::CP<'_>, esdp: &crate::ErtsSchedulerData, value: Term) -> Term {
    let Ok(parsed) =
        crate::natives::proc::parse_max_heap_from(value, crate::erl_gc::max_heap_size())
    else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    if parsed.size < H_MIN_SIZE.load(Ordering::Relaxed) as u64 && parsed.size != 0 {
        return erts_bif_prep_error(p, EXC_BADARG);
    }
    let previous = max_heap_map(p, crate::erl_gc::max_heap_size());
    crate::erts_thr_progress_block_with_main_released(esdp, || {
        H_MAX_SIZE.store(parsed.size, Ordering::Relaxed);
        H_MAX_FLAGS.store(parsed.flags(), Ordering::Relaxed);
    });
    previous
}

// Port of erts/emulator/beam/erl_bif_info.c (system_info_1 max_heap_size) and
// erts/emulator/beam/bif.c (system_flag_2 max_heap_size), OTP-29.1.1.
fn max_heap_map(p: &mut crate::CP<'_>, limit: crate::process::MaxHeap) -> Term {
    let hsz = flatmap_words(4) + uint_words(limit.size);
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);
    let size = builder.int_from_u64(limit.size);
    let map = bld_flatmap(
        &mut builder,
        [
            (
                Term::atom(arinsal_term::atoms::ERROR_LOGGER),
                bool_atom(limit.log),
            ),
            (
                Term::atom(arinsal_term::atoms::INCLUDE_SHARED_BINARIES),
                bool_atom(limit.include_shared_binaries),
            ),
            (Term::atom(arinsal_term::atoms::KILL), bool_atom(limit.kill)),
            (Term::atom(arinsal_term::atoms::SIZE), size),
        ],
    );
    debug_assert_eq!(hp.cursor(), hp.limit());
    map
}

/// `static erts_atomic32_t msacc` in bif.c: the BIF-visible previous enable/disable.
// Port of erts/emulator/beam/bif.c:77, OTP-29.1.1.
static MSACC: AtomicI32 = AtomicI32::new(0);

// Port of erts/emulator/beam/bif.c:5226 (am_microstate_accounting) and
// erl_msacc.c:341 (erts_msacc_request), OTP-29.1.1.
fn set_microstate(
    p: &mut crate::CP<'_>,
    esdp: &crate::process::ErtsSchedulerData,
    value: Term,
) -> Term {
    let action = match atom_name(value) {
        Some("true") => crate::MsAccAction::Enable,
        Some("false") => crate::MsAccAction::Disable,
        Some("reset") => crate::MsAccAction::Reset,
        _ => return erts_bif_prep_error(p, EXC_BADARG),
    };
    let previous = if action == crate::MsAccAction::Reset {
        MSACC.load(Ordering::Relaxed)
    } else {
        // ERTS_MSACC_ENABLE = 1, ERTS_MSACC_DISABLE = 0 (erl_msacc.h).
        MSACC.swap(
            if action == crate::MsAccAction::Enable {
                1
            } else {
                0
            },
            Ordering::Relaxed,
        )
    };
    let previous_atom = bool_atom(previous != 0);
    let Some((reference, threads)) = crate::erts_msacc_request(p, esdp, action) else {
        return previous_atom;
    };
    erts_bif_prep_trap_ret(
        p,
        await_microstate_modifications_export(),
        &[
            reference,
            previous_atom,
            small(i64::try_from(threads).unwrap_or(i64::MAX)),
        ],
    )
}

// Port of erts/emulator/beam/erl_bif_info.c:3261-3347 (system_info_1), OTP-29.1.1.
fn schedulers_state(p: &mut crate::CP<'_>, name: &str) -> Term {
    let states = crate::erts_schedulers_state();
    let ([total, online, active], [dirty_cpu, dirty_online, _], [dirty_io, _, _]) =
        (states[0], states[1], states[2]);
    match name {
        "schedulers_online" => small(online as i64),
        "schedulers_active" => small(active as i64),
        "dirty_cpu_schedulers" => small(dirty_cpu as i64),
        "dirty_cpu_schedulers_online" => small(dirty_online as i64),
        "dirty_io_schedulers" => small(dirty_io as i64),
        "schedulers_state" => tuple(
            p,
            &[
                small(total as i64),
                small(online as i64),
                small(active as i64),
            ],
        ),
        "all_schedulers_state" => {
            let count = 1 + usize::from(dirty_cpu != 0) + usize::from(dirty_io != 0);
            let mut hp = HeapReservation::new(p.heap_mut(), count * 7);
            let mut builder = TermBuilder::new(&mut hp);
            let mut result = Term::NIL;
            for (kind, [total, online, active]) in ["normal", "dirty_cpu", "dirty_io"]
                .into_iter()
                .zip(states)
                .rev()
            {
                if total != 0 {
                    let state = builder.tuple4(
                        crate::atom_cache::put(kind),
                        small(total as i64),
                        small(online as i64),
                        small(active as i64),
                    );
                    result = builder.cons(state, result);
                }
            }
            debug_assert_eq!(hp.cursor(), hp.limit());
            result
        }
        _ => unreachable!("scheduler state selector"),
    }
}

fn scheduler_wall(
    p: &mut crate::CP<'_>,
    esdp: Option<&crate::ErtsSchedulerData>,
    include_dirty_io: bool,
) -> Term {
    let Some(esdp) = esdp else {
        return Term::atom(arinsal_term::atoms::UNDEFINED);
    };
    erts_sched_wall_time_request(p, esdp, None, true, include_dirty_io)
}

// Port of erts/emulator/beam/erl_bif_info.c:4223 (am_microstate_accounting) and
// erl_msacc.c:341 (erts_msacc_request), OTP-29.1.1.
fn microstate(p: &mut crate::CP<'_>, esdp: Option<&crate::process::ErtsSchedulerData>) -> Term {
    if let Some(esdp) = esdp {
        let (reference, threads) = crate::erts_msacc_gather(p, esdp);
        return erts_bif_prep_trap_ret(
            p,
            gather_microstate_result_export(),
            &[reference, small(i64::try_from(threads).unwrap_or(i64::MAX))],
        );
    }
    Term::atom(arinsal_term::atoms::UNDEFINED)
}

fn io_counters(p: &mut crate::CP<'_>) -> Term {
    // Port byte totals stay zero until port read/write paths publish counters.
    let input = tagged(p, "input", 0);
    let output = tagged(p, "output", 0);
    tuple(p, &[input, output])
}

fn small(value: i64) -> Term {
    Term::small(value).unwrap_or(Term::NIL)
}

fn check_io_info(p: &mut crate::CP<'_>) -> Term {
    // Port of erts_check_io_info in erts/emulator/sys/common/erl_check_io.c:2675,
    // OTP-29.1.1. The fallback and scheduler sets are part of OTP's Mac layout.
    #[cfg(target_os = "macos")]
    let entries = [
        (
            "select", "false", 13_536, "true", "false", "false", "true", 0, 2,
        ),
        (
            "kqueue", "kqueue", 56, "false", "false", "true", "false", 0, 1,
        ),
        (
            "kqueue", "kqueue", 65_592, "false", "false", "true", "false", 1, 1,
        ),
    ];
    // Linux layout of OTP 29.1.1 (poll fallback set, epoll set, epoll scheduler set).
    // Fallback `memory_size` is `erts_poll_info`: sizeof(ErtsPollSet) + grown arrays.
    #[cfg(not(target_os = "macos"))]
    let fallback_memory = crate::erl_poll::fallback_poll_memory_size();
    #[cfg(not(target_os = "macos"))]
    let entries = [
        (
            "poll",
            "false",
            fallback_memory,
            "true",
            "false",
            "false",
            "true",
            0,
            1,
        ),
        (
            "epoll", "epoll", 56u64, "false", "false", "true", "false", 0, 1,
        ),
        (
            "epoll", "epoll", 65_592u64, "false", "false", "true", "false", 1, 2,
        ),
    ];
    let mut sets = Vec::with_capacity(entries.len());
    // The scheduler pollset (second entry) exists only with `+IOs true`.
    let scheduler_polling = crate::check_io::erts_sched_poll_enabled();
    for (
        index,
        (primary, kernel_poll, memory, lazy, batch, concurrent, fallback, poll_threads, set_size),
    ) in entries.into_iter().enumerate()
    {
        if index == 1 && !scheduler_polling {
            continue;
        }
        let properties = [
            ("name", crate::atom_cache::put("erts_poll")),
            ("primary", crate::atom_cache::put(primary)),
            ("kernel_poll", crate::atom_cache::put(kernel_poll)),
            ("memory_size", non_neg(p, memory)),
            ("total_poll_set_size", small(set_size)),
            ("lazy_updates", crate::atom_cache::put(lazy)),
            ("pending_updates", small(0)),
            ("batch_updates", crate::atom_cache::put(batch)),
            ("concurrent_updates", crate::atom_cache::put(concurrent)),
            ("fallback", crate::atom_cache::put(fallback)),
            (
                "max_fds",
                non_neg(p, arinsal_alloc::cpuinfo::poll_max_fds() as u64),
            ),
            ("active_fds", small(0)),
            ("poll_threads", small(poll_threads)),
        ];
        let properties = properties
            .iter()
            .map(|(key, value)| tuple(p, &[crate::atom_cache::put(key), *value]))
            .collect::<Vec<_>>();
        sets.push(cons_list(p, &properties));
    }
    cons_list(p, &sets)
}

pub(crate) fn atom_name(term: Term) -> Option<&'static str> {
    global_atoms().text(term.as_atom()?)
}

pub(crate) fn non_neg(p: &mut crate::CP<'_>, value: u64) -> Term {
    if let Ok(value) = i64::try_from(value)
        && let Some(term) = Term::small(value)
    {
        return term;
    }
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).int_from_u64(value)
}

fn pair(p: &mut crate::CP<'_>, a: u64, b: u64) -> Term {
    let a = non_neg(p, a);
    let b = non_neg(p, b);
    tuple(p, &[a, b])
}

// Port of erts/emulator/beam/erl_bif_info.c (statistics_1, runtime and wall_clock), OTP-29.1.1.
fn clock_statistics_pair(p: &mut crate::CP<'_>, total: i64, delta: i64) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut terms = TermBuilder::new(&mut heap);
    let total = terms.int_from_i64(total);
    let delta = terms.int_from_i64(delta);
    tuple(p, &[total, delta])
}

fn tagged(p: &mut crate::CP<'_>, name: &str, value: u64) -> Term {
    let value = non_neg(p, value);
    tuple(p, &[crate::atom_cache::put(name), value])
}

fn tuple(p: &mut crate::CP<'_>, terms: &[Term]) -> Term {
    let mut heap = ProcessHeapHandle(p.heap_mut());
    bld_tuple(&mut TermBuilder::new(&mut heap), terms)
}

fn cons_list(p: &mut crate::CP<'_>, terms: &[Term]) -> Term {
    let mut list = Term::NIL;
    for term in terms.iter().rev() {
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        list = TermBuilder::new(&mut heap).cons(*term, list);
    }
    list
}

fn int_list(p: &mut crate::CP<'_>, values: &[u64]) -> Term {
    let mut terms = Vec::with_capacity(values.len());
    for value in values {
        terms.push(non_neg(p, *value));
    }
    cons_list(p, &terms)
}

fn int_tuple(p: &mut crate::CP<'_>, values: &[u64]) -> Term {
    let mut terms = Vec::with_capacity(values.len());
    for value in values {
        terms.push(non_neg(p, *value));
    }
    tuple(p, &terms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_difftest::{CallResult, RefErl};
    use similar_asserts::assert_eq;
    use std::sync::Mutex;

    /// Tests that change or read the process-global scheduler flags run one
    /// at a time; the flags are shared by every test in this binary.
    static SCHEDULER_FLAGS: Mutex<()> = Mutex::new(());

    fn system_info_test_item(
        _vm: &crate::eval_carrier::Vm,
        p: &mut crate::CP<'_>,
        selector: Term,
    ) -> Option<Term> {
        Some(crate::natives::erl_bif_info::system_info_body(p, selector))
    }

    #[test]
    fn scheduler_startup_system_info_matches_otp_on_scheduler_path() {
        let _flags = SCHEDULER_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        arinsal_args::configure_scheduler_options(arinsal_args::ActiveSchedulerOptions::default());
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping scheduler startup system_info differential test");
            return;
        };
        let beam = reference
            .compile_named(
                "scheduler_startup_info_probe",
                "-module(scheduler_startup_info_probe). -export([run/0]). run() -> {erlang:system_info(scheduler_bind_type), erlang:system_info(port_parallelism)}.",
                &[],
            )
            .unwrap();
        reference
            .load("scheduler_startup_info_probe", &beam)
            .unwrap();
        let expected = reference.call("scheduler_startup_info_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("scheduler_startup_info_probe", "run", &[], 1)
            .unwrap_or_else(|error| panic!("scheduler startup system_info VM error: {error:?}"));
        assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn beam_jump_table_system_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping BEAM jump-table differential test");
            return;
        };
        let beam = reference
            .compile_named(
                "beam_jump_table_probe",
                "-module(beam_jump_table_probe). -export([run/0]). run() -> erlang:system_info(beam_jump_table).",
                &[],
            )
            .unwrap();
        reference.load("beam_jump_table_probe", &beam).unwrap();
        let expected = reference.call("beam_jump_table_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("beam_jump_table_probe", "run", &[], 1)
            .unwrap_or_else(|error| panic!("BEAM jump-table VM error: {error:?}"));
        assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn all_scheduler_state_matches_otp() {
        let _flags = SCHEDULER_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping all scheduler state differential test");
            return;
        };
        let beam = reference
            .compile_named(
                "all_scheduler_state_probe",
                "-module(all_scheduler_state_probe). -export([run/0]). run() -> erlang:system_info(all_schedulers_state).",
                &[],
            )
            .unwrap();
        reference.load("all_scheduler_state_probe", &beam).unwrap();
        let expected = reference.call("all_scheduler_state_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("all_scheduler_state_probe", "run", &[], 10)
            .unwrap_or_else(|error| panic!("all scheduler state VM error: {error:?}"));
        assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn changing_online_scheduler_count_matches_otp() {
        let _flags = SCHEDULER_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping scheduler-count differential test");
            return;
        };
        let source = concat!(
            "-module(scheduler_count_probe). -export([run/0]).\n",
            "run() -> Previous=erlang:system_flag(schedulers_online,1), ",
            "Current=erlang:system_info(schedulers_online), ",
            "erlang:system_flag(schedulers_online,Previous), {Previous,Current}."
        );
        let beam = reference
            .compile_named("scheduler_count_probe", source, &[])
            .unwrap();
        reference.load("scheduler_count_probe", &beam).unwrap();
        let expected = reference.call("scheduler_count_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("scheduler_count_probe", "run", &[], 10)
            .unwrap_or_else(|error| panic!("scheduler-count VM error: {error:?}"));
        assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn garbage_collect_result_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping garbage_collect differential test");
            return;
        };
        let _node = crate::boot::test_node();
        for mode in ["major", "minor"] {
            let expected =
                reference.call("erts_internal", "garbage_collect", &[OwnedTerm::atom(mode)]);
            let mut process = crate::boot::test_empty_process();
            let term = Term::atom(global_atoms().intern(mode).unwrap());
            let mut regs = [crate::native_hooks::raw(term)];
            let raw = crate::natives::bif::erts_internal_garbage_collect_1(
                std::ptr::from_mut::<crate::Process>(&mut process).cast(),
                regs.as_mut_ptr(),
                0,
            );
            let actual = crate::native_hooks::from_raw(raw);
            assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
        }
        let mut process = crate::boot::test_empty_process();
        let term = Term::atom(global_atoms().intern("other").unwrap());
        let mut regs = [crate::native_hooks::raw(term)];
        let raw = crate::natives::bif::erts_internal_garbage_collect_1(
            std::ptr::from_mut::<crate::Process>(&mut process).cast(),
            regs.as_mut_ptr(),
            0,
        );
        assert_eq!(raw, arinsal_term::THE_NON_VALUE);
        assert_eq!(process.heap.abi.exc.freason, arinsal_term::exc::EXC_BADARG);
    }

    #[test]
    fn debug_compiled_system_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping system_info differential test");
            return;
        };
        let vm = crate::boot::test_node();
        let expected = reference.call(
            "erlang",
            "system_info",
            &[OwnedTerm::atom("debug_compiled")],
        );
        let selector = Term::atom(global_atoms().intern("debug_compiled").unwrap());
        let actual =
            system_info_test_item(&vm, &mut crate::boot::test_empty_process().c_p(), selector)
                .unwrap();
        assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }

    #[test]
    fn ets_always_compress_system_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping ETS compression system_info differential test");
            return;
        };
        let vm = crate::boot::test_node();
        let expected = reference.call(
            "erlang",
            "system_info",
            &[OwnedTerm::atom("ets_always_compress")],
        );
        let selector = Term::atom(global_atoms().intern("ets_always_compress").unwrap());
        let actual =
            system_info_test_item(&vm, &mut crate::boot::test_empty_process().c_p(), selector)
                .unwrap();
        assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }

    #[test]
    fn max_integer_system_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping max_integer differential test");
            return;
        };
        let vm = crate::boot::test_node();
        let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom("max_integer")]);
        let selector = Term::atom(global_atoms().intern("max_integer").unwrap());
        let actual =
            system_info_test_item(&vm, &mut crate::boot::test_empty_process().c_p(), selector)
                .unwrap();
        assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }

    #[test]
    fn check_io_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping check_io info differential test");
            return;
        };
        let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom("check_io")]);
        let node = crate::boot::test_node();
        let selector = Term::atom(global_atoms().intern("check_io").unwrap());
        let mut process = crate::boot::test_empty_process();
        let actual = system_info_test_item(&node, &mut process.c_p(), selector).unwrap();
        drop(node);
        let CallResult::Ok(expected) = expected else {
            panic!("OTP check_io system_info failed: {expected:?}");
        };
        let mut expected = expected;
        let mut actual = to_owned(actual).unwrap();
        normalize_check_io_counters(&mut expected);
        normalize_check_io_counters(&mut actual);
        assert_eq!(expected, actual);
    }

    #[test]
    fn cpu_quota_system_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping CPU quota system_info differential test");
            return;
        };
        let vm = crate::boot::test_node();
        let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom("cpu_quota")]);
        let selector = Term::atom(global_atoms().intern("cpu_quota").unwrap());
        let actual =
            system_info_test_item(&vm, &mut crate::boot::test_empty_process().c_p(), selector)
                .unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }

    fn normalize_check_io_counters(term: &mut OwnedTerm) {
        match term {
            OwnedTerm::List { elems, tail } => {
                for elem in elems {
                    normalize_check_io_counters(elem);
                }
                normalize_check_io_counters(tail);
            }
            OwnedTerm::Tuple(elems) => {
                if elems.len() == 2
                    && matches!(
                        &elems[0],
                        OwnedTerm::Atom(key)
                            if matches!(
                                key.as_str(),
                                "total_poll_set_size"
                                    | "pending_updates"
                                    | "active_fds"
                                    | "poll_threads"
                            )
                    )
                {
                    elems[1] = OwnedTerm::Atom("volatile_counter".into());
                }
                for elem in elems {
                    normalize_check_io_counters(elem);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn wordsize_and_ethread_info_system_selectors_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping system_info selector differential test");
            return;
        };
        for selector in [
            OwnedTerm::Tuple(vec![
                OwnedTerm::atom("wordsize"),
                OwnedTerm::atom("internal"),
            ]),
            OwnedTerm::Tuple(vec![
                OwnedTerm::atom("wordsize"),
                OwnedTerm::atom("external"),
            ]),
            OwnedTerm::atom("ethread_info"),
        ] {
            let expected = reference.call("erlang", "system_info", std::slice::from_ref(&selector));
            let node = crate::boot::test_node();
            let mut heap = VecHeap::new();
            let selector_term = from_owned(&selector, &mut heap).unwrap();
            let mut process = crate::boot::test_empty_process();
            let actual = system_info_test_item(&node, &mut process.c_p(), selector_term).unwrap();
            drop(node);
            assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
        }
    }

    #[test]
    fn display_string_empty_matches_otp() {
        let Ok(reference) = std::process::Command::new("erl")
            .args([
                "-noshell",
                "-eval",
                "io:format(\"~p~n\", [erlang:display_string(stderr, [])]), halt().",
            ])
            .output()
        else {
            eprintln!("erl unavailable; skipping display_string differential test");
            return;
        };
        assert!(reference.status.success());
        let mut process = crate::boot::test_empty_process();
        let mut regs = [
            crate::native_hooks::raw(Term::atom(global_atoms().intern("stderr").unwrap())),
            crate::native_hooks::raw(Term::NIL),
        ];
        let actual = display_string_2(
            std::ptr::from_mut::<crate::Process>(&mut process).cast(),
            regs.as_mut_ptr(),
            0,
        );
        similar_asserts::assert_eq!(reference.stdout, b"true\n");
        similar_asserts::assert_eq!(
            crate::native_hooks::from_raw(actual),
            Term::atom(arinsal_term::atoms::TRUE)
        );
    }
    use arinsal_etf::OwnedTerm;
    use arinsal_term::{VecHeap, from_owned, to_owned};

    #[test]
    fn sched_acct_scheduler_flag_parser_matches_otp_count_forms() {
        assert_eq!(parse_scheduler_pair("8:3", 10), Some((8, 3)));
        assert_eq!(parse_scheduler_pair("8", 10), Some((8, 8)));
        assert_eq!(parse_scheduler_pair("-1:-2", 10), Some((9, 8)));
        assert_eq!(parse_scheduler_pair("0:3", 10), Some((10, 3)));
        assert_eq!(
            crate::boot::scheduler_counts_from(10, 10, 10, &arinsal_args::EmulatorFlags::default()),
            (10, 10, 10, 10)
        );
    }

    #[test]
    fn sched_acct_system_scheduler_facts_match_otp() {
        let _flags = SCHEDULER_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping scheduler facts differential test");
            return;
        };
        let vm = crate::boot::test_node();
        for selector in [
            "schedulers",
            "schedulers_online",
            "dirty_cpu_schedulers",
            "dirty_cpu_schedulers_online",
            "dirty_io_schedulers",
        ] {
            let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom(selector)]);
            let input = Term::atom(global_atoms().intern(selector).unwrap());
            let actual =
                system_info_test_item(&vm, &mut crate::boot::test_empty_process().c_p(), input)
                    .unwrap();
            assert_eq!(
                CallResult::Ok(to_owned(actual).unwrap()),
                expected,
                "{selector}"
            );
        }
    }

    #[test]
    fn alloc_a4_allocator_options_match_otp() {
        use OwnedTerm as O;

        fn startup_term(program: &std::path::Path, arguments: &[&str], eval: &str) -> O {
            let output = arinsal_difftest::child::timeout()
                .args(["-s", "KILL", "120"])
                .arg(program)
                .args(arguments)
                .args([
                    "-noshell",
                    "-noinput",
                    "-eval",
                    &format!(
                        "io:put_chars(standard_io,binary:encode_hex(term_to_binary(begin {eval} end))),halt()."
                    ),
                ])
                .output()
                .expect("allocator options node");
            assert!(
                output.status.success(),
                "{} {arguments:?} failed: {}",
                program.display(),
                String::from_utf8_lossy(&output.stderr)
            );
            let encoded = std::str::from_utf8(&output.stdout).unwrap();
            let bytes = encoded
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect::<Vec<_>>();
            arinsal_etf::decode(&bytes).unwrap()
        }

        // Each case starts a peer OS process, so erl_init.c (early_init) sees +S and +M.
        let executable = std::env::current_exe().unwrap();
        let arinsal = executable
            .ancestors()
            .skip(1)
            .map(|dir| dir.join("arinsal"))
            .find(|path| path.is_file())
            .expect("build the arinsal CLI before running allocator startup differentials");
        let erl = std::path::Path::new("erl");
        let default_eval = "{[erlang:system_info({allocator,A}) || A <- [temp_alloc,sl_alloc,std_alloc,ll_alloc,eheap_alloc,ets_alloc,fix_alloc,literal_alloc,binary_alloc,driver_alloc]],erlang:system_info(allocator),erlang:system_info(alloc_util_allocators)}";
        let default_output = startup_term(erl, &[], default_eval);
        let default_actual = startup_term(&arinsal, &[], default_eval);
        let O::Tuple(default_values) = &default_output else {
            panic!("OTP default allocator query was not a tuple");
        };
        let O::List {
            elems: default_infos,
            ..
        } = &default_values[0]
        else {
            panic!("OTP default allocator options were not a list");
        };
        let O::Tuple(actual_values) = &default_actual else {
            panic!("Arinsal default allocator query was not a tuple");
        };
        let O::List {
            elems: actual_infos,
            ..
        } = &actual_values[0]
        else {
            panic!("Arinsal default allocator options were not a list");
        };

        fn project(value: &O) -> O {
            let O::List { elems, .. } = value else {
                return value.clone();
            };
            O::List {
                elems: elems
                    .iter()
                    .filter_map(|entry| {
                        let O::Tuple(fields) = entry else {
                            return None;
                        };
                        if fields.len() != 3 {
                            return None;
                        }
                        let O::List { elems, .. } = &fields[2] else {
                            return None;
                        };
                        let selected = elems
                            .iter()
                            .filter_map(|item| {
                                let O::Tuple(section) = item else {
                                    return None;
                                };
                                let Some(O::Atom(key)) = section.first() else {
                                    return None;
                                };
                                match key.as_str() {
                                    "options" | "versions" => None,
                                    "mbcs" | "sbcs" => {
                                        let O::List { elems, .. } = &section[1] else {
                                            return None;
                                        };
                                        let shape = elems
                                            .iter()
                                            .filter_map(|entry| {
                                                let O::Tuple(parts) = entry else {
                                                    return None;
                                                };
                                                let O::Atom(name) = parts.first()? else {
                                                    return None;
                                                };
                                                // Only multiblock carriers exist in every instance: which
                                                // instance holds a single-block carrier (a large heap)
                                                // depends on where boot work ran, and varies from one
                                                // erl run to the next.
                                                let carrier_present = key == "mbcs"
                                                    && name == "carriers"
                                                    && matches!(parts.get(1), Some(O::Int(count)) if *count > 0);
                                                Some(O::Tuple(vec![
                                                    O::Atom(name.clone()),
                                                    O::Atom(
                                                        if carrier_present { "present" } else { "section" }
                                                            .into(),
                                                    ),
                                                ]))
                                            })
                                            .collect();
                                        Some(O::Tuple(vec![
                                            O::Atom(key.clone()),
                                            O::List { elems: shape, tail: Box::new(O::Nil) },
                                        ]))
                                    }
                                    "calls" => {
                                        let O::List { elems, .. } = &section[1] else {
                                            return None;
                                        };
                                        let names = elems
                                            .iter()
                                            .filter_map(|entry| match entry {
                                                O::Tuple(parts) => parts.first().cloned(),
                                                _ => None,
                                            })
                                            .collect();
                                        Some(O::Tuple(vec![
                                            O::Atom(key.clone()),
                                            O::List { elems: names, tail: Box::new(O::Nil) },
                                        ]))
                                    }
                                    _ => None,
                                }
                            })
                            .collect();
                        Some(O::Tuple(vec![fields[1].clone(), O::List { elems: selected, tail: Box::new(O::Nil) }]))
                    })
                    .collect(),
                tail: Box::new(O::Nil),
            }
        }

        fn project_allocator_options(value: &O) -> O {
            let O::List { elems, .. } = value else {
                return value.clone();
            };
            O::List {
                elems: elems
                    .iter()
                    .filter_map(|entry| {
                        let O::Tuple(fields) = entry else {
                            return None;
                        };
                        if fields.len() != 3 {
                            return None;
                        }
                        let O::List { elems, .. } = &fields[2] else {
                            return None;
                        };
                        let sections = elems
                            .iter()
                            .filter(|item| {
                                matches!(item, O::Tuple(parts) if parts.first().is_some_and(|key| matches!(key, O::Atom(name) if name == "options" || name == "versions")))
                            })
                            .cloned()
                            .collect();
                        Some(O::Tuple(vec![
                            fields[1].clone(),
                            O::List { elems: sections, tail: Box::new(O::Nil) },
                        ]))
                    })
                    .collect(),
                tail: Box::new(O::Nil),
            }
        }

        for (index, name) in [
            "temp_alloc",
            "sl_alloc",
            "std_alloc",
            "ll_alloc",
            "eheap_alloc",
            "ets_alloc",
            "fix_alloc",
            "literal_alloc",
            "binary_alloc",
            "driver_alloc",
        ]
        .into_iter()
        .enumerate()
        {
            let actual = &actual_infos[index];
            let projected_actual = project(actual);
            let expected = project(&default_infos[index]);
            similar_asserts::assert_eq!(projected_actual, expected, "{name}");
            similar_asserts::assert_eq!(
                project_allocator_options(actual),
                project_allocator_options(&default_infos[index]),
                "{name} allocator options"
            );
        }

        for (index, selector) in [(1, "allocator"), (2, "alloc_util_allocators")] {
            similar_asserts::assert_eq!(actual_values[index], default_values[index], "{selector}");
        }

        let flags = [
            "+S", "2:2", "+MHsbct", "100", "+MSas", "ageffcbf", "+MEacul", "75", "+MBatags",
            "true", "+MHt", "false", "+MHt", "true", "+MMmcs", "5",
        ];
        let eval = "{[erlang:system_info({allocator,A}) || A <- [eheap_alloc,sl_alloc,ets_alloc,binary_alloc]],erlang:system_info(allocator)}";
        let O::Tuple(ref flagged_expected) = startup_term(erl, &flags, eval) else {
            panic!("OTP flagged allocator result was not a tuple");
        };
        let O::Tuple(ref flagged_actual) = startup_term(&arinsal, &flags, eval) else {
            panic!("Arinsal flagged allocator result was not a tuple");
        };
        let O::List {
            elems: expected_infos,
            ..
        } = &flagged_expected[0]
        else {
            panic!("OTP flagged allocator options were not a list");
        };
        let O::List {
            elems: actual_infos,
            ..
        } = &flagged_actual[0]
        else {
            panic!("Arinsal flagged allocator options were not a list");
        };
        similar_asserts::assert_eq!(actual_infos.len(), expected_infos.len());
        for (actual, expected) in actual_infos.iter().zip(expected_infos) {
            similar_asserts::assert_eq!(
                project_allocator_options(actual),
                project_allocator_options(expected),
                "allocator options with +M switches"
            );
        }
        similar_asserts::assert_eq!(
            flagged_actual[1],
            flagged_expected[1],
            "global allocator configuration with +M switches"
        );
        let flags = ["+MZe", "true"];
        let eval = "I = erlang:system_info({allocator,test_alloc}), {I, [{N,proplists:is_defined(mbcs_pool,P)} || {instance,N,P} <- I], erlang:system_info(allocator), erlang:system_info(alloc_util_allocators)}";
        let O::Tuple(ref test_expected) = startup_term(erl, &flags, eval) else {
            panic!("OTP test allocator query was not a tuple");
        };
        let O::Tuple(ref test_actual) = startup_term(&arinsal, &flags, eval) else {
            panic!("Arinsal test allocator query was not a tuple");
        };
        similar_asserts::assert_eq!(
            project_allocator_options(&test_actual[0]),
            project_allocator_options(&test_expected[0]),
            "enabled test allocator options"
        );
        similar_asserts::assert_eq!(test_actual[1..], test_expected[1..]);

        let flags = [
            "+S", "1:1", "+MFacnl", "0", "+MDacul", "30", "+MDacful", "50",
        ];
        let eval = "[{A,[{N,proplists:get_value(options,P),proplists:is_defined(mbcs_pool,P),proplists:is_defined(fix_types,P)} || {instance,N,P} <- erlang:system_info({allocator,A})]} || A <- [std_alloc,fix_alloc]]";
        similar_asserts::assert_eq!(
            startup_term(&arinsal, &flags, eval),
            startup_term(erl, &flags, eval)
        );
    }

    #[test]
    fn alloc_mflags_enable_and_instrument_match_otp() {
        use OwnedTerm as O;

        fn startup_term(program: &std::path::Path, arguments: &[&str], eval: &str) -> O {
            let output = arinsal_difftest::child::timeout()
                .args(["-s", "KILL", "120"])
                .arg(program)
                .args(arguments)
                .args([
                    "-noshell",
                    "-noinput",
                    "-eval",
                    &format!(
                        "io:put_chars(standard_io,binary:encode_hex(term_to_binary(begin {eval} end))),halt()."
                    ),
                ])
                .output()
                .expect("allocator mflags node");
            assert!(
                output.status.success(),
                "{} {arguments:?} failed: {}",
                program.display(),
                String::from_utf8_lossy(&output.stderr)
            );
            let encoded = std::str::from_utf8(&output.stdout).unwrap();
            let bytes = encoded
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect::<Vec<_>>();
            arinsal_etf::decode(&bytes).unwrap()
        }

        let executable = std::env::current_exe().unwrap();
        let arinsal = executable
            .ancestors()
            .skip(1)
            .map(|dir| dir.join("arinsal"))
            .find(|path| path.is_file())
            .expect("build the arinsal CLI before running allocator mflags differentials");
        let erl = std::path::Path::new("erl");

        let eval = r#"
            Shape = fun(false) -> false; (L) when is_list(L) -> {enabled, length(L)} end,
            AllAllocs = [temp_alloc, sl_alloc, std_alloc, ll_alloc, eheap_alloc,
                         ets_alloc, fix_alloc, literal_alloc, binary_alloc, driver_alloc,
                         test_alloc],
            AllocInfos = [{A, Shape(erlang:system_info({allocator, A}))} || A <- AllAllocs],
            AllocSizes = [{A, Shape(erlang:system_info({allocator_sizes, A}))}
                          || A <- [ets_alloc, binary_alloc, temp_alloc, literal_alloc]],
            AllocUtil = erlang:system_info(alloc_util_allocators),
            AllocatorOpts = erlang:system_info(allocator),
            DynEts = erlang:system_flag(erts_alloc, {ets_alloc, sbct, 262144}),
            MemEts = try erlang:memory(ets) of _ -> ok catch C:R -> {C, R} end,
            InstrAllocs = case instrument:allocations() of
                {ok, {S1, _, M1}} -> {ok, S1, maps:size(M1) > 0};
                Other1 -> Other1
            end,
            InstrAllocsEts = case instrument:allocations(#{allocator_types => [ets_alloc]}) of
                {ok, {S2, _, _}} -> {ok, S2};
                Other2 -> Other2
            end,
            InstrCarriers = case instrument:carriers() of
                {ok, {S3, L3}} -> {ok, S3, lists:usort([element(1, T) || T <- L3])};
                Other3 -> Other3
            end,
            InstrCarriersEts = case instrument:carriers(#{allocator_types => [ets_alloc]}) of
                {ok, {S4, L4}} -> {ok, S4, length(L4) > 0};
                Other4 -> Other4
            end,
            {AllocInfos, AllocSizes, AllocUtil, AllocatorOpts, DynEts, MemEts,
             InstrAllocs, InstrAllocsEts, InstrCarriers, InstrCarriersEts}
        "#;

        for flags in [
            &["+Meamin"][..],
            &["+Meamax"][..],
            &["+MEe", "false"][..],
            &["+MEefalse"][..],
            &["+Mue", "false"][..],
            &["+Meamin", "+MEe", "true"][..],
            &["+Mlpm", "no"][..],
            &["+Mlpmno"][..],
        ] {
            similar_asserts::assert_eq!(
                startup_term(&arinsal, flags, eval),
                startup_term(erl, flags, eval),
                "flags={flags:?}"
            );
        }

        // Invalid flags match OTP 29.1.1 non-zero exit and diagnostic first line.
        for bad_flags in [
            &["+Meaconfig"][..],
            &["+Mear11"][..],
            &["+MTe", "false"][..],
            &["+MIe", "false"][..],
            &["+Mee", "false"][..],
            &["+Mlpm", "bogus"][..],
        ] {
            let run_bad = |program: &std::path::Path| {
                let output = arinsal_difftest::child::timeout()
                    .args(["-s", "KILL", "30"])
                    .arg(program)
                    .args(bad_flags)
                    .args(["-noshell", "-eval", "halt()."])
                    .output()
                    .expect("bad allocator flag node");
                assert!(
                    !output.status.success(),
                    "{} {bad_flags:?} unexpectedly succeeded",
                    program.display()
                );
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('\r')
                    .to_owned()
            };
            similar_asserts::assert_eq!(run_bad(&arinsal), run_bad(erl), "bad_flags={bad_flags:?}");
        }
    }

    #[test]
    fn sched_acct_queue_statistics_shapes_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping queue shape differential test");
            return;
        };
        let _vm = crate::boot::test_node();
        for selector in [
            "run_queue_lengths",
            "run_queue_lengths_all",
            "active_tasks",
            "active_tasks_all",
        ] {
            let expected = reference.call("erlang", "statistics", &[OwnedTerm::atom(selector)]);
            let mut heap = VecHeap::new();
            let input = from_owned(&OwnedTerm::atom(selector), &mut heap).unwrap();
            let mut process = crate::boot::test_empty_process();
            let actual = to_owned(statistics(&mut process.c_p(), None, input)).unwrap();
            match (&actual, &expected) {
                (
                    OwnedTerm::List { elems: actual, .. },
                    CallResult::Ok(OwnedTerm::List {
                        elems: expected, ..
                    }),
                ) => assert_eq!(actual.len(), expected.len(), "{selector}"),
                _ => panic!("queue statistics should be lists"),
            }
        }
    }

    #[test]
    fn sched_acct_run_queue_totals_equal_scheduler_slots() {
        let _node = crate::boot::test_node();
        let lengths = crate::erts_run_queues_len(false, false);
        let all = crate::erts_run_queues_len(false, true);
        assert_eq!(lengths.iter().sum::<u64>(), 0);
        assert_eq!(all.iter().sum::<u64>(), 0);
        assert!(all.len() > lengths.len());
    }

    #[test]
    fn statistics_deltas_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping statistics delta differential test");
            return;
        };
        let module = "stat_delta_diff";
        let source = r#"
-module(stat_delta_diff).
-export([run/0]).
run() -> [sample(Key) || Key <- [runtime, wall_clock, reductions, exact_reductions]].
sample(Key) ->
    {Before, _} = erlang:statistics(Key),
    receive after 3 -> ok end,
    {After, Delta} = erlang:statistics(Key),
    After >= Before andalso Delta =:= After - Before.
"#;
        let beam = reference.compile_named(module, source, &[]).unwrap();
        reference.load(module, &beam).unwrap();
        let expected = reference.call(module, "run", &[]);
        let mut vm = crate::boot::test_node();
        let name = arinsal_term::Term::atom(arinsal_term::global_atoms().intern(module).unwrap());
        let mut heap = arinsal_term::VecHeap::new();
        let code =
            arinsal_term::from_owned(&arinsal_etf::OwnedTerm::Binary(beam.clone()), &mut heap)
                .unwrap();
        // erlang.erl:load_module/2 invokes prepare_loading/2 and finish_loading/1.
        vm.eval_scheduled("erlang", "load_module", &[name, code], 1)
            .unwrap();
        let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap().term;
        assert_eq!(expected, CallResult::Ok(actual));
    }

    #[test]
    fn statistics_shapes_and_badarg_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping statistics differential test");
            return;
        };
        let mut vm = crate::boot::test_node();
        for key in [
            "runtime",
            "wall_clock",
            "reductions",
            "exact_reductions",
            "run_queue",
            "run_queue_lengths",
            "total_run_queue_lengths",
            "context_switches",
            "io",
            "scheduler_wall_time",
            "total_active_tasks",
            "active_tasks",
        ] {
            let expected = reference.call("erlang", "statistics", &[OwnedTerm::atom(key)]);
            let mut input_heap = VecHeap::new();
            let input = from_owned(&OwnedTerm::atom(key), &mut input_heap).unwrap();
            let actual = vm
                .eval_scheduled("erlang", "statistics", &[input], 1)
                .map(|result| result.term);
            match (actual, expected) {
                (Ok(OwnedTerm::Int(_)), CallResult::Ok(OwnedTerm::Int(_)))
                | (Ok(OwnedTerm::Tuple(_)), CallResult::Ok(OwnedTerm::Tuple(_)))
                | (Ok(OwnedTerm::List { .. }), CallResult::Ok(OwnedTerm::List { .. }))
                | (Ok(OwnedTerm::Atom(_)), CallResult::Ok(OwnedTerm::Atom(_))) => {}
                (actual, expected) => {
                    panic!("statistics({key}) shape mismatch: {actual:?} / {expected:?}")
                }
            }
        }
        let mut heap = VecHeap::new();
        let micro = from_owned(&OwnedTerm::atom("microstate_accounting"), &mut heap).unwrap();
        let mut process = crate::boot::test_empty_process();
        let actual = to_owned(statistics(&mut process.c_p(), None, micro)).expect("microstate");
        assert_eq!(actual, OwnedTerm::atom("undefined"));
        let invalid = from_owned(&OwnedTerm::atom("invalid"), &mut heap).unwrap();
        assert!(
            vm.eval_scheduled("erlang", "statistics", &[invalid], 1)
                .is_err()
        );
    }

    #[test]
    fn system_info_heap_terms_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping system_info heap terms differential test");
            return;
        };
        let mut vm = crate::boot::test_node();
        let module = "sys_heap_terms_diff";
        let source = r#"
-module(sys_heap_terms_diff).
-export([run/0]).

run() ->
    AllocUtils = erlang:system_info(alloc_util_allocators),
    MaxHeap = erlang:system_info(max_heap_size),
    MaxHeapSize = maps:get(size, MaxHeap),
    MaxHeapKill = maps:get(kill, MaxHeap),
    MaxHeapLog = maps:get(error_logger, MaxHeap),
    MaxHeapBin = maps:get(include_shared_binaries, MaxHeap),
    CompileInfo = erlang:system_info(compile_info),
    CompileKeys = [K || {K, V} <- CompileInfo, is_list(V)],
    Embedded = erlang:system_info(embedded_3pps),
    EmbeddedOk = is_map(Embedded)
        andalso lists:sort(maps:keys(Embedded)) =:= [excluded, included]
        andalso is_list(maps:get(included, Embedded))
        andalso is_list(maps:get(excluded, Embedded)),
    EmuArgs = erlang:system_info(emu_args),
    EmuArgsOk = is_list(EmuArgs) andalso lists:all(fun is_list/1, EmuArgs),
    DumpsOk = is_binary(erlang:system_info(info))
        andalso is_binary(erlang:system_info(procs))
        andalso is_binary(erlang:system_info(loaded))
        andalso is_binary(erlang:system_info(dist)),
    WordInt = erlang:system_info({wordsize, internal}),
    WordExt = erlang:system_info({wordsize, external}),
    WordBad = try erlang:system_info({wordsize, bogus}) catch error:R -> R end,
    {AllocUtils,
     {MaxHeapSize, MaxHeapKill, MaxHeapLog, MaxHeapBin},
     CompileKeys,
     EmbeddedOk,
     EmuArgsOk,
     DumpsOk,
     {WordInt, WordExt, WordBad}}.
"#;
        let beam = reference.compile_named(module, source, &[]).unwrap();
        reference.load(module, &beam).unwrap();
        let expected = reference.call(module, "run", &[]);
        let name = Term::atom(global_atoms().intern(module).unwrap());
        let mut heap = VecHeap::new();
        let code = from_owned(&OwnedTerm::Binary(beam), &mut heap).unwrap();
        vm.eval_scheduled("erlang", "load_module", &[name, code], 1)
            .unwrap();
        let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap().term;
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
    }

    #[test]
    fn display_string_and_erts_alloc_flag_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping display_string/erts_alloc differential test");
            return;
        };
        let mut vm = crate::boot::test_node();
        let module = "sys_display_alloc_diff";
        let source = r#"
-module(sys_display_alloc_diff).
-export([run/0]).

catch_err(Fun) ->
    try Fun() of
        V -> {ok, V}
    catch
        C:R -> {C, R}
    end.

run() ->
    <<_:1, UnalignedEmpty:0/bits, _:7>> = <<0>>,
    Display = [
        catch_err(fun() -> erlang:display_string(stderr, []) end),
        catch_err(fun() -> erlang:display_string(stderr, <<>>) end),
        catch_err(fun() -> erlang:display_string(stderr, UnalignedEmpty) end),
        catch_err(fun() -> erlang:display_string(stderr, ["a", "b"]) end),
        catch_err(fun() -> erlang:display_string(stderr, [65 | 66]) end),
        catch_err(fun() -> erlang:display_string(stderr, [16#D800]) end),
        catch_err(fun() -> erlang:display_string(stderr, [-1]) end),
        catch_err(fun() -> erlang:display_string(stderr, <<1:3>>) end),
        catch_err(fun() -> erlang:display_string(bogus, []) end)
    ],
    AllocFlag = [
        catch_err(fun() -> erlang:system_flag(erts_alloc, {sys_alloc, sbct, 1024}) end),
        catch_err(fun() -> erlang:system_flag(erts_alloc, {eheap_alloc, bogus, -1}) end),
        catch_err(fun() -> erlang:system_flag(erts_alloc, {eheap_alloc, sbct, -1}) end),
        catch_err(fun() -> erlang:system_flag(erts_alloc, {eheap_alloc, bogus, foo}) end),
        catch_err(fun() -> erlang:system_flag(erts_alloc, {bogus_alloc, sbct, 1024}) end),
        catch_err(fun() -> erlang:system_flag(erts_alloc, {eheap_alloc, sbct}) end),
        catch_err(fun() -> erlang:system_flag(erts_alloc, not_a_tuple) end)
    ],
    {Display, AllocFlag}.
"#;
        let beam = reference.compile_named(module, source, &[]).unwrap();
        reference.load(module, &beam).unwrap();
        let expected = reference.call(module, "run", &[]);
        let name = Term::atom(global_atoms().intern(module).unwrap());
        let mut heap = VecHeap::new();
        let code = from_owned(&OwnedTerm::Binary(beam), &mut heap).unwrap();
        vm.eval_scheduled("erlang", "load_module", &[name, code], 1)
            .unwrap();
        let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap().term;
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
    }
}

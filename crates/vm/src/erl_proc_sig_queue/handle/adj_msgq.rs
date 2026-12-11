//! The `ERTS_SIG_Q_OP_ADJ_MSGQ` signals of erl_proc_sig_queue.c: literal-area copy (`CLA`)
//! and the move of the message queue off heap.
//!
//! Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_cla, handle_move_msgq_off_heap,
//! destroy_adj_msgq_yield_markers, erts_proc_sig_send_cla_request, send_cla_reply),
//! OTP-29.1.1.

use crate::natives::beam_bif_load::{
    check_copy_literal_area_gc_need, erts_check_copy_literals_gc_need_max_reds,
};
use crate::process::{MessageNode, MessageNodePtr, MessageQueue, SaveField};
use crate::{Event, Pid, SavedNMSignals, Signal, YieldAdjMsgQOwner};
use arinsal_term::Term;
use std::sync::atomic::{AtomicU32, Ordering};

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
        send_cla_reply(p.process(), node, Term::atom(arinsal_term::atoms::OK));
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
    send_cla_reply(p.process(), node, Term::atom(result));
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
    let mut node = Some(node);
    if !crate::proc_queue_signal(
        Some(sender),
        requester.into(),
        to,
        &mut node,
        false,
        sigtag::OP_ADJ_MSGQ,
    ) {
        send_cla_reply(
            sender,
            node.expect("rejected CLA request"),
            Term::atom(arinsal_term::atoms::OK),
        );
    }
}

/// Ask the receiver to move its messages off heap.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_move_msgq_off_heap),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_move_msgq_off_heap(to: Pid) {
    let node = crate::process::Message::signal_node(to.into(), Signal::MoveMsgqOffHeap(None));
    crate::proc_queue_signal(
        None,
        Term::atom(arinsal_term::atoms::SYSTEM),
        to,
        &mut Some(node),
        false,
        arinsal_term::message::sigtag::OP_ADJ_MSGQ,
    );
}

/// The CLA signal becomes the reply `{copy_literals, ReqId, Result}` to its requester: the
/// tuple is built in the room left in its heap fragment, and the node is the message.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8083 (send_cla_reply), OTP-29.1.1.
fn send_cla_reply(c_p: &crate::Process, mut node: MessageNode, result: Term) {
    debug_assert!(result.is_immed());
    node.clear_next();
    let Signal::LiteralAreaCopy(cla) = &node.payload else {
        unreachable!("CLA reply reuses the request node");
    };
    let (to, request_id) = (cla.requester, cla.request_id);
    crate::erts_get_scheduler_data(|esdp| {
        // `rp = erts_proc_lookup(to)`; without a receiver the node is `erts_cleanup_messages`.
        crate::erl_process::erts_proc_lookup(esdp, to, |rp| {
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
            let rp = rp.proc_ref();
            let rp_locks = if std::ptr::eq(c_p, &**rp) {
                crate::ERTS_PROC_LOCK_MAIN
            } else {
                0
            };
            crate::erts_queue_proc_message(esdp, c_p, rp, rp_locks, node, None);
        });
    })
    .expect("signals are handled on a scheduler");
}

/// Handle an already unlinked CLA while exiting.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_cla: exiting), OTP-29.1.1.
pub(crate) fn handle_cla_exiting(p: &mut crate::CP<'_>, mut node: MessageNode) {
    let Signal::LiteralAreaCopy(copy) = &mut node.payload else {
        unreachable!("CLA exit handling consumes the request");
    };
    destroy_adj_msgq_yield_markers(&mut p.msgq(), &mut copy.yield_data);
    send_cla_reply(p.process(), node, Term::atom(arinsal_term::atoms::OK));
}

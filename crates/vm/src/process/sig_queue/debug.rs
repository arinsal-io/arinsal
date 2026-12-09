//! Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_debug_foreach_sig),
//! OTP-29.1.1.

use super::*;
use arinsal_term::message::DebugSigRef;

/// The callbacks of `erts_proc_sig_debug_foreach_sig`: `msg_func`, `oh_func`, `mon_func`,
/// `lnk_func` and `ext_func`. A visitor that does not need one leaves its no-op default, as
/// erl_node_tables.c (`noop_sig_msg`, `noop_sig_offheap`, `noop_sig_ext`) does.
pub(crate) trait SigVisitor {
    /// `msg_func(msg, arg)`.
    fn msg(&mut self, _msg: MessageNodePtr) {}
    /// `oh_func(&hfrag->off_heap, arg)`: the `off_heap.first` of one list.
    fn off_heap(&mut self, _first: usize) {}
    /// `oh_func` of the fake off-heap `debug_foreach_sig_fake_oh` makes of one external term.
    fn fake_off_heap(&mut self, _term: Term) {}
    /// `mon_func(mon, arg, -1)`.
    fn monitor(&mut self, _monitor: crate::proc_create::ProcessMonitorRef<'_>) {}
    /// `lnk_func(lnk, arg, -1)`.
    fn link(&mut self, _link: crate::monitor_link::LinkRef<'_>) {}
    /// `ext_func(edep, arg)`: the address of `edep->dep`.
    fn ext(&mut self, _dep: usize) {}
}

/// `oh_func` / `ext_func` of each reference of a message or signal.
fn visit_refs(visitor: &mut impl SigVisitor, reference: DebugSigRef) {
    match reference {
        DebugSigRef::OffHeap(first) => visitor.off_heap(first),
        DebugSigRef::DistEntry(dep) => visitor.ext(dep),
    }
}

/// `erts_proc_sig_debug_foreach_sig(c_p, ...)`: every message and signal of `sig_qs.first`,
/// `sig_qs.cont` and `sig_inq.first`. The caller blocks thread progress.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_debug_foreach_sig), OTP-29.1.1.
pub(crate) fn erts_proc_sig_debug_foreach_sig(process: &Process, visitor: &mut impl SigVisitor) {
    debug_assert!(arinsal_thr_progress::erts_thr_progress_is_blocking());
    let mut nodes = Vec::new();
    crate::SigContRef::<Event>::new(&process.heap.abi.sig_qs)
        .foreach_sig_privqs(|node| nodes.push(node));
    process.erts_debug_foreach_sig_inq(|node| nodes.push(node));
    for node in nodes {
        debug_foreach_sig(node, visitor);
    }
}

/// The body of the loop of `erts_proc_sig_debug_foreach_sig`.
fn debug_foreach_sig(sig: MessageNodePtr, visitor: &mut impl SigVisitor) {
    type Node = crate::OwnedSignal<Event>;

    // A receive marker is `ERTS_SIG_Q_OP_RECV_MARK`: `break`.
    if crate::RecvMarker::is_marker_node(sig.cast()) {
        return;
    }
    if Node::is_message_of(sig) {
        visitor.msg(sig);
        return;
    }
    let tag = Node::tag_of(sig);
    let (op, ty) = (sigtag::op(tag), sigtag::ty(tag));
    let header = sig.cast::<u8>();
    let value = Node::value_of(sig).map(|event| &event.payload);
    match op {
        sigtag::OP_EXIT | sigtag::OP_EXIT_LINKED | sigtag::OP_MONITOR_DOWN => match (ty, value) {
            (sigtag::TYPE_GEN_EXIT, _) => {
                Node::debug_foreach_gen_exit_ref(sig, |r| visit_refs(visitor, r));
            }
            (_, Some(Signal::MonitorDownHalf { half, .. })) => visitor.monitor(half.view()),
            (sigtag::TYPE_LNK_PORT | sigtag::TYPE_LNK_PROC | sigtag::TYPE_LNK_DIST_PROC, None) => {
                visitor.link(crate::monitor_link::LinkRef::from_queued_signal(header));
            }
            (_, None) => {
                visitor.monitor(crate::proc_create::ProcessMonitorRef::from_queued_signal(
                    header,
                ));
            }
            _ => unreachable!("Unexpected sig type"),
        },
        sigtag::OP_ADJ_MSGQ | sigtag::OP_PERSISTENT_MON_MSG => {
            Node::debug_foreach_inline_hfrag_ref(sig, |r| visit_refs(visitor, r));
        }
        sigtag::OP_ALTACT_MSG => Node::debug_foreach_altact_ref(sig, |r| visit_refs(visitor, r)),
        sigtag::OP_DEMONITOR | sigtag::OP_MONITOR => match value {
            Some(Signal::DistDemonitor(reference)) => visitor.fake_off_heap(*reference),
            Some(Signal::Monitor { half } | Signal::DemonitorOrigin(half)) => {
                visitor.monitor(half.view());
            }
            _ => {
                visitor.monitor(crate::proc_create::ProcessMonitorRef::from_queued_signal(
                    header,
                ));
            }
        },
        sigtag::OP_UNLINK => {
            if let (sigtag::TYPE_DIST_LINK, Some(Signal::DistUnlink(unlink))) = (ty, value) {
                visitor.fake_off_heap(unlink.remote.term());
            }
        }
        sigtag::OP_LINK => match value {
            Some(Signal::DistLink(shared)) => {
                crate::dist::DistLinkHalf::with_view(shared, |link| visitor.link(link));
            }
            _ => {
                visitor.link(crate::monitor_link::LinkRef::from_queued_signal(header));
            }
        },
        sigtag::OP_GROUP_LEADER => {
            let header = match value {
                Some(Signal::GroupLeader(request)) => request.header(),
                _ => header,
            };
            visitor.off_heap(crate::GroupLeaderRequest::off_heap_first(header));
        }
        sigtag::OP_UNLINK_ACK
        | sigtag::OP_IS_ALIVE
        | sigtag::OP_TRACE_CHANGE_STATE
        | sigtag::OP_PROCESS_INFO
        | sigtag::OP_RECV_MARK
        | sigtag::OP_FLUSH
        | sigtag::OP_RPC
        | sigtag::OP_NIF_SELECT => {}
        _ => unreachable!("Unknown signal"),
    }
}

/// `insert_message` over `p->msg_frag`: `msg_func` of each saved message.
// Port of erts/emulator/beam/erl_node_tables.c (insert_process: `msg_list[] =
// {proc->msg_frag}`), OTP-29.1.1.
pub(crate) fn erts_debug_foreach_msg_frag(process: &Process, mut f: impl FnMut(MessageNodePtr)) {
    super::super::message_queue::msg_frag_nodes(&process.heap).for_each(&mut f);
}

/// `insert_message(msg, type, proc)`: the references of one message, to `visitor`.
// Port of erts/emulator/beam/erl_node_tables.c (insert_message), OTP-29.1.1.
pub(crate) fn debug_foreach_message_ref(msg: MessageNodePtr, visitor: &mut impl SigVisitor) {
    crate::OwnedSignal::<Event>::debug_foreach_message_ref(msg, |r| visit_refs(visitor, r));
}

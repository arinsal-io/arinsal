// Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

use super::handle::raw::ProcSigRpc;
use super::mailbox::InSignal;
use super::process_info_raw::ProcessInfoRequest;
use crate::erl_process::erl_trace;
use crate::{GroupLeaderRequest, OwnedSignal, Pid, YieldAdjMsgQOwner, monitor_link};

/// Control signals delivered in the same stream as messages.
pub enum Signal {
    /// Link half queued as the signal itself, as `erts_proc_sig_send_link` does. The half
    /// the receiver keeps carries no option flags: `link/2` options (`priority`) apply to the
    /// linker's own half only (bif.c link_opt: `rlnk = erts_link_internal_create(.., c_p)`).
    Link,
    /// Apply trace flags ahead of the link signal that carries the same ordered update.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (sig_enqueue_trace,
    // ERTS_SIG_Q_OP_TRACE_CHANGE_STATE), OTP-29.1.1.
    TraceChangeState(erl_trace::TraceInfo),
    /// Unlink request carrying its acknowledgement id.
    Unlink { from: arinsal_term::Term, id: u64 },
    /// A remote process unlinks the receiver (`DOP_UNLINK_ID`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_unlink,
    // ERTS_SIG_Q_OP_UNLINK with ERTS_SIG_Q_TYPE_DIST_LINK), OTP-29.1.1.
    DistUnlink(Box<DistUnlinkOp>),
    /// A remote process acknowledges the receiver's unlink (`DOP_UNLINK_ID_ACK`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_unlink_ack,
    // ERTS_SIG_Q_OP_UNLINK_ACK with ERTS_SIG_Q_TYPE_DIST_LINK), OTP-29.1.1.
    DistUnlinkAck(Box<DistUnlinkOp>),
    /// `process_info/1,2` request for another process: the receiver answers `{Ref, Info}` to
    /// the sender. The request owns its signal header and trailing selectors.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_PROCESS_INFO), OTP-29.1.1.
    ProcessInfo(ProcessInfoRequest),
    /// `erts_internal:group_leader/3` request: the receiver sets its group leader and answers
    /// `{Ref, true}` to the sender.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_GROUP_LEADER), OTP-29.1.1.
    GroupLeader(GroupLeaderRequest),
    /// `ErtsPersistMonMsg` attached to an `ERTS_MON_TYPE_NODES` or `ERTS_MON_TYPE_TIME_OFFSET`
    /// signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_persistent_monitor_msg).
    PersistentMonitorMessage {
        kind: u32,
        key: arinsal_term::Term,
        message: arinsal_term::Term,
    },
    /// `erts_proc_sig_send_rpc_request`: the receiver runs `func(arg)` and answers
    /// `{Ref, Result}` to the sender when a reply was asked for.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_RPC), OTP-29.1.1.
    Rpc(ProcSigRpc),
    /// Acknowledgement for the link protocol's unlink operation.
    UnlinkAckSignal { from: arinsal_term::Term, id: u64 },
    /// Monitor request carrying its target half as the signal node.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor), OTP-29.1.1.
    Monitor {
        half: crate::proc_create::ProcessMonitor,
    },
    /// The prepared reply and request data are in the signal's inline heap fragment.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_sync_suspend), OTP-29.1.1.
    SyncSuspend,
    /// An immediate DOWN carried by the target half of the monitor.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down), OTP-29.1.1.
    MonitorDownHalf {
        half: crate::proc_create::ProcessMonitor,
        reason: arinsal_term::Term,
    },
    /// A remote process demonitors the receiver (`DOP_DEMONITOR_P`): the reference of the
    /// target half in the receiver's monitor tree.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_demonitor,
    // ERTS_SIG_Q_TYPE_DIST_PROC_DEMONITOR), OTP-29.1.1.
    DistDemonitor(arinsal_term::Term),
    /// Demonitor request carrying its origin half, as erts queues the `ErtsMonitor` node.
    DemonitorOrigin(crate::proc_create::ProcessMonitor),
    /// Ask a process to copy terms from a retiring literal area.
    /// Boxed: the request is rare and would otherwise widen every queued event.
    LiteralAreaCopy(Box<LiteralAreaCopyRequest>),
    /// `ERTS_SIG_Q_OP_ADJ_MSGQ / ERTS_SIG_Q_TYPE_OFF_HEAP` and its yield markers.
    MoveMsgqOffHeap(Option<YieldAdjMsgQOwner>),
    /// Execute the process-signal blocking callback on the target process.
    ProcSigBlock(i64),
    /// A prepared NIF select message with `ErtsNifSelectSignalData` in its fragment.
    NifSelect,
    /// `ERTS_SIG_Q_OP_FLUSH`: a non-message marker the process inserts in its own outer
    /// queue so `handle_incoming` stops once every signal that preceded it is handled.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3533-3538 (`ERTS_SIG_Q_OP_FLUSH`),
    // OTP-29.1.1.
    Flush,
}

/// The fields of [`Signal::DistUnlink`] and [`Signal::DistUnlinkAck`] (`ErtsSigDistUnlinkOp`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DistUnlinkOp {
    /// `nodename`: the node the operation arrived from.
    pub nodename: u32,
    /// `connection_id` of the connection it arrived on.
    pub connection_id: u32,
    /// `local`.
    pub local: Pid,
    /// `remote`.
    pub remote: arinsal_term::raw::InlineExternalPid,
    /// `id`.
    pub id: u64,
}
/// The fields of [`Signal::LiteralAreaCopy`] (`ErtsCLAData`), kept after the words of the
/// signal's combined heap fragment, which holds the request id.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (ErtsCLAData,
// erts_proc_sig_send_cla_request), OTP-29.1.1.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiteralAreaCopyRequest {
    /// `ErtsCLAData.request_id`, in the signal's heap fragment.
    pub request_id: arinsal_term::Term,
    /// `ErtsCLAData.requester`.
    pub requester: Pid,
    /// `ErtsCLAData.yield`, allocated only after a normal signal-handler yield.
    pub yield_data: Option<YieldAdjMsgQOwner>,
}

/// The value of one signal node: the signal its tag names, with the data erts keeps in the
/// signal's specific structure (`ErtsSigDistProcDemonitor`, `ErtsCLAData`, ...). A message
/// node has no value: it is built in its node after [`erts_alloc_message`]. The sender
/// (`Eterm from` of the erts signal or message: a pid, a port id, `am_system` or
/// `am_undefined`, erl_message.c erts_queue_message) and the kind (`ErtsSignalCommon.tag`)
/// are in the node header, not here.
pub struct Event {
    /// The typed control signal.
    pub payload: Signal,
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_incoming), OTP-29.1.1.
impl monitor_link::HalfSignal<crate::proc_create::MonitorInfo, crate::proc_create::OriginMonitor>
    for Event
{
    fn from_half(half: crate::proc_create::ProcessMonitor, down: bool) -> Self {
        let signal = if down {
            let reason = half.view().other();
            Signal::MonitorDownHalf { half, reason }
        } else if half.view().is_target() {
            Signal::Monitor { half }
        } else {
            Signal::DemonitorOrigin(half)
        };
        Self { payload: signal }
    }

    fn from_link_signal(header: std::ptr::NonNull<u8>) -> Self {
        let link = monitor_link::Link::from_signal_header(header);
        if link.view().kind() == monitor_link::node_type::LINK_DIST_PROC {
            let deleted = link.dist_delete_other();
            link.release_external(deleted);
        }
        Self {
            payload: Signal::Link,
        }
    }

    fn from_unlink_signal(from: arinsal_term::Term, id: u64, ack: bool) -> Self {
        let signal = if ack {
            Signal::UnlinkAckSignal { from, id }
        } else {
            Signal::Unlink { from, id }
        };
        Self { payload: signal }
    }
}

impl Signal {
    /// The tag word of the signal node that carries this signal (`ERTS_PROC_SIG_MAKE_TAG`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_PROC_SIG_MAKE_TAG), OTP-29.1.1.
    #[inline]
    pub fn signal_tag(&self) -> usize {
        let (op, ty) = self.op_type();
        arinsal_term::message::sigtag::make_tag(op, ty, 0)
    }

    /// `(ERTS_SIG_Q_OP_*, ERTS_SIG_Q_TYPE_*)` of this signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_Q_OP_*, ERTS_SIG_Q_TYPE_*),
    // OTP-29.1.1. Signals with no erts counterpart (`Alias`, `Unalias`, `ProcSigBlock`) take the
    // closest operation.
    pub fn op_type(&self) -> (u32, u32) {
        use arinsal_term::message::sigtag::*;
        match self {
            Self::Link => (OP_LINK, TYPE_LNK_PROC),
            Self::TraceChangeState(_) => (OP_TRACE_CHANGE_STATE, TYPE_ADJUST_TRACE_INFO),
            Self::Unlink { from, .. } => (
                OP_UNLINK,
                if from.is_port() {
                    TYPE_LNK_PORT
                } else {
                    TYPE_LNK_PROC
                },
            ),
            Self::DistUnlink(_) => (OP_UNLINK, TYPE_DIST_LINK),
            Self::UnlinkAckSignal { from, .. } => (
                OP_UNLINK_ACK,
                if from.is_port() {
                    TYPE_LNK_PORT
                } else {
                    TYPE_LNK_PROC
                },
            ),
            Self::DistUnlinkAck(_) => (OP_UNLINK_ACK, TYPE_DIST_LINK),
            Self::Rpc(_) | Self::ProcSigBlock(_) => (OP_RPC, TYPE_UNDEFINED),
            Self::ProcessInfo(_) => (OP_PROCESS_INFO, TYPE_UNDEFINED),
            Self::GroupLeader(_) => (OP_GROUP_LEADER, TYPE_UNDEFINED),
            Self::PersistentMonitorMessage { kind, .. } => (OP_PERSISTENT_MON_MSG, *kind),
            // erl_proc_sig_queue.c (erts_proc_sig_send_monitor, erts_proc_sig_send_demonitor,
            // erts_proc_sig_send_monitor_down): the signal type is the monitor's own
            // `ERTS_ML_GET_TYPE(mon)`, so only an ERTS_MON_TYPE_PROC monitor can be held as
            // esdp->pending_signal.
            Self::Monitor { half } => (OP_MONITOR, half.view().kind()),
            Self::DemonitorOrigin(half) => (OP_DEMONITOR, half.view().kind()),
            Self::DistDemonitor(_) => (OP_DEMONITOR, TYPE_DIST_PROC_DEMONITOR),
            Self::MonitorDownHalf { half, .. } => (OP_MONITOR_DOWN, half.view().kind()),
            Self::SyncSuspend => (OP_SYNC_SUSPEND, TYPE_UNDEFINED),
            Self::LiteralAreaCopy(_) => (OP_ADJ_MSGQ, TYPE_CLA),
            Self::MoveMsgqOffHeap(_) => (OP_ADJ_MSGQ, TYPE_OFF_HEAP),
            Self::NifSelect => (OP_NIF_SELECT, TYPE_UNDEFINED),
            Self::Flush => (OP_FLUSH, TYPE_UNDEFINED),
        }
    }
}
/// The ordinary node of `signal`, with an inline heap fragment of `words`
/// (`erts_alloc_message(sz, &hp)` of a signal of its tag).
pub fn plain_event_node_with_fragment(signal: Signal, words: usize) -> OwnedSignal<Event> {
    OwnedSignal::with_heap_fragment(signal.signal_tag(), Event { payload: signal }, words)
}
/// The signal node of tag `tag` whose value is `signal`, with an inline heap fragment of
/// `words`: a prepared signal builds its message there.
pub fn signal_event_node_with_fragment(
    tag: usize,
    signal: Signal,
    words: usize,
) -> OwnedSignal<Event> {
    OwnedSignal::with_heap_fragment(tag, Event { payload: signal }, words)
}

/// The ordinary (allocated, value-carrying) node of `signal`.
pub fn plain_event_node(signal: Signal) -> OwnedSignal<Event> {
    plain_event_node_with_fragment(signal, 0)
}

// Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_IS_MSG: messages, including
// timer timeouts, versus non-message signals), OTP-29.1.1.
impl InSignal for Event {
    fn tag(&self) -> usize {
        self.payload.signal_tag()
    }

    fn into_node(self) -> OwnedSignal<Self> {
        plain_event_node(self.payload)
    }
}

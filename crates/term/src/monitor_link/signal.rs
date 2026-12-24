//! Monitor halves, links and unlink operations as signals in transit.
//!
//! Port of erts/emulator/beam/erl_proc_sig_queue.c and erl_proc_sig_queue.h (monitor, demonitor,
//! monitor-down, link and unlink signals, `ErtsSigUnlinkOp`), OTP-29.1.1.

use super::{
    ContainedNode, Link, LinkRef, MonLnkNode, Monitor, MonitorData, MonitorDataPart, MonitorRef,
    NodeHandle, NodePtr, raw,
};
use arinsal_term::Term;
use arinsal_term::message::{OwnedSignal, sigtag};
use std::marker::PhantomData;
use std::ptr::NonNull;

/// A signal value that a monitor half in transit stands for. The target half is the monitor
/// signal, the origin half the demonitor signal; both are made when the receiver takes them
/// out of its queue (erl_proc_sig_queue.c, handle_incoming reads the `ErtsMonitor` itself).
pub trait HalfSignal<I: MonitorDataPart, O: MonitorDataPart, S = ()>:
    arinsal_term::message::SignalHost + Sized
{
    /// The signal of `data`'s `target` or origin half, which owns the in-flight reference.
    fn from_half(half: Monitor<I, O, S>, down: bool) -> Self;

    /// Value made when a link allocation's signal header is taken for disposal.
    fn from_link_signal(header: NonNull<u8>) -> Self;

    /// Value made when a queued unlink operation is materialised for disposal.
    fn from_unlink_signal(from: Term, id: u64, ack: bool) -> Self;
}

/// `ErtsSigUnlinkOp`: the node header, the endpoint sending this operation, and its id.
// Port of erts/emulator/beam/erl_proc_sig_queue.h (ErtsNonMsgSignal, ErtsSigUnlinkOp), OTP-29.1.1.
#[repr(C)]
pub(super) struct UnlinkOpData {
    pub(super) header:
        [usize; arinsal_term::message::NODE_HEADER_BYTES / std::mem::size_of::<usize>()],
    pub(super) from: Term,
    pub(super) id: u64,
}

/// Unique owner of a `SIG_DATA` unlink operation while it is outside a signal queue: the
/// `ErtsSigUnlinkOp *` itself, freed with `erts_free(ERTS_ALC_T_SIG_DATA, sulnk)`.
pub struct UnlinkOp {
    pub(super) op: NonNull<UnlinkOpData>,
}

pub(super) const UNLINK_OP_WORDS: usize =
    std::mem::size_of::<UnlinkOpData>().div_ceil(std::mem::size_of::<u64>());
const _: () = assert!(std::mem::size_of::<UnlinkOpData>() == 6 * std::mem::size_of::<u64>());

impl UnlinkOp {
    /// Allocate the unlink operation before sending it to the other link endpoint.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c
    // (erts_proc_sig_make_unlink_op), OTP-29.1.1.
    pub fn new(from: Term, id: u64) -> Self {
        Self {
            op: raw::make_unlink_op(from, id),
        }
    }

    /// Take an unlink operation from its popped queue node and its decoded tag.
    pub fn take_signal<S: arinsal_term::message::SignalHost>(
        signal: OwnedSignal<S>,
        tag: usize,
    ) -> Option<(Self, Term, u64, bool)> {
        let ack = match sigtag::op(tag) {
            sigtag::OP_UNLINK if sigtag::is_host(tag) => false,
            sigtag::OP_UNLINK_ACK if sigtag::is_host(tag) => true,
            _ => return None,
        };
        let op = Self {
            op: signal.into_raw().cast(),
        };
        let (from, id) = op.fields();
        Some((op, from, id, ack))
    }

    /// Forward the same operation allocation as the unlink acknowledgement.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_unlink_ack), OTP-29.1.1.
    pub fn into_ack_signal<I: MonitorDataPart, O: MonitorDataPart, S>(
        mut self,
        from: Term,
    ) -> OwnedSignal<S>
    where
        S: HalfSignal<I, O>,
    {
        self.set_from(from);
        self.into_signal::<I, O, S>(true)
    }

    /// Queue the same allocation as the unlink request or acknowledgment.
    pub fn into_signal<I: MonitorDataPart, O: MonitorDataPart, S>(self, ack: bool) -> OwnedSignal<S>
    where
        S: HalfSignal<I, O>,
    {
        let (from, _) = self.fields();
        let header = self.op.cast::<u8>();
        std::mem::forget(self);
        let op = if ack {
            sigtag::OP_UNLINK_ACK
        } else {
            sigtag::OP_UNLINK
        };
        let ty = if from.is_port() {
            sigtag::TYPE_LNK_PORT
        } else {
            sigtag::TYPE_LNK_PROC
        };
        OwnedSignal::host_node(header, sigtag::make_tag(op, ty, 0))
    }

    /// `sizeof(ErtsSigUnlinkOp)`.
    pub const SIGNAL_BYTES: usize = std::mem::size_of::<UnlinkOpData>();

    /// Sending endpoint and id of the unlink operation.
    pub fn fields(&self) -> (Term, u64) {
        raw::unlink_fields(self.op)
    }

    /// Set the sending endpoint when forwarding the operation as an acknowledgment.
    pub fn set_from(&mut self, from: Term) {
        raw::set_unlink_from(self.op, from);
    }
}

impl Drop for UnlinkOp {
    /// `erts_proc_sig_destroy_unlink_op(sulnk)`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_destroy_unlink_op),
    // OTP-29.1.1.
    fn drop(&mut self) {
        arinsal_alloc::typed::erts_free(
            arinsal_alloc::typed::ErtsAlcType::SIG_DATA,
            self.op.cast(),
        );
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> MonitorData<I, O, S> {
    pub(super) fn from_node<'a>(node: NodePtr) -> &'a Self {
        raw::monitor_data(node)
    }

    /// Queue the monitor half itself as its signal node, as `erts_proc_sig_send_monitor` and
    /// `erts_proc_sig_send_demonitor` do: `ERTS_SIG_Q_OP_MONITOR` for a target half,
    /// `ERTS_SIG_Q_OP_DEMONITOR` for an origin half.
    #[inline]
    pub fn half_signal<H>(this: Monitor<I, O, S>) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        let op = if this.view().is_target() {
            sigtag::OP_MONITOR
        } else {
            sigtag::OP_DEMONITOR
        };
        Self::half_signal_with_tag(this, op, None)
    }

    /// Queue a monitor target half directly as `ERTS_SIG_Q_OP_MONITOR` (`erts_proc_sig_send_monitor`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:2954 (erts_proc_sig_send_monitor), OTP-29.1.1.
    #[inline]
    pub fn target_monitor_signal<H>(this: Monitor<I, O, S>) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        debug_assert!(this.view().is_target());
        Self::half_signal_with_tag(this, sigtag::OP_MONITOR, None)
    }

    /// Queue a monitor origin half directly as `ERTS_SIG_Q_OP_DEMONITOR` (`erts_proc_sig_send_demonitor`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:2930 (erts_proc_sig_send_demonitor), OTP-29.1.1.
    #[inline]
    pub fn origin_demonitor_signal<H>(
        this: Monitor<I, O, S>,
    ) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        debug_assert!(!this.view().is_target());
        Self::half_signal_with_tag(this, sigtag::OP_DEMONITOR, None)
    }

    /// Queue the target half as an immediate monitor-down signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down), OTP-29.1.1.
    #[inline]
    pub fn half_down_signal<H>(
        this: Monitor<I, O, S>,
        reason: Term,
    ) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        debug_assert!(this.view().is_target());
        debug_assert!(!reason.is_pointer());
        Self::half_signal_with_tag(this, sigtag::OP_MONITOR_DOWN, Some(reason))
    }

    /// The handle is the only owner of its half (erts: the `ErtsMonitor` is either in a tree,
    /// in a signal queue or being handled), so queueing it needs no state change on the data:
    /// its reference moves into the signal node.
    #[inline]
    fn half_signal_with_tag<H>(
        this: Monitor<I, O, S>,
        op: u32,
        down_reason: Option<Term>,
    ) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        if let Some(reason) = down_reason {
            raw::set_other(this.node, reason);
        }
        let kind = this.view().kind();
        let node = this.into_node();
        let header = node.cast::<u8>();
        arinsal_term::message::OwnedSignal::host_node(header, sigtag::make_tag(op, kind, 0))
    }

    /// `erts_link_size((ErtsLink *) sig)` for a link type, else `erts_monitor_size((ErtsMonitor
    /// *) sig)`: the half queued as its own signal node `header`, read in place.
    ///
    /// Contract: `header` is a queued host node of a link or monitor half of this type, not
    /// taken out while the call runs.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_signal_size), OTP-29.1.1.
    pub fn host_signal_size(tag: usize, header: NonNull<u8>) -> usize {
        let node = header.cast::<MonLnkNode>();
        match sigtag::ty(tag) {
            sigtag::TYPE_LNK_PROC | sigtag::TYPE_LNK_PORT | sigtag::TYPE_LNK_DIST_PROC => LinkRef {
                node,
                _link: PhantomData,
            }
            .size(),
            _ => MonitorRef::<I, O, S> {
                node,
                _monitor: PhantomData,
            }
            .size(),
        }
    }

    /// Queue a link half as its link signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_link), OTP-29.1.1.
    pub fn link_signal<H>(link: Link) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        let tag = sigtag::make_tag(sigtag::OP_LINK, link.view().kind(), 0);
        arinsal_term::message::OwnedSignal::host_node(link.into_signal_header(), tag)
    }

    /// Take a queued monitor or demonitor half back from its intrusive signal node.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming), OTP-29.1.1.
    #[inline]
    pub fn take_signal_half<H>(signal: arinsal_term::message::OwnedSignal<H>) -> Monitor<I, O, S>
    where
        H: HalfSignal<I, O, S>,
    {
        // Monitor insertion writes the overlay links. Demonitor releases the origin
        // without inserting it into a container.
        Monitor::from_node(ContainedNode {
            node: signal.into_raw().cast(),
            _handle: PhantomData,
        })
    }
}

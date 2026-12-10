//! Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

use super::*;
use crate::{SigCont, SigContRef, psflg};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::message::NODE_HEADER_BYTES;
use std::mem::{MaybeUninit, size_of};
use std::ptr::NonNull;

pub(super) const OREF_WORDS: usize = 3;

// Port of erts/emulator/beam/erl_proc_sig_queue.c:212 (ErtsProcSigRPC), OTP-29.1.1.
#[repr(C)]
struct ErtsProcSigRPC {
    common: [MaybeUninit<usize>; NODE_HEADER_BYTES / size_of::<usize>()],
    requester: Term,
    func: RpcFunc,
    arg: Option<Box<RpcArg>>,
    reference: Term,
    oref_thing: [MaybeUninit<u64>; OREF_WORDS],
}

const _: () = assert!(size_of::<ErtsProcSigRPC>() == 88);

/// Owns the `ErtsProcSigRPC` allocation, whose header is also the queue node.
#[derive(Debug, PartialEq, Eq)]
pub struct ProcSigRpc(NonNull<ErtsProcSigRPC>);

// SAFETY: the owner moves with the signal and its argument, which is Send.
unsafe impl Send for ProcSigRpc {}

impl ProcSigRpc {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3378 (erts_proc_sig_send_rpc_request_prio), OTP-29.1.1.
    pub(super) fn new(requester: Term, func: RpcFunc, arg: Option<RpcArg>) -> Self {
        let bytes = size_of::<ErtsProcSigRPC>();
        let block = erts_alloc_fnf(ErtsAlcType::SIG_DATA, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::SIG_DATA, bytes))
            .cast::<ErtsProcSigRPC>();
        // SAFETY: this is a fresh, aligned SIG_DATA allocation of the specified size.
        unsafe {
            block.as_ptr().write(ErtsProcSigRPC {
                common: [MaybeUninit::uninit(); NODE_HEADER_BYTES / size_of::<usize>()],
                requester,
                func,
                arg: arg.map(Box::new),
                reference: Term::atom(arinsal_term::atoms::OK),
                oref_thing: [MaybeUninit::uninit(); OREF_WORDS],
            });
        }
        Self(block)
    }

    // Port of erl_proc_sig_queue.c (erts_proc_sig_send_rpc_request_prio), OTP-29.1.1.
    pub(super) fn prepare_reply(&mut self, c_p: *mut Process) -> Term {
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:3401
        // (erts_proc_sig_send_rpc_request_prio), OTP-29.1.1.
        let mut cp = crate::CP::bif_p(c_p.cast());
        let reference = crate::natives::erl_bif_unique::erts_make_ref(&mut cp);
        self.set_reference(reference);
        crate::proc_create::raw::fetch_signals(&mut cp);
        cp.msgq_set_save_end();
        reference
    }

    fn set_reference(&mut self, reference: Term) {
        // SAFETY: the sender owns both the new ordinary reference and the unpublished block.
        unsafe {
            let rpc = self.0.as_mut();
            let words = rpc.oref_thing.as_mut_ptr().cast::<u64>();
            words.copy_from_nonoverlapping(reference.raw_ptr(), OREF_WORDS);
            rpc.reference = Term::from_raw_bits(words as u64 | (reference.tagged_word() & 7));
        }
    }

    pub(in crate::process) fn into_signal(self) -> MessageNode {
        let header = self.0.cast();
        std::mem::forget(self);
        MessageNode::host_node(
            header,
            sigtag::make_tag(sigtag::OP_RPC, sigtag::TYPE_UNDEFINED, 0),
        )
    }

    /// Recover the signal block from its queue header.
    ///
    /// # Safety
    /// `header` must belong to a removed RPC host node whose ownership has not been taken.
    pub(crate) unsafe fn take_host(header: NonNull<u8>) -> Self {
        Self(header.cast())
    }

    /// `sizeof(ErtsProcSigRPC)`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_signal_size,
    // ERTS_SIG_Q_OP_RPC), OTP-29.1.1.
    pub(crate) const SIGNAL_BYTES: usize = size_of::<ErtsProcSigRPC>();

    fn fields(&self) -> &ErtsProcSigRPC {
        // SAFETY: owning the signal keeps its initialized fields live.
        unsafe { self.0.as_ref() }
    }

    pub(super) fn take_arg(&mut self) -> Option<RpcArg> {
        // SAFETY: the receiver or the rejected sender exclusively owns this block.
        unsafe { self.0.as_mut().arg.take() }.map(|arg| *arg)
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3585 (handle_rpc), OTP-29.1.1.
    pub(super) fn run(
        &mut self,
        c_p: *mut Process,
        reds: &mut i32,
        bp: &mut Option<arinsal_term::message::MessageHeapBlock>,
    ) -> Term {
        let func = self.fields().func;
        func(c_p, self.take_arg(), Some(reds), Some(bp))
    }

    pub(super) fn requester(&self) -> Option<Pid> {
        Pid::from_term(self.fields().requester)
    }

    pub(super) fn reply(&self, heap: &mut impl arinsal_term::HeapAlloc, result: Term) -> Term {
        let rpc = self.fields();
        let words = heap.alloc_halloc(OREF_WORDS);
        // SAFETY: a reply is built only when the inline ordinary reference is initialized.
        // The new reservation is disjoint and large enough for the reference.
        let reference = unsafe {
            words.copy_from_nonoverlapping(rpc.oref_thing.as_ptr().cast::<u64>(), OREF_WORDS);
            Term::from_raw_bits(words as u64 | (rpc.reference.tagged_word() & 7))
        };
        TermBuilder::new(heap).tuple2(reference, result)
    }
}

impl Drop for ProcSigRpc {
    fn drop(&mut self) {
        // SAFETY: the owner drops the initialized argument field and releases the block once.
        unsafe { self.0.as_ptr().drop_in_place() };
        erts_free(ErtsAlcType::SIG_DATA, self.0.cast());
    }
}

pub(super) fn restore_rpc_save(c_p: *mut Process) {
    // The caller holds MAIN and the failed RPC was not queued.
    crate::CP::bif_p(c_p.cast()).msgq_set_save_first();
}

/// Handle incoming signals for a dirty process with the signal handler's reductions.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8947-8953
// (erts_internal_dirty_process_handle_signals_1), OTP-29.1.1.
pub(crate) fn handle_dirty_signals(target: &mut CP<'_>, mut state: u32, reds: &mut i32) -> bool {
    let max_reds = *reds;
    let gc = target.set_gc_enabled(false);
    let done = crate::proc_create::raw::handle_incoming(
        target.as_ptr(),
        &mut state,
        reds,
        max_reds,
        false,
    );
    target.set_gc_enabled(gc);
    done || state & psflg::EXITING != 0
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (accesses to p->sig_qs.cont), OTP-29.1.1.
#[inline(always)]
unsafe fn sig_cont<'a>(c_p: *mut Process) -> SigCont<'a, Event> {
    // SAFETY: the caller holds MAIN and uses the projection only until the next process access.
    unsafe { SigCont::from_raw(&raw mut (*c_p).heap.abi.sig_qs) }
}

/// Dispatch the non-message middle queue of an exiting process under MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:7259-7473 (erts_proc_sig_handle_exit), OTP-29.1.1.
pub(crate) unsafe fn erts_proc_sig_handle_exit(
    c_p: *mut Process,
    esdp: &ErtsSchedulerData,
    reds: &mut i32,
    pectxt: &mut crate::proc_create::ErtsProcExitContext,
) -> bool {
    use crate::proc_create::ErtsProcExitContext;
    use arinsal_term::atoms::NOPROC;

    // SAFETY: the exit continuation holds MAIN. Each field projection ends before a callback
    // that can release MAIN, and the signal has already been unlinked at that point.
    unsafe {
        Process::destroy_prio_q_info_terminating(
            &mut (*c_p).heap.abi.sig_qs,
            &mut *crate::Process::psd_at(c_p),
        );
        let process = crate::CP::bif_p(c_p.cast()).proc_ptr();
        let noproc = Term::atom(NOPROC);
        let limit = *reds * SIG_REDS_CNT_FACTOR;
        // Nothing queued: done at the cost of one reduction, the queue state left as it is.
        if sig_cont(c_p).next_nm_sig().is_none() {
            *reds = 1;
            return true;
        }
        let mut cnt = 0;
        let mut yield_ = false;
        while cnt <= limit && !yield_ {
            let Some((_, signal)) = sig_cont(c_p).next_nm_sig() else {
                break;
            };
            let tag = MessageNode::tag_of(signal);
            let signal = sig_cont(c_p).remove_nm_sig(signal, None);
            cnt += 1;

            match sigtag::op(tag) {
                sigtag::OP_ADJ_MSGQ => {
                    match sigtag::ty(tag) {
                        sigtag::TYPE_CLA => {
                            crate::process::sig_queue::adj_msgq::handle_cla_exiting(
                                &mut MessageQueue::new(&mut (*c_p).heap.abi.sig_qs),
                                process.pid(),
                                signal,
                            )
                        }
                        sigtag::TYPE_OFF_HEAP => {
                            crate::process::sig_queue::adj_msgq::handle_move_msgq_off_heap_exiting(
                                &mut MessageQueue::new(&mut (*c_p).heap.abi.sig_qs),
                                signal,
                            )
                        }
                        _ => unreachable!("invalid adjust-message-queue signal type"),
                    }
                    continue;
                }
                // erl_proc_sig_queue.c:7339-7344: message-shaped signals are
                // `erts_cleanup_messages(sig)`.
                sigtag::OP_NIF_SELECT | sigtag::OP_PERSISTENT_MON_MSG | sigtag::OP_ALTACT_MSG => {
                    drop(signal);
                    continue;
                }
                sigtag::OP_RECV_MARK => {
                    Process::recv_marker_exit(&mut (*c_p).heap.abi.sig_qs.recv_mrk_blk, signal);
                    continue;
                }
                sigtag::OP_IS_ALIVE => {
                    crate::signals::alive_response(esdp, signal, false);
                    continue;
                }
                sigtag::OP_DIST_SPAWN_REPLY => {
                    cnt += crate::dist::handle_dist_spawn_reply_exiting(
                        &mut crate::CP::bif_p(c_p.cast()),
                        signal,
                        pectxt,
                    );
                    continue;
                }
                // erl_proc_sig_queue.c (erts_proc_sig_handle_exit): a GEN_EXIT signal is
                // `erts_cleanup_messages(sig)`.
                sigtag::OP_EXIT | sigtag::OP_EXIT_LINKED | sigtag::OP_MONITOR_DOWN
                    if sigtag::is_gen_exit(tag) =>
                {
                    drop(signal);
                    continue;
                }
                sigtag::OP_SYNC_SUSPEND if matches!(signal.payload, Signal::SyncSuspend) => {
                    sync_suspend_reply(c_p, signal, (*c_p).heap.abi.state.load(Ordering::Relaxed));
                    continue;
                }
                sigtag::OP_LINK if sigtag::is_host(tag) => {
                    let link =
                        crate::monitor_link::Link::from_signal_header(signal.into_raw().cast());
                    // erl_proc_sig_queue.c:7364 uses a local exit context with am_noproc.
                    Process::erts_proc_exit_handle_link(
                        link,
                        &mut ErtsProcExitContext::new(c_p, noproc),
                        -1,
                    );
                    continue;
                }
                // The in-flight unlink node becomes the acknowledgement, or is freed as-is.
                sigtag::OP_UNLINK | sigtag::OP_UNLINK_ACK if sigtag::is_host(tag) => {
                    let (op, from, _, ack) =
                        crate::monitor_link::UnlinkOp::take_signal(signal, tag)
                            .expect("host unlink node has an unlink operation");
                    if !ack {
                        Process::reply_unlink(&mut crate::CP::bif_p(c_p.cast()), from, op);
                    }
                    continue;
                }
                sigtag::OP_DEMONITOR if sigtag::is_host(tag) => {
                    drop(crate::proc_create::ProcessMonitorData::take_signal_half(
                        signal,
                    ));
                    continue;
                }
                _ => {}
            }

            match signal.into_value().payload {
                Signal::Monitor { half } => {
                    // The exit callback runs with noproc as its reason (erl_proc_sig_queue.c:7351).
                    Process::erts_proc_exit_handle_monitor(
                        half,
                        &mut ErtsProcExitContext::new(c_p, noproc),
                        -1,
                    );
                    cnt += 4;
                }
                Signal::DistLink(shared) => {
                    if let Some(link) = crate::dist::DistLinkHalf::take(&shared) {
                        Process::erts_proc_exit_handle_link(
                            link,
                            &mut ErtsProcExitContext::new(c_p, noproc),
                            -1,
                        );
                    }
                }
                Signal::DistUnlink(op) => crate::dist::reply_dist_unlink_ack(&op),
                Signal::ProcessInfo(request) => {
                    crate::signals::reply_request_failure(esdp, &process, &request);
                }
                Signal::GroupLeader(request) => {
                    crate::signals::handle_group_leader(
                        &mut crate::CP::bif_p(c_p.cast()),
                        esdp,
                        request,
                    );
                }
                Signal::Rpc(request) => {
                    cnt += handle_rpc(c_p, request, cnt, limit, &mut yield_);
                }
                Signal::Flush => {
                    let flags = &mut (*c_p).heap.abi.sig_qs.flags;
                    debug_assert!(*flags & crate::receive::FS_FLUSHING_SIGS != 0);
                    *flags |= crate::receive::FS_FLUSHED_SIGS;
                }
                _ => {}
            }
        }
        *reds = 1 + cnt / SIG_REDS_CNT_FACTOR;
        let done = sig_cont(c_p).finish_non_messages();
        if done {
            process.set_sig_q(false);
        }
        done
    }
}

/// Move the outer signal queue into the private queues under MAIN and MSGQ.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:1998 (erts_proc_sig_fetch),
// OTP-29.1.1.
#[inline(always)]
pub(crate) unsafe fn erts_proc_sig_fetch(
    c_p: *mut Process,
    input: &crate::Process,
    trace_flags: &std::sync::atomic::AtomicU32,
    queue: &mut crate::ErtsSignalInQueue,
) {
    // SAFETY: the caller holds MAIN, which covers `c_p->sig_qs.flags`.
    unsafe { (*c_p).heap.abi.sig_qs.flags &= !crate::receive::FS_NON_FETCH_CNT_MASK };
    let buffers = input.has_buffers();
    if buffers || !queue.is_empty() {
        // SAFETY: the caller holds this process's MAIN and MSGQ throughout the fetch.
        unsafe { erts_proc_sig_fetch__(c_p, input, trace_flags, queue, buffers) };
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:1332-1518 (erts_proc_sig_fetch__),
// OTP-29.1.1.
#[inline(never)]
unsafe fn erts_proc_sig_fetch__(
    c_p: *mut Process,
    input: &crate::Process,
    trace_flags: &std::sync::atomic::AtomicU32,
    queue: &mut crate::ErtsSignalInQueue,
    buffers: bool,
) {
    // SAFETY: the caller holds both MAIN and MSGQ for this process. The monitor sees the
    // new private length before the in-queue state bits are published.
    unsafe {
        let state = &(*c_p).heap.abi.state;
        if buffers {
            input.flush_buffers_locked(queue);
        }
        let (spliced, set) = if queue.is_empty() {
            if state.load(Ordering::Relaxed) & psflg::SIG_IN_Q == 0 {
                return;
            }
            (false, 0)
        } else {
            MessageQueue::new(&mut (*c_p).heap.abi.sig_qs).splice_fetched(queue, trace_flags)
        };
        if spliced {
            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                &mut *crate::Process::psd_at(c_p),
                &mut (*c_p).heap.abi.sig_qs,
                (*c_p)
                    .heap
                    .abi
                    .common
                    .id
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
        }
        let notify = input.publish_fetch(state, queue, buffers, set);
        crate::erts_schedule_sched_sig_notify(
            || {
                Pid::from_internal(crate::native_hooks::from_raw(
                    (*c_p)
                        .heap
                        .abi
                        .common
                        .id
                        .load(std::sync::atomic::Ordering::Relaxed),
                ))
            },
            notify,
        );
    }
}

/// Complete deferred suspend monitors before dirty schedule-out relinquishes MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5649-5687 (erts_proc_sig_handle_pending_suspend),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_handle_pending_suspend(current: &mut CP<'_>) {
    use crate::monitor_link::raw::pop_pending_suspend;
    use crate::proc_create::raw::{free_pending_suspend, pending_suspend};

    let c_p = current.as_ptr();
    // SAFETY: dirty schedule-out holds MAIN. Detach each list node before activating its
    // monitor or sending its reply so no borrow of the PSD survives either operation.
    unsafe {
        let Some(pending) =
            pending_suspend(&mut *crate::Process::psd_at(c_p)).map(std::ptr::from_mut)
        else {
            return;
        };
        let state = (*c_p).heap.abi.state.load(Ordering::Relaxed);
        while let Some(monitor) = pop_pending_suspend(&mut (*pending).mon) {
            if state & psflg::EXITING == 0 && monitor.in_table() {
                crate::suspend::activate(
                    &mut crate::CP::bif_p(c_p.cast()),
                    monitor.view().suspend_state(),
                );
            }
        }
        let state = (*c_p).heap.abi.state.load(Ordering::Relaxed);
        while let Some(node) = crate::OwnedSignal::pop_pending(&mut (*pending).sync) {
            sync_suspend_reply(c_p, node, state);
        }
        free_pending_suspend(&mut *crate::Process::psd_at(c_p));
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:5480 (sync_suspend_reply), OTP-29.1.1.
unsafe fn sync_suspend_reply(c_p: *mut Process, node: MessageNode, state: u32) {
    // SAFETY: the live target holds MAIN for the pending request.
    let sender = unsafe {
        (*c_p)
            .heap
            .abi
            .common
            .id
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let (requester, reply) =
        crate::suspend::sync_reply_node(node, crate::native_hooks::from_raw(sender), state);
    let scheduler = crate::erl_process::erts_scheduler();
    match scheduler.send_node(requester, reply) {
        Ok(()) | Err(crate::Error::NoProcess) => {}
        Err(error) => panic!("a suspend reply has no send error except NoProcess: {error}"),
    }
}

/// Dispatch the nonempty middle queue of a live process under MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:6229-7178 (erts_proc_sig_handle_incoming),
// OTP-29.1.1. Kept in the prologue's frame.
#[inline(always)]
pub(crate) unsafe fn handle_cont_signals(
    c_p: *mut Process,
    statep: &mut u32,
    reds: &mut i32,
    limit_in: i32,
    max_reds: i32,
) -> bool {
    // SAFETY: the caller holds MAIN and owns all projected fields. Each queue projection
    // ends before running any signal handler, which can read or change those fields itself.
    unsafe {
        let probe = crate::CP::bif_p(c_p.cast()).proc_ptr();
        let mut limit = limit_in * SIG_REDS_CNT_FACTOR;
        let mut abs_lim = SIG_REDS_CNT_FACTOR * max_reds;
        if limit > abs_lim {
            limit = abs_lim;
        }
        let cont = sig_cont(c_p).first_field();
        let mut tracing =
            crate::trace::is_traced_word(probe.erts_trace_flags(), crate::trace::RECEIVE)
                .then_some(cont);
        let mut cnt = 0_i32;
        let mut yield_ = false;
        let mut save_in_msgq = true;
        let mut delayed = crate::SavedNMSignals::default();
        loop {
            if let Some(cursor) = &mut tracing
                && crate::CP::bif_p(c_p.cast()).handle_msg_tracing(cursor)
            {
                yield_ = true;
                break;
            }
            let Some((mut next, signal, tag)) = sig_cont(c_p).account_next_nm_sig() else {
                break;
            };
            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                &mut *crate::Process::psd_at(c_p),
                &mut (*c_p).heap.abi.sig_qs,
                (*c_p)
                    .heap
                    .abi
                    .common
                    .id
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
            let op = sigtag::op(tag);
            let cost = match op {
                sigtag::OP_ADJ_MSGQ => {
                    let min_adj_limit = SIG_REDS_CNT_FACTOR * crate::process::CONTEXT_REDS / 6;
                    let entries = &MessageQueue::new(&mut (*c_p).heap.abi.sig_qs);
                    let adj_limit = if entries
                        .next_of(next)
                        .and_then(|field| entries.tag_at(field))
                        .is_some()
                    {
                        min_adj_limit
                    } else {
                        (limit - cnt).max(min_adj_limit)
                    };
                    let adj_cnt = match sigtag::ty(tag) {
                        sigtag::TYPE_CLA => crate::process::sig_queue::adj_msgq::handle_cla(
                            &mut crate::CP::bif_p(c_p.cast()),
                            next,
                            signal,
                            adj_limit,
                            &mut delayed,
                        ),
                        sigtag::TYPE_OFF_HEAP => {
                            crate::process::sig_queue::adj_msgq::handle_move_msgq_off_heap(
                                &mut MessageQueue::new(&mut (*c_p).heap.abi.sig_qs),
                                &(*c_p).heap.abi.state,
                                next,
                                signal,
                                adj_limit,
                                &mut delayed,
                            )
                        }
                        _ => unreachable!("invalid adjust-message-queue signal type"),
                    };
                    limit += adj_cnt;
                    abs_lim = abs_lim.max(limit);
                    adj_cnt
                }
                sigtag::OP_RECV_MARK => {
                    save_in_msgq &= !Process::handle_recv_marker(
                        &mut MessageQueue::new(&mut (*c_p).heap.abi.sig_qs),
                        next,
                        signal,
                    );
                    0
                }
                sigtag::OP_PROCESS_INFO => {
                    // SAFETY: this live node is the ErtsProcessInfoSig selected by its tag.
                    let flags = crate::ProcessInfoRequest::queued_flags(signal);
                    if flags & crate::natives::proc::ERTS_PI_FLAG_NEED_MSGQ != 0 {
                        sig_cont(c_p).splice_to_inner(None);
                        if tracing == Some(next) {
                            tracing = Some(cont);
                        }
                        next = cont;
                    }
                    if MessageNode::specific_of(signal).is_null() {
                        probe.set_sig_q(false);
                    }
                    let event = sig_cont(c_p).remove_nm_sig(signal, None).into_value();
                    // The dispatch at erl_proc_sig_queue.c:6796 charges the base iteration.
                    crate::proc_create::raw::with_proc_sched_data(c_p, |esdp| {
                        crate::CP::bif_p(c_p.cast()).handle_signal(
                            esdp,
                            event.payload,
                            next,
                            tracing.is_some(),
                        );
                    });
                    0
                }
                sigtag::OP_UNLINK | sigtag::OP_UNLINK_ACK if sigtag::is_host(tag) => {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let (unlink_op, from, id, ack) =
                        crate::monitor_link::UnlinkOp::take_signal(node, tag)
                            .expect("host unlink node has an unlink operation");
                    if ack {
                        // erl_proc_sig_queue.c:6733 (ERTS_SIG_Q_OP_UNLINK_ACK): release the
                        // matching link before destroying the unlink operation.
                        let cost = Process::handle_unlink_ack_signal(
                            &mut *Process::links_at(c_p),
                            from,
                            id,
                        );
                        drop(unlink_op);
                        cost
                    } else {
                        // erl_proc_sig_queue.c:6697-6724 (ERTS_SIG_Q_OP_UNLINK).
                        let removed = (*Process::links_at(c_p)).delete_if(from, |mut link| {
                            if link.view().unlinking() != 0 {
                                return false;
                            }
                            if link.view().is_priority() {
                                link.set_priority(false);
                                Process::prio_item_deleted(
                                    &mut (*c_p).heap.abi.sig_qs,
                                    &mut *crate::Process::psd_at(c_p),
                                    crate::receive::PrioItemType::Link,
                                );
                            }
                            if crate::trace::is_traced_word(
                                probe.erts_trace_flags(),
                                crate::trace::PROCS,
                            ) {
                                crate::trace::trace_proc(
                                    probe.process(),
                                    arinsal_term::atoms::GETTING_UNLINKED,
                                    &[from],
                                );
                            }
                            true
                        });
                        let cost = if removed.is_some() { 4 } else { 0 };
                        drop(removed);
                        Process::reply_unlink(&mut crate::CP::bif_p(c_p.cast()), from, unlink_op);
                        cost
                    }
                }
                sigtag::OP_LINK if sigtag::is_host(tag) => {
                    // ERTS_SIG_Q_OP_LINK: insert the same allocation that arrived as the signal.
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let link =
                        crate::monitor_link::Link::from_signal_header(node.into_raw().cast());
                    // The pid or the port the link is to.
                    let from = link.view().other();
                    if let Err(duplicate) = (*Process::links_at(c_p)).lookup_insert(link) {
                        drop(duplicate);
                    } else if crate::trace::is_traced_word(
                        probe.erts_trace_flags(),
                        crate::trace::PROCS,
                    ) {
                        crate::trace::trace_proc(
                            probe.process(),
                            arinsal_term::atoms::GETTING_LINKED,
                            &[from],
                        );
                    }
                    0
                }
                // erl_proc_sig_queue.c:6544-6631: the selected ErtsMonitor is the signal.
                sigtag::OP_MONITOR if sigtag::is_host(tag) => {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let target = crate::proc_create::ProcessMonitorData::take_signal_half(node);
                    if sigtag::ty(tag) == sigtag::TYPE_MON_SUSPEND {
                        let monitor = target.suspend_monitor();
                        (*Process::lt_monitors_at(c_p)).insert(target);
                        crate::CP::bif_p(c_p.cast()).handle_suspend(monitor, &mut yield_);
                        if yield_ {
                            cnt += 3;
                            break;
                        }
                    } else {
                        Process::insert_target_process_monitor_half(
                            &mut *Process::monitors_at(c_p),
                            &mut *Process::lt_monitors_at(c_p),
                            target,
                        );
                    }
                    2
                }
                sigtag::OP_DEMONITOR if sigtag::is_host(tag) => {
                    let kind = sigtag::ty(tag);
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let origin = crate::proc_create::ProcessMonitorData::take_signal_half(node);
                    if kind == sigtag::TYPE_MON_SUSPEND {
                        if let Some(target) =
                            (*Process::lt_monitors_at(c_p)).remove_target_of(&origin)
                        {
                            crate::suspend::release(
                                &mut crate::CP::bif_p(c_p.cast()),
                                target.view().suspend_state(),
                            );
                            crate::proc_create::ProcessMonitor::release_both(origin, target);
                            2
                        } else {
                            1
                        }
                    } else {
                        Process::remove_demonitored_target_half(
                            &mut *Process::monitors_at(c_p),
                            &mut *Process::lt_monitors_at(c_p),
                            origin,
                            kind,
                        )
                    }
                }
                sigtag::OP_MONITOR_DOWN
                    if sigtag::is_host(tag) && sigtag::ty(tag) == sigtag::TYPE_MON_SUSPEND =>
                {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let target = crate::proc_create::ProcessMonitorData::take_signal_half(node);
                    crate::suspend::suspendee_down(&mut *Process::monitors_at(c_p), target);
                    2
                }
                sigtag::OP_SYNC_SUSPEND
                    if matches!(
                        MessageNode::value_of(signal).map(|event| &event.payload),
                        Some(Signal::SyncSuspend)
                    ) =>
                {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    if let Some(pending) =
                        crate::proc_create::raw::pending_suspend(&mut *crate::Process::psd_at(c_p))
                    {
                        node.push_pending(&mut pending.sync);
                    } else {
                        sync_suspend_reply(
                            c_p,
                            node,
                            (*c_p).heap.abi.state.load(Ordering::Relaxed),
                        );
                    }
                    2
                }
                sigtag::OP_DEMONITOR if sigtag::ty(tag) == sigtag::TYPE_DIST_PROC_DEMONITOR => {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let Signal::DistDemonitor(reference) = &node.payload else {
                        unreachable!("distributed demonitor signal");
                    };
                    1 + 2 * i32::from(crate::dist::handle_dist_demonitor(
                        &mut *Process::monitors_at(c_p),
                        *reference,
                    ))
                }
                sigtag::OP_FLUSH => {
                    // erl_proc_sig_queue.c:6853-6865: set FS_FLUSHED_SIGS and go to stop.
                    drop(sig_cont(c_p).remove_nm_sig(signal, None));
                    let qs = &mut (*c_p).heap.abi.sig_qs;
                    debug_assert!(qs.flags & crate::receive::FS_FLUSHING_SIGS != 0);
                    qs.flags |= crate::receive::FS_FLUSHED_SIGS;
                    break;
                }
                sigtag::OP_IS_ALIVE => {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    crate::proc_create::raw::with_proc_sched_data(c_p, |esdp| {
                        crate::signals::alive_response(esdp, node, true);
                    });
                    0
                }
                sigtag::OP_ALTACT_MSG => {
                    crate::CP::bif_p(c_p.cast()).handle_altact_msg(signal, next, tracing.is_some())
                }
                sigtag::OP_DIST_SPAWN_REPLY => {
                    crate::CP::bif_p(c_p.cast()).handle_dist_spawn_reply(signal, tracing.is_some())
                        - 1
                }
                sigtag::OP_MONITOR_DOWN if sigtag::ty(tag) == sigtag::TYPE_GEN_EXIT => {
                    crate::CP::bif_p(c_p.cast()).convert_prepared_down_message(
                        next,
                        signal,
                        tracing.is_some(),
                    )
                }
                sigtag::OP_EXIT | sigtag::OP_EXIT_LINKED if sigtag::is_gen_exit(tag) => {
                    let (cost, exited) = crate::CP::bif_p(c_p.cast()).handle_exit_signal(
                        next,
                        signal,
                        tag,
                        tracing.is_some(),
                    );
                    if exited {
                        cnt += cost + 1;
                        break;
                    }
                    cost
                }
                sigtag::OP_PERSISTENT_MON_MSG => {
                    // Port of erts/emulator/beam/erl_proc_sig_queue.c:5170,6516
                    // (handle_persistent_mon_msg, ERTS_SIG_Q_OP_PERSISTENT_MON_MSG).
                    if sigtag::ty(tag) == crate::monitor_link::node_type::MONITOR_TIME_OFFSET {
                        crate::CP::bif_p(c_p.cast()).handle_persistent_time_offset_msg(
                            next,
                            signal,
                            tracing.is_some(),
                        )
                    } else {
                        let (term, count) = MessageQueue::new(&mut (*c_p).heap.abi.sig_qs)
                            .with_signal_at(next, |event, _| {
                                let Signal::PersistentMonitorMessage { key, message, .. } =
                                    event.payload
                                else {
                                    unreachable!("persistent monitor message");
                                };
                                let count = (*Process::monitors_at(c_p))
                                    .get(key)
                                    .map_or(0, |mon| mon.nodes_monitor_count());
                                (message, count)
                            });
                        if count == 0 {
                            drop(sig_cont(c_p).remove_nm_sig(signal, None));
                            2
                        } else {
                            let traced = tracing.is_some();
                            sig_cont(c_p).convert_prepared_sig_to_msg(
                                signal,
                                MessageWords::prepared(term),
                                traced,
                            );
                            let field = MessageQueue::new(&mut (*c_p).heap.abi.sig_qs)
                                .next_of(next)
                                .expect("converted message");
                            let words = arinsal_term::size_object(term);
                            let state = (*c_p).heap.abi.state.load(Ordering::Relaxed);
                            let from = Term::atom(arinsal_term::atoms::SYSTEM);
                            for _ in 1..count {
                                let copy = |heap: &mut arinsal_term::message::FragmentMut<'_>| {
                                    arinsal_term::copy_struct(term, heap, words)
                                };
                                let node = if super::super::erts_try_alloc_message_on_heap(
                                    &*c_p, state, words,
                                ) {
                                    let mut heap =
                                        arinsal_term::ProcessHeapHandle(&mut (*c_p).heap);
                                    let message = arinsal_term::copy_struct(term, &mut heap, words);
                                    let mut mp = crate::erts_alloc_message_term(message);
                                    mp.set_from(from);
                                    mp
                                } else {
                                    Message::alloc_message_fragment(
                                        from,
                                        words,
                                        state & psflg::OFF_HEAP_MSGQ != 0,
                                        copy,
                                    )
                                };
                                sig_cont(c_p).insert_converted_message(field, node, traced);
                            }
                            if !traced {
                                crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                                    &mut *crate::Process::psd_at(c_p),
                                    &mut (*c_p).heap.abi.sig_qs,
                                    (*c_p)
                                        .heap
                                        .abi
                                        .common
                                        .id
                                        .load(std::sync::atomic::Ordering::Relaxed),
                                );
                            }
                            probe.erts_proc_notify_new_message(
                                crate::process_lock::ERTS_PROC_LOCK_MAIN,
                            );
                            1
                        }
                    }
                }
                sigtag::OP_NIF_SELECT => {
                    // erl_proc_sig_queue.c:6949-6968 (OP_NIF_SELECT).
                    let term = MessageQueue::new(&mut (*c_p).heap.abi.sig_qs).with_signal_at(
                        next,
                        |_, fragment| {
                            let (term, fd) = fragment
                                .expect("prepared NIF select fragment")
                                .nif_select_data();
                            crate::check_io::erts_io_handle_nif_select(fd);
                            term
                        },
                    );
                    sig_cont(c_p).convert_prepared_sig_to_msg(
                        signal,
                        MessageWords::prepared(term),
                        tracing.is_some(),
                    );
                    if tracing.is_none() {
                        crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                            &mut *crate::Process::psd_at(c_p),
                            &mut (*c_p).heap.abi.sig_qs,
                            (*c_p)
                                .heap
                                .abi
                                .common
                                .id
                                .load(std::sync::atomic::Ordering::Relaxed),
                        );
                    }
                    probe.erts_proc_notify_new_message(crate::process_lock::ERTS_PROC_LOCK_MAIN);
                    4
                }
                sigtag::OP_TRACE_CHANGE_STATE => {
                    // SAFETY: this tag selects the trace-info node held by the receiver.
                    crate::TraceInfo::with_header(signal.cast(), |on, off, tracer, session| {
                        crate::trace::handle_trace_change_state(&probe, on, off, tracer, session);
                    });
                    drop(sig_cont(c_p).remove_nm_sig(signal, None));
                    if crate::trace::is_traced_word(probe.erts_trace_flags(), crate::trace::RECEIVE)
                    {
                        tracing.get_or_insert(next);
                    } else {
                        tracing = None;
                    }
                    0
                }
                _ => {
                    let event = sig_cont(c_p).remove_nm_sig(signal, None).into_value();
                    match event.payload {
                        Signal::Rpc(rpc) => handle_rpc(c_p, rpc, cnt, limit, &mut yield_),
                        payload => crate::proc_create::raw::with_proc_sched_data(c_p, |esdp| {
                            crate::CP::bif_p(c_p.cast()).handle_signal(
                                esdp,
                                payload,
                                next,
                                tracing.is_some(),
                            )
                        }),
                    }
                }
            };
            cnt += cost + 1;
            if cnt > limit
                && !Process::stretch_limit(
                    &mut MessageQueue::new(&mut (*c_p).heap.abi.sig_qs),
                    abs_lim,
                    &mut limit,
                    cont,
                    tracing,
                    save_in_msgq,
                )
            {
                break;
            }
        }
        if let Some(cursor) = &mut tracing {
            if sig_cont(c_p).handled_marker_at(*cursor) {
                *cursor = MessageQueue::new(&mut (*c_p).heap.abi.sig_qs)
                    .next_of(*cursor)
                    .expect("queued marker");
            }
        } else {
            sig_cont(c_p).account_message_run();
            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                &mut *crate::Process::psd_at(c_p),
                &mut (*c_p).heap.abi.sig_qs,
                (*c_p)
                    .heap
                    .abi
                    .common
                    .id
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
        }
        let no_non_messages = sig_cont(c_p).finish_non_messages();
        sig_cont(c_p).splice_to_inner(tracing);
        let done = SigContRef::<Event>::new(&(*c_p).heap.abi.sig_qs).is_empty();
        // Port of erl_proc_sig_queue.c:7013-7112: only clear SIG_Q at the end of the chain.
        let mut state = if !no_non_messages {
            (*c_p).heap.abi.state.load(Ordering::Relaxed)
        } else {
            (*c_p)
                .heap
                .abi
                .state
                .fetch_and(!psflg::SIG_Q, Ordering::Relaxed)
                & !psflg::SIG_Q
        };
        // Port of erl_proc_sig_queue.c:7114-7122: no outstanding signals from ourselves.
        if state & (psflg::SIG_Q | psflg::SIG_IN_Q) == 0 {
            probe.clear_maybe_self_sigs();
        }
        if sig_cont(c_p).restore_delayed_nm_signals(&mut delayed) {
            state = (*c_p)
                .heap
                .abi
                .state
                .fetch_or(psflg::SIG_Q, Ordering::Relaxed)
                | psflg::SIG_Q;
        }
        *statep = state;
        // Port of erl_proc_sig_queue.c:7146-7150: the save pointer does not stay at a marker.
        MessageQueue::new(&mut (*c_p).heap.abi.sig_qs)
            .pass_markers_at_save(&mut *crate::Process::psd_at(c_p));
        // Port of erl_proc_sig_queue.c:7151-7153: a hibernated process with messages is made active.
        if !MessageQueue::new(&mut (*c_p).heap.abi.sig_qs).is_empty()
            && (*c_p).heap.abi.flags & arinsal_term::pflags::F_HIBERNATED != 0
        {
            probe.erts_proc_notify_new_message(crate::process_lock::ERTS_PROC_LOCK_MAIN);
        }
        // Port of erl_proc_sig_queue.c:7160-7172: report consumed reductions.
        *reds = cnt / SIG_REDS_CNT_FACTOR + 1;
        if yield_ {
            let remaining = max_reds - *reds;
            if remaining > 0 {
                crate::erts_get_scheduler_data(|esdp| {
                    esdp.add_virtual_reds(remaining as u32);
                })
                .expect("signal handling runs on a scheduler");
            }
            *reds = max_reds;
        }
        done
    }
}

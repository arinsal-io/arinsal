//! Port of erts/emulator/beam/erl_proc_sig_queue.c and erl_monitor_link.c, OTP-29.1.1.

use super::*;
use arinsal_term::message::sigtag;

// Uncaught errors leave `{Reason, Stack}` so links and monitors match erts.
// boot_loop2: OTP sends that pair; other raised classes send the reason alone.
impl Process {
    /// Convert an immediate DOWN using the live origin in the same monitor allocation.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming,
    // ERTS_SIG_Q_OP_MONITOR_DOWN), OTP-29.1.1.
    pub(super) fn handle_monitor_down_half(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        next: SaveField,
        target: crate::proc_create::ProcessMonitor,
        traced: bool,
    ) -> i32 {
        let Some(origin) = target.down_origin() else {
            return 0;
        };
        let reason = target.view().other();
        let sender = match origin.kind() {
            crate::monitor_link::node_type::MONITOR_DIST_PROC
            | crate::monitor_link::node_type::MONITOR_DIST_PORT => {
                origin.info().dist_target().map_or_else(
                    || crate::atom_cache::put(crate::node_tables::this_node().0),
                    |remote| Term::atom(arinsal_term::Atom(remote.dist.nodename)),
                )
            }
            _ if origin.other() == Term::atom(arinsal_term::atoms::UNDEFINED) => {
                Term::atom(arinsal_term::atoms::SYSTEM)
            }
            _ => origin.other(),
        };
        let (cost, priority) =
            self.convert_to_down_message(ctx, next, sender, origin, reason, traced);
        let origin = self.monitors.remove_down_origin(&target);
        crate::signals::finish_origin_monitor_down(self, &origin);
        if priority {
            self.prio_item_deleted(crate::receive::PrioItemType::Monitor);
        }
        crate::proc_create::ProcessMonitor::release_both(origin, target);
        cost
    }

    /// Insert the target half a monitor signal carries (erl_proc_sig_queue.c
    /// erts_proc_sig_handle_incoming, ERTS_SIG_Q_OP_MONITOR): a remote origin's half goes into
    /// the monitor tree, a local one into the `ERTS_P_LT_MONITORS` list; or the
    /// `ERTS_MON_TYPE_RESOURCE` monitor of a NIF resource.
    pub(crate) fn take_resource_monitor(
        shared: arinsal_sched::SharedPayload,
    ) -> arinsal_nif::ResourceMonitor {
        let monitor = shared
            .0
            .downcast::<arinsal_nif::ResourceMonitor>()
            .expect("a resource monitor signal carries its target half");
        std::sync::Arc::into_inner(monitor).expect("the signal owns the target half")
    }

    pub(super) fn insert_target_process_monitor_half(
        &mut self,
        target: crate::proc_create::ProcessMonitor,
    ) {
        if target.view().kind() == crate::monitor_link::node_type::MONITOR_DIST_PROC {
            self.monitors.insert(target);
        } else {
            self.lt_monitors.insert(target);
        }
    }

    /// A demonitor by reference of a NIF resource; true when the target half was still there.
    pub(super) fn remove_target_monitor(&mut self, reference: u64) -> bool {
        let target = self
            .cold
            .as_deref_mut()
            .and_then(|cold| cold.resource_monitors.remove(&reference));
        if let Some(target) = target {
            target.demonitored();
            true
        } else {
            false
        }
    }

    /// The demonitor signal of a local monitor carries its origin half; the target half is
    /// reached through the data they share (erl_proc_sig_queue.c erts_proc_sig_handle_incoming,
    /// ERTS_SIG_Q_OP_DEMONITOR): both are released.
    /// True when the target half was still in the table and both halves were released.
    pub(super) fn remove_demonitored_target_half(
        &mut self,
        origin: crate::proc_create::ProcessMonitor,
        kind: u32,
    ) -> bool {
        debug_assert_eq!(kind, origin.view().kind());
        let target = if kind == crate::monitor_link::node_type::MONITOR_DIST_PROC {
            self.monitors.remove_target_of(&origin)
        } else {
            self.lt_monitors.remove_target_of(&origin)
        };
        if let Some(target) = target {
            crate::proc_create::ProcessMonitor::release_both(origin, target);
            true
        } else {
            drop(origin);
            false
        }
    }

    /// Handle the pending non-message signals of an exiting process under MAIN.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7259 (erts_proc_sig_handle_exit), OTP-29.1.1.
    #[must_use]
    pub(super) fn erts_proc_sig_handle_exit(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        reds: &mut i32,
        exit: &mut crate::proc_create::ExitCont,
    ) -> bool {
        self.destroy_prio_q_info_terminating();
        let limit = *reds * SIG_REDS_CNT_FACTOR;
        let mut cnt = 0;
        let mut yield_ = false;
        while cnt <= limit && !yield_ {
            let Some((_, signal)) = self.sig_cont_mut().next_nm_sig() else {
                break;
            };
            let tag = MessageNode::tag_of(signal);
            let signal = self.sig_cont_mut().remove_nm_sig(signal, None);
            cnt += 1;
            // Port of erl_proc_sig_queue.c (erts_proc_sig_handle_exit, ERTS_SIG_Q_OP_LINK),
            // OTP-29.1.1: the node is the ErtsLink itself; a link reaching an exiting
            // process gets `noproc`.
            if sigtag::op(tag) == sigtag::OP_ADJ_MSGQ {
                match sigtag::ty(tag) {
                    sigtag::TYPE_CLA => crate::natives::sys::handle_cla_exiting(self, ctx, signal),
                    sigtag::TYPE_OFF_HEAP => {
                        crate::natives::sys::handle_move_msgq_off_heap_exiting(self, signal);
                    }
                    _ => unreachable!("invalid adjust-message-queue signal type"),
                }
                continue;
            }
            if arinsal_sched::RecvMarker::is_marker(&signal) {
                self.recv_marker_exit(signal);
                continue;
            }
            if sigtag::is_host(tag) && sigtag::op(tag) == sigtag::OP_LINK {
                let link = crate::monitor_link::Link::from_signal_header(signal.into_raw().cast());
                self.erts_proc_exit_handle_link(ctx, link, Term::atom(arinsal_term::atoms::NOPROC));
                continue;
            }
            // Port of erl_proc_sig_queue.c:7369-7385 (erts_proc_exit_handle_signal,
            // ERTS_SIG_Q_OP_UNLINK: erts_proc_sig_send_unlink_ack with the same
            // ErtsSigUnlinkOp; ERTS_SIG_Q_OP_UNLINK_ACK: the operation is destroyed),
            // OTP-29.1.1: the queued operation is answered or freed as it is.
            if sigtag::is_host(tag)
                && (sigtag::op(tag) == sigtag::OP_UNLINK
                    || sigtag::op(tag) == sigtag::OP_UNLINK_ACK)
            {
                let (op, from, _, ack) = crate::monitor_link::UnlinkOp::take_signal(signal, tag)
                    .expect("host unlink node has an unlink operation");
                if !ack {
                    self.reply_unlink(ctx, from, op);
                }
                continue;
            }
            if sigtag::is_host(tag) && sigtag::op(tag) == sigtag::OP_DEMONITOR {
                drop(crate::proc_create::ProcessMonitorData::take_signal_half(
                    signal,
                ));
                continue;
            }
            let Event { payload } = signal.into_value();
            match payload {
                Payload::Signal(Signal::Monitor { half }) => {
                    // Port of erl_proc_sig_queue.c:7426 (erts_proc_exit_handle_signal),
                    // OTP-29.1.1: a monitor arriving after exit has begun is answered as noproc.
                    // A driver port's monitor (`ERTS_MON_TYPE_PORT`) fires at once instead
                    // (erts_proc_exit_handle_monitor).
                    cnt += 4;
                    let reference = half.view().reference();
                    if half.view().kind() == crate::monitor_link::node_type::MONITOR_PORT {
                        let runtime = self.runtime;
                        crate::port::fire_port_monitor(runtime, half.view().other(), reference);
                    } else if half.view().info().external_origin().is_some() {
                        crate::dist::proc_exit_handle_target(
                            self.runtime,
                            ctx.pid(),
                            half,
                            Term::atom(arinsal_term::atoms::NOPROC),
                        );
                    } else {
                        let origin = Pid::from_internal(half.view().other());
                        let _ = ctx.signal(
                            origin,
                            Signal::MonitorDownHalf {
                                half,
                                reason: Term::atom(arinsal_term::atoms::NOPROC),
                            },
                        );
                    }
                }
                Payload::Signal(Signal::MonitorOpaque { shared, .. }) => {
                    cnt += 4;
                    Self::take_resource_monitor(*shared).fire(ctx.pid().into());
                }
                // Port of erl_proc_sig_queue.c (erts_proc_exit_handle_signal,
                // ERTS_SIG_Q_OP_LINK and ERTS_SIG_Q_OP_UNLINK with a remote origin).
                Payload::Signal(Signal::DistLink(shared)) => {
                    if let Some(link) = crate::dist::DistLinkHalf::take(&shared) {
                        crate::dist::proc_exit_handle_link(
                            self.runtime,
                            ctx.pid(),
                            link,
                            Term::atom(arinsal_term::atoms::NOPROC),
                        );
                    }
                }
                Payload::Signal(Signal::DistUnlink(op)) => {
                    let runtime = self.runtime;
                    crate::dist::reply_dist_unlink_ack(runtime, &op);
                }
                Payload::Signal(Signal::PortLink(port)) => {
                    crate::port::owner_exit(
                        self.runtime,
                        ctx.pid(),
                        Term::atom(arinsal_term::atoms::NOPROC),
                        &[port],
                    );
                }
                // Port of erl_proc_sig_queue.c:7400 (erts_proc_exit_handle_signal,
                // ERTS_SIG_Q_OP_IS_ALIVE): an exiting process answers `false`.
                // Port of erl_proc_sig_queue.c:7400 area (process_info request of an exiting
                // process): the requester gets `undefined`.
                Payload::Signal(Signal::ProcessInfo(request)) => {
                    crate::signals::reply_request_failure(self, ctx, request.requester, request.id);
                }
                Payload::Signal(Signal::GroupLeader(request)) => {
                    crate::signals::reply_failure(
                        self,
                        ctx,
                        request.requester,
                        request.id,
                        crate::signals::RemoteOp::GroupLeader {
                            leader: request.leader,
                        },
                    );
                }
                // ERTS_SIG_Q_OP_RPC: `func` runs in the exiting process too and answers for it
                // (erts_proc_sig_handle_exit: `handle_rpc(c_p, sig, cnt, limit, &yield)`).
                Payload::Signal(Signal::Rpc(request)) => {
                    cnt += self.handle_rpc(ctx, *request, cnt, limit, &mut yield_);
                }
                Payload::Signal(Signal::IsAlive { requester, id }) => {
                    crate::signals::alive_response(ctx, requester, id, false);
                }
                // Port of erl_proc_sig_queue.c:7347 (erts_proc_exit_handle_signal, monitor
                // signals): a suspend that arrives at an exiting process is dropped at once.
                Payload::Signal(Signal::Suspend { origin, shared }) => {
                    cnt += 4;
                    let _ = ctx.signal(
                        origin,
                        Signal::SuspendDown {
                            target: ctx.pid(),
                            shared,
                        },
                    );
                }
                // Port of erl_proc_sig_queue.c:7408 (erts_proc_exit_handle_signal,
                // ERTS_SIG_Q_OP_SYNC_SUSPEND), OTP-29.1.1: answered from the exiting state.
                Payload::Signal(Signal::SyncSuspend(sync)) => {
                    let arinsal_sched::SyncSuspendRequest {
                        requester,
                        tag,
                        reply,
                        async_,
                    } = *sync;
                    crate::suspend::sync_reply(ctx, requester, tag, reply, async_, true);
                }
                // Port of erl_proc_sig_queue.c:7418 (erts_proc_exit_handle_signal,
                // ERTS_SIG_Q_OP_DIST_SPAWN_REPLY), OTP-29.1.1.
                Payload::Signal(Signal::DistSpawnReply(shared)) => {
                    cnt += crate::dist::handle_dist_spawn_reply_exiting(
                        self.runtime,
                        ctx.pid(),
                        exit.reason,
                        &shared,
                        &mut exit.pend_spawn_monitors,
                    );
                }
                // Port of erl_proc_sig_queue.c:7439-7443 (`ERTS_SIG_Q_OP_FLUSH` while exiting).
                Payload::Signal(Signal::Flush) => {
                    debug_assert!(*self.inbox.flags_mut() & crate::receive::FS_FLUSHING_SIGS != 0);
                    *self.inbox.flags_mut() |= crate::receive::FS_FLUSHED_SIGS;
                }
                _ => {}
            }
        }
        *reds = 1 + cnt / SIG_REDS_CNT_FACTOR;
        let done = self.sig_cont_mut().finish_non_messages();
        if done {
            ctx.set_sig_q(false);
        }
        done
    }
}

impl Process {
    /// Queues a DOWN message the sender built, if the origin monitor is still active.
    /// Port of erts/emulator/beam/erl_proc_sig_queue.c:6355 (ERTS_SIG_Q_OP_MONITOR_DOWN).
    pub(super) fn convert_prepared_down_message(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        next: SaveField,
        signal: MessageNodePtr,
        traced: bool,
    ) -> i32 {
        let data = self.inbox.entries.with_signal_at(next, |_, fragment| {
            super::message::exit_signal_data(fragment)
        });
        let reference = crate::signals::ref_id(data.reference).expect("a DOWN reference");
        let Some(origin) = self.monitors.get(reference) else {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return 0;
        };
        if origin.kind() == crate::monitor_link::node_type::MONITOR_ALIAS {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return 0;
        }
        let priority = origin.prio_ml();
        let tagged = origin.flags() & crate::monitor_link::node_flag::TAG != 0;
        self.inbox.entries.with_signal_at(next, |event, _| {
            queued_mut(event).term = data.message;
        });
        let (field, cnt) = self.convert_prepared_exit_signal(ctx, next, signal, priority, traced);
        Self::erts_proc_notify_new_message(ctx);
        if tagged {
            let (tag, buffer) = self
                .monitors
                .get(reference)
                .expect("the origin remains active under MAIN")
                .info()
                .take_down_tag();
            // Port of erl_proc_sig_queue.c:6414-6426, OTP-29.1.1. Priority receive
            // markers and tracing inspect the original DOWN tuple before this store.
            self.inbox.entries.with_signal_at(field, |_, fragment| {
                let mut fragment = fragment.expect("prepared DOWN fragment");
                if let Some(buffer) = buffer {
                    fragment.attach_message_buffer(buffer);
                }
                fragment.set_down_tag(tag);
            });
        }
        let origin = self
            .monitors
            .remove(reference)
            .expect("the origin remains active under MAIN");
        crate::signals::finish_origin_monitor_down(self, &origin);
        if origin.view().info().dist_target().is_some() {
            crate::dist::release_origin(origin);
        }
        if priority {
            // erl_proc_sig_queue.c:6496-6504: deleted after the message is inserted, so the
            // prio queue is still installed for it.
            self.prio_item_deleted(crate::receive::PrioItemType::Monitor);
        }
        cnt + i32::from(!priority)
    }

    /// Convert a monitor exit with an immediate reason, or with one already kept with this
    /// process, into the `DOWN` message. `state` is `c_p->state`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4838 (convert_to_down_message),
    // OTP-29.1.1.
    pub(super) fn deliver_monitor_down(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        next: SaveField,
        from: Option<Term>,
        reference: u64,
        reason: Term,
        traced: bool,
    ) {
        #[cfg(feature = "pf-mem-counters")]
        {
            let count = PF_MONITOR_DOWN.fetch_add(1, Ordering::Relaxed) + 1;
            if count.is_multiple_of(1024) {
                let markers = self.recv_marker_block().map_or(0, |markers| markers.len());
                eprintln!("PF_MEM down={count} markers={markers}");
            }
        }
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:6355 (ERTS_SIG_Q_OP_MONITOR_DOWN),
        // OTP-29.1.1: a DOWN whose origin monitor is no longer in the table (a demonitor
        // raced with the target's exit) is dropped instead of becoming a message.
        // erl_proc_sig_queue.c:6396-6405: a monitor exit from the peer for a pending spawn
        // request (handle_missing_spawn_reply) leaves the monitor as is, so that the
        // connection loss triggers the error spawn reply.
        if reason != Term::atom(arinsal_term::atoms::NOCONNECTION)
            && self
                .monitors
                .get(reference)
                .is_some_and(|omon| !omon.is_target() && omon.spawn_pending())
        {
            return;
        }
        let Some(entry) = crate::signals::take_origin_monitor_down(self, reference) else {
            return;
        };
        let origin = entry.view();
        let sender = from.unwrap_or_else(|| origin.other());
        let (_, priority) = self.convert_to_down_message(ctx, next, sender, origin, reason, traced);
        if origin.info().dist_target().is_some() {
            crate::dist::release_origin(entry);
        }
        if priority {
            self.prio_item_deleted(crate::receive::PrioItemType::Monitor);
        }
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_down_message), OTP-29.1.1.
    fn convert_to_down_message(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        next: SaveField,
        sender: Term,
        origin: crate::monitor_link::MonitorRef<
            '_,
            crate::proc_create::MonitorInfo,
            crate::proc_create::OriginMonitor,
            Event<Message>,
        >,
        reason: Term,
        traced: bool,
    ) -> (i32, bool) {
        let state = ctx.proc_state().load(Ordering::Acquire);
        let reference = origin.reference();
        let priority = origin.prio_ml();
        if origin.spawn_pending() {
            // Port of erts/emulator/beam/erl_proc_sig_queue.c:4864-4900
            // (convert_to_down_message, ERTS_ML_FLG_SPAWN_PENDING), OTP-29.1.1: the
            // connection of a pending spawn request broke; the signal becomes the
            // `{Tag, Ref, error, Reason}` spawn reply unless the operation was abandoned or
            // error messages are off. The target half already left the connection.
            use crate::monitor_link::node_flag;
            if origin.flags() & (node_flag::SPAWN_ABANDONED | node_flag::SPAWN_NO_EMSG) != 0 {
                return (1, false);
            }
            let message =
                crate::dist::spawn_down_message(self, state, origin.info(), reference, reason);
            self.push_converted_message(
                ctx,
                next,
                Term::atom(arinsal_term::atoms::UNDEFINED),
                message,
                false,
                traced,
            );
            return (8, priority);
        }
        use crate::monitor_link::node_type::{MONITOR_DIST_PORT, MONITOR_PORT};
        let from_type = if matches!(origin.kind(), MONITOR_PORT | MONITOR_DIST_PORT) {
            arinsal_term::atoms::PORT
        } else {
            arinsal_term::atoms::PROCESS
        };
        let from_type = Term::atom(from_type);
        let info = origin.info();
        let creator = origin.reference_creator();
        let mut named = [0; 3];
        let mut external_port = arinsal_term::VecHeap::new();
        let from = if let Some(name) = info.name_term() {
            let node = info.dist_target().map_or_else(
                || crate::atom_cache::put(crate::node_tables::this_node().0),
                |remote| Term::atom(arinsal_term::Atom(remote.dist.nodename)),
            );
            arinsal_term::tuple2_at(named.as_mut_ptr(), name, node)
        } else if let Some(crate::proc_create::OriginMonitor::DistPort { object }) =
            origin.origin_state()
        {
            arinsal_term::from_owned(object, &mut external_port).expect("a distribution port")
        } else {
            origin.other()
        };
        let reference_words = if creator.is_some() { 4 } else { 3 };
        let hsz = 6 + reference_words + size_object(from) + size_object(reason);
        let (tag, buffer) = origin.info().take_down_tag();
        let node = if super::message::erts_try_alloc_message_on_heap(self, state, hsz) {
            if let Some(buffer) = buffer {
                self.heap.adopt_message_node(buffer);
            }
            let from = arinsal_term::copy_term_infallible(from, &mut self.heap);
            let term = down_tuple(
                &mut self.heap,
                tag,
                (reference, creator),
                from_type,
                from,
                reason,
            );
            arinsal_sched::plain_message_node(sender, Message::immediate(term))
        } else {
            let mut node = Message::alloc_message_fragment(sender, hsz, true, |heap| {
                let from = arinsal_term::copy_term_infallible(from, heap);
                let reason = arinsal_term::copy_term_infallible(reason, heap);
                down_tuple(heap, tag, (reference, creator), from_type, from, reason)
            });
            if let Some(buffer) = buffer {
                node.heap_fragment()
                    .expect("combined DOWN message")
                    .attach_message_buffer(buffer);
            }
            node
        };
        let (_, cost) = self.convert_prepared_signal(ctx, next, node, priority, traced);
        Self::erts_proc_notify_new_message(ctx);
        (4 + if priority { cost } else { 4 }, priority)
    }
}

/// `{Tag, Ref, Type, From, Reason}` built in `heap`; the tag fragment is already owned.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:4838 (convert_to_down_message: STORE_NC,
// save_heap_frag_eterm, TUPLE5), OTP-29.1.1.
fn down_tuple<H: arinsal_term::HeapAlloc + ?Sized>(
    heap: &mut H,
    tag: Term,
    (reference, creator): (u64, Option<Term>),
    from_type: Term,
    from: Term,
    reason: Term,
) -> Term {
    let reference = crate::signals::monitor_reference_term(heap, reference, creator)
        .expect("a monitor reference creator is a representable pid");
    TermBuilder::new(heap).tuple5(tag, reference, from_type, from, reason)
}

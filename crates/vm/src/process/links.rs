use super::*;
use arinsal_term::message::sigtag;

// Uncaught errors leave `{Reason, Stack}` so links and monitors match erts.
// boot_loop2: OTP sends that pair; other raised classes send the reason alone.
/// The origin entry of a port monitor, as needed to build its `'DOWN'` message.
enum PortObject {
    Local(Option<Term>, Option<arinsal_term::Atom>),
    Dist(arinsal_etf::OwnedTerm),
}

impl Process {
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
    /// True when the target half was still in the table and both halves were released.
    pub(super) fn remove_demonitored_target_half(
        &mut self,
        origin: crate::proc_create::ProcessMonitor,
    ) -> bool {
        let target = if origin.view().kind() == crate::monitor_link::node_type::MONITOR_DIST_PROC {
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

    /// Handle the signals an exiting process still has. Distributed spawn replies are returned:
    /// erts handles them in ERTS_CONTINUE_EXIT_HANDLE_PROC_SIG, after the monitors phase moved
    /// the pending-spawn monitors aside (erl_process.c:14589), and the caller hands them to
    /// [`crate::dist::handle_dist_spawn_reply_exiting`] at that point.
    #[must_use]
    pub(super) fn absorb_exit_signals(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
    ) -> Vec<arinsal_sched::SharedPayload> {
        self.destroy_prio_q_info_terminating();
        let mut spawn_replies = Vec::new();
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:7426 (erts_proc_exit_handle_signal),
        // OTP-29.1.1: the signals left in the inner queue come before the outer queue's.
        loop {
            let signal = match self.sig_cont_mut().pop_front_signal() {
                // A receive marker goes with the marker block (erts_proc_sig_cleanup_queues).
                Some(signal) if arinsal_sched::RecvMarker::is_marker(&signal) => {
                    arinsal_sched::RecvMarker::from_signal(signal);
                    continue;
                }
                Some(signal) => signal,
                None => match ctx.receive() {
                    Some(node) => node,
                    None => break,
                },
            };
            // Port of erl_proc_sig_queue.c (erts_proc_sig_handle_exit, ERTS_SIG_Q_OP_LINK),
            // OTP-29.1.1: the node is the ErtsLink itself; a link reaching an exiting
            // process gets `noproc`.
            let tag = signal.tag();
            if sigtag::is_host(tag) && sigtag::op(tag) == sigtag::OP_LINK {
                let link = crate::monitor_link::Link::from_signal_header(signal.into_raw().cast());
                self.erts_proc_exit_handle_link(ctx, link, Term::atom(arinsal_term::atoms::NOPROC));
                continue;
            }
            let from = sender_pid(signal.from());
            let Event { payload } = signal.into_value();
            match payload {
                Payload::Signal(Signal::Monitor { half }) => {
                    // Port of erl_proc_sig_queue.c:7426 (erts_proc_exit_handle_signal),
                    // OTP-29.1.1: a monitor arriving after exit has begun is answered as noproc.
                    // A driver port's monitor (`ERTS_MON_TYPE_PORT`) fires at once instead
                    // (erts_proc_exit_handle_monitor).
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
                        let _ = ctx.signal(from, Signal::MonitorDownHalf { half });
                    }
                }
                Payload::Signal(Signal::MonitorOpaque { shared, .. }) => {
                    Self::take_resource_monitor(*shared).fire(ctx.pid().into());
                }
                Payload::Signal(Signal::DistDemonitor(reference)) => {
                    crate::dist::handle_dist_demonitor(self, reference);
                }
                Payload::Signal(Signal::DemonitorOrigin(origin)) => {
                    self.remove_demonitored_target_half(origin);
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
                // Port of erl_proc_sig_queue.c:7400 (erts_proc_exit_handle_signal,
                // ERTS_SIG_Q_OP_IS_ALIVE): an exiting process answers `false`.
                // Port of erl_proc_sig_queue.c:7400 area (process_info request of an exiting
                // process): the requester gets `undefined`.
                Payload::Signal(Signal::ProcessInfo(request)) => {
                    crate::signals::reply_request_failure(self, ctx, from, request.id);
                }
                Payload::Signal(Signal::GroupLeader(request)) => {
                    crate::signals::reply_failure(
                        self,
                        ctx,
                        from,
                        request.id,
                        crate::signals::RemoteOp::GroupLeader { leader: from },
                    );
                }
                // ERTS_SIG_Q_OP_RPC: `func` runs in the exiting process too and answers for it
                // (erts_proc_exit_handle_signal: `handle_rpc(c_p, sig, cnt, limit, &yield)`;
                // this loop has no reduction budget, so `func` gets one reduction).
                Payload::Signal(Signal::Rpc(request)) => {
                    let mut yield_ = false;
                    let _ = self.handle_rpc(ctx, from, *request, 0, 0, &mut yield_);
                }
                Payload::Signal(Signal::IsAlive(id)) => {
                    crate::signals::alive_response(ctx, from, id, false);
                }
                Payload::Signal(Signal::Unlink(id)) => {
                    self.links.remove(from.into());
                    let _ = ctx.signal(from, Signal::UnlinkAckSignal(id));
                }
                Payload::Signal(Signal::LiteralAreaCopy(copy)) => {
                    let arinsal_sched::LiteralAreaCopyRequest {
                        request, requester, ..
                    } = *copy;
                    let _ = crate::natives::sys::reply_exiting_literal_area(
                        self, ctx, request, requester,
                    );
                }
                // Port of erl_proc_sig_queue.c:7347 (erts_proc_exit_handle_signal, monitor
                // signals): a suspend that arrives at an exiting process is dropped at once.
                Payload::Signal(Signal::Suspend { shared }) => {
                    let _ = ctx.signal(from, Signal::SuspendDown { shared });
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
                Payload::Signal(Signal::DistSpawnReply(shared)) => spawn_replies.push(shared),
                // Port of erl_proc_sig_queue.c:7439-7443 (`ERTS_SIG_Q_OP_FLUSH` while exiting).
                Payload::Signal(Signal::Flush) => {
                    debug_assert!(*self.inbox.flags_mut() & crate::receive::FS_FLUSHING_SIGS != 0);
                    *self.inbox.flags_mut() |= crate::receive::FS_FLUSHED_SIGS;
                }
                _ => {}
            }
        }
        spawn_replies
    }
}

impl Process {
    /// Queues a DOWN message the sender built, if the origin monitor is still active.
    /// Port of erts/emulator/beam/erl_proc_sig_queue.c:6355 (ERTS_SIG_Q_OP_MONITOR_DOWN).
    pub(super) fn deliver_monitor_down_message(&mut self, reference: u64, message: Message) {
        let origin = crate::signals::take_origin_monitor_down(self, reference);
        let active = origin.is_some();
        let priority = origin
            .as_ref()
            .is_some_and(|origin| origin.view().prio_ml());
        // erl_proc_sig_queue.c (ERTS_SIG_Q_OP_MONITOR_DOWN): a monitor of a remote process
        // takes its target half out of the connection (erts_monitor_dist_delete).
        if let Some(origin) = origin
            && origin.view().info().dist_target().is_some()
        {
            crate::dist::release_origin(origin);
        }
        if !active {
            return;
        }
        // erl_proc_sig_queue.c:4818 (convert_prepared_down_message): the prepared message
        // keeps its data.
        self.push_converted_message(message, priority);
        if priority {
            // erl_proc_sig_queue.c:6496-6504: deleted after the message is inserted, so the
            // prio queue is still installed for it.
            self.prio_item_deleted(crate::receive::PrioItemType::Monitor);
        }
    }

    /// Convert a monitor exit with an immediate reason, or with one already kept with this
    /// process, into the `DOWN` message. `state` is `c_p->state`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4838 (convert_to_down_message),
    // OTP-29.1.1.
    pub(super) fn deliver_monitor_down(
        &mut self,
        state: u32,
        from: Pid,
        reference: u64,
        reason: Term,
    ) {
        #[cfg(feature = "pf-mem-counters")]
        {
            let count = PF_MONITOR_DOWN.fetch_add(1, Ordering::Relaxed) + 1;
            if count.is_multiple_of(1024) {
                let markers = self
                    .receive_marker_block
                    .as_ref()
                    .map_or(0, |markers| markers.len());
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
        let entry = crate::signals::take_origin_monitor_down(self, reference);
        let active = entry.is_some();
        let priority = entry.as_ref().is_some_and(|entry| entry.view().prio_ml());
        if !active {
            return;
        }
        if let Some(entry) = entry.as_ref()
            && entry.view().spawn_pending()
        {
            // Port of erts/emulator/beam/erl_proc_sig_queue.c:4864-4900
            // (convert_to_down_message, ERTS_ML_FLG_SPAWN_PENDING), OTP-29.1.1: the
            // connection of a pending spawn request broke; the signal becomes the
            // `{Tag, Ref, error, Reason}` spawn reply unless the operation was abandoned or
            // error messages are off. The target half already left the connection.
            use crate::monitor_link::node_flag;
            if entry.view().flags() & (node_flag::SPAWN_ABANDONED | node_flag::SPAWN_NO_EMSG) != 0 {
                return;
            }
            let message = crate::dist::spawn_down_message(
                self,
                state,
                entry.view().info(),
                reference,
                reason,
            );
            self.push_converted_message(message, priority);
            if priority {
                self.prio_item_deleted(crate::receive::PrioItemType::Monitor);
            }
            return;
        }
        let (info, port_object) = match entry.as_ref().and_then(|entry| entry.state()) {
            Some(
                crate::proc_create::OriginMonitor::Process(_)
                | crate::proc_create::OriginMonitor::Distributed,
            ) => (entry.as_ref().map(|entry| entry.view().info()), None),
            Some(crate::proc_create::OriginMonitor::Port { port_id, name, .. }) => {
                (None, Some(PortObject::Local(*port_id, *name)))
            }
            Some(crate::proc_create::OriginMonitor::DistPort { object, .. }) => {
                (None, Some(PortObject::Dist((***object).clone())))
            }
            _ => (None, None),
        };
        // The DOWN tag lives in the shared monitor data of every monitor type, ports included
        // (erts_monitor_create(.., tag); convert_to_down_message reads `mdep->heap`).
        let tag = entry
            .as_ref()
            .and_then(|entry| entry.view().info().tag())
            .unwrap_or(Term::atom(arinsal_term::atoms::DOWN));
        let name = info.and_then(|info| info.name().map(str::to_owned));
        let creator = entry
            .as_ref()
            .and_then(|entry| entry.view().reference_creator());
        // The monitored object when it is not the sender's pid; it is built here first to
        // know its size.
        let mut scratch = arinsal_term::VecHeap::new();
        let (from_type, from) = if let Some(object) = port_object {
            let object = match object {
                PortObject::Local(port_id, name) => {
                    crate::signals::port_monitor_object(&mut scratch, port_id, name)
                        .expect("a live port monitor has a valid object term")
                }
                PortObject::Dist(object) => arinsal_term::from_owned(&object, &mut scratch)
                    .expect("a live distribution port monitor has a valid term layout"),
            };
            (Term::atom(arinsal_term::atoms::PORT), object)
        } else if let Some(object) = info.and_then(crate::dist::remote_object) {
            // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_down_message and
            // erts_proc_sig_send_dist_monitor_down), OTP-29.1.1: the external pid, or
            // `{Name, Node}` for a monitor by name.
            let object = object
                .build(&mut scratch)
                .expect("a live distribution monitor object has a valid term layout");
            (Term::atom(arinsal_term::atoms::PROCESS), object)
        } else {
            let from = from
                .to_term()
                .expect("a process monitor sender is a representable pid");
            (
                Term::atom(arinsal_term::atoms::PROCESS),
                crate::signals::monitor_object(&mut scratch, name.as_deref(), from)
                    .expect("a live process monitor has a valid object term"),
            )
        };
        // hsz = 6 (5-tuple) + reference + From + tag; a boxed reason is copied only into a
        // message fragment, which must be self-contained.
        let reference_words = if creator.is_some() { 4 } else { 3 };
        let hsz = 6 + reference_words + size_object(from) + size_object(tag) + size_object(reason);
        let message = match erts_alloc_message_heap(self, state, hsz) {
            None => {
                let from = arinsal_term::copy_term_infallible(from, &mut self.heap);
                Message::immediate(down_tuple(
                    &mut self.heap,
                    tag,
                    (reference, creator),
                    from_type,
                    from,
                    reason,
                ))
            }
            Some(mut block) => {
                let from = arinsal_term::copy_term_infallible(from, &mut block);
                let reason = arinsal_term::copy_term_infallible(reason, &mut block);
                let tuple = down_tuple(
                    &mut block,
                    tag,
                    (reference, creator),
                    from_type,
                    from,
                    reason,
                );
                Message::from_heap_block(tuple, block)
            }
        };
        // The monitor of a remote process leaves its connection (erts_monitor_dist_delete).
        if let Some(entry) = entry
            && entry.view().info().dist_target().is_some()
        {
            crate::dist::release_origin(entry);
        }
        self.push_converted_message(message, priority);
        if priority {
            // erl_proc_sig_queue.c:6496-6504: deleted after the message is inserted.
            self.prio_item_deleted(crate::receive::PrioItemType::Monitor);
        }
    }
}

/// `{Tag, Ref, Type, From, Reason}` built in `heap`: the tag is copied there and the reference
/// built there; `from` and `reason` are used as they are.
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
    let tag = arinsal_term::copy_term_infallible(tag, heap);
    let reference = crate::signals::monitor_reference_term(heap, reference, creator)
        .expect("a monitor reference creator is a representable pid");
    TermBuilder::new(heap).tuple5(tag, reference, from_type, from, reason)
}

// Port of erts/emulator/beam/beam_common.c:685 (terminate_proc) and
// erts/emulator/beam/utils.c:802 (do_send_logger_message), OTP-29.1.1.
/// Builds the DOWN message on the sender for a non-immediate reason: the tuple
/// `{Tag, Ref, process, Object, Reason}` is built in the signal's own fragment, never on the
/// exiting process's heap (a dirty NIF may still be building there).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2880 (the `else` branch of
// erts_proc_sig_send_monitor_down, send_gen_exit_signal), OTP-29.1.1.
pub(crate) fn down_message_on_sender(
    reference: u64,
    reference_creator: Option<Term>,
    data: &crate::proc_create::MonitorInfo,
    target: Pid,
    reason: Term,
) -> Result<Message, VmError> {
    let tag = data.tag().unwrap_or(Term::atom(arinsal_term::atoms::DOWN));
    let from = target
        .to_term()
        .ok_or_else(|| VmError::Unsupported("invalid monitor target pid".into()))?;
    let literals = arinsal_term::copy_literal_areas();
    let reason_words = arinsal_term::size_object_litopt(reason, &literals);
    // 5-tuple, reference, `{Name, Node}`.
    let hsz = 6 + 4 + 3 + size_object(tag) + reason_words;
    let mut block = arinsal_term::message::MessageHeapBlock::with_words(hsz);
    let reason =
        arinsal_term::copy_struct_litopt_infallible(reason, &mut block, reason_words, &literals);
    let object = crate::signals::monitor_object(&mut block, data.name(), from)?;
    let tuple = down_tuple(
        &mut block,
        tag,
        (reference, reference_creator),
        Term::atom(arinsal_term::atoms::PROCESS),
        object,
        reason,
    );
    Ok(Message::from_heap_block(tuple, block))
}

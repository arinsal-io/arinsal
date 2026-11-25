use super::*;
use crate::port::PortSend;

/// A term already measured by `size_object_litopt` against `literals`.
#[derive(Clone, Copy)]
struct CountedSend<'a> {
    value: Term,
    words: usize,
    /// Words of the sequential trace token copied after the message, 0 without a token.
    token_words: usize,
    literals: arinsal_term::LiteralAreas<'a>,
}

/// The sender's scheduler data and the receiver `erts_proc_lookup_raw` found.
type Found<'a, 'b> = (
    &'a arinsal_sched::ErtsSchedulerData<crate::Process>,
    &'a arinsal_sched::RawProc<'b, crate::Process>,
);

/// Allocate `value` on `receiver`'s young heap when `erts_try_alloc_message_on_heap` would.
///
/// `Ok(None)` means the caller should build a heap fragment. The seq-trace token
/// stays with the caller in that case.
fn message_on_receiver_heap(
    receiver: &mut Process,
    counted: CountedSend<'_>,
    priority: bool,
    seq_token: &mut SendMeta,
) -> Result<Option<Message>, VmError> {
    let CountedSend {
        value,
        words,
        token_words,
        literals,
    } = counted;
    let total_words = words + token_words;
    if total_words == 0
        || receiver.message_queue_data() != MessageQueueData::OnHeap
        || !receiver.heap.gc_enabled()
        || receiver.heap.is_detached()
    {
        return Ok(None);
    }
    // erl_message.c:640: `HEAP_LIMIT - HEAP_TOP <= sz` uses a fragment.
    // One word stricter than `HAlloc`'s `HeapWordsLeft < sz`. Does not grow the heap.
    let Some(left) = receiver.heap.halloc_words_left() else {
        return Ok(None);
    };
    if left <= total_words {
        return Ok(None);
    }
    let term = if words == 0 {
        value
    } else {
        match copy_struct_litopt(value, &mut receiver.heap, words, &literals) {
            Ok(term) => term,
            Err(error) => {
                return Err(VmError::Unsupported(format!("message copy: {error:?}")));
            }
        }
    };
    if let crate::seq_trace::SeqState::Token(token) = &mut seq_token.seq {
        match token.build_on(&mut arinsal_term::ProcessHeapHandle(&mut receiver.heap)) {
            Ok(copy) => *token.heap_ref_mut() = copy,
            Err(error) => {
                return Err(VmError::Unsupported(format!(
                    "message token copy: {error:?}"
                )));
            }
        }
    }
    let mut envelope = Message {
        term,
        data: None,
        priority: false,
        seq_nil: false,
        alias: 0,
        normal_kills: false,
        combined: false,
    };
    if priority {
        envelope = envelope.with_priority();
    }
    envelope.apply_seq_state(std::mem::take(&mut seq_token.seq));
    envelope.alias = seq_token.alias;
    Ok(Some(envelope))
}

/// Words of a sent message that cost one reduction of the sender.
///
/// Port of erts/emulator/beam/erl_message.h:33-35 (ERTS_MSG_COPY_WORDS_PER_REDUCTION), OTP-29.1.1.
pub(crate) const ERTS_MSG_COPY_WORDS_PER_REDUCTION: usize = 64;

/// Error text of a remote send attempted without a scheduler context (native code).
pub(crate) const REMOTE_SEND_NEEDS_CONTEXT: &str = "remote send requires a scheduler context";

impl Process {
    /// Place `value` on a waiting on-heap receiver and queue it before the main lock drops.
    ///
    /// Port of erts/emulator/beam/erl_message.c:621 (`erts_try_alloc_message_on_heap`)
    /// and erl_process.h:2878 (`erts_alloc_message_heap_state`), OTP-29.1.1.
    /// `Ok(None)`: queued. `Ok(Some(off_heap))`: not queued; `off_heap` is the receiver's
    /// `ERTS_PSFLG_OFF_HEAP_MSGQ` as read by the same lookup, which picks the message layout.
    fn try_send_on_receiver_heap(
        &self,
        found: Option<Found<'_, '_>>,
        from: Pid,
        to: Pid,
        counted: CountedSend<'_>,
        priority: bool,
        seq_token: &mut SendMeta,
    ) -> Result<Option<bool>, VmError> {
        use arinsal_sched::OnHeapSend;
        // No data: a message reference either way, whatever the queue mode.
        if counted.words + counted.token_words == 0 {
            return Ok(Some(false));
        }
        let sent = match found {
            Some((esdp, rp)) => {
                arinsal_sched::erts_try_alloc_message_on_heap(esdp, rp, from, |receiver| {
                    message_on_receiver_heap(receiver, counted, priority, seq_token)
                })?
            }
            None => {
                let Some(runtime) = self.runtime.as_ref() else {
                    return Ok(Some(false));
                };
                let Ok(scheduler) = runtime.scheduler() else {
                    return Ok(Some(false));
                };
                scheduler.try_send_on_heap(from, to, |receiver| {
                    message_on_receiver_heap(receiver, counted, priority, seq_token)
                })?
            }
        };
        match sent {
            OnHeapSend::Unavailable | OnHeapSend::Declined => Ok(Some(false)),
            OnHeapSend::OffHeapMsgq => Ok(Some(true)),
            OnHeapSend::Queued => Ok(None),
        }
    }

    pub(crate) fn send_message(&mut self, target: Term, value: Term) -> Result<Term, VmError> {
        self.send_message_inner(None, target, value)
    }

    // `erts_send_message`: its destinations are processes, so no port suspends the sender.
    fn send_message_inner(
        &mut self,
        vm: Option<&mut Vm>,
        target: Term,
        value: Term,
    ) -> Result<Term, VmError> {
        self.send_message_prio(vm, None, target, value, false, false)?;
        Ok(value)
    }

    fn trace_send(
        &mut self,
        vm: Option<&mut Vm>,
        ctx: Option<&mut RunCtx<'_, crate::Process>>,
        sender: Pid,
        event: &str,
        value: Term,
        target: Term,
    ) {
        match ctx {
            Some(ctx) => crate::trace::emit(
                vm,
                self,
                ctx,
                sender,
                crate::trace::SEND,
                event,
                &[value, target],
            ),
            None => crate::trace::emit_process(
                self,
                sender,
                crate::trace::SEND,
                event,
                &[value, target],
            ),
        }
    }

    /// Send with an optional OTP 28+ `[priority]` request. A port destination gives its
    /// `erts_port_command` outcome (`suspend` off is `ERTS_PORT_SIG_FLG_NOSUSPEND`); every
    /// other destination is [`PortSend::Sent`] once sent.
    // Port of erts/emulator/beam/erl_message.c / bif.c send with priority, OTP-29.1.1.
    pub(crate) fn send_message_prio(
        &mut self,
        vm: Option<&mut Vm>,
        ctx: Option<&mut RunCtx<'_, crate::Process>>,
        target: Term,
        value: Term,
        want_priority: bool,
        suspend: bool,
    ) -> Result<PortSend, VmError> {
        self.send_resolved(vm, ctx, target, value, want_priority, suspend)
    }

    fn send_resolved(
        &mut self,
        mut vm: Option<&mut Vm>,
        mut ctx: Option<&mut RunCtx<'_, crate::Process>>,
        target: Term,
        value: Term,
        want_priority: bool,
        suspend: bool,
    ) -> Result<PortSend, VmError> {
        let sender = self
            .self_pid()
            .ok_or_else(|| VmError::Unsupported("send requires a scheduled process".into()))?;
        if target.as_port().is_some() {
            crate::trace::emit_process(self, sender, crate::trace::SEND, "send", &[value, target]);
            return crate::port::process_send(self, ctx, target, value, suspend);
        }
        // Port of erts/emulator/beam/bif.c:2469-2480,2511 (do_send), OTP-29.1.1: internal pids
        // and atoms are local destinations and never reach the distribution checks.
        let local_destination = target.as_pid_data().is_some() || target.as_atom().is_some();
        // Port of erts/emulator/beam/erl_message.c (`erts_send` / remote_send), OTP-29.1.1.
        let remote = match ctx.as_deref_mut() {
            _ if local_destination => false,
            Some(ctx) => crate::dist::try_remote_send(self, ctx, target, value)?,
            // Native code sends without a scheduler context; a remote send is redone by the
            // scheduler, which owns the distribution output path.
            None if crate::dist::is_remote_target(target)? => {
                return Err(VmError::Unsupported(REMOTE_SEND_NEEDS_CONTEXT.into()));
            }
            None => false,
        };
        if remote {
            crate::trace::emit_process(self, sender, crate::trace::SEND, "send", &[value, target]);
            return Ok(PortSend::Sent);
        }
        let local_name = if local_destination {
            None
        } else {
            crate::dist::local_reg_name(target)?
        };
        let local_name_tuple = local_name.is_some();
        let target = if let Some(name) = local_name {
            name
        } else {
            target
        };
        let mut via_prio_alias = false;
        let mut via_alias = 0u64;
        let pid = if let Some(pid) = Pid::from_term(target) {
            Some(pid)
        } else if let (Some(pid_data), Some(id)) = (
            target.local_pid_ref_pid_data(),
            crate::signals::ref_id(target),
        ) {
            // Port of erts_get_pid_of_ref (erl_bif_unique.h), OTP-29.1.1.
            via_alias = id;
            via_prio_alias = want_priority;
            Some(Pid::from_data(pid_data))
        } else if crate::signals::ref_id(target).is_some() {
            return Err(VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                arinsal_term::atoms::BADARG,
            ))));
        } else if let Some(name) = target.as_atom() {
            let runtime = self
                .runtime
                .as_ref()
                .ok_or_else(|| VmError::Unsupported("send requires a scheduler".into()))?;
            // Port of erts/emulator/beam/bif.c (`ebif_bang_2` -> `erts_whereis_name`), OTP-29.1.1:
            // one atom-index lookup yields the process or the port.
            let pid = match runtime.reg.whereis(name) {
                // Port of erts/emulator/beam/bif.c:2506-2519 (do_send): one
                // whereis, then one raw process-table lookup. An exiting
                // process is not a destination (erts_whereis_name's alive test).
                Some(crate::register::RegId::Proc(pid))
                    if runtime
                        .scheduler()?
                        .with_proc_state(pid, |state| {
                            state.load(Ordering::Acquire) & arinsal_sched::psflg::EXITING == 0
                        })
                        .unwrap_or(false) =>
                {
                    Some(pid)
                }
                Some(crate::register::RegId::Port(id)) if crate::port::is_live(self, id) => {
                    let port = Term::port(id).ok_or_else(|| {
                        VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                            arinsal_term::atoms::BADARG,
                        )))
                    })?;
                    let sent =
                        crate::port::process_send(self, ctx.as_deref_mut(), port, value, suspend)?;
                    crate::trace::emit_process(
                        self,
                        sender,
                        crate::trace::SEND,
                        "send",
                        &[value, target],
                    );
                    return Ok(sent);
                }
                _ => None,
            };
            if pid.is_none() {
                // Port of erts/emulator/beam/bif.c:2532-2536 (do_send), OTP-29.1.1: a send to
                // an unregistered name is traced before it fails.
                self.trace_send(
                    vm.as_deref_mut(),
                    ctx.as_deref_mut(),
                    sender,
                    "send",
                    value,
                    target,
                );
                // Port of erts/emulator/beam/dist.c (`erts_send` registered-name handling), OTP-29.1.1.
                // A local {Name, Node} send silently drops the message when Name is absent.
                if local_name_tuple {
                    return Ok(PortSend::Sent);
                }
            }
            pid
        } else {
            return Err(VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                arinsal_term::atoms::BADARG,
            ))));
        };
        let pid = pid.ok_or_else(|| {
            VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                arinsal_term::atoms::BADARG,
            )))
        })?;
        // Port of erts/emulator/beam/erl_trace.c:824-832 (trace_send), OTP-29.1.1.
        let hooked = !crate::trace::send_hooks_idle(self);
        let event = if hooked
            && crate::trace::is_self_traced_fl(self, crate::trace::SEND)
            && self
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.scheduler().ok())
                .is_some_and(|scheduler| !scheduler.lookup(pid))
        {
            "send_to_non_existing_process"
        } else {
            "send"
        };
        if hooked {
            self.trace_send(vm, ctx.as_deref_mut(), sender, event, value, target);
        }
        let mut seq_token = SendMeta {
            alias: via_alias,
            seq: if hooked && crate::seq_trace::has_token(self) {
                let state = {
                    // Port of erts/emulator/beam/erl_message.c:753-755, OTP-29.1.1: the event names the
                    // receiving process by pid, whatever name the sender used; an alias stays the alias.
                    let seq_receiver = if target.as_atom().is_some()
                        || target.classify() == arinsal_term::TermKind::Tuple
                    {
                        pid.to_term().unwrap_or(target)
                    } else {
                        target
                    };
                    crate::seq_trace::on_send(self, ctx.as_deref_mut(), sender, seq_receiver, value)
                };
                state.map_or(crate::seq_trace::SeqState::Nil, |token| {
                    crate::seq_trace::SeqState::Token(token)
                })
            } else {
                crate::seq_trace::SeqState::Nil
            },
        };
        self.erts_send_message(
            ctx.map(|ctx| ctx.scheduler_data()),
            sender,
            pid,
            value,
            via_prio_alias,
            &mut seq_token,
        )?;
        Ok(PortSend::Sent)
    }

    /// `Pid ! Msg` from native code for a sender with no trace hooks (see
    /// `trace::send_hooks_idle`) and an internal pid as the destination: no destination
    /// resolution, no trace or token work.
    // Port of erts/emulator/beam/bif.c (do_send) and erl_message.c (erts_send_message), OTP-29.1.1.
    pub(crate) fn send_to_pid_idle(&mut self, pid: Pid, value: Term) -> Result<Term, VmError> {
        let sender = self
            .self_pid()
            .ok_or_else(|| VmError::Unsupported("send requires a scheduled process".into()))?;
        // A sender without a token sends `Nil`: the message clears a token its receiver holds.
        let mut seq_token = SendMeta {
            alias: 0,
            seq: crate::seq_trace::SeqState::Nil,
        };
        self.erts_send_message(None, sender, pid, value, false, &mut seq_token)
    }

    /// The part of a local send after the destination and the trace hooks are settled: size
    /// the term once, try the receiver's heap, else queue a copy.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message from the size computation on),
    // OTP-29.1.1.
    /// A message envelope in a node of its own.
    fn message_node(from: Pid, envelope: Message) -> MessageNode {
        arinsal_sched::plain_event_node(from.into(), Payload::Message(envelope))
    }

    /// `esdp` is the sender's `c_p->scheduler_data` when the caller holds it; otherwise it is
    /// read through the process (`erts_proc_sched_data`). Only a process off any normal
    /// scheduler sends without it.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message) and bif.c (do_send:
    // `erts_proc_sched_data(p)`), OTP-29.1.1.
    fn erts_send_message(
        &mut self,
        esdp: Option<&arinsal_sched::ErtsSchedulerData<crate::Process>>,
        sender: Pid,
        pid: Pid,
        value: Term,
        via_prio_alias: bool,
        seq_token: &mut SendMeta,
    ) -> Result<Term, VmError> {
        // A process sending to itself reaches its own queue through its own struct and
        // schedules nothing (erts_proc_notify_new_message on a running process), so it needs
        // no scheduler data.
        match esdp {
            Some(esdp) => self.do_send_pid(esdp, sender, pid, value, via_prio_alias, seq_token),
            None if pid != sender => {
                match arinsal_sched::erts_proc_sched_data(self, |this, esdp| {
                    this.do_send_pid(esdp, sender, pid, value, via_prio_alias, seq_token)
                }) {
                    Some(sent) => sent,
                    None => self.erts_send_message_to(
                        None,
                        sender,
                        pid,
                        value,
                        via_prio_alias,
                        seq_token,
                    ),
                }
            }
            None => self.erts_send_message_to(None, sender, pid, value, via_prio_alias, seq_token),
        }
    }

    /// `do_send` of an internal pid from `c_p->scheduler_data`: `erts_proc_lookup_raw`, then
    /// `erts_send_message` on the receiver found.
    // Port of erts/emulator/beam/bif.c (do_send: `rp = erts_proc_lookup_raw(to); if (!rp)
    // return 0;`), OTP-29.1.1: the receiver is looked up before the message is sized,
    // allocated or copied; a dead pid costs the lookup only.
    #[inline(always)]
    fn do_send_pid(
        &mut self,
        esdp: &arinsal_sched::ErtsSchedulerData<crate::Process>,
        sender: Pid,
        pid: Pid,
        value: Term,
        via_prio_alias: bool,
        seq_token: &mut SendMeta,
    ) -> Result<Term, VmError> {
        arinsal_sched::erts_proc_lookup_raw(esdp, pid, |rp| {
            self.erts_send_message_to(
                Some((esdp, rp)),
                sender,
                pid,
                value,
                via_prio_alias,
                seq_token,
            )
        })
        .unwrap_or(Ok(value))
    }

    /// `erts_send_message(c_p, rp, ...)`: size, allocate and queue `value` for the receiver
    /// `found` by `do_send`, or by pid through the runtime when the sender has no scheduler data.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1.
    fn erts_send_message_to(
        &mut self,
        found: Option<Found<'_, '_>>,
        sender: Pid,
        pid: Pid,
        value: Term,
        via_prio_alias: bool,
        seq_token: &mut SendMeta,
    ) -> Result<Term, VmError> {
        if arinsal_term::validate::active() {
            arinsal_term::validate::check_roots_if_active(
                &self.heap,
                &[value],
                &[],
                "send_counted value",
            );
            arinsal_term::validate::check_deep_if_active(&self.heap, value, "send_counted value");
        }
        // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1: a process
        // that sends to itself, with no sequential trace token and an on-heap message queue,
        // queues the term itself. It is neither sized nor copied, and no reductions are bumped
        // for its size.
        let shares_own_term = pid == sender
            && matches!(seq_token.seq, crate::seq_trace::SeqState::Nil)
            && self.message_queue_data() == MessageQueueData::OnHeap;
        let mut on_own_heap = shares_own_term;
        let (envelope, words) = if shares_own_term {
            let mut envelope = Message::immediate(value);
            if via_prio_alias {
                envelope = envelope.with_priority();
            }
            envelope.apply_seq_state(std::mem::take(&mut seq_token.seq));
            envelope.alias = seq_token.alias;
            (Self::message_node(sender, envelope), 0)
        } else {
            // Size once. The on-heap attempt and the fragment fallback both consume it
            // (erts_send_message: size_object_litopt, then alloc, then copy_struct_litopt).
            let literals = arinsal_term::copy_literal_areas();
            let words = if value.is_pointer() {
                arinsal_term::size_object_litopt(value, &literals)
            } else {
                0
            };
            // erts_send_message tests `SEQ_TRACE_TOKEN(sender) == NIL` once.
            let token_words = match &seq_token.seq {
                crate::seq_trace::SeqState::Token(token) => token.heap_words(),
                _ => 0,
            };
            let counted = CountedSend {
                value,
                words,
                token_words,
                literals,
            };
            let mut on_heap = None;
            // erts_send_message reads `receiver->state` (ERTS_PSFLG_OFF_HEAP_MSGQ) from the
            // receiver it found; the heap attempt below reports it from the same lookup.
            let receiver_off_heap = if pid == sender {
                let off_heap = self.message_queue_data() == MessageQueueData::OffHeap;
                if !off_heap {
                    // Port of erts/emulator/beam/erl_message.c (erts_try_alloc_message_on_heap),
                    // OTP-29.1.1: a process that sends to itself holds its own main lock, so
                    // the message and its token are allocated on its own young heap when they
                    // fit.
                    on_heap = message_on_receiver_heap(self, counted, via_prio_alias, seq_token)?;
                    on_own_heap = on_heap.is_some();
                }
                off_heap
            } else {
                match self.try_send_on_receiver_heap(
                    found,
                    sender,
                    pid,
                    counted,
                    via_prio_alias,
                    seq_token,
                )? {
                    None => {
                        self.bump_send_reds(false, words);
                        return Ok(value);
                    }
                    Some(off_heap) => off_heap,
                }
            };
            let node = if let Some(envelope) = on_heap {
                Self::message_node(sender, envelope)
            } else if let crate::seq_trace::SeqState::Token(token) = &mut seq_token.seq {
                let mut envelope =
                    Message::copy_counted(value, words, Some(token.as_mut()), &literals)?;
                if via_prio_alias {
                    envelope = envelope.with_priority();
                }
                envelope.apply_seq_state(std::mem::take(&mut seq_token.seq));
                envelope.alias = seq_token.alias;
                Self::message_node(sender, envelope)
            } else {
                // Port of erts/emulator/beam/erl_message.c (erts_send_message ->
                // erts_alloc_message_heap_state), OTP-29.1.1: an off-heap queue takes the
                // message and its data in one allocation (`ERTS_MSG_COMBINED_HFRAG`); an on-heap
                // receiver that did not take the data on its heap gets a message reference with
                // a heap fragment of its own (`in_message_fragment`).
                let mut node = if receiver_off_heap {
                    Message::node_counted(sender, value, words, &literals)?
                } else {
                    Message::node_heap_frag(sender, value, words, &literals)?
                };
                if let Payload::Message(envelope) = &mut node.payload {
                    envelope.priority = via_prio_alias;
                    envelope.apply_seq_state(std::mem::take(&mut seq_token.seq));
                    envelope.alias = seq_token.alias;
                }
                arinsal_sched::event_node_set_tag(&mut node);
                node
            };
            (node, words)
        };
        let node = envelope;
        let delivered = match found {
            Some((esdp, rp)) => {
                let shared = on_own_heap && value.is_pointer();
                // erts_send_message -> erts_queue_proc_message, a process sending to itself
                // included: its notify finds it active and schedules nothing.
                let delivered = arinsal_sched::erts_queue_message(esdp, rp, node);
                // A buffered message names a term on this heap. Publish it before anything
                // can collect, so the signal queue holds it as a root.
                if shared {
                    arinsal_sched::erts_proc_sig_send_pending(esdp);
                }
                delivered
            }
            // Port of erts/emulator/beam/erl_message.c:698 (erts_send_message from a BIF called
            // by JIT code, with the scheduler data of the calling scheduler), OTP-29.1.1. A
            // process sending to itself is running: erts_proc_notify_new_message
            // (erl_proc_sig_queue.h:2080) schedules nothing, so no run queue is needed.
            None => {
                if pid == sender
                    && let Some(probe) = self.signal_probe()
                {
                    probe.send_self_node(pid, node)
                } else {
                    self.runtime
                        .as_ref()
                        .ok_or_else(|| VmError::Unsupported("send requires a scheduler".into()))?
                        .scheduler()?
                        .send_node(pid, node)
                }
            }
        };
        match delivered {
            Ok(()) | Err(arinsal_sched::Error::NoProcess) => {
                self.bump_send_reds(pid == sender, words);
                Ok(value)
            }
            Err(error) => Err(VmError::Unsupported(format!("send: {error}"))),
        }
    }

    /// Charge the sender one reduction per `ERTS_MSG_COPY_WORDS_PER_REDUCTION` words copied,
    /// at most one slice. A process sending to itself with an on-heap queue copies nothing.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message, the `BUMP_REDS` after
    // `erts_queue_proc_message`), OTP-29.1.1.
    /// A new reference id from the running scheduler's `ErtsSchedulerData`.
    // Port of erts/emulator/beam/erl_bif_unique.h:170-177 (`erts_sched_make_ref_in_array`),
    // OTP-29.1.1.
    #[inline]
    pub(crate) fn next_ref(&self) -> u64 {
        arinsal_sched::erts_proc_sched_data_ref(self, |esdp| {
            arinsal_sched::unique::ordinary_ref_key(esdp.erts_sched_make_ref_in_array())
        })
        .unwrap_or_else(arinsal_sched::unique::next_ref_id)
    }

    fn bump_send_reds(&mut self, to_self: bool, words: usize) {
        if to_self
            && self.message_queue_data() != MessageQueueData::OffHeap
            && !crate::seq_trace::has_token(self)
        {
            return;
        }
        if words <= ERTS_MSG_COPY_WORDS_PER_REDUCTION {
            return;
        }
        let reds = (words / ERTS_MSG_COPY_WORDS_PER_REDUCTION).min(CONTEXT_REDS as usize) as i32;
        let applied = reds.min(self.heap.abi.fcalls.max(0));
        // BUMP_REDS on FCALLS only: the slice folds it at the context switch, whether the send
        // ran from native code or from a BIF the executor called (`fold_fcalls`).
        self.heap.abi.fcalls -= applied;
    }
}

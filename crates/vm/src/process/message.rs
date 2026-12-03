//! Port of erts/emulator/beam/erl_message.c and erl_message.h, OTP-29.1.1.

use super::*;
use arinsal_term::message::{FragmentMut, MessageHeapBuilder};

mod raw;
pub(super) use raw::exit_signal_data;
pub(crate) use raw::nif_select_signal_data;
pub(super) use raw::schedule_msgq_off_heap;

/// The message type of the signal queues. A message itself has no value: it is `data`,
/// `ERL_MESSAGE_TERM` and `ERL_MESSAGE_TOKEN`, the words 1-3 of its node
/// (`OwnedSignal::message_words`), built there after `erts_alloc_message`. A value of this
/// type is a term a signal carries as its data: the message of a prepared signal, which
/// converts into a message in the signal's own node (`ERTS_MSG_COMBINED_HFRAG`), or a term a
/// system task or RPC argument copied into a heap of its own (`heap`, freed with it).
pub struct Message {
    term: Term,
    heap: Option<arinsal_term::message::NodeFragment>,
}

/// The one word of [`MessageWords::data`].
pub(super) use arinsal_term::message::{MessageData, MessageWords};

impl Message {
    /// `data`, `m[0]` and `m[1]` for the node of a prepared signal being converted into a
    /// message: `ERTS_MSG_COMBINED_HFRAG`, the term built in the signal's inline fragment.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_prepared_sig_to_msg_attached),
    // OTP-29.1.1.
    pub(crate) fn take_prepared_words(&mut self) -> MessageWords {
        debug_assert!(self.heap.is_none());
        MessageWords {
            data: Some(MessageData::combined()),
            term: std::mem::replace(&mut self.term, Term::NON_VALUE),
            token: Term::atom(arinsal_term::atoms::UNDEFINED),
        }
    }

    /// A term copied into a heap fragment of its own, as a system task or an RPC argument
    /// keeps the terms it carries (`copy_struct` into `st->heap`).
    // Port of erts/emulator/beam/erl_process.c (erts_internal_request_system_task_3/4) and
    // bif.c (process_flag_3), OTP-29.1.1.
    pub(crate) fn copy_term(term: Term) -> Self {
        let words = size_object(term);
        if words == 0 {
            return Self { term, heap: None };
        }
        let mut heap = arinsal_term::message::NodeFragment::new_message_buffer(words);
        let term = arinsal_term::copy_struct(term, &mut heap.fragment_mut(), words)
            .expect("a heap fragment sized for the term");
        Self {
            term,
            heap: Some(heap),
        }
    }

    /// Build a scheduler-safe message from a self-contained term snapshot.
    pub(crate) fn from_owned(term: &arinsal_etf::OwnedTerm) -> Result<MessageNode, VmError> {
        let mut heap = ProcessHeap::with_words(4096);
        let term = arinsal_term::from_owned(term, &mut heap)
            .map_err(|error| VmError::Unsupported(format!("owned message term: {error:?}")))?;
        Self::copy_from(term)
    }

    /// `erts_alloc_message(0, NULL)` then `mp->data.heap_frag = new_message_buffer(sz)` and
    /// `copy_struct` of `term` into it: the message node of a send whose receiver is not
    /// known here.
    pub fn copy_from(term: Term) -> Result<MessageNode, VmError> {
        if !term.is_pointer() {
            return Ok(arinsal_sched::erts_alloc_message_term(term));
        }
        // Port of erts/emulator/beam/erl_message.c:824 (erts_send_message),
        // OTP-29.1.1. Exact sizing keeps unused words out of long-lived
        // message fragments.
        // Literals outside the collector's purge area stay shared (copy_struct_litopt).
        let literals = arinsal_term::copy_literal_areas();
        let words = arinsal_term::size_object_litopt(term, &literals);
        Ok(Self::copy_counted(term, words, &literals))
    }

    /// The message of an `enif_send`: `erts_alloc_message(0, NULL)` whose `data.heap_frag` is
    /// the heap-fragment chain the process-independent NIF environment built the term in
    /// (the environment relinquishes the chain when `enif_send` succeeds).
    // Port of erts/emulator/beam/erl_nif.c:815-840 (`erts_create_message_from_nif_env`),
    // OTP-29.1.1.
    pub(crate) fn from_nif_env(
        term: Term,
        heap_frag: Option<arinsal_term::message::NodeFragment>,
    ) -> MessageNode {
        let mut mp = arinsal_sched::erts_alloc_message_term(term);
        mp.message_words_mut().data = heap_frag.map(MessageData::heap_frag);
        mp
    }

    /// `erts_alloc_message(0, NULL)` with `data.heap_frag = bp`, an already built standalone
    /// fragment chain.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_close), OTP-29.1.1.
    pub(crate) fn from_message_buffer(
        term: Term,
        fragment: arinsal_term::message::NodeFragment,
    ) -> MessageNode {
        Self::from_nif_env(term, Some(fragment))
    }

    /// Copy a live VM term into a freshly sized message fragment.
    // Port of erts/emulator/beam/erl_message.c:824 (`erts_send_message`), OTP-29.1.1.
    pub(crate) fn copy_from_infallible(term: Term) -> MessageNode {
        Self::copy_from(term).expect("a live message term has a valid copy layout")
    }

    // Port of erts/emulator/beam/erl_message.c (erts_try_alloc_message_on_heap,
    // in_message_fragment, copy_struct), OTP-29.1.1.
    fn copy_counted(
        term: Term,
        words: usize,
        literals: &arinsal_term::LiteralAreas,
    ) -> MessageNode {
        let mut mp = arinsal_sched::erts_alloc_message_term(term);
        if words != 0 {
            let message = mp.message_words_mut();
            let mut heap_frag = arinsal_term::message::NodeFragment::new_message_buffer(words);
            message.term = arinsal_term::copy_struct_litopt_infallible(
                term,
                &mut heap_frag.fragment_mut(),
                words,
                literals,
            );
            message.data = Some(MessageData::heap_frag(heap_frag));
        }
        mp
    }

    /// The message node of a send: `erts_alloc_message(sz, &hp)` then `copy_struct` into the
    /// node's own heap fragment, so the message and its data are one allocation
    /// (`ERTS_MSG_COMBINED_HFRAG`). `words` is `size_object_litopt(term, literals)`.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message) and erl_message.h
    // (erts_alloc_message), OTP-29.1.1.
    pub(super) fn node_counted(
        from: Pid,
        term: Term,
        words: usize,
        literals: &arinsal_term::LiteralAreas,
    ) -> MessageNode {
        let mut node = arinsal_sched::erts_alloc_message(words);
        node.set_from(from.into());
        let copied = match node.heap_fragment() {
            Some(mut fragment) => {
                arinsal_term::copy_struct_litopt_infallible(term, &mut fragment, words, literals)
            }
            None => term,
        };
        // `ERL_MESSAGE_TERM(mp) = copy_struct(...)`, word 2 of the node.
        node.message_words_mut().term = copied;
        node
    }

    /// Build a NIF readiness message in its own queue node before polling can deliver it.
    // Port of erts/emulator/sys/common/erl_check_io.c:691 (prepare_select_msg), OTP-29.1.1.
    pub(crate) fn nif_select_node(
        fd: Option<std::os::fd::RawFd>,
        words: usize,
        build: impl FnOnce(&mut arinsal_term::message::FragmentMut<'_>) -> Option<Term>,
    ) -> Option<MessageNode> {
        let from = Term::atom(arinsal_term::atoms::SYSTEM);
        // prepare_select_msg reserves two extra words for ErtsNifSelectSignalData.
        let mut node = match fd {
            Some(_) => arinsal_sched::plain_event_node_with_fragment(
                Payload::Signal(Signal::NifSelect),
                words + 2,
            ),
            None => arinsal_sched::erts_alloc_message(words + 2),
        };
        node.set_from(from);
        let mut fragment = node
            .heap_fragment()
            .expect("the select message has a fragment");
        let term = build(&mut fragment)?;
        if let Some(fd) = fd {
            fragment.set_nif_select_data(term, fd);
        } else {
            // prepare_select_msg: `ERL_MESSAGE_TERM(mp) = msg` of the combined message.
            node.message_words_mut().term = term;
        }
        Some(node)
    }

    /// The message of a prepared signal: `ERL_MESSAGE_TERM(mp) = msg`, built in the signal's
    /// inline fragment.
    // Port of erl_proc_sig_queue.c (convert_prepared_sig_to_msg), OTP-29.1.1.
    pub(crate) fn combined_message(term: Term) -> Self {
        Self { term, heap: None }
    }

    /// `send_gen_exit_signal`: one combined block with the token, `from`, the reference (a
    /// DOWN's `u.ref` or the alias the signal is sent to), the reason and the prepared
    /// `{'EXIT', From, Reason}` / `{'DOWN', Ref, Type, From, Reason}`, then
    /// `ErtsExitSignalData`. A reason from another node (`reason` is `THE_NON_VALUE`) is kept
    /// encoded: the `ErtsDistExternal` copy after `ErtsExitSignalData`, or the fragmented
    /// message's buffer as `hfrag.next`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)] // The fields are those of send_gen_exit_signal.
    pub(crate) fn gen_exit_signal(
        op: u32,
        from_tag: Term,
        from: Term,
        from_type: Term,
        alias: bool,
        reference: Term,
        reason: Term,
        dist_ext: Option<crate::dist::DistInput>,
        token: Term,
        normal_kills: bool,
        connection_id: Option<u32>,
        prio: bool,
    ) -> MessageNode {
        use arinsal_term::message::{ExitSignalData, sigtag};

        debug_assert!(reason.is_non_value() == dist_ext.is_some());
        debug_assert!(!alias || reference.is_pointer());
        let mut extra = 0;
        if alias {
            extra |= sigtag::ALTACT_ALIAS;
        }
        if prio {
            extra |= sigtag::ALTACT_PRIO;
        }
        if token != Term::NIL {
            extra |= sigtag::ALTACT_TOKEN;
        }
        let from_words = size_object(from);
        let token_words = size_object(token);
        let reference_words = size_object(reference);
        // `sizeof(ErtsSeqTokenExitSignalData)` with a token, else `sizeof(ErtsExitSignalData)`.
        let tag = sigtag::make_tag(op, sigtag::TYPE_GEN_EXIT, extra);
        let mut words = from_words + token_words + reference_words + ExitSignalData::words(tag);
        let reason_words = if !reason.is_non_value() {
            let reason_words = size_object(reason);
            words += reason_words + if op == sigtag::OP_MONITOR_DOWN { 6 } else { 4 };
            reason_words
        } else {
            if let Some(crate::dist::DistInput::Stack(_)) = dist_ext {
                words += arinsal_term::dist_ext::dist_ext_words(0).expect("descriptor size");
            }
            0
        };
        let mut node = MessageNode::new_gen_exit(tag, words);
        node.set_from(from_tag);
        let mut heap = node.heap_fragment().expect("GEN_EXIT has a fragment");
        let token = arinsal_term::copy_struct(token, &mut heap, token_words)
            .expect("exit fragment sized for token");
        let from = arinsal_term::copy_struct(from, &mut heap, from_words)
            .expect("exit fragment sized for sender");
        let reference = arinsal_term::copy_struct(reference, &mut heap, reference_words)
            .expect("exit fragment sized for reference");
        let (message, reason) = if !reason.is_non_value() {
            let reason = arinsal_term::copy_struct(reason, &mut heap, reason_words)
                .expect("exit fragment sized for reason");
            let message = if op == sigtag::OP_MONITOR_DOWN {
                TermBuilder::new(&mut heap).tuple5(
                    Term::atom(arinsal_term::atoms::DOWN),
                    reference,
                    from_type,
                    from,
                    reason,
                )
            } else {
                TermBuilder::new(&mut heap).tuple3(
                    Term::atom(arinsal_term::atoms::EXIT_2),
                    from,
                    reason,
                )
            };
            (message, reason)
        } else {
            (Term::NON_VALUE, Term::NON_VALUE)
        };
        heap.set_exit_signal_data(
            ExitSignalData {
                message,
                from,
                reason,
                reference: if reference.is_pointer() {
                    reference
                } else {
                    ExitSignalData::link(normal_kills, connection_id)
                },
            },
            (extra & sigtag::ALTACT_TOKEN != 0).then_some(token),
        );
        match dist_ext {
            None => {}
            Some(crate::dist::DistInput::Stack(mut edep)) => heap.place_exit_dist_ext(
                tag,
                crate::natives::external_dist::erts_make_dist_ext_copy(&mut edep),
            ),
            Some(crate::dist::DistInput::Fragmented { external, .. }) => {
                heap.set_exit_dist_ext_hfrag(external);
            }
        }
        node
    }

    /// Prepare a DOWN with a boxed reason before releasing its target monitor.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down),
    // OTP-29.1.1.
    pub(crate) fn monitor_down_signal(
        target: &crate::proc_create::ProcessMonitor,
        from: Term,
        reason: Term,
    ) -> MessageNode {
        let monitor = target.view();
        let from_type = if from.is_port() {
            arinsal_term::atoms::PORT
        } else {
            arinsal_term::atoms::PROCESS
        };
        let name = monitor.port_name();
        let mut scratch = [0; 3];
        let monitored = name.map_or(from, |name| {
            let node = crate::atom_cache::put(crate::node_tables::this_node().0);
            arinsal_term::tuple2_at(scratch.as_mut_ptr(), Term::atom(name), node)
        });
        Self::gen_exit_signal(
            arinsal_term::message::sigtag::OP_MONITOR_DOWN,
            from,
            monitored,
            Term::atom(from_type),
            false,
            monitor.reference_term(),
            reason,
            None,
            Term::NIL,
            false,
            None,
            false,
        )
    }

    /// Prepare a linked EXIT message and its signal data in one allocation.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_link_exit and
    // erts_proc_sig_send_link_exit_noconnection), OTP-29.1.1.
    pub(crate) fn link_exit_signal(
        from_tag: Term,
        from: Term,
        reason: Term,
        connection_id: Option<u32>,
        token: Term,
    ) -> MessageNode {
        Self::gen_exit_signal(
            arinsal_term::message::sigtag::OP_EXIT_LINKED,
            from_tag,
            from,
            Term::atom(arinsal_term::atoms::PROCESS),
            false,
            Term::NIL,
            reason,
            None,
            token,
            false,
            connection_id,
            false,
        )
    }

    /// The message of a send to an on-heap receiver that could not take it on its heap:
    /// `erts_alloc_message(0, NULL)` (a message reference) plus `new_message_buffer(sz)` as
    /// `data.heap_frag`, then `copy_struct` into the buffer. `words` is
    /// `size_object_litopt(term, literals)`.
    // Port of erts/emulator/beam/erl_message.c (erts_try_alloc_message_on_heap,
    // in_message_fragment), OTP-29.1.1.
    pub(super) fn node_heap_frag(
        from: Pid,
        term: Term,
        words: usize,
        literals: &arinsal_term::LiteralAreas,
    ) -> MessageNode {
        let mut mp = Self::copy_counted(term, words, literals);
        mp.set_from(from.into());
        mp
    }

    /// A node for a message built directly in its own inline heap fragment: the driver's
    /// `erts_factory_message_create` takes `erts_alloc_message_heap(need)`, builds the term
    /// there and keeps the combined node. `build` returns the term, or `None` when it cannot.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_message_create, erts_alloc_message_heap)
    // and io.c (driver_deliver_term), OTP-29.1.1.
    pub(crate) fn node_built(
        words: usize,
        build: impl FnOnce(&mut arinsal_term::message::FragmentMut<'_>) -> Option<(Pid, Term)>,
    ) -> Option<(Pid, MessageNode)> {
        let mut node = arinsal_sched::erts_alloc_message(words);
        let (to, term) = build(&mut node.heap_fragment()?)?;
        node.set_from(to.into());
        node.message_words_mut().term = term;
        Some((to, node))
    }

    /// Build and queue a message for the receiver found by the caller's process lookup.
    // Port of erts/emulator/beam/erl_process.h (erts_alloc_message_heap) and
    // erl_message.c (erts_try_alloc_message_on_heap), OTP-29.1.1.
    pub(crate) fn alloc_message_heap(
        receiver: &arinsal_sched::ProcRef<Process>,
        current: Option<&mut Process>,
        from: Term,
        words: usize,
        build: impl FnOnce(&mut MessageHeapBuilder<'_>) -> Term,
        queue: impl FnOnce(MessageNode),
    ) {
        let mut state = receiver.proc_state().load(Ordering::Relaxed);
        let mut build_and_queue = Some((build, queue));
        erts_alloc_message_heap_state(receiver, current, &mut state, words, |process| {
            let (build, queue) = build_and_queue.take().expect("one message allocation");
            let term = MessageHeapBuilder::with_process_heap(&mut process.heap, words, build);
            crate::trace_bp::adjust_memory_break(process, -(words as i64));
            let mut mp = arinsal_sched::erts_alloc_message_term(term);
            mp.set_from(from);
            queue(mp);
        });
        if let Some((build, queue)) = build_and_queue {
            queue(Self::alloc_message_fragment(
                from,
                words,
                state & arinsal_sched::psflg::OFF_HEAP_MSGQ != 0,
                |fragment| fragment.build_message_heap(build),
            ));
        }
    }

    /// Build and close a message factory, undoing the heap allocation if the build fails.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_message_create,
    // erts_factory_undo, erts_factory_trim_and_close), OTP-29.1.1.
    pub(crate) fn factory_message_create(
        receiver: &arinsal_sched::ProcRef<Process>,
        from: Term,
        words: usize,
        build: impl FnOnce(&mut MessageHeapBuilder<'_>) -> Option<Term>,
        queue: impl FnOnce(MessageNode),
    ) -> bool {
        let mut state = receiver.proc_state().load(Ordering::Relaxed);
        let mut build_and_queue = Some((build, queue));
        let mut built = false;
        erts_alloc_message_heap_state(receiver, None, &mut state, words, |process| {
            let (build, queue) = build_and_queue.take().expect("one message allocation");
            let mark = process.heap.factory_mark();
            crate::trace_bp::adjust_memory_break(process, -(words as i64));
            let term = MessageHeapBuilder::with_process_heap(&mut process.heap, words, build);
            let Some(term) = term else {
                process.heap.factory_undo(mark);
                return;
            };
            let mut mp = arinsal_sched::erts_alloc_message_term(term);
            mp.set_from(from);
            queue(mp);
            built = true;
        });
        if let Some((build, queue)) = build_and_queue {
            let mut node = Self::alloc_message_fragment(
                from,
                words,
                state & arinsal_sched::psflg::OFF_HEAP_MSGQ != 0,
                |fragment| {
                    fragment
                        .build_message_heap(build)
                        .unwrap_or(Term::NON_VALUE)
                },
            );
            if node.message_words().term.is_non_value() {
                return false;
            }
            Self::factory_trim_and_close(&mut node);
            queue(node);
            return true;
        }
        built
    }

    /// Build a message in the fragment selected by `erts_alloc_message_heap_state`.
    // Port of erts/emulator/beam/erl_message.c:668-688 (erts_try_alloc_message_on_heap), OTP-29.1.1.
    pub(crate) fn alloc_message_fragment(
        from: Term,
        words: usize,
        off_heap: bool,
        build: impl FnOnce(&mut FragmentMut<'_>) -> Term,
    ) -> MessageNode {
        if off_heap {
            let mut node = arinsal_sched::erts_alloc_message(words);
            node.set_from(from);
            let term = build(&mut node.heap_fragment().expect("inline heap fragment"));
            node.message_words_mut().term = term;
            node
        } else {
            // in_message_fragment: `erts_alloc_message(0, NULL)`, then
            // `mp->data.heap_frag = new_message_buffer(sz)`.
            let mut node = arinsal_sched::erts_alloc_message(0);
            node.set_from(from);
            let message = node.message_words_mut();
            let mut fragment = arinsal_term::message::NodeFragment::new_message_buffer(words);
            message.term = build(&mut fragment.fragment_mut());
            message.data = Some(MessageData::heap_frag(fragment));
            node
        }
    }

    /// Close a message heap factory, trimming unused words before the message is queued.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_trim_and_close), OTP-29.1.1.
    pub(crate) fn factory_trim_and_close(node: &mut MessageNode) {
        let message = node.message_words_mut();
        if !message.combined() {
            let mut fragment = message
                .take_heap_frag()
                .expect("standalone message fragment");
            fragment.resize_to_used(&mut message.term);
            message.data = Some(MessageData::heap_frag(fragment));
            return;
        }
        let mut term = message.term;
        node.shrink_message(&mut term);
        node.message_words_mut().term = term;
    }

    /// A message whose term was built in `heap`, its own heap fragment
    /// (`erts_alloc_message(hsz, &hp)`).
    // Port of erts/emulator/beam/erl_message.c (erts_alloc_message), OTP-29.1.1.
    pub(crate) fn from_heap_block(
        term: Term,
        heap: arinsal_term::message::MessageHeapBlock,
    ) -> MessageNode {
        if heap.is_empty() {
            // Nothing was built: an immediate or literal term (`data.attached == NULL`).
            return arinsal_sched::erts_alloc_message_term(term);
        }
        Self::from_message_buffer(term, heap.into_fragment())
    }

    /// `msg` and `bp` of an `ErtsSysMsgQ`: `bp = new_message_buffer(size_object(msg))` and
    /// `copy_struct` of `term` into it.
    // Port of erts/emulator/beam/erl_trace.c (send_sys_msg_proc callers), OTP-29.1.1.
    pub(crate) fn system_message(term: Term) -> (Term, Option<arinsal_term::message::MessageHeap>) {
        let words = size_object(term);
        if words == 0 {
            return (term, None);
        }
        let mut bp = arinsal_term::message::NodeFragment::new_message_buffer(words);
        let term = arinsal_term::copy_struct(term, &mut bp.fragment_mut(), words)
            .expect("message buffer sized for the term");
        (term, Some(arinsal_term::message::MessageHeap::Node(bp)))
    }

    /// [`Message::system_message`] of a self-contained term snapshot.
    pub(crate) fn system_message_owned(
        term: &arinsal_etf::OwnedTerm,
    ) -> Result<(Term, Option<arinsal_term::message::MessageHeap>), VmError> {
        let mut heap = ProcessHeap::with_words(4096);
        let term = arinsal_term::from_owned(term, &mut heap)
            .map_err(|error| VmError::Unsupported(format!("owned message term: {error:?}")))?;
        Ok(Self::system_message(term))
    }

    /// The dispatcher's message of an `ErtsSysMsgQ`: `erts_alloc_message(0, NULL)` with
    /// `data.heap_frag = bp`.
    // Port of erts/emulator/beam/erl_trace.c (sys_msg_dispatcher_func, queue_message), OTP-29.1.1.
    pub(crate) fn from_system_message(
        term: Term,
        heap: Option<arinsal_term::message::MessageHeap>,
    ) -> MessageNode {
        match heap {
            Some(arinsal_term::message::MessageHeap::Heap(heap)) => {
                Self::from_heap_block(term, heap)
            }
            Some(arinsal_term::message::MessageHeap::Node(node)) => {
                Self::from_nif_env(term, Some(node))
            }
            None => arinsal_sched::erts_alloc_message_term(term),
        }
    }

    /// The `{Area, How, Target}` request of a literal-area copy, in a heap fragment that the
    /// handler extends with its reply.
    // Port of erts/emulator/beam/beam_bif_load.c:1750-1787 (`erts_proc_sig_send_cla_request`), OTP-29.1.1.
    pub(crate) fn literal_copy_request(
        area: Term,
        how: arinsal_sched::LiteralCopyHow,
        target: Pid,
    ) -> Result<Self, VmError> {
        let target = target
            .to_term()
            .ok_or_else(|| VmError::Unsupported("invalid literal-copy target pid".into()))?;
        let mut heap = arinsal_term::message::MessageHeapBlock::with_words(
            size_object(area).saturating_add(8),
        );
        let area = copy_term(area, &mut heap)
            .map_err(|error| VmError::Unsupported(format!("literal-copy area: {error:?}")))?;
        let request = TermBuilder::new(&mut heap)
            .tuple(&[
                area,
                Term::atom(match how {
                    arinsal_sched::LiteralCopyHow::Init => arinsal_term::atoms::INIT,
                    arinsal_sched::LiteralCopyHow::CheckGc => arinsal_term::atoms::CHECK_GC,
                    arinsal_sched::LiteralCopyHow::NeedGc => arinsal_term::atoms::NEED_GC,
                }),
                target,
            ])
            .map_err(|error| VmError::Unsupported(format!("literal-copy request: {error:?}")))?;
        Ok(Self {
            term: request,
            heap: Some(heap.into_fragment()),
        })
    }

    /// Append the collector reply to its original request fragment, which becomes the
    /// reply message's `data.heap_frag`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8083 (`send_cla_reply`), OTP-29.1.1.
    pub(crate) fn literal_copy_reply(self, result: Term) -> MessageNode {
        let mut fragment = self
            .heap
            .expect("a literal-copy signal retains its request heap fragment");
        let reply = TermBuilder::new(&mut fragment.fragment_mut()).tuple3(
            Term::atom(arinsal_term::atoms::COPY_LITERALS),
            self.term,
            result,
        );
        Self::from_message_buffer(reply, fragment)
    }

    /// The term of a signal handled by `process`, its heap kept with the process
    /// (`erts_link_mbuf_to_proc`). The words are never copied onto the young heap: signals
    /// are also handled while a dirty scheduler builds at `HEAP_TOP`.
    // Port of erts/emulator/beam/erl_message.c:563 (erts_link_mbuf_to_proc), OTP-29.1.1.
    pub(crate) fn decode_into(self, process: &mut Process) -> Result<Term, VmError> {
        if let Some(heap_frag) = self.heap {
            process.heap.link_message_buffer(heap_frag);
        }
        Ok(self.term)
    }

    /// The carried term, read in place.
    pub(crate) fn term(&self) -> Term {
        self.term
    }
}

impl arinsal_sched::SignalMessage for Message {
    type MonitorData = crate::proc_create::ProcessMonitorData;
    type Tracer = crate::trace::Tracer;
    type TraceSession = crate::TraceSessionPointer;
    type TraceSessionOwner = crate::TraceSessionRef;
    type MonitorHalf = crate::proc_create::ProcessMonitor;
    type SysTask = crate::signals::Pending;
    // `p->state` is `NativeAbi.state` of the process prefix (PROCESS_STATE_OFFSET).
    const STATE_WORD_DELTA: Option<isize> =
        Some(arinsal_sched::state_word_delta::<crate::Process>());

    fn monitor_reference(half: &Self::MonitorHalf) -> u64 {
        half.view().reference()
    }

    fn trace_session_owner(session: &Self::TraceSession) -> Option<Self::TraceSessionOwner> {
        session.reference()
    }

    /// `erts_proc_sig_handle_incoming` reads the host structure by `ERTS_PROC_SIG_OP(tag)`: a
    /// monitor, demonitor or monitor-down signal is a monitor half, a link a link half, an
    /// unlink or its acknowledgement an unlink operation.
    unsafe fn take_host(tag: usize, header: std::ptr::NonNull<u8>) -> arinsal_sched::Signal<Self> {
        use arinsal_term::message::sigtag;
        type Half = crate::proc_create::ProcessMonitorData;
        // SAFETY: the contract of `SignalMessage::take_host`, passed on to the host's owner.
        let event: Event<Message> = unsafe {
            match sigtag::op(tag) {
                sigtag::OP_MONITOR
                | sigtag::OP_DEMONITOR
                | sigtag::OP_MONITOR_DOWN
                | sigtag::OP_LINK => Half::take_host(tag, header),
                sigtag::OP_UNLINK | sigtag::OP_UNLINK_ACK => {
                    crate::monitor_link::UnlinkOp::take_host::<
                        crate::proc_create::MonitorInfo,
                        crate::proc_create::OriginMonitor,
                        Event<Message>,
                    >(tag, header)
                }
                sigtag::OP_GROUP_LEADER => {
                    return arinsal_sched::Signal::GroupLeader(
                        arinsal_sched::GroupLeaderRequest::take_host(header),
                    );
                }
                op => unreachable!("signal op {op} is not host-overlaid"),
            }
        };
        match event.payload {
            Payload::Signal(signal) => signal,
            _ => unreachable!("a host-overlaid node holds a signal"),
        }
    }

    /// The monitor and demonitor signals are the monitor halves' own nodes, in the data both
    /// halves share (erl_proc_sig_queue.c, erts_proc_sig_send_monitor and
    /// erts_proc_sig_send_demonitor queue the `ErtsMonitor` itself), so they allocate nothing.
    fn signal_node(
        from_term: Term,
        signal: arinsal_sched::Signal<Self>,
    ) -> arinsal_sched::OwnedSignal<Event<Self>> {
        use crate::proc_create::ProcessMonitorData;
        let signal = match signal {
            arinsal_sched::Signal::ProcessInfo(request) => return request.into_signal(),
            arinsal_sched::Signal::MonitorDownHalf { half, reason } => {
                return ProcessMonitorData::half_down_signal(half, reason);
            }
            signal => signal,
        };
        if let arinsal_sched::Signal::Unlink { from, id } = signal {
            return crate::monitor_link::UnlinkOp::new(from, id).into_signal::<
                crate::proc_create::MonitorInfo,
                crate::proc_create::OriginMonitor,
                Event<Message>,
            >(false);
        }
        if let arinsal_sched::Signal::UnlinkAckSignal { from, id } = signal {
            return crate::monitor_link::UnlinkOp::new(from, id).into_signal::<
                crate::proc_create::MonitorInfo,
                crate::proc_create::OriginMonitor,
                Event<Message>,
            >(true);
        }
        use crate::monitor_link::node_type::MONITOR_RESOURCE;
        match signal {
            arinsal_sched::Signal::Monitor { half }
                if (from_term.is_pid() || half.view().kind() == MONITOR_RESOURCE)
                    && half.view().is_target()
                    && half.origin_id() == from_term =>
            {
                ProcessMonitorData::half_signal(half)
            }
            arinsal_sched::Signal::DemonitorOrigin(half)
                if (from_term.is_pid() || half.view().kind() == MONITOR_RESOURCE)
                    && !half.view().is_target() =>
            {
                ProcessMonitorData::half_signal(half)
            }
            signal => arinsal_sched::plain_event_node(Payload::Signal(signal)),
        }
    }

    fn monitor_signal_origin(signal: &arinsal_sched::OwnedSignal<Event<Self>>) -> Term {
        if signal.is_host() {
            return crate::monitor_link::queued_monitor_origin(signal.raw_header());
        }
        match &signal.payload {
            Payload::Signal(Signal::Monitor { half }) => half.origin_id(),
            _ => unreachable!("a held process monitor"),
        }
    }
}

/// Where a message `c_p` builds to itself, `sz` words long, goes while it handles a signal:
/// `None` is its young heap, which has room; otherwise a heap fragment of the message's own.
/// `state` is `c_p->state`. The heap of an exiting or dirty running process is volatile (a
/// dirty scheduler builds at `HEAP_TOP` without the main lock), so such a message never
/// touches it.
// Port of erts/emulator/beam/erl_process.h:2879 (erts_alloc_message_heap_state) and
// erl_message.c:621 (erts_try_alloc_message_on_heap, main lock held), OTP-29.1.1.
pub(crate) fn erts_alloc_message_heap(
    c_p: &Process,
    state: u32,
    sz: usize,
) -> Option<arinsal_term::message::MessageHeapBlock> {
    (!erts_try_alloc_message_on_heap(c_p, state, sz))
        .then(|| arinsal_term::message::MessageHeapBlock::with_words(sz))
}

/// Whether a message fits on the locked receiver's heap.
// Port of erts/emulator/beam/erl_message.c:635-641 (erts_try_alloc_message_on_heap), OTP-29.1.1.
pub(crate) fn erts_try_alloc_message_on_heap(c_p: &Process, state: u32, sz: usize) -> bool {
    use arinsal_sched::psflg;
    state & (psflg::OFF_HEAP_MSGQ | psflg::VOLATILE_HEAP) == 0
        && c_p.heap.gc_enabled()
        && c_p.heap.halloc_words_left().is_some_and(|left| left > sz)
}

/// Run the on-heap allocation under MAIN. On a fragment allocation, preserve the
/// state read that determines whether the message and fragment share an allocation.
// Port of erts/emulator/beam/erl_process.h (erts_alloc_message_heap_state) and
// erl_message.c (erts_try_alloc_message_on_heap), OTP-29.1.1.
#[inline]
pub(crate) fn erts_alloc_message_heap_state(
    receiver: &arinsal_sched::ProcRef<Process>,
    current: Option<&mut Process>,
    state: &mut u32,
    words: usize,
    on_heap: impl FnOnce(&mut Process),
) -> bool {
    use arinsal_sched::psflg;
    if *state & (psflg::OFF_HEAP_MSGQ | psflg::VOLATILE_HEAP) != 0 {
        return false;
    }
    let initial_state = *state;
    let try_on_heap = |process: &mut Process, locked_state| {
        *state = locked_state;
        // After try-lock, erl_message.c retests VOLATILE_HEAP and the heap limit.
        if !erts_try_alloc_message_on_heap(process, locked_state & !psflg::OFF_HEAP_MSGQ, words) {
            return false;
        }
        on_heap(process);
        true
    };
    if let Some(process) = current {
        try_on_heap(process, initial_state)
    } else {
        arinsal_sched::erts_proc_trylock_main(receiver, try_on_heap).unwrap_or(false)
    }
}

/// `erts_queue_dist_message(rcvr, rcvr_locks, dist_ext, hfrag, token, from)`: queue a
/// distribution message on `rcvr` without decoding it; the receiver decodes it when it takes
/// the message (`erts_proc_sig_decode_dist`).
// Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
pub(crate) fn erts_queue_dist_message(
    sched: &arinsal_sched::Scheduler<Process>,
    rcvr: Pid,
    dist_ext: crate::dist::DistInput,
    token: Term,
    from: Term,
) {
    let node = Term::atom(dist_ext.dep);
    let mp = match dist_ext {
        // Fragmented message, a message reference (`erts_alloc_message(0, NULL)`) with
        // `ERL_MESSAGE_TERM(mp) = THE_NON_VALUE` and `data.heap_frag = hfrag`, the control
        // fragment that holds the token and the `ErtsDistExternal` after its used words.
        crate::dist::DistInput::Fragmented { external, .. } => {
            let mut mp = MessageNode::new_message(
                MessageWords::dist_external_fragmented(external, token),
                0,
            );
            mp.set_from(node);
            mp
        }
        // Un-fragmented message, the token and the dist ext in the message's own fragment.
        crate::dist::DistInput::Stack(mut edep) => MessageNode::new_dist_message(
            node,
            token,
            crate::natives::external_dist::erts_make_dist_ext_copy(&mut edep),
        ),
    };
    sched.erts_queue_dist_message(rcvr, from, mp);
}

/// `erts_proc_sig_decode_dist(proc, proc_locks, msgp, force_off_heap)`: decode the payload of
/// an external message into a new message buffer attached to the message, replacing
/// `THE_NON_VALUE` with the term. `false` for a payload that does not decode (the connection
/// is killed and the caller removes the message).
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
pub(crate) fn erts_proc_sig_decode_dist(
    runtime: Option<&Runtime>,
    msgp: super::message_queue::MessageNodePtr,
    _force_off_heap: bool,
) -> bool {
    let Some(edep) = MessageNode::message_words_mut_of(msgp).dist_ext_mut() else {
        return false;
    };
    let Some((msg, hfrag)) = decode_dist_ext_buffer(runtime, edep, 0) else {
        return false;
    };
    MessageNode::set_decoded_dist_of(msgp, msg, hfrag);
    true
}

/// The decode steps of `erts_proc_sig_decode_dist`: `need` (`edep->heap_size`, or the size
/// pass), `new_message_buffer(need + extra)` and `erts_decode_dist_ext` into it. `None` is a
/// bad signal.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
fn decode_dist_ext_buffer(
    runtime: Option<&Runtime>,
    edep: &mut arinsal_term::dist_ext::ExternalHeader,
    extra: usize,
) -> Option<(Term, arinsal_term::message::NodeFragment)> {
    use crate::natives::external_dist::{erts_decode_dist_ext, erts_decode_dist_ext_size};
    let need = if edep.heap_size >= 0 {
        edep.heap_size
    } else {
        edep.join_payload_fragments();
        let need = erts_decode_dist_ext_size(runtime, edep, true);
        if need < 0 {
            // bad signal; remove it...
            return None;
        }
        edep.heap_size = need;
        need
    } as usize;
    let mut hfrag = arinsal_term::message::NodeFragment::new_message_buffer(need + extra);
    let msg = {
        let mut target = hfrag.fragment_mut();
        let mut factory = arinsal_term::HeapReservation::new(&mut target, need);
        erts_decode_dist_ext(runtime, &mut factory, edep, true)
    };
    // erts_factory_undo: the buffer is freed with `hfrag`.
    Some((msg?, hfrag))
}

/// `erts_proc_sig_decode_dist` of an exit or DOWN signal from another node
/// (`ERTS_SIG_IS_GEN_EXIT_EXTERNAL`): the reason is decoded into a new buffer with the
/// `{'EXIT', From, Reason}` / `{'DOWN', Ref, process, From, Reason}` after it, which become
/// `xsigd->reason` and `xsigd->message`; the buffer is chained after the inline fragment.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist, non-message
// signal), OTP-29.1.1.
pub(super) fn erts_proc_sig_decode_dist_exit(
    runtime: Option<&Runtime>,
    tag: usize,
    mut fragment: arinsal_term::message::FragmentMut<'_>,
) -> bool {
    use arinsal_term::message::sigtag;
    let data = exit_signal_data(&fragment);
    let down = sigtag::op(tag) == sigtag::OP_MONITOR_DOWN;
    let Some((msg, mut hfrag)) = decode_dist_ext_buffer(
        runtime,
        fragment.exit_dist_ext(tag),
        if down { 6 } else { 4 },
    ) else {
        return false;
    };
    let message = {
        let mut heap = hfrag.fragment_mut();
        if down {
            TermBuilder::new(&mut heap).tuple5(
                Term::atom(arinsal_term::atoms::DOWN),
                data.reference,
                Term::atom(arinsal_term::atoms::PROCESS),
                data.from,
                msg,
            )
        } else {
            TermBuilder::new(&mut heap).tuple3(
                Term::atom(arinsal_term::atoms::EXIT_2),
                data.from,
                msg,
            )
        }
    };
    fragment.set_decoded_exit(tag, message, msg, hfrag);
    true
}

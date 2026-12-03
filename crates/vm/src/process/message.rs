//! Port of erts/emulator/beam/erl_message.c and erl_message.h, OTP-29.1.1.

use super::*;

mod raw;
pub(super) use raw::exit_signal_data;
pub(crate) use raw::nif_select_signal_data;
pub(super) use raw::schedule_msgq_off_heap;

/// A sender-owned copy that can cross scheduler threads without accessing the
/// destination process heap.
pub struct Message {
    /// `data`, `ERL_MESSAGE_TERM` and `ERL_MESSAGE_TOKEN`: the words 1-3 of a message node
    /// (erl_message.h `ERL_MESSAGE_REF_FIELDS__`). They are here only while the message is
    /// built or carried as the data of a signal; a message node holds them in its own words
    /// (`OwnedSignal::message_words`).
    pub(super) m: MessageWords,
    /// When set, the receiver inserts this into the priority section of its
    /// private message queue (OTP 28+ priority messages).
    pub(super) priority: bool,
    /// The alias in the ALTACT signal's data, or NIL.
    pub(super) alias: Term,
    /// `ErtsExitSignalData.u.link.flags & ERTS_SIG_LNK_X_FLAG_NORMAL_KILLS` for exit signals.
    pub(super) normal_kills: bool,
}

/// The one word of [`MessageWords::data`].
pub(super) use arinsal_term::message::{
    MessageData, MessageFragment, MessageFragmentBox, MessageWords,
};

impl std::ops::Deref for Message {
    type Target = MessageWords;

    #[inline(always)]
    fn deref(&self) -> &MessageWords {
        &self.m
    }
}

impl std::ops::DerefMut for Message {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut MessageWords {
        &mut self.m
    }
}

pub(super) fn system_fragment(fragment: MessageFragment) -> MessageFragmentBox {
    MessageFragmentBox::boxed(fragment)
}

impl Message {
    /// `data`, `m[0]` and `m[1]` for the node of a prepared signal being converted into a
    /// message (erl_proc_sig_queue.c, convert_prepared_sig_to_msg_attached): the signal's
    /// own data (priority, alias, exit flags) is consumed by the conversion.
    pub(crate) fn take_prepared_words(&mut self) -> MessageWords {
        self.priority = false;
        self.alias = Term::NIL;
        self.normal_kills = false;
        std::mem::replace(&mut self.m, MessageWords::immediate(Term::NON_VALUE))
    }

    /// Store the distribution control's reference in the message's fragment.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_altact_msg,
    // send_gen_exit_signal), OTP-29.1.1.
    pub(crate) fn store_dist_ref(&mut self, reference: Term) -> Term {
        let fragment = self.fragment_mut().expect("external message data");
        let mut heap = arinsal_term::message::MessageHeapBlock::with_words(size_object(reference));
        let copy = arinsal_term::copy_term_infallible(reference, &mut heap);
        fragment.prepend_heap(heap.into_fragment());
        copy
    }

    /// Store the alias carried by a distributed ALTACT signal.
    pub(crate) fn set_dist_alias(&mut self, alias: Term) {
        self.alias = self.store_dist_ref(alias);
    }

    /// Make a normal exit signal terminate its receiver.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1631,1808, OTP-29.1.1.
    pub(crate) fn with_normal_kills(mut self) -> Self {
        self.normal_kills = true;
        self
    }

    /// Roots of an internal message with no attached data: `m[]` of erl_gc.c setup_rootset.
    pub(super) fn visit_heap_roots(&mut self, visit: &mut dyn FnMut(&mut Term)) {
        visit(&mut self.term);
        if self.alias.is_pointer() {
            visit(&mut self.alias);
        }
        visit(&mut self.token);
    }

    /// Build a scheduler-safe message from a self-contained term snapshot.
    pub(crate) fn from_owned(term: &arinsal_etf::OwnedTerm) -> Result<Self, VmError> {
        let mut heap = ProcessHeap::with_words(4096);
        let term = arinsal_term::from_owned(term, &mut heap)
            .map_err(|error| VmError::Unsupported(format!("owned message term: {error:?}")))?;
        Self::copy_from(term)
    }

    /// Copy the reachable object graph into an envelope owned by the receiver.
    pub fn copy_from(term: Term) -> Result<Self, VmError> {
        if !term.is_pointer() {
            return Ok(Self::immediate(term));
        }
        // Port of erts/emulator/beam/erl_message.c:824 (erts_send_message),
        // OTP-29.1.1. Exact sizing keeps unused words out of long-lived
        // message fragments.
        // Literals outside the collector's purge area stay shared (copy_struct_litopt).
        let literals = arinsal_term::copy_literal_areas();
        let words = arinsal_term::size_object_litopt(term, &literals);
        Ok(Self::copy_counted(term, words, Term::NIL, &literals))
    }

    /// Copy an exit reason and its reference into the same signal data.
    pub(crate) fn copy_with_reference(term: Term, reference: Term) -> (Self, Term) {
        let literals = arinsal_term::copy_literal_areas();
        let words = arinsal_term::size_object_litopt(term, &literals);
        let mut message = Self::copy_counted(term, words, reference, &literals);
        let reference = std::mem::replace(&mut message.alias, Term::NIL);
        (message, reference)
    }

    /// Copy an exit reason and its destination alias into the signal's heap.
    pub(crate) fn copy_with_alias(term: Term, alias: Term) -> Self {
        let literals = arinsal_term::copy_literal_areas();
        let words = arinsal_term::size_object_litopt(term, &literals);
        Self::copy_counted(term, words, alias, &literals)
    }

    /// A message whose term and heap-fragment chain were built in a process-independent NIF
    /// environment. The NIF environment relinquishes this chain when `enif_send` succeeds.
    // Port of erts/emulator/beam/erl_nif.c:815-840 (`erts_create_message_from_nif_env`),
    // OTP-29.1.1.
    pub(crate) fn from_nif_env(
        term: Term,
        heap_frag: Option<arinsal_term::message::NodeFragment>,
    ) -> Self {
        heap_frag.map_or_else(
            || Self::immediate(term),
            |fragment| Self::from_message_buffer(term, fragment),
        )
    }

    /// An ErtsMessage reference to an already built standalone fragment chain.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_close), OTP-29.1.1.
    pub(crate) fn from_message_buffer(
        term: Term,
        fragment: arinsal_term::message::NodeFragment,
    ) -> Self {
        let mut message = Self::immediate(term);
        message.data = Some(MessageData::heap_frag(fragment));
        message
    }

    /// Copy a live VM term into a freshly sized message fragment.
    // Port of erts/emulator/beam/erl_message.c:824 (`erts_send_message`), OTP-29.1.1.
    pub(crate) fn copy_from_infallible(term: Term) -> Self {
        Self::copy_from(term).expect("a live message term has a valid copy layout")
    }

    /// Store a timer's message inline and copy only its non-immediate term into a heap fragment.
    // Port of erts/emulator/beam/erl_hl_timer.c (init_btm_message), OTP-29.1.1.
    pub(crate) fn copy_from_timer(term: Term) -> Result<Self, VmError> {
        let mut message = Self::immediate(term);
        if term.is_pointer() {
            let literals = arinsal_term::copy_literal_areas();
            let words = arinsal_term::size_object_litopt(term, &literals);
            if words != 0 {
                let mut fragment = arinsal_term::message::NodeFragment::new_message_buffer(words);
                let copied =
                    copy_struct_litopt(term, &mut fragment.fragment_mut(), words, &literals)
                        .map_err(|error| {
                            VmError::Unsupported(format!("timer message copy: {error:?}"))
                        })?;
                message.term = copied;
                message.data = Some(MessageData::heap_frag(fragment));
            }
        }
        Ok(message)
    }

    // Port of erts/emulator/beam/erl_message.c (erts_alloc_message_heap, copy_struct), OTP-29.1.1.
    fn copy_counted(
        term: Term,
        words: usize,
        alias: Term,
        literals: &arinsal_term::LiteralAreas,
    ) -> Self {
        let alias_words = size_object(alias);
        if words + alias_words == 0 {
            return Self::immediate(term);
        }
        let mut fragment = arinsal_term::message::MessageHeapBlock::with_words(words + alias_words);
        let term =
            arinsal_term::copy_struct_litopt_infallible(term, &mut fragment, words, literals);
        let alias =
            arinsal_term::copy_struct(alias, &mut fragment, alias_words).expect("alias size");
        Self {
            alias,
            ..Self::from_heap_block(term, fragment)
        }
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
        let mut message = Self::immediate(term);
        if words == 0 {
            return arinsal_sched::plain_message_node(from.into(), message);
        }
        message.data = Some(MessageData::combined());
        let mut node =
            arinsal_sched::plain_event_node_with_fragment(Payload::Message(message), words);
        node.set_from(from.into());
        let copied = {
            let mut fragment = node.heap_fragment().expect("inline heap fragment");
            arinsal_term::copy_struct_litopt_infallible(term, &mut fragment, words, literals)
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
        let payload = match fd {
            Some(_) => Payload::Signal(Signal::NifSelect),
            None => Payload::Message(Self::combined_message(Term::NON_VALUE)),
        };
        // prepare_select_msg reserves two extra words for ErtsNifSelectSignalData.
        let mut node = arinsal_sched::plain_event_node_with_fragment(payload, words + 2);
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

    /// Restore the term of a prepared message while keeping its inline fragment.
    // Port of erl_proc_sig_queue.c (convert_prepared_sig_to_msg), OTP-29.1.1.
    pub(crate) fn combined_message(term: Term) -> Self {
        let mut message = Self::immediate(term);
        message.data = Some(MessageData::combined());
        message
    }

    /// Prepare an EXIT or DOWN whose reason is already available as a term.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)] // The fields are those of send_gen_exit_signal.
    pub(crate) fn gen_exit_signal(
        op: u32,
        from_tag: Term,
        from: Term,
        from_type: Term,
        reference: Option<Term>,
        reason: Term,
        connection_id: Option<u32>,
        token: Term,
    ) -> MessageNode {
        use arinsal_term::message::{ExitSignalData, sigtag};

        let from_words = size_object(from);
        let reason_words = size_object(reason);
        let token_words = size_object(token);
        let reference_words = reference.map_or(0, size_object);
        let message_words = if reference.is_some() { 6 } else { 4 };
        let words = from_words
            + reason_words
            + token_words
            + reference_words
            + message_words
            + ExitSignalData::WORDS;
        let mut node = arinsal_sched::signal_event_node_with_fragment(
            sigtag::make_tag(op, sigtag::TYPE_GEN_EXIT, 0),
            Payload::Message(Self::combined_message(Term::NON_VALUE)),
            words,
        );
        node.set_from(from_tag);
        let mut heap = node.heap_fragment().expect("GEN_EXIT has a fragment");
        // erl_proc_sig_queue.c (send_gen_exit_signal): `ERL_MESSAGE_TOKEN(mp) = copy_struct(token)`.
        let token = arinsal_term::copy_struct(token, &mut heap, token_words)
            .expect("exit fragment sized for token");
        let from = arinsal_term::copy_struct(from, &mut heap, from_words)
            .expect("exit fragment sized for sender");
        let reference = reference.map(|reference| {
            arinsal_term::copy_struct(reference, &mut heap, reference_words)
                .expect("exit fragment sized for reference")
        });
        let reason = arinsal_term::copy_struct(reason, &mut heap, reason_words)
            .expect("exit fragment sized for reason");
        let message = if let Some(reference) = reference {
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
        heap.set_exit_signal_data(ExitSignalData {
            message,
            from,
            reason,
            reference: reference.unwrap_or_else(|| ExitSignalData::link(connection_id)),
        });
        prepared_mut(&mut node).token = token;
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
            Some(monitor.reference_term()),
            reason,
            None,
            Term::NIL,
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
            None,
            reason,
            connection_id,
            token,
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
        alias: Term,
        literals: &arinsal_term::LiteralAreas,
    ) -> MessageNode {
        let mut message = Self::immediate(term);
        let alias_words = size_object(alias);
        if words + alias_words != 0 {
            let mut heap_frag =
                arinsal_term::message::NodeFragment::new_message_buffer(words + alias_words);
            let mut fragment = heap_frag.fragment_mut();
            message.term =
                arinsal_term::copy_struct_litopt_infallible(term, &mut fragment, words, literals);
            message.alias =
                arinsal_term::copy_struct(alias, &mut fragment, alias_words).expect("alias size");
            message.data = Some(MessageData::heap_frag(heap_frag));
        }
        arinsal_sched::plain_message_node(from.into(), message)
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
        let mut message = Self::immediate(Term::NIL);
        if words != 0 {
            message.data = Some(MessageData::combined());
        }
        let mut node =
            arinsal_sched::plain_event_node_with_fragment(Payload::Message(message), words);
        let (to, term) = build(&mut node.heap_fragment()?)?;
        node.set_from(to.into());
        node.message_words_mut().term = term;
        Some((to, node))
    }

    pub(crate) const fn immediate(term: Term) -> Self {
        Self {
            m: MessageWords {
                data: None,
                term,
                token: Term::atom(arinsal_term::atoms::UNDEFINED),
            },
            priority: false,
            alias: Term::NIL,
            normal_kills: false,
        }
    }

    /// Build and queue a message for the receiver found by the caller's process lookup.
    // Port of erts/emulator/beam/erl_process.h (erts_alloc_message_heap) and
    // erl_message.c (erts_try_alloc_message_on_heap), OTP-29.1.1.
    pub(crate) fn alloc_message_heap(
        receiver: &arinsal_sched::ProcRef<Process>,
        current: Option<&mut Process>,
        from: Term,
        words: usize,
        build: impl FnOnce(&mut dyn arinsal_term::HeapAlloc) -> Term,
        queue: impl FnOnce(MessageNode),
    ) {
        let mut state = receiver.proc_state().load(Ordering::Relaxed);
        let mut build_and_queue = Some((build, queue));
        erts_alloc_message_heap_state(receiver, current, &mut state, words, |process| {
            let (build, queue) = build_and_queue.take().expect("one message allocation");
            let term = build(&mut arinsal_term::HeapReservation::new(
                &mut process.heap,
                words,
            ));
            crate::trace_bp::adjust_memory_break(process, -(words as i64));
            queue(arinsal_sched::plain_message_node(
                from,
                Self::immediate(term),
            ));
        });
        if let Some((build, queue)) = build_and_queue {
            queue(Self::alloc_message_fragment(
                from,
                words,
                state & arinsal_sched::psflg::OFF_HEAP_MSGQ != 0,
                |heap| build(heap),
            ));
        }
    }

    /// Build a message in the fragment selected by `erts_alloc_message_heap_state`.
    // Port of erts/emulator/beam/erl_message.c:668-688 (erts_try_alloc_message_on_heap), OTP-29.1.1.
    pub(crate) fn alloc_message_fragment(
        from: Term,
        words: usize,
        off_heap: bool,
        build: impl FnOnce(&mut arinsal_term::message::FragmentMut<'_>) -> Term,
    ) -> MessageNode {
        let mut message = Self::immediate(Term::NIL);
        if off_heap {
            message.data = Some(MessageData::combined());
            let mut node =
                arinsal_sched::plain_event_node_with_fragment(Payload::Message(message), words);
            node.set_from(from);
            let term = build(&mut node.heap_fragment().expect("inline heap fragment"));
            node.message_words_mut().term = term;
            node
        } else {
            let mut fragment = arinsal_term::message::NodeFragment::new_message_buffer(words);
            message.term = build(&mut fragment.fragment_mut());
            message.data = Some(MessageData::heap_frag(fragment));
            arinsal_sched::plain_message_node(from, message)
        }
    }

    /// A message whose term was built in `heap`, its own heap fragment
    /// (`erts_alloc_message(hsz, &hp)`).
    // Port of erts/emulator/beam/erl_message.c (erts_alloc_message), OTP-29.1.1.
    pub(crate) fn from_heap_block(
        term: Term,
        heap: arinsal_term::message::MessageHeapBlock,
    ) -> Self {
        let mut message = Self::immediate(term);
        message.data = Some(MessageData::attached(system_fragment(MessageFragment {
            heap: Some(arinsal_term::message::MessageHeap::Heap(heap)),
            dist_ext: None,
        })));
        message
    }

    /// The term and heap fragment carried by `ErtsSysMsgQ`.
    pub(crate) fn into_system_message(
        mut self,
    ) -> (Term, Option<arinsal_term::message::MessageHeap>) {
        let term = self.term;
        let heap = if let Some(fragment) = self.take_heap_frag() {
            Some(arinsal_term::message::MessageHeap::Node(fragment))
        } else {
            self.fragment_mut()
                .and_then(|fragment| fragment.heap.take())
        };
        (term, heap)
    }

    /// Rebuild the message envelope when the dispatcher delivers its fragment.
    pub(crate) fn from_system_message(
        term: Term,
        heap: Option<arinsal_term::message::MessageHeap>,
    ) -> Self {
        match heap {
            Some(arinsal_term::message::MessageHeap::Heap(heap)) => {
                Self::from_heap_block(term, heap)
            }
            Some(arinsal_term::message::MessageHeap::Node(node)) => {
                Self::from_nif_env(term, Some(node))
            }
            None => Self::immediate(term),
        }
    }

    /// Build the signal envelope that the literal-copy handler will reuse as its reply.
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
        let mut message = Self::immediate(request);
        message.data = Some(MessageData::attached(system_fragment(MessageFragment {
            heap: Some(arinsal_term::message::MessageHeap::Heap(heap)),
            dist_ext: None,
        })));
        Ok(message)
    }

    /// Append the collector reply to its original request fragment.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8083 (`send_cla_reply`), OTP-29.1.1.
    pub(crate) fn literal_copy_reply(mut self, result: Term) -> Self {
        let term = self.term;
        let Some(arinsal_term::message::MessageHeap::Heap(heap)) = self
            .data
            .as_mut()
            .and_then(MessageData::as_attached_mut)
            .and_then(|fragment| fragment.heap.as_mut())
        else {
            panic!("a literal-copy signal retains its request heap fragment");
        };
        self.term = TermBuilder::new(heap).tuple3(
            Term::atom(arinsal_term::atoms::COPY_LITERALS),
            term,
            result,
        );
        self
    }

    /// Mark this envelope for priority insertion at the receiver.
    pub(crate) fn with_priority(mut self) -> Self {
        self.priority = true;
        self
    }

    pub(crate) fn is_priority(&self) -> bool {
        self.priority
    }

    /// The term of a signal handled by `process`, its data kept with the process
    /// (`erts_link_mbuf_to_proc`). The words are never copied onto the young heap: signals
    /// are also handled while a dirty scheduler builds at `HEAP_TOP`.
    // Port of erts/emulator/beam/erl_message.c:563 (erts_link_mbuf_to_proc), OTP-29.1.1.
    pub(crate) fn into_receiver(mut self, process: &mut Process) -> Term {
        debug_assert!(
            !self.combined(),
            "a message with inline data stays in its node"
        );
        if let Some(heap_frag) = self.take_heap_frag() {
            process.heap.link_message_buffer(heap_frag);
            return self.term;
        }
        if self.fragment().is_none() {
            // Immediate, literal, or already placed on this heap
            // (erl_message.c:657, `attached == NULL`).
            return self.term;
        }
        if let Some(fragment) = self.fragment_mut()
            && let Some(heap_fragment) = fragment.heap.take()
        {
            process
                .heap
                .link_message_buffer(heap_fragment.into_fragment());
        }
        self.term
    }

    /// Install this envelope on `process` and return the term now rooted there.
    pub(crate) fn decode_into(self, process: &mut Process) -> Result<Term, VmError> {
        Ok(self.into_receiver(process))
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

    fn take_message_words(&mut self) -> MessageWords {
        debug_assert!(!self.priority && self.alias == Term::NIL);
        std::mem::replace(&mut self.m, MessageWords::immediate(Term::NON_VALUE))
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

impl Message {
    /// The message term for read-only inspection while it waits in a timer.
    pub(crate) fn term(&self) -> Term {
        self.term
    }
}

impl Message {
    /// A distribution message whose payload is still encoded: `ERL_MESSAGE_TERM(mp) =
    /// THE_NON_VALUE` with the `ErtsDistExternal` attached.
    /// A fragmented message keeps the control fragment. An unfragmented message takes
    /// `erts_make_dist_ext_copy(dist_ext)` from its temporary control buffer.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message, the message it
    // builds), OTP-29.1.1.
    // `ERL_MESSAGE_TOKEN(mp) = token`: `NIL` when the operation carried none.
    /// `token_in_data`: the token already lives in the control fragment the message keeps.
    pub(crate) fn dist_external(
        dist_ext: crate::dist::DistInput,
        token: Term,
        token_in_data: bool,
    ) -> Self {
        let mut message = Self::immediate(Term::NON_VALUE);
        let dist_ext = match dist_ext {
            crate::dist::DistInput::Stack(mut edep) => {
                arinsal_term::dist_ext::DistExtFragment::new(
                    crate::natives::external_dist::erts_make_dist_ext_copy(&mut edep),
                )
            }
            crate::dist::DistInput::Fragmented { external, .. } => external,
        };
        message.set_fragment(system_fragment(MessageFragment {
            heap: None,
            dist_ext: Some(dist_ext),
        }));
        if token_in_data {
            message.set_token(token);
        } else {
            message.copy_token(token);
        }
        message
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
    // erl_message.c (erts_queue_dist_message): a fragmented message keeps its token in the
    // control fragment (`hfrag`); an unfragmented one copies it into the message.
    let fragmented = matches!(dist_ext, crate::dist::DistInput::Fragmented { .. });
    let message = Message::dist_external(dist_ext, token, fragmented);
    sched.erts_queue_dist_message(rcvr, from, arinsal_sched::plain_message_node(node, message));
}

/// `erts_proc_sig_decode_dist(proc, proc_locks, msgp, force_off_heap)`: decode the payload of
/// an external message into a new message buffer attached to the message, replacing
/// `THE_NON_VALUE` with the term. `false` for a payload that does not decode (the connection
/// is killed and the caller removes the message).
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
pub(crate) fn erts_proc_sig_decode_dist(
    runtime: Option<&Runtime>,
    msgp: &mut MessageWords,
    _force_off_heap: bool,
) -> bool {
    use crate::natives::external_dist::{erts_decode_dist_ext, erts_decode_dist_ext_size};
    let Some(fragment) = msgp.fragment_mut() else {
        return false;
    };
    let Some(edep) = fragment.dist_ext.as_mut() else {
        return false;
    };
    let need = if edep.heap_size >= 0 {
        edep.heap_size
    } else {
        edep.join_payload_fragments();
        let need = erts_decode_dist_ext_size(runtime, edep, true);
        if need < 0 {
            // bad signal; remove it...
            return false;
        }
        edep.heap_size = need;
        need
    } as usize;
    let mut hfrag = arinsal_term::message::NodeFragment::new_message_buffer(need);
    let msg = {
        let mut target = hfrag.fragment_mut();
        let mut factory = arinsal_term::HeapReservation::new(&mut target, need);
        erts_decode_dist_ext(runtime, &mut factory, edep, true)
    };
    // erts_factory_undo: the buffer is freed with `hfrag`.
    let Some(msg) = msg else {
        return false;
    };
    // erts_free_dist_ext_copy, then the buffer becomes the message's data.
    let external = fragment.dist_ext.take().expect("external message data");
    if external.heap_words() > 0 {
        fragment.prepend_heap(external.into_control_fragment());
    }
    fragment.prepend_heap(hfrag);
    msgp.term = msg;
    true
}

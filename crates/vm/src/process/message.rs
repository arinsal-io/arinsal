//! Port of erts/emulator/beam/erl_message.c and erl_message.h, OTP-29.1.1.

use super::*;

mod raw;
pub(super) use raw::exit_signal_data;
pub(crate) use raw::nif_select_signal_data;
pub(super) use raw::schedule_msgq_off_heap;

/// A sender-owned copy that can cross scheduler threads without accessing the
/// destination process heap.
pub struct Message {
    pub(super) term: Term,
    /// `data` (erl_message.h `ErtsMessageData`): the attached signal data, or the message's
    /// own heap fragment (`data.heap_frag`) after a send to an on-heap receiver whose main
    /// lock or heap was not available (`in_message_fragment`).
    pub(super) data: Option<MessageData>,
    /// When set, the receiver inserts this into the priority section of its
    /// private message queue (OTP 28+ priority messages).
    pub(super) priority: bool,
    /// Sent by a process without a seq_trace token (`ERL_MESSAGE_TOKEN == NIL`).
    pub(super) seq_nil: bool,
    /// The alias the message was sent through, 0 for none (checked when it is handled).
    pub(super) alias: u64,
    /// `ErtsExitSignalData.u.link.flags & ERTS_SIG_LNK_X_FLAG_NORMAL_KILLS` for exit signals.
    pub(super) normal_kills: bool,
    /// The data is in the heap fragment inline in this message's own node
    /// (`data.attached == ERTS_MSG_COMBINED_HFRAG`).
    pub(super) combined: bool,
}

/// The one word of [`Message::data`].
pub(super) type MessageData = arinsal_term::message::MessageData<MessageFragment, 22>;

/// What the sender knows about a message beyond its term: the sequential trace token state
/// and the alias it was sent through.
#[derive(Default)]
pub(super) struct SendMeta {
    pub(super) seq: crate::seq_trace::SeqState,
    pub(super) alias: u64,
}

pub(super) struct MessageFragment {
    pub(super) heap: Option<arinsal_term::message::MessageHeap>,
    pub(super) seq_token: Option<Box<crate::seq_trace::Token>>,
    /// The `ErtsDistExternal` of a distribution message not yet decoded (the term is
    /// `THE_NON_VALUE`); erts keeps it in `data.heap_frag` behind the token.
    pub(super) dist_ext: Option<Box<crate::natives::external_dist::ErtsDistExternal>>,
}

/// A message's attached data, kept in a pointer-stable allocation.
pub(super) type MessageFragmentBox = arinsal_alloc::typed::FixOrBox<MessageFragment, 22>;

pub(super) fn system_fragment(fragment: MessageFragment) -> MessageFragmentBox {
    MessageFragmentBox::boxed(fragment)
}

impl Message {
    /// The attached signal data (`fragment`), unless `data` is a heap fragment.
    pub(super) fn fragment(&self) -> Option<&MessageFragment> {
        self.data.as_ref().and_then(MessageData::as_attached)
    }

    /// [`Message::fragment`], mutably.
    pub(super) fn fragment_mut(&mut self) -> Option<&mut MessageFragment> {
        self.data.as_mut().and_then(MessageData::as_attached_mut)
    }

    /// Attach signal data, replacing what `data` held.
    pub(super) fn set_fragment(&mut self, fragment: MessageFragmentBox) {
        debug_assert!(!self.has_heap_frag(), "data.heap_frag is never replaced");
        self.data = Some(MessageData::attached(fragment));
    }

    /// The used words of `data.heap_frag`.
    pub(super) fn heap_frag_words(&self) -> Option<&[u64]> {
        self.data.as_ref().and_then(MessageData::heap_frag_words)
    }

    /// Total words owned by the message's heap-fragment chain.
    pub(super) fn heap_frag_size(&self) -> usize {
        self.data
            .as_ref()
            .and_then(MessageData::heap_frag_size)
            .unwrap_or(0)
    }

    /// Whether `data` is a heap fragment (`data.heap_frag`).
    pub(super) fn has_heap_frag(&self) -> bool {
        self.heap_frag_words().is_some()
    }

    /// Take `data.heap_frag` out, leaving `data` empty.
    pub(super) fn take_heap_frag(&mut self) -> Option<arinsal_term::message::NodeFragment> {
        match self.data.take()?.into_heap_frag() {
            Ok(fragment) => Some(fragment),
            Err(data) => {
                self.data = Some(data);
                None
            }
        }
    }

    /// Mark a message as having arrived through a process alias.
    pub(crate) fn with_alias(mut self, alias: u64) -> Self {
        self.alias = alias;
        self
    }

    /// Make a normal exit signal terminate its receiver.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1631,1808, OTP-29.1.1.
    pub(crate) fn with_normal_kills(mut self) -> Self {
        self.normal_kills = true;
        self
    }

    /// A message whose term lives on the receiver's heap (sent there by
    /// `erts_try_alloc_message_on_heap`), not in its own fragment.
    fn is_heap_root(&self) -> bool {
        self.term.is_pointer()
            && !self.combined
            && !self.has_heap_frag()
            && self
                .fragment()
                .is_none_or(|fragment| fragment.heap.is_none())
    }

    /// The copy of the sequential trace token that sits on the receiver's heap, a collection
    /// root like the message term.
    pub(super) fn append_heap_roots_mut<'a>(&'a mut self, roots: &mut arinsal_term::GcRootSet<'a>) {
        let heap_root = self.is_heap_root();
        let token_root = self
            .data
            .as_mut()
            .and_then(MessageData::as_attached_mut)
            .filter(|fragment| fragment.heap.is_none())
            .and_then(|fragment| fragment.seq_token.as_mut())
            .filter(|token| token.root().is_pointer())
            .map(|token| token.heap_ref_mut());
        if heap_root {
            roots.push_term(&mut self.term);
        }
        if let Some(token) = token_root {
            roots.push_term(token);
        }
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
        Ok(Self::copy_counted(term, words, None, &literals))
    }

    /// A message whose term and heap-fragment chain were built in a process-independent NIF
    /// environment. The NIF environment relinquishes this chain when `enif_send` succeeds.
    // Port of erts/emulator/beam/erl_nif.c:815-840 (`erts_create_message_from_nif_env`),
    // OTP-29.1.1.
    pub(crate) fn from_nif_env(
        term: Term,
        heap_frag: Option<arinsal_term::message::NodeFragment>,
    ) -> Self {
        let mut message = Self::immediate(term);
        if let Some(heap_frag) = heap_frag {
            message.data = Some(MessageData::heap_frag(heap_frag));
        }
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

    /// `copy_from` when `words` is already `size_object_litopt(term, literals)`. A sequential
    /// trace `token` is copied into the same fragment after the message, and its words count
    /// towards the fragment size.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message, seq trace): the fragment
    // holds the message and then the copied token, OTP-29.1.1.
    pub(super) fn copy_counted(
        term: Term,
        words: usize,
        token: Option<&mut crate::seq_trace::Token>,
        literals: &arinsal_term::LiteralAreas,
    ) -> Self {
        let token_words = token
            .as_deref()
            .map_or(0, crate::seq_trace::Token::heap_words);
        if words + token_words == 0 {
            return Self::immediate(term);
        }
        let mut fragment = arinsal_term::message::MessageHeapBlock::with_words(words + token_words);
        // Size was computed by the caller; copy_struct must not walk the term again
        // (erts_send_message: size_object then copy_struct).
        let term = if words == 0 {
            term
        } else {
            arinsal_term::copy_struct_litopt_infallible(term, &mut fragment, words, literals)
        };
        if let Some(token) = token {
            let copy = token.build_on(&mut fragment);
            *token.heap_ref_mut() = copy;
        }
        Self {
            term,
            data: Some(MessageData::attached(system_fragment(MessageFragment {
                heap: Some(arinsal_term::message::MessageHeap::Heap(fragment)),
                seq_token: None,
                dist_ext: None,
            }))),
            priority: false,
            seq_nil: false,
            alias: 0,
            normal_kills: false,
            combined: false,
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
        message.combined = true;
        let mut node = arinsal_sched::plain_event_node_with_fragment(
            Payload::Message(message, from.into()),
            words,
        );
        let copied = {
            let mut fragment = node.heap_fragment().expect("inline heap fragment");
            arinsal_term::copy_struct_litopt_infallible(term, &mut fragment, words, literals)
        };
        if let Payload::Message(message, _) = &mut node.payload {
            message.term = copied;
        }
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
            None => Payload::Message(Self::combined_message(Term::NON_VALUE), from),
        };
        // prepare_select_msg reserves two extra words for ErtsNifSelectSignalData.
        let mut node = arinsal_sched::plain_event_node_with_fragment(payload, words + 2);
        let mut fragment = node
            .heap_fragment()
            .expect("the select message has a fragment");
        let term = build(&mut fragment)?;
        if let Some(fd) = fd {
            fragment.set_nif_select_data(term, fd);
        } else {
            node.payload = Payload::Message(Self::combined_message(term), from);
        }
        Some(node)
    }

    /// Restore the term of a prepared message while keeping its inline fragment.
    // Port of erl_proc_sig_queue.c (convert_prepared_sig_to_msg), OTP-29.1.1.
    pub(super) fn combined_message(term: Term) -> Self {
        Self {
            combined: true,
            ..Self::immediate(term)
        }
    }

    /// Prepare an EXIT or DOWN whose reason is already available as a term.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)] // The fields are those of send_gen_exit_signal.
    pub(crate) fn gen_exit_signal(
        op: u32,
        from_tag: Term,
        from: Term,
        from_type: Term,
        reference: Option<(u64, Option<Term>)>,
        reason: Term,
        connection_id: Option<u32>,
        mut token: Option<Box<crate::seq_trace::Token>>,
    ) -> MessageNode {
        use arinsal_term::message::{ExitSignalData, sigtag};

        let from_words = size_object(from);
        let reason_words = size_object(reason);
        let token_words = token.as_ref().map_or(0, |token| token.heap_words());
        let message_words = match reference {
            Some((_, creator)) => 6 + if creator.is_some() { 4 } else { 3 },
            None => 4,
        };
        let words = from_words + reason_words + token_words + message_words + ExitSignalData::WORDS;
        let mut node = arinsal_sched::plain_event_node_with_fragment(
            Payload::Message(Self::combined_message(Term::NON_VALUE), from_tag),
            words,
        );
        node.set_tag(sigtag::make_tag(op, sigtag::TYPE_GEN_EXIT, 0));
        let mut heap = node.heap_fragment().expect("GEN_EXIT has a fragment");
        if let Some(token) = token.as_mut() {
            *token.heap_ref_mut() = token.build_on(&mut heap);
        }
        let from = arinsal_term::copy_struct(from, &mut heap, from_words)
            .expect("exit fragment sized for sender");
        let reference = reference.map(|(id, creator)| {
            crate::signals::monitor_reference_term(&mut heap, id, creator)
                .expect("an internal monitor reference")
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
        if let Some(token) = token {
            queued_mut(&mut node).attach_seq_token(token);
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
        let name = monitor.info().name_term();
        let mut scratch = [0; 3];
        let monitored = name.map_or(from, |name| {
            let node = crate::atom_cache::put(crate::node_tables::this_node().0);
            arinsal_term::tuple2_at(scratch.as_mut_ptr(), name, node)
        });
        Self::gen_exit_signal(
            arinsal_term::message::sigtag::OP_MONITOR_DOWN,
            from,
            monitored,
            Term::atom(from_type),
            Some((monitor.reference(), monitor.reference_creator())),
            reason,
            None,
            None,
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
        token: Option<Box<crate::seq_trace::Token>>,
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
        literals: &arinsal_term::LiteralAreas,
    ) -> MessageNode {
        let mut message = Self::immediate(term);
        if words != 0 {
            let mut heap_frag = arinsal_term::message::NodeFragment::new_message_buffer(words);
            message.term = arinsal_term::copy_struct_litopt_infallible(
                term,
                &mut heap_frag.fragment_mut(),
                words,
                literals,
            );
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
        message.combined = words != 0;
        let mut node = arinsal_sched::plain_event_node_with_fragment(
            Payload::Message(message, Pid::from_data(0).into()),
            words,
        );
        let (to, term) = build(&mut node.heap_fragment()?)?;
        if let Payload::Message(message, from) = &mut node.payload {
            *from = to.into();
            message.term = term;
        }
        Some((to, node))
    }

    pub(crate) const fn immediate(term: Term) -> Self {
        Self {
            term,
            data: None,
            priority: false,
            seq_nil: false,
            alias: 0,
            normal_kills: false,
            combined: false,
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
            message.combined = true;
            let mut node = arinsal_sched::plain_event_node_with_fragment(
                Payload::Message(message, from),
                words,
            );
            let term = build(&mut node.heap_fragment().expect("inline heap fragment"));
            if let Payload::Message(message, _) = &mut node.payload {
                message.term = term;
            }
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
        Self {
            term,
            data: Some(MessageData::attached(system_fragment(MessageFragment {
                heap: Some(arinsal_term::message::MessageHeap::Heap(heap)),
                seq_token: None,
                dist_ext: None,
            }))),
            ..Self::immediate(term)
        }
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
        Ok(Self {
            term: request,
            data: Some(MessageData::attached(system_fragment(MessageFragment {
                heap: Some(arinsal_term::message::MessageHeap::Heap(heap)),
                seq_token: None,
                dist_ext: None,
            }))),
            priority: false,
            seq_nil: false,
            alias: 0,
            normal_kills: false,
            combined: false,
        })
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

    /// The seq_trace token the sender attached, if any.
    pub(crate) fn take_seq_token(&mut self) -> Option<Box<crate::seq_trace::Token>> {
        self.fragment_mut()
            .and_then(|fragment| fragment.seq_token.take())
    }

    /// Record what the sender's token state was.
    pub(crate) fn apply_seq_state(&mut self, state: crate::seq_trace::SeqState) {
        match state {
            crate::seq_trace::SeqState::Undefined => {}
            crate::seq_trace::SeqState::Nil => self.seq_nil = true,
            crate::seq_trace::SeqState::Token(token) => self.attach_seq_token(token),
        }
    }

    pub(crate) fn attach_seq_token(&mut self, token: Box<crate::seq_trace::Token>) {
        if let Some(fragment) = self.fragment_mut() {
            fragment.seq_token = Some(token);
        } else {
            self.set_fragment(system_fragment(MessageFragment {
                heap: None,
                seq_token: Some(token),
                dist_ext: None,
            }));
        }
    }

    /// The term of a signal handled by `process`, its data kept with the process
    /// (`erts_save_message_in_proc`). The words are never copied onto the young heap: signals
    /// are also handled while a dirty scheduler builds at `HEAP_TOP`.
    // Port of erts/emulator/beam/erl_message.c:965 (erts_save_message_in_proc), OTP-29.1.1.
    pub(crate) fn into_receiver(mut self, process: &mut Process) -> Term {
        debug_assert!(
            !self.combined,
            "a message with inline data stays in its node"
        );
        if let Some(heap_frag) = self.take_heap_frag() {
            // erts_save_message_in_proc: the fragment is kept with the process.
            process.heap.adopt_message_node(heap_frag);
            return self.term;
        }
        if self.fragment().is_none() {
            // Immediate, literal, or already placed on this heap
            // (erl_message.c:657, `attached == NULL`).
            return self.term;
        }
        if process.heap.is_detached() {
            // The reply being built in the detached heap (handle_process_info) owns its terms:
            // erts frees the request's fragment, so nothing is kept with the process.
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            return if self
                .fragment()
                .is_some_and(|fragment| fragment.heap.is_some())
            {
                arinsal_term::copy_term_litopt_infallible(
                    self.term,
                    &mut heap,
                    &arinsal_term::copy_literal_areas(),
                )
            } else {
                self.term
            };
        }
        if let Some(fragment) = self.fragment_mut()
            && let Some(heap_fragment) = fragment.heap.take()
        {
            process.heap.adopt_message_heap(heap_fragment);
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

    // Port of erts/emulator/beam/erl_nif.c:1046 (enif_send, deferred trace message), OTP-29.1.1.
    fn clear_trace_message_token(&mut self) {
        self.seq_nil = false;
        drop(self.take_seq_token());
    }

    #[inline]
    fn is_altact_msg(&self) -> bool {
        self.priority || self.alias != 0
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
        // A monitor sent as `am_system` (a NIF resource monitor) or by a port is queued
        // as an ordinary node.
        if !from_term.is_pid() {
            return arinsal_sched::plain_event_node(Payload::Signal(signal));
        }
        match signal {
            arinsal_sched::Signal::Monitor { half }
                if half.view().is_target() && half.origin_id() == from_term =>
            {
                ProcessMonitorData::half_signal(half)
            }
            arinsal_sched::Signal::DemonitorOrigin(half) if !half.view().is_target() => {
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
            Payload::Signal(Signal::MonitorOpaque { .. }) => {
                Term::atom(arinsal_term::atoms::SYSTEM)
            }
            _ => unreachable!("a held process monitor"),
        }
    }
}

impl
    crate::monitor_link::HalfSignal<
        crate::proc_create::MonitorInfo,
        crate::proc_create::OriginMonitor,
    > for Event<Message>
{
    fn from_half(
        data: arinsal_alloc::typed::FixAllocArc<crate::proc_create::ProcessMonitorData>,
        target: bool,
        down: bool,
    ) -> Self {
        let half = crate::proc_create::ProcessMonitorData::from_signal(data, target);
        let signal = if down {
            let reason = half.view().other();
            arinsal_sched::Signal::MonitorDownHalf { half, reason }
        } else if target {
            arinsal_sched::Signal::Monitor { half }
        } else {
            arinsal_sched::Signal::DemonitorOrigin(half)
        };
        Event {
            payload: Payload::Signal(signal),
        }
    }

    fn from_link_signal(header: std::ptr::NonNull<u8>) -> Self {
        drop(crate::monitor_link::Link::from_signal_header(header));
        Event {
            payload: Payload::Signal(arinsal_sched::Signal::Link),
        }
    }

    fn from_unlink_signal(from: Term, id: u64, ack: bool) -> Self {
        Event {
            payload: Payload::Signal(if ack {
                arinsal_sched::Signal::UnlinkAckSignal { from, id }
            } else {
                arinsal_sched::Signal::Unlink { from, id }
            }),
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

impl Message {
    /// The message term for read-only inspection while it waits in a timer.
    pub(crate) fn term(&self) -> Term {
        self.term
    }
}

impl Message {
    /// A distribution message whose payload is still encoded: `ERL_MESSAGE_TERM(mp) =
    /// THE_NON_VALUE` with the `ErtsDistExternal` attached.
    /// The message keeps `erts_make_dist_ext_copy(dist_ext)`.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message, the message it
    // builds), OTP-29.1.1.
    // `ERL_MESSAGE_TOKEN(mp) = token`: `NIL` when the operation carried none.
    pub(crate) fn dist_external(
        mut dist_ext: crate::natives::external_dist::ErtsDistExternal,
        token: Option<Box<crate::seq_trace::Token>>,
    ) -> Self {
        let mut message = Self::immediate(Term::NON_VALUE);
        message.seq_nil = token.is_none();
        message.set_fragment(system_fragment(MessageFragment {
            heap: None,
            seq_token: token,
            dist_ext: Some(crate::natives::external_dist::erts_make_dist_ext_copy(
                &mut dist_ext,
            )),
        }));
        message
    }

    /// `ERTS_SIG_IS_EXTERNAL_MSG`: the term is `THE_NON_VALUE` until the payload is decoded.
    pub(crate) fn is_external(&self) -> bool {
        self.term.is_non_value()
    }
}

/// `erts_queue_dist_message(rcvr, rcvr_locks, dist_ext, hfrag, token, from)`: queue a
/// distribution message on `rcvr` without decoding it; the receiver decodes it when it takes
/// the message (`erts_proc_sig_decode_dist`).
// Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
pub(crate) fn erts_queue_dist_message(
    sched: &arinsal_sched::Scheduler<Process>,
    rcvr: Pid,
    dist_ext: crate::natives::external_dist::ErtsDistExternal,
    token: Option<Box<crate::seq_trace::Token>>,
    from: Term,
) {
    let node = Term::atom(dist_ext.dep);
    let message = Message::dist_external(dist_ext, token);
    sched.erts_queue_dist_message(rcvr, from, arinsal_sched::plain_message_node(node, message));
}

/// `erts_proc_sig_decode_dist(proc, proc_locks, msgp, force_off_heap)`: decode the payload of
/// an external message into a new message buffer attached to the message, replacing
/// `THE_NON_VALUE` with the term. `false` for a payload that does not decode (the connection
/// is killed and the caller removes the message).
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
pub(crate) fn erts_proc_sig_decode_dist(
    runtime: Option<&Runtime>,
    msgp: &mut Message,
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
    fragment.dist_ext = None;
    fragment.heap = Some(arinsal_term::message::MessageHeap::Node(hfrag));
    msgp.term = msg;
    true
}

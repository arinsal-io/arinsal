//! Port of erts/emulator/beam/erl_message.c and erl_message.h, OTP-29.1.1.

use super::*;
use arinsal_term::message::{FragmentMut, MessageHeapBuilder};

mod raw;
pub(super) use raw::erts_alloc_message_heap_state;
pub(super) use raw::exit_signal_data;
pub(crate) use raw::nif_select_signal_data;
pub(super) use raw::schedule_msgq_off_heap;

/// The message type of the signal queues. A message has no value: it is `data`,
/// `ERL_MESSAGE_TERM` and `ERL_MESSAGE_TOKEN`, the words 1-3 of its node
/// (`OwnedSignal::message_words`), built there after `erts_alloc_message`; a signal keeps its
/// data in its own specific structure.
pub enum Message {}

/// `copy_struct` of `terms` into one heap of their own, as a system task (`st->heap`,
/// `st->off_heap`) or `ErtsProcessFlag3Args` (`pf3a->heap`, `pf3a->oh`) keeps the terms it
/// carries; `None` when every term is immediate or literal-free of words.
// Port of erts/emulator/beam/erl_process.c (request_system_task, erts_schedule_cla_gc) and
// bif.c (erts_internal_process_flag_3), OTP-29.1.1.
pub(crate) fn copy_struct_own_heap<const N: usize>(
    mut terms: [Term; N],
) -> ([Term; N], Option<arinsal_term::message::NodeFragment>) {
    let sizes = terms.map(size_object);
    let words = sizes.iter().sum();
    if words == 0 {
        return (terms, None);
    }
    let mut heap = arinsal_term::message::NodeFragment::new_message_buffer(words);
    let mut hp = heap.fragment_mut();
    for (term, sz) in terms.iter_mut().zip(sizes) {
        *term = arinsal_term::copy_struct(*term, &mut hp, sz);
    }
    (terms, Some(heap))
}

/// The one word of [`MessageWords::data`].
pub(super) use arinsal_term::message::{MessageData, MessageWords};

impl Message {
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
            return Ok(crate::erts_alloc_message_term(term));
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
        let mut mp = crate::erts_alloc_message_term(term);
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
        let mut mp = crate::erts_alloc_message_term(term);
        if words != 0 {
            let message = mp.message_words_mut();
            let mut heap_frag = arinsal_term::message::NodeFragment::new_message_buffer(words);
            message.term = arinsal_term::copy_struct_litopt(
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
        from: Term,
        term: Term,
        words: usize,
        literals: &arinsal_term::LiteralAreas,
    ) -> MessageNode {
        let mut node = crate::erts_alloc_message(words);
        node.set_from(from);
        let copied = match node.heap_fragment() {
            Some(mut fragment) => {
                arinsal_term::copy_struct_litopt(term, &mut fragment, words, literals)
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
            Some(_) => crate::plain_event_node_with_fragment(Signal::NifSelect, words + 2),
            None => crate::erts_alloc_message(words + 2),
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

    /// Build a NIF readiness message from a process-independent `msg_env`
    /// (`erts_create_message_from_nif_env(msg_env, hsz)`).
    // Port of erts/emulator/sys/common/erl_check_io.c:718 (prepare_select_msg) and
    // erts/emulator/beam/erl_nif.c:815 (erts_create_message_from_nif_env), OTP-29.1.1.
    pub(crate) fn nif_select_node_from_env(
        fd: Option<std::os::fd::RawFd>,
        term: Term,
        heap_frag: Option<arinsal_term::message::NodeFragment>,
    ) -> MessageNode {
        let from = Term::atom(arinsal_term::atoms::SYSTEM);
        // `erts_create_message_from_nif_env(msg_env, hsz)` allocates a combined message
        // with `hsz = 2` words for `ErtsNifSelectSignalData` and chains `menv->env.heap_frag`
        // onto `mp->hfrag.next`.
        let mut node = match fd {
            Some(_) => crate::plain_event_node_with_fragment(Signal::NifSelect, 2),
            None => crate::erts_alloc_message(2),
        };
        node.set_from(from);
        let mut fragment = node
            .heap_fragment()
            .expect("the select message has a fragment");
        if let Some(next) = heap_frag {
            fragment.set_next(next);
        }
        if let Some(fd) = fd {
            fragment.set_nif_select_data(term, fd);
        } else {
            node.message_words_mut().term = term;
        }
        node
    }

    /// The message of a send to an on-heap receiver that could not take it on its heap:
    /// `erts_alloc_message(0, NULL)` (a message reference) plus `new_message_buffer(sz)` as
    /// `data.heap_frag`, then `copy_struct` into the buffer. `words` is
    /// `size_object_litopt(term, literals)`.
    // Port of erts/emulator/beam/erl_message.c (erts_try_alloc_message_on_heap,
    // in_message_fragment), OTP-29.1.1.
    pub(super) fn node_heap_frag(
        from: Term,
        term: Term,
        words: usize,
        literals: &arinsal_term::LiteralAreas,
    ) -> MessageNode {
        let mut mp = Self::copy_counted(term, words, literals);
        mp.set_from(from);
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
        let mut node = crate::erts_alloc_message(words);
        let (to, term) = build(&mut node.heap_fragment()?)?;
        node.set_from(to.into());
        node.message_words_mut().term = term;
        Some((to, node))
    }

    /// Build and queue a message for the receiver found by the caller's process lookup.
    // Port of erts/emulator/beam/erl_process.h (erts_alloc_message_heap) and
    // erl_message.c (erts_try_alloc_message_on_heap), OTP-29.1.1.
    pub(crate) fn alloc_message_heap(
        receiver: &crate::ProcRef,
        current: Option<*mut Process>,
        from: Term,
        words: usize,
        build: impl FnOnce(&mut MessageHeapBuilder<'_>) -> Term,
        queue: impl FnOnce(MessageNode, crate::ErtsProcLocks),
    ) {
        let receiver_locks = if current.is_some() {
            crate::ERTS_PROC_LOCK_MAIN
        } else {
            0
        };
        let mut state = receiver.proc_state().load(Ordering::Relaxed);
        if let Some(mut on_heap) =
            erts_alloc_message_heap_state(receiver, current, &mut state, words)
        {
            let (heap, psd) = on_heap.heap_psd();
            let mp = MessageHeapBuilder::with_process_heap(heap, words, |hp| {
                let mut mp = crate::erts_alloc_message(0);
                crate::trace_bp::adjust_memory_break(psd, -(words as i64));
                mp.message_words_mut().term = build(hp);
                mp.set_from(from);
                mp
            });
            queue(mp, crate::ERTS_PROC_LOCK_MAIN);
            drop(on_heap);
            return;
        }
        queue(
            Self::alloc_message_fragment(
                from,
                words,
                state & crate::psflg::OFF_HEAP_MSGQ != 0,
                |fragment| fragment.build_message_heap(build),
            ),
            receiver_locks,
        );
    }

    /// Build and close a message factory, undoing the heap allocation if the build fails.
    /// Passing no receiver selects the combined fragment for send tracing.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_message_create,
    // erts_factory_undo, erts_factory_trim_and_close), OTP-29.1.1.
    pub(crate) fn factory_message_create(
        receiver: Option<&crate::ProcRef>,
        from: Term,
        words: usize,
        build: impl FnOnce(&mut MessageHeapBuilder<'_>) -> Option<Term>,
        queue: impl FnOnce(MessageNode, crate::ErtsProcLocks),
    ) -> bool {
        let mut state = receiver.map_or(crate::psflg::OFF_HEAP_MSGQ, |receiver| {
            receiver.proc_state().load(Ordering::Relaxed)
        });
        if let Some(receiver) = receiver
            && let Some(mut on_heap) =
                erts_alloc_message_heap_state(receiver, None, &mut state, words)
        {
            let (heap, psd) = on_heap.heap_psd();
            let mark = heap.factory_mark();
            let mp = MessageHeapBuilder::with_process_factory(heap, words, |hp| {
                let mut mp = crate::erts_alloc_message(0);
                crate::trace_bp::adjust_memory_break(psd, -(words as i64));
                mp.message_words_mut().term = build(hp)?;
                mp.set_from(from);
                Some(mp)
            });
            let Some(mp) = mp else {
                heap.factory_undo(mark);
                return false;
            };
            queue(mp, crate::ERTS_PROC_LOCK_MAIN);
            drop(on_heap);
            return true;
        }
        let mut node = if state & crate::psflg::OFF_HEAP_MSGQ != 0 {
            crate::erts_alloc_message(words)
        } else {
            let mut node = crate::erts_alloc_message(0);
            if words != 0 {
                let fragment = arinsal_term::message::NodeFragment::new_message_buffer(words);
                node.message_words_mut().data = Some(MessageData::heap_frag(fragment));
            }
            node
        };
        let Some(term) = node.build_message_factory(build) else {
            return false;
        };
        node.set_from(from);
        node.message_words_mut().term = term;
        Self::factory_trim_and_close(&mut node);
        queue(node, 0);
        true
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
            let mut node = crate::erts_alloc_message(words);
            node.set_from(from);
            let term = build(&mut node.heap_fragment().expect("inline heap fragment"));
            node.message_words_mut().term = term;
            node
        } else {
            // in_message_fragment: `erts_alloc_message(0, NULL)`, then
            // `mp->data.heap_frag = new_message_buffer(sz)`.
            let mut node = crate::erts_alloc_message(0);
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
            if let Some(mut fragment) = message.take_heap_frag()
                && (fragment.has_next() || !fragment.is_empty())
            {
                if !fragment.has_next() {
                    fragment.resize_to_used(&mut message.term);
                }
                message.data = Some(MessageData::heap_frag(fragment));
            }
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
            return crate::erts_alloc_message_term(term);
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
        let term = arinsal_term::copy_struct(term, &mut bp.fragment_mut(), words);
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
            None => crate::erts_alloc_message_term(term),
        }
    }
}

impl Message {
    /// `erts_proc_sig_handle_incoming` reads the host structure by `ERTS_PROC_SIG_OP(tag)`: a
    /// monitor, demonitor or monitor-down signal is a monitor half, a link a link half, an
    /// unlink or its acknowledgement an unlink operation.
    pub(crate) unsafe fn take_host(tag: usize, header: std::ptr::NonNull<u8>) -> crate::Signal {
        use arinsal_term::message::sigtag;
        type Half = crate::proc_create::ProcessMonitorData;
        // SAFETY: the contract of `Message::take_host`, passed on to the host's owner.
        let event: Event = unsafe {
            match sigtag::op(tag) {
                sigtag::OP_MONITOR
                | sigtag::OP_DEMONITOR
                | sigtag::OP_MONITOR_DOWN
                | sigtag::OP_LINK => Half::take_host(tag, header),
                sigtag::OP_UNLINK | sigtag::OP_UNLINK_ACK => {
                    crate::monitor_link::UnlinkOp::take_host::<
                        crate::proc_create::MonitorInfo,
                        crate::proc_create::OriginMonitor,
                        Event,
                    >(tag, header)
                }
                sigtag::OP_GROUP_LEADER => {
                    return crate::Signal::GroupLeader(crate::GroupLeaderRequest::take_host(
                        header,
                    ));
                }
                op => unreachable!("signal op {op} is not host-overlaid"),
            }
        };
        event.payload
    }

    /// The monitor and demonitor signals are the monitor halves' own nodes, in the data both
    /// halves share (erl_proc_sig_queue.c, erts_proc_sig_send_monitor and
    /// erts_proc_sig_send_demonitor queue the `ErtsMonitor` itself), so they allocate nothing.
    pub(crate) fn signal_node(from_term: Term, signal: crate::Signal) -> crate::OwnedSignal<Event> {
        use crate::proc_create::ProcessMonitorData;
        let signal = match signal {
            crate::Signal::ProcessInfo(request) => return request.into_signal(),
            // Port of erts/emulator/beam/erl_proc_sig_queue.c
            // (erts_proc_sig_send_rpc_request_prio), OTP-29.1.1.
            crate::Signal::Rpc(rpc) => return rpc.into_signal(),
            crate::Signal::MonitorDownHalf { half, reason } => {
                return ProcessMonitorData::half_down_signal(half, reason);
            }
            signal => signal,
        };
        if let crate::Signal::Unlink { from, id } = signal {
            return crate::monitor_link::UnlinkOp::new(from, id).into_signal::<
                crate::proc_create::MonitorInfo,
                crate::proc_create::OriginMonitor,
                Event,
            >(false);
        }
        if let crate::Signal::UnlinkAckSignal { from, id } = signal {
            return crate::monitor_link::UnlinkOp::new(from, id).into_signal::<
                crate::proc_create::MonitorInfo,
                crate::proc_create::OriginMonitor,
                Event,
            >(true);
        }
        match signal {
            crate::Signal::Monitor { half }
                if half.view().is_target() && half.origin_id() == from_term =>
            {
                ProcessMonitorData::half_signal(half)
            }
            crate::Signal::DemonitorOrigin(half) if !half.view().is_target() => {
                ProcessMonitorData::half_signal(half)
            }
            signal => crate::plain_event_node(signal),
        }
    }

    pub(crate) fn monitor_signal_origin(signal: &crate::OwnedSignal<Event>) -> Term {
        if signal.is_host() {
            return crate::monitor_link::queued_monitor_origin(signal.raw_header());
        }
        match &signal.payload {
            Signal::Monitor { half } => half.origin_id(),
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
    erts_try_alloc_message_on_heap_fields(&c_p.heap, state, sz)
}

/// Test the available space and GC state of a MAIN-locked recipient's heap.
fn erts_try_alloc_message_on_heap_fields(
    heap: &arinsal_term::ProcessHeap,
    state: u32,
    sz: usize,
) -> bool {
    use crate::psflg;
    state & (psflg::OFF_HEAP_MSGQ | psflg::VOLATILE_HEAP) == 0
        && heap.gc_enabled()
        && heap.halloc_words_left().is_some_and(|left| left > sz)
}

/// `erts_queue_dist_message(rcvr, rcvr_locks, dist_ext, hfrag, token, from)`: queue a
/// distribution message on `rcvr` without decoding it; the receiver decodes it when it takes
/// the message (`erts_proc_sig_decode_dist`).
// Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
pub(crate) fn erts_queue_dist_message(
    sched: &crate::Scheduler,
    rcvr: &crate::ProcRef,
    dist_ext: crate::dist::DistInput<'_>,
    token: Term,
    from: Term,
) {
    let node = Term::atom(dist_ext.dist_entry().sysname);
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
    msgp: super::message_queue::MessageNodePtr,
    _force_off_heap: bool,
) -> bool {
    let Some(edep) = MessageNode::message_words_mut_of(msgp).dist_ext_mut() else {
        return false;
    };
    let Some((msg, (), hfrag)) = decode_dist_ext_buffer(edep, 0, |_, _| ()) else {
        return false;
    };
    MessageNode::set_decoded_dist_of(msgp, msg, hfrag);
    true
}

/// The decode steps of `erts_proc_sig_decode_dist`: `need` (`edep->heap_size`, or the size
/// pass), `new_message_buffer(need + extra)`, a heap fragment factory over it for
/// `erts_decode_dist_ext` and then `wrap`, and the factory close. `heap_size` is an estimate
/// for hashmaps, so the factory may chain fragments; the returned chain is
/// `factory.heap_frags`. `None` is a bad signal.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
fn decode_dist_ext_buffer<R>(
    edep: &mut arinsal_term::dist_ext::ExternalHeader,
    extra: usize,
    wrap: impl FnOnce(&mut MessageHeapBuilder<'_>, Term) -> R,
) -> Option<(Term, R, arinsal_term::message::NodeFragment)> {
    use crate::natives::external_dist::{erts_decode_dist_ext, erts_decode_dist_ext_size};
    let need = if edep.heap_size >= 0 {
        edep.heap_size
    } else {
        edep.join_payload_fragments();
        let need = erts_decode_dist_ext_size(edep, true);
        if need < 0 {
            // bad signal; remove it...
            return None;
        }
        edep.heap_size = need;
        need
    } as usize;
    let hfrag = arinsal_term::message::NodeFragment::new_message_buffer(need + extra);
    let (decoded, heap_frags) = hfrag.heap_frag_factory(|factory| {
        let msg = erts_decode_dist_ext(
            &mut arinsal_term::HeapReservation::new(&mut *factory, need),
            edep,
            true,
        )?;
        Some((msg, wrap(factory, msg)))
    });
    // erts_factory_undo: a failed decode frees the chain with `heap_frags`.
    let (msg, wrapped) = decoded?;
    Some((msg, wrapped, heap_frags))
}

/// `erts_proc_sig_decode_dist` of an exit or DOWN signal from another node
/// (`ERTS_SIG_IS_GEN_EXIT_EXTERNAL`): the reason is decoded into a new buffer with the
/// `{'EXIT', From, Reason}` / `{'DOWN', Ref, process, From, Reason}` after it, which become
/// `xsigd->reason` and `xsigd->message`; the buffer is chained after the inline fragment.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist, non-message
// signal), OTP-29.1.1.
pub(super) fn erts_proc_sig_decode_dist_exit(
    tag: usize,
    mut fragment: arinsal_term::message::FragmentMut<'_>,
) -> bool {
    use arinsal_term::message::sigtag;
    let data = exit_signal_data(&fragment);
    let down = sigtag::op(tag) == sigtag::OP_MONITOR_DOWN;
    let words = if down { 6 } else { 4 };
    let Some((msg, message, hfrag)) =
        decode_dist_ext_buffer(fragment.exit_dist_ext(tag), words, |factory, msg| {
            // `erts_reserve_heap(&factory, words)`.
            let mut heap = arinsal_term::HeapReservation::with_extra(factory, words, 200);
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
        })
    else {
        return false;
    };
    fragment.set_decoded_exit(tag, message, msg, hfrag);
    true
}

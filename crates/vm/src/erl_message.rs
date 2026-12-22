//! Port of erts/emulator/beam/erl_message.c and erl_message.h, OTP-29.1.1.

use crate::process::*;
use crate::{Event, OwnedSignal, Signal};
use arinsal_term::HeapFactory;
use arinsal_term::message::{FragmentMut, HeapFragment};
use arinsal_term::{ProcessHeap, Term, TermBuilder, size_object};
use std::ptr::NonNull;

mod queue;
mod raw;
mod send;
pub(crate) use queue::erts_queue_proc_messages;
pub use queue::{erts_proc_trylock_main, erts_queue_message, erts_queue_proc_message};
pub(crate) use raw::exit_signal_data;
pub(crate) use raw::nif_select_signal_data;
pub(crate) use raw::schedule_msgq_off_heap;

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
pub(crate) use arinsal_term::message::{MessageData, MessageWords};

impl Message {
    /// The message of an `enif_send` from a `msg_env`: `erts_alloc_message(0, NULL)` whose
    /// `data.heap_frag` is the heap-fragment chain the process-independent NIF environment built
    /// the term in (the environment relinquishes the chain when `enif_send` succeeds).
    // Port of erts/emulator/beam/erl_nif.c:815-840 (`erts_create_message_from_nif_env`),
    // OTP-29.1.1.
    pub(crate) fn from_nif_env(
        heap_frag: Option<arinsal_term::message::NodeFragment>,
    ) -> MessageNode {
        let mut mp = crate::erts_alloc_message(0);
        mp.message_words_mut().data = heap_frag.map(MessageData::heap_frag);
        mp
    }

    /// `erts_alloc_message(0, NULL)` with `data.heap_frag = bp`, an already built standalone
    /// fragment chain.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_close), OTP-29.1.1.
    pub(crate) fn from_message_buffer(
        fragment: arinsal_term::message::NodeFragment,
    ) -> MessageNode {
        Self::from_nif_env(Some(fragment))
    }

    /// Build a NIF readiness message in its own queue node before polling can deliver it.
    // Port of erts/emulator/sys/common/erl_check_io.c:691 (prepare_select_msg), OTP-29.1.1.
    pub(crate) fn nif_select_node(
        fd: Option<std::os::fd::RawFd>,
        words: usize,
        build: impl FnOnce(&mut arinsal_term::message::FragmentMut<'_>) -> Option<Term>,
    ) -> Option<MessageNode> {
        // prepare_select_msg reserves two extra words for ErtsNifSelectSignalData.
        let mut node = match fd {
            Some(_) => crate::plain_event_node_with_fragment(Signal::NifSelect, words + 2),
            None => crate::erts_alloc_message(words + 2),
        };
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
        // `erts_create_message_from_nif_env(msg_env, hsz)` allocates a combined message
        // with `hsz = 2` words for `ErtsNifSelectSignalData` and chains `menv->env.heap_frag`
        // onto `mp->hfrag.next`.
        let mut node = match fd {
            Some(_) => crate::plain_event_node_with_fragment(Signal::NifSelect, 2),
            None => crate::erts_alloc_message(2),
        };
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

    /// Allocate a message factory on the receiver (`erts_factory_message_create`), build in it
    /// and close it, undoing the heap allocation if the build fails (`None`). Passing no
    /// receiver selects the combined fragment for send tracing. Returns the message, its term
    /// and the receiver heap that keeps MAIN until the caller has queued the message.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_message_create,
    // erts_factory_undo, erts_factory_trim_and_close), OTP-29.1.1.
    pub(crate) fn erts_factory_message_create<'p>(
        receiver: Option<&'p crate::ProcRef>,
        plp: &mut crate::ErtsProcLocks,
        words: usize,
        build: impl FnOnce(&mut HeapFactory) -> Option<Term>,
    ) -> Option<(MessageNode, Term, MessageHp<'p>)> {
        let mut state = receiver.map_or(crate::psflg::OFF_HEAP_MSGQ, |receiver| {
            receiver.proc_state().read_nob()
        });
        let (mut mp, mut hp) = match receiver {
            Some(receiver) => erts_alloc_message_heap_state(receiver, &mut state, plp, words),
            None => {
                let mp = crate::erts_alloc_message(words);
                let hp = MessageHp::in_message(&mp);
                (mp, hp)
            }
        };
        let built = match &mut hp {
            MessageHp::OnHeap(on_heap) => on_heap.build_factory(words, build),
            MessageHp::InMessage(_) => mp.build_message_factory(build),
        };
        let Some(mut term) = built else {
            // erts_factory_undo: `factory->message->m[0] = NIL` so that erts_cleanup_messages
            // does not take the unqueued message for a distribution message.
            mp.message_words_mut().term = Term::NIL;
            return None;
        };
        if let MessageHp::InMessage(_) = hp {
            Self::factory_trim_and_close(&mut mp, &mut term);
        }
        Some((mp, term, hp))
    }

    /// `in_message_fragment` of `erts_try_alloc_message_on_heap` and the build at its `*hpp`:
    /// the message and its data are one allocation for an off-heap queue, else a message
    /// reference with a heap fragment of its own. Returns the node and the built term; the
    /// caller stores the term (`erts_queue_message`, or `ERL_MESSAGE_TERM` of a message it
    /// links itself).
    // Port of erts/emulator/beam/erl_message.c:668-688 (erts_try_alloc_message_on_heap), OTP-29.1.1.
    pub(crate) fn alloc_message_fragment(
        words: usize,
        off_heap: bool,
        build: impl FnOnce(&mut FragmentMut<'_>) -> Term,
    ) -> (MessageNode, Term) {
        let (mp, hp) = in_message_fragment(words, off_heap);
        let MessageHp::InMessage(Some(hp)) = hp else {
            unreachable!("a message fragment of {words} words")
        };
        let term = build(&mut FragmentMut::of_message_hp(hp));
        (mp, term)
    }

    /// Close a message heap factory, trimming unused words before the message is queued.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_trim_and_close), OTP-29.1.1.
    pub(crate) fn factory_trim_and_close(node: &mut MessageNode, term: &mut Term) {
        let message = node.message_words_mut();
        if !message.combined() {
            if let Some(mut fragment) = message.take_heap_frag()
                && (fragment.has_next() || !fragment.is_empty())
            {
                if !fragment.has_next() {
                    fragment.resize_to_used(term);
                }
                message.data = Some(MessageData::heap_frag(fragment));
            }
            return;
        }
        node.shrink_message(term);
    }

    /// A message whose term was built in `heap`, its own heap fragment
    /// (`erts_alloc_message(hsz, &hp)`).
    // Port of erts/emulator/beam/erl_message.c (erts_alloc_message), OTP-29.1.1.
    pub(crate) fn from_heap_block(heap: arinsal_term::message::MessageHeapBlock) -> MessageNode {
        if heap.is_empty() {
            // Nothing was built: an immediate or literal term (`data.attached == NULL`).
            return crate::erts_alloc_message(0);
        }
        Self::from_message_buffer(heap.into_fragment())
    }

    /// The dispatcher's message of an `ErtsSysMsgQ`: `erts_alloc_message(0, NULL)` with
    /// `data.heap_frag = bp`.
    // Port of erts/emulator/beam/erl_trace.c (sys_msg_dispatcher_func, queue_message), OTP-29.1.1.
    pub(crate) fn from_system_message(
        heap: Option<arinsal_term::message::MessageHeap>,
    ) -> MessageNode {
        match heap {
            Some(arinsal_term::message::MessageHeap::Heap(heap)) => Self::from_heap_block(heap),
            Some(arinsal_term::message::MessageHeap::Node(node)) => Self::from_nif_env(Some(node)),
            None => crate::erts_alloc_message(0),
        }
    }
}

/// `*hpp` and `*ohpp` of `erts_alloc_message_heap`: where the caller builds the message.
pub(crate) enum MessageHp<'p> {
    /// The receiver's young heap, MAIN held (`*plp & ERTS_PROC_LOCK_MAIN`); dropping this
    /// releases a MAIN the allocation took (`erts_proc_unlock` after the message is queued).
    OnHeap(raw::OnHeap<'p>),
    /// The message's own heap fragment, `erts_message_to_heap_frag(mp)` taken when the message
    /// was allocated (none for `sz == 0`); fragments the caller links into the message after
    /// that (`save_heap_frag_eterm`) do not move it.
    InMessage(Option<NonNull<HeapFragment>>),
}

impl MessageHp<'_> {
    /// `*hpp = erts_message_to_heap_frag(mp)->mem` of a message built in its own fragment.
    #[inline(always)]
    pub(crate) fn in_message(mp: &MessageNode) -> Self {
        Self::InMessage(erts_message_to_heap_frag(mp))
    }

    /// Build the message term at `*hpp`, releasing the unused words. `mp` is the message the
    /// allocation returned with this heap.
    #[inline]
    pub(crate) fn build<R>(
        &mut self,
        _mp: &mut MessageNode,
        sz: usize,
        build: impl FnOnce(&mut HeapFactory) -> R,
    ) -> R {
        match self {
            Self::OnHeap(on_heap) => on_heap.build(sz, build),
            Self::InMessage(Some(hp)) => FragmentMut::of_message_hp(*hp).build_message_heap(build),
            Self::InMessage(None) => HeapFactory::without_heap(build),
        }
    }
}

impl MessageHp<'_> {
    /// `copy_struct_litopt(message, msize, &hp, ohp, &litarea)`, then `copy_struct(term, sz,
    /// &hp, ohp)` of each of `rest` (the token of a send; the alias and token of an
    /// alternative-action signal) at `*hpp`, which advances past the copies.
    // Port of erts/emulator/beam/erl_message.c:791-800,857-863 (erts_send_message) and
    // erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg), OTP-29.1.1.
    // The copies are code of the sending function itself, so this has no frame of its own.
    #[inline(always)]
    pub(crate) fn copy_message<const N: usize>(
        &mut self,
        _mp: &mut MessageNode,
        value: Term,
        words: usize,
        rest: [(Term, usize); N],
        literals: &arinsal_term::LiteralAreas,
    ) -> (Term, [Term; N]) {
        match self {
            Self::OnHeap(on_heap) => on_heap.copy_message(value, words, rest, literals),
            Self::InMessage(Some(hp)) => {
                let mut hp = FragmentMut::of_message_hp(*hp);
                let value = if value.is_immed() {
                    value
                } else {
                    arinsal_term::copy_struct_litopt(value, &mut hp, words, literals)
                };
                let rest = rest.map(|(term, words)| {
                    if term.is_immed() {
                        term
                    } else {
                        arinsal_term::copy_struct(term, &mut hp, words)
                    }
                });
                (value, rest)
            }
            Self::InMessage(None) => (value, rest.map(|(term, _)| term)),
        }
    }
}

impl MessageHp<'_> {
    /// The info tuple of an alternative-action signal at `*hpp`, past the copies: from,
    /// message, alias iff sent to an alias, token iff non-nil, and the two halves of the heap
    /// fragment pointer iff in a heap fragment (`hfrag`); arity 2-6.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn altact_info(
        &mut self,
        from: Term,
        msg: Term,
        alias: Option<Term>,
        token: Option<Term>,
        hfrag: Option<usize>,
    ) -> Term {
        match self {
            Self::OnHeap(on_heap) => {
                debug_assert!(hfrag.is_none(), "ERTS_SIG_Q_TYPE_HEAP has no fragment");
                on_heap.altact_info(from, msg, alias, token)
            }
            Self::InMessage(Some(hp)) => {
                let ix = 2
                    + usize::from(alias.is_some())
                    + usize::from(token.is_some())
                    + if hfrag.is_some() { 2 } else { 0 };
                let mut hp = FragmentMut::of_message_hp(*hp);
                let mut itpl =
                    arinsal_term::TermBuilder::new(&mut hp).reserve_boxed_words(1 + ix, 0);
                itpl.write_header(arinsal_term::raw::make_arityval(ix));
                itpl.write_term(from);
                itpl.write_term(msg);
                if let Some(to) = alias {
                    itpl.write_term(to);
                }
                if let Some(token) = token {
                    itpl.write_term(token);
                }
                if let Some(hfrag) = hfrag {
                    itpl.write_term(Term::make_small((hfrag & 0xffff_ffff) as i64));
                    itpl.write_term(Term::make_small((hfrag >> 32) as i64));
                }
                itpl.finish()
            }
            Self::InMessage(None) => unreachable!("an info tuple needs heap words"),
        }
    }
}

/// `erts_message_to_heap_frag(mp)`: the combined fragment of `mp`, else its `data.heap_frag`.
// Port of erts/emulator/beam/erl_message.h (erts_message_to_heap_frag), OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_message_to_heap_frag(mp: &MessageNode) -> Option<NonNull<HeapFragment>> {
    let words = mp.message_words();
    if words.combined() {
        return mp.header();
    }
    words.data.as_ref()?.header()
}

/// `in_message_fragment` of `erts_try_alloc_message_on_heap`: `erts_alloc_message(sz, &hp)`
/// for an off-heap queue, else `erts_alloc_message(0, NULL)` with `data.heap_frag =
/// new_message_buffer(sz)` when `sz != 0`; `*hpp` is that fragment's first word.
// Port of erts/emulator/beam/erl_message.c:668-688 (erts_try_alloc_message_on_heap), OTP-29.1.1.
#[inline]
pub(crate) fn in_message_fragment<'p>(sz: usize, off_heap: bool) -> (MessageNode, MessageHp<'p>) {
    let mp = if off_heap {
        crate::erts_alloc_message(sz)
    } else {
        let mut mp = crate::erts_alloc_message(0);
        if sz != 0 {
            let bp = arinsal_term::message::NodeFragment::new_message_buffer(sz);
            mp.message_words_mut().data = Some(MessageData::heap_frag(bp));
        }
        mp
    };
    let hp = MessageHp::in_message(&mp);
    (mp, hp)
}

/// `erts_alloc_message_heap_state(pp, psp, plp, sz, &hp, &ohp)`: a message for `pp` and the
/// heap its term is built in, the receiver's young heap when MAIN is held or can be taken
/// (`*plp |= ERTS_PROC_LOCK_MAIN`) and it has room, else the message's own fragment. `*psp` is
/// the receiver state that selected the layout (read again under a MAIN this call took).
// Port of erts/emulator/beam/erl_process.h:2879 (erts_alloc_message_heap_state), OTP-29.1.1.
#[inline]
pub(crate) fn erts_alloc_message_heap_state<'p>(
    pp: &'p crate::ProcRef,
    psp: &mut arinsal_term::PsFlg,
    plp: &mut crate::ErtsProcLocks,
    sz: usize,
) -> (MessageNode, MessageHp<'p>) {
    if psp.intersects(crate::psflg::OFF_HEAP_MSGQ) {
        let mp = crate::erts_alloc_message(sz);
        let hp = MessageHp::in_message(&mp);
        return (mp, hp);
    }
    let on_heap = raw::try_lock_receiver_heap(pp, psp, plp);
    raw::alloc_message_on(on_heap, psp, plp, sz)
}

/// `erts_alloc_message_heap(pp, plp, sz, &hp, &ohp)`.
// Port of erts/emulator/beam/erl_process.h:2901 (erts_alloc_message_heap), OTP-29.1.1.
#[inline]
pub(crate) fn erts_alloc_message_heap<'p>(
    pp: &'p crate::ProcRef,
    plp: &mut crate::ErtsProcLocks,
    sz: usize,
) -> (MessageNode, MessageHp<'p>) {
    let mut state = pp.proc_state().read_nob();
    erts_alloc_message_heap_state(pp, &mut state, plp, sz)
}

/// Append an on-heap driver message to the running receiver's private queue.
pub(crate) use raw::deliver_immediate_inet;

impl Message {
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

/// The `try_on_heap` test of a MAIN-locked receiver: its heap is consistent (not volatile),
/// GC is enabled and `HEAP_LIMIT - HEAP_TOP > sz`.
// Port of erts/emulator/beam/erl_message.c:638-641 (erts_try_alloc_message_on_heap), OTP-29.1.1.
#[inline]
pub(crate) fn erts_try_alloc_message_on_heap_fields(
    heap: &ProcessHeap,
    state: arinsal_term::PsFlg,
    sz: usize,
) -> bool {
    !state.intersects(crate::psflg::VOLATILE_HEAP)
        && heap.gc_enabled()
        && heap.halloc_words_left().is_some_and(|left| left > sz)
}

/// Build the undecoded distribution `ErtsMessage` node from `dist_ext` and `token`.
// Port of erts/emulator/beam/erl_message.c:286-315 (erts_queue_dist_message), OTP-29.1.1.
pub(crate) fn make_dist_message_node(
    dist_ext: crate::dist::DistInput<'_>,
    token: Term,
) -> MessageNode {
    let node = Term::atom(dist_ext.dist_entry().sysname);
    match dist_ext {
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
        crate::dist::DistInput::Stack(_, edep) => MessageNode::new_dist_message(
            node,
            token,
            arinsal_external::external_dist::erts_make_dist_ext_copy(&edep),
        ),
    }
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
    let mp = make_dist_message_node(dist_ext, token);
    sched.erts_queue_dist_message(rcvr, from, mp);
}

/// `erts_proc_sig_decode_dist(proc, proc_locks, msgp, force_off_heap)`: decode the payload of
/// an external message into a new message buffer attached to the message, replacing
/// `THE_NON_VALUE` with the term. `false` for a payload that does not decode (the connection
/// is killed and the caller removes the message).
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
pub(crate) fn erts_proc_sig_decode_dist(msgp: MessageNodePtr, _force_off_heap: bool) -> bool {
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
    wrap: impl FnOnce(&mut HeapFactory, Term) -> R,
) -> Option<(Term, R, arinsal_term::message::NodeFragment)> {
    use arinsal_external::external_dist::{erts_decode_dist_ext, erts_decode_dist_ext_size};
    let need = if edep.heap_size() >= 0 {
        edep.heap_size()
    } else {
        // Also `edep->heap_size = need` (`ErtsDistExternal::set_heap_size`).
        let need = erts_decode_dist_ext_size(edep, true, true);
        if need < 0 {
            // bad signal; remove it...
            return None;
        }
        need
    } as usize;
    let hfrag = arinsal_term::message::NodeFragment::new_message_buffer(need + extra);
    let (decoded, heap_frags) = hfrag.heap_frag_factory(|factory| {
        let msg = erts_decode_dist_ext(factory, edep, true)?;
        Some((msg, wrap(factory, msg)))
    });
    // A failed decode ran erts_factory_undo, which freed the chain with `heap_frags`; else
    // `hfrag = factory.heap_frags` after erts_factory_close.
    let (msg, wrapped) = decoded?;
    Some((
        msg,
        wrapped,
        heap_frags.expect("a closed heap fragment factory keeps its fragments"),
    ))
}

/// `erts_proc_sig_decode_dist` of an exit or DOWN signal from another node
/// (`ERTS_SIG_IS_GEN_EXIT_EXTERNAL`): the reason is decoded into a new buffer with the
/// `{'EXIT', From, Reason}` / `{'DOWN', Ref, process, From, Reason}` after it, which become
/// `xsigd->reason` and `xsigd->message`; the buffer is chained after the inline fragment.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist, non-message
// signal), OTP-29.1.1.
pub(crate) fn erts_proc_sig_decode_dist_exit(
    tag: usize,
    mut fragment: arinsal_term::message::FragmentMut<'_>,
) -> bool {
    use arinsal_term::message::sigtag;
    let data = exit_signal_data(&fragment);
    let down = sigtag::op(tag) == sigtag::OP_MONITOR_DOWN;
    let words = if down { 6 } else { 4 };
    let Some((msg, message, hfrag)) =
        decode_dist_ext_buffer(fragment.exit_dist_ext(tag), words, |factory, msg| {
            // `erts_reserve_heap(&factory, words)`, then the tuple at `factory.hp`.
            factory.reserve_heap(words);
            if down {
                TermBuilder::new(factory).tuple5(
                    Term::atom(arinsal_term::atoms::DOWN),
                    data.reference,
                    Term::atom(arinsal_term::atoms::PROCESS),
                    data.from,
                    msg,
                )
            } else {
                TermBuilder::new(factory).tuple3(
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

/// A message node (`ErtsMessage *`).
pub type MessageNode = OwnedSignal<Event>;

/// `erts_alloc_message(sz, &hp)`: a message node initialised as `ERTS_INIT_MESSAGE` does
/// (`ERL_MESSAGE_TERM = ERL_MESSAGE_TOKEN = THE_NON_VALUE`, `ERL_MESSAGE_FROM = NIL`); the
/// queue call or the signal handler that links the message writes TERM and TOKEN. With `sz`
/// words its data is `ERTS_MSG_COMBINED_HFRAG` and the term is built in the node's own
/// fragment ([`OwnedSignal::heap_fragment`]), else it is a message reference with
/// `data.attached = NULL`, which may get a `data.heap_frag` of its own.
// Port of erts/emulator/beam/erl_message.h (ERTS_INIT_MESSAGE, erts_alloc_message),
// OTP-29.1.1.
#[inline]
pub fn erts_alloc_message(sz: usize) -> MessageNode {
    OwnedSignal::new_message(
        arinsal_term::message::MessageWords {
            data: (sz != 0).then(arinsal_term::message::MessageData::combined),
            term: arinsal_term::Term::NON_VALUE,
            token: arinsal_term::Term::NON_VALUE,
        },
        sz,
    )
}

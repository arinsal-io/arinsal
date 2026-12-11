//! Port of erts/emulator/beam/erl_proc_sig_queue.c and erl_monitor_link.c, OTP-29.1.1.

use super::handle::erts_proc_sig_new_unlink_id;
use crate::erl_message;
use crate::process::*;
use crate::{Event, Pid, Process, Signal};
use arinsal_term::{Atom, Term, TermBuilder};

// Port of erts/emulator/beam/erl_proc_sig_queue.c:2629-2670 (erts_proc_sig_send_unlink),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_unlink(
    sender: Option<(&crate::Process, &mut i64)>,
    from: Term,
    to: Pid,
) -> u64 {
    let (process, uniq) = sender.map_or((None, None), |(p, uniq)| (Some(p), Some(uniq)));
    let id = erts_proc_sig_new_unlink_id(uniq);
    let op = crate::monitor_link::UnlinkOp::new(from, id)
        .into_signal::<crate::proc_create::MonitorInfo, crate::proc_create::OriginMonitor, Event>(
            false,
        );
    if crate::proc_queue_signal(
        process,
        from,
        to,
        &mut Some(op),
        false,
        arinsal_term::message::sigtag::OP_UNLINK,
    ) {
        id
    } else {
        0
    }
}

/// Send a prepared unlink acknowledgement, destroying it if the receiver is gone.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_unlink_ack), OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_unlink_ack(
    sender: Option<&crate::Process>,
    from: Term,
    to: Pid,
    ack: MessageNode,
) {
    crate::proc_queue_signal(
        sender,
        from,
        to,
        &mut Some(ack),
        false,
        arinsal_term::message::sigtag::OP_UNLINK_ACK,
    );
}
// Uncaught errors leave `{Reason, Stack}` so links and monitors match erts.
// boot_loop2: OTP sends that pair; other raised classes send the reason alone.
impl Process {
    /// Insert the target half a monitor signal carries (erl_proc_sig_queue.c
    /// erts_proc_sig_handle_incoming, ERTS_SIG_Q_OP_MONITOR): a remote origin's half goes into
    /// the monitor tree; a local origin, including a resource, goes into the local-target list.
    #[inline]
    pub(crate) fn insert_target_process_monitor_half(
        monitors: &mut crate::proc_create::MonitorTree,
        lt_monitors: &mut crate::proc_create::TargetMonitorList,
        target: crate::proc_create::ProcessMonitor,
    ) {
        if target.view().kind() == crate::monitor_link::node_type::MONITOR_DIST_PROC {
            monitors.insert(target);
        } else {
            lt_monitors.insert(target);
        }
    }

    /// The demonitor signal of a local monitor carries its origin half; the target half is
    /// reached through the data they share (erl_proc_sig_queue.c erts_proc_sig_handle_incoming,
    /// ERTS_SIG_Q_OP_DEMONITOR): both are released.
    /// Returns the signal handling cost, including the resource acknowledgement when applicable.
    #[inline]
    pub(crate) fn remove_demonitored_target_half(
        monitors: &mut crate::proc_create::MonitorTree,
        lt_monitors: &mut crate::proc_create::TargetMonitorList,
        origin: crate::proc_create::ProcessMonitor,
        kind: u32,
    ) -> i32 {
        debug_assert_eq!(kind, origin.view().kind());
        let target = if kind == crate::monitor_link::node_type::MONITOR_DIST_PROC {
            monitors.remove_target_of(&origin)
        } else {
            lt_monitors.remove_target_of(&origin)
        };
        if let Some(target) = target {
            if kind == crate::monitor_link::node_type::MONITOR_RESOURCE {
                return Self::demonitor_resource_target(origin, target);
            }
            crate::proc_create::ProcessMonitor::release_both(origin, target);
            2
        } else {
            drop(origin);
            1
        }
    }

    #[cold]
    #[inline(never)]
    fn demonitor_resource_target(
        origin: crate::proc_create::ProcessMonitor,
        target: crate::proc_create::ProcessMonitor,
    ) -> i32 {
        arinsal_nif::erts_nif_demonitored(origin, target);
        3
    }
}

impl crate::CP<'_> {
    /// Convert an immediate DOWN using the live origin in the same monitor allocation.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming,
    // ERTS_SIG_Q_OP_MONITOR_DOWN), OTP-29.1.1.
    pub(crate) fn handle_monitor_down_half(
        &mut self,
        next: SaveField,
        target: crate::proc_create::ProcessMonitor,
        traced: bool,
    ) -> i32 {
        let Some(origin) = target.down_origin() else {
            return 0;
        };
        if origin.kind() == crate::monitor_link::node_type::MONITOR_NODE {
            return self.handle_nodedown(next, target, traced);
        }
        let reason = target.view().other();
        let sender = match origin.kind() {
            crate::monitor_link::node_type::MONITOR_DIST_PROC
            | crate::monitor_link::node_type::MONITOR_DIST_PORT => {
                origin.dist_target().map_or_else(
                    || crate::atom_cache::put(crate::node_tables::this_node().0),
                    |remote| Term::atom(arinsal_term::Atom(remote.dist().nodename())),
                )
            }
            _ if origin.other() == Term::atom(arinsal_term::atoms::UNDEFINED) => {
                Term::atom(arinsal_term::atoms::SYSTEM)
            }
            _ => origin.other(),
        };
        let (cost, priority) = self.convert_to_down_message(next, sender, origin, reason, traced);
        let origin = self.monitors_mut().remove_down_origin(&target);
        crate::erl_proc_sig_queue::finish_origin_monitor_down(self, &origin);
        if priority {
            self.prio_item_deleted(crate::receive::PrioItemType::Monitor);
        }
        crate::proc_create::ProcessMonitor::release_both(origin, target);
        cost
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_nodedown and
    // convert_to_nodedown_messages), OTP-29.1.1.
    fn handle_nodedown(
        &mut self,
        next: SaveField,
        target: crate::proc_create::ProcessMonitor,
        traced: bool,
    ) -> i32 {
        let (origin, cost) = self.monitors_mut().remove_node_monitor_down(&target);
        let view = origin.view();
        let count = view.node_monitor_count();
        let node = Term::atom(Atom(view.dist().nodename()));
        let nodedown = Term::atom(arinsal_term::atoms::NODEDOWN);
        let from = Term::atom(arinsal_term::atoms::SYSTEM);
        let mut messages = crate::ErtsSignalInQueue::new_unbound();
        messages.init();
        let c_p = self.proc_ptr();
        for _ in 0..count {
            // `mp = erts_alloc_message_heap(c_p, &locks, 3, &hp, &ohp)` with MAIN held.
            let mut locks = crate::process_lock::ERTS_PROC_LOCK_MAIN;
            let (mut message, mut hp) = crate::erts_alloc_message_heap(&c_p, &mut locks, 3);
            let msg = hp.build(&mut message, 3, |heap| {
                TermBuilder::new(heap).tuple2(nodedown, node)
            });
            drop(hp);
            let words = message.message_words_mut();
            words.term = msg;
            words.set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
            message.set_from(from);
            messages.prepend_message_node(message);
        }
        if count != 0 {
            self.sig_cont_mut()
                .insert_converted_messages(next, &mut messages, traced);
            self.proc_ptr()
                .erts_proc_notify_new_message(crate::process_lock::ERTS_PROC_LOCK_MAIN);
        }
        crate::proc_create::ProcessMonitor::release_both(origin, target);
        cost + 1 + count as i32
    }

    /// Deliver a persistent `ERTS_MON_TYPE_TIME_OFFSET` notification if the origin monitor
    /// is still active in `ERTS_P_MONITORS(c_p)`, copying any custom `{tag, Tag}` without
    /// consuming the monitor.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:5170-5202 (`handle_persistent_mon_msg`,
    // `ERTS_MON_TYPE_TIME_OFFSET`), OTP-29.1.1.
    pub(crate) fn handle_persistent_time_offset_msg(
        &mut self,
        next: SaveField,
        signal: MessageNodePtr,
        traced: bool,
    ) -> i32 {
        let (key, message) = self.msgq().with_signal_at(next, |event, _| {
            let Signal::PersistentMonitorMessage { key, message, .. } = event.payload else {
                unreachable!("persistent time_offset monitor message");
            };
            (key, message)
        });
        let Some(origin) = self.process().monitors().get(key) else {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return 2;
        };
        debug_assert_eq!(
            origin.kind(),
            crate::monitor_link::node_type::MONITOR_TIME_OFFSET
        );
        let priority = origin.flags() & crate::monitor_link::node_flag::PRIO_ML != 0;
        let custom_tag = origin.copy_persistent_tag();
        let (field, cnt) = self.convert_prepared_exit_signal(
            next,
            signal,
            MessageWords::prepared(message),
            priority,
            traced,
        );
        self.proc_ptr()
            .erts_proc_notify_new_message(crate::process_lock::ERTS_PROC_LOCK_MAIN);
        if let Some((tag, buffer)) = custom_tag {
            self.msgq().with_message_at(field, |_, fragment| {
                let mut fragment = fragment.expect("prepared time_offset monitor fragment");
                if let Some(buffer) = buffer {
                    fragment.attach_message_buffer(buffer);
                }
                fragment.set_down_tag(message, tag);
            });
        }
        cnt + i32::from(!priority)
    }

    /// Queues a DOWN message the sender built, if the origin monitor is still active.
    /// Port of erts/emulator/beam/erl_proc_sig_queue.c:6355 (ERTS_SIG_Q_OP_MONITOR_DOWN).
    pub(crate) fn convert_prepared_down_message(
        &mut self,
        next: SaveField,
        signal: MessageNodePtr,
        traced: bool,
    ) -> i32 {
        // erl_proc_sig_queue.c:6381-6386: a reason received from another node is decoded
        // before the monitor lookup; a failed decode just removes the signal.
        let tag = MessageNode::tag_of(signal);
        let decoded = !erl_message::exit_signal_data(&MessageNode::gen_exit_fragment_of(signal))
            .reason
            .is_non_value()
            || erl_message::erts_proc_sig_decode_dist_exit(
                tag,
                MessageNode::gen_exit_fragment_of(signal),
            );
        if !decoded {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return 0;
        }
        let data = erl_message::exit_signal_data(&MessageNode::gen_exit_fragment_of(signal));
        let reference = data.reference;
        let Some(origin) = self.process().monitors().get(reference) else {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return 0;
        };
        if origin.kind() == crate::monitor_link::node_type::MONITOR_ALIAS {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return 0;
        }
        if origin.spawn_pending() {
            // erl_proc_sig_queue.c:6396-6405 (handle_missing_spawn_reply): the pending spawn
            // monitor is left as is, so that the connection loss triggers the error spawn
            // reply; `cnt += 4`.
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return 4;
        }
        let priority = origin.flags() & crate::monitor_link::node_flag::PRIO_ML != 0;
        let tagged = origin.flags() & crate::monitor_link::node_flag::TAG != 0;
        // erl_proc_sig_queue.c (convert_prepared_down_message): token `am_undefined`.
        let words = MessageWords {
            data: Some(MessageData::combined()),
            term: data.message,
            token: Term::atom(arinsal_term::atoms::UNDEFINED),
        };
        let (field, cnt) = self.convert_prepared_exit_signal(next, signal, words, priority, traced);
        self.proc_ptr()
            .erts_proc_notify_new_message(crate::process_lock::ERTS_PROC_LOCK_MAIN);
        if tagged {
            // Port of erl_proc_sig_queue.c:6414-6426, OTP-29.1.1: `tpl[1] =
            // save_heap_frag_eterm(c_p, sig, tag_storage)`. Priority receive markers and
            // tracing inspect the original DOWN tuple before this store.
            let (tag, hfrag) = self
                .monitors_mut()
                .get(reference)
                .expect("the origin remains active under MAIN")
                .info()
                .tag_storage()
                .take();
            save_heap_frag(self.heap_mut(), signal, hfrag);
            self.msgq().with_message_at(field, |_, fragment| {
                fragment
                    .expect("prepared DOWN fragment")
                    .set_down_tag(data.message, tag);
            });
        }
        let origin = self
            .monitors_mut()
            .remove(reference)
            .expect("the origin remains active under MAIN");
        crate::erl_proc_sig_queue::finish_origin_monitor_down(self, &origin);
        if origin.view().dist_target().is_some() {
            crate::dist::release_origin(origin);
        }
        if priority {
            // erl_proc_sig_queue.c:6496-6504: deleted after the message is inserted, so the
            // prio queue is still installed for it.
            self.prio_item_deleted(crate::receive::PrioItemType::Monitor);
        }
        cnt + i32::from(!priority)
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_down_message), OTP-29.1.1.
    fn convert_to_down_message(
        &mut self,
        next: SaveField,
        sender: Term,
        origin: crate::proc_create::ProcessMonitorRef<'_>,
        reason: Term,
        traced: bool,
    ) -> (i32, bool) {
        use crate::monitor_link::node_flag;
        // The reason is `mdp->u.target.other.item`; a boxed reason travels in a GEN_EXIT
        // signal instead (convert_prepared_down_message).
        debug_assert!(reason.is_immed());
        let reference = origin.reference_term();
        let priority = origin.flags() & node_flag::PRIO_ML != 0;
        let c_p = self.proc_ptr();
        let mut locks = crate::process_lock::ERTS_PROC_LOCK_MAIN;
        let mut cnt = 0;
        let mut mp = if origin.spawn_pending() {
            // Port of erts/emulator/beam/erl_proc_sig_queue.c:4864-4910
            // (ERTS_ML_FLG_SPAWN_PENDING), OTP-29.1.1: the connection of a pending spawn
            // request broke; the signal becomes the `{Tag, Ref, error, Reason}` spawn reply
            // unless the operation was abandoned or error messages are off. The target half
            // already left the connection.
            if origin.flags() & (node_flag::SPAWN_ABANDONED | node_flag::SPAWN_NO_EMSG) != 0 {
                return (1, false);
            }
            cnt += 4;
            let hsz = 5 + arinsal_term::nc_heap_size(reference);
            let (mut mp, mut hp) = crate::erts_alloc_message_heap(&c_p, &mut locks, hsz);
            // The reply tag is in `mdep->u.name` (`pending_flag` in erts_monitor_create).
            let tag = save_heap_frag_eterm(self.heap_mut(), &mut mp, origin.name_storage());
            let msg = hp.build(&mut mp, hsz, |heap| {
                let reference = arinsal_term::store_nc(reference, heap);
                TermBuilder::new(heap).tuple4(
                    tag,
                    reference,
                    Term::atom(arinsal_term::atoms::ERROR),
                    reason,
                )
            });
            drop(hp);
            mp.set_from(Term::atom(arinsal_term::atoms::UNDEFINED));
            mp.message_words_mut().term = msg;
            mp
        } else {
            use crate::monitor_link::node_type::{MONITOR_DIST_PORT, MONITOR_PORT};
            // `from` is the registered name `{Name, Node}` or the monitored pid or port.
            let named = origin.port_name().map(|name| {
                let node = origin.dist_target().map_or_else(
                    || crate::atom_cache::put(crate::node_tables::this_node().0),
                    |remote| Term::atom(arinsal_term::Atom(remote.dist().nodename())),
                );
                (Term::atom(name), node)
            });
            let other = origin.other();
            let hsz =
                6 + if named.is_some() {
                    3
                } else {
                    arinsal_term::nc_heap_size(other)
                } + arinsal_term::nc_heap_size(reference);
            let (mut mp, mut hp) = crate::erts_alloc_message_heap(&c_p, &mut locks, hsz);
            cnt += 4;
            let from_type = Term::atom(
                if matches!(origin.kind(), MONITOR_PORT | MONITOR_DIST_PORT) {
                    arinsal_term::atoms::PORT
                } else {
                    arinsal_term::atoms::PROCESS
                },
            );
            mp.set_from(sender);
            let tag = if origin.flags() & node_flag::TAG == 0 {
                Term::atom(arinsal_term::atoms::DOWN)
            } else {
                save_heap_frag_eterm(self.heap_mut(), &mut mp, origin.tag_storage())
            };
            let msg = hp.build(&mut mp, hsz, |heap| {
                down_tuple(heap, tag, reference, from_type, (named, other), reason)
            });
            drop(hp);
            let words = mp.message_words_mut();
            words.term = msg;
            if priority {
                // insert_prepared_prio_msg_attached(.., mp->data.attached, message,
                // am_undefined, ..).
                words.set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
                let (_, cost) = self.convert_prepared_signal(next, mp, true, traced);
                self.proc_ptr()
                    .erts_proc_notify_new_message(crate::process_lock::ERTS_PROC_LOCK_MAIN);
                return (cnt + cost, priority);
            }
            mp
        };
        mp.message_words_mut()
            .set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
        // Replace the original signal with the DOWN message (convert_to_msg).
        self.convert_prepared_signal(next, mp, false, traced);
        cnt += 4;
        self.proc_ptr()
            .erts_proc_notify_new_message(crate::process_lock::ERTS_PROC_LOCK_MAIN);
        (cnt, priority)
    }
}

/// `save_heap_frag_eterm(c_p, mp, value)`: take the term `value` holds
/// (`get_heap_frag_eterm`, which leaves `NIL` there) and move its heap fragment into the
/// message `mp` ([`save_heap_frag`]).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:3924 (save_heap_frag_eterm), OTP-29.1.1.
fn save_heap_frag_eterm(
    heap: &mut arinsal_term::ProcessHeap,
    mp: &mut MessageNode,
    value: &arinsal_term::message::HeapFragmentTerm,
) -> Term {
    let (term, hfrag) = value.take();
    save_heap_frag(heap, mp.as_ptr(), hfrag);
    term
}

/// The fragment step of `save_heap_frag_eterm`: `hfrag` goes after the inline fragment of a
/// combined message, into `c_p`'s `mbuf` for a message on its heap (`erts_link_mbuf_to_proc`),
/// else first in `data.heap_frag`. Its own function because the prepared DOWN path takes the
/// tag (`get_heap_frag_eterm`) while it holds the origin monitor borrowed from `c_p`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:3924 (save_heap_frag_eterm), OTP-29.1.1.
fn save_heap_frag(
    heap: &mut arinsal_term::ProcessHeap,
    mp: MessageNodePtr,
    hfrag: Option<arinsal_term::message::NodeFragment>,
) {
    let Some(mut hfrag) = hfrag else {
        return;
    };
    MessageNode::with_message_parts_mut(mp, |message, inline| {
        if message.combined() {
            inline
                .expect("combined message fragment")
                .attach_message_buffer(hfrag);
        } else if let Some(heap_frag) = message.take_heap_frag() {
            hfrag.fragment_mut().attach_message_buffer(heap_frag);
            message.data = Some(MessageData::heap_frag(hfrag));
        } else {
            heap.link_message_buffer(hfrag);
        }
    });
}

impl Process {}

/// `{Tag, Ref, Type, From, Reason}` built in `heap`; the tag fragment is already owned and
/// `from` is the registered `{Name, Node}` or the monitored pid or port.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:4838 (convert_to_down_message: STORE_NC,
// save_heap_frag_eterm, TUPLE2, TUPLE5), OTP-29.1.1.
fn down_tuple<H: arinsal_term::HeapAlloc + ?Sized>(
    heap: &mut H,
    tag: Term,
    reference: Term,
    from_type: Term,
    from: (Option<(Term, Term)>, Term),
    reason: Term,
) -> Term {
    let reference = arinsal_term::store_nc(reference, heap);
    let from = match from {
        (Some((name, node)), _) => heap.halloc(3).tuple2_at(name, node),
        (None, other) => arinsal_term::store_nc(other, heap),
    };
    TermBuilder::new(heap).tuple5(tag, reference, from_type, from, reason)
}

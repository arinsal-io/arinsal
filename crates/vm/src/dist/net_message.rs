//! Receiving distribution messages: `erts_net_message` decodes a control message and
//! dispatches on its `DOP_*` operation.
//!
//! Port of erts/emulator/beam/dist.c (erts_net_message) and erl_proc_sig_queue.c
//! (erts_proc_sig_send_dist_altact_msg), OTP-29.1.1.

use super::elink;
use super::emon;
use super::net_exits::erts_kill_dist_connection;
use super::raw;
use super::spawn::{dist_spawn_reply, handle_spawn_request};
use crate::monitor_link::MonLnkDistPtr;
use crate::{Pid, node_tables};
use arinsal_alloc::raw::BinaryView;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::dist_ext::ErtsDistExternalData;
use arinsal_term::raw::Tuple;
use arinsal_term::{HeapFactory, Term, TermKind};
use std::mem::MaybeUninit;

/// Receive one distribution packet. Returns zero for delivered, pending or ignored input,
/// and minus one after taking down the connection on a data error. `bin` backs `bytes` when
/// the controller supplies a reference-counted binary.
// Port of erts/emulator/beam/dist.c (erts_net_message), OTP-29.1.1.
pub(crate) fn erts_net_message(
    dep: &node_tables::DistEntry,
    connection_id: u32,
    header: &[u8],
    bin: Option<BinaryView<'_>>,
    bytes: &[u8],
) -> std::ffi::c_int {
    use arinsal_external::external_dist::{
        ErtsPrepDistExt, erts_decode_dist_ext_size, erts_prepare_dist_ext,
    };
    use raw::{DistFragment, DistSeqNode};
    if !node_tables::is_alive() {
        return 0;
    }
    debug_assert!(header.is_empty());
    if bytes.is_empty() {
        return 0;
    }

    let mut ede_data = ErtsDistExternalData::zeroed();
    'data_error: {
        let (mut ede, frag_cont) =
            match erts_prepare_dist_ext(&mut ede_data, bytes, bin, dep, connection_id) {
                ErtsPrepDistExt::Closed => return 0,
                ErtsPrepDistExt::Failed => break 'data_error,
                ErtsPrepDistExt::Success(ede) => (ede, false),
                ErtsPrepDistExt::FragCont(ede) => (ede, true),
            };
        let mld = ede.mld();
        let packet = 'packet: {
            if !frag_cont {
                let Ok(ctl_len) = usize::try_from(erts_decode_dist_ext_size(&mut ede, true, false))
                else {
                    break 'data_error;
                };
                if ede.data().seq_id == 0 {
                    break 'packet DistInput::Stack(ctl_len, ede);
                }

                // dist.c:2114–2133 publishes the node under the read lock, then fills its tail.
                let Some(seq) = DistSeqNode::allocate(ctl_len, &ede) else {
                    break 'data_error;
                };
                let entry = dep.rlock();
                if entry.state != node_tables::ConnState::Connected
                    || dep.connection_id() != ede.connection_id
                    || !entry.rest.sequences.with(|sequences| sequences.insert(seq))
                {
                    DistSeqNode::free_message_buffer(seq);
                    break 'data_error;
                }
                drop(entry);

                if DistSeqNode::copy_first_fragment(seq, &ede) {
                    return 0;
                }
                // The first fragment was also the last. Reacquire the lock and look it up.
            }
            let entry = dep.rlock();
            if entry.state != node_tables::ConnState::Connected
                || dep.connection_id() != ede.connection_id
            {
                break 'data_error;
            }
            match entry
                .rest
                .sequences
                .with(|sequences| sequences.finish_fragment(ede.data(), frag_cont))
            {
                DistFragment::Complete { ctl_len, external } => {
                    DistInput::Fragmented { ctl_len, external }
                }
                DistFragment::Pending => return 0,
                DistFragment::DataError => break 'data_error,
            }
        };
        if decode_dist_control(
            dep,
            connection_id,
            packet,
            mld.expect("ede.mld of a pending or connected entry"),
        )
        .is_some()
        {
            return 0;
        }
    }
    erts_kill_dist_connection(dep, connection_id);
    -1
}

/// `is_external_pid(term)`: the stored external pid (`STORE_NC`).
// Port of erts/emulator/beam/erl_term.h (is_external_pid, external_pid_node), OTP-29.1.1.
pub(crate) fn ctl_external_pid(term: Term) -> Option<arinsal_term::Atom> {
    if term.is_pid() || term.classify() != arinsal_term::TermKind::Pid {
        return None;
    }
    match term.identity()? {
        arinsal_term::Identity::Pid { node, .. } => Some(node),
        _ => None,
    }
}

/// `is_internal_pid(term)`.
pub(super) fn ctl_internal_pid(term: Term) -> Option<Pid> {
    Pid::from_term(term)
}

/// `is_pid(term)`.
pub(crate) fn ctl_is_pid(term: Term) -> bool {
    term.classify() == arinsal_term::TermKind::Pid
}

/// `is_ref(term)`.
pub(super) fn ctl_is_ref(term: Term) -> bool {
    term.classify() == arinsal_term::TermKind::Ref
}

/// `is_internal_ref(term)`.
pub(crate) fn ctl_is_internal_ref(term: Term) -> bool {
    term.local_ref_numbers().is_some() || term.is_magic_ref()
}

/// `is_external(term) && external_dist_entry(term) == erts_this_dist_entry`: an external
/// pid, port or reference of an old incarnation of this node.
pub(crate) fn ctl_is_this_node(term: Term) -> bool {
    node_tables::external_dist_entry(term).is_some_and(node_tables::DistEntryPtr::is_this)
}

/// `erts_get_pid_of_ref(to)` of an internal pid reference (an alias); other references name
/// no local process.
// Port of erts/emulator/beam/erl_bif_unique.h (erts_get_pid_of_ref), OTP-29.1.1.
fn ctl_alias_pid(term: Term) -> Option<Pid> {
    term.local_pid_ref_pid().map(Pid::from_internal)
}

/// `term_to_Uint64(term, &value)`.
// Port of erts/emulator/beam/big.c (term_to_Uint64), OTP-29.1.1.
fn ctl_u64(term: Term) -> Option<u64> {
    arinsal_arith::big::to_u64(term)
}

/// The ALTACT flags byte: the least significant byte of a non-negative integer.
// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_ALTACT_SIG_SEND flags), OTP-29.1.1.
fn ctl_altact_flags(term: Term) -> Option<u64> {
    match term.as_small() {
        Some(value) => (value >= 0).then_some((value & 0xff) as u64),
        None => arinsal_term::raw::with_bignum_digits(term, |digits, negative| {
            (!negative).then(|| digits.first().copied().unwrap_or(0) & 0xff)
        })?,
    }
}

/// `DIST_CTL_DEFAULT_SIZE`: words of the stack heap a control message is decoded into.
// Port of erts/emulator/beam/dist.c, OTP-29.1.1.
const DIST_CTL_DEFAULT_SIZE: usize = 64;

/// Decode the control message into a temporary heap and dispatch it. The payload stays
/// encoded until the receiver needs it.
// Port of erts/emulator/beam/dist.c (erts_net_message, control decode), OTP-29.1.1.
fn decode_dist_control(
    dep: &node_tables::DistEntry,
    conn_id: u32,
    mut edep: DistInput<'_>,
    mld: MonLnkDistPtr,
) -> Option<()> {
    use arinsal_external::external_dist::erts_decode_dist_ext;
    // `DeclareTmpHeapNoproc(ctl_default, DIST_CTL_DEFAULT_SIZE)`; the decoded control terms
    // live in `factory` until the signal has been dispatched.
    // `erts_factory_close(&factory)` (a FACTORY_TMP close) runs as `factory` drops, before
    // `erts_free(ERTS_ALC_T_DCTRL_BUF, ctl)` as `ctl_buf` drops.
    let mut ctl_default = [const { MaybeUninit::<u64>::uninit() }; DIST_CTL_DEFAULT_SIZE];
    let mut ctl_buf = None;
    let mut factory;
    let arg = match &mut edep {
        DistInput::Stack(ctl_len, edep) => {
            let ctl_len = *ctl_len;
            let ctl = if ctl_len > DIST_CTL_DEFAULT_SIZE {
                ctl_buf
                    .insert(AllocBlock::new(ErtsAlcType::DCTRL_BUF, ctl_len))
                    .as_mut_ptr()
            } else {
                ctl_default.as_mut_ptr().cast::<u64>()
            };
            factory = HeapFactory::tmp_init(ctl, ctl_len, ErtsAlcType::DCTRL_BUF);
            erts_decode_dist_ext(&mut factory, edep, true)
        }
        DistInput::Fragmented { ctl_len, external } => raw::decode_control(external, *ctl_len),
    }?;
    let mut edep = Some(edep);
    let result = dispatch_dist_control(dep, conn_id, arg, &mut edep, mld);
    if result.is_none() {
        // dist.c erts_net_message `invalid_message`: format the decoded control before
        // its temporary heap or reassembly fragment is released on the way to `data_error`.
        let mut text = b"Invalid distribution message: ".to_vec();
        arinsal_arith::printf_term::erts_printf_t(&mut text, arg, 200);
        crate::utils::send_error_to_logger_bytes_nogl(&text);
    }
    result
}

// Port of erts/emulator/beam/dist.c (erts_net_message, control dispatch), OTP-29.1.1.
fn dispatch_dist_control(
    dep: &node_tables::DistEntry,
    conn_id: u32,
    arg: Term,
    edep: &mut Option<DistInput<'_>>,
    mld: MonLnkDistPtr,
) -> Option<()> {
    // `tuple_val(arg)`: the header is separate, so `get(i)` reads erts' `tuple[i + 1]`.
    let tuple = Tuple::try_from(arg).ok()?;
    let arity = tuple.arity();
    let op = tuple.get(0)?.as_small()?;
    const FLG_PRIO: u64 = 1 << 0;
    const FLG_TOKEN: u64 = 1 << 1;
    const FLG_ALIAS: u64 = 1 << 2;
    const FLG_NAME: u64 = 1 << 3;
    const FLG_EXIT: u64 = 1 << 4;
    // `is_external_pid(from) && dep == external_pid_dist_entry(from)`.
    let dep_pid = |term: Term| {
        if term.classify() != TermKind::Pid {
            return None;
        }
        node_tables::external_dist_entry(term).filter(|sender| std::ptr::eq(sender.as_ptr(), dep))
    };
    let sched = crate::erl_process::erts_scheduler();
    let mut take_edep = || edep.take().expect("undispatched distribution input");
    match op {
        // DOP_LINK {1, From, To}
        1 => {
            if arity != 3 {
                return None;
            }
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            dep_pid(from)?;
            if ctl_external_pid(to).is_some() && !ctl_is_this_node(to) {
                return None;
            }
            elink::incoming_link(dep, mld, from, to)?;
        }
        // DOP_UNLINK: the new link protocol is mandatory as of OTP 26.
        4 => return None,
        // DOP_GROUP_LEADER {7, Leader, Member}.
        // Port of erts/emulator/beam/dist.c:2872 (erts_net_message), OTP-29.1.1.
        7 => {
            if arity != 3 {
                return None;
            }
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            if !ctl_is_pid(from) || !ctl_is_pid(to) {
                return None;
            }
            if let Some(to) = ctl_internal_pid(to) {
                crate::erl_proc_sig_queue::erts_proc_sig_send_group_leader(
                    None,
                    to,
                    from,
                    Term::NIL,
                );
            }
        }
        // DOP_UNLINK_ID {35, Id, From, To}, DOP_UNLINK_ID_ACK {36, Id, From, To}
        35 | 36 => {
            if arity != 4 {
                return None;
            }
            let id = ctl_u64(tuple.get(1)?)?;
            if op == 35 && id == 0 {
                return None;
            }
            let from = tuple.get(2)?;
            dep_pid(from)?;
            // erts tests `erts_this_dist_entry == external_pid_dist_entry(from)` here, which
            // never holds for a pid of `dep`; an external `to` is an invalid message.
            let to = ctl_internal_pid(tuple.get(3)?)?;
            elink::incoming_unlink(dep, conn_id, id, from, to, op == 36);
        }
        // DOP_MONITOR_P {19, Watcher, Watched, Ref}, DOP_DEMONITOR_P {20, ..}
        19 | 20 => {
            if arity != 4 {
                return None;
            }
            let (watcher, watched, reference) = (tuple.get(1)?, tuple.get(2)?, tuple.get(3)?);
            if op == 19 {
                dep_pid(watcher)?;
                if !ctl_is_ref(reference) {
                    return None;
                }
                emon::incoming_monitor(dep, mld, watcher, watched, reference)?;
            } else {
                if !ctl_is_ref(reference) {
                    return None;
                }
                dep_pid(watcher)?;
                emon::incoming_demonitor(mld, watcher, watched, reference)?;
            }
        }
        // DOP_REG_SEND {6, From, '', ToName}, DOP_REG_SEND_TT {16, From, '', ToName, Token}
        6 | 16 => {
            if (op == 16 && arity != 5) || (op == 6 && arity != 4) {
                return None;
            }
            let (from, to) = (tuple.get(1)?, tuple.get(3)?);
            if !ctl_is_pid(from) {
                return None;
            }
            let name = to.as_atom()?;
            // `rp = erts_whereis_process(NULL, 0, to, 0, 0)`: this managed thread keeps `rp`
            // valid until its next thread progress point.
            if let Some(rp) = crate::register::erts_whereis_process(None, 0, name, 0, 0) {
                let token = if op == 16 {
                    tuple.get(4).expect("DOP_REG_SEND_TT has arity 5")
                } else {
                    Term::NIL
                };
                crate::process::erts_queue_dist_message(sched, &rp, take_edep(), token, from);
            }
        }
        // DOP_SEND {2, '', To}, DOP_SEND_SENDER {22, From, To}, DOP_SEND_TT {12, '', To, Token},
        // DOP_SEND_SENDER_TT {23, From, To, Token}
        2 | 22 | 12 | 23 => {
            let tt = matches!(op, 12 | 23);
            if arity != if tt { 4 } else { 3 } {
                return None;
            }
            let token = if tt { tuple.get(3)? } else { Term::NIL };
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            if !ctl_is_pid(to) {
                return None;
            }
            // `rp = erts_proc_lookup(to)` on this managed thread: an external pid names no
            // local process.
            if let Some(pid) = ctl_internal_pid(to) {
                crate::erl_process::proc_tab_lookup(pid, |rp| {
                    crate::process::erts_queue_dist_message(sched, rp, take_edep(), token, from);
                });
            }
        }
        // DOP_ALIAS_SEND {33, From, Alias}, DOP_ALIAS_SEND_TT {34, From, Alias, Token}
        33 | 34 => {
            if arity != if op == 34 { 4 } else { 3 } {
                return None;
            }
            let token = if op == 34 { tuple.get(3)? } else { Term::NIL };
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            if !ctl_is_ref(to) {
                return None;
            }
            erts_proc_sig_send_dist_altact_msg(from, to, take_edep(), token, false);
        }
        // DOP_ALTACT_SIG_SEND {37, Flags, SenderPid, To} | {37, Flags, SenderPid, To, Token}
        37 => {
            if arity < 4 {
                return None;
            }
            let flags = ctl_altact_flags(tuple.get(1)?)?;
            let from = tuple.get(2)?;
            if !ctl_is_pid(from) {
                return None;
            }
            let mut to = tuple.get(3)?;
            let token = if flags & FLG_TOKEN == 0 {
                Term::NIL
            } else if arity < 5 {
                return None;
            } else {
                tuple.get(4)?
            };
            if flags & FLG_ALIAS != 0 {
                if !ctl_is_ref(to) || flags & FLG_NAME != 0 {
                    return None;
                }
            } else if flags & FLG_NAME != 0 {
                let name = to.as_atom()?;
                match crate::register::whereis_proc(None, name) {
                    Some(pid) => to = Term::from(pid),
                    // No such process registered; drop message.
                    None => return Some(()),
                }
            } else if !ctl_is_pid(to) {
                return None;
            }
            let prio = flags & FLG_PRIO != 0;
            if flags & FLG_EXIT != 0 {
                // erts_proc_sig_send_dist_exit(dep, from, to, edep, ede_hfrag, THE_NON_VALUE,
                // token, prio).
                crate::process::erts_proc_sig_send_dist_exit(
                    dep.sysname,
                    from,
                    to,
                    Some(take_edep()),
                    Term::NON_VALUE,
                    token,
                    prio,
                );
            } else {
                erts_proc_sig_send_dist_altact_msg(from, to, take_edep(), token, prio);
            }
        }
        // DOP_MONITOR_P_EXIT {21, Watched, Watcher, Ref, Reason},
        // DOP_PAYLOAD_MONITOR_P_EXIT {28, Watched, Watcher, Ref}:
        // erts_proc_sig_send_dist_monitor_down.
        21 | 28 => {
            if arity != if op == 28 { 4 } else { 5 } {
                return None;
            }
            let (watched, watcher, reference) = (tuple.get(1)?, tuple.get(2)?, tuple.get(3)?);
            if !ctl_is_ref(reference) {
                return None;
            }
            let watched_pid = ctl_external_pid(watched);
            if watched_pid.is_none() && watched.as_atom().is_none() {
                return None;
            }
            let Some(watcher) = ctl_internal_pid(watcher) else {
                if ctl_external_pid(watcher).is_some() && ctl_is_this_node(watcher) {
                    // Monitored process not alive.
                    return Some(());
                }
                return None;
            };
            // `if (!erts_proc_lookup(watcher))`: monitored_process_not_alive.
            if crate::erl_process::proc_tab_lookup(watcher, |_| ()).is_none() {
                return Some(());
            }
            // erts_proc_sig_send_dist_monitor_down(dep, ref, watched, watcher, edep, hfrag,
            // reason): `{Name, Node}` for a name, then send_gen_exit_signal with
            // ERTS_SIG_Q_OP_MONITOR_DOWN; the watcher finds the origin half by reference.
            let reason = if op == 21 {
                tuple.get(4)?
            } else {
                Term::NON_VALUE
            };
            crate::process::erts_proc_sig_send_dist_monitor_down(
                dep.sysname,
                reference,
                watched,
                watcher.into(),
                Some(take_edep()),
                reason,
            );
        }
        // DOP_EXIT {3, From, To, Reason}, DOP_EXIT_TT {13, From, To, Token, Reason},
        // DOP_PAYLOAD_EXIT {24, From, To}, DOP_PAYLOAD_EXIT_TT {25, From, To, Token}:
        // erts_proc_sig_send_dist_link_exit.
        3 | 13 | 24 | 25 => {
            let expected = match op {
                3 => 4,
                13 => 5,
                24 => 3,
                _ => 4,
            };
            if arity != expected {
                return None;
            }
            let token = if matches!(op, 13 | 25) {
                tuple.get(3)?
            } else {
                Term::NIL
            };
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            dep_pid(from)?;
            let to = ctl_internal_pid(to)?;
            // `if (!erts_proc_lookup(to))`: the signal is dropped.
            if crate::erl_process::proc_tab_lookup(to, |_| ()).is_none() {
                return Some(());
            }
            // erts_proc_sig_send_dist_link_exit(dep, from, to, edep, hfrag, reason, token).
            let reason = match op {
                3 => tuple.get(3)?,
                13 => tuple.get(4)?,
                _ => Term::NON_VALUE,
            };
            crate::process::erts_proc_sig_send_dist_link_exit(
                dep.sysname,
                from,
                to.into(),
                Some(take_edep()),
                reason,
                token,
            );
        }
        // DOP_EXIT2 {8, ..}, DOP_EXIT2_TT {18, ..}, DOP_PAYLOAD_EXIT2 {26, ..},
        // DOP_PAYLOAD_EXIT2_TT {27, ..}: erts_proc_sig_send_dist_exit.
        8 | 18 | 26 | 27 => {
            let expected = match op {
                8 => 4,
                18 => 5,
                26 => 3,
                _ => 4,
            };
            if arity != expected {
                return None;
            }
            let token = if matches!(op, 18 | 27) {
                tuple.get(3)?
            } else {
                Term::NIL
            };
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            dep_pid(from)?;
            let Some(to) = ctl_internal_pid(to) else {
                if ctl_external_pid(to).is_some() && ctl_is_this_node(to) {
                    // Old incarnation of this node.
                    return Some(());
                }
                return None;
            };
            // `if (!erts_proc_lookup(to))`: the signal is dropped.
            if crate::erl_process::proc_tab_lookup(to, |_| ()).is_none() {
                return Some(());
            }
            // erts_proc_sig_send_dist_exit(dep, from, to, edep, hfrag, reason, token, 0).
            let reason = match op {
                8 => tuple.get(3)?,
                18 => tuple.get(4)?,
                _ => Term::NON_VALUE,
            };
            crate::process::erts_proc_sig_send_dist_exit(
                dep.sysname,
                from,
                to.into(),
                Some(take_edep()),
                reason,
                token,
                false,
            );
        }
        // DOP_SPAWN_REQUEST {29, ReqId, From, GroupLeader, {M,F,Arity}, Opts},
        // DOP_SPAWN_REQUEST_TT {30, .., Token}; the argument list stays encoded in the payload
        // and is decoded on the child's heap in erts_internal:dist_spawn_init/1.
        29 | 30 => {
            if arity != if op == 30 { 7 } else { 6 } {
                return None;
            }
            let token = if op == 30 { tuple.get(6)? } else { Term::NIL };
            handle_spawn_request(dep, conn_id, tuple, token, edep, mld)?;
        }
        // DOP_SPAWN_REPLY {31, ReqId, To, Flags, Result}, DOP_SPAWN_REPLY_TT {32, .., Token}.
        31 | 32 => {
            if arity != if op == 32 { 6 } else { 5 } {
                return None;
            }
            let token = if op == 32 { tuple.get(5)? } else { Term::NIL };
            dist_spawn_reply(dep, tuple, token, mld)?;
        }
        _ => return None,
    }
    Some(())
}

/// `erts_proc_sig_send_dist_altact_msg(from, to, edep, hfrag, token, prio)`: a message to a
/// pid or an alias, its payload still encoded. A target that names no local process drops it.
/// A fragmented message becomes an `ERTS_SIG_Q_TYPE_DIST_FRAG` signal with the sender (with
/// priority), the alias and the token words in its fragment and the control buffer as
/// `hfrag.next`; an unfragmented one an `ERTS_SIG_Q_TYPE_DIST` combined block that also holds
/// the copies of those terms and the dist ext.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_altact_msg),
// OTP-29.1.1.
fn erts_proc_sig_send_dist_altact_msg(
    from: Term,
    to: Term,
    edep: DistInput<'_>,
    token: Term,
    prio: bool,
) {
    use arinsal_term::message::sigtag;
    let mut extra = 0;
    if prio {
        extra |= sigtag::ALTACT_PRIO;
    }
    let (pid, has_alias) = if ctl_is_ref(to) {
        extra |= sigtag::ALTACT_ALIAS;
        (ctl_alias_pid(to), true)
    } else {
        (ctl_internal_pid(to), false)
    };
    let Some(pid) = pid else {
        return;
    };
    let has_token = token != Term::NIL;
    if has_token {
        extra |= sigtag::ALTACT_TOKEN;
    }
    let mut words = [Term::NIL; 3];
    let mut extra_hsz = 0;
    for word in [prio.then_some(from), has_alias.then_some(to)]
        .into_iter()
        .chain([has_token.then_some(token)])
        .flatten()
    {
        words[extra_hsz] = word;
        extra_hsz += 1;
    }
    let node = Term::atom(edep.dist_entry().sysname);
    let signal = match edep {
        // Fragmented message: `from`, `to` and the token live in its control fragment.
        DistInput::Fragmented { external, .. } => {
            crate::process::MessageNode::new_dist_altact_frag(
                sigtag::make_tag(sigtag::OP_ALTACT_MSG, sigtag::TYPE_DIST_FRAG, extra),
                node,
                &words[..extra_hsz],
                external,
            )
        }
        DistInput::Stack(_, edep) => crate::process::MessageNode::new_dist_altact(
            sigtag::make_tag(sigtag::OP_ALTACT_MSG, sigtag::TYPE_DIST, extra),
            node,
            &words[..extra_hsz],
            arinsal_external::external_dist::erts_make_dist_ext_copy(&edep),
        ),
    };
    crate::proc_queue_signal(
        None,
        from,
        pid,
        &mut Some(signal),
        false,
        sigtag::OP_ALTACT_MSG,
    );
}

/// Distribution input over the current packet or reassembled in a message heap buffer.
#[expect(
    clippy::large_enum_variant,
    reason = "erts_net_message keeps `ede` with its whole atom translation table on the stack"
)]
pub(crate) enum DistInput<'dep> {
    /// `ede` on the stack and its control size (`ctl_len`).
    Stack(usize, arinsal_term::dist_ext::ErtsDistExternalStack<'dep>),
    Fragmented {
        ctl_len: usize,
        external: arinsal_term::dist_ext::DistExtFragment,
    },
}

impl DistInput<'_> {
    /// The entry borrowed by input or retained by the sequence's external copy.
    pub(crate) fn dist_entry(&self) -> &node_tables::DistEntry {
        node_tables::raw::dist_entry_of_head(match self {
            Self::Stack(_, edep) => edep.dep().expect("distribution input has an entry"),
            Self::Fragmented { external, .. } => {
                external.dep().expect("distribution sequence has an entry")
            }
        })
    }
}

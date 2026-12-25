//! The tag word of a signal node (`ErtsSignalCommon.tag`) and its op, type and extra parts.
//!
//! Port of erts/emulator/beam/erl_proc_sig_queue.h (`ERTS_SIG_Q_OP_*`, `ERTS_SIG_Q_TYPE_*`, `ERTS_PROC_SIG_MAKE_TAG`), OTP-29.1.1.

pub const OP_EXIT: u32 = 0;
pub const OP_EXIT_LINKED: u32 = 1;
pub const OP_MONITOR_DOWN: u32 = 2;
pub const OP_MONITOR: u32 = 3;
pub const OP_DEMONITOR: u32 = 4;
pub const OP_LINK: u32 = 5;
pub const OP_UNLINK: u32 = 6;
pub const OP_GROUP_LEADER: u32 = 7;
pub const OP_TRACE_CHANGE_STATE: u32 = 8;
pub const OP_PERSISTENT_MON_MSG: u32 = 9;
pub const OP_IS_ALIVE: u32 = 10;
pub const OP_PROCESS_INFO: u32 = 11;
pub const OP_SYNC_SUSPEND: u32 = 12;
pub const OP_RPC: u32 = 13;
pub const OP_DIST_SPAWN_REPLY: u32 = 14;
pub const OP_ALTACT_MSG: u32 = 15;
pub const OP_RECV_MARK: u32 = 16;
pub const OP_UNLINK_ACK: u32 = 17;
pub const OP_ADJ_MSGQ: u32 = 18;
pub const OP_FLUSH: u32 = 19;
pub const OP_NIF_SELECT: u32 = 20;

/// `ERTS_MON_TYPE_PROC`.
pub const TYPE_MON_PROC: u32 = 0;
/// `ERTS_LNK_TYPE_PROC`.
pub const TYPE_LNK_PROC: u32 = 10;
/// `ERTS_LNK_TYPE_PORT`.
pub const TYPE_LNK_PORT: u32 = 11;
/// `ERTS_LNK_TYPE_DIST_PROC`.
pub const TYPE_LNK_DIST_PROC: u32 = 12;
/// `ERTS_MON_TYPE_SUSPEND`.
pub const TYPE_MON_SUSPEND: u32 = 8;
/// `ERTS_MON_TYPE_ALIAS`.
pub const TYPE_MON_ALIAS: u32 = 9;
/// `ERTS_SIG_Q_TYPE_UNDEFINED` (`ERTS_MON_LNK_TYPE_MAX + 1`).
pub const TYPE_UNDEFINED: u32 = 14;
/// `ERTS_SIG_Q_TYPE_DIST_LINK`.
pub const TYPE_DIST_LINK: u32 = 15;
/// `ERTS_SIG_Q_TYPE_GEN_EXIT`.
pub const TYPE_GEN_EXIT: u32 = 16;
/// `ERTS_SIG_Q_TYPE_DIST_PROC_DEMONITOR`.
pub const TYPE_DIST_PROC_DEMONITOR: u32 = 17;
/// `ERTS_SIG_Q_TYPE_ADJUST_TRACE_INFO`.
pub const TYPE_ADJUST_TRACE_INFO: u32 = 18;
/// `ERTS_SIG_Q_TYPE_DIST` (`ERTS_MON_LNK_TYPE_MAX + 6`).
pub const TYPE_DIST: u32 = 19;
/// `ERTS_SIG_Q_TYPE_DIST_FRAG` (`ERTS_MON_LNK_TYPE_MAX + 7`).
pub const TYPE_DIST_FRAG: u32 = 20;
/// `ERTS_SIG_Q_TYPE_HEAP` (`ERTS_MON_LNK_TYPE_MAX + 8`).
pub const TYPE_HEAP: u32 = 21;
/// `ERTS_SIG_Q_TYPE_OFF_HEAP` (`ERTS_MON_LNK_TYPE_MAX + 9`).
pub const TYPE_OFF_HEAP: u32 = 22;
/// `ERTS_SIG_Q_TYPE_HEAP_FRAG` (`ERTS_MON_LNK_TYPE_MAX + 10`).
pub const TYPE_HEAP_FRAG: u32 = 23;
/// `ERTS_SIG_Q_TYPE_CLA`.
pub const TYPE_CLA: u32 = 24;

/// `ERTS_SIG_ALTACT_SIG_X_PRIO`.
pub const ALTACT_PRIO: u32 = 1 << 0;
/// `ERTS_SIG_ALTACT_SIG_X_TOKEN`.
pub const ALTACT_TOKEN: u32 = 1 << 1;
/// `ERTS_SIG_ALTACT_SIG_X_ALIAS`.
pub const ALTACT_ALIAS: u32 = 1 << 2;

const OP_BITS: u32 = 8;
const OP_MASK: u32 = (1 << OP_BITS) - 1;
const TYPE_BITS: u32 = 8;
const TYPE_SHIFT: u32 = OP_BITS;
const TYPE_MASK: u32 = (1 << TYPE_BITS) - 1;
const XTRA_SHIFT: u32 = OP_BITS + TYPE_BITS;
/// `_HEADER_ARITY_OFFS`.
const HEADER_ARITY_OFFS: u32 = 6;
const XTRA_MASK: u32 = u32::MAX >> (HEADER_ARITY_OFFS + XTRA_SHIFT);
/// `_TAG_HEADER_EXTERNAL_PID`.
const TAG_HEADER_EXTERNAL_PID: usize = 0x30;
const _: () = assert!(TAG_HEADER_EXTERNAL_PID as u64 == crate::EXTERNAL_PID);

/// `ERTS_PROC_SIG_XTRA` bit: the node is the header of its host structure (a monitor half,
/// a link, an unlink operation, a receive marker) and holds no value of its own.
pub const XTRA_HOST: u32 = 1;
/// `ERTS_PROC_SIG_XTRA` bit of a signal node whose heap fragment follows it in the same
/// allocation (`ERTS_MSG_COMBINED_HFRAG`).
pub const XTRA_HFRAG: u32 = 2;

/// `ERTS_PROC_SIG_MAKE_TAG`.
pub const fn make_tag(op: u32, ty: u32, xtra: u32) -> usize {
    debug_assert!(xtra <= XTRA_MASK);
    (((((ty & TYPE_MASK) << TYPE_SHIFT) | (op & OP_MASK)) | ((xtra & XTRA_MASK) << XTRA_SHIFT))
        as usize)
        << HEADER_ARITY_OFFS
        | TAG_HEADER_EXTERNAL_PID
}

/// `ERTS_SIG_IS_NON_MSG_TAG` (erl_message.h, OTP-29.1.1).
pub const fn is_signal(tag: usize) -> bool {
    tag & ((1 << HEADER_ARITY_OFFS) - 1) == TAG_HEADER_EXTERNAL_PID
}

/// `ERTS_PROC_SIG_OP`.
pub const fn op(tag: usize) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "erl_proc_sig_queue.h ERTS_PROC_SIG_OP converts the shifted tag to int before masking"
    )]
    let field = (tag >> HEADER_ARITY_OFFS) as u32;
    field & OP_MASK
}

/// `ERTS_PROC_SIG_TYPE`.
pub const fn ty(tag: usize) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "erl_proc_sig_queue.h ERTS_PROC_SIG_TYPE converts the shifted tag to Uint16 before masking"
    )]
    let field = (tag >> (HEADER_ARITY_OFFS + TYPE_SHIFT)) as u16;
    field as u32 & TYPE_MASK
}

/// `ERTS_PROC_SIG_XTRA`.
pub const fn xtra(tag: usize) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "erl_proc_sig_queue.h ERTS_PROC_SIG_XTRA converts the shifted tag to Uint32 before masking"
    )]
    let field = (tag >> (HEADER_ARITY_OFFS + XTRA_SHIFT)) as u32;
    field & XTRA_MASK
}

/// A locally prepared alternative-action message carries the fragment kind in its type.
// Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_IS_*_ALTACT_MSG_TAG), OTP-29.1.1.
pub const fn is_local_altact(tag: usize) -> bool {
    is_signal(tag)
        && op(tag) == OP_ALTACT_MSG
        && matches!(ty(tag), TYPE_HEAP | TYPE_OFF_HEAP | TYPE_HEAP_FRAG)
}

/// An `ERTS_SIG_Q_OP_ALTACT_MSG` signal: its extra bits are `ERTS_SIG_ALTACT_SIG_X_*`.
pub const fn is_altact(tag: usize) -> bool {
    is_signal(tag) && op(tag) == OP_ALTACT_MSG
}

/// An alternative-action message from another node (`ERTS_SIG_Q_TYPE_DIST` or
/// `ERTS_SIG_Q_TYPE_DIST_FRAG`): sender, alias and token words in its combined heap
/// fragment (erl_proc_sig_queue.c erts_proc_sig_send_dist_altact_msg).
pub const fn is_dist_altact(tag: usize) -> bool {
    is_altact(tag) && matches!(ty(tag), TYPE_DIST | TYPE_DIST_FRAG)
}

/// `ERTS_SIG_IS_HEAP_ALTACT_MSG_TAG`: a local alternative-action signal whose info tuple is
/// on the receiver's heap.
// Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_IS_HEAP_ALTACT_MSG_TAG),
// OTP-29.1.1.
pub const fn is_heap_altact(tag: usize) -> bool {
    is_signal(tag) && op(tag) == OP_ALTACT_MSG && ty(tag) == TYPE_HEAP
}

/// `ERTS_SIG_IS_GEN_EXIT`: an exit or DOWN signal built by `send_gen_exit_signal`, always
/// one combined block with its fragment; its extra bits are `ERTS_SIG_ALTACT_SIG_X_*`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_IS_GEN_EXIT), OTP-29.1.1.
pub const fn is_gen_exit(tag: usize) -> bool {
    is_signal(tag) && ty(tag) == TYPE_GEN_EXIT
}

/// An `ErtsMessage` with `ErtsDistSpawnReplySigData` after its used heap words.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (get_dist_spawn_reply_data), OTP-29.1.1.
pub const fn is_dist_spawn_reply(tag: usize) -> bool {
    is_signal(tag) && op(tag) == OP_DIST_SPAWN_REPLY
}

/// Whether the node of `tag` is the header of its host structure.
pub const fn is_host(tag: usize) -> bool {
    is_signal(tag)
        && !is_altact(tag)
        && !is_gen_exit(tag)
        && !is_dist_spawn_reply(tag)
        && xtra(tag) & XTRA_HOST != 0
}

/// Whether the signal node of `tag` is followed by an inline heap fragment. A message
/// node says so in its `data` word instead (`ERTS_MSG_COMBINED_HFRAG`).
pub const fn has_hfrag(tag: usize) -> bool {
    debug_assert!(is_signal(tag));
    if is_altact(tag) {
        matches!(ty(tag), TYPE_OFF_HEAP | TYPE_DIST | TYPE_DIST_FRAG)
    } else if is_gen_exit(tag) || is_dist_spawn_reply(tag) || op(tag) == OP_IS_ALIVE {
        true
    } else {
        xtra(tag) & XTRA_HFRAG != 0
    }
}

/// Whether a node of `tag` carries a signal value: a non-host signal other than an
/// alternative-action message, which erts allocates as a message and keeps its data in its
/// `ERL_MESSAGE_FROM` info tuple or its combined heap fragment (erl_proc_sig_queue.c
/// erts_proc_sig_send_altact_msg, erts_proc_sig_send_dist_altact_msg), and other than a
/// GEN_EXIT signal, whose `ErtsExitSignalData` follows its fragment's used words
/// (send_gen_exit_signal). A
/// message keeps `data`, `m[0]` and `m[1]` in its node words and has no value either.
pub const fn has_value(tag: usize) -> bool {
    is_signal(tag)
        && !is_host(tag)
        && !is_altact(tag)
        && !is_gen_exit(tag)
        && !is_dist_spawn_reply(tag)
        && op(tag) != OP_IS_ALIVE
}

/// `tag` of a signal with the host bit set or cleared.
pub const fn with_host(tag: usize, host: bool) -> usize {
    let bit = (XTRA_HOST << XTRA_SHIFT << HEADER_ARITY_OFFS) as usize;
    if host { tag | bit } else { tag & !bit }
}

/// `tag` with the inline-fragment bit of its kind set.
pub const fn with_hfrag(tag: usize) -> usize {
    debug_assert!(is_signal(tag));
    if is_altact(tag) || is_gen_exit(tag) || is_dist_spawn_reply(tag) {
        tag
    } else {
        tag | ((XTRA_HFRAG << XTRA_SHIFT << HEADER_ARITY_OFFS) as usize)
    }
}

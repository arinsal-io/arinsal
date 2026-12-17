//! The distribution signal send context: `erts_dsig_prepare` fills it from the distribution
//! entry, an `erts_dsig_send_*` sender sets its control message and payload, and
//! `erts_dsig_send` runs its phases (encode, then enqueue on the connection), trapping with
//! the context exported into a magic binary.
//!
//! Port of erts/emulator/beam/dist.h (ErtsDSigSendContext, enum erts_dsig_send_phase,
//! ERTS_DSIG_PREP_*, ERTS_DSIG_SEND_*) and dist.c (erts_dsig_prepare, erts_dsig_send,
//! erts_dsend_export_trap_context, erts_dsend_context_dtor), OTP-29.1.1.

use std::sync::atomic::Ordering;

use arinsal_external::TtbSizeContext;
use arinsal_external::dist::{
    DFLAG_DIST_HDR_ATOM_CACHE, DsigFin, ErtsAtomCacheMap, ErtsDistObufs, ErtsDistOutputBufs,
    ErtsExtSzRes, TtbDistEncodeContext, alloc_dist_obufs, erts_encode_dist_ext,
    erts_encode_dist_ext_size, erts_encode_ext_dist_header_setup, erts_encode_ext_dist_header_size,
};
use arinsal_term::{Term, TermBuilder};

use crate::Pid;

use crate::node_tables;

/// `enum erts_dsig_send_phase`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DsigSendPhase {
    /// `ERTS_DSIG_SEND_PHASE_INIT`: the control message size.
    Init,
    /// `ERTS_DSIG_SEND_PHASE_MSG_SIZE`.
    MsgSize,
    /// `ERTS_DSIG_SEND_PHASE_ALLOC`: buffer, header and the control message encode.
    Alloc,
    /// `ERTS_DSIG_SEND_PHASE_MSG_ENCODE`.
    MsgEncode,
    /// `ERTS_DSIG_SEND_PHASE_FIN`: fragment headers.
    Fin,
    /// `ERTS_DSIG_SEND_PHASE_SEND`: enqueue on the connection.
    Send,
}

/// `ERTS_DSIG_PREP_*`: the result of [`erts_dsig_prepare`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DsigPrep {
    /// `ERTS_DSIG_PREP_NOT_ALIVE`.
    NotAlive,
    /// `ERTS_DSIG_PREP_NOT_CONNECTED`.
    NotConnected,
    /// `ERTS_DSIG_PREP_WOULD_SUSPEND`.
    WouldSuspend,
    /// `ERTS_DSIG_PREP_CONNECTED`.
    Connected,
    /// `ERTS_DSIG_PREP_PENDING`.
    Pending,
}

/// `ErtsDSigPrepLock`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DspLock {
    /// `ERTS_DSP_NO_LOCK`.
    NoLock,
    /// `ERTS_DSP_RLOCK`: a prepared entry is returned locked.
    RLock,
}

/// `ERTS_DSIG_SEND_*`: the result of [`erts_dsig_send`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DsigSendRes {
    /// `ERTS_DSIG_SEND_OK`.
    Ok,
    /// `ERTS_DSIG_SEND_YIELD`: everything is queued and the sender was suspended on the busy
    /// distribution entry.
    Yield,
    /// `ERTS_DSIG_SEND_CONTINUE`: the context has work left ([`erts_dsend_export_trap_context`]).
    Continue,
    /// `ERTS_DSIG_SEND_TOO_LRG`.
    TooLarge,
}

/// `ctx->u`: the size context of `INIT` and `MSG_SIZE`, the encode context from `ALLOC`.
enum DsigSendU {
    Sc(TtbSizeContext),
    Ec(TtbDistEncodeContext),
}

/// `ErtsDSigSendContext`.
// Port of erts/emulator/beam/dist.h (ErtsDSigSendContext), OTP-29.1.1.
pub(crate) struct ErtsDSigSendContext {
    pub(crate) no_suspend: bool,
    pub(crate) no_trap: bool,
    pub(super) ignore_busy: bool,
    /// `ctx->ctl`: the control tuple, built in `ctl_heap` by the `erts_dsig_send_*` sender.
    ctl: Term,
    /// `ctx->msg`: the payload, `THE_NON_VALUE` (`None`) for a control-only signal.
    msg: Option<Term>,
    /// `ctx->from`: names the fragments of the signal.
    from: u64,
    /// `Eterm ctl_heap[8]`: room for the largest control tuple (`SPAWN_REQUEST_TT`, 7
    /// elements). Its elements are immediates or terms of the sender's heap, which is not
    /// garbage collected while the send is parked.
    ctl_heap: [u64; 8],
    /// `ctx->return_term`: a process-heap term, kept valid by disabling garbage collection
    /// while the send is parked.
    pub(crate) return_term: Term,
    /// `ctx->dep`, protected by the sending thread or the source term.
    dep: Option<node_tables::DistEntryPtr>,
    /// `ctx->deref_dep`: the exported context owns the entry for a named send or remote spawn.
    deref_dep: bool,
    /// `ctx->connection_id`: the connection `erts_dsig_prepare` saw.
    pub(crate) connection_id: u32,
    phase: DsigSendPhase,
    /// `ctx->reds`, in `TERM_TO_BINARY_LOOP_FACTOR` loop units.
    pub(crate) reds: i64,
    data_size: usize,
    dhdr_ext_size: usize,
    dhdrp: usize,
    extp: usize,
    /// `ctx->acmp != NULL`: the signal goes through an atom cache map, the scheduler's
    /// (`erts_get_atom_cache_map`) or, once exported, `acm`.
    acmp: bool,
    /// `exported_ctx.acm`: the exported copy of the atom cache map.
    acm: Option<Box<ErtsAtomCacheMap>>,
    /// `ctx->obuf` from `ALLOC` to `FIN`: the signal's buffer, uniquely owned.
    obuf: Option<ErtsDistObufs>,
    /// `ctx->obuf[0..ctx->fragments]` from `FIN`: the output buffers still to be enqueued.
    obufs: ErtsDistOutputBufs,
    alloced_fragments: usize,
    fragments: usize,
    vlen: isize,
    /// `ctx->dflags`: `dep->dflags` as `erts_dsig_prepare` read it under the entry lock.
    pub(crate) dflags: u64,
    /// `ctx->c_p != NULL`: the signal is sent by the process `erts_dsig_prepare` was given,
    /// which [`erts_dsig_send`] gets with it.
    pub(crate) c_p: bool,
    u: Option<DsigSendU>,
}

impl std::fmt::Debug for ErtsDSigSendContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErtsDSigSendContext")
            .field("phase", &self.phase)
            .field("fragments", &self.fragments)
            .finish()
    }
}

impl Default for ErtsDSigSendContext {
    /// `ErtsDSigSendContext ctx;` on the sender's stack, before `erts_dsig_prepare`.
    fn default() -> Self {
        Self {
            no_suspend: false,
            no_trap: false,
            ignore_busy: false,
            ctl: Term::NIL,
            msg: None,
            from: Term::NON_VALUE.word(),
            ctl_heap: [0; 8],
            return_term: Term::NIL,
            dep: None,
            deref_dep: false,
            connection_id: 0,
            phase: DsigSendPhase::Init,
            reds: 0,
            data_size: 0,
            dhdr_ext_size: 0,
            dhdrp: 0,
            extp: 0,
            acmp: false,
            acm: None,
            obuf: None,
            obufs: ErtsDistOutputBufs::default(),
            alloced_fragments: 0,
            fragments: 0,
            vlen: 0,
            dflags: 0,
            c_p: false,
            u: None,
        }
    }
}

/// `CONTEXT_REDS` (erl_vm.h): the loop units of a phase run that does not trap.
const CONTEXT_REDS: i64 = 4000;
/// `TERM_TO_BINARY_LOOP_FACTOR`: the loop units one reduction buys `erts_dsig_send`.
pub(crate) const TERM_TO_BINARY_LOOP_FACTOR: i64 = 32;
/// The loop units `ERTS_DSIG_SEND_PHASE_SEND` charges per fragment it enqueues.
pub(super) const DSIG_FRAGMENT_REDS: i64 = 10;

impl ErtsDSigSendContext {
    /// `ctx->dep` when `ctx->deref_dep`: the entry the context keeps referenced.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_offheap: IsSendCtxBinary), OTP-29.1.1.
    pub(crate) fn dist_entry(&self) -> Option<*mut node_tables::DistEntry> {
        self.dep
            .filter(|_| self.deref_dep)
            .map(node_tables::DistEntryPtr::as_ptr)
    }

    /// Keep a named destination's entry alive over the send continuation.
    // Port of erts/emulator/beam/bif.c (remote_send), OTP-29.1.1.
    pub(crate) fn ref_dist_entry(&mut self) {
        let dep = self
            .dep
            .as_deref()
            .expect("a prepared context has its entry");
        self.own_dist_entry(node_tables::DistEntryRef::from_live(dep));
    }

    /// Transfer the spawn request's existing entry reference to the continuation.
    // Port of erts/emulator/beam/dist.c (erts_internal_dist_spawn_request_4), OTP-29.1.1.
    pub(crate) fn own_dist_entry(&mut self, dep: node_tables::DistEntryRef) {
        debug_assert_eq!(
            self.dep.map(node_tables::DistEntryPtr::as_ptr),
            Some(dep.as_ptr())
        );
        debug_assert!(!self.deref_dep);
        self.deref_dep = true;
        std::mem::forget(dep);
    }
}

impl Drop for ErtsDSigSendContext {
    // Port of erts/emulator/beam/dist.c (erts_dsend_context_dtor), OTP-29.1.1.
    fn drop(&mut self) {
        if self.deref_dep {
            let dep = self.dep.expect("an owning context has its entry");
            drop(node_tables::raw::dist_entry_from_raw(dep.as_ptr()));
        }
    }
}

impl ErtsDSigSendContext {
    /// `ctx->ctl = TUPLEn(&ctx->ctl_heap[0], make_small(op), fields...)` of an
    /// `erts_dsig_send_*` sender.
    // Port of erts/emulator/beam/dist.c (erts_dsig_send_link .. erts_dsig_send_spawn_reply,
    // dsig_send_ctl), OTP-29.1.1.
    pub(crate) fn set_ctl(&mut self, op: i64, fields: &[Term]) {
        let mut tuple = [Term::NIL; 7];
        tuple[0] = Term::small(op).expect("a DOP_* code is a small");
        tuple[1..=fields.len()].copy_from_slice(fields);
        self.ctl = arinsal_term::tuple_in(&mut self.ctl_heap, &tuple[..=fields.len()]);
    }

    /// `ctx->msg`.
    pub(crate) fn set_msg(&mut self, msg: Option<Term>) {
        self.msg = msg;
    }

    /// `erts_kill_dist_connection(ctx->dep, ctx->connection_id)`.
    pub(crate) fn kill_connection(&self) {
        super::erts_kill_dist_connection(
            self.dep
                .as_deref()
                .expect("a prepared context has its entry"),
            self.connection_id,
        );
    }
}

/// `ctx->from = proc ? proc->common.id : am_undefined`.
fn dsig_from(sender: Option<Pid>) -> u64 {
    sender
        .and_then(Pid::to_term)
        .unwrap_or(Term::atom(arinsal_term::atoms::UNDEFINED))
        .word()
}

/// `erts_dsig_prepare`: the state of the connection at `dep`, set up with
/// `erts_auto_connect` when idle and `connect`; on `CONNECTED` or `PENDING` the context
/// gets the entry, its connection id and flags, `no_suspend`, `no_trap`, `ctx->reds` and
/// `ctx->from`, all read under the entry lock. With [`DspLock::RLock`] a prepared entry is
/// returned still locked.
// Port of erts/emulator/beam/dist.c (erts_dsig_prepare), OTP-29.1.1.
pub(crate) fn erts_dsig_prepare<'d>(
    ctx: &mut ErtsDSigSendContext,
    dep: &'d node_tables::DistEntry,
    mut proc: Option<&mut crate::CP<'_>>,
    dspl: DspLock,
    no_suspend: bool,
    no_trap: bool,
    connect: bool,
) -> (DsigPrep, Option<node_tables::DeReadLock<'d>>) {
    debug_assert!(no_trap || proc.is_some());
    if !node_tables::is_alive() {
        return (DsigPrep::NotAlive, None);
    }
    let (res, entry) = loop {
        use node_tables::ConnState::{Connected, Exiting, Idle, Pending};
        let entry = dep.rlock();
        match entry.state {
            Connected => break (DsigPrep::Connected, entry),
            Pending => break (DsigPrep::Pending, entry),
            Exiting => return (DsigPrep::NotConnected, None),
            Idle if !connect => return (DsigPrep::NotConnected, None),
            Idle => {
                drop(entry);
                let p = proc
                    .as_deref_mut()
                    .expect("an auto-connecting sender is a process");
                if !super::erts_auto_connect(p, dep) {
                    return (DsigPrep::NotAlive, None);
                }
            }
        }
    };
    let ignore_busy = proc.as_deref().is_none_or(|p| {
        p.process()
            .heap
            .abi
            .flags
            .intersects(arinsal_term::pflags::F_ASYNC_DIST)
    });
    if !ignore_busy
        && no_suspend
        && super::de_qflags_read(dep) & node_tables::ERTS_DE_QFLG_BUSY != 0
    {
        return (DsigPrep::WouldSuspend, None);
    }
    ctx.c_p = proc.is_some();
    ctx.dep = Some(node_tables::DistEntryPtr::from_entry(dep));
    ctx.connection_id = dep.connection_id();
    ctx.no_suspend = no_suspend;
    ctx.no_trap = no_trap;
    ctx.ignore_busy = ignore_busy;
    ctx.dflags = entry.dflags;
    ctx.return_term = Term::atom(arinsal_term::atoms::TRUE);
    ctx.phase = DsigSendPhase::Init;
    ctx.from = dsig_from(proc.as_deref().and_then(|p| p.process().self_pid()));
    ctx.reds = match proc.as_deref() {
        Some(p) if !no_trap => {
            i64::from(p.process().heap.abi.fcalls.max(0)) * TERM_TO_BINARY_LOOP_FACTOR
        }
        _ => 1,
    };
    match dspl {
        DspLock::NoLock => (res, None),
        DspLock::RLock => (res, Some(entry)),
    }
}

/// `erts_dsig_send`: run the phases of the signal in `ctx` from `ctx->phase`; `c_p` is the
/// process `erts_dsig_prepare` was given (`ctx->c_p`). The reductions a payload signal used
/// are bumped on the process at `done`.
// Port of erts/emulator/beam/dist.c (erts_dsig_send), OTP-29.1.1.
pub(crate) fn erts_dsig_send(
    ctx: &mut ErtsDSigSendContext,
    mut c_p: Option<&mut crate::CP<'_>>,
) -> DsigSendRes {
    debug_assert_eq!(ctx.c_p, c_p.is_some());
    let initial_reds = ctx.reds;
    let retval = dsig_send_phases(ctx, c_p.as_deref_mut());
    // done:
    if ctx.msg.is_some()
        && let Some(p) = c_p
    {
        let bump = ((initial_reds - ctx.reds) / TERM_TO_BINARY_LOOP_FACTOR)
            .clamp(0, i64::from(i32::MAX)) as i32;
        crate::natives::bif::bump_reds(p, bump);
    }
    retval
}

/// The atom cache map of the signal: the exported copy, else the scheduler's.
fn with_acmp<R>(
    acmp: bool,
    acm: Option<&ErtsAtomCacheMap>,
    f: impl FnOnce(Option<&ErtsAtomCacheMap>) -> R,
) -> R {
    if !acmp {
        return f(None);
    }
    match acm {
        Some(acm) => f(Some(acm)),
        None => {
            // erts_get_atom_cache_map(ctx->c_p).
            let esdp = crate::erl_process::sched_data_key::erts_get_scheduler_data_ref()
                .expect("a distribution signal is encoded on a scheduler");
            f(Some(&esdp.atom_cache_map))
        }
    }
}

// Port of erts/emulator/beam/dist.c (erts_dsig_send: the phase loop), OTP-29.1.1.
fn dsig_send_phases(ctx: &mut ErtsDSigSendContext, c_p: Option<&mut crate::CP<'_>>) -> DsigSendRes {
    if ctx.phase == DsigSendPhase::Init {
        if c_p.is_none() {
            ctx.no_trap = true;
            ctx.no_suspend = true;
        }
        if !node_tables::is_alive() {
            return DsigSendRes::Ok;
        }
        ctx.acmp = ctx.dflags & DFLAG_DIST_HDR_ATOM_CACHE != 0;
    }
    if ctx.phase != DsigSendPhase::Send {
        let acm = ctx.acm.take();
        let res = with_acmp(ctx.acmp, acm.as_deref(), |acmp| dsig_send_encode(ctx, acmp));
        ctx.acm = acm;
        if let Some(res) = res {
            return res;
        }
    }
    dsig_send_phase_send(ctx, c_p)
}

/// `ERTS_DSIG_SEND_PHASE_INIT` .. `ERTS_DSIG_SEND_PHASE_FIN`; `None` when the phase is
/// `SEND`.
// Port of erts/emulator/beam/dist.c (erts_dsig_send, ERTS_DSIG_SEND_PHASE_INIT ..
// ERTS_DSIG_SEND_PHASE_FIN), OTP-29.1.1.
fn dsig_send_encode(
    ctx: &mut ErtsDSigSendContext,
    acmp: Option<&ErtsAtomCacheMap>,
) -> Option<DsigSendRes> {
    loop {
        match ctx.phase {
            DsigSendPhase::Init => {
                ctx.data_size = 0;
                if let Some(acmp) = acmp {
                    acmp.reset();
                }
                let mut sc = TtbSizeContext::new(ctx.dflags);
                loop {
                    let mut reds = CONTEXT_REDS;
                    let res = erts_encode_dist_ext_size(
                        ctx.ctl,
                        acmp,
                        &mut sc,
                        &mut ctx.data_size,
                        &mut reds,
                        &mut ctx.vlen,
                        &mut ctx.fragments,
                    );
                    ctx.reds -= CONTEXT_REDS - reds;
                    match res {
                        ErtsExtSzRes::Ok => break,
                        ErtsExtSzRes::SystemLimit => return Some(DsigSendRes::TooLarge),
                        ErtsExtSzRes::Yield => {}
                    }
                }
                ctx.u = Some(DsigSendU::Sc(sc));
                ctx.phase = if ctx.msg.is_none() {
                    DsigSendPhase::Alloc
                } else {
                    DsigSendPhase::MsgSize
                };
            }
            DsigSendPhase::MsgSize => {
                let msg = ctx.msg.expect("MSG_SIZE has a payload");
                let Some(DsigSendU::Sc(sc)) = ctx.u.as_mut() else {
                    unreachable!("the size context is set up in INIT");
                };
                loop {
                    let mut local = CONTEXT_REDS;
                    let redsp = if ctx.no_trap {
                        &mut local
                    } else {
                        &mut ctx.reds
                    };
                    let res = erts_encode_dist_ext_size(
                        msg,
                        acmp,
                        sc,
                        &mut ctx.data_size,
                        redsp,
                        &mut ctx.vlen,
                        &mut ctx.fragments,
                    );
                    if ctx.no_trap {
                        ctx.reds -= CONTEXT_REDS - local;
                        if res == ErtsExtSzRes::Yield {
                            continue;
                        }
                    }
                    match res {
                        ErtsExtSzRes::Ok => break,
                        ErtsExtSzRes::SystemLimit => return Some(DsigSendRes::TooLarge),
                        ErtsExtSzRes::Yield => return Some(DsigSendRes::Continue),
                    }
                }
                ctx.phase = DsigSendPhase::Alloc;
            }
            DsigSendPhase::Alloc => {
                if let Some(acmp) = acmp {
                    acmp.finalize();
                }
                ctx.dhdr_ext_size =
                    erts_encode_ext_dist_header_size(ctx.dflags, acmp, ctx.fragments);
                let data_size = ctx.dhdr_ext_size
                    + ctx.data_size
                    + (ctx.fragments - 1) * arinsal_external::dist::ERTS_DIST_FRAGMENT_HEADER_SIZE;
                let (mut obuf, mut ec) =
                    alloc_dist_obufs(data_size, ctx.fragments, ctx.vlen, ctx.ignore_busy);
                ctx.alloced_fragments = ctx.fragments;
                // Encode the internal version of the dist header.
                ctx.extp = ctx.dhdr_ext_size;
                ctx.dhdrp = erts_encode_ext_dist_header_setup(
                    ctx.dflags,
                    &mut obuf,
                    ctx.extp,
                    acmp,
                    ctx.fragments,
                    ctx.from,
                    &mut ec,
                );
                ctx.dhdr_ext_size = ctx.extp - ctx.dhdrp;
                loop {
                    let mut reds = CONTEXT_REDS;
                    // Encode the control message.
                    let done = match erts_encode_dist_ext(
                        ctx.ctl,
                        &mut obuf,
                        &mut ctx.extp,
                        ctx.dflags,
                        acmp,
                        &mut ec,
                        &mut ctx.fragments,
                        &mut reds,
                    ) {
                        Ok(done) => done,
                        Err(_) => {
                            // The references stored so far go with the buffer
                            // (erts_dsend_context_dtor). The encoder's only failure on a
                            // heap term is the size limit.
                            obuf.release_slots();
                            return Some(DsigSendRes::TooLarge);
                        }
                    };
                    ctx.reds -= CONTEXT_REDS - reds;
                    if done {
                        break;
                    }
                }
                ctx.obuf = Some(obuf);
                ctx.u = Some(DsigSendU::Ec(ec));
                ctx.phase = if ctx.msg.is_none() {
                    DsigSendPhase::Fin
                } else {
                    DsigSendPhase::MsgEncode
                };
            }
            DsigSendPhase::MsgEncode => {
                let msg = ctx.msg.expect("MSG_ENCODE has a payload");
                let obuf = ctx.obuf.as_mut().expect("buffer allocated in ALLOC");
                let Some(DsigSendU::Ec(ec)) = ctx.u.as_mut() else {
                    unreachable!("the encode context is set up in ALLOC");
                };
                loop {
                    let mut local = CONTEXT_REDS;
                    let redsp = if ctx.no_trap {
                        &mut local
                    } else {
                        &mut ctx.reds
                    };
                    // The encoder's only failure on a heap term is the size limit.
                    let Ok(done) = erts_encode_dist_ext(
                        msg,
                        obuf,
                        &mut ctx.extp,
                        ctx.dflags,
                        acmp,
                        ec,
                        &mut ctx.fragments,
                        redsp,
                    ) else {
                        return Some(DsigSendRes::TooLarge);
                    };
                    if !ctx.no_trap {
                        if done {
                            break;
                        }
                        return Some(DsigSendRes::Continue);
                    }
                    ctx.reds -= CONTEXT_REDS - local;
                    if done {
                        break;
                    }
                }
                ctx.phase = DsigSendPhase::Fin;
            }
            DsigSendPhase::Fin => {
                let obuf = ctx.obuf.take().expect("buffer allocated in ALLOC");
                let Some(DsigSendU::Ec(ec)) = ctx.u.take() else {
                    unreachable!("the encode context is set up in ALLOC");
                };
                let fin = DsigFin {
                    fragments: std::mem::take(&mut ctx.fragments),
                    alloced_fragments: ctx.alloced_fragments,
                    dhdrp: ctx.dhdrp,
                    dhdr_ext_size: ctx.dhdr_ext_size,
                    from: ctx.from,
                };
                ctx.obufs = obuf.fin(ec, fin, &mut ctx.extp);
                ctx.phase = DsigSendPhase::Send;
                if ctx.reds <= 0 && !ctx.no_trap {
                    return Some(DsigSendRes::Continue);
                }
            }
            DsigSendPhase::Send => return None,
        }
    }
}

/// `ERTS_DSIG_SEND_PHASE_SEND`: verify that the connection still exists, enqueue as many
/// fragments as the reductions and the busy limit allow, suspend the sender when the queue
/// is busy, and tell the controller (dist command of a port, `dist_data` of a process). A
/// pending connection keeps the buffers until it is set up.
// Port of erts/emulator/beam/dist.c (erts_dsig_send, ERTS_DSIG_SEND_PHASE_SEND), OTP-29.1.1.
fn dsig_send_phase_send(
    ctx: &mut ErtsDSigSendContext,
    mut c_p: Option<&mut crate::CP<'_>>,
) -> DsigSendRes {
    use arinsal_term::pflags::F_FRAGMENTED_SEND;

    let dep = ctx.dep.expect("a prepared context has its entry");
    let entry = dep.rlock();
    if entry.state == node_tables::ConnState::Exiting
        || entry.state == node_tables::ConnState::Idle
        || dep.connection_id() != ctx.connection_id
    {
        // Not the same connection as when we started; drop message.
        drop(entry);
        drop(std::mem::take(&mut ctx.obufs));
        if let Some(p) = c_p {
            p.heap_mut().abi.flags &= !F_FRAGMENTED_SEND;
        }
        return DsigSendRes::Ok;
    }
    let limit = super::erts_dist_buf_busy_limit();
    let mut qsize = dep.qsize.load(Ordering::Relaxed);
    // How many fragments to send: depends on the space left in the queue and the reductions.
    let mut obsz = 0i64;
    let fragments = ctx.obufs.count_while(|obuf| {
        if !((ctx.reds > 0 && (ctx.ignore_busy || qsize + obsz < limit))
            || ctx.no_trap
            || ctx.no_suspend)
        {
            return false;
        }
        if !ctx.no_trap && !ctx.no_suspend {
            ctx.reds -= DSIG_FRAGMENT_REDS;
        }
        obsz += obuf.size_obuf() as i64;
        true
    });
    debug_assert!(fragments == ctx.obufs.len() || (!ctx.no_trap && !ctx.no_suspend));
    let cid = dep.cid();
    let mut notify_proc = None;
    let mut suspended = false;
    let mut resume = None;
    let mut q = dep.qlock();
    let mut empty_fill = false;
    super::update_qsizes(
        &dep,
        &q,
        Some(&mut empty_fill),
        Some(&mut qsize),
        obsz,
        if ctx.ignore_busy { obsz } else { 0 },
    );
    let mut qflgs = super::de_qflags_read(&dep);
    if qflgs & node_tables::ERTS_DE_QFLG_BUSY == 0 && qsize >= limit {
        qflgs = super::de_qflags_read_set(&dep, &q, node_tables::ERTS_DE_QFLG_BUSY)
            | node_tables::ERTS_DE_QFLG_BUSY;
    }
    if empty_fill && cid.is_pid() && dep.notify.swap(false, Ordering::SeqCst) {
        // Previously empty queue and notification requested.
        notify_proc = Pid::from_term(cid);
    }
    ctx.obufs.enqueue(fragments, &mut q.out_queue);
    if qflgs & node_tables::ERTS_DE_QFLG_BUSY != 0 && !ctx.ignore_busy && !ctx.no_suspend {
        drop(q);
        let p = c_p
            .as_deref_mut()
            .expect("a sender that can suspend is a process");
        let probe = p.proc_ptr();
        let plp = crate::erts_proclist_create(&probe.erts_proc_inc_refc());
        // erts_suspend only: the BIF that gets ERTS_DSIG_SEND_YIELD gives up its slice
        // (ERTS_BIF_YIELD_RETURN), the exit continuation yields with BUMP_ALL_REDS.
        crate::suspend::suspend_self(p);
        suspended = true;
        q = dep.qlock();
        if super::de_qflags_read(&dep) & node_tables::ERTS_DE_QFLG_BUSY != 0 {
            // Enqueue suspended process on dist entry.
            q.suspended.store_last(plp);
        } else {
            // was busy, but isn't now
            resume = Some(plp);
        }
    }
    drop(q);
    if entry.state != node_tables::ConnState::Pending {
        if cid.is_port() {
            super::erts_schedule_dist_command(&dep, cid);
        }
    } else {
        notify_proc = None;
    }
    drop(entry);
    if let Some(pid) = notify_proc {
        super::notify_dist_data(c_p.as_deref(), pid);
    }
    let Some(p) = c_p else {
        debug_assert!(ctx.obufs.is_empty());
        return DsigSendRes::Ok;
    };
    let resume = resume.is_some_and(|plp| {
        // erts_resume(ctx->c_p, ERTS_PROC_LOCK_MAIN); erts_proclist_destroy(plp). The caller
        // still yields as if it suspended.
        crate::suspend::resume_self(p);
        drop(plp);
        true
    });
    let sender = p
        .process()
        .self_pid()
        .expect("a distribution sender has a pid");
    // monitor_busy_dist_port(ctx->c_p, cid), with fragments left (ERTS_DSIG_SEND_CONTINUE) or
    // after suspending (ERTS_DSIG_SEND_YIELD), unless the entry was no longer busy.
    if !resume && (suspended || !ctx.obufs.is_empty()) {
        crate::natives::erts_debug::monitor_busy_dist_port(sender, cid);
    }
    if !ctx.obufs.is_empty() {
        // More fragments left to be sent, yield and re-schedule.
        p.heap_mut().abi.flags |= F_FRAGMENTED_SEND;
        DsigSendRes::Continue
    } else {
        p.heap_mut().abi.flags &= !F_FRAGMENTED_SEND;
        if suspended {
            DsigSendRes::Yield
        } else {
            DsigSendRes::Ok
        }
    }
}

arinsal_term::magic_payload!(
    crate::bif_traps::TrapContext<ErtsDSigSendContext> => erts_dsend_context_dtor,
);

/// `erts_dsend_export_trap_context`: the context is copied as it is into a magic binary
/// (`sys_memcpy`), `ctl` re-pointed into the copy's `ctl_heap`, and the atom cache map in use
/// copied into the binary's own map, so that the send can resume on another scheduler and
/// after other sends reused the scheduler's map. `ctx` is left a context that is no longer
/// used. Returns the magic reference.
// Port of erts/emulator/beam/dist.c (erts_dsend_export_trap_context), OTP-29.1.1.
pub(crate) fn erts_dsend_export_trap_context(
    p: &mut crate::CP<'_>,
    ctx: &mut ErtsDSigSendContext,
) -> Term {
    // sizeof(struct exported_ctx): ErtsDSigSendContext (dist.h, measured on the OTP-29.1.1
    // arm64 Darwin build) and ErtsAtomCacheMap (external.h: three ints, 2048 cix ints, then
    // 2048 eight-byte-aligned atom/index pairs).
    const ERTS_DSIG_SEND_CONTEXT_SIZE: usize = 536;
    const ERTS_ATOM_CACHE_MAP_SIZE: usize =
        (3_usize * 4 + 2048 * 4).next_multiple_of(8) + 2048 * 16;
    debug_assert_eq!(ctx.ctl, arinsal_term::make_tuple(&ctx.ctl_heap));
    if ctx.acmp && ctx.acm.is_none() {
        with_acmp(true, None, |acmp| {
            let acmp = acmp.expect("the scheduler's atom cache map");
            ctx.acm = Some(Box::new(acmp.clone()));
        });
    }
    let dst = crate::bif_traps::TrapContext::new(std::mem::take(ctx));
    let state = arinsal_term::MagicBin::with_erts_payload_size_and_refn(
        dst,
        ERTS_DSIG_SEND_CONTEXT_SIZE + ERTS_ATOM_CACHE_MAP_SIZE,
        crate::unique::next_ref_words(),
    );
    let mref =
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut())).magic_ref(state);
    // dst->ctx.ctl = make_tuple(dst->ctx.ctl_heap).
    mref.with_magic_payload_mut::<crate::bif_traps::TrapContext<ErtsDSigSendContext>, _>(|dst| {
        dst.0.ctl = arinsal_term::make_tuple(&dst.0.ctl_heap);
    })
    .expect("the exported context");
    mref
}

/// `dsend_continue_trap_1` up to the result switch: `ctx->reds = ERTS_BIF_REDS_LEFT(BIF_P) *
/// TERM_TO_BINARY_LOOP_FACTOR` and `erts_dsig_send(ctx)` on the context of a parked send.
// Port of erts/emulator/beam/bif.c (dsend_continue_trap_1), OTP-29.1.1.
pub(crate) fn dsend_continue(p: &mut crate::CP<'_>, ctx: &mut ErtsDSigSendContext) -> DsigSendRes {
    ctx.reds = i64::from(p.process().heap.abi.fcalls.max(0)) * TERM_TO_BINARY_LOOP_FACTOR;
    erts_dsig_send(ctx, Some(p))
}

/// `dsig_send_ctl`: send the control tuple `ctx->ctl` without a payload.
// Port of erts/emulator/beam/dist.c (dsig_send_ctl), OTP-29.1.1.
pub(crate) fn dsig_send_ctl(
    ctx: &mut ErtsDSigSendContext,
    c_p: Option<&mut crate::CP<'_>>,
) -> DsigSendRes {
    ctx.msg = None;
    ctx.from = Term::NON_VALUE.word();
    // Provoke the assert below (no reduction count without msg).
    ctx.reds = 1;
    let ret = erts_dsig_send(ctx, c_p);
    debug_assert_ne!(ret, DsigSendRes::Continue);
    ret
}

#[cfg(test)]
impl ErtsDSigSendContext {
    /// The encode phases (`INIT` .. `FIN`) of a context sent without a process on a
    /// connection with `dflags`, using the atom cache map `acmp`: the output buffers.
    pub(crate) fn encode_no_proc(
        &mut self,
        dflags: u64,
        acmp: Option<&ErtsAtomCacheMap>,
    ) -> arinsal_external::dist::ErtsDistOutputQueue {
        self.dflags = dflags;
        self.no_trap = true;
        self.no_suspend = true;
        self.from = dsig_from(None);
        self.acmp = acmp.is_some();
        assert_eq!(dsig_send_encode(self, acmp), None);
        let mut queue = arinsal_external::dist::ErtsDistOutputQueue::default();
        self.obufs.enqueue(self.obufs.len(), &mut queue);
        queue
    }
}

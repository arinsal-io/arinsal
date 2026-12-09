//! Process creation of erl_process.c, plus the process BIFs that do not trap or yield.
//!
//! Port of erts/emulator/beam/erl_process.c (erts_parse_spawn_opts, erl_create_process,
//! erts_send_local_spawn_reply, resume_process_1, erts_internal_is_process_executing_dirty_1,
//! erts_internal_no_aux_work_threads_0, request_system_task) and erl_process.h (ErlSpawnOpts,
//! ERTS_SET_DEFAULT_SPAWN_OPTS), OTP-29.1.1. Creation works from the parent (`c_p`) alone: the
//! child is allocated, its heap sized and filled, its links and monitors installed, and it is
//! queued on the calling scheduler's run queue. Only tracing and seq_trace reach the scheduler's
//! data through `c_p`, as the trace calls of `erl_create_process` take the tracer through
//! the scheduler. `erts_internal:suspend_process/2` is `bif_table[].f` (`BIF_RET` of
//! `erts_internal_suspend_process_2`; `maybe_elevate_sig_handling_prio` is the send path).

use crate::erl_init::{BIN_VH_MIN_SIZE, ERTS_MAX_GEN_GCS, H_MIN_SIZE};
use crate::erl_process::{ERTS_DEFAULT_SPO_FLAGS, SPO_ASYNC_DIST, SPO_OFF_HEAP_MSGQ};
use crate::natives::bif::{bif_badarg, erts_bif_prep_error};
use crate::process::{MaxHeap, Message};
use crate::{Pid, Priority};
use crate::{Process, VmError};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{Atom, TemporaryHeapFactory, Term, TermBuilder, TermKind, atoms};
use std::mem::MaybeUninit;
use std::sync::atomic::Ordering;

/// `ErlSpawnOpts`: the options `erl_create_process` takes.
// Port of erts/emulator/beam/erl_process.h (ErlSpawnOpts, SPO_* flags), OTP-29.1.1.
pub(crate) struct ErlSpawnOpts {
    /// `SPO_LINK`, with `link_oflags & ERTS_ML_FLG_PRIO_ML` as `link_priority`.
    pub link: bool,
    pub link_priority: bool,
    /// `SPO_MONITOR` with `monitor_tag` and `monitor_oflags`.
    pub monitor: Option<SpawnMonitor>,
    /// `flags & SPO_USE_ARGS`: one of min_heap_size, priority, fullsweep_after,
    /// max_heap_size or scheduler was given, so the fields below are used.
    pub use_args: bool,
    pub min_heap_size: usize,
    pub min_vheap_size: usize,
    pub max_gen_gcs: u16,
    pub max_heap: MaxHeap,
    pub priority: Priority,
    /// `scheduler`: 0 is unbound.
    pub scheduler: usize,
    /// `SPO_OFF_HEAP_MSGQ`, selected by the boot default or a spawn option.
    pub off_heap_msgq: bool,
    /// `SPO_ASYNC_DIST`.
    pub async_dist: bool,
    /// `SPO_SYSTEM_PROC`, set by `erl_spawn_system_process` (erl_init.c).
    pub system_proc: bool,
    /// `SPO_ASYNC`: a `spawn_request`, which replies and records `mfa` as the initial call.
    pub r#async: bool,
    /// `SPO_NO_SMSG` / `SPO_NO_EMSG`.
    pub no_smsg: bool,
    pub no_emsg: bool,
    /// `so->tag`, `so->opts` and `so->mfa`.
    pub tag: Term,
    pub opts: Term,
    pub mfa: Option<(Atom, Atom, usize)>,
    /// `so->mref`: the monitor (or spawn_request) reference `erl_create_process` made.
    pub mref: Term,
}

/// `monitor_tag` and `monitor_oflags` of `SPO_MONITOR`.
pub(crate) struct SpawnMonitor {
    /// The tag on the caller's heap; `erts_monitor_create` copies it.
    pub tag: Option<Term>,
    /// `so->monitor_oflags`: the `erts_monitor_opts` flags the origin half gets.
    pub oflags: u32,
}

/// `so->error_code` of a failed `erl_create_process`.
pub(crate) enum CreateError {
    Badarg,
    SystemLimit,
    Init,
}

impl CreateError {
    /// `BIF_ERROR(c_p, so.error_code)`.
    pub(crate) fn into_freason(self) -> u64 {
        match self {
            CreateError::Badarg => arinsal_term::exc::EXC_BADARG,
            CreateError::SystemLimit => arinsal_term::exc::EXC_SYSTEM_LIMIT,
            CreateError::Init => arinsal_term::exc::EXC_UNDEF,
        }
    }
}

impl From<VmError> for CreateError {
    fn from(_error: VmError) -> Self {
        CreateError::Init
    }
}

impl ErlSpawnOpts {
    /// `ERTS_SET_DEFAULT_SPAWN_OPTS(&so)`: `erts_default_spo_flags`, no options, `spawn_reply`.
    // Port of erts/emulator/beam/erl_process.h (ERTS_SET_DEFAULT_SPAWN_OPTS), OTP-29.1.1.
    pub(crate) fn new() -> Self {
        let flags = ERTS_DEFAULT_SPO_FLAGS.load(Ordering::Relaxed);
        Self {
            link: false,
            link_priority: false,
            monitor: None,
            use_args: false,
            // Only erts_parse_spawn_opts fills these fields for SPO_USE_ARGS.
            min_heap_size: 0,
            min_vheap_size: 0,
            max_gen_gcs: 0,
            max_heap: MaxHeap::default(),
            priority: Priority::Normal,
            scheduler: 0,
            off_heap_msgq: flags & SPO_OFF_HEAP_MSGQ != 0,
            async_dist: flags & SPO_ASYNC_DIST != 0,
            system_proc: false,
            r#async: false,
            no_smsg: false,
            no_emsg: false,
            tag: Term::atom(atoms::SPAWN_REPLY),
            opts: Term::NIL,
            mfa: None,
            mref: Term::NIL,
        }
    }
}

/// Outcome of `erts_parse_spawn_opts`: 0, `<0` (badopt) or `>0` (not a proper list).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParseResult {
    Ok,
    BadOpt,
    NotList,
}

/// `erts_parse_spawn_opts(sop, opts_list, tag, message_opt)`. `tag` is `Some` where
/// `reply_tag` is allowed; `message_opt` allows `reply`.
// Port of erts/emulator/beam/erl_process.c:12222 (erts_parse_spawn_opts), OTP-29.1.1.
pub(crate) fn erts_parse_spawn_opts(
    sop: &mut ErlSpawnOpts,
    opts_list: Term,
    mut tag: Option<&mut Term>,
    message_opt: bool,
) -> ParseResult {
    *sop = ErlSpawnOpts::new();
    sop.min_heap_size = H_MIN_SIZE.load(Ordering::Relaxed) as usize;
    sop.min_vheap_size = BIN_VH_MIN_SIZE.load(Ordering::Relaxed) as usize;
    sop.max_heap = crate::erl_gc::max_heap_size();
    sop.max_gen_gcs = ERTS_MAX_GEN_GCS.load(Ordering::Relaxed) as u16;
    if let Some(tag) = tag.as_deref_mut() {
        *tag = sop.tag;
    }
    let mut bad = false;
    let mut ap = opts_list;
    while ap.classify() == TermKind::List {
        // SAFETY: the option list is a BIF argument, rooted for the call.
        let Some((arg, tail)) = (unsafe { ap.cons_ref() }) else {
            break;
        };
        ap = tail;
        if arg == Term::atom(atoms::LINK) {
            sop.link = true;
        } else if arg == Term::atom(atoms::MONITOR) {
            sop.monitor = Some(SpawnMonitor {
                tag: None,
                oflags: 0,
            });
        } else if let Some((key, val)) = crate::natives::proc::tuple2(arg) {
            if !parse_tuple_option(sop, key, val, tag.as_deref_mut(), message_opt) {
                bad = true;
            }
        } else {
            bad = true;
        }
    }
    if ap != Term::NIL {
        return ParseResult::NotList;
    }
    if sop.max_heap.size != 0 && sop.max_heap.size < sop.min_heap_size as u64 {
        bad = true;
    }
    if bad {
        ParseResult::BadOpt
    } else {
        ParseResult::Ok
    }
}

/// One `{Key, Value}` option of `erts_parse_spawn_opts`; `false` is `result = -1`.
fn parse_tuple_option(
    sop: &mut ErlSpawnOpts,
    arg: Term,
    val: Term,
    tag: Option<&mut Term>,
    message_opt: bool,
) -> bool {
    let atom = |a| Term::atom(a);
    if arg == atom(atoms::PRIORITY) {
        sop.use_args = true;
        sop.priority = match val {
            v if v == atom(atoms::MAX) => Priority::Max,
            v if v == atom(atoms::HIGH) => Priority::High,
            v if v == atom(atoms::NORMAL) => Priority::Normal,
            v if v == atom(atoms::LOW) => Priority::Low,
            _ => return false,
        };
    } else if arg == atom(atoms::ASYNC_DIST) {
        if val == atom(atoms::TRUE) {
            sop.async_dist = true;
        } else if val == atom(atoms::FALSE) {
            sop.async_dist = false;
        } else {
            return false;
        }
    } else if arg == atom(atoms::MESSAGE_QUEUE_DATA) {
        if val == atom(atoms::ON_HEAP) {
            sop.off_heap_msgq = false;
        } else if val == atom(atoms::OFF_HEAP) {
            sop.off_heap_msgq = true;
        } else {
            return false;
        }
    } else if arg == atom(atoms::MIN_HEAP_SIZE) && val.as_small().is_some() {
        sop.use_args = true;
        let size = val.as_small().unwrap_or(-1);
        if size < 0 {
            return false;
        }
        sop.min_heap_size =
            crate::erl_gc::process_heap_minimum(size, H_MIN_SIZE.load(Ordering::Relaxed));
    } else if arg == atom(atoms::MAX_HEAP_SIZE) {
        sop.use_args = true;
        match crate::natives::proc::parse_max_heap_from(val, crate::erl_gc::max_heap_size()) {
            Ok(limit) => sop.max_heap = limit,
            Err(()) => return false,
        }
    } else if arg == atom(atoms::MIN_BIN_VHEAP_SIZE) && val.as_small().is_some() {
        let size = val.as_small().unwrap_or(-1);
        if size < 0 {
            return false;
        }
        sop.min_vheap_size =
            crate::erl_gc::process_heap_minimum(size, BIN_VH_MIN_SIZE.load(Ordering::Relaxed));
    } else if arg == atom(atoms::FULLSWEEP_AFTER) && val.as_small().is_some() {
        sop.use_args = true;
        let gcs = val.as_small().unwrap_or(-1);
        if gcs < 0 {
            return false;
        }
        sop.max_gen_gcs = gcs as u16;
    } else if arg == atom(atoms::SCHEDULER) && val.as_small().is_some() {
        sop.use_args = true;
        let scheduler = val.as_small().unwrap_or(-1);
        let schedulers = crate::erl_process::erts_scheduler_if_started()
            .map_or(0, |scheduler| scheduler.scheduler_count());
        if scheduler < 0 || schedulers < scheduler as usize {
            return false;
        }
        sop.scheduler = scheduler as usize;
    } else if arg == atom(atoms::REPLY) {
        if !message_opt {
            return false;
        }
        let (no_smsg, no_emsg) = match val {
            v if v == atom(atoms::ERROR_ONLY) => (true, false),
            v if v == atom(atoms::SUCCESS_ONLY) => (false, true),
            v if v == atom(atoms::NO) => (true, true),
            v if v == atom(atoms::YES) => (false, false),
            _ => return false,
        };
        sop.no_smsg = no_smsg;
        sop.no_emsg = no_emsg;
    } else if arg == atom(atoms::REPLY_TAG) {
        let Some(tag) = tag else {
            return false;
        };
        *tag = val;
    } else if arg == atom(atoms::LINK) {
        let Some(priority) = crate::natives::bif::erts_link_opts(val) else {
            return false;
        };
        sop.link_priority = priority;
        sop.link = true;
    } else if arg == atom(atoms::MONITOR) {
        let Some((oflags, tag)) = crate::natives::bif::erts_monitor_opts(val) else {
            return false;
        };
        sop.monitor = Some(SpawnMonitor {
            tag: crate::signals::monitor_tag(tag),
            oflags,
        });
    } else {
        return false;
    }
    true
}

/// The child `create_child` has built and inserted but not yet queued.
struct UnscheduledChild {
    spawned: crate::SpawnedProcess,
    /// The parent had a token, now copied to the child (`have_seqtrace(token)`).
    seq_spawn: bool,
}

/// `erl_create_process(parent, mod, func, args, so)`: the child's pid, with `so.mref` set
/// to the monitor or spawn_request reference.
// Port of erts/emulator/beam/erl_process.c:12437 (erl_create_process), OTP-29.1.1. The child
// starts at erlang:apply/3 with `mod`, `func` and `args` in X0..X2, its links and monitors
// exist before it is inserted, the spawn_request reply is queued before it can run, and it is
// added to the parent's run queue last.
pub(crate) fn erl_create_process(
    p: &mut crate::CP<'_>,
    module: Term,
    function: Term,
    args: Term,
    so: &mut ErlSpawnOpts,
) -> Result<Term, CreateError> {
    let parent_pid = p.process().self_pid().ok_or(CreateError::SystemLimit)?;
    // The reference is made before the arguments are checked, as erts does.
    let spawn_ref = if so.monitor.as_ref().is_some_and(|monitor| {
        monitor.oflags & crate::monitor_link::node_flag::STATE_ALIAS_MASK != 0
    }) {
        crate::natives::erl_bif_unique::erts_make_pid_ref(p)
    } else if so.monitor.is_some() || so.r#async || crate::seq_trace::has_token(p.process()) {
        crate::natives::erl_bif_unique::erts_make_ref(p)
    } else {
        Term::NIL
    };
    if so.monitor.is_some() || so.r#async {
        so.mref = spawn_ref;
    }
    let (Some(m), Some(f), Some(arity)) = (
        module.as_atom(),
        function.as_atom(),
        crate::signals::list_length(args),
    ) else {
        return Err(CreateError::Badarg);
    };
    let UnscheduledChild {
        mut spawned,
        seq_spawn,
    } = create_child(
        p,
        parent_pid,
        (module, function, args),
        (m, f, arity),
        so,
        spawn_ref,
    )?;
    let pid = spawned.pid();
    let pid_term = pid.to_term().ok_or(CreateError::SystemLimit)?;
    crate::trace::erl_create_process_tracer_refs(p.proc_ptr(), &mut spawned, parent_pid, so.link);
    // seq_trace is handled before regular tracing as the latter may touch the trace token;
    // each releases the child's STATUS and TRACE first (erl_process.c:12813, 12879, 12892).
    let child_trace_locks =
        crate::process_lock::ERTS_PROC_LOCK_STATUS | crate::process_lock::ERTS_PROC_LOCK_TRACE;
    if seq_spawn {
        spawned.unlock_minor(child_trace_locks);
        seq_spawn_request_events(
            p,
            parent_pid,
            &mut spawned,
            (module, function, args, arity),
            so,
            spawn_ref,
        );
    }
    if crate::trace::spawn_interested(p.process(), parent_pid, &spawned) {
        spawned.unlock_minor(child_trace_locks);
        trace_spawn(p.process(), &spawned, (module, function, args), so.link)?;
    }
    let mut seq_reply_token = Term::NIL;
    if seq_spawn {
        seq_reply_token = seq_spawn_reply_events(p, parent_pid, &mut spawned, so, spawn_ref);
    }
    if so.r#async && !so.no_smsg {
        erts_send_local_spawn_reply(
            p,
            Some(pid),
            so.tag,
            spawn_ref,
            pid.to_term()
                .ok_or_else(|| VmError::Unsupported("pid limit".into()))?,
            seq_reply_token,
        )?;
    }
    // Activate the child after releasing its main lock.
    crate::erts_schedule_spawned(spawned);
    Ok(pid_term)
}

/// `trace_proc_spawn(parent, am_spawn, ...)` and, for a link, `trace_proc(..., am_link, ...)`.
// Port of erts/emulator/beam/erl_process.c (erl_create_process: F_TRACE_PROCS), OTP-29.1.1.
#[cold]
#[inline(never)]
fn trace_spawn(
    parent: &Process,
    child: &crate::SpawnedProcess,
    mfa: (Term, Term, Term),
    linked: bool,
) -> Result<(), VmError> {
    let (module, function, args) = mfa;
    let mut heap = arinsal_term::VecHeap::new();
    let mfa = TermBuilder::new(&mut heap)
        .tuple(&[module, function, args])
        .map_err(|error| VmError::Unsupported(format!("spawn trace MFA: {error:?}")))?;
    child.with_process(|child| crate::trace::spawned(parent, child, mfa, linked));
    Ok(())
}

/// The seq_trace spawn_request message of a spawn after the child got its token, sent and
/// received.
// Port of erts/emulator/beam/erl_process.c:12818-12832 (erl_create_process: have_seqtrace),
// OTP-29.1.1.
#[cold]
#[inline(never)]
fn seq_spawn_request_events(
    p: &mut crate::CP<'_>,
    parent_pid: Pid,
    spawned: &mut crate::SpawnedProcess,
    call: (Term, Term, Term, usize),
    so: &ErlSpawnOpts,
    spawn_ref: Term,
) {
    let (module, function, args, arity) = call;
    let child = Term::from(spawned.pid());
    // `tmp_heap2[4]` (the MFA) and `tmp_heap[9]` (the 8-tuple).
    let mut tmp_heap = [const { MaybeUninit::<u64>::uninit() }; 4 + 9];
    let mut factory = TemporaryHeapFactory::tmp_init(&mut tmp_heap, ErtsAlcType::TMP);
    let mut hp = TermBuilder::new(&mut factory);
    let mfa = hp.tuple3(module, function, Term::make_small(arity as i64));
    let seq_msg = hp
        .tuple(&[
            Term::atom(atoms::SPAWN_REQUEST),
            spawn_ref,
            Term::from(parent_pid),
            p.heap().abi.group_leader,
            mfa,
            so.opts,
            so.tag,
            args,
        ])
        .expect("an 8-tuple fits the temporary heap");
    // The child is not yet scheduled: its token is read under the main lock the creator
    // holds.
    let token = spawned.with_task(|child| crate::seq_trace::token_of(child.process()));
    for kind in [crate::seq_trace::SEND, crate::seq_trace::RECEIVE] {
        crate::seq_trace::seq_trace_output(token, seq_msg, kind, child, p.process());
    }
}

/// The seq_trace part of a spawn after links and monitors: `seq_trace_update_serial(p)` of the
/// child and, for a synchronous spawn, the simulated reply. Returns the child's token, which
/// an asynchronous spawn's reply carries.
// Port of erts/emulator/beam/erl_process.c:12961-12965 and 12980-13003 (erl_create_process:
// have_seqtrace), OTP-29.1.1.
#[cold]
#[inline(never)]
fn seq_spawn_reply_events(
    p: &mut crate::CP<'_>,
    parent_pid: Pid,
    spawned: &mut crate::SpawnedProcess,
    so: &ErlSpawnOpts,
    spawn_ref: Term,
) -> Term {
    let child = Term::from(spawned.pid());
    let reply = spawned.with_task(|child| {
        crate::seq_trace::update_serial(child.as_ptr());
        crate::seq_trace::token_of(child.process())
    });
    if !so.r#async {
        // Simulate spawn reply message...
        let mut tmp_heap = [const { MaybeUninit::<u64>::uninit() }; 5];
        let mut factory = TemporaryHeapFactory::tmp_init(&mut tmp_heap, ErtsAlcType::TMP);
        let seq_msg = TermBuilder::new(&mut factory)
            .tuple(&[so.tag, spawn_ref, Term::atom(atoms::OK), child])
            .expect("a 4-tuple fits the temporary heap");
        let parent_id = Term::from(parent_pid);
        // `Uint serial = SEQ_TRACE_T_SERIAL(token)`: erts stores the tagged word, not its
        // value, in the parent's counters, and `erl` reports it in the next token.
        let serial = crate::seq_trace::token_serial(reply).word();
        crate::seq_trace::seq_trace_output(
            reply,
            seq_msg,
            crate::seq_trace::SEND,
            parent_id,
            p.process(),
        );
        // Update parent as if receive...
        p.heap_mut().abi.seq_trace_lastcnt = serial;
        p.heap_mut().abi.seq_trace_clock = serial;
        crate::seq_trace::seq_trace_output(
            reply,
            seq_msg,
            crate::seq_trace::RECEIVE,
            parent_id,
            p.process(),
        );
    }
    reply
}

/// Queue `{Tag, Ref, ok, Pid}` from the child, or an error reply from the local node.
// Port of erts/emulator/beam/erl_process.c:13146 (erts_send_local_spawn_reply), OTP-29.1.1.
pub(crate) fn erts_send_local_spawn_reply(
    p: &mut crate::CP<'_>,
    child: Option<Pid>,
    tag: Term,
    reference: Term,
    result: Term,
    token: Term,
) -> Result<(), VmError> {
    let parent_pid = p.process().self_pid().expect("spawn request has a parent");
    let status = Term::atom(if child.is_some() {
        atoms::OK
    } else {
        atoms::ERROR
    });
    let message = {
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        TermBuilder::new(&mut heap)
            .tuple(&[tag, reference, status, result])
            .map_err(|error| VmError::Unsupported(format!("spawn reply: {error:?}")))?
    };
    let mut envelope = Message::copy_from(message)?;
    let scheduler = crate::erl_process::try_erts_scheduler()?;
    let sent = if let Some(child) = child {
        if token != Term::NIL {
            // `token_copy = copy_struct(token, ...)`, traced as sent, then
            // `ERL_MESSAGE_TOKEN(mp) = token_copy`.
            envelope.message_words_mut().copy_token(token);
            let token = envelope.message_words().token();
            crate::seq_trace::seq_trace_output(
                token,
                message,
                crate::seq_trace::SEND,
                Term::from(parent_pid),
                p.process(),
            );
        }
        scheduler.send(child, parent_pid, envelope)
    } else {
        envelope.set_from(Term::atom(arinsal_term::this_node().0));
        scheduler.send_node(parent_pid, envelope)
    };
    sent.map_err(|error| VmError::Unsupported(format!("spawn_reply: {error}")))
}

/// `erl_create_process` up to the point where the child is linked and ready to be queued: the
/// part that needs only the parent (`c_p`).
// Port of erts/emulator/beam/erl_process.c:12437 (erl_create_process), OTP-29.1.1.
fn create_child(
    p: &mut crate::CP<'_>,
    parent_pid: Pid,
    call: (Term, Term, Term),
    mfa: (Atom, Atom, usize),
    so: &ErlSpawnOpts,
    spawn_ref: Term,
) -> Result<UnscheduledChild, CreateError> {
    let (module, function, args) = call;
    // `p->u.initial`: the spawned MFA, or `so->mfa` of a spawn_request.
    let (m, f, arity) = so.mfa.unwrap_or(mfa);
    let scheduler = crate::erl_process::try_erts_scheduler()?;
    let parent_probe = p.proc_ptr();
    // `SPO_USE_ARGS`: the parsed values; otherwise H_MIN_SIZE, BIN_VH_MIN_SIZE, H_MAX_SIZE and
    // erts_max_gen_gcs.
    let (min_heap, min_bin_vheap, fullsweep_after, max_heap, priority, bound) = if so.use_args {
        (
            so.min_heap_size,
            so.min_vheap_size,
            so.max_gen_gcs,
            so.max_heap,
            so.priority,
            (so.scheduler != 0).then_some(so.scheduler),
        )
    } else {
        (
            H_MIN_SIZE.load(Ordering::Relaxed) as usize,
            BIN_VH_MIN_SIZE.load(Ordering::Relaxed) as usize,
            ERTS_MAX_GEN_GCS.load(Ordering::Relaxed) as u16,
            crate::erl_gc::max_heap_size(),
            Priority::Normal,
            None,
        )
    };
    let literals = arinsal_term::copy_literal_areas();
    let arg_size = std::cell::Cell::new(0);
    let group_leader = p.heap().abi.group_leader;
    let group_leader_words = if group_leader.is_immed() {
        0
    } else {
        arinsal_term::size_object(group_leader)
    };
    // Port of erts/emulator/beam/erl_process.c (erl_create_process), OTP-29.1.1: alloc_process
    // takes the process struct and its table entry first, and the fields are then initialized
    // in place.
    let system_proc = so.system_proc;
    let init_child = |child_pid: Pid, child: &mut crate::CP<'_>| -> Result<(), VmError> {
        child.heap_mut().set_fullsweep_after(fullsweep_after);
        // Port of erts/emulator/beam/erl_process.c:12552-12553 (erl_create_process:
        // SPO_ASYNC_DIST sets F_ASYNC_DIST), OTP-29.1.1.
        child
            .heap_mut()
            .set_flag(arinsal_term::pflags::F_ASYNC_DIST, so.async_dist);
        child.set_max_heap(max_heap);
        if so.off_heap_msgq {
            child.init_off_heap_msgq();
        }
        // Port of erl_process.c:12614 (`p->current = &p->u.initial`), OTP-29.1.1.
        child.set_initial_mfa(m, f, arity);
        // Port of erts/emulator/beam/erl_process.c:12656 (erl_create_process, STORE_NC).
        child.heap_mut().abi.group_leader = if group_leader_words == 0 {
            group_leader
        } else {
            arinsal_term::copy_struct(
                group_leader,
                &mut arinsal_term::ProcessHeapHandle(child.heap_mut()),
                group_leader_words,
            )
        };
        child.heap_mut().abi.parent = parent_pid.into();
        // `args` is copied with copy_struct_litopt and the three arg registers take mod, func
        // and the copy.
        let copied_args = {
            let mut heap = arinsal_term::ProcessHeapHandle(child.heap_mut());
            arinsal_term::copy_struct_litopt(args, &mut heap, arg_size.get(), &literals)
        };
        let arg_reg = crate::proc_create::arg_reg_mut(&mut child.heap_mut().abi);
        arg_reg[0] = module;
        arg_reg[1] = function;
        arg_reg[2] = copied_args;
        // Port of erts/emulator/beam/erl_process.c:12616 (erl_create_process: `p->i =
        // beam_run_process; p->arity = 3`), OTP-29.1.1: the stub applies X0..X2.
        child.erl_create_process_stack()?;
        child.set_run_process_entry()?;
        // The link must be on the child before it becomes schedulable.
        if so.link {
            child
                .links_mut()
                .insert(crate::proc_create::process_link(parent_pid, false));
        }
        if let Some(monitor) = so.monitor.as_ref() {
            // Port of erts/emulator/beam/erl_process.c:12932-12942 (erl_create_process):
            // the child has a pid and remains locked while both monitor halves are installed.
            let (origin, target) = crate::proc_create::ProcessMonitor::create_with_oflags(
                crate::monitor_link::node_type::MONITOR_PROC,
                spawn_ref,
                monitor.oflags,
                parent_pid.into(),
                child_pid.into(),
                arinsal_term::Term::NIL,
                monitor.tag,
            );
            p.monitors_mut().insert(origin);
            child.lt_monitors_mut().insert(target);
            // erl_process.c:12942 (erl_create_process): ERTS_ML_FLG_PRIO_ML.
            if monitor.oflags & crate::monitor_link::node_flag::PRIO_ML != 0 {
                p.prio_item_added(crate::receive::PrioItemType::Monitor);
            }
        }
        Ok(())
    };
    let spawned = scheduler.spawn_unscheduled_try_prepare_init(
        parent_probe.process(),
        || {
            // erts allocates the Process before sizing the copied argument graph and
            // allocating its initial heap.
            let size = arinsal_term::size_object_litopt(args, &literals);
            arg_size.set(size);
            let heap_need = size
                .saturating_add(arinsal_term::s_reserved())
                .saturating_add(group_leader_words);
            Ok(arinsal_term::spawned_heap_words(heap_need, min_heap))
        },
        |heap_words, slot| {
            crate::proc_create::raw::initialize_spawned(
                slot,
                3,
                heap_words,
                min_heap,
                min_bin_vheap as u64,
            )
        },
        init_child,
        priority,
        bound,
        // erl_process.c:12559: `if (so->flags & SPO_SYSTEM_PROC) p->static_flags |=
        // ERTS_STC_FLG_SYSTEM_PROC`.
        if system_proc {
            crate::proc_create::ERTS_STC_FLG_SYSTEM_PROC
        } else {
            0
        },
    );
    let mut spawned = match spawned {
        Ok(spawned) => spawned,
        Err(crate::SpawnInitError::Init(_)) => return Err(CreateError::Init),
        // Port of erts/emulator/beam/erl_process.c (erl_create_process), OTP-29.1.1:
        // alloc_process logs this before setting SYSTEM_LIMIT when the process table is full.
        Err(crate::SpawnInitError::Table(_)) => {
            crate::utils::send_error_to_logger_str(group_leader, "Too many processes\n");
            return Err(CreateError::SystemLimit);
        }
    };
    let seq_spawn = crate::seq_trace::has_token(p.process()) && {
        spawned.with_task(|child| crate::seq_trace::spawn_prepare(p, child));
        true
    };
    if so.link {
        // `erts_link_tree_lookup_insert(&ERTS_P_LINKS(parent), lnk)` with `so->link_oflags`.
        p.links_mut().insert(crate::proc_create::process_link(
            spawned.pid(),
            so.link_priority,
        ));
        // erl_process.c:12922 (erl_create_process): ERTS_ML_FLG_PRIO_ML.
        if so.link_priority {
            p.prio_item_added(crate::receive::PrioItemType::Link);
        }
    }
    Ok(UnscheduledChild { spawned, seq_spawn })
}

/// `erts_internal:suspend_process/2`.
// Port of erts/emulator/beam/erl_process.c:9013 (erts_internal_suspend_process_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_suspend_process_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [pid, options] = crate::bif_table::bif_args::<2>(reg);
    crate::natives::proc::suspend_process(p, pid, options).word()
}

/// `erlang:resume_process/1`.
// Port of erts/emulator/beam/erl_process.c:9181 (resume_process_1), OTP-29.1.1.
pub(crate) extern "C" fn resume_process_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [target] = crate::bif_table::bif_args::<1>(reg);
    let Some(me) = p.process().self_pid() else {
        return bif_badarg(c_p);
    };
    let Some(target_pid) = Pid::from_term(target).filter(|pid| *pid != me) else {
        return bif_badarg(c_p);
    };
    match crate::suspend::resume_remote(p, me, target_pid) {
        None => bif_badarg(c_p),
        Some(()) => Term::atom(atoms::TRUE).word(),
    }
}

/// `erts_internal:is_process_executing_dirty/1`.
// Port of erts/emulator/beam/erl_process.c:9216 (erts_internal_is_process_executing_dirty_1),
// OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_is_process_executing_dirty_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [pid] = crate::bif_table::bif_args::<1>(reg);
    let Some(pid) = Pid::from_term(pid) else {
        return bif_badarg(c_p);
    };
    let dirty = crate::erts_proc_sched_data(p, |_, esdp| {
        crate::erts_internal_is_process_executing_dirty_1(esdp, pid)
    })
    .expect("dirty execution query runs on a scheduler");
    Term::atom(if dirty { atoms::TRUE } else { atoms::FALSE }).word()
}

/// `erts_internal:no_aux_work_threads/0`.
// Port of erts/emulator/beam/erl_process.c:9234 (erts_internal_no_aux_work_threads_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_no_aux_work_threads_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    // Port of erts/emulator/beam/erl_process.c:9234-9236: `BIF_RET(make_small(erts_no_aux_work_threads))`.
    let n = i64::from(arinsal_erts_process::ssi::erts_no_aux_work_threads());
    Term::make_small(n).word()
}

/// `erts_internal:request_system_task/3`.
// Port of erts/emulator/beam/erl_process.c:11309 (request_system_task), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_request_system_task_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [target, priority, operation] = crate::bif_table::bif_args::<3>(reg);
    let requester = crate::CP::bif_p(c_p.cast()).proc_ptr().pid().into();
    request_system_task(c_p.cast(), requester, target, priority, operation).word()
}

/// `erts_internal:request_system_task/4`.
// Port of erts/emulator/beam/erl_process.c:11309 (request_system_task), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_request_system_task_4(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [requester, target, priority, operation] = crate::bif_table::bif_args::<4>(reg);
    request_system_task(c_p.cast(), requester, target, priority, operation).word()
}

/// Queue one `ErtsProcSysTask` request and send its result to `requester`.
// Port of erts/emulator/beam/erl_process.c:11309 (request_system_task), OTP-29.1.1.
fn request_system_task(
    c_p: *mut Process,
    requester: Term,
    target: Term,
    priority: Term,
    operation: Term,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p.cast());
    let badarg = |p: &mut crate::CP<'_>| erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    let target_pid = Pid::from_term(target);
    if target_pid.is_none()
        && !crate::dist::ctl_external_pid(target)
            .is_some_and(|node| node == arinsal_term::this_node().0)
    {
        return badarg(p);
    }
    let priority = match priority.as_atom() {
        Some(atoms::INHERIT) => crate::Priority::from_index(crate::psflg::usr_prio(
            p.process()
                .proc_state()
                .load(std::sync::atomic::Ordering::Relaxed),
        ) as u8),
        Some(atoms::MAX) => crate::Priority::Max,
        Some(atoms::HIGH) => crate::Priority::High,
        Some(atoms::NORMAL) => crate::Priority::Normal,
        Some(atoms::LOW) => crate::Priority::Low,
        _ => return badarg(p),
    };
    let Some((arity, [req_type, req_id, arg0, arg1])) =
        crate::natives::raw::tuple_prefix::<4>(operation)
    else {
        return badarg(p);
    };
    if !(2..=2 + crate::ERTS_MAX_PROC_SYS_TASK_ARGS).contains(&arity) {
        return badarg(p);
    }
    let op = match req_type.as_atom() {
        Some(atoms::GARBAGE_COLLECT) => match arg0.as_atom() {
            Some(atoms::MAJOR) => crate::signals::ErtsProcSysTaskType::CollectMajor,
            Some(atoms::MINOR) => crate::signals::ErtsProcSysTaskType::CollectMinor,
            _ => return badarg(p),
        },
        Some(atoms::CHECK_PROCESS_CODE) if arg0.as_atom().is_some() => {
            crate::signals::ErtsProcSysTaskType::CheckProcessCode
        }
        Some(_) if req_type == crate::atom_cache::put("system_task_test") => {
            crate::signals::ErtsProcSysTaskType::SystemTaskTest
        }
        _ => return badarg(p),
    };
    let arg = [
        if arity >= 3 { arg0 } else { Term::NON_VALUE },
        if arity == 4 { arg1 } else { Term::NON_VALUE },
    ];
    let task = crate::SysTask::new(
        op,
        crate::natives::proc::priority_term(priority),
        requester,
        req_type,
        req_id,
        arg,
    );
    crate::signals::submit_sys_task(c_p, target_pid, priority, task, operation)
}

// Port of erts/emulator/beam/erl_process.c:11977-12008 (erts_sched_stat_term), OTP-29.1.1.
pub(crate) fn erts_sched_stat_term(p: &mut crate::CP<'_>, total: bool) -> Term {
    let names = [
        "process_max",
        "process_high",
        "process_normal",
        "process_low",
        "port",
    ];
    let stats = crate::sched_stat::snapshot(total);
    let mut rows = Vec::with_capacity(names.len());
    for (name, (executed, migrated)) in names.into_iter().zip(stats) {
        let executed = crate::utils::non_neg(p, executed);
        let migrated = crate::utils::non_neg(p, migrated);
        rows.push(crate::utils::tuple(
            p,
            &[crate::atom_cache::put(name), executed, migrated],
        ));
    }
    crate::utils::cons_list(p, &rows)
}

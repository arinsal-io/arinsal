//! Tracer modules: the callbacks of each, resolved once from its NIF library, and the calls into
//! them.
//!
//! Port of erts/emulator/beam/erl_trace.c (init_tracer_template,
//! load_tracer_nif, lookup_tracer_nif, erts_tracer_nif_clear, erts_term_to_tracer,
//! erts_tracer_to_term, send_to_tracer_nif_raw, call_enabled_tracer, erts_is_tracer_enabled)
//! and erl_ptab.h (ERTS_TRACER_MODULE, ERTS_TRACER_STATE), OTP-29.1.1.

use super::raw::{self, ErtsTracer, TracerNifRef};
use crate::Process;
use crate::code_ix::erts_active_code_ix;
use crate::module::{Module, ModuleInstance};
use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{Atom, Term, TermBuilder, atoms};
use std::ptr::NonNull;

/// `enum ErtsTracerOpt`: the callbacks of a tracer module.
// Port of erts/emulator/beam/erl_trace.c (enum ErtsTracerOpt), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) enum ErtsTracerOpt {
    Default,
    Enabled,
    TSend,
    TReceive,
    TCall,
    TSchedProc,
    TSchedPort,
    TGc,
    TProcs,
    TPorts,
    ESend,
    EReceive,
    ECall,
    ESchedProc,
    ESchedPort,
    EGc,
    EProcs,
    EPorts,
}

const NIF_TRACER_TYPES: usize = 18;

/// Name and arity of each [`ErtsTracerOpt`] callback, in its order.
// Port of erts/emulator/beam/erl_trace.c (init_tracer_template), OTP-29.1.1.
const TRACER_TEMPLATE: [(&str, u32); NIF_TRACER_TYPES] = [
    ("trace", 5),
    ("enabled", 3),
    ("trace_send", 5),
    ("trace_receive", 5),
    ("trace_call", 5),
    ("trace_running_procs", 5),
    ("trace_running_ports", 5),
    ("trace_garbage_collection", 5),
    ("trace_procs", 5),
    ("trace_ports", 5),
    ("enabled_send", 3),
    ("enabled_receive", 3),
    ("enabled_call", 3),
    ("enabled_running_procs", 3),
    ("enabled_running_ports", 3),
    ("enabled_garbage_collection", 3),
    ("enabled_procs", 3),
    ("enabled_ports", 3),
];

/// The callbacks of a tracer module, indexed by [`ErtsTracerOpt`].
pub(super) type TracerFuncs = [Option<arinsal_nif::NifFn>; NIF_TRACER_TYPES];

/// `ERTS_TRACER_MODULE` of a tracer that is not nil.
// Port of erts/emulator/beam/erl_ptab.h (ERTS_TRACER_MODULE), OTP-29.1.1.
#[inline]
pub(crate) fn tracer_module(tracer: Term) -> Term {
    Cons::try_from(tracer).map_or(Term::atom(atoms::ERL_TRACER), |cell| cell.head())
}

/// `ERTS_TRACER_STATE` of a tracer that is not nil.
// Port of erts/emulator/beam/erl_ptab.h (ERTS_TRACER_STATE), OTP-29.1.1.
#[inline]
pub(crate) fn tracer_state(tracer: Term) -> Term {
    Cons::try_from(tracer).map_or(tracer, |cell| cell.tail())
}

/// `erts_get_tracer_pid`: the pid an `erl_tracer` tracer sends to.
// Port of erts/emulator/beam/erl_trace.c (erts_get_tracer_pid), OTP-29.1.1. A list
// `[erl_tracer | Pid]` is never stored: `erts_tracer_update` keeps the pid itself.
pub(crate) fn tracer_pid(tracer: Term) -> Option<crate::Pid> {
    crate::Pid::from_term(tracer)
}

// Port of erts/emulator/beam/erl_trace.c (init_tracer_nif), OTP-29.1.1.
pub(crate) fn init_tracer_nif() {
    raw::init_tracer_mtx();
    erts_tracer_nif_clear();
}

/// Resolve the callbacks of the library loaded into `module`'s current instance and keep them in
/// `tracer_hash`; `None` without `trace/5` and `enabled/3`.
// Port of erts/emulator/beam/erl_trace.c (load_tracer_nif), OTP-29.1.1.
#[cold]
fn load_tracer_nif(module: Atom) -> Option<()> {
    let nif_mod = crate::module::erts_get_module(&module, erts_active_code_ix())
        .and_then(Module::curr)
        .and_then(ModuleInstance::nif)?;
    let mut tracers: TracerFuncs = [None; NIF_TRACER_TYPES];
    // `erts_nif_get_funcs`.
    for (name, arity, fptr, _) in nif_mod.functions() {
        if let Some(opt) = TRACER_TEMPLATE
            .iter()
            .position(|&(wanted, wanted_arity)| name == wanted && arity == wanted_arity)
        {
            tracers[opt] = Some(fptr);
        }
    }
    tracers[ErtsTracerOpt::Default as usize]?;
    tracers[ErtsTracerOpt::Enabled as usize]?;
    raw::tracer_hash_put(module, nif_mod, &tracers);
    Some(())
}

/// The callbacks of `tracer`'s module, loading them on the first use.
// Port of erts/emulator/beam/erl_trace.c (lookup_tracer_nif), OTP-29.1.1.
#[inline]
pub(crate) fn lookup_tracer_nif(tracer: Term) -> Option<TracerNifRef> {
    if tracer == Term::NIL {
        return None;
    }
    let module = tracer_module(tracer).as_atom()?;
    raw::tracer_hash_get(module).or_else(|| {
        load_tracer_nif(module)?;
        raw::tracer_hash_get(module)
    })
}

/// Forget every resolved tracer module: at `init_tracer_nif`, on a code index commit and a
/// NIF unload.
// Port of erts/emulator/beam/erl_trace.c (erts_tracer_nif_clear), OTP-29.1.1.
pub(crate) fn erts_tracer_nif_clear() {
    raw::tracer_hash_clear();
}

/// Convert an Erlang tracer term: `pid() | port() | {Prefix, pid() | port()} |
/// {Prefix, Module, State} | {Module, State}` (the last without a prefix). `None` is
/// `THE_NON_VALUE`.
// Port of erts/emulator/beam/erl_trace.c (erts_term_to_tracer), OTP-29.1.1.
pub(crate) fn erts_term_to_tracer(prefix: Option<Atom>, mut t: Term) -> Option<ErtsTracer> {
    let mut hp = [0_u64; 2];
    let tracer = if t.is_pid() || t == Term::NIL {
        t
    } else {
        let mut module = Term::atom(atoms::ERL_TRACER);
        let mut state = None;
        if let Ok(tp) = Tuple::try_from(t) {
            let element = |i| tp.get(i).unwrap_or(Term::NIL);
            match prefix.map(Term::atom) {
                Some(prefix) if tp.arity() == 2 && element(0) == prefix => t = element(1),
                Some(prefix) if tp.arity() == 3 && element(0) == prefix && element(1).is_atom() => {
                    module = element(1);
                    state = Some(element(2));
                }
                None if tp.arity() == 2 && element(0).is_atom() => {
                    module = element(0);
                    state = Some(element(1));
                }
                _ => {}
            }
        }
        let state = state.or_else(|| (t.is_pid() || t.is_port()).then_some(t))?;
        arinsal_term::raw::Uninit::from(&mut hp[..]).cons_at(module, state)
    };
    let tracer = ErtsTracer::new(tracer);
    lookup_tracer_nif(tracer.word())?;
    Some(tracer)
}

/// `erts_tracer_to_term`: `false`, the state of an `erl_tracer` tracer, or `{Module, State}`
/// with the state copied to `heap`.
// Port of erts/emulator/beam/erl_trace.c (erts_tracer_to_term), OTP-29.1.1.
pub(crate) fn erts_tracer_to_term(heap: &mut dyn arinsal_term::HeapAlloc, tracer: Term) -> Term {
    if tracer == Term::NIL {
        return Term::atom(atoms::FALSE);
    }
    let module = tracer_module(tracer);
    let state = arinsal_term::copy_term(tracer_state(tracer), heap);
    if module == Term::atom(atoms::ERL_TRACER) {
        return state;
    }
    TermBuilder::new(heap).tuple2(module, state)
}

/// Report an event to `tracer`: the module's `topt` callback, else its `trace/5`.
/// `tracee` is the traced process, `None` when it is a port or `c_p` itself.
// Port of erts/emulator/beam/erl_trace.c (send_to_tracer_nif_raw), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The arguments of send_to_tracer_nif_raw.
pub(crate) fn send_to_tracer_nif_raw(
    c_p: Option<NonNull<Process>>,
    tracee: Option<&Process>,
    tracer: Term,
    tracee_flags: u64,
    t_p_id: Term,
    tnif: Option<TracerNifRef>,
    topt: ErtsTracerOpt,
    tag: Term,
    msg: Term,
    extra: Option<Term>,
    pam_result: Term,
) {
    let Some(tnif) = tnif.or_else(|| lookup_tracer_nif(tracer)) else {
        return;
    };
    let topt = if tnif.tracers[topt as usize].is_some() {
        topt
    } else {
        ErtsTracerOpt::Default
    } as usize;
    let fun = tnif.tracers[topt].expect("a loaded tracer module has trace/5");
    let scheduler_id = (tracee_flags & super::SCHEDULER_ID != 0).then(|| {
        Term::small(crate::erts_get_scheduler_id() as i64).expect("scheduler ID is small")
    });
    let timestamp = if tracee_flags & super::TIMESTAMP != 0 {
        Some(Term::atom(
            if crate::erl_trace::ERTS_CPU_TIMESTAMP.load(std::sync::atomic::Ordering::Relaxed) {
                atoms::CPU_TIMESTAMP
            } else {
                atoms::TIMESTAMP
            },
        ))
    } else if tracee_flags & super::STRICT_MONOTONIC_TIMESTAMP != 0 {
        Some(Term::atom(atoms::STRICT_MONOTONIC))
    } else if tracee_flags & super::MONOTONIC_TIMESTAMP != 0 {
        Some(Term::atom(atoms::MONOTONIC))
    } else {
        None
    };
    let tracee = tracee
        .map(std::ptr::from_ref)
        .or_else(|| c_p.map(|c_p| c_p.as_ptr().cast_const()));
    raw::with_tracer_options(
        extra,
        (pam_result != Term::atom(atoms::TRUE)).then_some(pam_result),
        scheduler_id,
        timestamp,
        |options| {
            let mut argv = [tag, tracer_state(tracer), t_p_id, msg, options];
            crate::natives::erl_nif::erts_nif_call_function(
                c_p,
                tracee,
                &tnif.nif_mod,
                (fun, TRACER_TEMPLATE[topt].1),
                &mut argv,
            );
        },
    );
}

/// Ask `tracer` whether it wants the event `tag` of `t_p_id`: the module's `topt` callback,
/// else its `enabled/3`. For `trace_status` the answer is `trace` unless it is `remove`.
// Port of erts/emulator/beam/erl_trace.c (call_enabled_tracer), OTP-29.1.1.
pub(crate) fn call_enabled_tracer(
    tracer: Term,
    tnif_ret: Option<&mut Option<TracerNifRef>>,
    topt: ErtsTracerOpt,
    tag: Term,
    t_p_id: Term,
) -> Term {
    let trace_status = tag == Term::atom(atoms::TRACE_STATUS);
    let Some(tnif) = lookup_tracer_nif(tracer) else {
        return Term::atom(if trace_status {
            atoms::REMOVE
        } else {
            atoms::DISCARD
        });
    };
    let topt = if tnif.tracers[topt as usize].is_some() {
        topt
    } else {
        ErtsTracerOpt::Enabled
    } as usize;
    let fun = tnif.tracers[topt].expect("a loaded tracer module has enabled/3");
    // `erts_call_trace` asks a meta tracer with TRACE_FUN_T_CALL, so a module's `trace_call/5`
    // is called with the three arguments of an enabled check: erts leaves the last two of its
    // five undefined, here they are `[]`.
    let arity = TRACER_TEMPLATE[topt].1;
    let mut argv = [tag, tracer_state(tracer), t_p_id, Term::NIL, Term::NIL];
    let ret = crate::natives::erl_nif::erts_nif_call_function(
        None,
        None,
        &tnif.nif_mod,
        (fun, arity),
        &mut argv[..arity as usize],
    );
    if let Some(tnif_ret) = tnif_ret {
        *tnif_ret = Some(tnif);
    }
    if trace_status && ret != Term::atom(atoms::REMOVE) {
        return Term::atom(atoms::TRACE);
    }
    ret
}

/// Whether the tracer is still there for `t_p_id`.
// Port of erts/emulator/beam/erl_trace.c (erts_is_tracer_enabled), OTP-29.1.1.
pub(crate) fn erts_is_tracer_enabled(tracer: Term, t_p_id: Term) -> bool {
    if lookup_tracer_nif(tracer).is_none() {
        return false;
    }
    let result = call_enabled_tracer(
        tracer,
        None,
        ErtsTracerOpt::Enabled,
        Term::atom(atoms::TRACE_STATUS),
        t_p_id,
    );
    result == Term::atom(atoms::DISCARD) || result == Term::atom(atoms::TRACE)
}

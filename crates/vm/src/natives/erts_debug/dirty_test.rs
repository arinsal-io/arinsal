//! `erts_debug:dirty/3`, `dirty_cpu/2` and `dirty_io/2`: test BIFs that run on a normal, a dirty
//! CPU or a dirty I/O scheduler and reschedule between them.
//!
//! Port of erts/emulator/beam/beam_debug.c (erts_debug_dirty_3, erts_debug_dirty_cpu_2,
//! erts_debug_dirty_io_2, dirty_test, dirty_send_message, ms_wait), OTP-29.1.1.

use super::arg_name;
use crate::Process;
use crate::{Pid, SchedulerType};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, ProcessHeapHandle, Term, TermBuilder, atoms, copy_term};
use std::time::{Duration, Instant};

fn scheduler_type_atom(kind: SchedulerType) -> Term {
    Term::atom(match kind {
        SchedulerType::Normal => arinsal_term::atoms::NORMAL,
        SchedulerType::DirtyCpu => arinsal_term::atoms::DIRTY_CPU,
        SchedulerType::DirtyIo => arinsal_term::atoms::DIRTY_IO,
    })
}

/// Port of erts/emulator/beam/beam_debug.c:1474 (ms_wait), OTP-29.1.1.
fn ms_wait(milliseconds: i64, busy: bool) {
    let deadline = Instant::now() + Duration::from_millis(milliseconds.max(0) as u64);
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if busy {
            std::thread::yield_now();
        } else {
            std::thread::sleep(deadline - now);
        }
    }
}

/// What `dirty_test` needs from the real process; on a dirty scheduler it runs as a
/// dirty job, like erts runs it on a shadow process.
struct DirtyTestEnv {
    pid: Pid,
    /// `real_c_p`: the process `ERTS_PROC_IS_EXITING` reads; the shadow's `next` on a dirty
    /// scheduler, `c_p` itself on a normal one.
    real_c_p: *const Process,
}

impl DirtyTestEnv {
    /// `ERTS_PROC_IS_EXITING(real_c_p)`.
    // Port of erts/emulator/beam/beam_debug.c:1404 (dirty_test, `real_c_p`), OTP-29.1.1.
    fn real_proc_is_exiting(&self) -> bool {
        crate::raw::dirty_shadow::process_is_exiting(self.real_c_p)
    }
}

/// Port of erts/emulator/beam/beam_debug.c:1431 (dirty_send_message), OTP-29.1.1.
fn dirty_send_message(c_p: &Process, env: &DirtyTestEnv, to: Term, tag: Term) {
    use crate::erl_process::{ERTS_P2P_FLG_INC_REFC, ProcPtr, erts_pid2proc_opt};
    debug_assert!(tag.is_immed());
    let c_p_locks = if std::ptr::eq(env.real_c_p, c_p) {
        crate::ERTS_PROC_LOCK_MAIN
    } else {
        0
    };
    let Some(to) = Pid::from_term(to) else {
        return;
    };
    let real_c_p = ProcPtr::from_ptr(env.real_c_p.cast_mut());
    let Some(rp) = erts_pid2proc_opt(real_c_p, c_p_locks, to, 0, ERTS_P2P_FLG_INC_REFC) else {
        return;
    };
    // `erts_proc_dec_refc(rp)` when the reference drops.
    let rp = rp.adopt_pid2proc_refc();
    let me = env.pid.into();
    // `rp_locks = 0`: `erts_alloc_message_heap` trylocks MAIN, which `on_heap` releases
    // after the queue (`erts_proc_unlock(rp, rp_locks)`).
    let mut rp_locks = 0;
    let (mut mp, mut hp) = crate::erts_alloc_message_heap(&rp, &mut rp_locks, 3);
    let msg = hp.build(&mut mp, 3, |hp| TermBuilder::new(hp).tuple2(tag, me));
    mp.message_words_mut()
        .set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
    crate::erts_queue_proc_message(c_p, &rp, rp_locks, mp, msg, None);
    drop(hp);
}

/// Port of erts/emulator/beam/beam_debug.c:1230-1427 (dirty_test), OTP-29.1.1.
fn dirty_test_body(
    env: &DirtyTestEnv,
    p: &mut crate::CP<'_>,
    busy: bool,
    operation: Term,
    value: Term,
) -> Result<Term, &'static str> {
    match arg_name(operation) {
        Some("scheduler") if value == Term::atom(atoms::TYPE) => {
            Ok(scheduler_type_atom(crate::current_scheduler_type()))
        }
        Some("error") => match arg_name(value) {
            Some("notsup") => Err("notsup"),
            Some("undef") => Err("undef"),
            Some("badarith") => Err("badarith"),
            Some("noproc") => Err("noproc"),
            Some("system_limit") => Err("system_limit"),
            _ => Err("badarg"),
        },
        // Port of erts/emulator/beam/beam_debug.c:1277-1294 (dirty_test, copy), OTP-29.1.1:
        // copy `value` 1000 times, allocating each copy and cons cell directly via HAlloc.
        Some("copy") => {
            let mut res = Term::NIL;
            let mut alloc = ProcessHeapHandle(p.heap_mut());
            for _ in 0..1000 {
                let cpy = copy_term(value, &mut alloc);
                res = TermBuilder::new(&mut alloc).cons(cpy, res);
            }
            Ok(res)
        }
        Some("send") => {
            dirty_send_message(p.process(), env, value, Term::atom(atoms::OK));
            Ok(Term::atom(atoms::OK))
        }
        Some("wait") => {
            let milliseconds = arinsal_arith::big::to_i64(value).ok_or("badarg")?;
            ms_wait(milliseconds, busy);
            Ok(Term::atom(atoms::OK))
        }
        Some("ready_wait6_done") => {
            dirty_send_message(p.process(), env, value, crate::atom_cache::put("ready"));
            ms_wait(6_000, false);
            dirty_send_message(p.process(), env, value, crate::atom_cache::put("done"));
            Ok(Term::atom(atoms::OK))
        }
        Some(op @ ("alive_waitexiting" | "alive_waitexitingonly")) => {
            let dirty_io = crate::current_scheduler_type() == SchedulerType::DirtyIo;
            if env.real_proc_is_exiting() {
                return Err("badarg");
            }
            dirty_send_message(p.process(), env, value, Term::atom(atoms::ALIVE));
            // Wait until dead.
            while !env.real_proc_is_exiting() {
                if dirty_io {
                    ms_wait(100, false);
                } else {
                    std::thread::yield_now();
                }
            }
            if op == "alive_waitexitingonly" {
                return Ok(Term::atom(atoms::OK));
            }
            ms_wait(1000, false);
            // Port of erts/emulator/beam/beam_debug.c:1412-1420 (dirty_test, alive_waitexiting),
            // OTP-29.1.1: HAlloc a 10_000-word bignum (1 header + 9_999 digits of 4711) and a
            // 3-word {ok, Big} tuple directly on the process heap/fragment.
            let mut alloc = ProcessHeapHandle(p.heap_mut());
            let mut builder = TermBuilder::new(&mut alloc);
            let big = builder.pos_bignum_fill(9_999, |_| 4711);
            Ok(builder.tuple2(Term::atom(atoms::OK), big))
        }
        _ => Err("badarg"),
    }
}

/// `BIF_ERROR(c_p, freason)` for the reason a `dirty_test` body failed with.
fn dirty_test_error(c_p: *mut ProcessHeader, reason: &'static str) -> Term {
    use arinsal_term::exc;
    let freason = match reason {
        "notsup" => exc::EXC_NOTSUP,
        "undef" => exc::EXC_UNDEF,
        "badarith" => exc::EXC_BADARITH,
        "noproc" => exc::EXC_NOPROC,
        "system_limit" => exc::EXC_SYSTEM_LIMIT,
        _ => exc::EXC_BADARG,
    };
    crate::natives::bif::bif_error(c_p, freason)
}

/// erts_debug:dirty/3 executes on a normal scheduler.
// Port of erts/emulator/beam/beam_debug.c:1190 (erts_debug_dirty_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_dirty_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [kind, arg1, arg2] = crate::bif_table::bif_args::<3>(reg);
    let mfa = crate::bif_table::trap_export(crate::bif_table::BIF_ERTS_DEBUG_DIRTY_3).mfa();
    let (sched_type, bif, function): (_, crate::bif_table::Bif, _) = match arg_name(kind) {
        Some("normal") => {
            return dirty_test(c_p, "normal", arg1, arg2, i);
        }
        Some("dirty_cpu") => (SchedulerType::DirtyCpu, erts_debug_dirty_cpu_2, "dirty_cpu"),
        Some("dirty_io") => (SchedulerType::DirtyIo, erts_debug_dirty_io_2, "dirty_io"),
        _ => return crate::natives::bif::bif_badarg(c_p),
    };
    let argv = [arg1, arg2];
    crate::natives::bif::erts_schedule_bif(
        c_p,
        argv.as_ptr(),
        i,
        mfa,
        bif,
        sched_type,
        crate::atom_cache::put("erts_debug"),
        crate::atom_cache::put(function),
        2,
    )
}

/// `erts_debug:dirty_cpu/2`.
// Port of erts/emulator/beam/beam_debug.c:1371 (erts_debug_dirty_cpu_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_dirty_cpu_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [arg1, arg2] = crate::bif_table::bif_args::<2>(reg);
    dirty_test(c_p, "dirty_cpu", arg1, arg2, i)
}

/// `erts_debug:dirty_io/2`.
// Port of erts/emulator/beam/beam_debug.c:1377 (erts_debug_dirty_io_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_dirty_io_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [arg1, arg2] = crate::bif_table::bif_args::<2>(reg);
    dirty_test(c_p, "dirty_io", arg1, arg2, i)
}

/// Port of erts/emulator/beam/beam_debug.c:1230 (dirty_test), OTP-29.1.1. `c_p` is the process
/// on a normal scheduler, the dirty shadow process on a dirty one.
fn dirty_test(
    c_p: *mut ProcessHeader,
    kind: &'static str,
    arg1: Term,
    arg2: Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    if arg_name(arg1) == Some("reschedule") {
        // Reschedule operation after decrement of two until we reach zero. Switch between
        // dirty scheduler types when 'n' is evenly divided by 4. If the initial value wasn't
        // evenly dividable by 2, throw badarg exception.
        let Some(n) = arinsal_arith::big::to_i64(arg2).filter(|n| *n >= 0) else {
            return crate::natives::bif::bif_badarg(c_p);
        };
        if n == 0 {
            return Term::atom(atoms::OK);
        }
        let eint = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_i64(n - 2);
        let next_type = if n % 4 != 0 {
            kind
        } else {
            match kind {
                "dirty_cpu" => "dirty_io",
                "dirty_io" => "normal",
                _ => "dirty_cpu",
            }
        };
        use crate::bif_table::{
            BIF_ERTS_DEBUG_DIRTY_3, BIF_ERTS_DEBUG_DIRTY_CPU_2, BIF_ERTS_DEBUG_DIRTY_IO_2,
            BIF_TABLE, trap_export,
        };
        let mut argv = [Term::NIL; 3];
        let (argc, bif_number, sched_type) = match next_type {
            "dirty_io" => {
                argv[0] = arg1;
                argv[1] = eint;
                (2, BIF_ERTS_DEBUG_DIRTY_IO_2, SchedulerType::DirtyIo)
            }
            "dirty_cpu" => {
                argv[0] = arg1;
                argv[1] = eint;
                (2, BIF_ERTS_DEBUG_DIRTY_CPU_2, SchedulerType::DirtyCpu)
            }
            _ => {
                argv[0] = Term::atom(atoms::NORMAL);
                argv[1] = arg1;
                argv[2] = eint;
                (3, BIF_ERTS_DEBUG_DIRTY_3, SchedulerType::Normal)
            }
        };
        let bif = &BIF_TABLE[bif_number];
        return crate::natives::bif::erts_schedule_bif(
            c_p,
            argv.as_ptr(),
            i,
            trap_export(bif_number).mfa(),
            bif.implementation,
            sched_type,
            bif.module,
            bif.name,
            argc,
        );
    }
    // `sproc->next` is the real process (`erts_debug_dirty` calls execution_state).
    let real = crate::erl_nfunc_sched::shadow_next(p.process());
    let pid = real
        .and_then(crate::raw::dirty_shadow::ProcessLink::pid)
        .or_else(|| p.process().self_pid());
    let Some(pid) = pid else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    let real_c_p = real.map_or(std::ptr::from_ref(p.process()), |link| link.as_ptr());
    let env = DirtyTestEnv { pid, real_c_p };
    match dirty_test_body(&env, p, kind == "dirty_cpu", arg1, arg2) {
        Ok(value) => value,
        Err(reason) => dirty_test_error(c_p, reason),
    }
}

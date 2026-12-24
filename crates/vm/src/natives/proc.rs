//! Process configuration and introspection BIFs.
//! Port of erts/emulator/beam/erl_bif_info.c and erl_process.c, OTP-29.1.1.

use crate::natives::bif::erts_bif_prep_error;
use crate::{Pid, Process};
use arinsal_term::{Term, TermBuilder};

mod gc_info;
mod info;
mod info_args;
mod info_items;
mod info_request;
mod process_flag;
mod processes_next;
mod raw;
mod stack_dump;
pub(crate) use gc_info::{
    build_process_gc_info, monitor_heap_sizes, process_gc_info, process_gc_info_words,
};
pub(crate) use info_args::ERTS_PI_FLAG_NEED_MSGQ;
pub(crate) use info_request::{handle_process_info, process_info_call};
pub(in crate::natives) use process_flag::process_flag_aux;
pub(crate) use process_flag::{
    ProcessFlag3Args, max_heap_flag, parse_max_heap_from, priority_term, process_flag_3,
};
pub(crate) use processes_next::processes_next_1;
pub(crate) use stack_dump::{
    erts_program_counter_info, erts_stack_dump, print_function_from_pc, process_display_call,
};

/// The BIF body returns `THE_NON_VALUE` with `freason = BADARG`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
fn badarg(p: &mut crate::CP<'_>) -> Term {
    erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG)
}

/// `term2list_dsprintf`: the term printed with `%T` into a list of bytes.
// Port of erts/emulator/beam/bif.c (term2list_dsprintf), OTP-29.1.1.
pub(crate) fn term2list_dsprintf(p: &mut crate::CP<'_>, term: Term) -> Term {
    let bytes = crate::erl_printf::printf_t(term, -1)
        .into_iter()
        .map(|byte| Term::small(i64::from(byte)).unwrap());
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut())).list_from_iter(bytes)
}

/// Whether `c_p` is exiting (`ERTS_PROC_IS_EXITING`).
fn proc_is_exiting(c_p: *mut Process) -> bool {
    crate::CP::bif_p(c_p.cast())
        .state()
        .read_acqb()
        .intersects(crate::psflg::EXITING)
}

// Port of erts/emulator/beam/erl_process.c:9013
// (`erts_internal_suspend_process_2`), OTP-29.1.1.
pub(crate) fn suspend_process(p: &mut crate::CP<'_>, target: Term, options: Term) -> Term {
    let caller = p.process().self_pid().expect("suspend_process has a pid");
    suspend_core(p, caller, target, options)
}

// Port of erts/emulator/beam/erl_process.c (erts_internal_suspend_process_2), OTP-29.1.1.
fn suspend_core(p: &mut crate::CP<'_>, me: Pid, target: Term, options: Term) -> Term {
    use arinsal_term::atoms;
    if Pid::from_term(target) == Some(me) {
        return Term::atom(atoms::BADARG);
    }
    let Some(target_pid) = Pid::from_term(target) else {
        return Term::atom(atoms::BADARG);
    };
    let parsed = match parse_suspend_options(options) {
        None => return Term::atom(atoms::BADOPT),
        Some(parsed) => parsed,
    };
    let outcome = match crate::suspend::suspend_remote(
        p,
        me,
        target_pid,
        parsed.unless_suspending,
        parsed.asynchronous,
    ) {
        Err(()) => return Term::atom(atoms::SYSTEM_LIMIT),
        Ok(outcome) => outcome,
    };
    // Port of erts/emulator/beam/erl_process.c:9061-9163, OTP-29.1.1: a synchronous suspend on a
    // monitor that is not active yet, and every tagged asynchronous suspend, is answered by a
    // reply message once the target handled the request queued behind the suspend.
    let result = Term::atom(if outcome.changed {
        atoms::TRUE
    } else {
        atoms::FALSE
    });
    let reference = if outcome.sync {
        let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
        crate::proc_create::raw::fetch_signals(p);
        p.msgq_set_save_end();
        Some(reference)
    } else {
        None
    };
    if let Some(tag) = reference.or(parsed.tag) {
        let reply = if reference.is_some() {
            result
        } else {
            Term::NON_VALUE
        };
        crate::suspend::erts_proc_sig_send_sync_suspend(p, target_pid, tag, reply);
    }
    if outcome.noproc && !parsed.asynchronous {
        return Term::atom(atoms::BADARG);
    }
    reference.unwrap_or(result)
}

struct SuspendOptions {
    unless_suspending: bool,
    asynchronous: bool,
    tag: Option<Term>,
}

// Port of erts/emulator/beam/erl_process.c (erts_internal_suspend_process_2), OTP-29.1.1.
fn parse_suspend_options(options: Term) -> Option<SuspendOptions> {
    let mut unless_suspending = false;
    let mut asynchronous = false;
    let mut tag = None;
    let mut current = options;
    while let Some((head, tail)) = crate::lists::split(current) {
        current = tail;
        if head == Term::atom(arinsal_term::atoms::UNLESS_SUSPENDING) {
            unless_suspending = true;
        } else if head == Term::atom(arinsal_term::atoms::ASYNCHRONOUS) {
            asynchronous = true;
        } else if let Some((key, value)) = tuple2(head)
            && key == Term::atom(arinsal_term::atoms::ASYNCHRONOUS)
        {
            asynchronous = true;
            tag = Some(value);
        } else {
            return None;
        }
    }
    if current != Term::NIL {
        return None;
    }
    Some(SuspendOptions {
        unless_suspending,
        asynchronous,
        tag,
    })
}

pub(crate) fn tuple2(term: Term) -> Option<(Term, Term)> {
    arinsal_term::raw::Tuple2::try_from(term)
        .ok()
        .map(|view| view.pair())
}

/// The text `print_process_info` writes for the running process, which the
/// `{process_dump}` match-spec action returns as a binary.
// Port of erts/emulator/beam/erl_db_util.c:2756-2765 (db_prog_match: matchProcessDump),
// OTP-29.1.1.
pub(crate) fn process_dump(p: &mut crate::CP<'_>) -> Vec<u8> {
    let mut dsbuf = Vec::new();
    crate::r#break::print_process_info(
        &mut dsbuf,
        p.proc_ptr(),
        crate::process_lock::ERTS_PROC_LOCK_MAIN,
    );
    dsbuf
}

#[cfg(test)]
mod tests {
    use arinsal_difftest::{CallResult, RefErl};

    #[test]
    fn process_info_other_reports_the_waiting_bif_location_like_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping process_info current_location differential test");
            return;
        };
        let source = r#"
-module(process_info_location_diff).
-export([run/0]).

run() ->
    Parent = self(),
    Pid = spawn(fun() -> Parent ! child_ready, process_info_looper(Parent) end),
    receive child_ready -> ok end,
    Result = pio_current_location(Pid, 10000),
    exit(Pid, kill),
    Result.

pio_current_location(_, 0) -> true;
pio_current_location(Pid, N) ->
    erlang:yield(),
    {current_location, Where} = process_info(Pid, current_location),
    case Where of
        {erlang, process_info, 2, []} -> pio_current_location(Pid, N - 1);
        {erts_internal, await_result, 1, Loc} when is_list(Loc) ->
            pio_current_location(Pid, N - 1);
        {process_info_location_diff, process_info_looper, 1, Loc} when is_list(Loc) ->
            pio_current_location(Pid, N - 1);
        {process_info_location_diff, '-run/0-fun-0-', 1, Loc} when is_list(Loc) ->
            pio_current_location(Pid, N - 1);
        _ -> false
    end.

process_info_looper(Parent) ->
    process_info(Parent, current_location),
    process_info_looper(Parent).
"#;
        let beam = reference
            .compile_named("process_info_location_diff", source, &[])
            .unwrap();
        reference.load("process_info_location_diff", &beam).unwrap();
        let expected = reference.call("process_info_location_diff", "run", &[]);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("process_info_location_diff", "run", &[], 4)
            .unwrap();
        assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn suspend_process_self_and_non_pid_return_badarg_atom() {
        let mut process = crate::boot::test_empty_process();
        let me = crate::Pid::new(1, 0);
        let self_pid = me.to_term().expect("self pid");
        let self_bad =
            super::suspend_core(&mut process.c_p(), me, self_pid, arinsal_term::Term::NIL);
        similar_asserts::assert_eq!(
            self_bad,
            arinsal_term::Term::atom(arinsal_term::atoms::BADARG)
        );
        let not_pid = super::suspend_core(
            &mut process.c_p(),
            me,
            arinsal_term::Term::atom(arinsal_term::atoms::TRUE),
            arinsal_term::Term::NIL,
        );
        similar_asserts::assert_eq!(
            not_pid,
            arinsal_term::Term::atom(arinsal_term::atoms::BADARG)
        );
    }
}

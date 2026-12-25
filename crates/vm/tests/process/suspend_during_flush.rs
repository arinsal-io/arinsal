//! A process that is suspended by one of the signals it flushes in a BIF. The signal that
//! resumes it comes after the flush signal. `erl` 29.1.1 leaves it in the outer queue as long
//! as the BIF has not run again (erl_proc_sig_queue.c, `FS_FLUSHING_SIGS`): the process never
//! goes on, cannot be killed and keeps a scheduler busy, so there is no reference to compare
//! with.

const MODULE: &str = "suspend_during_flush";

const SOURCE: &str = r#"-module(suspend_during_flush).
-export([run/0]).

%% The cases that did not end as they should.
run() ->
    [{N, End, R} || N <- [1000, 8000, 32000], End <- [resume, collect, kill],
                    R <- [suspended(N, End)], R =/= done, {End, R} =/= {kill, killed}].

%% The suspension is behind N signals and in front of the flush, so that the flush takes more
%% than one time slice.
suspended(N, End) ->
    A = atomics:new(1, []),
    {P, M} = spawn_monitor(fun() ->
        process_flag(trap_exit, true),
        [exit(self(), normal) || _ <- lists:seq(1, N)],
        atomics:put(A, 1, 1),
        reaches(A, 2),
        exit({done, process_info(self(), message_queue_len)})
    end),
    reaches(A, 1),
    true = erlang:suspend_process(P, [asynchronous]),
    atomics:put(A, 1, 2),
    receive after 100 -> ok end,
    case End of
        resume -> resume(P);
        %% The collection waits as well: a flushing process collects nothing.
        collect ->
            async = garbage_collect(P, [{async, collected}]),
            resume(P),
            receive {garbage_collect, collected, _} -> ok end;
        kill -> exit(P, kill)
    end,
    receive
        {'DOWN', M, _, _, {done, {message_queue_len, N}}} -> done;
        {'DOWN', M, _, _, Reason} -> Reason
    after 10000 -> lost
    end.

%% It may have ended before the suspension.
resume(P) -> try erlang:resume_process(P) catch error:badarg -> ok end.

reaches(A, N) -> case atomics:get(A, 1) of N -> ok; _ -> reaches(A, N) end.
"#;

#[test]
fn a_process_suspended_by_a_flushed_signal_goes_on_after_the_resume() {
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("erlc");
    let result = crate::common::arinsal_once(MODULE, &beam, "suspend_during_flush:run()");
    assert_eq!(result, arinsal_etf::OwnedTerm::Nil);
}

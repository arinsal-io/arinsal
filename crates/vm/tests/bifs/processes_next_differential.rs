//! `erts_internal:processes_next/1` over a table with gaps, with batches that end at any slot.
use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "processes_next_differential";
const SOURCE: &str = r#"
-module(processes_next_differential).
-export([run/0]).

%% Every living process is seen once, whatever number of pids a batch may hold.
run() ->
    All = [spawn(fun() -> receive stop -> ok end end) || _ <- lists:seq(1, 700)],
    {Stop, Alive} = lists:partition(fun(Pid) -> erlang:phash2(Pid, 3) =:= 0 end, All),
    [begin Ref = monitor(process, Pid), Pid ! stop, receive {'DOWN', Ref, _, _, _} -> ok end end || Pid <- Stop],
    Result = [begin
                  Seen = walk(0, Left, []),
                  Mine = [Pid || Pid <- Seen, lists:member(Pid, All)],
                  {Left, lists:sort(Mine) =:= lists:sort(Alive), lists:member(self(), Seen),
                   lists:all(fun(Pid) -> lists:member(Pid, Seen) end, processes())}
              end || Left <- [1, 2, 7, 31, 32, 33, 100, 4000]],
    [Pid ! stop || Pid <- Alive],
    Result.

walk(Cursor, Left, Acc) ->
    erlang:yield(),
    erlang:bump_reductions(max(0, 3990 - Left)),
    case erts_internal:processes_next(Cursor) of
        none -> lists:append(Acc);
        {Next, Pids} when Next > Cursor -> walk(Next, Left, [Pids | Acc])
    end.
"#;

#[test]
fn processes_next_sees_every_process_once_for_any_batch() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let expected = reference.call(MODULE, "run", &[]);
    let actual = vm.eval_scheduled(MODULE, "run", &[], 1).unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

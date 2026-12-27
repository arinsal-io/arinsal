//! How long a process that is ready to run waits while the scheduler looks after memory, compared
//! with OTP 29.1.1 (docs/runtime/resident-memory.md).

use crate::common;
use arinsal_difftest::ScratchDir;
use arinsal_etf::OwnedTerm;

const MODULE: &str = "longest_wait";

/// A process keeps two of three binaries of 9 KB, so that a hole lies between any two pairs.
/// Another one gives way all the time and notes the longest time it had to wait: for 2.3 s,
/// since a free block is looked at a second and two seconds after it became free. The time in
/// which the kernel gave the core to other programs does not count: it is what the thread of the
/// scheduler was ready and did not run, from `schedstat`.
const SOURCE: &str = r#"-module(longest_wait).
-export([rounds/1]).

rounds(Binaries) ->
    [_, Middle, _] = lists:sort([round_(Binaries) || _ <- [1, 2, 3]]),
    Middle.

round_(N) ->
    Self = self(),
    Part = binary:copy(<<0>>, 1000),
    {Keeper, M} = spawn_monitor(fun() ->
        Kept = keep([binary:copy(Part, 9) || _ <- lists:seq(1, N)], 0),
        erlang:garbage_collect(),
        Self ! holes,
        receive stop -> length(Kept) end
    end),
    receive holes -> ok end,
    Thread = thread(),
    Wait = wait(Thread, erlang:monotonic_time(microsecond) + 2300000, not_run(Thread), 0),
    Keeper ! stop,
    receive {'DOWN', M, _, _, normal} -> Wait end.

keep([_ | T], 2) -> keep(T, 0);
keep([B | T], I) -> [B | keep(T, I + 1)];
keep([], _) -> [].

thread() ->
    {ok, Tids} = file:list_dir("/proc/self/task"),
    [Dir] = [D || T <- Tids, D <- ["/proc/self/task/" ++ T],
             file:read_file(D ++ "/comm") =:= {ok, <<"erts_sched_1\n">>}],
    Dir ++ "/schedstat".

not_run(Thread) ->
    {ok, Stat} = file:read_file(Thread),
    [_Run, Ready | _] = string:lexemes(Stat, " \n"),
    binary_to_integer(Ready) div 1000.

wait(Thread, End, Before, Max) ->
    T = erlang:monotonic_time(microsecond),
    erlang:yield(),
    case erlang:monotonic_time(microsecond) of
        N when N >= End -> Max;
        N when N - T < 1000 -> wait(Thread, End, Before, max(Max, N - T));
        N ->
            Now = not_run(Thread),
            wait(Thread, End, Now, max(Max, N - T - (Now - Before)))
    end.
"#;

/// 33,000 free blocks that give their pages back do not hold up the other processes of the
/// scheduler. In one go they took it more than 20 ms, in every round; the middle one of three
/// counts. Carriers of 512 KB, because a look takes at most 100 blocks of one.
#[test]
fn many_free_blocks_do_not_hold_up_a_process() {
    let Some(beam) = common::erl_beam(MODULE, SOURCE) else {
        eprintln!("skipped: erlc is not available");
        return;
    };
    let dir = ScratchDir::new("longest-wait");
    std::fs::write(dir.path().join(format!("{MODULE}.beam")), beam).expect("write beam");
    let cli = common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    for program in [std::path::Path::new("erl"), &cli] {
        let wait = common::eval_once(
            program,
            &["+S", "1:1", "+MBlmbcs", "512"],
            dir.path(),
            "longest_wait:rounds(100000)",
        );
        let Some(OwnedTerm::Int(wait)) = wait else {
            panic!("{}: {wait:?}", program.display());
        };
        eprintln!("{}: {wait} us", program.display());
        assert!(wait < 10_000, "{}: waited {wait} us", program.display());
    }
}

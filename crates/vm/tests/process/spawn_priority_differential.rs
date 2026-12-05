use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const MODULE: &str = "spawn_priority_diff";
const SOURCE: &str = r#"
-module(spawn_priority_diff).
-behaviour(gen_server).
-export([run/0, run_queue_pick/0, init/1, handle_call/3, handle_cast/2,
         handle_info/2, terminate/2, code_change/3]).

run() ->
    Parent = self(),
    Spawned = spawn_opt(
        fun() -> receive stop -> Parent ! {spawn_done, self()} end end,
        [{priority, high}]),
    SpawnPriority = process_info(Spawned, priority),
    Spawned ! stop,
    receive {spawn_done, Spawned} -> ok end,
    ProcLib = proc_lib:spawn_opt(
        fun() -> receive stop -> Parent ! {proclib_done, self()} end end,
        [{priority, high}]),
    ProcLibPriority = process_info(ProcLib, priority),
    ProcLib ! stop,
    receive {proclib_done, ProcLib} -> ok end,
    {ok, Server} = gen_server:start_link(
        spawn_priority_diff, [], [{spawn_opt, [{priority, high}]}]),
    ServerPriority = process_info(Server, priority),
    ok = gen_server:stop(Server),
    {SpawnPriority, ProcLibPriority, ServerPriority}.

run_queue_pick() ->
    process_flag(scheduler, 1),
    process_flag(priority, max),
    Parent = self(),
    [spawn_opt(fun() -> Parent ! {ran, Name} end,
               [{priority, Priority}, {scheduler, 1}])
     || {Name, Priority} <- [{low_first, low}, {normal_first, normal},
                             {low_second, low}, {normal_second, normal},
                             {high, high}, {max, max}]],
    [receive {ran, Name} -> Name end || _ <- lists:seq(1, 6)].

init(State) -> {ok, State}.
handle_call(_Request, _From, State) -> {reply, ok, State}.
handle_cast(_Request, State) -> {noreply, State}.
handle_info(_Info, State) -> {noreply, State}.
terminate(_Reason, _State) -> ok.
code_change(_Old, State, _Extra) -> {ok, State}.
"#;

#[test]
fn spawn_opt_priority_is_visible_through_spawn_proc_lib_and_gen_server() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, "run", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(MODULE, "run", &[], 1).unwrap();

    let high = OwnedTerm::Tuple(vec![OwnedTerm::atom("priority"), OwnedTerm::atom("high")]);
    similar_asserts::assert_eq!(
        expected,
        CallResult::Ok(OwnedTerm::Tuple(vec![high.clone(), high.clone(), high,]))
    );
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn run_queue_pick_matches_erts_for_max_high_normal_and_low() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, "run_queue_pick", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(MODULE, "run_queue_pick", &[], 1).unwrap();

    similar_asserts::assert_eq!(
        expected,
        CallResult::Ok(OwnedTerm::List {
            elems: [
                "max",
                "high",
                "normal_first",
                "normal_second",
                "low_first",
                "low_second"
            ]
            .into_iter()
            .map(OwnedTerm::atom)
            .collect(),
            tail: Box::new(OwnedTerm::Nil),
        })
    );
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

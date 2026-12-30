//! `binary_to_term/1,2` of external.c on big inputs: results, reductions and schedule-ins of
//! the call against the real `erl` (`+S 1` scheduler of `RefErl` and of `eval_scheduled`).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;
use similar_asserts::assert_eq;

const MODULE: &str = "external_decode_trap_test";

const SOURCE: &str = r##"-module(external_decode_trap_test).
-export([cases/1, run/2]).
term(list) -> lists:seq(1, 1000000);
term(floats) -> [float(N) || N <- lists:seq(1, 200000)];
term(tuple) -> deep(100000, a);
term(binary) -> binary:copy(<<1, 2, 3>>, 500000);
term(small) -> {a, [1, 2, 3], <<"x">>};
term(mixed) -> [{N, <<N:32>>, #{N => N}} || N <- lists:seq(1, 20000)];
term(hamt) -> maps:from_list([{N, [N]} || N <- lists:seq(1, 100000)]);
term(flat) -> [#{a => N, b => [N], N => x} || N <- lists:seq(1, 30000)];
term(string) -> [lists:duplicate(60000, $a) | lists:duplicate(2000, "abc")];
term(nested) -> [[N, [N, {N, [], {}}], #{}] || N <- lists:seq(1, 100000)];
term(bigbin) -> {binary:copy(<<5>>, 3000000), << <<1:7>> || _ <- lists:seq(1, 100000) >>};
term({kinds, Size}) ->
    Ext = binary_to_term(<<131, 88, 119, 4, "a@hh", 1:32, 2:32, 3:32>>),
    ExtPort = binary_to_term(<<131, 120, 119, 4, "a@hh", 7:64, 3:32>>),
    ExtRef = binary_to_term(<<131, 90, 0, 3, 119, 4, "a@hh", 3:32, 1:32, 2:32, 3:32>>),
    [{fun lists:seq/2, fun deep/2, [fun lists:seq/2], Ext, ExtPort, ExtRef} | term({lkinds, Size})];
%% Under LOCAL_EXT only local identities and no funs: erts 29.1.1 overflows its decode heap on
%% funs there (external.c:2309). Each copy holds a map of `Size` keys.
term({lkinds, Size}) ->
    Map = maps:from_list([{K, K} || K <- lists:seq(1, Size)]),
    lists:duplicate(3000, {list_to_pid("<0.1.0>"), list_to_ref("#Ref<0.1.2.3>"),
        1 bsl 200, -(1 bsl 70), 1 bsl 59, 3.25, -0.0, "str", <<"bin">>, <<3:3>>,
        'atom', 'ünï', [a | b], {}, Map, [], 12345678901}).
deep(0, T) -> T;
deep(N, T) -> deep(N - 1, {T}).
encode(list, plain) -> term_to_binary(term(list));
encode(list, compressed) -> term_to_binary(term(list), [{compressed, 6}]);
encode(floats, plain) -> term_to_binary(term(floats));
encode(tuple, plain) -> term_to_binary(term(tuple));
encode(binary, compressed) -> term_to_binary(term(binary), [{compressed, 9}]);
encode(small, plain) -> term_to_binary(term(small));
encode(mixed, plain) -> term_to_binary(term(mixed));
encode(mixed, compressed) -> term_to_binary(term(mixed), [{compressed, 1}]);
encode(list, bad) -> B = term_to_binary(term(list)), binary:part(B, 0, byte_size(B) - 5);
encode(T, plain) -> term_to_binary(term(T));
%% With a term behind it: erl ends the check of the hash of the last term with the time slice, so that
%% it counts fewer reductions there than for the work (test term_to_binary_local).
encode(T, local) ->
    <<131, Local/binary>> = term_to_binary(term(T), [local]),
    <<131, 104, 2, Local/binary, 97, 42>>.
cases(exact) ->
    [{list, plain, []}, {list, plain, [safe]}, {list, plain, [used]},
     {list, compressed, []}, {list, compressed, [used]}, {floats, plain, []},
     {tuple, plain, [safe]}, {binary, compressed, []}, {small, plain, []},
     {mixed, plain, [safe, used]}, {mixed, compressed, []}, {list, bad, [used]},
     {flat, plain, []}, {string, plain, []}, {nested, plain, []},
     {{lkinds, 0}, local, []}, {bigbin, plain, []}, {list, local, [used]}];
%% The map size matrix. 32 and 33 keys only under LOCAL_EXT: the plain encodings hit the
%% erts 29.1.1 DEBUG HRelease abort of `{hamt, plain, []}` (running trace HAllocs on the
%% tracee while the trapped decode factory is open), which Arinsal keeps; 100 keys aborts
%% there even under LOCAL_EXT and is covered untraced in the `maps` and `gc` tests.
cases(sizes) ->
    [{{kinds, 10}, plain, []}, {{lkinds, 10}, local, []}, {{kinds, 10}, plain, [safe]},
     {{lkinds, 32}, local, []}, {{lkinds, 33}, local, []}];
%% Decodes whose 3,000 empty maps are the empty map literal in Arinsal.
cases(empty_map) ->
    [{{kinds, 0}, plain, []}, {{kinds, 0}, plain, [safe]}].
reds() -> element(2, process_info(self(), reductions)).
run(Set, Index) ->
    {T, Enc, Opts} = lists:nth(Index, cases(Set)),
    Bin = encode(T, Enc),
    Parent = self(),
    %% A heap that holds the result: the decode charges no collection in either runtime.
    Pid = spawn_opt(fun() ->
        Parent ! {ready, self()},
        receive start ->
            erlang:garbage_collect(),
            R0 = reds(),
            Res = try binary_to_term(Bin, Opts) of V -> {ok, V}
                  catch error:Reason -> {error, Reason} end,
            R1 = reds(),
            Parent ! {done, self(), R1 - R0, Res}
        end
    end, [{min_heap_size, 16000000}]),
    %% The decoder is parked in its receive before tracing starts, so the one schedule-in of
    %% `start` is counted whichever way the parent's own slice ends.
    receive {ready, Pid} -> ok end,
    MRef = monitor(process, Pid),
    1 = erlang:trace(Pid, true, [running, {tracer, Parent}]),
    Pid ! start,
    receive
        {done, Pid, Delta, Res} ->
            %% trace_delivered/1 covers only the trace messages generated before the call
            %% (erl_bif_trace.c trace_delivered_1): the schedule-in after the yielding `!`
            %% races with its reply unless the decoder has exited first.
            receive {'DOWN', MRef, process, Pid, _} -> ok end,
            Ref = erlang:trace_delivered(Pid),
            Ins = count_in(Pid, Ref, 0),
            Check = case Res of
                {ok, V} -> {ok, V =:= expected(T, Enc, Opts, Bin)};
                Other -> Other
            end,
            {Check, Delta, Ins}
    after 60000 -> exit(Pid, kill), timeout
    end.
expected(T, Enc, Opts, Bin) ->
    V = case Enc of local -> {term(T), 42}; _ -> term(T) end,
    case lists:member(used, Opts) of
        true -> {V, byte_size(Bin)};
        false -> V
    end.
count_in(Pid, Ref, N) ->
    receive
        {trace, Pid, in, _} -> count_in(Pid, Ref, N + 1);
        {trace_delivered, Pid, Ref} -> N;
        _ -> count_in(Pid, Ref, N)
    after 30000 -> -1
    end.
"##;

// No `{hamt, plain, []}` case: with `running` trace, erl_trace.c trace_sched_session
// HAllocs the MFA tuple while the trapped decode factory is open, so erts 29.1.1's own
// DEBUG emulator aborts in HRelease (erl_message.c erts_factory_close). Arinsal keeps that.
#[test]
fn binary_to_term_matches_otp_on_big_inputs() {
    for (index, [e_reds, a_reds, e_in, a_in]) in compare_cases("exact", 18) {
        // The same units as erts (one per term in `decoded_size` and `dec_term`, 128 per
        // reduction): within 2% plus the BIF call itself.
        assert!(
            (e_reds - a_reds).abs() <= e_reds / 50 + 10,
            "case {index}: reductions erl {e_reds} arinsal {a_reds}"
        );
        // Schedule-ins are exact: the `!` of the result yields as in erts, and every
        // schedule-in precedes `trace_delivered` since the decoder is down by then.
        assert_eq!(e_in, a_in, "case {index}: schedule-ins");
    }
}

/// Decodes holding maps of 10, 32 (flatmap) and 33 (HAMT) keys, traced.
#[test]
fn binary_to_term_map_sizes_match_otp() {
    for (index, [e_reds, a_reds, e_in, a_in]) in compare_cases("sizes", 5) {
        assert_eq!(e_reds, a_reds, "case {index}: decode reductions");
        assert_eq!(e_in, a_in, "case {index}: schedule-ins");
    }
}

/// The owner-approved difference of `docs/runtime/empty-map-literal.md`: a decoded `#{}` is
/// the empty map literal, which a send does not copy. The result holds 3,000 of them, so the
/// decoder's reply copies 9,000 fewer words than in erts and finishes within its slice: one
/// schedule-in where erts has two. Result and decode reductions are those of erts.
#[test]
fn empty_map_reply_schedules_in_once_where_erts_twice() {
    for (index, [e_reds, a_reds, e_in, a_in]) in compare_cases("empty_map", 2) {
        assert_eq!(e_reds, a_reds, "case {index}: decode reductions");
        assert_eq!(
            (e_in, a_in),
            (2, 1),
            "case {index}: schedule-ins erl, Arinsal"
        );
    }
}

/// Runs the `count` cases of `cases(set)` on erl and Arinsal, asserts equal results and returns
/// per case `[erl reductions, Arinsal reductions, erl schedule-ins, Arinsal schedule-ins]`.
fn compare_cases(set: &str, count: i64) -> Vec<(i64, [i64; 4])> {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let CallResult::Ok(OwnedTerm::List { ref elems, .. }) =
        reference.call(MODULE, "cases", &[OwnedTerm::Atom(set.into())])
    else {
        panic!("OTP failed cases({set})");
    };
    assert_eq!(elems.len() as i64, count, "cases({set})");
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let atom = Term::atom(arinsal_term::global_atoms().intern(set).unwrap());
    (1..=count)
        .map(|index| {
            let args = [OwnedTerm::Atom(set.into()), OwnedTerm::Int(index)];
            let CallResult::Ok(expected) = reference.call(MODULE, "run", &args) else {
                panic!("OTP failed case {set} {index}");
            };
            let actual = vm
                .eval_scheduled(MODULE, "run", &[atom, Term::small(index).unwrap()], 1)
                .unwrap_or_else(|error| panic!("Arinsal failed case {set} {index}: {error:?}"))
                .term;
            eprintln!("case {set} {index}: erl {expected:?} arinsal {actual:?}");
            let (OwnedTerm::Tuple(e), OwnedTerm::Tuple(a)) = (&expected, &actual) else {
                panic!("case {set} {index}: not tuples");
            };
            assert_eq!(e[0], a[0], "case {set} {index}: result");
            let [
                OwnedTerm::Int(e_reds),
                OwnedTerm::Int(a_reds),
                OwnedTerm::Int(e_in),
                OwnedTerm::Int(a_in),
            ] = [&e[1], &a[1], &e[2], &a[2]].map(Clone::clone)
            else {
                panic!("case {set} {index}: reductions and schedule-ins");
            };
            (index, [e_reds, a_reds, e_in, a_in])
        })
        .collect()
}

const GC_MODULE: &str = "external_decode_gc_test";

const GC_SOURCE: &str = r#"-module(external_decode_gc_test).
-export([run/1]).
%% Another process requests collections of the decoder while it is parked between the slices
%% of binary_to_term: erts_set_gc_state(p, 0) delays them until the decode is over.
run(Kind) ->
    List = lists:seq(1, 1000000),
    Bin = case Kind of
        plain -> term_to_binary(List);
        compressed -> term_to_binary(List, [{compressed, 6}])
    end,
    Parent = self(),
    Pid = spawn(fun() ->
        V = binary_to_term(Bin),
        Parent ! {done, V =:= List}
    end),
    Requested = gc_loop(Pid, 0),
    receive {done, R} -> {R, Requested > 0} after 60000 -> timeout end.
gc_loop(_Pid, 100) -> 100;
gc_loop(Pid, N) ->
    receive {done, _} = Done -> self() ! Done, N
    after 0 ->
        erlang:garbage_collect(Pid, [{async, make_ref()}]),
        erlang:yield(),
        gc_loop(Pid, N + 1)
    end.
"#;

#[test]
fn collections_requested_between_binary_to_term_slices_are_delayed() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(GC_MODULE, GC_SOURCE, &[]).unwrap();
    reference.load(GC_MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for kind in ["plain", "compressed"] {
        let arg = OwnedTerm::Atom(kind.into());
        let expected = match reference.call(GC_MODULE, "run", &[arg]) {
            CallResult::Ok(expected) => expected,
            other => panic!("OTP failed {kind}: {other:?}"),
        };
        let atom = Term::atom(arinsal_term::global_atoms().intern(kind).unwrap());
        let actual = vm
            .eval_scheduled(GC_MODULE, "run", &[atom], 1)
            .unwrap_or_else(|error| panic!("Arinsal failed {kind}: {error:?}"))
            .term;
        assert_eq!(expected, actual, "{kind}");
    }
}

const BAD_MODULE: &str = "external_decode_bounds_test";

const BAD_SOURCE: &str = r#"-module(external_decode_bounds_test).
-export([cases/0, failed_heap/1]).
r(F) -> try F() catch C:R -> {C, R} end.
bad_input(malformed) -> <<131, 255>>;
bad_input(truncated) -> <<131, 109, 9:32, 1, 2>>;
bad_input(oversized) -> <<131, 111, 16#ffffffff:32, 0, 1>>;
bad_input(Kind) ->
    %% The size pass accepts the layout. The nonfinite float, the index of no atom or duplicate map
    %% keys fail after the refc binary allocation. The large tuple traps before map fixup.
    Bin = <<109, 1024:32, (binary:copy(<<7>>, 1024))/binary>>,
    Map = <<116, 2:32, 97, 1, 97, 2, 97, 1, 97, 3>>,
    case Kind of
        nonfinite -> <<131, 104, 2, Bin/binary, 70, 16#7ff0000000000000:64>>;
        atom_index2 -> <<131, 104, 2, Bin/binary, $I, 16#ffff:16>>;
        atom_index3 -> <<131, 104, 2, Bin/binary, $K, 16#ffffff:24>>;
        direct -> <<131, 104, 2, Bin/binary, Map/binary>>;
        trapped ->
            Prefix = binary:copy(<<97, 0>>, 300000),
            <<131, 105, 300002:32, Bin/binary, Prefix/binary, Map/binary>>
    end.
heap_snapshot() ->
    {heap_size, Heap} = process_info(self(), heap_size),
    {binary, Bins} = process_info(self(), binary),
    {Heap, length(Bins)}.
failed_heap(Kind) ->
    Bin = bad_input(Kind),
    Parent = self(),
    %% Keep the input live and leave room for the decode before comparing heap sizes.
    Pid = spawn_opt(fun() ->
        Before = heap_snapshot(),
        Result = case Kind of
            direct -> r(fun() -> binary_to_term(Bin) end);
            _ -> r(fun() -> binary_to_term(Bin, [used]) end)
        end,
        After = heap_snapshot(),
        Parent ! {self(), Result, Before =:= After, Bin}
    end, [{min_heap_size, 400000}]),
    receive {Pid, Result, SameHeap, Bin} -> {Result, SameHeap} after 60000 -> timeout end.
cases() ->
    Rec = term_to_binary(records:create(external_decode_bounds_test, point,
                                        [{x, 1}, {y, [2, 3]}], #{is_exported => true})),
    <<Head:6/binary, _Flag, Tail/binary>> = Rec,
    BadFlag = <<Head/binary, 2, Tail/binary>>,
    Payload = binary:copy(<<7>>, 8000000),
    <<131, 121, LocalHash:32, Body/binary>> = term_to_binary(Payload, [local]),
    Bins = [<<131, 104, 2, 97, 1>>, <<131, 108, 0, 0, 0, 5, 97, 1>>, <<131, 255>>,
            <<131, 97, 1, 97, 2>>, <<131, 109, 0, 0, 0, 9, 1, 2>>, <<131, 100, 0, 3, 97, 98>>,
            <<131, 77, 0, 0, 0, 1, 9, 1>>, <<131, 116, 0, 0, 0, 2, 97, 1, 97, 2>>,
            <<131, 110, 200, 0, 1>>, <<131, 111, 0, 4, 0, 0, 0, 1>>, <<131>>, <<>>,
            <<130, 97, 1>>, <<131, 119, 3, 97, 98>>, <<131, 103, 119, 1, 97>>,
            <<131, 121, 0, 0, 0, 0, 97, 1>>, Rec, BadFlag,
            binary:part(Rec, 0, byte_size(Rec) - 1)],
    %% An atom by its index is read from outside too, also where only an atom may stand. The first
    %% two are the same atoms on every node; an index of no atom, a cut index and a tag that holds
    %% an address are errors.
    Indexes = [<<$I, 0:16>>, <<$K, 1:24>>, <<$I, 16#ffff:16>>, <<$K, 16#ffffff:24>>, <<$K, 0, 0>>,
               <<$J, 0:192>>, <<$N, 0:192>>, <<$O, 0:32>>],
    Atoms = lists:append([[<<131, A/binary>>, <<131, 103, A/binary, 7:32, 1:32, 1>>,
              <<131, 88, A/binary, 7:32, 1:32, 77:32>>, <<131, 102, A/binary, 7:32, 1>>,
              <<131, 89, A/binary, 7:32, 77:32>>, <<131, 120, A/binary, 7:64, 77:32>>,
              <<131, 101, A/binary, 7:32, 1>>, <<131, 114, 2:16, A/binary, 1, 7:32, 8:32>>,
              <<131, 90, 3:16, A/binary, 77:32, 7:32, 8:32, 9:32>>, <<131, 113, A/binary, $I, 1:16, 97, 2>>,
              <<131, 67, 1:32, 1, A/binary, A/binary, A/binary, 97, 1>>] || A <- Indexes]),
    %% `sys_chars_to_double`: digits on both sides of the point, and nothing around the number.
    Floats = [<<131, 99, F/binary, 0:((31 - byte_size(F)) * 8)>> || F <-
              [<<"1.50000000000000000000e+00">>, <<"-1.5">>, <<"+1,5e3">>, <<"1">>, <<"1.">>, <<".5">>,
               <<"1e5">>, <<"1.5e">>, <<" 1.5">>, <<"1.5 ">>, <<"1.5", 0, "x">>, <<"1.0e999">>,
               <<"inf">>, <<"nan">>, <<255, "1.5">>, <<>>]],
    [r(fun() -> binary_to_term(B, Opts) end)
     || B <- Bins ++ Atoms ++ Floats, Opts <- [[], [safe], [used]]] ++
    [last_index()] ++
    [r(fun() -> binary_to_term(B, [used]) end) ||
        Bin <- [<<131, 104, 2, 97, 1, 97, 2, 0:512>>, <<131, 104, 2, 97, 1, 0:512>>, <<>>],
        B <- [unaligned(Bin)]] ++
    %% LOCAL_EXT: the block hash of the wrapped term is checked in slices.
    [r(fun() -> binary_to_term(term_to_binary(lists:seq(1, N), [local])) =:= lists:seq(1, N) end)
     || N <- [10, 1000, 300000, 1500000]] ++
    %% LOCAL_EXT with a wrong hash. Where nothing follows the term and its check takes more than one
    %% slice, erl takes it with its hash unchecked; `term_to_binary_local` has these.
    [r(fun() -> <<_:2/binary, H:32, Rest/binary>> = term_to_binary([1, 2, 3], [local]),
                binary_to_term(<<131, 121, (H bxor 1):32, Rest/binary>>)
            end)] ++
    %% With a sibling still to decode, the same large hash resumes and must be checked.
    [r(fun() ->
           binary_to_term(<<131, 104, 2, 121, Hash:32, Body/binary, 97, 42>>)
               =:= {Payload, 42}
       end) || Hash <- [LocalHash, LocalHash bxor 1]].
%% The last atom of the table is read, the index behind it is an error, as a term and in a pid.
last_index() ->
    N = erlang:system_info(atom_count),
    Read = [r(fun() -> is_atom(binary_to_term(<<131, $K, I:24>>)) end) || I <- [N - 1, N]] ++
           [r(fun() -> is_pid(binary_to_term(<<131, 88, $K, I:24, 7:32, 1:32, 77:32>>)) end) || I <- [N - 1, N]],
    case erlang:system_info(atom_count) of N -> Read; _ -> last_index() end.
unaligned(Bin) ->
    Size = byte_size(Bin),
    <<_:3, Part:Size/binary, _:5>> = <<5:3, Bin/binary, 19:5>>,
    Part.
"#;

#[test]
fn malformed_and_record_inputs_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named(BAD_MODULE, BAD_SOURCE, &[])
        .unwrap();
    reference.load(BAD_MODULE, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(BAD_MODULE, "cases", &[]) else {
        panic!("OTP failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(BAD_MODULE, "cases", &[], 1)
        .expect("Arinsal cases")
        .term;
    assert_eq!(expected, actual);
}

#[test]
fn binary_to_term_failure_restores_heap_like_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named(BAD_MODULE, BAD_SOURCE, &[])
        .unwrap();
    reference.load(BAD_MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let badarg = OwnedTerm::Tuple(vec![
        OwnedTerm::Tuple(vec![OwnedTerm::atom("error"), OwnedTerm::atom("badarg")]),
        OwnedTerm::atom("true"),
    ]);
    for kind in [
        "malformed",
        "truncated",
        "oversized",
        "nonfinite",
        "atom_index2",
        "atom_index3",
        "direct",
        "trapped",
    ] {
        let CallResult::Ok(expected) =
            reference.call(BAD_MODULE, "failed_heap", &[OwnedTerm::atom(kind)])
        else {
            panic!("OTP failed {kind}");
        };
        let arg = Term::atom(arinsal_term::global_atoms().intern(kind).unwrap());
        let actual = vm
            .eval_scheduled(BAD_MODULE, "failed_heap", &[arg], 1)
            .unwrap_or_else(|error| panic!("Arinsal failed {kind}: {error:?}"))
            .term;
        assert_eq!(expected, badarg, "OTP {kind}");
        assert_eq!(actual, expected, "Arinsal {kind}");
    }
}

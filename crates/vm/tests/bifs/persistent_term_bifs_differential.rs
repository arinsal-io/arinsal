use crate::common::EvalError;
use arinsal_difftest::{CallOptions, CallResult, CompareMode, RefErl, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};

const SOURCE: &str = r#"
-module(persistent_term_bifs_differential).
-export([run/0, put/0, get/0, put_new/0, get_all/0, erase/0, get_missing/0,
         put/2, put_new/2, get/1, get/2, erase/1, info/0, trapping_updates/0, contended_scans/0,
         memory_deltas/1, ref_numbers/0]).

key() -> {persistent_term_bifs_differential, key}.

run() ->
    Key = {persistent_term_bifs_differential, key},
    persistent_term:erase(Key),
    Before = persistent_term:get(Key, missing),
    Put = persistent_term:put(Key, {left, right}),
    Get = persistent_term:get(Key),
    PutNew = try persistent_term:put_new(Key, newer)
             catch error:badarg -> badarg end,
    Existing = persistent_term:get(Key),
    All = lists:keyfind(Key, 1, persistent_term:get()),
    Erase = persistent_term:erase(Key),
    After = persistent_term:get(Key, missing),
    {Before, Put, Get, PutNew, Existing, All, Erase, After}.

put() -> persistent_term:put(key(), {left, right}).
get() -> persistent_term:get(key()).
put_new() ->
    try persistent_term:put_new(key(), newer)
    catch error:badarg -> badarg end.
get_all() -> lists:keyfind(key(), 1, persistent_term:get()).
erase() -> persistent_term:erase(key()).
get_missing() -> persistent_term:get(key(), missing).
put(Key, Value) -> persistent_term:put(Key, Value).
put_new(Key, Value) -> persistent_term:put_new(Key, Value).
get(Key) -> persistent_term:get(Key).
get(Key, Default) -> persistent_term:get(Key, Default).
erase(Key) -> persistent_term:erase(Key).
info() -> persistent_term:info().

contended_scans() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Keys = [{persistent_term_bifs_differential, I} || I <- lists:seq(1, 96)],
    [persistent_term:put(K, stable) || K <- Keys],
    Parent = self(),
    Workers = [spawn_link(fun() ->
        receive start -> Parent ! {self(), Fun()} end
    end) || Fun <- [fun() -> scan(Keys) end, fun() -> scan(Keys) end] ++
                   [fun() -> replace(I) end || I <- lists:seq(1, 8)]],
    [Pid ! start || Pid <- Workers],
    Results = [receive {Pid, Result} -> Result end || Pid <- Workers],
    Getters = [spawn_monitor(fun get_until_killed/0) || _ <- lists:seq(1, 8)],
    erlang:yield(),
    [erlang:exit(Pid, kill) || {Pid, _} <- Getters],
    Killed = [receive {'DOWN', Ref, process, Pid, killed} -> true end
              || {Pid, Ref} <- Getters],
    [persistent_term:erase(K) || K <- Keys],
    erts_debug:set_internal_state(available_internal_state, false),
    Results ++ Killed.

get_until_killed() ->
    erts_debug:set_internal_state(reds_left, 20),
    persistent_term:get(),
    get_until_killed().

scan(Keys) ->
    erts_debug:set_internal_state(reds_left, 20),
    All = maps:from_list(persistent_term:get()),
    erts_debug:set_internal_state(reds_left, 20),
    #{count := Count} = persistent_term:info(),
    Count >= length(Keys) andalso
        lists:all(fun(K) -> maps:get(K, All) =:= stable end, Keys).

replace(I) ->
    Key = {persistent_term_bifs_differential, worker, I},
    lists:all(fun(N) ->
        ok = persistent_term:put_new(Key, {before, N, I}),
        Old = persistent_term:get(Key),
        ok = persistent_term:put(Key, {after_update, N, I}),
        true = persistent_term:erase(Key),
        erlang:garbage_collect(),
        Old =:= {before, N, I} andalso persistent_term:get(Key, missing) =:= missing
    end, lists:seq(1, 10)).

trapping_updates() ->
    erts_debug:set_internal_state(available_internal_state, true),
    #{count := Base} = persistent_term:info(),
    %% Exactly half-full at 4096 entries, so the next put grows 8192 buckets to 16384.
    Count = 4096 - Base,
    fill(Count),
    Parent = self(),
    {Pid, Monitor} = spawn_opt(fun() ->
        {ok, BaseReds} = measured(fun() -> ok end),
        {All, GetReds} = measured(fun persistent_term:get/0),
        Entries = [{I, V} || {{persistent_term_bifs_differential, bulk, I}, V} <- All],
        true = length(Entries) =:= Count,
        true = lists:all(fun({I, V}) -> V =:= {value, I} end, Entries),
        Next = bulk_key(Count + 1),
        {ok, PutReds} = measured(fun() -> persistent_term:put(Next, {value, Count + 1}) end),
        {value, _} = persistent_term:get(Next),
        true = persistent_term:erase(Next),
        %% One quarter full. The erase needs both the exact temporary copy and a shrink.
        Key = bulk_key(Count),
        {true, EraseReds} = measured(fun() -> persistent_term:erase(Key) end),
        gone = persistent_term:get(Key, gone),
        {value, 1} = persistent_term:get(bulk_key(1)),
        #{count := 4095} = persistent_term:info(),
        Parent ! {self(), GetReds - BaseReds, PutReds - BaseReds, EraseReds - BaseReds}
    end, [monitor, {min_heap_size, 65536}]),
    receive
        {Pid, Get, Put, Erase} ->
            erlang:demonitor(Monitor, [flush]),
            {Get, Put, Erase};
        {'DOWN', Monitor, process, Pid, Reason} ->
            exit(Reason)
    end.

fill(0) -> ok;
fill(I) ->
    ok = persistent_term:put(bulk_key(I), {value, I}),
    fill(I - 1).

bulk_key(I) -> {persistent_term_bifs_differential, bulk, I}.

%% persistent_term:info/0 and the allocator blocks around a put and an erase of N keys, in a
%% process of its own. Each sample is taken after a collection (the BIFs' trap state is freed)
%% and once the replaced tables and the erased literals have been released. The values are
%% immediate, so delete_tuple frees each erased area without the literal area collector.
memory_deltas(N) ->
    erts_debug:set_internal_state(available_internal_state, true),
    Parent = self(),
    {Pid, Monitor} = spawn_monitor(fun() ->
        Keys = [{persistent_term_bifs_differential, memory, I} || I <- lists:seq(1, N)],
        S0 = memory_sample(),
        [ok = persistent_term:put(K, I) || {persistent_term_bifs_differential, memory, I} = K <- Keys],
        S1 = memory_sample(),
        [true = persistent_term:erase(K) || K <- Keys],
        S2 = memory_sample(),
        Parent ! {self(), S0, S1, S2}
    end),
    receive
        {Pid, S0, S1, S2} ->
            erlang:demonitor(Monitor, [flush]),
            {S0, S1, S2};
        {'DOWN', Monitor, process, Pid, Reason} ->
            exit(Reason)
    end.

memory_sample() ->
    erlang:garbage_collect(),
    settle(allocator_blocks(literal_alloc), 0),
    Memory = maps:from_list(erlang:memory()),
    #{info => persistent_term:info(),
      ll_alloc => allocator_blocks(ll_alloc),
      literal_alloc => allocator_blocks(literal_alloc),
      system => maps:get(system, Memory),
      binary => maps:get(binary, Memory)}.

%% The literal area collector releases the erased terms one area at a time.
settle(_, 5) -> ok;
settle(Last, Same) ->
    erts_debug:set_internal_state(wait, deallocations),
    receive after 20 -> ok end,
    case allocator_blocks(literal_alloc) of
        Last -> settle(Last, Same + 1);
        New -> settle(New, 0)
    end.

allocator_blocks(Allocator) ->
    lists:sum([Size || {instance, _, Parts} <- erlang:system_info({allocator_sizes, Allocator}),
                       {_, Fields} <- Parts, {blocks, Blocks} <- Fields,
                       {_, Types} <- Blocks, {size, Size, _, _} <- Types]).

%% Every persistent_term BIF that makes a magic binary takes a reference number from the
%% scheduler (erts_create_magic_binary), which the next make_ref/0 shows.
ref_numbers() ->
    Key = {persistent_term_bifs_differential, ref_numbers},
    Step = fun(Op) ->
        Before = make_ref(),
        Op(),
        ref_low(make_ref()) - ref_low(Before)
    end,
    [Step(fun() -> ok end),
     Step(fun() -> persistent_term:put(Key, {value, 1}) end),
     Step(fun() -> persistent_term:put(Key, {value, 1}) end),
     Step(fun() -> persistent_term:put_new(Key, {value, 1}) end),
     Step(fun() -> persistent_term:get(Key) end),
     Step(fun() -> persistent_term:get(Key, default) end),
     Step(fun() -> persistent_term:info() end),
     Step(fun() -> persistent_term:get() end),
     Step(fun() -> persistent_term:erase(Key) end),
     Step(fun() -> persistent_term:erase(Key) end)].

ref_low(Ref) ->
    list_to_integer(lists:last(string:lexemes(erlang:ref_to_list(Ref), ".>"))).

measured(Fun) ->
    erlang:yield(),
    {reductions, Before} = process_info(self(), reductions),
    erts_debug:set_internal_state(reds_left, 12),
    Value = Fun(),
    {reductions, After} = process_info(self(), reductions),
    {Value, After - Before}.
"#;

fn local(vm: &mut crate::common::Vm, function: &str, args: &[OwnedTerm]) -> CallResult {
    let mut heap = VecHeap::new();
    let terms: Vec<_> = args
        .iter()
        .map(|value| from_owned(value, &mut heap).expect("test argument allocation"))
        .collect();
    match vm.eval_scheduled("persistent_term_bifs_differential", function, &terms, 1) {
        Ok(value) => CallResult::Ok(value.term),
        Err(EvalError::Raised(raised)) => CallResult::Exception {
            class: format!("{:?}", raised.class).to_lowercase(),
            reason: raised.reason,
            stack_top: Some(raised.stack),
        },
        Err(error) => CallResult::TransportError(error.to_string()),
    }
}

fn info_field(result: &CallResult, field: &str) -> i64 {
    let CallResult::Ok(OwnedTerm::Map(pairs)) = result else {
        panic!("expected persistent_term:info/0 map: {result:?}");
    };
    pairs
        .iter()
        .find_map(|(key, value)| match (key, value) {
            (OwnedTerm::Atom(key), OwnedTerm::Int(value)) if key == field => Some(*value),
            _ => None,
        })
        .expect("persistent_term info field")
}

fn next(seed: &mut u64) -> u64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *seed >> 32
}

#[test]
fn persistent_term_bifs_match_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping persistent_term BIF differential");
        return;
    };
    let beam = reference
        .compile_named("persistent_term_bifs_differential", SOURCE, &[])
        .expect("compile fixture");
    reference
        .load("persistent_term_bifs_differential", &beam)
        .expect("load reference");
    let expected = reference.call("persistent_term_bifs_differential", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");
    let actual = vm
        .eval_scheduled("persistent_term_bifs_differential", "run", &[], 1)
        .unwrap_or_else(|error| panic!("run: {error}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));

    for function in ["put", "get", "put_new", "get_all", "erase", "get_missing"] {
        let expected = reference.call("persistent_term_bifs_differential", function, &[]);
        let actual = vm
            .eval_scheduled("persistent_term_bifs_differential", function, &[], 1)
            .unwrap_or_else(|error| panic!("{function}: {error}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
    }
}

#[test]
fn persistent_term_contended_updates_and_scan_traps_match_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let module = "persistent_term_bifs_differential";
    let beam = reference
        .compile_named(module, SOURCE, &[])
        .expect("compile fixture");
    reference.load(module, &beam).expect("load reference");
    let expected = reference.call(module, "contended_scans", &[]);
    assert!(
        matches!(&expected, CallResult::Ok(OwnedTerm::List { elems, tail })
        if **tail == OwnedTerm::Nil && elems.len() == 18
            && elems.iter().all(|term| *term == OwnedTerm::atom("true"))),
        "reference contention result: {expected:?}",
    );
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");
    similar_asserts::assert_eq!(local(&mut vm, "contended_scans", &[]), expected);
}

#[test]
fn persistent_term_large_table_traps_and_charges_reductions_like_erts() {
    let reference = RefErl::start_with_erl_args(&["+S", "1:1"]).expect("OTP 29.1.1");
    similar_asserts::assert_eq!(reference.otp_version(), env!("ARINSAL_OTP_VERSION"));
    let module = "persistent_term_bifs_differential";
    let beam = reference
        .compile_named(module, SOURCE, &[])
        .expect("compile fixture");
    reference.load(module, &beam).expect("load reference");
    let expected = reference.call(module, "trapping_updates", &[]);
    let CallResult::Ok(OwnedTerm::Tuple(expected)) = &expected else {
        panic!("OTP persistent-term copy fixture failed: {expected:?}");
    };
    crate::common::Vm::request_eval_plus_s(1);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");
    let actual = vm
        .eval_scheduled(module, "trapping_updates", &[], 1)
        .expect("run traps")
        .term;
    let OwnedTerm::Tuple(actual) = &actual else {
        panic!("unexpected persistent-term result");
    };
    similar_asserts::assert_eq!(actual.len(), 3);
    for (index, ((actual, expected), minimum)) in actual
        .iter()
        .zip(expected)
        .zip([4_000, 700, 1_200])
        .enumerate()
    {
        let (OwnedTerm::Int(actual), OwnedTerm::Int(expected)) = (actual, expected) else {
            panic!("expected numeric reductions");
        };
        assert!(
            *expected >= minimum,
            "OTP reductions for operation {index}: {expected}"
        );
        similar_asserts::assert_eq!(actual, expected, "operation {index} reductions");
    }
}

fn map_field(map: &OwnedTerm, field: &str) -> i64 {
    let OwnedTerm::Map(pairs) = map else {
        panic!("expected a map: {map:?}");
    };
    pairs
        .iter()
        .find_map(|(key, value)| match (key, value) {
            (OwnedTerm::Atom(key), OwnedTerm::Int(value)) if key == field => Some(*value),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{field} in {map:?}"))
}

/// The samples of `memory_deltas/1`: `info/0` and the memory fields at the start, after the puts
/// and after the erases.
fn memory_samples(result: &CallResult) -> [&OwnedTerm; 3] {
    let CallResult::Ok(OwnedTerm::Tuple(samples)) = result else {
        panic!("memory_deltas/1 failed: {result:?}");
    };
    [&samples[0], &samples[1], &samples[2]]
}

fn info_of(sample: &OwnedTerm) -> (i64, i64) {
    let OwnedTerm::Map(pairs) = sample else {
        panic!("expected a sample map: {sample:?}");
    };
    let info = pairs
        .iter()
        .find_map(|(key, value)| (*key == OwnedTerm::atom("info")).then_some(value))
        .expect("info in the sample");
    (map_field(info, "count"), map_field(info, "memory"))
}

/// `persistent_term:info/0` and `erlang:memory/0` around a put and an erase of 20000 keys: the
/// table grows from 64 to 65536 buckets in `ll_alloc` (ERTS_ALC_T_PERSISTENT_TERM) and each term
/// is a literal area in `literal_alloc` (ERTS_ALC_T_LITERAL).
#[test]
fn persistent_term_memory_after_many_puts_and_erases_matches_otp() {
    const KEYS: i64 = 20_000;
    let reference = RefErl::start().expect("OTP 29.1.1");
    let module = "persistent_term_bifs_differential";
    let beam = reference
        .compile_named(module, SOURCE, &[])
        .expect("compile fixture");
    reference.load(module, &beam).expect("load reference");
    let expected = reference
        .call_opts(
            module,
            "memory_deltas",
            &[OwnedTerm::Int(KEYS)],
            &CallOptions {
                timeout_ms: Some(120_000),
                ..CallOptions::default()
            },
        )
        .result;
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");
    let actual = local(&mut vm, "memory_deltas", &[OwnedTerm::Int(KEYS)]);
    let expected = memory_samples(&expected);
    let actual = memory_samples(&actual);

    // info/0: the same count and bytes at every step, and nothing left after the erases.
    for (step, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
        similar_asserts::assert_eq!(info_of(actual), info_of(expected), "info/0 at step {step}");
    }
    similar_asserts::assert_eq!(info_of(actual[1]).0 - info_of(actual[0]).0, KEYS);
    similar_asserts::assert_eq!(info_of(actual[2]), info_of(actual[0]));

    let delta = |samples: [&OwnedTerm; 3], field: &str, from: usize| {
        map_field(samples[from + 1], field) - map_field(samples[from], field)
    };
    // The table blocks: the puts grow `ll_alloc` by exactly the bytes erl allocates.
    similar_asserts::assert_eq!(
        delta(actual, "ll_alloc", 0),
        delta(expected, "ll_alloc", 0),
        "ll_alloc after put"
    );
    // ll_alloc bytes the erases release beyond the table blocks: zero or more. Both nodes can
    // keep blocks of earlier work (the fixture's load) through `wait deallocations` until other
    // cleanup work runs, and the cleanup the erases schedule runs it. On Linux the erases then
    // release a few hundred KB more than the puts took, on erl and on the VM.
    let released_beyond_table =
        |samples: [&OwnedTerm; 3]| -(delta(samples, "ll_alloc", 1) + delta(samples, "ll_alloc", 0));
    let beyond_table = released_beyond_table(actual);
    for (node, bytes) in [
        ("VM", beyond_table),
        ("erl", released_beyond_table(expected)),
    ] {
        assert!(
            bytes >= 0,
            "{node} kept {} ll_alloc bytes after the erases",
            -bytes
        );
    }
    for (from, operation) in [(0, "put"), (1, "erase")] {
        // One literal area per term: {Key, I} and the key, 7 words after the 16-byte header,
        // in an 80-byte block. The allocator may give a block a few bytes more than asked (a
        // best-fit remainder below the minimum block size).
        let literal = delta(actual, "literal_alloc", from);
        let reference_literal = delta(expected, "literal_alloc", from);
        let sign = if from == 0 { 1 } else { -1 };
        for bytes in [literal, reference_literal] {
            assert!(
                (bytes * sign - 80 * KEYS).abs() <= 256,
                "literal_alloc after {operation}: {bytes}"
            );
        }
    }
    // erlang:memory/0 counts those blocks once, in `system` as erts_memory does: the puts add
    // what they add on erl, and the erases give it back. Binaries and process heaps belong to
    // the harness and the measuring process, not to the table; scheduler activity moves
    // `system` by up to about a KB between runs.
    let system = |samples: [&OwnedTerm; 3], from: usize| {
        delta(samples, "system", from) - delta(samples, "binary", from)
    };
    let (put, reference_put) = (system(actual, 0), system(expected, 0));
    assert!(
        (put - reference_put).abs() <= 4096,
        "erlang:memory(system) after put: {put}, erl {reference_put}"
    );
    let left = put + system(actual, 1) + beyond_table;
    assert!(
        left.abs() <= 4096,
        "erlang:memory(system) after erase: {left} bytes left"
    );
}

/// The magic binaries of put/2, put_new/2, get/0, info/0 and erase/1 each take a reference
/// number from the scheduler, as `erts_create_magic_binary` does.
#[test]
fn persistent_term_bifs_advance_make_ref_like_otp() {
    let reference = RefErl::start_with_erl_args(&["+S", "1:1"]).expect("OTP 29.1.1");
    let module = "persistent_term_bifs_differential";
    let beam = reference
        .compile_named(module, SOURCE, &[])
        .expect("compile fixture");
    reference.load(module, &beam).expect("load reference");
    let expected = reference.call(module, "ref_numbers", &[]);
    crate::common::Vm::request_eval_plus_s(1);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");
    similar_asserts::assert_eq!(local(&mut vm, "ref_numbers", &[]), expected);
}

#[test]
fn persistent_term_random_sequences_and_memory_match_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping persistent_term randomized differential");
        return;
    };
    let beam = reference
        .compile_named("persistent_term_bifs_differential", SOURCE, &[])
        .expect("compile fixture");
    reference
        .load("persistent_term_bifs_differential", &beam)
        .expect("load reference");
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");

    let ref_info = reference.call("persistent_term_bifs_differential", "info", &[]);
    let local_info = local(&mut vm, "info", &[]);
    let ref_base = info_field(&ref_info, "count");
    let local_base = info_field(&local_info, "count");
    let ref_memory = info_field(&ref_info, "memory");
    let local_memory = info_field(&local_info, "memory");
    let probe_key = OwnedTerm::Tuple(vec![
        OwnedTerm::atom("persistent_term_bifs_differential"),
        OwnedTerm::atom("memory_probe"),
    ]);
    let probe_value = OwnedTerm::Tuple(vec![OwnedTerm::Int(3), OwnedTerm::Int(4)]);
    let probe_args = [probe_key.clone(), probe_value.clone()];
    compare(
        &local(&mut vm, "put", &probe_args),
        &reference.call("persistent_term_bifs_differential", "put", &probe_args),
        CompareMode::Exact,
    )
    .unwrap();
    similar_asserts::assert_eq!(
        info_field(&local(&mut vm, "info", &[]), "memory") - local_memory,
        88
    );
    similar_asserts::assert_eq!(
        info_field(
            &reference.call("persistent_term_bifs_differential", "info", &[]),
            "memory"
        ) - ref_memory,
        88
    );
    local(&mut vm, "erase", std::slice::from_ref(&probe_key));
    reference.call("persistent_term_bifs_differential", "erase", &[probe_key]);

    let mut values = vec![
        OwnedTerm::Int(42),
        OwnedTerm::Int(-77),
        OwnedTerm::BigInt("123456789123456789123456789".parse().unwrap()),
        OwnedTerm::Float(-0.0),
        OwnedTerm::atom("persistent_value"),
        OwnedTerm::Nil,
        OwnedTerm::list(vec![
            OwnedTerm::Int(1),
            OwnedTerm::atom("a"),
            OwnedTerm::Binary(vec![0, 255]),
        ]),
        OwnedTerm::Tuple(vec![OwnedTerm::atom("tuple"), OwnedTerm::Int(2)]),
        OwnedTerm::Map(vec![
            (OwnedTerm::Int(1), OwnedTerm::atom("one")),
            (OwnedTerm::atom("two"), OwnedTerm::Int(2)),
        ]),
        OwnedTerm::Map(
            (0..80)
                .map(|i| (OwnedTerm::Int(i), OwnedTerm::Binary(vec![i as u8; 40])))
                .collect(),
        ),
        OwnedTerm::Binary((0..4096).map(|i| i as u8).collect()),
        OwnedTerm::BitString {
            bytes: vec![0xf0, 0xa0],
            bits: 3,
        },
    ];
    for expression in [
        "self()",
        "make_ref()",
        "fun erlang:abs/1",
        "fun(X) -> X + 1 end",
    ] {
        values.push(reference.eval(expression).expect("reference value"));
    }
    for (index, value) in values.iter().enumerate() {
        let key = OwnedTerm::Tuple(vec![
            OwnedTerm::atom("persistent_term_bifs_differential_value"),
            OwnedTerm::Int(index as i64),
        ]);
        let args = [key.clone(), value.clone()];
        compare(
            &local(&mut vm, "put", &args),
            &reference.call("persistent_term_bifs_differential", "put", &args),
            CompareMode::Exact,
        )
        .unwrap();
        compare(
            &local(&mut vm, "get", std::slice::from_ref(&key)),
            &reference.call(
                "persistent_term_bifs_differential",
                "get",
                std::slice::from_ref(&key),
            ),
            CompareMode::Exact,
        )
        .unwrap();
        compare(
            &local(&mut vm, "erase", std::slice::from_ref(&key)),
            &reference.call("persistent_term_bifs_differential", "erase", &[key]),
            CompareMode::Exact,
        )
        .unwrap();
    }
    let keys: Vec<_> = (0..128)
        .map(|i| {
            OwnedTerm::Tuple(vec![
                OwnedTerm::atom("persistent_term_bifs_differential"),
                OwnedTerm::Int(i),
            ])
        })
        .collect();
    let mut seed = 0x51f6_7e9a_23bc_d001;
    for step in 0..3_200 {
        let key = keys[(next(&mut seed) as usize) % keys.len()].clone();
        let choice = next(&mut seed) % 100;
        if choice < 8 {
            similar_asserts::assert_eq!(
                info_field(&local(&mut vm, "info", &[]), "count") - local_base,
                info_field(
                    &reference.call("persistent_term_bifs_differential", "info", &[]),
                    "count"
                ) - ref_base,
                "info count at step {step}"
            );
            continue;
        }
        let (name, args) = if choice < 48 {
            (
                "put",
                vec![
                    key,
                    values[(next(&mut seed) as usize) % values.len()].clone(),
                ],
            )
        } else if choice < 64 {
            ("get", vec![key])
        } else if choice < 80 {
            ("get", vec![key, OwnedTerm::atom("missing_default")])
        } else if choice < 95 {
            ("erase", vec![key])
        } else {
            (
                "put_new",
                vec![
                    key,
                    values[(next(&mut seed) as usize) % values.len()].clone(),
                ],
            )
        };
        let actual = local(&mut vm, name, &args);
        let expected = reference.call("persistent_term_bifs_differential", name, &args);
        compare(&actual, &expected, CompareMode::Exact)
            .unwrap_or_else(|error| panic!("step {step} {name} {args:?}: {error}"));
    }
    similar_asserts::assert_eq!(
        info_field(&local(&mut vm, "info", &[]), "count") - local_base,
        info_field(
            &reference.call("persistent_term_bifs_differential", "info", &[]),
            "count"
        ) - ref_base
    );
    for key in keys {
        local(&mut vm, "erase", std::slice::from_ref(&key));
        reference.call("persistent_term_bifs_differential", "erase", &[key]);
    }
}

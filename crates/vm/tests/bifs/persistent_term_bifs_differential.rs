use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};
use arinsal_vm::VmError;

const SOURCE: &str = r#"
-module(persistent_term_bifs_differential).
-export([run/0, put/0, get/0, put_new/0, get_all/0, erase/0, get_missing/0,
         put/2, put_new/2, get/1, get/2, erase/1, info/0, trapping_updates/0, contended_scans/0]).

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

measured(Fun) ->
    erlang:yield(),
    {reductions, Before} = process_info(self(), reductions),
    erts_debug:set_internal_state(reds_left, 12),
    Value = Fun(),
    {reductions, After} = process_info(self(), reductions),
    {Value, After - Before}.
"#;

fn local(vm: &mut arinsal_vm::Vm, function: &str, args: &[OwnedTerm]) -> CallResult {
    let mut heap = VecHeap::new();
    let terms: Vec<_> = args
        .iter()
        .map(|value| from_owned(value, &mut heap).expect("test argument allocation"))
        .collect();
    match vm.eval_scheduled("persistent_term_bifs_differential", function, &terms, 1) {
        Ok(value) => CallResult::Ok(value.term),
        Err(VmError::Raised(raised)) => CallResult::Exception {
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
    arinsal_vm::Vm::request_eval_plus_s(1);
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

use crate::common::EvalError;
use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};

fn map(size: usize) -> OwnedTerm {
    OwnedTerm::Map(
        (0..size)
            .map(|n| {
                (
                    OwnedTerm::Int(n as i64),
                    OwnedTerm::Tuple(vec![OwnedTerm::Int(n as i64), OwnedTerm::Atom("v".into())]),
                )
            })
            .collect(),
    )
}

fn raw_continuation(result: &CallResult, map: &OwnedTerm) -> Option<OwnedTerm> {
    let CallResult::Ok(OwnedTerm::List { elems, .. }) = result else {
        return None;
    };
    if elems.len() >= 2
        && elems[1] == *map
        && matches!(elems[0], OwnedTerm::Int(_) | OwnedTerm::BigInt(_))
    {
        Some(elems[0].clone())
    } else {
        None
    }
}

fn iterator_continuation(result: &CallResult, map: &OwnedTerm) -> Option<OwnedTerm> {
    let CallResult::Ok(term) = result else {
        return None;
    };
    fn path(term: &OwnedTerm, map: &OwnedTerm) -> Option<OwnedTerm> {
        match term {
            OwnedTerm::Tuple(fields) if fields.len() == 3 => path(&fields[2], map),
            OwnedTerm::List { elems, tail }
                if elems.len() == 1
                    && **tail == *map
                    && matches!(elems[0], OwnedTerm::Int(_) | OwnedTerm::BigInt(_)) =>
            {
                Some(elems[0].clone())
            }
            _ => None,
        }
    }
    path(term, map)
}

#[test]
fn maps_iterator_operations_match_otp_for_flatmaps_and_hamts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping map iterator differential test");
        return;
    };
    let source = "-module(vm_map_iter_diff).\n\
        -export([to_list/1,to_list_iter/1,to_list_ordered/1,to_list_reversed/1,\n\
                 next/1,next_unordered/1,iterator/1,iterator_unordered/1,\n\
                 iterator_reversed/1,iterator_custom/1,raw/1,raw_at/2,raw_iter/1,raw_iter_at/2,fold/1,\n\
                 fold_put/1,invalid/0,bad_mode/1,bad_path/1,bounds/0,churn/1]).\n\
        to_list(M) -> maps:to_list(M).\n\
        to_list_iter(M) -> maps:to_list(maps:iterator(M)).\n\
        to_list_ordered(M) -> maps:to_list(maps:iterator(M, ordered)).\n\
        to_list_reversed(M) -> maps:to_list(maps:iterator(M, reversed)).\n\
        next(M) -> case maps:next(maps:iterator(M, ordered)) of {K,V,_} -> {K,V}; none -> none end.\n\
        next_unordered(M) -> case maps:next(maps:iterator(M)) of {K,V,_} -> {K,V}; none -> none end.\n\
        iterator(M) -> maps:iterator(M, ordered).\n\
        iterator_unordered(M) -> maps:iterator(M).\n\
        iterator_reversed(M) -> maps:iterator(M, reversed).\n\
        iterator_custom(M) -> maps:iterator(M, fun(A,B) -> A > B end).\n\
        raw(M) -> erts_internal:map_next(0, M, []).\n\
        raw_at(M, Path) -> erts_internal:map_next(Path, M, []).\n\
        raw_iter(M) -> erts_internal:map_next(0, M, iterator).\n\
        raw_iter_at(M, Path) -> erts_internal:map_next(Path, M, iterator).\n\
        fold(M) -> maps:fold(fun(K, _V, A) -> [K | A] end, [], M).\n\
        fold_put(M) -> maps:fold(fun(K, V, A) -> A#{K => V} end, #{}, M).\n\
        invalid() -> try erts_internal:map_next(0, not_a_map, iterator) catch error:badarg -> badarg end.\n\
        bad_mode(M) -> try erts_internal:map_next(0, M, bad) catch error:badarg -> badarg end.\n\
        bad_path(M) -> try erts_internal:map_next(not_a_path, M, []) catch error:badarg -> badarg end.\n\
        churn(M) -> churn(M, 300, [], 0).\n\
        churn(_, 0, Acc, S) -> {length(Acc), S};\n\
        churn(M, N, Acc, S) ->\n\
            S1 = case erts_internal:map_next(0, M, iterator) of none -> S; {_,_,_} -> S + 1 end,\n\
            churn(M, N-1, erts_internal:map_next(0, M, Acc), S1).\n\
        bounds() ->\n\
            M = maps:from_list([{0,{0,v}},{1,{1,v}},{2,{2,v}}]),\n\
            Empty = maps:from_list([]),\n\
            {try erts_internal:map_next(4, M, []) catch error:badarg -> badarg end,\n\
             try erts_internal:map_next(-1, M, []) catch error:badarg -> badarg end,\n\
             try erts_internal:map_next(1, Empty, []) catch error:badarg -> badarg end,\n\
             erts_internal:map_next(0, Empty, []),\n\
             erts_internal:map_next(0, Empty, iterator),\n\
             erts_internal:map_next(3, M, []),\n\
             erts_internal:map_next(0, M, iterator)}.\n";
    let beam = reference
        .compile_named("vm_map_iter_diff", source, &[])
        .unwrap();
    reference.load("vm_map_iter_diff", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();

    for size in [0, 1, 8, 32, 33, 1_000, 20_000] {
        let input = map(size);
        let functions: &[&str] = if size == 20_000 {
            &[
                "to_list",
                "to_list_iter",
                "to_list_ordered",
                "raw",
                "raw_iter",
                "fold",
            ]
        } else if size == 3 {
            &[
                "to_list",
                "to_list_iter",
                "to_list_ordered",
                "to_list_reversed",
                "next",
                "next_unordered",
                "iterator",
                "iterator_unordered",
                "iterator_reversed",
                "iterator_custom",
                "raw",
                "raw_iter",
                "fold",
                "fold_put",
            ]
        } else {
            &[
                "to_list",
                "to_list_iter",
                "to_list_ordered",
                "to_list_reversed",
                "next",
                "next_unordered",
                "iterator",
                "iterator_unordered",
                "iterator_reversed",
                "iterator_custom",
                "raw",
                "raw_iter",
                "fold",
            ]
        };
        let churn: &[&str] = if size <= 32 { &["churn"] } else { &[] };
        let functions = functions.iter().chain(churn);
        for function in functions.copied() {
            let expected =
                reference.call("vm_map_iter_diff", function, std::slice::from_ref(&input));
            let mut heap = VecHeap::new();
            let term = from_owned(&input, &mut heap).unwrap();
            let actual = match vm.eval_scheduled("vm_map_iter_diff", function, &[term], 1) {
                Ok(outcome) => CallResult::Ok(outcome.term),
                Err(EvalError::Raised(raised)) => CallResult::Exception {
                    class: format!("{:?}", raised.class).to_lowercase(),
                    reason: raised.reason,
                    stack_top: Some(raised.stack),
                },
                Err(error) => CallResult::TransportError(error.to_string()),
            };
            compare(&expected, &actual, CompareMode::Exact)
                .unwrap_or_else(|diff| panic!("{function} on {size}-key map: {diff}"));
            assert!(matches!(expected, CallResult::Ok(_)));
        }

        for (function, next_path) in [
            (
                "raw_at",
                raw_continuation as fn(&CallResult, &OwnedTerm) -> Option<OwnedTerm>,
            ),
            ("raw_iter_at", iterator_continuation),
        ] {
            let mut path = OwnedTerm::Int(0);
            for _ in 0..2 {
                let args = [input.clone(), path.clone()];
                let expected = reference.call("vm_map_iter_diff", function, &args);
                let mut heap = VecHeap::new();
                let terms: Vec<_> = args
                    .iter()
                    .map(|arg| from_owned(arg, &mut heap).unwrap())
                    .collect();
                let actual = match vm.eval_scheduled("vm_map_iter_diff", function, &terms, 1) {
                    Ok(outcome) => CallResult::Ok(outcome.term),
                    Err(EvalError::Raised(raised)) => CallResult::Exception {
                        class: format!("{:?}", raised.class).to_lowercase(),
                        reason: raised.reason,
                        stack_top: Some(raised.stack),
                    },
                    Err(error) => CallResult::TransportError(error.to_string()),
                };
                compare(&expected, &actual, CompareMode::Exact).unwrap_or_else(|diff| {
                    panic!("{function} continuation at size {size}, path {path:?}: {diff}")
                });
                let Some(next) = next_path(&expected, &input) else {
                    break;
                };
                path = next;
            }
        }
    }

    let mut error_cases = vec![
        ("invalid", Vec::new()),
        ("bounds", Vec::new()),
        ("bad_mode", vec![map(3)]),
    ];
    for size in [3usize, 1_000] {
        error_cases.push(("bad_path", vec![map(size)]));
    }
    for (function, args) in error_cases {
        let expected = reference.call("vm_map_iter_diff", function, &args);
        let mut heap = VecHeap::new();
        let terms: Vec<_> = args
            .iter()
            .map(|arg| from_owned(arg, &mut heap).unwrap())
            .collect();
        let actual = match vm.eval_scheduled("vm_map_iter_diff", function, &terms, 1) {
            Ok(outcome) => CallResult::Ok(outcome.term),
            Err(EvalError::Raised(raised)) => CallResult::Exception {
                class: format!("{:?}", raised.class).to_lowercase(),
                reason: raised.reason,
                stack_top: Some(raised.stack),
            },
            Err(error) => CallResult::TransportError(error.to_string()),
        };
        compare(&expected, &actual, CompareMode::Exact)
            .unwrap_or_else(|diff| panic!("{function}: {diff}"));
    }
}

#[test]
fn maps_iterator_reductions_and_edge_cases_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping map iterator reductions differential test");
        return;
    };
    let source = "-module(vm_map_iter_reds_diff).\n\
        -export([run/0, worker/3]).\n\
        run() ->\n\
            M3 = maps:from_list([{I, I} || I <- lists:seq(1, 3)]),\n\
            M1000 = maps:from_list([{I, I} || I <- lists:seq(1, 1000)]),\n\
            M5000 = maps:from_list([{I, I} || I <- lists:seq(1, 5000)]),\n\
            [OrdKs | _] = maps:iterator(M1000, ordered),\n\
            {\n\
                call_worker(to_list_reds, M1000),\n\
                call_worker(iter_reds, M1000),\n\
                call_worker(ordered_reds, M1000),\n\
                call_worker(to_list_reds, M5000),\n\
                call_worker(hamt_list_chunks, M5000),\n\
                call_worker(hamt_iter_chunks, M5000),\n\
                call_worker(ordered_chunk, {OrdKs, M1000}),\n\
                try_op(fun() -> erts_internal:map_next(1, M3, iterator) end),\n\
                try_op(fun() -> erts_internal:map_next(3, M3, iterator) end),\n\
                try_op(fun() -> erts_internal:map_next(0, M3, [a | b]) end),\n\
                try_op(fun() -> erts_internal:map_next([], M3, []) end),\n\
                try_op(fun() -> erts_internal:map_next([], M3, iterator) end),\n\
                try_op(fun() -> erts_internal:map_next([], M1000, []) end),\n\
                try_op(fun() -> erts_internal:map_next([], M1000, iterator) end),\n\
                try_op(fun() -> erts_internal:map_next(-1, M1000, []) end),\n\
                try_op(fun() -> erts_internal:map_next(-1, M1000, iterator) end),\n\
                try_op(fun() -> erts_internal:map_next(-(1 bsl 70), M1000, []) end),\n\
                try_op(fun() -> erts_internal:map_next([1, 9999], M1000, iterator) end),\n\
                try_op(fun() -> erts_internal:map_next([1 | bad], M1000, iterator) end)\n\
            }.\n\
        try_op(F) -> try {ok, F()} catch C:R -> {C, R} end.\n\
        call_worker(Kind, Arg) ->\n\
            {Pid, Ref} = spawn_monitor(vm_map_iter_reds_diff, worker, [self(), Kind, Arg]),\n\
            receive\n\
                {res, Pid, Val} ->\n\
                    receive {'DOWN', Ref, process, Pid, normal} -> Val end\n\
            end.\n\
        worker(Parent, to_list_reds, M) ->\n\
            {reductions, R0} = process_info(self(), reductions),\n\
            L = maps:to_list(M),\n\
            {reductions, R1} = process_info(self(), reductions),\n\
            Parent ! {res, self(), {length(L), R1 - R0}};\n\
        worker(Parent, iter_reds, M) ->\n\
            {reductions, R0} = process_info(self(), reductions),\n\
            L = maps:to_list(maps:iterator(M)),\n\
            {reductions, R1} = process_info(self(), reductions),\n\
            Parent ! {res, self(), {length(L), R1 - R0}};\n\
        worker(Parent, ordered_reds, M) ->\n\
            {reductions, R0} = process_info(self(), reductions),\n\
            L = maps:to_list(maps:iterator(M, ordered)),\n\
            {reductions, R1} = process_info(self(), reductions),\n\
            Parent ! {res, self(), {length(L), R1 - R0}};\n\
        worker(Parent, hamt_list_chunks, M) ->\n\
            [P1, M | A1] = erts_internal:map_next(0, M, []),\n\
            [P2, M | A2] = erts_internal:map_next(P1, M, []),\n\
            Parent ! {res, self(), {length(A1), length(A2), P1, P2}};\n\
        worker(Parent, hamt_iter_chunks, M) ->\n\
            R1 = erts_internal:map_next(0, M, iterator),\n\
            {N1, [P1 | M]} = iter_chunk_len(R1, 0),\n\
            R2 = erts_internal:map_next(P1, M, iterator),\n\
            {N2, [P2 | M]} = iter_chunk_len(R2, 0),\n\
            Parent ! {res, self(), {N1, N2, P1, P2}};\n\
        worker(Parent, ordered_chunk, {Ks, M}) ->\n\
            R = erts_internal:map_next(Ks, M, iterator),\n\
            {N, [Rem | M]} = iter_chunk_len(R, 0),\n\
            Parent ! {res, self(), {N, length(Rem)}}.\n\
        iter_chunk_len({_, _, Next}, N) -> iter_chunk_len(Next, N + 1);\n\
        iter_chunk_len(Tail, N) -> {N, Tail}.\n";
    let beam = reference
        .compile_named("vm_map_iter_reds_diff", source, &[])
        .unwrap();
    reference.load("vm_map_iter_reds_diff", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let expected = reference.call("vm_map_iter_reds_diff", "run", &[]);
    let actual = match vm.eval_scheduled("vm_map_iter_reds_diff", "run", &[], 1) {
        Ok(outcome) => CallResult::Ok(outcome.term),
        Err(EvalError::Raised(raised)) => CallResult::Exception {
            class: format!("{:?}", raised.class).to_lowercase(),
            reason: raised.reason,
            stack_top: Some(raised.stack),
        },
        Err(error) => CallResult::TransportError(error.to_string()),
    };
    compare(&expected, &actual, CompareMode::Exact)
        .unwrap_or_else(|diff| panic!("map_next reductions/edge cases: {diff}"));
    assert!(matches!(expected, CallResult::Ok(_)));
}

/// A whole walk costs what it costs in OTP: for every way to walk, wherever in its time slice the
/// process starts.
#[test]
fn whole_walks_charge_as_otp() {
    let source = "-module(vm_map_walk_reds).\n\
        -export([run/0]).\n\
        ways() -> [fun(M) -> maps:fold(fun(_, _, A) -> A end, 0, M) end,\n\
                   fun(M) -> maps:fold(fun(_, _, A) -> A end, 0, maps:iterator(M)) end,\n\
                   fun(M) -> maps:foreach(fun(_, _) -> ok end, M) end,\n\
                   fun(M) -> maps:to_list(maps:iterator(M)) end,\n\
                   fun(M) -> next(maps:next(maps:iterator(M))) end,\n\
                   fun(M) -> [K || K := _ <- M] end,\n\
                   fun(M) -> [ok || _ := V <- M, V < 0] end,\n\
                   fun(M) -> [ok || _ := V <- maps:iterator(M), V < 0] end,\n\
                   fun(M) -> << <<1>> || _ := _ <- M >> end].\n\
        next({_, _, I}) -> next(maps:next(I));\n\
        next(none) -> ok.\n\
        run() -> [begin\n\
                      M = maps:from_list([{I, I} || I <- lists:seq(1, N)]),\n\
                      {N, [[reds(Way, M, Left) || Left <- [3990, 3000, 1500, 600, 300, 130, 20]] || Way <- ways()]}\n\
                  end || N <- [32, 33, 127, 128, 129, 130, 160, 161, 1000, 4000, 8191, 8192, 8193, 20000]].\n\
        %% On a heap that is never collected, since a collection costs reductions.\n\
        reds(Way, M, Left) ->\n\
            S = self(),\n\
            P = spawn_opt(fun() ->\n\
                receive go -> ok end,\n\
                erlang:yield(),\n\
                erlang:bump_reductions(3990 - Left),\n\
                {_, R0} = process_info(self(), reductions),\n\
                Way(M),\n\
                {_, R1} = process_info(self(), reductions),\n\
                S ! {self(), R1 - R0}\n\
            end, [link, {min_heap_size, 2000000}]),\n\
            P ! go,\n\
            receive {P, R} -> R end.\n";
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named("vm_map_walk_reds", source, &[])
        .unwrap();
    reference.load("vm_map_walk_reds", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let expected = reference.call("vm_map_walk_reds", "run", &[]);
    assert!(matches!(expected, CallResult::Ok(_)), "OTP: {expected:?}");
    let actual = vm
        .eval_scheduled("vm_map_walk_reds", "run", &[], 1)
        .unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

//! Reductions charged by BIFs that Arinsal over- or under-charged against erts OTP-29.1.1.
//!
//! Every case runs one BIF call in a process whose heap is large enough that no garbage
//! collection happens inside the window, and compares the reductions consumed by the call
//! (net of an empty fun call in the same process) and the number of times the process was
//! scheduled in against the reference `erl`.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const MODULE: &str = "reds_overcharge_test";

/// Allowed deviation per scheduled-in slice: the yield point of a trapping BIF is
/// reached a few instructions earlier or later depending on the call overhead.
const SLACK_PER_SLICE: i64 = 4;

/// A case: name, sizes, heap words per unit of size, input builder, call.
struct Case {
    name: &'static str,
    sizes: &'static [usize],
    heap_factor: usize,
    build: &'static str,
    call: &'static str,
    /// `{M, F, A}` call-traced in the measured process while the call runs.
    trace: Option<&'static str>,
    /// The trace pattern is global (export breakpoint) instead of local.
    global: bool,
    /// No slack: the reduction count is compared exactly.
    exact: bool,
}

const fn case(
    name: &'static str,
    sizes: &'static [usize],
    heap_factor: usize,
    build: &'static str,
    call: &'static str,
) -> Case {
    Case {
        name,
        sizes,
        heap_factor,
        build,
        call,
        trace: None,
        global: false,
        exact: false,
    }
}

const fn exact_case(
    name: &'static str,
    sizes: &'static [usize],
    heap_factor: usize,
    build: &'static str,
    call: &'static str,
) -> Case {
    Case {
        exact: true,
        ..case(name, sizes, heap_factor, build, call)
    }
}

const fn traced_case(
    name: &'static str,
    sizes: &'static [usize],
    heap_factor: usize,
    build: &'static str,
    call: &'static str,
    mfa: &'static str,
) -> Case {
    Case {
        name,
        sizes,
        heap_factor,
        build,
        call,
        trace: Some(mfa),
        global: false,
        exact: true,
    }
}

const fn traced_global_case(
    name: &'static str,
    sizes: &'static [usize],
    heap_factor: usize,
    build: &'static str,
    call: &'static str,
    mfa: &'static str,
) -> Case {
    Case {
        global: true,
        ..traced_case(name, sizes, heap_factor, build, call, mfa)
    }
}

const WORDS: &[usize] = &[1, 10, 100, 1_000, 10_000];
const ARITH_CASES: &[Case] = &[
    case("bignum_mul", WORDS, 1, "big(N)", "In * In"),
    case("bignum_mul_small", WORDS, 1, "big(N)", "In * 3"),
    case(
        "bignum_div_small",
        WORDS,
        1,
        "big(N)",
        "In div 12345678901234567",
    ),
    case(
        "bignum_div_big",
        WORDS,
        1,
        "{big(N), big(max(1, N div 2))}",
        "element(1, In) div element(2, In)",
    ),
    case(
        "bignum_rem_big",
        WORDS,
        1,
        "{big(N), big(max(1, N div 2))}",
        "element(1, In) rem element(2, In)",
    ),
    // erts_shift charges only the bignum it allocates (bump_reds_linear after big_lshift).
    case("bignum_bsl", WORDS, 1, "big(N)", "In bsl 100"),
    case("bignum_bsr", WORDS, 1, "big(N)", "In bsr 100"),
    case(
        "bignum_bsr_to_one_digit",
        WORDS,
        1,
        "{big(N), (N - 1) * 64}",
        "element(1, In) bsr element(2, In)",
    ),
    exact_case(
        "small_bsr_negative_count",
        &[1],
        1,
        "{-2, -2}",
        "element(1, In) bsr element(2, In)",
    ),
    exact_case(
        "small_bsl_to_bignum",
        &[1],
        1,
        "{-2, 70}",
        "element(1, In) bsl element(2, In)",
    ),
    exact_case(
        "small_bsr_bignum_count",
        &[1],
        1,
        "{2, 1 bsl 128}",
        "element(1, In) bsr element(2, In)",
    ),
    exact_case(
        "bignum_bsr_bignum_count",
        &[1],
        1,
        "{big(3), 1 bsl 128}",
        "element(1, In) bsr element(2, In)",
    ),
    exact_case(
        "small_bsr_system_limit",
        &[1],
        1,
        "{-(1 bsl 59), -(1 bsl 59)}",
        "try element(1, In) bsr element(2, In) catch error:system_limit -> limit end",
    ),
    exact_case(
        "small_bsl_bignum_system_limit",
        &[1],
        1,
        "{3, 1 bsl 128}",
        "try element(1, In) bsl element(2, In) catch error:system_limit -> limit end",
    ),
];

const STD: &[usize] = &[1, 1_000, 100_000, 1_000_000];
const IOLIST_CASES: &[Case] = &[
    case(
        "iolist_size_deep",
        STD,
        14,
        "deep(N)",
        "erlang:iolist_size(In)",
    ),
    case(
        "iolist_size_flat",
        STD,
        4,
        "flat(N)",
        "erlang:iolist_size(In)",
    ),
    case(
        "list_to_bitstring",
        STD,
        4,
        "flat(N)",
        "erlang:list_to_bitstring(In)",
    ),
    case(
        "list_to_bitstring_deep",
        STD,
        14,
        "deep(N)",
        "erlang:list_to_bitstring(In)",
    ),
];

const TO_100K: &[usize] = &[1, 1_000, 100_000];
const BIG_BIN: &[usize] = &[4_000_000];
const T2B_CASES: &[Case] = &[
    case("t2b_bin", STD, 1, "bytes(N)", "erlang:term_to_binary(In)"),
    case("t2b_ints", STD, 4, "seq(N)", "erlang:term_to_binary(In)"),
    case(
        "t2b_tuples",
        TO_100K,
        12,
        "tuples(N)",
        "erlang:term_to_binary(In)",
    ),
    case(
        "t2b_iovec_ints",
        TO_100K,
        4,
        "seq(N)",
        "erlang:term_to_iovec(In)",
    ),
    case(
        "t2b_bin_big",
        BIG_BIN,
        1,
        "bytes(N)",
        "erlang:term_to_binary(In)",
    ),
    case(
        "t2b_iovec_bin_big",
        BIG_BIN,
        1,
        "bytes(N)",
        "erlang:term_to_iovec(In)",
    ),
    case(
        "external_size_bin",
        STD,
        1,
        "bytes(N)",
        "erlang:external_size(In)",
    ),
    case(
        "external_size_ints",
        STD,
        4,
        "seq(N)",
        "erlang:external_size(In)",
    ),
];

const MATCHING_CASES: &[Case] = &[
    case(
        "binary_match_1",
        STD,
        1,
        "bytes(N)",
        "binary:match(In, <<250>>)",
    ),
    case(
        "binary_match_multi",
        STD,
        1,
        "bytes(N)",
        "binary:match(In, <<250, 251, 252>>)",
    ),
    case(
        "binary_match_longer_than_a_block",
        STD,
        1,
        "bytes(N)",
        "binary:match(In, binary:copy(<<250, 251, 252>>, 11))",
    ),
    case(
        "binary_match_list",
        STD,
        1,
        "bytes(N)",
        "binary:match(In, [<<250, 251>>, <<249>>])",
    ),
    case(
        "binary_matches_1",
        STD,
        12,
        "bytes(N)",
        "binary:matches(In, <<7>>)",
    ),
    case(
        "binary_split_all",
        STD,
        12,
        "bytes(N)",
        "binary:split(In, <<7>>, [global])",
    ),
];

const SMALL: &[usize] = &[2, 3, 8, 16, 100];
const ETS_CASES: &[Case] = &[
    case(
        "ets_insert_set",
        TO_100K,
        6,
        "{ets:new(t, [set]), kv(N)}",
        "ets:insert(element(1, In), element(2, In))",
    ),
    case(
        "ets_insert_small",
        SMALL,
        6,
        "{ets:new(t, [set]), kv(N)}",
        "ets:insert(element(1, In), element(2, In))",
    ),
    case(
        "ets_insert_ordered",
        TO_100K,
        6,
        "{ets:new(t, [ordered_set]), kv(N)}",
        "ets:insert(element(1, In), element(2, In))",
    ),
    case(
        "ets_insert_bag",
        TO_100K,
        6,
        "{ets:new(t, [bag]), kv(N)}",
        "ets:insert(element(1, In), element(2, In))",
    ),
];

const LISTS: &[usize] = &[1, 1_000, 100_000, 400_000];
/// erl_bif_lists.c: short, long (trapping) and improper lists.
const LIST_CASES: &[Case] = &[
    case("reverse", LISTS, 4, "seq(N)", "lists:reverse(In, [])"),
    case(
        "reverse_improper",
        LISTS,
        6,
        "improper(N)",
        "catch lists:reverse(In, [])",
    ),
    case("member_miss", LISTS, 4, "seq(N)", "lists:member(0, In)"),
    case(
        "member_boxed_miss",
        LISTS,
        4,
        "seq(N)",
        "lists:member({0}, In)",
    ),
    case(
        "member_improper",
        LISTS,
        6,
        "improper(N)",
        "catch lists:member(0, In)",
    ),
    case("keyfind_miss", LISTS, 6, "kv(N)", "lists:keyfind(0, 1, In)"),
    case(
        "keyfind_float",
        LISTS,
        6,
        "kv(N)",
        "lists:keyfind(0.0, 1, In)",
    ),
    case(
        "keymember_miss",
        LISTS,
        6,
        "kv(N)",
        "lists:keymember(0, 2, In)",
    ),
    case(
        "keysearch_last",
        LISTS,
        6,
        "{kv(N), N}",
        "lists:keysearch(element(2, In), 1, element(1, In))",
    ),
    case(
        "keyfind_improper",
        LISTS,
        8,
        "kv(N) ++ x",
        "catch lists:keyfind(0, 1, In)",
    ),
    case("plusplus", LISTS, 6, "seq(N)", "In ++ [x]"),
    case("plusplus_nil", LISTS, 4, "seq(N)", "In ++ []"),
    case("append", LISTS, 6, "seq(N)", "erlang:append(In, [x])"),
    case(
        "plusplus_improper",
        LISTS,
        8,
        "improper(N)",
        "catch In ++ [x]",
    ),
    case(
        "minusminus_short_rhs",
        LISTS,
        6,
        "seq(N)",
        "In -- [1, 2, 3]",
    ),
    case(
        "minusminus_short_lhs",
        LISTS,
        6,
        "{[1, 2, 3], seq(N)}",
        "element(1, In) -- element(2, In)",
    ),
    case(
        "minusminus_set",
        LISTS,
        12,
        "{seq(N), lists:reverse(seq(N))}",
        "element(1, In) -- element(2, In)",
    ),
    case(
        "subtract_set",
        LISTS,
        12,
        "{seq(N), seq(N div 2)}",
        "erlang:subtract(element(1, In), element(2, In))",
    ),
    case(
        "minusminus_improper",
        LISTS,
        8,
        "{improper(N), [1]}",
        "catch element(1, In) -- element(2, In)",
    ),
];

const MAPS: &[usize] = &[1, 32, 33, 1_000, 100_000];
/// Above 128 keys, `erts_qsort` seeds its pivot from scheduler-local random state (up to 128 the
/// seed is fixed and only addresses vary), so constructor charges vary between runs of OTP: it is
/// sampled, and Arinsal must charge no more than the lowest sample.
const MAP_BUILD_SIZES: &[usize] = &[1, 32, 33, 1_000, 100_000];
const MAP_BUILD_REFERENCE_SAMPLES: usize = 20;
/// erl_map.c: the YCF-yielding constructors and projections, flat and hashmap.
const MAP_CASES: &[Case] = &[
    case(
        "from_list",
        MAP_BUILD_SIZES,
        10,
        "kv(N)",
        "maps:from_list(In)",
    ),
    case(
        "from_keys",
        MAP_BUILD_SIZES,
        8,
        "seq(N)",
        "maps:from_keys(In, v)",
    ),
    // Ten copies of every key: equal hashes take the region, duplicate-key and last-wins loops
    // of hashmap_from_unsorted_array (nested loops, 2 and 4 units per iteration).
    case(
        "from_list_dups",
        &[1_000, 100_000],
        10,
        "dupkv(N)",
        "maps:from_list(In)",
    ),
    case(
        "from_keys_dups",
        &[1_000, 100_000],
        8,
        "dupkeys(N)",
        "maps:from_keys(In, v)",
    ),
    // The first N keys, in trie order, of a 300000-key map: consecutive in hash order, so they
    // share their first two HAMT levels and the chunked builder runs the deep-prefix loops
    // (d < dn, collision nodes) from the start.
    case(
        "from_list_prefix",
        &[1_000],
        10,
        "prefixkv(N)",
        "maps:from_list(In)",
    ),
    case(
        "from_keys_prefix",
        &[1_000],
        8,
        "prefixkeys(N)",
        "maps:from_keys(In, v)",
    ),
    case(
        "from_list_badarg",
        MAPS,
        10,
        "kv(N) ++ [x]",
        "catch maps:from_list(In)",
    ),
    case(
        "keys",
        MAPS,
        8,
        "maps:from_keys(seq(N), v)",
        "maps:keys(In)",
    ),
    case(
        "values",
        MAPS,
        8,
        "maps:from_keys(seq(N), v)",
        "maps:values(In)",
    ),
    case("keys_badmap", &[1], 4, "seq(N)", "catch maps:keys(In)"),
];

const ONE: &[usize] = &[1];
const SELECT: &[usize] = &[1, 10_000, 100_000];
/// Long trap chains: a trap export that ran its own trap at once would recurse per slice.
const CHAIN: &[usize] = &[1, 100_000, 1_000_000];
/// bif.h BIF_TRAP*: every trap is a context switch (instr_bif.cpp, context_switch_simplified),
/// and `beam_bif_export_trap` calls the trap export on schedule-in, whichever way the trapping
/// BIF was reached (static call, apply, call trace) and whether the export is a BIF that traps
/// again or an Erlang function.
const TRAP_CASES: &[Case] = &[
    case(
        "demonitor_flush",
        ONE,
        4,
        "make_ref()",
        "erlang:demonitor(In, [flush])",
    ),
    case(
        "demonitor_flush_apply",
        ONE,
        4,
        "{erlang, make_ref()}",
        "apply(element(1, In), demonitor, [element(2, In), [flush]])",
    ),
    traced_case(
        "demonitor_flush_traced",
        ONE,
        4,
        "make_ref()",
        "erlang:demonitor(In, [flush])",
        "{erlang, demonitor, 2}",
    ),
    case(
        "reverse_apply",
        CHAIN,
        4,
        "{lists, seq(N)}",
        "apply(element(1, In), reverse, [element(2, In), []])",
    ),
    traced_case(
        "reverse_traced",
        CHAIN,
        4,
        "seq(N)",
        "lists:reverse(In, [])",
        "{lists, reverse, 2}",
    ),
    case(
        "re_run_global",
        STD,
        8,
        "begin {match, _} = re:run(<<7>>, <<7>>, [global]), bytes(N) end",
        "re:run(In, <<7>>, [global])",
    ),
    case(
        "re_run_global_apply",
        STD,
        8,
        "begin {match, _} = re:run(<<7>>, <<7>>, [global]), {re, bytes(N)} end",
        "apply(element(1, In), run, [element(2, In), <<7>>, [global]])",
    ),
    traced_case(
        "re_run_global_traced",
        STD,
        8,
        "begin {match, _} = re:run(<<7>>, <<7>>, [global]), bytes(N) end",
        "re:run(In, <<7>>, [global])",
        "{re, run, 3}",
    ),
    traced_case(
        "demonitor_flush_apply_traced",
        ONE,
        4,
        "{erlang, make_ref()}",
        "apply(element(1, In), demonitor, [element(2, In), [flush]])",
        "{erlang, demonitor, 2}",
    ),
    case(
        "ets_select_hash",
        SELECT,
        12,
        "begin T = ets:new(t, [set]), true = ets:insert(T, kv(N)), T end",
        "ets:select(In, [{'_', [], ['$_']}])",
    ),
    case(
        "ets_select_hash_apply",
        CHAIN,
        12,
        "begin T = ets:new(t, [set]), true = ets:insert(T, kv(N)), {ets, T} end",
        "apply(element(1, In), select, [element(2, In), [{'_', [], ['$_']}]])",
    ),
    case(
        "ets_select_ordered",
        SELECT,
        12,
        "begin T = ets:new(t, [ordered_set]), true = ets:insert(T, kv(N)), T end",
        "ets:select(In, [{'_', [], ['$_']}])",
    ),
    traced_case(
        "ets_select_hash_traced",
        SELECT,
        12,
        "begin T = ets:new(t, [set]), true = ets:insert(T, kv(N)), T end",
        "ets:select(In, [{'_', [], ['$_']}])",
        "{ets, select, 2}",
    ),
];

/// Calls that enter an Erlang function from the scheduler's own call paths (`call_fun`,
/// export breakpoints, dynamic imports): the callee's `i_test_yield` is the call's only debit.
const CALL_CASES: &[Case] = &[
    exact_case("fun_apply", ONE, 4, "1", "apply(fun(X) -> X end, [In])"),
    exact_case(
        "fun_value_apply",
        ONE,
        4,
        "fun(X) -> X end",
        "apply(In, [1])",
    ),
    exact_case(
        "closure_fun_apply",
        ONE,
        4,
        "captured_fun(N)",
        "apply(In, [1])",
    ),
    traced_case(
        "fun_value_apply_traced",
        ONE,
        4,
        "fun(X) -> X end",
        "apply(In, [1])",
        "{erlang, apply, 2}",
    ),
    traced_global_case(
        "fun_value_apply_global_trace",
        ONE,
        4,
        "fun(X) -> X end",
        "apply(In, [1])",
        "{erlang, apply, 2}",
    ),
    exact_case(
        "spawned_fun_apply",
        ONE,
        4,
        "fun(X) -> X end",
        "erlang:apply(In, [1])",
    ),
    traced_case(
        "fun_apply_traced",
        ONE,
        4,
        "1",
        "apply(fun(X) -> X end, [In])",
        "{erlang, apply, 2}",
    ),
    traced_global_case(
        "fun_apply_global_trace",
        ONE,
        4,
        "1",
        "apply(fun(X) -> X end, [In])",
        "{erlang, apply, 2}",
    ),
    traced_case(
        "apply3_traced",
        ONE,
        4,
        "1",
        "apply(reds_overcharge_test, traced_target, [In])",
        "{erlang, apply, 3}",
    ),
    exact_case("lazy_import_call", ONE, 4, "1", "ordsets:new()"),
    exact_case("lazy_import_call2", ONE, 4, "1", "queue:new()"),
    exact_case("lazy_import_apply", ONE, 4, "1", "apply(gb_sets, new, [])"),
    exact_case("lazy_import_fun", ONE, 4, "1", "(fun sets:new/0)()"),
    exact_case(
        "export_fun_apply",
        ONE,
        4,
        "1",
        "apply(fun reds_overcharge_test:traced_target/1, [In])",
    ),
    exact_case(
        "export_fun_call",
        ONE,
        4,
        "1",
        "(fun reds_overcharge_test:traced_target/1)(In)",
    ),
    exact_case(
        "remote_call",
        ONE,
        4,
        "1",
        "reds_overcharge_test:traced_target(In)",
    ),
    traced_case(
        "remote_call_local_trace",
        ONE,
        4,
        "1",
        "reds_overcharge_test:traced_target(In)",
        "{reds_overcharge_test, traced_target, 1}",
    ),
    traced_global_case(
        "remote_call_global_trace",
        ONE,
        4,
        "1",
        "reds_overcharge_test:traced_target(In)",
        "{reds_overcharge_test, traced_target, 1}",
    ),
    traced_global_case(
        "apply3_global_trace",
        ONE,
        4,
        "1",
        "apply(reds_overcharge_test, traced_target, [In])",
        "{reds_overcharge_test, traced_target, 1}",
    ),
    traced_global_case(
        "export_fun_global_trace",
        ONE,
        4,
        "1",
        "(fun reds_overcharge_test:traced_target/1)(In)",
        "{reds_overcharge_test, traced_target, 1}",
    ),
    traced_global_case(
        "export_fun_apply_global_trace",
        ONE,
        4,
        "1",
        "apply(fun reds_overcharge_test:traced_target/1, [In])",
        "{reds_overcharge_test, traced_target, 1}",
    ),
];

fn function_name(case: &Case, size: usize) -> String {
    format!("{}_{size}", case.name)
}

fn source(cases: &[Case]) -> String {
    let mut exports = Vec::new();
    let mut bodies = String::new();
    for case in cases {
        for &size in case.sizes {
            let function = function_name(case, size);
            exports.push(format!("{function}/0"));
            let words = case.heap_factor * size + 100_000;
            let (measure, trace) = match case.trace {
                Some(mfa) => (
                    "measure_traced",
                    format!(
                        ", {mfa}, [{}]",
                        if case.global { "global" } else { "local" }
                    ),
                ),
                None => ("measure", String::new()),
            };
            bodies.push_str(&format!(
                "{function}() ->\n    {measure}({size}, {words}, fun(N) -> {} end, fun(In) -> {} end{trace}).\n\n",
                case.build, case.call
            ));
        }
    }
    format!(
        r#"-module({MODULE}).
-export([{exports}, traced_target/1, prepare_prefixkeys/0, cleanup_prefixkeys/0,
         prepare_callees/0]).

traced_target(X) -> X.

seq(N) -> lists:seq(1, N).

captured_fun(N) -> K = N, fun(X) -> X + K end.

improper(N) -> lists:foldl(fun(I, Acc) -> [I | Acc] end, tail, lists:seq(1, N)).

flat(N) -> [I rem 256 || I <- lists:seq(1, N)].

bytes(N) -> list_to_binary([I rem 200 || I <- lists:seq(1, N)]).

kv(N) -> [{{I, I}} || I <- lists:seq(1, N)].

dupkeys(N) -> [I rem (N div 10) || I <- lists:seq(1, N)].

dupkv(N) -> [{{K, I}} || {{K, I}} <- lists:zip(dupkeys(N), lists:seq(1, N))].

% The lazy_import_* cases call into these modules: a call into a module that is not loaded
% goes through the error handler and the code server, which the measurement would count.
% Both nodes load them before measuring, so the cases compare the same loaded-module state.
prepare_callees() ->
    [{{module, M}} = code:ensure_loaded(M) || M <- [ordsets, queue, gb_sets, sets]],
    ok.

prepare_prefixkeys() ->
    persistent_term:put({{reds_overcharge_test, prefixkeys}},
        lists:sublist(maps:keys(maps:from_keys(lists:seq(1, 300000), v)), 1000)).

cleanup_prefixkeys() ->
    persistent_term:erase({{reds_overcharge_test, prefixkeys}}).

prefixkeys(N) ->
    lists:sublist(persistent_term:get({{reds_overcharge_test, prefixkeys}}), N).

prefixkv(N) -> [{{K, K}} || K <- prefixkeys(N)].

tuples(N) -> [{{I, foo, "ab", <<"x">>}} || I <- lists:seq(1, N)].

deep(N) -> [[I rem 200, <<"ab">>, [I rem 100]] || I <- lists:seq(1, N)].

big(N) -> (1 bsl (N * 64)) - 1.

{bodies}
measure(N, Words, Build, Run) ->
    measure(N, Words, Build, Run, [running]).

measure_traced(N, Words, Build, Run, MFA, Kind) ->
    erlang:trace_pattern(MFA, true, Kind),
    % A failed case must not leave its pattern on for the cases after it.
    try measure(N, Words, Build, Run, [running, call])
    after erlang:trace_pattern(MFA, false, Kind)
    end.

measure(N, Words, Build, Run, Flags) ->
    Parent = self(),
    Pid = spawn_opt(fun() ->
        In = Build(N),
        Empty = fun(_) -> ok end,
        _ = baseline(Empty, In),
        Base = baseline(Empty, In),
        Parent ! ready,
        receive go -> ok end,
        erlang:yield(),
        {{reductions, R0}} = process_info(self(), reductions),
        _ = Run(In),
        {{reductions, R1}} = process_info(self(), reductions),
        {{garbage_collection, GC}} = process_info(self(), garbage_collection),
        Parent ! {{measured, R1 - R0 - Base, proplists:get_value(minor_gcs, GC)}}
    end, [{{min_heap_size, Words}}, {{min_bin_vheap_size, Words}}]),
    1 = erlang:trace(Pid, true, [{{tracer, Parent}}, procs | Flags]),
    receive ready -> ok after 60000 -> exit(no_ready) end,
    % `go` must find the process blocked in its receive: a message that is already queued
    % when the receive runs wakes nothing, and the missing schedule-in changes the count.
    await_waiting(Pid),
    drain(Pid),
    Pid ! go,
    receive
        {{measured, Reds, Gcs}} -> {{Reds, schedule_ins(Pid, 0), Gcs}}
    after 60000 -> timeout
    end.

await_waiting(Pid) ->
    case process_info(Pid, status) of
        {{status, waiting}} -> ok;
        _ -> erlang:yield(), await_waiting(Pid)
    end.

baseline(Fun, In) ->
    {{reductions, B0}} = process_info(self(), reductions),
    _ = Fun(In),
    {{reductions, B1}} = process_info(self(), reductions),
    B1 - B0.

% erts erl_bif_trace.c:3900 uses this marker to fence prior trace delivery.
drain(Pid) ->
    Ref = erlang:trace_delivered(Pid),
    drain(Pid, Ref).

drain(Pid, Ref) ->
    receive
        {{trace, Pid, _, _}} -> drain(Pid, Ref);
        {{trace_delivered, Pid, Ref}} -> ok
    end.

% Count the schedule-ins up to the exit event of the process. `trace_delivered` does not
% bound them: a trace message whose send found the tracer's queue locked waits in the
% tracee's own trace queue (erl_nif.c, enif_send) until the tracee flushes it, which the
% `trace_delivered` reply can overtake. The exit event goes through that same queue.
schedule_ins(Pid, Count) ->
    receive
        {{trace, Pid, in, _}} -> schedule_ins(Pid, Count + 1);
        {{trace, Pid, exit, _}} -> Count;
        {{trace, Pid, _, _}} -> schedule_ins(Pid, Count)
    after 60000 -> exit(no_exit_event)
    end.
"#,
        exports = exports.join(", ")
    )
}

fn measured(term: &OwnedTerm) -> (i64, i64, i64) {
    let OwnedTerm::Tuple(elems) = term else {
        panic!("probe did not return a tuple: {term:?}");
    };
    let (OwnedTerm::Int(reds), OwnedTerm::Int(ins), OwnedTerm::Int(gcs)) =
        (&elems[0], &elems[1], &elems[2])
    else {
        panic!("probe returned {term:?}");
    };
    (*reds, *ins, *gcs)
}

/// min / median / max of one measured quantity over the samples of a case.
#[derive(Clone, Copy)]
struct Range {
    min: i64,
    median: i64,
    max: i64,
}

impl Range {
    fn of(mut values: Vec<i64>) -> Self {
        values.sort_unstable();
        Self {
            min: values[0],
            median: values[values.len() / 2],
            max: values[values.len() - 1],
        }
    }
}

impl std::fmt::Display for Range {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}..={} (median {})", self.min, self.max, self.median)
    }
}

struct Spread {
    reds: Range,
    ins: Range,
}

impl Spread {
    fn of(samples: &[(i64, i64, i64)]) -> Self {
        Self {
            reds: Range::of(samples.iter().map(|s| s.0).collect()),
            ins: Range::of(samples.iter().map(|s| s.1).collect()),
        }
    }
}

fn check(cases: &[Case]) {
    check_with(cases, &[]);
}

/// [`check`] against a reference node started with `erl_args`.
fn check_with(cases: &[Case], erl_args: &[&str]) {
    // `+S N` is for both nodes: the Arinsal node reads it from `request_eval_plus_s` when it
    // boots (`common::node`), so it must be recorded before the first `node()` call. Otherwise
    // the slices run on every CPU while the reference runs on one, and trace delivery and
    // slice budgets vary with the load.
    if let Some(schedulers) = erl_args
        .windows(2)
        .find(|pair| pair[0] == "+S")
        .and_then(|pair| pair[1].parse().ok())
    {
        crate::common::Vm::request_eval_plus_s(schedulers);
    }
    let reference =
        RefErl::start_with_erl_args(erl_args).expect("OTP 29.1.1 is required for this test");
    let source = arinsal_difftest::scale_hang_limits(&source(cases));
    let beam = reference.compile_named(MODULE, &source, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let mut vm = crate::common::node();
    // The node is shared by every test of this binary, each loading its own `MODULE`.
    crate::common::load_fresh(&mut vm, &beam);
    let CallResult::Ok(_) = reference.call(MODULE, "prepare_callees", &[]) else {
        panic!("OTP callee setup failed");
    };
    vm.eval_scheduled(MODULE, "prepare_callees", &[], 1)
        .expect("Arinsal callee setup failed");
    let filter = std::env::var("REDS_CASES").ok();
    let prefixkeys_ready = cases
        .iter()
        .any(|case| matches!(case.name, "from_list_prefix" | "from_keys_prefix"))
        && filter.as_deref().is_none_or(|filter| {
            filter
                .split(',')
                .any(|case| matches!(case, "from_list_prefix" | "from_keys_prefix"))
        });
    if prefixkeys_ready {
        let CallResult::Ok(_) = reference.call(MODULE, "prepare_prefixkeys", &[]) else {
            panic!("OTP prefix key setup failed");
        };
        vm.eval_scheduled(MODULE, "prepare_prefixkeys", &[], 1)
            .expect("Arinsal prefix key setup failed");
    }

    let mut failures = Vec::new();
    for case in cases {
        for &size in case.sizes {
            if filter
                .as_deref()
                .is_some_and(|f| !f.split(',').any(|c| c == case.name))
            {
                continue;
            }
            let function = function_name(case, size);
            let places_records = size > 32
                && matches!(
                    case.name,
                    "from_list"
                        | "from_keys"
                        | "from_list_dups"
                        | "from_keys_dups"
                        | "from_list_prefix"
                        | "from_keys_prefix"
                );
            // OTP draws the pivot of its quicksort at random.
            let sample_count = if places_records {
                MAP_BUILD_REFERENCE_SAMPLES
            } else {
                1
            };
            let mut expected_samples = Vec::with_capacity(sample_count);
            let mut actual_samples = Vec::with_capacity(sample_count);
            for _ in 0..sample_count {
                let reply = reference.call(MODULE, &function, &[]);
                let CallResult::Ok(expected) = reply else {
                    panic!("OTP {function} failed: {reply:?}");
                };
                expected_samples.push(measured(&expected));
                let actual = vm
                    .eval_scheduled_reductions(MODULE, &function, &[], 1, 4_000)
                    .unwrap();
                actual_samples.push(measured(&actual.term));
            }
            let expected = Spread::of(&expected_samples);
            let actual = Spread::of(&actual_samples);
            eprintln!(
                "{function}: erl reds {} ins {} gcs {}; arinsal reds {} ins {} gcs {}",
                expected.reds,
                expected.ins,
                expected_samples[0].2,
                actual.reds,
                actual.ins,
                actual_samples[0].2
            );
            let passed = if places_records {
                // The records of a large map are placed by their hash, not compared until they
                // are sorted (docs/runtime/map-building.md): less work, fewer reductions. The
                // two loops over the list stay, with 40 turns for one reduction.
                let loops = 2 * size as i64 / 40;
                actual.reds.max <= expected.reds.min
                    && actual.ins.max <= expected.ins.min
                    && actual.reds.min >= loops
            } else {
                // A call-traced case has no slack: its reduction count is exact.
                let tolerance = if case.exact {
                    0
                } else {
                    SLACK_PER_SLICE * expected.ins.max
                };
                let at_most = crate::common::iodata_reductions::at_most_otp(case.name);
                // `receive ... after 0` of a flush that finds an empty queue: 4 reductions in
                // OTP, none here (docs/runtime/direct-signals.md).
                let empty_looks = i64::from(case.name.starts_with("demonitor_flush"));
                let otp = expected.reds.min - 4 * empty_looks;
                let lowest = if at_most { 0 } else { otp - tolerance };
                (expected.ins.min == actual.ins.min || at_most && actual.ins.min < expected.ins.min)
                    && (lowest..=otp + tolerance).contains(&actual.reds.min)
            };
            if !passed {
                failures.push(format!(
                    "{function}: erl reds {} ins {}, arinsal reds {} ins {}",
                    expected.reds, expected.ins, actual.reds, actual.ins
                ));
            }
        }
    }
    if prefixkeys_ready {
        let CallResult::Ok(_) = reference.call(MODULE, "cleanup_prefixkeys", &[]) else {
            panic!("OTP prefix key cleanup failed");
        };
        vm.eval_scheduled(MODULE, "cleanup_prefixkeys", &[], 1)
            .expect("Arinsal prefix key cleanup failed");
    }
    assert_eq!(Vec::<String>::new(), failures);
}

#[test]
fn arith_bifs_charge_like_otp() {
    check(ARITH_CASES);
}

#[test]
fn iolist_bifs_charge_like_otp() {
    check(IOLIST_CASES);
}

#[test]
fn t2b_bifs_charge_like_otp() {
    check(T2B_CASES);
}

#[test]
fn matching_bifs_charge_like_otp() {
    check(MATCHING_CASES);
}

// The trapping list BIFs yield on the reductions left in the slice; with one scheduler on both
// sides the slices start at the same budget.
#[test]
fn list_bifs_charge_like_otp() {
    check_with(LIST_CASES, &["+S", "1"]);
}

// The YCF driver sizes each slice from the reductions left, as the list BIFs do.
#[test]
fn map_bifs_charge_like_otp() {
    check_with(MAP_CASES, &["+S", "1"]);
}

// Each BIF_TRAP schedules the process out once, on every path to the trapping BIF.
#[test]
fn bif_traps_schedule_out_like_otp() {
    check_with(TRAP_CASES, &["+S", "1"]);
}

// Each call enters the callee once; the callee's own prologue takes the reduction.
#[test]
fn erlang_calls_charge_like_otp() {
    check_with(CALL_CASES, &["+S", "1"]);
}

#[test]
fn ets_bifs_charge_like_otp() {
    check(ETS_CASES);
}

#[test]
fn list_to_bitstring_values_match_otp_across_yields() {
    use arinsal_difftest::{CompareMode, compare};
    let source = r#"-module(reds_l2b_values).
-export([small/0, odd/0, large/0, tail/0, bad_unit/0, size/0]).

small() -> erlang:list_to_bitstring([1, <<2:3>>, [<<7:5>>, 255, <<1, 2, 3>>], <<5:7>>, 9, <<1:1>>]).

odd() -> erlang:list_to_bitstring([[<<I:3>> || I <- lists:seq(0, 7)], <<1:1>>, [[<<1, 2>>], 3, <<3:2>>]]).

large() ->
    L = [[I rem 256, <<(I rem 7):3>>, [<<I:5>>, <<1, 2, 3, 4, 5>>]] || I <- lists:seq(1, 60000)],
    B = erlang:list_to_bitstring([L, <<1:1>>]),
    {bit_size(B), erlang:phash2(B), B}.

tail() -> erlang:list_to_bitstring([1, 2 | <<3:5>>]).

bad_unit() ->
    try erlang:list_to_binary([1, <<1:3>>]) catch error:badarg -> badarg end.

size() ->
    {element(1, catch erlang:iolist_size([[1, <<1:3>>]])), element(1, catch erlang:iolist_size([1 | 2])),
     erlang:iolist_size([<<1, 2>>, 3 | <<4>>]),
     erlang:iolist_size([[I rem 256, <<I>>] || I <- lists:seq(1, 70000)])}.
"#;
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference
        .compile_named("reds_l2b_values", source, &[])
        .unwrap();
    reference.load("reds_l2b_values", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in ["small", "odd", "large", "tail", "bad_unit", "size"] {
        let expected = reference.call("reds_l2b_values", function, &[]);
        let actual = vm
            .eval_scheduled("reds_l2b_values", function, &[], 1)
            .unwrap_or_else(|error| panic!("{function}: {}", &format!("{error:?}")[..200]));
        compare(&CallResult::Ok(actual.term), &expected, CompareMode::Exact)
            .unwrap_or_else(|error| panic!("{function}: {error:?}"));
    }
}

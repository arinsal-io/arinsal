//! `erts_debug:size_shared/1`, `erts_debug:copy_shared/2` and the persistent_term copy of terms
//! with shared subterms, against OTP 29.1.1.

use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"
-module(shared_copy_differential).
-export([sizes/0, copies/0, literal_copies/0, persistent/0]).

terms() ->
    L = lists:seq(1, 10),
    T = {a, L},
    B = list_to_binary(lists:seq(0, 199)),
    Sub = binary:part(B, 3, 50),
    Heap = <<1, 2, 3>>,
    M = #{k => T, l => L},
    Big = maps:from_list([{I, T} || I <- lists:seq(1, 40)]),
    F = fun() -> {T, L} end,
    [L, {L, L}, [L | L], [T | T], [{x} | 1], [[1] | {x}], {T, T, [T, T]},
     {B, B, Sub, Sub}, {Heap, Heap}, M, {M, M}, Big, {Big, Big}, F, {F, F, T},
     {1.5, 1.5, 1 bsl 100, 1 bsl 100},
     lists:duplicate(100, T),
     [[I | T] || I <- lists:seq(1, 600)],
     [{T, I} || I <- lists:seq(1, 600)]].

%% Sizes only: references, pids and binaries differ between nodes, their sizes do not.
sizes() ->
    [{erts_debug:size_shared(X), erts_debug:flat_size(X)} || X <- terms()].

copies() ->
    [begin
         C = erts_debug:copy_shared(X, false),
         {C =:= X, erts_debug:size_shared(C), erts_debug:flat_size(C)}
     end || X <- terms()].

lit() -> {[1, 2, 3], {lit, [1, 2, 3]}, <<"literal">>}.

literal_copies() ->
    X = {lit(), lit(), [lit() | lit()]},
    [begin
         C = erts_debug:copy_shared(X, CopyLiterals),
         {C =:= X, erts_debug:size_shared(C), erts_debug:flat_size(C)}
     end || CopyLiterals <- [false, true]].

%% persistent_term keeps the sharing of a stored term, and copies its literals.
persistent() ->
    [begin
         Key = {shared_copy_differential, I},
         #{memory := Before} = persistent_term:info(),
         ok = persistent_term:put(Key, X),
         #{memory := After} = persistent_term:info(),
         true = persistent_term:get(Key) =:= X,
         true = persistent_term:erase(Key),
         After - Before
     end || {I, X} <- lists:enumerate([lit(), {lit(), lit()} | terms()])].
"#;

#[test]
fn shared_copies_and_sizes_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let module = "shared_copy_differential";
    let beam = reference
        .compile_named(module, SOURCE, &[])
        .expect("compile fixture");
    reference.load(module, &beam).expect("load reference");
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load VM fixture");
    for function in ["sizes", "copies", "literal_copies", "persistent"] {
        let expected = reference.call(module, function, &[]);
        assert!(
            matches!(expected, CallResult::Ok(_)),
            "{function} on erl: {expected:?}"
        );
        let actual = vm
            .eval_scheduled(module, function, &[], 1)
            .unwrap_or_else(|error| panic!("{function}: {error}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
    }
}

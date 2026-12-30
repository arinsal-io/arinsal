//! Terms that are no characters among the elements of character data. `utf8_need` tells two kinds
//! apart: a bignum is an integer out of range, which gives `{error, Done, Rest}`, and any other
//! term is `badarg`.
use arinsal_difftest::{CallOptions, CallResult, RefErl, timeout_scale};

const SOURCE: &str = r#"
-module(unicode_elements_differential).
-export([run/0]).
run() ->
    Big = 1 bsl 70,
    Terms = [Big, -Big, 1 bsl 200, (1 bsl 59), -(1 bsl 59) - 1, (1 bsl 59) - 1, -1, 16#110000, 16#D800,
             1.0, k1, make_ref(), atomics:new(1, []), self(), hd(erlang:ports()), fun() -> Big end,
             fun lists:map/2, {}, {Big}, #{}, #{Big => Big}, <<1:3>>, <<255>>, <<195>>, binary:copy(<<255>>, 200)],
    Functions = [{F, Args} || F <- [characters_to_list, characters_to_binary],
                              Args <- [[], [utf8], [latin1], [utf16]]]
        ++ [{characters_to_binary, [utf8, utf16]}, {characters_to_binary, [latin1, latin1]},
            {characters_to_nfc_list, []}, {characters_to_nfd_binary, []}],
    [{I, J, F, Args, call(F, Args, Input)}
     || {I, T} <- lists:enumerate(Terms),
        {J, Input} <- lists:enumerate([T, [T], [T, 65], [$a, T, k1], [T, k1], [k1, T], [T, 1.0], [T | k1], [65 | T], [T, [k1]],
                                       [[T], k1], [[$a, [T | k1]], 65], [<<"ab">>, T, <<1:3>>], [T, Big], [Big, T],
                                       lists:duplicate(200, $b) ++ [T, T | <<"c">>]]),
        {F, Args} <- Functions].
%% Pids, ports and references differ from node to node: the rest is told by its place in the input.
call(F, Args, Input) ->
    try apply(unicode, F, [Input | Args]) of
        {Tag, Done, Rest} -> {Tag, Done, place(Rest, Input)};
        Result -> Result
    catch Class:Reason -> {Class, Reason}
    end.
place(Rest, Rest) -> input;
place([X], Input) -> {in_list, place(X, Input)};
place(Rest, [_ | T]) -> {tail, place(Rest, T)};
place([_ | _] = Rest, _) -> {other_list, length_of(Rest)};
place(Rest, _) when is_bitstring(Rest) -> Rest;
place(_, _) -> other.
length_of([_ | T]) -> 1 + length_of(T);
length_of(_) -> 0.
"#;

#[test]
fn terms_among_characters_are_told_apart_as_on_erl() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let module = "unicode_elements_differential";
    let beam = reference.compile_named(module, SOURCE, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    // A loaded machine needs longer than the usual limit.
    let limit = CallOptions {
        timeout_ms: Some(120_000 * timeout_scale()),
        ..CallOptions::default()
    };
    let expected = reference.call_opts(module, "run", &[], &limit).result;
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

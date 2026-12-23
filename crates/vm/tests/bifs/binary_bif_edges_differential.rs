//! erl_bif_binary.c BIFs against erl at the edges `ERTS_GET_BITSTRING`, `term_to_Uint`,
//! `term_to_Sint` and the bignum builders reach: unaligned sub-bitstrings, bignum positions,
//! a `decode_unsigned` result past the arithmetic bignum limit, and trapping
//! `longest_common_*` / `copy` calls.
// Port check of erts/emulator/beam/erl_bif_binary.c (binary_first_1, binary_last_1, binary_at_2,
// binary_referenced_byte_size_1, erts_binary_part, start_longest_common,
// continue_longest_common, do_binary_copy, binary_copy_trap, do_encode_unsigned,
// do_decode_unsigned), OTP-29.1.1.
use arinsal_difftest::{CallResult, RefErl};

const MODULE: &str = "binary_bif_edges_differential";
const SOURCE: &str = r#"
    -module(binary_bif_edges_differential).
    -export([run/0]).

    id(X) -> X.
    f(F) -> try F() catch C:R -> {C, R} end.
    reds(F) ->
        erlang:garbage_collect(),
        erlang:yield(),
        {reductions, B} = process_info(self(), reductions),
        R = f(F),
        {reductions, A} = process_info(self(), reductions),
        {A - B, erlang:phash2(R)}.

    run() ->
        Parent = self(),
        {Pid, Ref} = spawn_opt(fun() -> Parent ! {self(), measure()} end,
                               [monitor, {min_heap_size, 4000000}]),
        receive {Pid, Result} -> receive {'DOWN', Ref, _, _, _} -> Result end end.

    measure() ->
        Big = binary:copy(<<"0123456789abcdef">>, 4096),
        <<_:3, Unaligned:16000/binary, _/bits>> = id(Big),
        <<_:5, Small:9/binary, _/bits>> = id(<<"abcdefghijklmnop">>),
        Subs = [Unaligned, Small, binary:part(Big, 7, 100), <<>>],
        <<_:3, Padded:73/binary, _:5>> = id(<<1:3, 0:256, 1, 16#ff:64, 0:256, 1:5>>),
        Huge = binary:copy(<<255>>, 600000),
        <<_:1, HugeU:600000/binary, _/bits>> = id(<<0:1, Huge/binary, 0:7>>),
        [{fl, [{f(fun() -> binary:first(S) end), f(fun() -> binary:last(S) end)} || S <- Subs]},
         {at, [f(fun() -> binary:at(S, I) end)
               || S <- Subs, I <- [0, 3, 8, 15999, 16000, 1 bsl 64, 1 bsl 61, -(1 bsl 64)]]},
         {rbs, [f(fun() -> binary:referenced_byte_size(S) end) || S <- Subs]},
         {part, [f(fun() -> binary:part(S, P, L) end)
                 || S <- Subs, {P, L} <- [{0, 9}, {9, -9}, {1 bsl 64, 1}, {1, 1 bsl 64},
                                          {(1 bsl 64) - 1, -(1 bsl 63)}, {0, -(1 bsl 63)},
                                          {5, -(1 bsl 64)}, {3, 0}]]},
         {dec, [reds(fun() -> binary:decode_unsigned(S, E) end) || S <- Subs ++ [Padded, Huge, HugeU],
                                                                  E <- [big, little]]},
         {dec_word_edges, [binary:decode_unsigned(S, E)
                           || N <- [0, 1, 6, 7, 8, 9, 15, 16, 17],
                              D <- [binary:copy(<<16#ff>>, N)],
                              B <- [D, <<0, D/binary>>, <<D/binary, 0>>],
                              S <- [B, unaligned(B)], E <- [big, little]]},
         {dec_word_bytes, [binary:decode_unsigned(S, E)
                           || N <- lists:seq(1, 9),
                              D <- [binary:part(<<16#81, 2, 16#93, 4, 16#a5, 6, 16#b7, 8, 16#c9>>, 0, N)],
                              S <- [D, binary:part(<<7, D/binary, 9>>, 1, N), unaligned(D)],
                              E <- [big, little]]},
         {dec_small_limit, [binary:decode_unsigned(B, E)
                            || I <- [(1 bsl 59) - 1, 1 bsl 59, (1 bsl 59) + 1],
                               E <- [big, little],
                               D <- [binary:encode_unsigned(I, E)],
                               B <- [D, unaligned(D)]]},
         {part_bad_subject, [f(fun() -> binary:part(S, 0, 0) end)
                             || S <- [atom, {tuple}, [0], <<1:1>>]]},
         {dec_bad_subject, [f(fun() -> binary:decode_unsigned(S) end)
                            || S <- [atom, {tuple}, [0], <<1:1>>]]},
         {dec_bad_endian, [f(fun() -> binary:decode_unsigned(<<0>>, E) end)
                           || E <- [native, 0, {big}]]},
         {dec_size, erts_debug:flat_size(binary:decode_unsigned(Huge)),
                    binary:decode_unsigned(HugeU, little) =:= binary:decode_unsigned(Huge)},
         {enc, [f(fun() -> binary:encode_unsigned(I, E) end)
                || I <- [0, 255, 256, (1 bsl 64) - 1, 1 bsl 64, (1 bsl 200) + 77, -(1 bsl 70)],
                   E <- [big, little]]},
         {lcp, [reds(fun() -> binary:longest_common_prefix(L) end) || L <- lcp_lists(Big, Unaligned)]},
         {lcs, [reds(fun() -> binary:longest_common_suffix(L) end) || L <- lcp_lists(Big, Unaligned)]},
         {copy, [reds(fun() -> binary:copy(S, N) end) || S <- Subs, N <- [1, 3, 200]]}].

    unaligned(Bin) ->
        Size = byte_size(Bin),
        <<_:3, Part:Size/binary, _:5>> = id(<<5:3, Bin/binary, 19:5>>),
        Part.

    lcp_lists(Big, Unaligned) ->
        A = binary:copy(<<"x">>, 300000),
        B = <<A/binary, "y">>,
        C = <<"y", A/binary>>,
        <<_:3, UA:300000/binary, _:5>> = id(<<0:3, A/binary, 0:5>>),
        <<_:6, UB:300001/binary, _:2>> = id(<<0:6, B/binary, 0:2>>),
        [[Big, Big], [Unaligned, Unaligned, binary:part(Unaligned, 0, 1000)],
         [A, B, A], [A, C, A], [UA, UB], [UB, C], [<<1:3>>, A], [A, foo], [A | B], [],
         lists:duplicate(50, Big)].
"#;

#[test]
fn binary_bif_edges_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping binary BIF edge differential test");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile binary BIF edge fixture");
    reference.load(MODULE, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, "run", &[]) else {
        panic!("OTP binary BIF edge fixture failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, "run", &[], 1)
        .expect("run binary BIF edge fixture");
    similar_asserts::assert_eq!(expected, actual.term);
}

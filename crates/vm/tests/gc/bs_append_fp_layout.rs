//! `erts_bs_append_checked` collects whenever `HeapWordsLeft < need` and the collection leaves
//! `need` words below `HEAP_LIMIT`, also with the frame-pointer layout (`+JPperf fp`), where
//! `CP_SIZE` is 2 and so `S_REDZONE` and `S_RESERVED` are larger than in the default layout.
//! Binary construction of a run-time size (`beam_jit_bs_init_bits`) tests the heap with the same
//! layout-dependent `S_RESERVED`: `gc_test` for an on-heap result, `test_bin_vheap` for a refc one.
//! Port of erts/emulator/beam/erl_bits.c (erts_bs_append_checked), erl_gc.c:961
//! (garbage_collect: `ASSERT(need <= HEAP_LIMIT(p) - HEAP_TOP(p))`) and
//! jit/beam_jit_common.cpp:769-858 (test_bin_vheap, gc_test, beam_jit_bs_init_bits), OTP-29.1.1.

const MODULE: &str = "bs_append_fp_layout";
const SOURCE: &str = r#"
-module(bs_append_fp_layout).
-export([run/0]).
run() -> {go(30000, [], 0), grow(20000, <<>>, 0), init(30000, [], 0)}.
%% A non-writable (heap binary) accumulator at every distance from the heap limit: the padding
%% list and the tuple and list built from the result walk the heap top one word at a time.
go(0, L, Acc) -> Acc + lists:sum([byte_size(X) || {{X, _, _}, _, _} <- L]);
go(N, L, Acc) ->
    A = id(binary:copy(<<"a">>, 20 + N rem 30)), B = id(binary:copy(<<"b">>, 30 - (N rem 11))),
    Pad = id(lists:duplicate(N rem 41, N)),
    J = join(A, B),
    T = {J, B, A},
    go(N - 1, [T | lists:sublist(L, 5)], Acc + length(Pad)).
%% A writable accumulator (the result of the previous append) at every distance as well.
grow(0, Bin, Acc) -> Acc + byte_size(Bin);
grow(N, Bin, Acc) ->
    Pad = id(lists:duplicate(N rem 37, N)),
    {Next, _, _} = join(Bin, id(<<N:24>>)),
    Keep = case N rem 500 of 0 -> <<>>; _ -> Next end,
    grow(N - 1, Keep, Acc + length(Pad)).
%% A new binary of a run-time size, on the heap (up to 64 bytes) and refc (larger), with the
%% heap top at every distance from the heap limit.
init(0, L, Acc) -> Acc + lists:sum([byte_size(X) || {X, _} <- L]);
init(N, L, Acc) ->
    A = id(binary:copy(<<"c">>, N rem 97)),
    Pad = id(lists:duplicate(N rem 43, N)),
    New = <<N:16, A/binary, (N rem 7):3>>,
    init(N - 1, [{New, [A]} | lists:sublist(L, 4)], Acc + length(Pad) + bit_size(New)).
join(Acc, B) -> {<<Acc/binary, B/binary>>, {B, Acc, B}, [B, Acc, B]}.
id(X) -> X.
"#;

#[test]
fn append_leaves_need_below_heap_limit_with_frame_pointers() {
    let Some(beam) = crate::common::erl_beam(MODULE, SOURCE) else {
        panic!("erlc (OTP 29.1.1) is required");
    };
    let expr = format!("{MODULE}:run()");
    let flags = ["+JPperf", "fp"];
    let expected = crate::common::erl_peer_eval(&flags, &[&beam], &expr).expect("erl result");
    let actual = crate::common::peer_eval(&flags, &[&beam], &expr);
    assert_eq!(expected, actual);
}

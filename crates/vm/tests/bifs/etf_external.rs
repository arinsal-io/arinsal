use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;
use std::path::Path;

const SOURCE: &str = r#"
-module(etf_external_error_info_diff).
-export([badopt/0]).
badopt() ->
    try binary_to_term(term_to_binary(ok), [bad]) of
        Value -> Value
    catch
        error:Reason:Stack ->
            [{_, _, _, Info} | _] = Stack,
            Cause = maps:get(cause, proplists:get_value(error_info, Info, #{}), none),
            {Reason, Cause}
    end.
"#;

#[test]
fn binary_to_term_badopt_error_info_matches_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping binary_to_term error_info differential test");
        return;
    };
    let beam = reference
        .compile_named("etf_external_error_info_diff", SOURCE, &[])
        .unwrap();
    reference
        .load("etf_external_error_info_diff", &beam)
        .unwrap();
    let expected = reference.call("etf_external_error_info_diff", "badopt", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("etf_external_error_info_diff", "badopt", &[], 1)
        .unwrap()
        .term;
    let CallResult::Ok(expected) = expected else {
        panic!("reference call failed: {expected:?}");
    };
    assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![OwnedTerm::atom("badarg"), OwnedTerm::atom("badopt")])
    );
    assert_eq!(actual, expected);
}

/// `external_size/1,2` (`erts_encode_ext_size_2` over `encode_size_struct_int`) on every
/// bitstring shape the size pass distinguishes (`copy_payload`, trailing bits), integers at the
/// small/big edges, floats under each minor version, and bad options.
#[test]
fn external_size_bitstrings_integers_and_options_match_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let module = "etf_external_size_diff";
    let source = r#"
-module(etf_external_size_diff).
-export([run/0]).
writable(N) -> lists:foldl(fun(B, Acc) -> <<Acc/binary, B>> end, <<>>, lists:seq(1, N)).
run() ->
    Big = binary:copy(<<7>>, 4000),
    <<_:100/binary, Sub:2000/binary, _/binary>> = Big,
    <<_:3, Unal:1000/binary, _/bits>> = Big,
    <<BitSub:8001/bits, _/bits>> = Big,
    W = writable(300),
    <<SmallSub:10/binary, _/binary>> = Big,
    Terms = [<<>>, <<1>>, <<1:3>>, binary:copy(<<1>>, 64), binary:copy(<<1>>, 65), <<1:513>>,
             Big, Sub, Unal, BitSub, W, SmallSub, [Sub, Big, {Unal, BitSub}], #{k => Big},
             0, 255, 256, -1, (1 bsl 31) - 1, 1 bsl 31, -(1 bsl 31), -(1 bsl 31) - 1,
             (1 bsl 59) - 1, 1 bsl 59, -(1 bsl 59), (1 bsl 64) + 1, -(1 bsl 200),
             1.0, -0.0, 1.0e308, 5.0e-324, 0.1,
             '', a, 'ünïcödé', list_to_atom(lists:duplicate(255, $x)),
             [], "abc", lists:seq(0, 255), lists:seq(1, 70000), [1 | 2], {}, {a}, #{},
             {[{I, <<I:32>>, integer_to_list(I)} || I <- lists:seq(1, 40)],
              #{a => 1, b => [1, 2, 3]}},
             fun() -> ok end, fun() -> Big end, fun() -> {Sub, Unal, BitSub} end,
             [fun lists:map/2, {fun erlang:abs/1}]],
    Opts = [[], [{minor_version, 0}], [{minor_version, 1}], [{minor_version, 2}],
            [compressed], [deterministic], [local], [bad], [{minor_version, 3}],
            [deterministic, local], improper],
    Size2 = fun(T, O) -> try erlang:external_size(T, O) catch error:R -> {error, R} end end,
    [{erlang:external_size(T), [Size2(T, O) || O <- Opts]} || T <- Terms].
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let CallResult::Ok(expected) = expected else {
        panic!("reference call failed: {expected:?}");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(actual.term, expected);
}

#[test]
fn float_and_etf_option_precedence_matches_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let module = "etf_option_precedence_diff";
    let source = r#"
-module(etf_option_precedence_diff).
-export([run/0]).
try_opts(Fun, Options) ->
    [try Fun(1.25, Opts) catch error:Reason -> Reason end || Opts <- Options].
run() ->
    FloatOpts = [[{decimals,-1},short], [{scientific,65536},short],
                 [short,{decimals,-1}], [short,{scientific,-1}],
                 [{scientific,65536},{decimals,2}], [{scientific,65536}],
                 [{decimals,4294967296}], [{scientific,-4294967294}],
                 [{decimals,1 bsl 80},short]],
    EtfOpts = [[{minor_version,-1},{minor_version,2}],
               [{minor_version,2},{minor_version,3}],
               [{minor_version,1 bsl 80},{minor_version,1}],
               [{minor_version,0},{minor_version,2}],
               [{minor_version,2},{minor_version,0}],
               [deterministic,local], [local,deterministic],
               [deterministic,{minor_version,1}]],
    {try_opts(fun erlang:float_to_binary/2, FloatOpts),
     try_opts(fun erlang:float_to_list/2, FloatOpts),
     try_opts(fun erlang:term_to_binary/2, EtfOpts)}.
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(module, "run", &[]) else {
        panic!("OTP option precedence call failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(actual.term, expected);
}

#[test]
fn term_to_binary_direct_output_matches_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let module = "etf_direct_output_diff";
    let source = r#"
-module(etf_direct_output_diff).
-export([run/0]).
encode(T) ->
    Plain = term_to_binary(T),
    Compressed = term_to_binary(T, [compressed]),
    Iovec = term_to_iovec(T, [compressed]),
    {Plain, Compressed, Iovec, binary_to_term(Compressed) =:= T}.
run() ->
    [encode(T) || T <- [ok, binary:copy(<<0>>, 1024),
                       list_to_binary(lists:seq(0, 255))]].
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(module, "run", &[]) else {
        panic!("OTP direct output call failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(actual.term, expected);
}

/// `term_to_iovec` references only byte-aligned payloads over the on-heap limit, without their
/// trailing bits; unaligned ones are copied (external.c enc_term_int, BITSTRING_DEF).
#[test]
fn term_to_iovec_segments_match_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let module = "etf_iovec_segments_diff";
    let source = r#"
-module(etf_iovec_segments_diff).
-export([run/0]).
run() ->
    B = list_to_binary(lists:seq(1, 200)),
    <<_:3, U:150/binary, _/bits>> = B,
    <<A:150/binary, _/binary>> = B,
    <<Bt:1003/bits, _/bits>> = B,
    Big = binary:copy(<<"abcdefgh">>, 5000),
    <<_:3, Ub:30000/binary, _/bits>> = Big,
    F = fun() -> {A, U, Big} end,
    W = lists:foldl(fun(X, Acc) -> <<Acc/binary, X>> end, <<>>, lists:seq(1, 300)),
    <<Wt:1001/bits, _/bits>> = W,
    Terms = [A, U, Big, Ub, Bt, {A, U, Big, Ub, Bt}, [A | U], F, {F, 1}, W, Wt, {W, Wt}],
    [{[byte_size(X) || X <- term_to_iovec(T)], iolist_to_binary(term_to_iovec(T)),
      iolist_to_binary(term_to_iovec(T, [deterministic])) =:= term_to_binary(T, [deterministic])}
     || T <- Terms].
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(module, "run", &[]) else {
        panic!("OTP term_to_iovec call failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(actual.term, expected);
}

#[test]
fn external_size_local_identities_match_term_to_binary_on_named_node() {
    let eval = r#"Terms=[self(),make_ref(),hd(erlang:ports())],
        Opts=[[],[{minor_version,1}],[local],[compressed,{minor_version,1}]],
        Results=[[{erlang:external_size(T,O),
                    byte_size(term_to_binary(T,lists:delete(compressed,O)))}
                   || O<-Opts] || T<-Terms],
        io:format("EXT_SIZE ~p~n",[Results]), halt()."#;
    let flags = [
        "-noshell",
        "-noinput",
        "-sname",
        "ext_size_node_diff",
        "-kernel",
        "inet_dist_use_interface",
        "{127,0,0,1}",
        "-eval",
        eval,
    ];
    let run = |program: &Path| {
        let output = arinsal_difftest::child::timeout()
            .args(["--kill-after=3", "90"])
            .arg(program)
            .args(flags)
            .output_polled()
            .unwrap_or_else(|error| panic!("run {}: {error}", program.display()));
        assert!(
            output.status.success(),
            "{} failed: {}\n{}",
            program.display(),
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find(|line| line.starts_with("EXT_SIZE "))
            .unwrap_or_else(|| panic!("{} omitted EXT_SIZE output", program.display()))
            .to_owned()
    };
    let expected = run(Path::new("erl"));
    let arinsal = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal");
    assert!(arinsal.is_file(), "build arinsal_erl_main before this test");
    let actual = run(&arinsal);
    assert_eq!(actual, expected);
}

const COPIED_INPUT_SOURCE: &str = r#"
-module(etf_external_copied_input_diff).
-export([run/0]).
writable(Bin) ->
    lists:foldl(fun(Byte, Acc) -> <<Acc/binary, Byte>> end, <<>>, binary_to_list(Bin)).
%% Exercise an active writable binary with a suffix beyond the term.
writable_tail(<<131, Rest/binary>>) ->
    W0 = <<131>>,
    W1 = <<W0/binary, Rest/binary>>,
    <<W1/binary, 9>>.
unaligned(Bin) ->
    Size = byte_size(Bin),
    <<_:1, Shifted:Size/binary, _:7>> = <<0:1, Bin/binary, 0:7>>,
    Shifted.
compressed(Body, Size) ->
    <<131, 80, Size:32, (zlib:compress(Body))/binary>>.
run() ->
    Small = {ok, 42, [a, b]},
    SmallBin = term_to_binary(Small),
    <<131, Body/binary>> = SmallBin,
    WithTail = <<Body/binary, 255>>,
    Compressed = compressed(WithTail, byte_size(WithTail)),
    WrongSize = compressed(Body, byte_size(Body) + 1),
    Big = {<<0:(8 * 2000000)>>, lists:seq(1, 3000), "text"},
    Enc = term_to_binary(Big),
    [binary_to_term(SmallBin) =:= Small,
     binary_to_term(writable(SmallBin)) =:= Small,
     binary_to_term(unaligned(SmallBin), [used]) =:= {Small, byte_size(SmallBin)},
     binary_to_term(<<Compressed/binary, 255>>, [used]) =:= {Small, byte_size(Compressed)},
     try binary_to_term(WrongSize) catch error:Reason1 -> Reason1 end,
     binary_to_term(Enc) =:= Big,
     binary_to_term(unaligned(Enc), [used]) =:= {Big, byte_size(Enc)},
     binary_to_term(writable_tail(Enc), [used]) =:= {Big, byte_size(Enc)},
     try binary_to_term(<<131, 104, 2, 97, 1>>) catch error:Reason -> Reason end].
"#;

#[test]
fn binary_to_term_borrowed_and_copied_inputs_match_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping binary_to_term copied-input differential test");
        return;
    };
    let module = "etf_external_copied_input_diff";
    let beam = reference
        .compile_named(module, COPIED_INPUT_SOURCE, &[])
        .unwrap();
    reference.load(module, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(module, "run", &[]) else {
        panic!("reference call failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap().term;
    assert_eq!(actual, expected);
}

const TRAPPED_LIST_SOURCE: &str = r#"
-module(etf_external_trapped_list_diff).
-export([run/0]).
%% Lists longer than the slice budget take the B2TDecodeList path of dec_term: the last car
%% links to its own cdr, where the tail is decoded in a later slice.
run() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Long = lists:seq(1, 300),
    Improper = lists:foldr(fun(X, Acc) -> [X | Acc] end, tail, Long),
    Terms = [Long, Improper, [Long | Improper], {Long, [Improper], "abc"},
             [make_ref(), self(), 1 bsl 300 | Long]],
    [[decode(Reds, term_to_binary(T)) =:= T || T <- Terms] || Reds <- [1, 2, 3, 7, 40]].
decode(Reds, Bin) ->
    erts_debug:set_internal_state(reds_left, Reds),
    binary_to_term(Bin).
"#;

#[test]
fn binary_to_term_trapped_list_tail_matches_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping binary_to_term trapped-list differential test");
        return;
    };
    let module = "etf_external_trapped_list_diff";
    let beam = reference
        .compile_named(module, TRAPPED_LIST_SOURCE, &[])
        .unwrap();
    reference.load(module, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(module, "run", &[]) else {
        panic!("reference call failed");
    };
    let actual = crate::common::peer_eval(&[], &[&beam], &format!("{module}:run()"));
    assert_eq!(actual, expected);
}

const WRITABLE_SUB_BINARY_SOURCE: &str = r#"
-module(etf_writable_sub_binary_diff).
-export([run/0]).
run() ->
    Base = binary:copy(<<16#aa>>, 2048),
    Writable = <<Base/binary, 16#bb>>,
    <<_:8, Slice:2047/binary, _/binary>> = Writable,
    First = term_to_binary(Slice),
    Size = erlang:external_size(Slice),
    Second = term_to_binary(Slice),
    {First, Size, Second}.
"#;

#[test]
fn term_to_binary_pins_writable_sub_binary_like_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping writable sub-binary ETF differential test");
        return;
    };
    let module = "etf_writable_sub_binary_diff";
    let beam = reference
        .compile_named(module, WRITABLE_SUB_BINARY_SOURCE, &[])
        .unwrap();
    reference.load(module, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(module, "run", &[]) else {
        panic!("reference call failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap().term;
    assert_eq!(actual, expected);
}

/// `LARGE_BIG_EXT` up to `BIG_ARITY_MAX` digits of `ErtsDigit` (external.c `decoded_size`):
/// the encoding of `max_integer` decodes, one digit byte more is `badarg` even when that byte
/// is zero.
const LARGE_BIG_LIMIT_SOURCE: &str = r#"
-module(etf_large_big_limit_diff).
-export([run/0]).
digits(N, Top) -> <<131, 111, N:32, 0, 0:((N - 1) * 8), Top>>.
try_decode(Bin) ->
    try binary_to_term(Bin) of
        V -> {ok, erlang:phash2(V), erlang:external_size(V)}
    catch error:Reason -> {error, Reason}
    end.
roundtrip(V, Opts) ->
    Bin = term_to_binary(V, Opts),
    {byte_size(Bin), V =:= binary_to_term(Bin), V =:= binary_to_term(Bin, [safe])}.
run() ->
    Max = erlang:system_info(max_integer),
    {roundtrip(Max, []),
     roundtrip(-Max, []),
     roundtrip([Max, {-Max}], []),
     roundtrip(Max, [compressed]),
     erlang:phash2(Max),
     [try_decode(digits(N, Top)) || N <- [262140, 262141, 524280, 524281], Top <- [0, 1]]}.
"#;

#[test]
fn binary_to_term_large_big_limit_matches_erts() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference");
    let module = "etf_large_big_limit_diff";
    let beam = reference
        .compile_named(module, LARGE_BIG_LIMIT_SOURCE, &[])
        .unwrap();
    reference.load(module, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(module, "run", &[]) else {
        panic!("reference call failed");
    };
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap().term;
    assert_eq!(actual, expected);
}

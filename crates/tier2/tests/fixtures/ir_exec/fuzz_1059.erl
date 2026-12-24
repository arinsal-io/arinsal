%% seed: 1059
-module(fuzz_1059).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/2, f1/4, f2/4, f3/3, f4/3]).

fuzz_cases() ->
    [
        {f0, [-1.7976931348623157e308, -7]},
        {f1, [tag2, <<54, 100, 220, 216, 5, 81, 190, 146>>, 9007199254740992.0, 32767]},
        {f2, [576460752303423488, fun erlang:is_integer/1, {9007199254740992.0}, #{k1 => 32767, k0 => 5.0e-324, a => 1.0e154}]},
        {f3, [2, <<149, 220, 210, 227, 54, 217, 148, 116, 86, 108, 65>>, (fun (V122) when is_number(V122) -> (V122 + 8); (V122) -> {other, V122} end)]},
        {f4, [576460752303423486, -1.7976931348623157e308, (fun (V123) when is_number(V123) -> (V123 + 14); (V123) -> {other, V123} end)]},
        {f0, [340282366920938463463374607431768211455, undefined]},
        {f1, [none, [], 1.0e15, []]}
    ].

f0(V0, V1) ->
    {(try (V0 band V1) catch error:V2 -> {err, V2} end), (try (V0 rem 1.0e-308) catch error:V3 -> {err, V3} end), (try (5.0e-324 div V1) catch error:V4 -> {err, V4} end), (try (V0 bxor V1) catch error:V5 -> {err, V5} end)}.

f1(a, V6, V7, V8) ->
    binary:encode_hex(-223);
f1(b, V9, V10, V11) ->
    (try V10 catch Cls12:V13 -> V9 end);
f1(c, V15, V16, V17) ->
    (V17 rem [<<82, 180, 28, 233, 141, 118>> | <<37, 149, 8, 237, 221, 253>>]);
f1(d, V18, V19, V20) ->
    (try #{tag0 => fun erlang:abs/1} catch error:V22 -> <<(<<190, 221, 29, 88, 94, 25>>)/binary>> end);
f1(e, V24, V25, V26) ->
    (try V24 of V27 -> V24 catch Cls28:V29 -> [] after -2 end);
f1(f, V31, V32, V33) ->
    (if (is_port(V31) xor (binary_part(V33, 0, 1) =/= <<0>>)), (V33 =:= (9223372036854775807 bsl 15)); (binary_part(V32, 0, 1) =/= <<0>>) -> (fun (V34) when is_number(V34) -> (V34 + 6); (V34) -> {other, V34} end); (binary_part(V33, 0, 1) =/= <<0>>), (binary_part(V32, 0, 1) =/= <<0>>) -> V33; is_map_key(b, V31) -> k1; true -> V33 end);
f1(g, V35, V36, V37) ->
    {1.7976931348623157e308, 576460752303423487, 1.7976931348623157e308};
f1(h, V38, V39, V40) ->
    (case V40 of #{V40 := V41, k3 := V42} -> V41; V43 when (binary_part([], 0, 1) =/= <<0>>) -> V39; #{k1 := V44, k2 := V40} when (V38 =< #{a => V39}), ((is_map(V40) orelse is_integer(V39)) orelse is_pid(V38)) -> V40; V45 -> -2147483648 end);
f1(V46, V47, V48, V49) ->
    << <<((V50 bxor 182)):16>> || <<V50:16>> <= <<202, 138, 110, 12, 185, 94, 116, 216>> >>.

f2(-576460752303423488, V51, V52, V53) ->
    (if ({V52, -1.0e15} < (V53 bsr [])) -> 0.0; (V51 /= V53); ((is_pid(V52) andalso is_reference(V52)) orelse (is_binary(V51) andalso is_atom(V52))), (is_tuple(V53) xor is_map_key(k0, V51)) -> V53; (binary_part(<<132, 229, 173, 39>>, 0, 1) =/= <<0>>), (not ((not (is_integer(V52))))) -> V53 end);
f2(-2, V54, V55, V56) ->
    fuzz_1059:f4(V54, #{error => fun erlang:abs/1, a => [], a => g, k3 => k1}, -9223372036854775808);
f2(-1, V57, V58, V59) ->
    f4(134217727, V59, V59);
f2(0, V60, V61, V62) ->
    << <<((V63 bxor 172)):4>> || <<V63:4>> <= V61 >>;
f2(1, V64, V65, V66) ->
    << <<((V67 bxor 111)):16>> || <<V67:16>> <= <<86, 77, 86, 66, 31, 194, 233>> >>;
f2(V68, V69, V70, V71) ->
    (case 576460752303423488 of {9007199254740992.0, V72, V69} when ((V70 * V71) =/= (V72 bsl 13)) -> V68; [V73 | V74] when is_binary(V71) -> V68; #{k0 := V75} when (#{k1 => V69} == (-(V68))), is_map_key(k2, V68); ((not (is_bitstring(V68))) andalso is_reference(V75)), is_pid(byte_size(V69)) -> V70 end).

f3(V76, V77, V78) when (not (is_integer(V76))); (V76 =< 0) ->
    V78;
f3(V79, <<V83:3/integer-unsigned-big, V80:V83/integer-unsigned-big, V81/bitstring>>, V82) ->
    f3((V79 - 1), V81, [V80 | V82]);
f3(_, V84, V85) ->
    {V85, V84}.

f4(-576460752303423488, V86, V87) ->
    h0(5, <<171, 184, 110, 222, 135, 179, 108, 2, 84>>, V87, V87);
f4(-2, V88, V89) ->
    <<(V89):(32)/integer-unsigned-little, ([]):(12)/integer-signed-big, ({-128}):(32)/float-little>>;
f4(-1, V90, V91) ->
    (fun h0/4)(8, <<1, 36, 247, 88, 81>>, V91, [<<99, 164, 141, 211>>]);
f4(0, V92, V93) ->
    {};
f4(1, V94, V95) ->
    (begin self() ! {tag1, V95}, receive {tag1, V96} -> V96 after 0 -> V95 end end);
f4(2, V97, V98) ->
    [V99 || V99 <- [V97], erlang:is_integer(V99)];
f4(7, V100, V101) ->
    [V102 || V102 <- [], erlang:is_integer(V102)];
f4(16, V103, V104) ->
    V103;
f4(255, V105, V106) ->
    (V105 =:= V106);
f4(V107, V108, V109) ->
    (catch (V108)).

h0(V110, V111, V112, V113) when (not (is_integer(V110))); (V110 =< 0) ->
    V112;
h0(V114, <<V119:3/integer-unsigned-big, V115:V119/integer-unsigned-big, V116/bitstring>>, V117, V118) ->
    h0((V114 - 1), V116, [V115 | V117], V118);
h0(_, V120, V121, _) ->
    {V121, V120}.


%% seed: 1026
-module(fuzz_1026).
-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building]).
-export([fuzz_cases/0, f0/5, f1/4, f2/3]).

fuzz_cases() ->
    [
        {f0, [#{}, <<(65)/utf8, (65)/utf8, (-812):(8)/integer-signed-little>>, #{}, fun erlang:is_integer/1, <<(-7):(64)/integer-signed-big>>]},
        {f1, [{[], -576460752303423489, fun erlang:abs/1, 256, <<143>>}, [5.0e-324 | 578], [42, 7, 256], [fun erlang:abs/1 | b]]},
        {f2, [16, <<81, 158, 211, 40, 135, 93, 211, 183, 168, 8, 204, 204, 172>>, <<(955)/utf8>>]},
        {f0, [{-32768, a, 1.7976931348623157e308, <<(201):(8)/integer-unsigned-big>>, 134217727}, [<<(99):(6)/integer-unsigned-big>>, -32768, 255], [[], <<(165):(1)/integer-unsigned-big>>], (fun (V121) when is_number(V121) -> (V121 + -31); (V121) -> {other, V121} end), #{}]},
        {f1, [<<(109):(64)/integer-signed-big, (-0.5):(32)/float-big>>, [], (fun (V122) when is_number(V122) -> (V122 + 18); (V122) -> {other, V122} end), {<<240, 218, 94>>, fun erlang:abs/1, fun erlang:abs/1, <<(109):(2)/integer-unsigned-big>>}]},
        {f2, [18, 1.0e15, #{tag1 => <<(15):(13)/integer-unsigned-big>>, a => -321}]}
    ].

f0({}, V0, V1, V2, V3) ->
    erlang:setelement(3, <<232, 229, 196, 237, 41, 236, 153, 56>>, <<238, 63, 141, 170, 152>>);
f0({V4}, V5, V6, V7, V8) ->
    ((fun (V9, V10) -> V5 end))(V7, V8);
f0({V11, V12}, V13, V14, V15, V16) ->
    {-586};
f0({V17, V18, V19}, V20, V21, V22, V23) ->
    fuzz_1026:f2(5, <<153, 72, 179, 107, 73, 13, 94, 211, 151>>, V23);
f0({V24, V25, V26, V27}, V28, V29, V30, V31) ->
    ((fun Rec32(V33, V34) when (V33 =< 0) -> V34; Rec32(V33, V34) -> Rec32((V33 - 1), V24) end))(1, 725);
f0(V35, V36, V37, V38, V39) ->
    (bnot (V36)).

f1({}, V40, V41, V42) ->
    [V40 | V41];
f1({V43}, V44, V45, V46) ->
    ((fun (V47) -> V45 end))(#{k3 => [], 288230376151711743 => [], tag1 => fun erlang:abs/1});
f1({V48, V49}, V50, V51, V52) ->
    (try V52 catch _:V54 -> V52 end);
f1({V56, V57, V58}, V59, V60, V61) ->
    (case (fun (V62) when is_number(V62) -> (V62 + 19); (V62) -> {other, V62} end) of {} when (element(1, V57) >= map_get(-576460752303423489, V59)) -> V60; (V63 = _) when (is_function(V58) xor (is_integer(V60) andalso is_port(V61))), ((binary_part(V60, 0, 1) =/= <<0>>) xor is_boolean(V60)) -> V56; _ when (is_list(V57) xor is_atom(V58)) -> [fun erlang:abs/1 | []]; V64 -> 18 end);
f1({V65, V66, V67, V68}, V69, V70, V71) ->
    #{left => V65, V70 => <<(0):(3)/integer-unsigned-big, (958):(3)/integer-unsigned-little>>, V71 => tag1};
f1(V72, V73, V74, V75) ->
    (begin [-0.5 | fun erlang:abs/1] end).

f2(V76, V77, V78) when (not (is_integer(V76))); (V76 =< 0) ->
    V78;
f2(V79, <<V80/utf8, V81/binary>>, V82) ->
    f2((V79 - 1), V81, [V80 | V82]);
f2(_, V83, V84) ->
    {V84, V83}.

h0(V85, V86, V87) when (not (is_integer(V85))); (V85 =< 0) ->
    V86;
h0(V88, V89, V90) ->
    (V91 = V90), (V92 = h0((V88 - 1), V89, V90)), (case {V91, V92} of {V91, V92} when is_integer(V91), is_integer(V92) -> (V91 + V92); _ -> {V91, V92} end).

h1(a, V93, V94) ->
    {V94, V94, V94};
h1(b, V95, V96) ->
    [];
h1(c, V97, V98) ->
    (case V97 of [] -> V98; {_, _, _} when is_binary(#{tag1 => 16}) -> V98; <<V99/utf8, V100:16/integer-unsigned-big>> -> V99 end);
h1(d, V101, V102) ->
    maps:merge(V101, <<66>>);
h1(e, V103, V104) ->
    ((fun (V105, V106) -> V104 end))(V104, 269);
h1(f, V107, V108) ->
    (if ([<<>> | []] =/= (bnot (V108))), ({<<157>>, []} >= [V108 | []]); (binary_part(18446744073709551616, 0, 1) =/= <<0>>), (binary_part(-964, 0, 1) =/= <<0>>) -> V107; is_reference(V108), ((not (is_pid(V107))) xor (is_reference(V108) xor is_pid(V107))) -> 1.7976931348623157e308; true -> V107 end);
h1(g, V109, V110) ->
    <<(V110):(64)/float-little>>;
h1(h, V111, V112) ->
    <<(97)/utf8>>;
h1(ok, V113, V114) ->
    (fun (V115, V116) -> (fun (V117) when is_number(V117) -> (V117 + 21); (V117) -> {other, V117} end) end);
h1(V118, V119, V120) ->
    erlang:throw(V120).


%% BIFs, and the functions of `lists`, `maps`, `binary`, `string` and `unicode` on them, with
%% random arguments: most of the kind the function takes, some of another one.
-module(fuzz_bifs).
-export([program/2]).
-import(fuzz_gen, [r/1, pick/1, chance/1, s/2, commas/1]).

program(_Seed, Name) ->
    Cases = [{["f", integer_to_list(I)], 2 + r(6)} || I <- lists:seq(1, 1 + r(4))],
    Fs = [begin
              put(vars, []),
              fuzz_gen:steps(F, [step(I) || I <- lists:seq(1, N)])
          end || {F, N} <- Cases],
    {fuzz_gen:module(Name, [F || {F, _} <- Cases], Fs), #{}}.

step(I) ->
    Var = ["V", integer_to_list(I)],
    Expr = case chance(80) of
               true -> call();
               false -> operator()
           end,
    put(vars, [Var | get(vars)]),
    {Var, Expr}.

call() ->
    {F, Kinds} = pick(table()),
    [F, "(", commas([arg(K) || K <- Kinds]), ")"].

operator() ->
    Op = pick(["+", "-", "*", "/", "div", "rem", "band", "bor", "bxor", "bsl", "bsr", "==", "=:=", "/=", "=/=",
               "<", "=<", ">", ">=", "++", "--", "and", "or", "xor"]),
    Kind = case Op of
               "++" -> $l; "--" -> $l;
               _ when Op =:= "band"; Op =:= "bor"; Op =:= "bxor"; Op =:= "div"; Op =:= "rem" -> $i;
               _ when Op =:= "bsl"; Op =:= "bsr" -> $s;
               _ when Op =:= "and"; Op =:= "or"; Op =:= "xor" -> $f;
               _ when Op =:= "+"; Op =:= "-"; Op =:= "*"; Op =:= "/" -> $n;
               _ -> pick([$a, $a, $n, $B, $b, $m])
           end,
    case Op of
        "bs" ++ _ -> ["id(", arg($i), ") ", Op, " id(", arg(Kind), ")"];
        _ -> ["id(", arg(Kind), ") ", Op, " id(", arg(Kind), ")"]
    end.

arg(Kind) ->
    case {chance(9), get(vars)} of
        {true, _} -> fuzz_gen:term(1);
        {_, [_ | _] = Vars} -> case chance(12) of true -> ["v(", pick(Vars), ")"]; false -> value(Kind) end;
        _ -> value(Kind)
    end.

value($a) -> fuzz_gen:term(2);
value($i) -> fuzz_gen:int();
value($s) -> fuzz_gen:small();
value($n) -> fuzz_gen:num();
value($A) -> fuzz_gen:atom();
value($f) -> pick(["true", "false"]);
value($b) -> fuzz_gen:bin();
value($B) -> pick([fuzz_gen:bin(), fuzz_gen:bits()]);
value($t) -> fuzz_gen:tuple(2);
value($m) -> fuzz_gen:map(2);
value($k) -> fuzz_gen:key();
value($l) -> fuzz_gen:list(2);
value($p) -> ["[", commas(fuzz_gen:times(r(6) - 1, fun() -> ["{", fuzz_gen:key(), ", ", fuzz_gen:term(1), "}"] end)), "]"];
value($I) -> pick(["lists:seq(1, 40)", "[3, 1, 2]", "[1, 1.0, 1]", ["[", commas(fuzz_gen:times(r(7) - 1, fun fuzz_gen:num/0)), "]"]]);
value($o) -> pick([fuzz_gen:bin(), ["[", fuzz_gen:bin(), ", ", fuzz_gen:small(), ", [", fuzz_gen:bin(), "]]"],
                   ["[", fuzz_gen:bin(), " | ", fuzz_gen:bin(), "]"], "\"abc\"", "[[], [$a | <<\"b\">>]]"]);
value($u) -> pick([fuzz_gen:bin(), "\"abc\"", "[16#20ac, $a]", "[16#1f600, <<\"x\">>]", "[<<195>>, <<169>>]", "[16#d800]", "\"e\\x{301}A\\x{df}\""]);
value($c) -> pick(["\"12\"", "\"-7\"", "\"+3\"", "\"1.5\"", "\"1.0e10\"", "\"ff\"", "\"\"", "\"12a\"", "\"99999999999999999999\"", "\"-0.0\"", "\"1e5\""]);
value($d) -> pick(["<<\"12\">>", "<<\"-7\">>", "<<\"+3\">>", "<<\"1.5\">>", "<<\"1.0e10\">>", "<<\"zz\">>", "<<>>", "<<\"99999999999999999999\">>", "<<\"-0.0\">>"]);
value($r) -> pick(["2", "8", "10", "16", "36", "37", "1"]);
value($1) -> fuzz_gen:func(1);
value($2) -> fuzz_gen:func(2);
value($3) -> fuzz_gen:func(3);
value($0) -> fuzz_gen:func(0);
value($P) -> pick(["<<\"a\">>", "<<\"ab\">>", "[<<\"a\">>, <<\"bc\">>]", "<<\",\">>", "<<>>", "<<\"0123\">>", "binary:compile_pattern(<<\"b\">>)", "[]"]);
value($G) -> pick(["[]", "[global]", "[global, trim_all]", "[trim]", "[{scope, {1, 3}}]", "[{scope, {0, -1}}, global]", "[k1]"]);
value($H) -> pick(["[{decimals, 2}]", "[{decimals, 4}, compact]", "[{scientific, 3}]", "[short]", "[]", "[{decimals, 254}]", "[{decimals, -1}]"]);
value($T) -> pick(["[]", "[{minor_version, 2}]", "[compressed]", "[deterministic]", "[{compressed, 9}]", "[local]", "[k1]"]);
value($E) -> pick(["little", "big", "k1"]);
value($R) -> pick(["<<\"a.c\">>", "<<\"[0-9]+\">>", "<<\"(a)(b)?\">>", "<<\"^\">>", "<<\"(\">>", "<<\"b*\">>"]);
value($Q) -> pick(["[]", "[global]", "[{capture, all, binary}]", "[global, {capture, first, list}]", "[{offset, 2}]", "[caseless]"]).

table() ->
    [{"erlang:" ++ F, K} || {F, K} <- [
        {"abs", "n"}, {"trunc", "n"}, {"round", "n"}, {"floor", "n"}, {"ceil", "n"}, {"float", "n"},
        {"max", "aa"}, {"min", "aa"}, {"element", "st"}, {"setelement", "sta"}, {"make_tuple", "sa"},
        {"make_tuple", "sap"}, {"append_element", "ta"}, {"insert_element", "sta"}, {"delete_element", "st"},
        {"tuple_to_list", "t"}, {"list_to_tuple", "l"}, {"tuple_size", "t"}, {"size", "t"}, {"size", "B"},
        {"hd", "l"}, {"tl", "l"}, {"length", "l"}, {"map_size", "m"}, {"map_get", "km"}, {"is_map_key", "km"},
        {"byte_size", "B"}, {"bit_size", "B"}, {"binary_part", "bss"}, {"split_binary", "bs"},
        {"binary_to_list", "b"}, {"binary_to_list", "bss"}, {"bitstring_to_list", "B"}, {"list_to_binary", "o"},
        {"list_to_bitstring", "o"}, {"iolist_to_binary", "o"}, {"iolist_size", "o"}, {"iolist_to_iovec", "o"},
        {"binary_to_integer", "d"}, {"binary_to_integer", "dr"}, {"binary_to_float", "d"},
        {"list_to_integer", "c"}, {"list_to_integer", "cr"}, {"list_to_float", "c"},
        {"integer_to_list", "i"}, {"integer_to_list", "ir"}, {"integer_to_binary", "i"}, {"integer_to_binary", "ir"},
        {"float_to_list", "n"}, {"float_to_binary", "n"}, {"float_to_list", "nH"}, {"float_to_binary", "nH"},
        {"atom_to_list", "A"}, {"atom_to_binary", "A"}, {"binary_to_existing_atom", "b"}, {"list_to_existing_atom", "l"},
        {"phash2", "a"}, {"phash2", "as"}, {"phash", "as"}, {"md5", "o"}, {"crc32", "o"}, {"crc32", "io"}, {"adler32", "o"},
        {"crc32_combine", "iii"}, {"adler32_combine", "iii"}, {"external_size", "a"}, {"decode_packet", "Abl"},
        {"is_function", "1s"}, {"fun_info", "2A"},
        {"apply", "2l"}, {"apply", "1l"}, {"'not'", "f"}, {"'bnot'", "i"}, {"'-'", "n"},
        {"put", "aa"}, {"get", "a"}, {"erase", "a"}, {"get_keys", "a"},
        {"process_flag", "Aa"}, {"process_info", "aA"}, {"send", "aa"}, {"link", "a"}, {"unlink", "a"}, {"monitor", "Aa"},
        {"demonitor", "a"}, {"cancel_timer", "a"}, {"start_timer", "iaa"}, {"send_after", "iaa"}, {"register", "Aa"},
        {"whereis", "A"}, {"exit", "aa"}, {"group_leader", "aa"}, {"spawn", "a"}, {"spawn_opt", "0l"},
        {"function_exported", "AAs"}, {"system_info", "A"}, {"statistics", "A"}, {"system_flag", "Aa"},
        {"convert_time_unit", "iAA"}, {"convert_time_unit", "iss"}, {"term_to_iovec", "a"}, {"tuple_to_list", "a"},
        {"error", "a"}, {"error", "al"}, {"throw", "a"}, {"raise", "Aal"}, {"make_fun", "AAs"}, {"load_module", "Ab"},
        {"universaltime_to_localtime", "a"}, {"posixtime_to_universaltime", "s"}, {"universaltime_to_posixtime", "a"},
        {"trace", "aal"}, {"trace_pattern", "aa"}, {"list_to_pid", "c"}, {"list_to_ref", "c"}]]
    ++ [{"lists:" ++ F, K} || {F, K} <- [
        {"append", "ll"}, {"append", "l"}, {"subtract", "ll"}, {"reverse", "l"}, {"reverse", "la"}, {"member", "al"},
        {"keyfind", "ksp"}, {"keymember", "ksp"}, {"keysearch", "ksp"}, {"keysort", "sp"}, {"keydelete", "ksp"},
        {"keyreplace", "kspt"}, {"keystore", "kspt"}, {"keytake", "ksp"}, {"keymerge", "spp"}, {"ukeysort", "sp"},
        {"sort", "l"}, {"sort", "I"}, {"sort", "2l"}, {"usort", "l"}, {"usort", "I"}, {"umerge", "II"}, {"merge", "II"},
        {"nth", "sl"}, {"nthtail", "sl"}, {"sublist", "ls"}, {"sublist", "lss"}, {"split", "sl"}, {"last", "l"},
        {"max", "I"}, {"min", "I"}, {"sum", "I"}, {"seq", "ss"}, {"seq", "sss"}, {"duplicate", "sa"}, {"flatten", "l"},
        {"map", "1l"}, {"filter", "1l"}, {"foldl", "2al"}, {"foldr", "2al"}, {"foreach", "1l"}, {"mapfoldl", "2al"},
        {"partition", "1l"}, {"takewhile", "1l"}, {"dropwhile", "1l"}, {"any", "1l"}, {"all", "1l"}, {"zip", "ll"},
        {"unzip", "p"}, {"zipwith", "2ll"}, {"filtermap", "1l"}, {"flatmap", "1l"}, {"search", "1l"}, {"splitwith", "1l"},
        {"prefix", "ll"}, {"suffix", "ll"}, {"join", "al"}, {"enumerate", "l"}, {"uniq", "l"}, {"delete", "al"}, {"droplast", "l"}]]
    ++ [{"maps:" ++ F, K} || {F, K} <- [
        {"get", "km"}, {"get", "kma"}, {"find", "km"}, {"put", "kam"}, {"update", "kam"}, {"remove", "km"}, {"take", "km"},
        {"merge", "mm"}, {"merge_with", "3mm"}, {"from_list", "p"}, {"from_keys", "la"}, {"to_list", "m"}, {"keys", "m"},
        {"values", "m"}, {"size", "m"}, {"is_key", "km"}, {"map", "2m"}, {"filter", "2m"}, {"fold", "3am"}, {"with", "lm"},
        {"without", "lm"}, {"intersect", "mm"}, {"update_with", "k1m"}, {"update_with", "k1am"}, {"groups_from_list", "1l"}]]
    ++ [{"binary:" ++ F, K} || {F, K} <- [
        {"at", "bs"}, {"first", "b"}, {"last", "b"}, {"part", "bss"}, {"bin_to_list", "bss"}, {"copy", "bs"},
        {"decode_unsigned", "bE"}, {"encode_unsigned", "iE"}, {"match", "bP"}, {"match", "bPG"}, {"matches", "bP"}, {"matches", "bPG"},
        {"split", "bP"}, {"split", "bPG"}, {"replace", "bPb"}, {"replace", "bPbG"}, {"longest_common_prefix", "l"},
        {"longest_common_suffix", "l"}, {"encode_hex", "b"}, {"decode_hex", "b"}, {"join", "lb"}, {"compile_pattern", "l"}]]
    ++ [{"unicode:characters_to_binary", "u"}, {"unicode:characters_to_list", "u"}, {"unicode:characters_to_binary", "uAA"},
        {"unicode:characters_to_nfc_binary", "u"}, {"unicode:characters_to_nfd_list", "u"},
        {"string:uppercase", "u"}, {"string:casefold", "u"}, {"string:split", "uu"}, {"string:trim", "u"}, {"string:length", "u"},
        {"string:to_integer", "u"}, {"string:slice", "uss"}, {"string:reverse", "u"}, {"string:find", "uu"},
        {"math:sqrt", "n"}, {"math:pow", "nn"}, {"math:log", "n"}, {"math:exp", "n"}, {"math:fmod", "nn"}, {"math:floor", "n"},
        {"math:ceil", "n"}, {"math:atan2", "nn"}, {"math:log2", "n"},
        {"re:run", "bR"}, {"re:run", "bRQ"}, {"re:replace", "bRb"}, {"re:split", "bR"},
        {"erts_debug:flat_size", "a"}, {"erts_debug:size", "a"}, {"erts_internal:map_to_tuple_keys", "m"},
        {"io_lib:format", "cl"}, {"base64:encode", "b"}, {"base64:decode", "b"},
        {"persistent_term:get", "a"}, {"persistent_term:get", "aa"}, {"atomics:new", "sl"}, {"counters:new", "sl"},
        {"ets:new", "Al"}, {"ets:lookup", "aa"}, {"ets:info", "a"}, {"erlang:binary_to_term", "b"}]
    ++ [{"(fun(T, O) -> binary_to_term(term_to_binary(T, O)) end)", "aT"},
        {"(fun(T, O) -> byte_size(term_to_binary(T, O)) end)", "aT"},
        {"(fun(T) -> binary_to_term(<<131, T/binary>>) end)", "b"}].

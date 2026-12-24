%% Parallel OTP library build driver executed directly on Arinsal.
%% Reads a manifest file (Erlang terms) describing compilation, parser
%% generation, ASN.1/SNMP/Diameter code generation, release boot scripts,
%% and BEAM comparison against a reference OTP installation.
-module(otp_compile).
-export([run/1, compare/1]).

run([ManifestPath]) ->
    case file:consult(ManifestPath) of
        {ok, Steps} ->
            try
                lists:foreach(fun exec_step/1, Steps),
                halt(0)
            catch
                Class:Reason:Stack ->
                    io:format(standard_error,
                              "otp_compile: FAILED ~p:~p~n~p~n",
                              [Class, Reason, Stack]),
                    halt(1)
            end;
        {error, Reason} ->
            io:format(standard_error,
                      "otp_compile: cannot read manifest ~s: ~p~n",
                      [ManifestPath, Reason]),
            halt(1)
    end.

exec_step({log, Msg}) ->
    io:format("~s~n", [Msg]);

exec_step({pa, Dirs}) ->
    lists:foreach(
        fun(D) ->
            case code:add_patha(D) of
                true -> ok;
                {error, bad_directory} ->
                    error({bad_code_path, D})
            end
        end,
        lists:reverse(Dirs)
    );

exec_step({pz, Dirs}) ->
    lists:foreach(
        fun(D) ->
            case code:add_pathz(D) of
                true -> ok;
                {error, bad_directory} ->
                    error({bad_code_path, D})
            end
        end,
        Dirs
    );

exec_step({yecc, SrcYrl, OutErl, Opts}) ->
    ok = filelib:ensure_dir(OutErl),
    case yecc:file(SrcYrl, [{parserfile, OutErl}, return_errors | Opts]) of
        {ok, _} -> ok;
        {ok, _, _Warnings} -> ok;
        Error -> error({yecc_failed, SrcYrl, Error})
    end;

exec_step({compile_seq, Items}) ->
    lists:foreach(fun compile_one/1, Items);

exec_step({compile_batch, []}) ->
    ok;
exec_step({compile_batch, Items}) ->
    Workers = max(1, min(length(Items), erlang:system_info(schedulers_online))),
    Parent = self(),
    Queue = spawn_link(fun() -> queue_loop(Items) end),
    Pids = [spawn_link(fun() -> worker_loop(Queue, Parent) end)
            || _ <- lists:seq(1, Workers)],
    Errors = collect_workers(length(Pids), []),
    case Errors of
        [] -> ok;
        _ ->
            lists:foreach(
                fun({File, Err}) ->
                    io:format(standard_error, "COMPILE ERROR ~s: ~p~n", [File, Err])
                end,
                Errors
            ),
            error({compile_batch_failed, length(Errors)})
    end;

exec_step({asn1, WorkDir, SrcFile, Opts}) ->
    {ok, OldCwd} = file:get_cwd(),
    try
        ok = file:set_cwd(WorkDir),
        case asn1ct:compile(SrcFile, Opts) of
            ok -> ok;
            Error -> error({asn1_failed, SrcFile, Error})
        end
    after
        _ = file:set_cwd(OldCwd)
    end;

exec_step({asn1_prepare_rtt, WorkDir, Modules}) ->
    {ok, OldCwd} = file:get_cwd(),
    try
        ok = file:set_cwd(WorkDir),
        true = code:add_patha(WorkDir),
        prepare_templates:gen_asn1ct_rtt(Modules)
    after
        _ = file:set_cwd(OldCwd)
    end;

exec_step({asn1_prepare_eval, WorkDir, FuncsFile}) ->
    {ok, OldCwd} = file:get_cwd(),
    try
        ok = file:set_cwd(WorkDir),
        true = code:add_patha(WorkDir),
        prepare_templates:gen_asn1ct_eval([FuncsFile])
    after
        _ = file:set_cwd(OldCwd)
    end;

exec_step({prim_eval, AsmFile, StubErl, OutDir, WorkDir, Opts}) ->
    ok = filelib:ensure_dir(filename:join(OutDir, "x")),
    ok = filelib:ensure_dir(filename:join(WorkDir, "x")),
    compile_one({StubErl, [dabstr, {outdir, WorkDir} | Opts]}),
    compile_one({AsmFile, [from_asm, {outdir, OutDir} | Opts]}),
    BeamFile = filename:join(OutDir, "prim_eval.beam"),
    AbstrFile = filename:join(WorkDir, "prim_eval.abstr"),
    {ok, _, Chunks0} = beam_lib:all_chunks(BeamFile),
    {ok, Abstr} = file:consult(AbstrFile),
    {"CInf", CInf0} = lists:keyfind("CInf", 1, Chunks0),
    CInf1 = binary_to_term(CInf0),
    COpts = case lists:keyfind(options, 1, CInf1) of
        {options, Opts0} -> Opts0 -- [from_asm];
        false -> []
    end,
    CInf = term_to_binary(lists:keyreplace(options, 1, CInf1, {options, COpts})),
    Chunks1 = lists:keyreplace("CInf", 1, Chunks0, {"CInf", CInf}),
    Dbgi = term_to_binary({debug_info_v1, erl_abstract_code, {Abstr, COpts}}),
    Chunks2 = lists:keyreplace("Dbgi", 1, Chunks1, {"Dbgi", Dbgi}),
    {ok, Module} = beam_lib:build_module(Chunks2),
    ok = file:write_file(BeamFile, Module);

exec_step({diameter_codec, DiaFile, GenDir, EbinDir}) ->
    ok = filelib:ensure_dir(filename:join(GenDir, "x")),
    case diameter_make:codec({path, DiaFile},
                             [{outdir, GenDir}, {include, EbinDir}, erl, hrl]) of
        ok -> ok;
        Error -> error({diameter_codec_failed, DiaFile, Error})
    end;

exec_step({snmp_mib, WorkDir, MibFile, OutDir, IncDirs, Opts}) ->
    ok = filelib:ensure_dir(filename:join(OutDir, "x")),
    {ok, OldCwd} = file:get_cwd(),
    try
        ok = file:set_cwd(WorkDir),
        case snmpc:compile(MibFile, [{outdir, OutDir}, {i, IncDirs} | Opts]) of
            {ok, _} -> ok;
            Error -> error({snmp_mib_failed, MibFile, Error})
        end
    after
        _ = file:set_cwd(OldCwd)
    end;

exec_step({snmp_hrl, BinFile, HrlFile}) ->
    ok = filelib:ensure_dir(HrlFile),
    MibName = filename:basename(BinFile, ".bin"),
    case snmpc_mib_to_hrl:convert(BinFile, HrlFile, MibName) of
        ok -> ok;
        Error -> error({snmp_hrl_failed, BinFile, Error})
    end;

exec_step({make_script, WorkDir, RelBase, Opts}) ->
    {ok, OldCwd} = file:get_cwd(),
    try
        ok = file:set_cwd(WorkDir),
        case systools:make_script(RelBase, Opts) of
            ok -> ok;
            {ok, _, _} -> ok;
            Error -> error({make_script_failed, RelBase, Error})
        end
    after
        _ = file:set_cwd(OldCwd)
    end;

%% The rule RELEASES.src of erts/start_scripts/Makefile.
exec_step({create_releases, ReleasesDir, RelFile}) ->
    ok = release_handler:create_RELEASES("%ERL_ROOT%", ReleasesDir, RelFile, []),
    ok = file:rename(filename:join(ReleasesDir, "RELEASES"),
                     filename:join(ReleasesDir, "RELEASES.src")).

compile_one({SrcFile, Opts}) ->
    OutDir = proplists:get_value(outdir, Opts, "."),
    ok = filelib:ensure_dir(filename:join(OutDir, "x")),
    case compile:file(SrcFile, [return_errors | Opts]) of
        {ok, _Mod} -> ok;
        {ok, _Mod, _Warnings} -> ok;
        Error -> error({compile_failed, SrcFile, Error})
    end.

queue_loop([]) ->
    receive
        {next, Pid} ->
            Pid ! done,
            queue_loop([])
    after 60000 -> ok
    end;
queue_loop([Item | Rest]) ->
    receive
        {next, Pid} ->
            Pid ! {item, Item},
            queue_loop(Rest)
    end.

worker_loop(Queue, Parent) ->
    Queue ! {next, self()},
    receive
        done ->
            Parent ! {worker_done, ok};
        {item, {SrcFile, _} = Item} ->
            try
                compile_one(Item),
                worker_loop(Queue, Parent)
            catch
                _:Reason ->
                    Parent ! {worker_err, {SrcFile, Reason}},
                    worker_loop(Queue, Parent)
            end
    end.

collect_workers(0, Acc) ->
    lists:reverse(Acc);
collect_workers(N, Acc) ->
    receive
        {worker_done, ok} ->
            collect_workers(N - 1, Acc);
        {worker_err, Err} ->
            collect_workers(N, [Err | Acc])
    end.

%% Compare all .beam files between SelfLibDir and RefLibDir per application.
%% Reports exact beam_lib:cmp matches, identical Code-chunk MD5 matches,
%% differing Code chunks, and missing/extra beams.
compare([SelfLibDir, RefLibDir]) ->
    SelfApps = list_apps(SelfLibDir),
    RefApps = list_apps(RefLibDir),
    AllNames = lists:usort(maps:keys(SelfApps) ++ maps:keys(RefApps)),
    io:format("~-18s ~5s ~5s ~6s ~7s ~6s ~5s ~5s~n",
              ["app", "self", "ref", "exact", "code_eq", "code!=", "miss", "extra"]),
    io:format("~s~n", [lists:duplicate(68, $-)]),
    Totals = lists:foldl(
        fun(App, {TS, TR, TE, TC, TD, TM, TX}) ->
            SDir = maps:get(App, SelfApps, undefined),
            RDir = maps:get(App, RefApps, undefined),
            SBeams = list_beams(SDir),
            RBeams = list_beams(RDir),
            Common = lists:sort([K || K <- maps:keys(SBeams), maps:is_key(K, RBeams)]),
            Miss = length([K || K <- maps:keys(RBeams), not maps:is_key(K, SBeams)]),
            Extra = length([K || K <- maps:keys(SBeams), not maps:is_key(K, RBeams)]),
            {Exact, CodeEq, CodeDiff, DiffNames} = lists:foldl(
                fun(Name, {E, C, D, DN}) ->
                    SF = maps:get(Name, SBeams),
                    RF = maps:get(Name, RBeams),
                    case beam_lib:cmp(SF, RF) of
                        ok ->
                            {E + 1, C + 1, D, DN};
                        {error, beam_lib, _} ->
                            case code_chunk_md5(SF) =:= code_chunk_md5(RF) of
                                true -> {E, C + 1, D, DN};
                                false -> {E, C, D + 1, [Name | DN]}
                            end
                    end
                end,
                {0, 0, 0, []},
                Common
            ),
            NS = maps:size(SBeams),
            NR = maps:size(RBeams),
            io:format("~-18s ~5B ~5B ~6B ~7B ~6B ~5B ~5B~n",
                      [App, NS, NR, Exact, CodeEq, CodeDiff, Miss, Extra]),
            case DiffNames of
                [] -> ok;
                _ ->
                    io:format("  code diffs in ~s: ~p~n", [App, lists:reverse(DiffNames)])
            end,
            {TS + NS, TR + NR, TE + Exact, TC + CodeEq, TD + CodeDiff, TM + Miss, TX + Extra}
        end,
        {0, 0, 0, 0, 0, 0, 0},
        AllNames
    ),
    {TS, TR, TE, TC, TD, TM, TX} = Totals,
    io:format("~s~n", [lists:duplicate(68, $-)]),
    io:format("~-18s ~5B ~5B ~6B ~7B ~6B ~5B ~5B~n",
              ["TOTAL", TS, TR, TE, TC, TD, TM, TX]),
    halt(0).

list_apps(LibDir) ->
    case file:list_dir(LibDir) of
        {ok, Entries} ->
            lists:foldl(
                fun(Entry, Acc) ->
                    Full = filename:join(LibDir, Entry),
                    case filelib:is_dir(Full) of
                        true ->
                            AppName = case string:split(Entry, "-", trailing) of
                                [Base, _Vsn] -> Base;
                                _ -> Entry
                            end,
                            Acc#{AppName => Full};
                        false ->
                            Acc
                    end
                end,
                #{},
                Entries
            );
        _ -> #{}
    end.

list_beams(undefined) ->
    #{};
list_beams(AppDir) ->
    Ebin = filename:join(AppDir, "ebin"),
    case file:list_dir(Ebin) of
        {ok, Files} ->
            lists:foldl(
                fun(F, Acc) ->
                    case filename:extension(F) of
                        ".beam" -> Acc#{F => filename:join(Ebin, F)};
                        _ -> Acc
                    end
                end,
                #{},
                Files
            );
        _ -> #{}
    end.

code_chunk_md5(BeamFile) ->
    case beam_lib:chunks(BeamFile, ["Code"]) of
        {ok, {_, [{"Code", Bin}]}} -> erlang:md5(Bin);
        _ -> error
    end.

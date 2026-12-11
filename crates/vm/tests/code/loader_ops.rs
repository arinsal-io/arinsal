use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, from_owned};

fn on_load_case(callback: &str, module: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping loader_ops on_load differential test");
        return;
    };
    let source = format!(
        "-module({module}). -on_load(init/0). -export([init/0,value/0]). init() -> {callback}. value() -> loaded."
    );
    let beam = reference.compile_named(module, &source, &[]).unwrap();
    let control_name = format!("{module}_control");
    let control_source = format!(
        "-module({control_name}). -export([run/1]). run(Bin) -> Prep=erlang:prepare_loading({module},Bin), case erlang:finish_loading([Prep]) of {{on_load,[{module}]}} -> Keep=try erlang:call_on_load_function({module}) =:= ok catch _:_ -> false end, true=erlang:finish_after_on_load({module},Keep), case Keep of true -> {{module,{module}}}; false -> {{error,on_load_failure}} end; Other -> Other end."
    );
    let control = reference
        .compile_named(&control_name, &control_source, &[])
        .unwrap();
    reference.load(&control_name, &control).unwrap();
    let expected = reference.call(&control_name, "run", &[OwnedTerm::Binary(beam.clone())]);

    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &control);
    let mut heap = arinsal_term::VecHeap::new();
    let argument = from_owned(&OwnedTerm::Binary(beam), &mut heap).unwrap();
    let actual = vm
        .eval_scheduled(&control_name, "run", &[argument], 2)
        .map(|result| CallResult::Ok(result.term))
        .unwrap_or_else(|error| CallResult::Exception {
            class: "error".into(),
            reason: OwnedTerm::Atom(format!("{error}")),
            stack_top: None,
        });
    compare(&actual, &expected, CompareMode::Exact).unwrap();
}

#[test]
fn loader_ops_on_load_returns_ok() {
    on_load_case("ok", "loader_ops_on_load_ok");
}

#[test]
fn loader_ops_on_load_returns_error() {
    on_load_case("error", "loader_ops_on_load_error");
}

#[test]
fn loader_ops_on_load_crashes() {
    on_load_case("erlang:error(on_load_crash)", "loader_ops_on_load_crash");
}

#[test]
fn prepare_loading_rejects_a_mismatched_module_name_like_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping prepare_loading module-name differential test");
        return;
    };
    let beam = reference
        .compile_named(
            "loader_ops_object_name",
            "-module(loader_ops_object_name). -export([run/0]). run() -> ok.",
            &[],
        )
        .unwrap();
    let args = [
        OwnedTerm::atom("loader_ops_requested_name"),
        OwnedTerm::Binary(beam),
    ];
    let expected = reference.call("erts_internal", "prepare_loading", &args);
    let mut vm = crate::common::node();
    let mut heap = arinsal_term::VecHeap::new();
    let terms = args.map(|arg| from_owned(&arg, &mut heap).unwrap());
    let actual = vm
        .eval_scheduled("erts_internal", "prepare_loading", &terms, 1)
        .unwrap()
        .term;
    compare(&CallResult::Ok(actual), &expected, CompareMode::Exact).unwrap();
}

#[test]
fn loader_ops_bif3_guard_matches_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping loader_ops bif3 differential test");
        return;
    };
    let module = "loader_ops_bif3";
    let source = format!(
        "-module({module}). -export([run/3]). run(Value,Min,Max) when is_integer(Value,Min,Max) -> true; run(_,_,_) -> false."
    );
    let beam = reference.compile_named(module, &source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    for inputs in [
        [OwnedTerm::Int(5), OwnedTerm::Int(1), OwnedTerm::Int(9)],
        [OwnedTerm::Int(0), OwnedTerm::Int(1), OwnedTerm::Int(9)],
    ] {
        let expected = reference.call(module, "run", &inputs);
        let mut heap = arinsal_term::VecHeap::new();
        let args = inputs
            .iter()
            .map(|term| from_owned(term, &mut heap).unwrap())
            .collect::<Vec<Term>>();
        let actual = vm
            .eval_scheduled(module, "run", &args, 2)
            .map(|result| CallResult::Ok(result.term))
            .unwrap_or_else(|error| CallResult::Exception {
                class: "error".into(),
                reason: OwnedTerm::Atom(format!("{error}")),
                stack_top: None,
            });
        compare(&actual, &expected, CompareMode::Exact).unwrap();
    }
}

#[test]
fn loader_ops_file_and_generated_literals_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping loader literal differential test");
        return;
    };
    let module = "loader_ops_literals";
    let source = r#"
-module(loader_ops_literals).
-export([run/1]).
run(Value) ->
    Big = 123456789012345678901234567890,
    Fun = fun stamp/0,
    Map = #{Big => Fun, <<"file literal key">> => Value},
    {(maps:get(Big, Map))(), maps:get(<<"file literal key">>, Map), maps:is_key(Big, Map)}.
stamp() -> <<"file literal result">>.
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[OwnedTerm::Int(17)]);
    let actual = crate::common::peer_eval(
        &[],
        &[&beam],
        "begin {ok,B} = file:read_file(code:where_is_file(\"loader_ops_literals.beam\")),
         P = erlang:prepare_loading(loader_ops_literals, B), ok = erlang:finish_loading([P]),
         loader_ops_literals:run(17) end",
    );
    compare(&CallResult::Ok(actual), &expected, CompareMode::Exact).unwrap();
}

/// The `beam_load_report_error` reports of `BeamLoadError*` sites in `erts_prepare_loading` and
/// `load_code`: the text the logger receives, against `erl`'s.
#[test]
fn prepare_loading_load_error_reports_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping load error report differential test");
        return;
    };
    let module = "load_error_probe";
    let source = r#"
-module(load_error_probe).
-export([run/0, log/2]).
log(#{msg := {Format, Args}}, #{config := #{to := To}}) ->
    To ! {report, lists:flatten(io_lib:format(Format, Args))};
log(_, _) -> ok.
run() ->
    {ok, Tokens, _} = erl_scan:string("-module(lem). -export([f/1]). f(X) -> X + 1."),
    Forms = split(Tokens, []),
    {ok, lem, Beam} = compile:forms([begin {ok, F} = erl_parse:parse_form(T), F end || T <- Forms]),
    {ok, _, Chunks} = beam_lib:all_chunks(Beam),
    <<Info:32, Rest/binary>> = proplists:get_value("Code", Chunks),
    %% Opcode 0 after `func_info`: the chain holds the `int_func_start` the transformations
    %% are waiting on, so the report names it.
    <<Header:Info/binary, Pre:10/binary, _, Ops/binary>> = Rest,
    Code = <<Info:32, Header/binary, Pre/binary, 0, Ops/binary>>,
    {ok, Bad} = beam_lib:build_module([{K, if K =:= "Code" -> Code; true -> V end} || {K, V} <- Chunks]),
    BadMetadata = [begin
        {ok, Object} = beam_lib:build_module([{Chunk, <<0>>} | lists:keydelete(Chunk, 1, Chunks)]),
        Object
    end || Chunk <- ["Attr", "CInf"]],
    ok = logger:add_handler(load_error_probe, load_error_probe, #{config => #{to => self()}}),
    %% The default handler would print the reports into the caller's output.
    Default = [L || {ok, #{level := L}} <- [logger:get_handler_config(default)]],
    [ok = logger:set_handler_config(default, level, none) || _ <- Default],
    %% The reference node runs with `-kernel logger_level emergency`.
    #{level := Primary} = logger:get_primary_config(),
    ok = logger:set_primary_config(level, error),
    Results = [erlang:prepare_loading(lem, Bad), erlang:prepare_loading(other_name, Beam) |
               [erlang:prepare_loading(lem, Object) || Object <- BadMetadata]],
    Reports = [receive {report, R} -> R after 5000 -> timeout end || _ <- Results],
    ok = logger:remove_handler(load_error_probe),
    ok = logger:set_primary_config(level, Primary),
    [ok = logger:set_handler_config(default, level, L) || L <- Default],
    {Results, Reports}.
split([], []) -> [];
split([{dot, _} = Dot | Rest], Acc) -> [lists:reverse([Dot | Acc]) | split(Rest, [])];
split([Token | Rest], Acc) -> split(Rest, [Token | Acc]).
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let actual = crate::common::peer_eval(&[], &[&beam], "load_error_probe:run()");
    compare(&CallResult::Ok(actual), &expected, CompareMode::Exact).unwrap();
}

/// The `beam_load_report_error` reports of the `BeamLoadError*` sites inside
/// `beam_load_emit_op` (jit/asm_load.c) and the labels it defines, on a module whose code
/// bytes are patched: the fail label of `i_plus` given the tags `u` and `x` (asm_load.c:503)
/// and the entry label defined again as 1 (asm_load.c:525), against `erl`'s.
#[test]
fn emit_op_load_error_reports_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping emit_op load error differential test");
        return;
    };
    let module = "emit_error_probe";
    let source = r#"
-module(emit_error_probe).
-export([run/0, log/2]).
log(#{msg := {Format, Args}}, #{config := #{to := To}}) ->
    To ! {report, lists:flatten(io_lib:format(Format, Args))};
log(_, _) -> ok.
patch(Chunks, From, To) ->
    Code = proplists:get_value("Code", Chunks),
    [{Pos, _} | _] = binary:matches(Code, From),
    <<Pre:Pos/binary, _:(byte_size(From))/binary, Post/binary>> = Code,
    New = <<Pre/binary, To/binary, Post/binary>>,
    {ok, Bad} = beam_lib:build_module([{K, if K =:= "Code" -> New; true -> V end} || {K, V} <- Chunks]),
    Bad.
run() ->
    {ok, Tokens, _} = erl_scan:string("-module(lem). -export([f/1]). f(X) -> X + 1."),
    Forms = split(Tokens, []),
    {ok, lem, Beam} = compile:forms([begin {ok, F} = erl_parse:parse_form(T), F end || T <- Forms]),
    {ok, _, Chunks} = beam_lib:all_chunks(Beam),
    %% `gc_bif2` (125) with the fail label `{f,0}` (5) and live `{u,1}` (16); `label` (1) of
    %% the entry label `{u,2}` (32).
    Patches = [{<<125, 5, 16>>, <<125, 0, 16>>}, {<<125, 5, 16>>, <<125, 3, 16>>},
               {<<1, 32>>, <<1, 16>>}],
    ok = logger:add_handler(emit_error_probe, emit_error_probe, #{config => #{to => self()}}),
    Default = [L || {ok, #{level := L}} <- [logger:get_handler_config(default)]],
    [ok = logger:set_handler_config(default, level, none) || _ <- Default],
    #{level := Primary} = logger:get_primary_config(),
    ok = logger:set_primary_config(level, error),
    Results = [begin
                   R = erlang:prepare_loading(lem, patch(Chunks, From, To)),
                   Report = receive {report, Text} -> Text after 1000 -> none end,
                   {is_reference(R) orelse R, Report}
               end || {From, To} <- Patches],
    ok = logger:remove_handler(emit_error_probe),
    ok = logger:set_primary_config(level, Primary),
    [ok = logger:set_handler_config(default, level, L) || L <- Default],
    Results.
split([], []) -> [];
split([{dot, _} = Dot | Rest], Acc) -> [lists:reverse([Dot | Acc]) | split(Rest, [])];
split([Token | Rest], Acc) -> split(Rest, [Token | Acc]).
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let actual = crate::common::peer_eval(&[], &[&beam], "emit_error_probe:run()");
    compare(&CallResult::Ok(actual), &expected, CompareMode::Exact).unwrap();
}

/// A module whose entry label is patched to 0: `emit_label` binds `rawLabels[0]`, a default
/// `Label()`; the code holder hands the bind error to the error handler
/// (`BeamAssemblerCommon::handleError`), which only `ASSERT`s, so release erl loads the module
/// with no report. A debug build stops at that `ASSERT`, as erts' debug emulator does.
#[cfg_attr(
    debug_assertions,
    ignore = "erts ASSERTs in handleError in a debug build; the reference erl is a release build"
)]
#[test]
fn label_zero_loads_as_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping label 0 differential test");
        return;
    };
    let module = "label_zero_probe";
    let source = r#"
-module(label_zero_probe).
-export([run/0, log/2]).
log(#{msg := {Format, Args}}, #{config := #{to := To}}) ->
    To ! {report, lists:flatten(io_lib:format(Format, Args))};
log(_, _) -> ok.
patch(Chunks, From, To) ->
    Code = proplists:get_value("Code", Chunks),
    [{Pos, _} | _] = binary:matches(Code, From),
    <<Pre:Pos/binary, _:(byte_size(From))/binary, Post/binary>> = Code,
    New = <<Pre/binary, To/binary, Post/binary>>,
    {ok, Bad} = beam_lib:build_module([{K, if K =:= "Code" -> New; true -> V end} || {K, V} <- Chunks]),
    Bad.
run() ->
    {ok, Tokens, _} = erl_scan:string("-module(lem). -export([f/1]). f(X) -> X + 1."),
    Forms = split(Tokens, []),
    {ok, lem, Beam} = compile:forms([begin {ok, F} = erl_parse:parse_form(T), F end || T <- Forms]),
    {ok, _, Chunks} = beam_lib:all_chunks(Beam),
    %% `label` (1) of the entry label `{u,2}` (32) patched to `{u,0}` (0).
    Patches = [{<<1, 32>>, <<1, 0>>}],
    ok = logger:add_handler(label_zero_probe, label_zero_probe, #{config => #{to => self()}}),
    Default = [L || {ok, #{level := L}} <- [logger:get_handler_config(default)]],
    [ok = logger:set_handler_config(default, level, none) || _ <- Default],
    #{level := Primary} = logger:get_primary_config(),
    ok = logger:set_primary_config(level, error),
    Results = [begin
                   R = erlang:prepare_loading(lem, patch(Chunks, From, To)),
                   Report = receive {report, Text} -> Text after 1000 -> none end,
                   {is_reference(R) orelse R, Report}
               end || {From, To} <- Patches],
    ok = logger:remove_handler(label_zero_probe),
    ok = logger:set_primary_config(level, Primary),
    [ok = logger:set_handler_config(default, level, L) || L <- Default],
    Results.
split([], []) -> [];
split([{dot, _} = Dot | Rest], Acc) -> [lists:reverse([Dot | Acc]) | split(Rest, [])];
split([Token | Rest], Acc) -> split(Rest, [Token | Acc]).
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let actual = crate::common::peer_eval(&[], &[&beam], "label_zero_probe:run()");
    compare(&CallResult::Ok(actual), &expected, CompareMode::Exact).unwrap();
}

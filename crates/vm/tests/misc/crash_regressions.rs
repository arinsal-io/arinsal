//! Regressions for VM crashes found by the erts suite run: a handler installed after a failing
//! BIF that exhausted the slice, and a stack trace whose arguments are a deeply nested term.

use arinsal_difftest::child::CommandExt as _;
use std::path::Path;

use arinsal_difftest::{CallResult, RefErl, ScratchDir};
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(crash_reg).
-export([limit_catch/0, limit_try/0, limit_class/0, deep_args/0, bad_terms/0, bad_node_terms/0]).

%% A negative maximum bignum minus one fails with system_limit after a huge reduction
%% charge; the handler must still see x0-x3 and keep the saved stack trace alive.
limit_catch() ->
    M = -erlang:system_info(max_integer),
    {'EXIT', {Reason, Stack}} = (catch M - 1),
    {Reason, is_list(Stack)}.
limit_try() ->
    M = -erlang:system_info(max_integer),
    try M - 1 catch C:E:S -> {C, E, is_list(S), length(S) > 0} end.
limit_class() ->
    M = -erlang:system_info(max_integer),
    try M - 1 catch C:E -> {C, E} end.

nest(0, Acc) -> Acc;
nest(N, Acc) -> nest(N - 1, [Acc, $a]).

%% Rebuilding the stack trace used to deep-clone the 300000-level argument and overflow the
%% native stack.
deep_args() ->
    A = [[nest(300000, []), oops]],
    erlang:yield(),
    try erlang:list_to_binary(A) catch error:E:S -> [{M, F, _, _} | _] = S, {E, M, F} end.

%% binary_SUITE:bad_terms/1: a truncated or bit-flipped external term must fail without leaving
%% the partial term in a heap fragment that the collection after the BIF treats as live. The
%% deterministic option keeps both runtimes' map encodings byte-identical. The [safe] result is
%% exercised but not tallied because it depends on each VM's atom table.
bad_terms() ->
    Terms = [{a, b, [1, 2, 3], "abc", <<1, 2, 3>>, 1.5, #{a => 1, b => [x]}},
             lists:seq(1, 100), <<1:3>>, 1 bsl 100, [<<"x">> | y],
             binary:copy(<<"0123456789">>, 20)],
    lists:foldl(fun(T, Acc) -> corrupt(T, Acc) end, {0, 0}, Terms).

%% Pids, references and funs encode differently on each node, so only the absence of a crash
%% is compared.
bad_node_terms() ->
    Terms = [{self(), make_ref()}, [make_ref() || _ <- lists:seq(1, 20)], {fun() -> ok end, self()}],
    _ = lists:foldl(fun(T, Acc) -> corrupt(T, Acc) end, {0, 0}, Terms),
    ok.
corrupt(Term, Acc0) ->
    Bin = term_to_binary(Term, [deterministic]),
    Acc = corrupter(Bin, size(Bin) - 1, Acc0),
    CBin = term_to_binary(Term, [compressed, deterministic]),
    corrupter(CBin, size(CBin) - 1, Acc).
corrupter(Bin, Pos, Acc0) when Pos >= 0 ->
    {Short, Rest} = split_binary(Bin, Pos),
    Acc1 = tally(Short, tally(list_to_binary([Short]), Acc0)),
    <<Byte, Tail/binary>> = Rest,
    Acc = lists:foldl(fun(M, A) -> tally(<<Short/binary, (Byte bxor M), Tail/binary>>, A) end,
                      Acc1, [1, 2, 4, 8, 16, 32, 64, 128, 255]),
    corrupter(Bin, Pos - 1, Acc);
corrupter(_, _, Acc) -> Acc.
tally(Bin, {Ok, Bad}) ->
    Default = try binary_to_term(Bin), true catch error:_ -> false end,
    _ = try binary_to_term(Bin, [safe]) catch error:_ -> error end,
    case Default of
        true -> {Ok + 1, Bad};
        false -> {Ok, Bad + 1}
    end.
"#;

#[test]
fn crashes_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping crash regression test");
        return;
    };
    let beam = reference.compile_named("crash_reg", SOURCE, &[]).unwrap();
    reference.load("crash_reg", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    for function in [
        "limit_catch",
        "limit_try",
        "limit_class",
        "deep_args",
        "bad_terms",
        "bad_node_terms",
    ] {
        let expected = reference.call("crash_reg", function, &[]);
        let actual = vm
            .eval_scheduled("crash_reg", function, &[], 1)
            .map(|result| result.term)
            .unwrap_or_else(|error| panic!("{function}: VM error {error:?}"));
        assert_eq!(expected, CallResult::Ok(actual), "{function}");
    }
}

#[test]
fn system_process_exit_crash_dump_matches_otp() {
    fn exit_slogan(program: &Path) -> Vec<u8> {
        let scratch = ScratchDir::new("system-process-exit");
        let dump = scratch.path().join("erl_crash.dump");
        let output = arinsal_difftest::child::timeout()
            .arg("60")
            .arg(program)
            .args([
                "+S",
                "1",
                "-noshell",
                "-eval",
                "true = exit(whereis(erts_code_purger), kill), receive after 5000 -> halt(23) end.",
            ])
            .env("ERL_CRASH_DUMP", &dump)
            .output_polled()
            .expect("run system process exit probe");
        assert_eq!(
            output.status.code(),
            Some(1),
            "{program:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let dump = std::fs::read(dump).expect("read crash dump");
        dump.split(|&byte| byte == b'\n')
            .find(|line| line.starts_with(b"Slogan: "))
            .expect("crash dump slogan")
            .to_vec()
    }

    let arinsal = crate::common::arinsal_binary().expect("build arinsal first");
    assert_eq!(exit_slogan(&arinsal), exit_slogan(Path::new("erl")));
}

#[test]
fn crash_dump_byte_limit_matches_otp() {
    fn limited_dump(program: &Path) -> Vec<u8> {
        let scratch = ScratchDir::new("crash-dump-byte-limit");
        let dump = scratch.path().join("erl_crash.dump");
        let output = arinsal_difftest::child::timeout()
            .arg("60")
            .arg(program)
            .args([
                "+S",
                "1",
                "-noshell",
                "-eval",
                "erlang:halt(\"diagnostic layering differential probe\").",
            ])
            .env("ERL_CRASH_DUMP", &dump)
            .env("ERL_CRASH_DUMP_SECONDS", "-1")
            .env("ERL_CRASH_DUMP_BYTES", "64")
            .output_polled()
            .expect("run limited crash dump probe");
        assert_eq!(output.status.code(), Some(1), "{program:?}");

        let dump = std::fs::read(dump).expect("read limited dump");
        let marker = b"\n=abort:CRASH DUMP SIZE LIMIT REACHED\n";
        assert_eq!(dump.len(), 64 + marker.len(), "{program:?}");
        assert_eq!(&dump[64..], marker, "{program:?}");
        let mut lines = dump.splitn(3, |&byte| byte == b'\n');
        assert_eq!(lines.next(), Some(b"=erl_crash_dump:0.5".as_slice()));
        assert_eq!(lines.next().unwrap().len(), 24, "ctime output");
        lines.next().unwrap().to_vec()
    }

    let arinsal = crate::common::arinsal_binary().expect("build arinsal first");
    assert_eq!(limited_dump(&arinsal), limited_dump(Path::new("erl")));
}

#[test]
fn break_info_reports_match_otp() {
    fn reports(program: &Path) -> Vec<u8> {
        let output = arinsal_difftest::child::timeout()
            .arg("60")
            .arg(program)
            .args([
                "+S",
                "1",
                "-noshell",
                "-eval",
                r#"
                true = register(print_info_probe, self()),
                Port = open_port({spawn_executable, "/bin/cat"}, [binary]),
                true = register(print_info_probe_port, Port),
                Procs = erlang:system_info(procs),
                {_,_} = binary:match(Procs, <<"\nName: print_info_probe\n">>),
                {_,_} = binary:match(Procs, <<"\nRegistered as: print_info_probe_port\n">>),
                true = port_close(Port),
                Loaded = erlang:system_info(loaded),
                [<<"Current code: ", Current/binary>>, <<"Old code: 0">> | _] =
                    binary:split(Loaded, <<10>>, [global]),
                true = binary_to_integer(Current) > 0,
                <<"=node:'nonode@nohost'\n=no_distribution\n">> = erlang:system_info(dist),
                Info = erlang:system_info(info),
                Sections = [Line || <<"=", _/binary>> = Line <-
                                        binary:split(Info, <<10>>, [global])],
                [<<"=memory">> | _] = Sections,
                true = lists:member(<<"=allocator:sys_alloc">>, Sections),
                io:put_chars(lists:join(10, Sections)),
                halt().
                "#,
            ])
            .output_polled()
            .expect("run break info probe");
        assert_eq!(
            output.status.code(),
            Some(0),
            "{program:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    let arinsal = crate::common::arinsal_binary().expect("build arinsal first");
    assert_eq!(reports(&arinsal), reports(Path::new("erl")));
}

/// erl_crash_dump.c (erl_crash_dump_v): with ERTS_HAVE_TRY_CATCH every scheduler block is
/// printed under ERTS_SYS_TRY_CATCH right after "Calling Thread", and a fault prints
/// `** crashed **` after the block's last field, `Current Process Limited Stack Trace:`, before
/// the next section. The layout of the scheduler and run queue sections (field names, stack
/// trace functions, section order) up to `=memory` must match OTP's, and no catch fired.
#[test]
fn crash_dump_scheduler_blocks_match_otp() {
    fn scheduler_sections(program: &Path) -> Vec<String> {
        let scratch = ScratchDir::new("crash-dump-scheduler-blocks");
        let dump = scratch.path().join("erl_crash.dump");
        let output = arinsal_difftest::child::timeout()
            .arg("60")
            .arg(program)
            .args([
                "+S",
                "1",
                "+SDcpu",
                "1",
                "+SDio",
                "1",
                "-noshell",
                "-eval",
                "erlang:halt(\"scheduler block probe\").",
            ])
            .env("ERL_CRASH_DUMP", &dump)
            .env("ERL_CRASH_DUMP_SECONDS", "-1")
            .output_polled()
            .expect("run scheduler block probe");
        assert_eq!(output.status.code(), Some(1), "{program:?}");
        let dump =
            String::from_utf8_lossy(&std::fs::read(dump).expect("read crash dump")).into_owned();
        let lines: Vec<&str> = dump
            .lines()
            .skip_while(|line| !line.starts_with("Calling Thread: "))
            .take_while(|line| *line != "=memory")
            .collect();
        assert!(!lines.contains(&"** crashed **"), "{program:?}: {lines:#?}");
        // The current process's stack trace closes its scheduler block.
        let trace = lines
            .iter()
            .position(|line| *line == "Current Process Limited Stack Trace:")
            .unwrap_or_else(|| panic!("{program:?}: no stack trace: {lines:#?}"));
        let next = trace
            + 1
            + lines[trace + 1..]
                .iter()
                .position(|line| !line.starts_with("0x"))
                .expect("a section follows the scheduler block");
        assert!(lines[next].starts_with('='), "{program:?}: {}", lines[next]);
        // Values (flags, lengths, addresses) differ between runs; field names, section
        // headers and the functions of the stack trace do not. The offset in a function's
        // native code (`+ 604`) is the length of our code, not of erts'
        // (docs/runtime/jit-slot-pair-moves.md).
        lines
            .iter()
            .map(|line| {
                if line.starts_with('=') {
                    (*line).to_owned()
                } else if line.starts_with("0x") {
                    let function = line.find(" (").map_or("", |at| &line[at..]);
                    let function = function
                        .split_once(" + ")
                        .map_or(function, |(name, _)| name);
                    format!("<sp>:SReturn addr <cp>{function}")
                } else {
                    line.split_once(':')
                        .map_or(*line, |(field, _)| field)
                        .to_owned()
                }
            })
            .collect()
    }

    let arinsal = crate::common::arinsal_binary().expect("build arinsal first");
    assert_eq!(
        scheduler_sections(&arinsal),
        scheduler_sections(Path::new("erl"))
    );
}

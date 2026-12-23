//! Local pid identifiers against erl 29.1.1: process-table layout, printing,
//! ordering, hashing, external format and `next_pid` wrap.

use arinsal_difftest::child::CommandExt as _;
use similar_asserts::assert_eq;
use std::path::{Path, PathBuf};
use std::process::Command;

const SOURCE: &str = r#"
-module(pid_layout_diff).
-export([main/0, laps/0, laps_released/0, table_memory/0, heap_memory/0, peer_start/0, named_roundtrip/0, peer_roundtrip/0]).

main() ->
    erts_debug:set_internal_state(available_internal_state, true),
    Limit = erlang:system_info(process_limit),
    show(limit, Limit),
    show(boot, [{P, name(P)} || P <- lists:sublist(processes(), 8)]),
    show(next, erts_debug:get_internal_state(next_pid)),
    %% Wrap past the table size: the reused slot's data grows by the table size.
    show(set_table, erts_debug:set_internal_state(next_pid, Limit)),
    spawn_batch(wrap_table, 4),
    show(set_mid, erts_debug:set_internal_state(next_pid, 100000000)),
    spawn_batch(mid, 2),
    %% Number overflow carries into the serial.
    show(set_num, erts_debug:set_internal_state(next_pid, (1 bsl 28) - 3)),
    spawn_batch(num_wrap, 4),
    show(after_num, erts_debug:get_internal_state(next_pid)),
    %% Data wraps at 60 bits and skips the invalid data.
    show(set_data, erts_debug:set_internal_state(next_pid, (1 bsl 60) - 3)),
    spawn_batch(data_wrap, 4),
    Fixed = [list_to_pid(S) || S <- ["<0.0.0>", "<0.7.0>", "<0.131071.0>", "<0.131072.0>",
                                     "<0.1048575.0>", "<0.1048576.0>", "<0.268435455.0>",
                                     "<0.1.1>", "<0.5.4294967295>", "<0.268435455.4294967295>"]],
    show(sorted, lists:sort(lists:reverse(Fixed) ++ [self()])),
    show(compare, [{A < B, A == B} || A <- Fixed, B <- Fixed]),
    [show(fixed, describe(P)) || P <- Fixed],
    show(bad_number, reason(fun() -> list_to_pid("<0.268435456.0>") end)),
    show(bad_serial, reason(fun() -> list_to_pid("<0.1.4294967296>") end)),
    Keys = [list_to_pid("<0." ++ integer_to_list(N) ++ ".0>") || N <- lists:seq(1, 200, 3)],
    Map = maps:from_list([{K, N} || {K, N} <- lists:zip(Keys, lists:seq(1, length(Keys)))]),
    show(map_order, maps:values(Map)),
    show(set_order, [index_of(K, Keys) || K <- sets:to_list(sets:from_list(Keys, [{version, 2}]))]),
    ok.

%% Four laps of a 1,024 slot table by processes that end at once, with every 50th kept until
%% later, so the free identifier ring holds data of several laps out of order.
laps() ->
    erts_debug:set_internal_state(available_internal_state, true),
    show(set, erts_debug:set_internal_state(next_pid, 4096)),
    lap(4000, []).

%% Laps of a 65,536 slot table with pauses in which the table gives back what it does not use.
laps_released() ->
    erts_debug:set_internal_state(available_internal_state, true),
    show(set, erts_debug:set_internal_state(next_pid, 1 bsl 20)),
    Kept = lists:foldl(fun(_, Ks) ->
        {K, Crc} = many(50000, [], 0),
        show(crc, Crc), show(kept, [pid_to_list(P) || P <- K]),
        timer:sleep(1300),
        case Ks of [K1, _ | _] -> [stop(P) || P <- K1]; _ -> ok end,
        [K | Ks]
    end, [], [1, 2, 3, 4]),
    show(alive, [is_process_alive(P) || K <- Kept, P <- K]),
    show(order, erlang:crc32(pid_to_list(self()) ++ [pid_to_list(P) || P <- processes(), lists:member(P, hd(Kept))])).

many(0, Kept, Crc) -> {Kept, Crc};
many(N, Kept, Crc) when N rem 1000 =:= 0 ->
    P = spawn(fun() -> receive stop -> ok end end),
    many(N - 1, [P | Kept], erlang:crc32(Crc, pid_to_list(P)));
many(N, Kept, Crc) ->
    {P, Ref} = spawn_monitor(fun() -> ok end),
    receive {'DOWN', Ref, process, P, normal} -> ok end,
    many(N - 1, Kept, erlang:crc32(Crc, pid_to_list(P))).

%% Resident KiB before every page of the process table is used, and some time after.
table_memory() ->
    many(1000, [], 0),
    Before = resident(),
    many(150000, [], 0),
    timer:sleep(2500),
    show(memory, {Before, resident()}).

%% Resident KiB while 300 processes hold heaps of 100 KiB, and after every third is gone.
heap_memory() ->
    Ps = [spawn(fun() -> L = lists:seq(1, 6000), garbage_collect(), receive stop -> hd(L) end end)
          || _ <- lists:seq(1, 300)],
    [{message_queue_len, 0} = process_info(P, message_queue_len) || P <- Ps],
    timer:sleep(500),
    Before = resident(),
    lists:foldl(fun(P, N) -> N rem 3 =:= 0 andalso stop(P), N + 1 end, 0, Ps),
    timer:sleep(3500),
    show(memory, {Before, resident()}).

resident() ->
    {ok, B} = file:read_file("/proc/self/statm"),
    list_to_integer(lists:nth(2, string:lexemes(binary_to_list(B), " "))) * 4.

lap(0, Kept) -> show(kept, [pid_to_list(P) || P <- Kept]);
lap(N, Kept) when N rem 50 =:= 0 ->
    P = spawn(fun() -> receive stop -> ok end end),
    show(kept, pid_to_list(P)),
    case Kept of
        [K1, K2, K3 | Rest] when N rem 200 =:= 0 -> stop(K2), stop(K3), lap(N - 1, [P, K1 | Rest]);
        _ -> lap(N - 1, [P | Kept])
    end;
lap(N, Kept) ->
    {P, Ref} = spawn_monitor(fun() -> ok end),
    receive {'DOWN', Ref, process, P, normal} -> ok end,
    show(pid, pid_to_list(P)),
    lap(N - 1, Kept).

stop(P) ->
    Ref = monitor(process, P), P ! stop,
    receive {'DOWN', Ref, process, P, normal} -> ok end.

peer_start() ->
    {ok, Peer, Node} = peer:start_link(#{
        name => peer_parent_child_test,
        host => "127.0.0.1",
        longnames => true,
        args => ["-setcookie", "peer_parent_cookie", "-kernel", "inet_dist_use_interface", "{127,0,0,1}"]
    }),
    io:format("PL peer ~p~n", [Node]),
    ok = peer:stop(Peer).

named_roundtrip() ->
    R = make_ref(), P = self(), Port = open_port({spawn, "cat"}, []),
    ZeroCreation = fun(Bin) ->
        Size = byte_size(Bin) - 4,
        <<Prefix:Size/binary, _Creation:32>> = Bin,
        <<Prefix/binary, 0:32>>
    end,
    Result = {binary_to_term(term_to_binary(R)) =:= R,
              binary_to_term(term_to_binary(P)) =:= P,
              binary_to_term(term_to_binary(Port)) =:= Port,
              binary_to_term(ZeroCreation(term_to_binary(R))) =:= R,
              binary_to_term(ZeroCreation(term_to_binary(P))) =:= P,
              binary_to_term(ZeroCreation(term_to_binary(Port))) =:= Port},
    true = port_close(Port),
    Result.

peer_roundtrip() ->
    {ok, Peer, Node} = peer:start_link(#{name => refs_roundtrip_peer,
        host => "127.0.0.1", longnames => true,
        args => ["-setcookie", "refs_roundtrip_cookie", "-kernel",
                 "inet_dist_use_interface", "{127,0,0,1}"]}),
    R = make_ref(), P = self(), Port = open_port({spawn, "cat"}, []),
    {R2, P2, Port2} = erpc:call(Node, erlang, binary_to_term, [term_to_binary({R, P, Port})]),
    RemoteRef = erpc:call(Node, erlang, make_ref, []),
    RemoteLocal = binary_to_term(term_to_binary(RemoteRef)) =:= RemoteRef,
    RemoteBack = erpc:call(Node, erlang, binary_to_term, [term_to_binary(RemoteRef)]),
    Result = {R2 =:= R, P2 =:= P, Port2 =:= Port,
              RemoteLocal, RemoteBack =:= RemoteRef},
    true = port_close(Port),
    ok = peer:stop(Peer),
    Result.

spawn_batch(Tag, N) ->
    Ps = [spawn(fun() -> ok end) || _ <- lists:seq(1, N)],
    [show(Tag, describe(P)) || P <- Ps].

describe(P) ->
    {pid_to_list(P), erlang:phash2(P), erlang:phash2(P, 1000), erlang:phash(P, 1 bsl 27),
     term_to_binary(P), term_to_binary(P, [{minor_version, 1}]),
     binary_to_term(term_to_binary(P)) =:= P, list_to_pid(pid_to_list(P)) =:= P,
     erlang:phash2({P, [P]})}.

name(P) ->
    case process_info(P, registered_name) of
        {registered_name, N} -> N;
        _ -> element(2, process_info(P, initial_call))
    end.

reason(F) ->
    try F() catch Class:Reason -> {Class, Reason} end.

index_of(K, Keys) -> length(lists:takewhile(fun(X) -> X =/= K end, Keys)).

show(Tag, Value) -> io:format("PL ~p ~w~n", [Tag, Value]).
"#;

fn arinsal() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal")
}

fn compile(dir: &Path) -> bool {
    std::fs::create_dir_all(dir).unwrap();
    let source = dir.join("pid_layout_diff.erl");
    std::fs::write(&source, SOURCE).unwrap();
    match Command::new("erlc")
        .arg("-o")
        .arg(dir)
        .arg(&source)
        .status_polled()
    {
        Ok(status) => status.success(),
        Err(_) => false,
    }
}

fn run(program: &Path, flags: &[&str], dir: &Path, function: &str) -> String {
    let output = Command::new(program)
        .args(flags)
        .args(["-noshell", "-pa"])
        .arg(dir)
        .args(["-eval", &format!("pid_layout_diff:{function}(), halt().")])
        .output_polled()
        .unwrap_or_else(|error| panic!("run {}: {error}", program.display()));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{} {flags:?} failed: {}\n{stdout}",
        program.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    // The internal-state warning report is logged asynchronously; keep only results.
    stdout
        .lines()
        .filter(|line| line.starts_with("PL "))
        .map(|line| format!("{line}\n"))
        .collect()
}

fn check(flags: &[&str], name: &str, function: &str) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if !compile(&dir) {
        eprintln!("skipping: erlc is not available");
        return;
    }
    let bin = arinsal();
    assert!(bin.is_file(), "build arinsal_erl_main before this test");
    let expected = run(Path::new("erl"), flags, &dir, function);
    let actual = run(&bin, flags, &dir, function);
    for (line, (want, got)) in expected.lines().zip(actual.lines()).enumerate() {
        assert_eq!(got, want, "line {} differs for {flags:?}", line + 1);
    }
    assert_eq!(actual.lines().count(), expected.lines().count());
}

fn run_peer_parent(program: &Path, dir: &Path) -> String {
    let output = arinsal_difftest::child::timeout()
        .arg("45")
        .arg(program)
        .args([
            "-name",
            "peer_parent_regression@127.0.0.1",
            "-setcookie",
            "peer_parent_cookie",
            "-kernel",
            "inet_dist_use_interface",
            "{127,0,0,1}",
            "-noshell",
            "-pa",
        ])
        .arg(dir)
        .args(["-eval", "pid_layout_diff:peer_start(), halt()."])
        .output_polled()
        .expect("run peer parent regression");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{} failed: {}\n{stdout}",
        program.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
        .lines()
        .find(|line| line.starts_with("PL peer "))
        .unwrap_or_else(|| panic!("peer startup output missing:\n{stdout}"))
        .to_owned()
}

#[test]
fn pid_layout_matches_erl_default_table() {
    check(&[], "pid_layout_default", "main");
}

/// The free identifier ring over several laps (docs/runtime/resident-memory.md).
#[test]
fn pids_of_several_table_laps_match_erl() {
    check(&["+P", "1024", "+S", "1"], "pid_layout_laps", "laps");
}

/// The same with a table large enough to give memory back between the laps.
#[test]
fn pids_of_laps_match_erl_when_the_table_gives_memory_back() {
    let flags = ["+P", "65536", "+S", "1"];
    check(&flags, "pid_layout_laps_released", "laps_released");
}

/// The two KiB numbers `function` shows.
#[cfg(target_os = "linux")]
fn resident_before_and_after(function: &str) -> (usize, usize) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("pid_layout_{function}"));
    assert!(compile(&dir), "erlc is required for this test");
    let output = run(&arinsal(), &["+S", "1"], &dir, function);
    let kib: Vec<usize> = output
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|word| word.parse().ok())
        .collect();
    let [before, after] = kib[..] else {
        panic!("unexpected output {output}")
    };
    (before, after)
}

/// The heaps of processes that ended leave free blocks between those of others; the node gives
/// their pages back.
#[cfg(target_os = "linux")]
#[test]
fn a_node_gives_the_memory_of_free_heap_blocks_back() {
    let (before, after) = resident_before_and_after("heap_memory");
    assert!(after + 6 * 1024 < before, "{before} KiB, then {after} KiB");
}

/// 150,000 processes touch the 8 MiB of slots of the default table and 1.1 MiB of its ring; the
/// node gives the pages back, the last of them without further processes ending.
#[cfg(target_os = "linux")]
#[test]
fn a_node_gives_the_memory_of_empty_slots_back() {
    let (before, after) = resident_before_and_after("table_memory");
    assert!(after < before + 7 * 1024, "{before} KiB, then {after} KiB");
}

#[test]
fn peer_start_from_named_parent_matches_erl() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("pid_layout_peer_parent");
    assert!(compile(&dir), "erlc is required for this differential test");
    let expected = run_peer_parent(Path::new("erl"), &dir);
    let actual = run_peer_parent(&arinsal(), &dir);
    assert_eq!(actual, expected);
}

fn check_named_roundtrip(function: &str, name: &str) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    assert!(compile(&dir), "erlc is required for this differential test");
    let node_name = format!("{name}@127.0.0.1");
    let flags = [
        "-name",
        node_name.as_str(),
        "-setcookie",
        "refs_roundtrip_cookie",
        "-kernel",
        "inet_dist_use_interface",
        "{127,0,0,1}",
        "-noshell",
        "-pa",
    ];
    let eval = format!("io:format(\"RF ~w~n\", [pid_layout_diff:{function}()]), halt().");
    let run = |program: &Path| {
        let output = arinsal_difftest::child::timeout()
            .arg("120")
            .arg(program)
            .args(flags)
            .arg(&dir)
            .arg("-eval")
            .arg(&eval)
            .output_polled()
            .unwrap_or_else(|error| panic!("run {}: {error}", program.display()));
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "{} failed: {}\n{stdout}",
            program.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
            .lines()
            .find(|line| line.starts_with("RF "))
            .unwrap_or_else(|| panic!("round-trip output missing:\n{stdout}"))
            .to_owned()
    };
    assert_eq!(run(&arinsal()), run(Path::new("erl")), "{function}");
}

#[test]
fn named_node_local_pid_port_ref_etf_round_trips_match_erl() {
    check_named_roundtrip("named_roundtrip", "named_local_etf_roundtrip");
}

#[test]
fn named_node_peer_etf_round_trips_match_erl() {
    check_named_roundtrip("peer_roundtrip", "named_peer_etf_roundtrip");
}

#[test]
fn pid_layout_matches_erl_rounded_process_limit() {
    // +P 5000 rounds the table up to 8192 entries.
    check(&["+P", "5000"], "pid_layout_p5000", "main");
}

#[test]
fn pid_layout_matches_erl_legacy_process_table() {
    // `+P legacy` selects the legacy id search, whose reserved slots hold `erts_invalid_process`.
    check(&["+P", "legacy"], "pid_layout_legacy", "main");
}

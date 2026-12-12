use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::{EncodeOptions, decode, encode};
use similar_asserts::assert_eq;
use std::sync::Mutex;

use crate::common;

static PROFILE_TEST_LOCK: Mutex<()> = Mutex::new(());

fn compare(source: &str, module: &str, function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping {module}:{function} differential test");
        return;
    };
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, function, &[], 1).unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    assert_eq!(expected, CallResult::Ok(canonical));
}

fn compare_peer(source: &str, module: &str, function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping {module}:{function} differential test");
        return;
    };
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, function, &[]);
    let actual = crate::common::peer_eval(&[], &[&beam], &format!("{module}:{function}()"));
    assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn misc_bifs_ddll_static_driver_results_match_erts() {
    compare_peer(
        r#"-module(misc_bifs_ddll). -export([run/0]).
        run() -> {erl_ddll:loaded_drivers(),
                  erl_ddll:info("tcp_inet", linked_in_driver),
                  erl_ddll:info("tcp_inet", port_count),
                  erl_ddll:info("tcp_inet", processes),
                  erl_ddll:try_load("/missing", "tcp_inet", []),
                  %% The open_error code indexes the node's dlerror string table,
                  %% which depends on earlier failed loads in the same node.
                  case erl_ddll:try_load("/missing", "not_a_driver", []) of
                      {error, {open_error, N}} when N =< -10 -> open_error;
                      Other -> Other
                  end,
                  erl_ddll:try_unload("tcp_inet", []),
                  erl_ddll:format_error_int(pending_process),
                  begin R=erl_ddll:monitor(driver, {"tcp_inet", loaded}),
                        {is_reference(R), receive {'UP', R, driver, _, permanent} -> true
                                          after 0 -> false end} end}."#,
        "misc_bifs_ddll",
        "run",
    );
}

#[test]
fn misc_bifs_ddll_native_path_and_iolist_name_match_erts() {
    compare_peer(
        r#"-module(misc_bifs_ddll_native_path). -export([run/0]).
        run() ->
            Bin = <<"/unused">>,
            Size = byte_size(Bin),
            <<_:3, Unaligned:Size/binary>> = <<0:3, Bin/binary>>,
            Paths = [[], <<>>, ["/", ["/unused", [47, 92]]],
                     Unaligned, <<"/unused", 0, "ignored">>,
                     invalid_atom, ["/unused", 0], ["unused" | improper], <<1:1>>],
            [try erl_ddll:try_load(Path, ["tcp", <<"_inet">>, [0, $x]], []) of
                 Result -> Result
             catch error:Reason -> Reason end || Path <- Paths]."#,
        "misc_bifs_ddll_native_path",
        "run",
    );
}

#[test]
fn misc_bifs_ddll_demonitor_cancels_pending_driver_monitor_match_erts() {
    compare_peer(
        r#"-module(misc_bifs_ddll_demonitor). -export([run/0]).
        run() -> R = erl_ddll:monitor(driver, {"missing_driver", loaded}),
                 First = receive {'DOWN', R, driver, _, unloaded} -> down
                         after 0 -> missing end,
                 D = erl_ddll:demonitor(R),
                 {First, D, receive {'UP', R, driver, _, _} -> duplicate;
                                  {'DOWN', R, driver, _, _} -> duplicate
                            after 0 -> none end}."#,
        "misc_bifs_ddll_demonitor",
        "run",
    );
}

#[test]
fn misc_bifs_ddll_missing_driver_fails_with_formattable_open_error() {
    if !common::isolate_dyld_environment(
        "misc_bifs_ddll_missing_driver_fails_with_formattable_open_error",
    ) {
        return;
    }
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping missing-driver differential test");
        return;
    };
    let source = r#"-module(misc_bifs_missing_driver). -export([run/0]).
        run() -> case erl_ddll:try_load("/tmp", "arinsal_missing_driver", []) of
                      %% The code indexes the dlerror string table, which is
                      %% shared by every VM in this test process.
                      {error, {open_error, N} = E} when N =< -10 ->
                          {open_error, erl_ddll:format_error_int(E)};
                      Other -> Other
                  end."#;
    let beam = reference
        .compile_named("misc_bifs_missing_driver", source, &[])
        .unwrap();
    reference.load("misc_bifs_missing_driver", &beam).unwrap();
    let expected = reference.call("misc_bifs_missing_driver", "run", &[]);
    let actual = crate::common::peer_eval(&[], &[&beam], "misc_bifs_missing_driver:run()");
    assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn misc_bifs_ddll_open_error_formats_as_a_string() {
    compare_peer(
        r#"-module(misc_bifs_ddll_open_error). -export([run/0]).
        run() -> S = erl_ddll:format_error_int({open_error, -10}),
                 true = is_list(S),
                 true = length(S) > 0,
                 true = lists:all(fun(C) -> is_integer(C) andalso C >= 0 andalso C =< 255 end, S),
                 formatted."#,
        "misc_bifs_ddll_open_error",
        "run",
    );
}

#[test]
fn misc_bifs_system_profile_and_tags_match_erts() {
    let _guard = PROFILE_TEST_LOCK.lock().unwrap();
    compare_peer(
        r#"-module(misc_bifs_profile). -export([run/0]).
        run() ->
            A = {erlang:dt_put_tag(not_a_bitstring), erlang:dt_get_tag(),
                 erlang:dt_get_tag_data(), erlang:dt_append_vm_tag_data(x),
                 erlang:dt_prepend_vm_tag_data(y)},
            _ = erlang:system_profile(self(), [scheduler, runnable_procs,
                                                runnable_ports]),
            {A, error_logger:warning_map(), element(2, erlang:system_profile()),
             element(2, erlang:system_profile(undefined, []))}."#,
        "misc_bifs_profile",
        "run",
    );
}

#[test]
fn misc_bifs_system_profile_emits_runnable_process_events_match_erts() {
    let _guard = PROFILE_TEST_LOCK.lock().unwrap();
    compare(
        r#"-module(misc_bifs_profile_events). -export([run/0]).
        run() ->
            Previous = erlang:system_profile(self(), [runnable_procs,
                                                        strict_monotonic_timestamp]),
            Pid = spawn(fun() -> ok end),
            Event = receive
                {profile, Pid, active, _MFA, Timestamp} ->
                    {active, tuple_size(Timestamp)}
            after 1000 -> timeout
            end,
            _ = erlang:system_profile(undefined, []),
            {Previous, Event}."#,
        "misc_bifs_profile_events",
        "run",
    );
}

#[test]
fn misc_bifs_system_profile_runnable_events_follow_wait_wake_and_exit_match_erts() {
    let _guard = PROFILE_TEST_LOCK.lock().unwrap();
    compare(
        r#"-module(misc_bifs_profile_cycle). -export([run/0]).
        run() ->
            Self = self(),
            Pid = spawn(fun() -> Self ! ready, receive go -> ok end,
                                 receive stop -> ok end end),
            receive ready -> ok end,
            timer:sleep(50),
            _ = erlang:system_profile(Self, [runnable_procs]),
            Pid ! go,
            timer:sleep(50),
            Pid ! stop,
            timer:sleep(50),
            _ = erlang:system_profile(undefined, []),
            Events = drain(Pid, []),
            {Events}.
        drain(Pid, Acc) ->
            receive {profile, Pid, Status, Where, _} ->
                        Shape = case Where of 0 -> none; {_, _, _} -> mfa end,
                        drain(Pid, [{Status, Shape} | Acc])
            after 100 -> lists:reverse(Acc)
            end."#,
        "misc_bifs_profile_cycle",
        "run",
    );
}

#[test]
fn misc_bifs_system_profile_emits_scheduler_events_match_erts() {
    let _guard = PROFILE_TEST_LOCK.lock().unwrap();
    let source = r#"-module(misc_bifs_profile_scheduler). -export([run/0]).
        run() ->
            Previous = erlang:system_profile(self(), [scheduler, timestamp]),
            Workers = [spawn(fun work/0) || _ <- lists:seq(1, 3)],
            Events = collect(8, []),
            lists:foreach(fun(Pid) -> Pid ! stop end, Workers),
            _ = erlang:system_profile(undefined, []),
            {Previous, Events}.
        work() -> receive stop -> ok after 0 -> work() end.
        collect(0, Events) -> lists:reverse(Events);
        collect(N, Events) ->
            receive
                {profile, scheduler, Id, State, Active, Timestamp} ->
                    true = Id > 0,
                    true = Active >= 0,
                    true = tuple_size(Timestamp) =:= 3,
                    collect(N - 1, [{Id, State, Active} | Events])
            after 1000 -> lists:reverse(Events)
            end."#;
    let module = "misc_bifs_profile_scheduler";
    let reference = RefErl::start_with_erl_args(&["+S", "1:1"]).unwrap();
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let actual = crate::common::peer_eval(
        &["+S", "1:1"],
        &[&beam],
        "misc_bifs_profile_scheduler:run()",
    );
    assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn misc_bifs_system_profile_emits_runnable_port_events_match_erts() {
    let _guard = PROFILE_TEST_LOCK.lock().unwrap();
    compare_peer(
        r#"-module(misc_bifs_profile_ports). -export([run/0]).
        run() ->
            Previous = erlang:system_profile(self(), [runnable_ports]),
            Port = open_port({spawn, "sleep 1"}, [binary]),
            true = erlang:port_command(Port, binary:copy(<<0>>, 100000)),
            Event = receive
                {profile, Port, active, 0, _Timestamp} -> active
            after 1000 -> timeout
            end,
            _ = erlang:system_profile(undefined, []),
            _ = erlang:port_close(Port),
            {Previous, Event}."#,
        "misc_bifs_profile_ports",
        "run",
    );
}

#[test]
fn misc_bifs_system_profile_options_and_badarg_match_erts() {
    let _guard = PROFILE_TEST_LOCK.lock().unwrap();
    compare_peer(
        r#"-module(misc_bifs_profile_opts). -export([run/0]).
        run() ->
            Self = self(),
            Dead = spawn(fun() -> ok end),
            Ref = monitor(process, Dead),
            receive {'DOWN', Ref, _, _, _} -> ok end,
            Try = fun(P, L) ->
                      try erlang:system_profile(P, L) catch C:R -> {C, R} end
                  end,
            Bad = [Try(Self, [bogus]), Try(Self, exclusive), Try(Self, [exclusive | tail]),
                   Try(Dead, [exclusive]), Try(make_ref(), [exclusive]),
                   Try(Self, [1]), Try(undefined, bogus)],
            A = erlang:system_profile(Self, [exclusive]),
            B = erlang:system_profile(Self, [runnable_procs, exclusive, monotonic_timestamp]),
            C = erlang:system_profile(Self, [scheduler, runnable_ports, exclusive,
                                            runnable_procs, strict_monotonic_timestamp]),
            Get = erlang:system_profile(),
            D = erlang:system_profile(Self, []),
            E = erlang:system_profile(undefined, [exclusive]),
            flush(),
            N = fun({P, L}) when P =:= Self -> {self, L}; (X) -> X end,
            {Bad, [N(X) || X <- [A, B, C, Get, D, E, erlang:system_profile()]]}.
        flush() -> receive {profile, _, _, _, _} -> flush();
                           {profile, _, _, _, _, _} -> flush() after 0 -> ok end."#,
        "misc_bifs_profile_opts",
        "run",
    );
}

#[test]
fn misc_bifs_system_profile_exclusive_port_calls_match_erts() {
    let _guard = PROFILE_TEST_LOCK.lock().unwrap();
    compare_peer(
        r#"-module(misc_bifs_profile_excl). -export([run/0]).
        run() ->
            [once(Opts) || Opts <- [[runnable_procs, exclusive],
                                    [runnable_procs, runnable_ports, exclusive],
                                    [runnable_procs],
                                    [exclusive]]].
        once(Opts) ->
            Self = self(),
            Port = open_port({spawn, "sleep 5"}, [binary]),
            W = spawn(fun() -> receive go -> ok end,
                               true = port_command(Port, <<"x">>),
                               true = erlang:port_command(Port, [<<"y">>], [nosuspend]),
                               {id, _} = erlang:port_info(Port, id),
                               true = erlang:port_connect(Port, self()),
                               true = link(Port),
                               true = unlink(Port),
                               Self ! done,
                               receive stop -> ok end,
                               port_close(Port),
                               Self ! closed,
                               receive stop -> ok end end),
            true = erlang:port_connect(Port, W),
            true = unlink(Port),
            timer:sleep(20),
            _ = erlang:system_profile(Self, Opts),
            W ! go,
            receive done -> ok end,
            W ! stop,
            receive closed -> ok end,
            timer:sleep(20),
            _ = erlang:system_profile(undefined, []),
            Events = drain(W, Port, []),
            W ! stop,
            Events.
        drain(W, P, Acc) ->
            receive {profile, X, S, Where, _} when X =:= W; X =:= P ->
                        Who = if X =:= W -> proc; true -> port end,
                        drain(W, P, [{Who, S, Where} | Acc])
            after 100 -> lists:reverse(Acc)
            end."#,
        "misc_bifs_profile_excl",
        "run",
    );
}

#[test]
fn misc_bifs_string_list_to_float_prefix_and_errors_match_erts() {
    compare(
        r#"-module(misc_bifs_float). -export([run/0]).
        run() ->
            Inputs = ["1.25rest", "2.5e-", "no_float", [],
                      "1.0e400", "-1.0e400", "1.0e-4000", "1.0e-324",
                      "4.9406564584124654e-324", "2.2250738585072014e-308",
                      "1.", ".1", "1.0e", "1.0e+", "1.0e--", "1.0e+2x",
                      "+1.0", "-1.0", "1,0", "1e2", "1.0tail",
                      "1.0e999999999999999999999999999999999999",
                      lists:duplicate(400, $9) ++ ".0",
                      lists:duplicate(400, $0) ++ "1.0"],
            [begin
                 Bin = list_to_binary(S),
                 {S,
                  string:to_float(S),
                  string:list_to_float(S),
                  try list_to_float(S) catch error:Reason1 -> {error, Reason1} end,
                  try binary_to_float(Bin) catch error:Reason2 -> {error, Reason2} end}
             end || S <- Inputs]."#,
        "misc_bifs_float",
        "run",
    );
}

#[test]
fn misc_bifs_nif_error_two_preserves_arguments_match_erts() {
    compare(
        r#"-module(misc_bifs_nif_error). -export([run/0]).
        run() ->
            try erlang:nif_error(reason, [first, second])
            catch error:Reason:Stack -> {Reason, hd(Stack)} end."#,
        "misc_bifs_nif_error",
        "run",
    );
}

#[test]
fn misc_bifs_dirty_process_handle_signals_matches_erts() {
    compare(
        r#"-module(misc_bifs_dirty_signals). -export([run/0]).
        run() ->
            SelfResult = try erts_internal:dirty_process_handle_signals(self())
                         catch error:Reason1 -> Reason1 end,
            IntegerResult = try erts_internal:dirty_process_handle_signals(1)
                            catch error:Reason2 -> Reason2 end,
            {SelfResult, IntegerResult}."#,
        "misc_bifs_dirty_signals",
        "run",
    );
}

#[test]
fn misc_bifs_decode_packet_and_dflag_match_erts() {
    compare(
        r#"-module(misc_bifs_packet). -export([run/0]).
        run() -> {erlang:decode_packet(raw, <<1,2>>, []),
                  erlang:decode_packet(line, <<"ok\nmore">>, []),
                  net_kernel:dflag_unicode_io(self()),
                  net_kernel:dflag_unicode_io(
                    erts_debug:dist_ext_to_term({},
                      <<131,88,100,0,12,"unknown@host",0,0,0,1,0,0,0,0,0,0,0,0>>)),
                  error_logger:warning_map(),
                  erts_debug:dist_ext_to_term({hello}, <<131,82,0>>),
                  erts_debug:dist_ext_to_term({}, term_to_binary({hello,42}))}."#,
        "misc_bifs_packet",
        "run",
    );
}

/// `decode_packet_3` opens a heap factory, which claims the free young heap, so its sub binaries
/// are `HAlloc`ed into heap fragments: `mbuf_size` grows by the words erts reports.
#[test]
fn misc_bifs_decode_packet_sub_binaries_go_to_heap_fragments_like_erts() {
    compare(
        r#"-module(misc_bifs_packet_mbuf). -export([run/0]).
        run() ->
            {_, R} = spawn_monitor(fun() ->
                Bin = <<148:32, (binary:copy(<<1>>, 148))/binary, 0:8>>,
                Small = <<4:32, 1,2,3,4, 9>>,
                Mb = fun() ->
                    {_, I} = process_info(self(), garbage_collection_info),
                    proplists:get_value(mbuf_size, I)
                end,
                M0 = Mb(),
                {ok, P1, R1} = erlang:decode_packet(4, Bin, []),
                M1 = Mb(),
                {ok, P2, R2} = erlang:decode_packet(4, Small, []),
                M2 = Mb(),
                {more, _} = erlang:decode_packet(4, <<0,0>>, []),
                M3 = Mb(),
                exit({[M1 - M0, M2 - M1, M3 - M2],
                      byte_size(P1), byte_size(R1), byte_size(P2), byte_size(R2)})
            end),
            receive {'DOWN', R, _, _, Reason} -> Reason end."#,
        "misc_bifs_packet_mbuf",
        "run",
    );
}

/// A magic reference encodes as its numbers; decoding finds the binary again only because
/// `term_to_binary` saved it in erts' magic reference table, so the copy stays usable.
#[test]
fn misc_bifs_magic_reference_roundtrip_through_the_external_format_matches_erts() {
    compare(
        r#"-module(misc_bifs_magic_ref).
-export([run/0]).
ref_of(T) when is_reference(T) -> T;
ref_of({_, _} = T) -> element(2, T);
ref_of(T) when is_tuple(T) -> element(tuple_size(T), T).
rt(T) -> binary_to_term(term_to_binary(T)).
probe(T, Use) ->
    T2 = rt(T),
    R = ref_of(T), R2 = ref_of(T2),
    [is_reference(R2), T =:= T2, R =:= R2, R == R2, R < R2, R2 < R,
     catch_class(fun() -> Use(T) end), catch_class(fun() -> Use(T2) end)].
catch_class(F) -> try F(), ok catch C:E -> {C, E} end.
run() ->
    Pat = binary:compile_pattern(<<"bc">>),
    Ac = binary:compile_pattern([<<"b">>, <<"c">>]),
    A = atomics:new(2, []),
    Ms = ets:match_spec_compile([{'_', [], [true]}]),
    Res = [probe(Pat, fun(P) -> binary:match(<<"abc">>, P) end),
           probe(Ac, fun(P) -> binary:match(<<"abc">>, P) end),
           probe(A, fun(X) -> atomics:get(X, 1) end),
           begin T = ets:new(t, []), probe(Ms, fun(M) -> ets:match_spec_run([{a}], M) end) end],
    Res."#,
        "misc_bifs_magic_ref",
        "run",
    );
}

#[test]
fn misc_bifs_decode_packet_errors_options_and_more_match_erts() {
    compare(
        r#"-module(misc_bifs_packet_err). -export([run/0]).
        run() ->
            [t(fun() -> erlang:decode_packet(4, <<0,0,0,5,1>>, []) end),
             t(fun() -> erlang:decode_packet(4, <<0,0>>, []) end),
             t(fun() -> erlang:decode_packet(4, <<0,0,0,5,"hello">>, [{packet_size, 4}]) end),
             t(fun() -> erlang:decode_packet(4, <<0,0,0,5,"hello">>, [{packet_size, 5}]) end),
             t(fun() -> erlang:decode_packet(2, <<0,5,"hello","rest">>, [{packet_size, 0}]) end),
             t(fun() -> erlang:decode_packet(1, <<5,"hello">>, [{line_length, 3}]) end),
             t(fun() -> erlang:decode_packet(line, <<"ab\ncd">>, [{line_delimiter, $b}]) end),
             t(fun() -> erlang:decode_packet(line, <<"abc">>, [{line_delimiter, 300}]) end),
             t(fun() -> erlang:decode_packet(line, <<"abcdef">>, [{line_length, 3}]) end),
             t(fun() -> erlang:decode_packet(not_a_type, <<>>, []) end),
             t(fun() -> erlang:decode_packet(5, <<>>, []) end),
             t(fun() -> erlang:decode_packet(4, <<>>, [bad]) end),
             t(fun() -> erlang:decode_packet(4, <<>>, [{packet_size, -1}]) end),
             t(fun() -> erlang:decode_packet(4, <<>>, [{unknown, 1}]) end),
             t(fun() -> erlang:decode_packet(4, <<>>, [{packet_size, 1} | tail]) end),
             t(fun() -> erlang:decode_packet(4, <<>>, not_a_list) end),
             t(fun() -> erlang:decode_packet(4, <<1:3>>, []) end),
             t(fun() -> erlang:decode_packet(4, not_a_binary, []) end),
             t(fun() -> erlang:decode_packet(http, <<"GET / HTTP/1.1\r\nHost: x\r\n\r\n">>, []) end),
             t(fun() -> erlang:decode_packet(httph_bin, <<"Host: x\r\n\r\n">>, []) end),
             t(fun() -> erlang:decode_packet(ssl_tls, <<22,3,1,0,2,9,9>>, []) end),
             t(fun() -> erlang:decode_packet(4, <<7:4, 0:4, 0:24, 3:8, "abc">>, []) end)].
        t(F) -> try F() catch C:R -> {C, R} end."#,
        "misc_bifs_packet_err",
        "run",
    );
}

/// `http_bld_string`: an `http_bin` string inside the packet is a sub binary of the argument;
/// a canonicalized header name or the `"/"` of an absolute URI without a path is a new binary.
#[test]
fn misc_bifs_decode_packet_http_bin_strings_reference_the_argument() {
    compare(
        r#"-module(misc_bifs_packet_http_ref). -export([run/0]).
        run() ->
            Pad = binary:copy(<<"v">>, 100),
            Req = <<"FOO http://Host:8080 HTTP/1.1\r\n", Pad/binary>>,
            {ok, {http_request, M, {absoluteURI, http, H, Port, P}, V}, _} =
                erlang:decode_packet(http_bin, Req, []),
            Hdr = <<"x-custom-hEADER: ", Pad/binary, "\r\n\r\n">>,
            {ok, {http_header, 0, N, On, Val}, _} = erlang:decode_packet(httph_bin, Hdr, []),
            Long = <<(binary:copy(<<"y">>, 60))/binary, ": ", Pad/binary, "\r\n\r\n">>,
            {ok, {http_header, 0, LN, _, _}, _} = erlang:decode_packet(httph_bin, Long, []),
            Bad = <<"bad line without colon", Pad/binary, "\r\n\r\n">>,
            {ok, {http_error, E}, _} = erlang:decode_packet(httph_bin, Bad, []),
            Rs = fun binary:referenced_byte_size/1,
            {M, H, Port, P, V, N, On, byte_size(Val),
             [Rs(X) || X <- [M, H, P, N, On, Val, LN, E]],
             erlang:decode_packet(http, <<"GET /x?y HTTP/1.0\r\n">>, []),
             erlang:decode_packet(httph, <<"Content-Length: 5\r\n\r\n">>, []),
             erlang:decode_packet(http, <<"HTTP/1.1 200 OK\r\n">>, [])}."#,
        "misc_bifs_packet_http_ref",
        "run",
    );
}

#[test]
fn misc_bifs_decode_packet_reads_and_returns_sub_binaries_in_place() {
    compare(
        r#"-module(misc_bifs_packet_ref). -export([run/0]).
        run() ->
            Body = binary:copy(<<"x">>, 200),
            Big = binary:copy(<<200:32, Body/binary>>, 100),
            {ok, P1, R1} = erlang:decode_packet(4, Big, []),
            {ok, P2, R2} = erlang:decode_packet(4, R1, [{packet_size, 1000}]),
            Part = binary:part(Big, 4, byte_size(Big) - 4),
            {ok, P3, R3} = erlang:decode_packet(raw, Part, []),
            Small = <<4:32, "abcd", "tail">>,
            {ok, P4, R4} = erlang:decode_packet(4, Small, []),
            {byte_size(P1), byte_size(P2), byte_size(R2),
             binary:referenced_byte_size(P1), binary:referenced_byte_size(R1),
             binary:referenced_byte_size(R2), binary:referenced_byte_size(P3),
             binary:referenced_byte_size(R3), P4, R4}."#,
        "misc_bifs_packet_ref",
        "run",
    );
}

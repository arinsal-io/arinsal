//! The failures of `open_port/2` that `erts_open_driver` reports against OTP 29.1.1: no driver
//! of that name (`badarg`), a driver `start` that returns `ERL_DRV_ERROR_GENERAL` (`einval`) or
//! `ERL_DRV_ERROR_ERRNO` (the errno atom), a full port table (`system_limit`), and the
//! `running_ports` trace of the `start` call, failed or not.
use arinsal_etf::OwnedTerm;

const MODULE: &str = "open_port_errors_test";
const SOURCE: &str = r#"
-module(open_port_errors_test).
-export([errors/0, trace/0, system_limit/0]).

try_open(Spec, Opts) ->
    try open_port(Spec, Opts) of
        Port -> port_close(Port), opened
    catch error:Reason -> Reason
    end.

errors() ->
    [{Spec, Opts, try_open(Spec, Opts)}
     || {Spec, Opts} <- [{{spawn_driver, "no_such_drv"}, []},
                         {{spawn_driver, "no_such_drv with args"}, []},
                         {{spawn, "a\0b"}, []},
                         %% fd_start: an fd beyond sys_max_files() is ERL_DRV_ERROR_GENERAL.
                         {{fd, 100000000, 1}, []},
                         {{fd, 0, 100000000}, [out]},
                         %% spawn_start: ERL_DRV_ERROR_ERRNO with errno of the executable check.
                         {{spawn_executable, "/nonexistent/arinsal_no_such_file"}, []},
                         {{spawn_executable, "/nonexistent/arinsal_no_such_file"}, [{args, ["a"]}]},
                         {{spawn_executable, "/etc/hosts"}, []},
                         {{spawn_driver, "tcp_inet"}, [exit_status]},
                         {{spawn_driver, "ram_file_drv"}, []}]].

%% The `ports` and `running_ports` trace of one open: `open`, then `in`/`out` around `start`;
%% a port whose `start` succeeded is also closed.
trace() ->
    [{Spec, trace_open(Spec)}
     || Spec <- [{fd, 100000000, 1},
                 {spawn_executable, "/nonexistent/arinsal_no_such_file"},
                 {spawn_driver, "ram_file_drv"}]].

trace_open(Spec) ->
    Self = self(),
    erlang:trace(new_ports, true, [running_ports, ports, {tracer, Self}]),
    Result = try_open(Spec, []),
    erlang:trace(new_ports, false, [running_ports, ports]),
    {Result, [norm(Message, Self) || Message <- collect(Result =:= opened, [])]}.

%% In order; an opened port's trace ends with `closed`.
collect(Opened, Acc) ->
    receive
        {trace, _, closed, _} = M when Opened -> lists:reverse([M | Acc]);
        M when is_tuple(M), element(1, M) =:= trace -> collect(Opened, [M | Acc])
    after (case Opened of true -> 10000; false -> 0 end) -> lists:reverse(Acc)
    end.

norm(Message, Self) ->
    [trace, port | [case Element of Self -> opener; _ -> Element end
                    || Element <- tl(tl(tuple_to_list(Message)))]].

%% Run in a node started with `+Q 1024`: the port table fills before 2000 ports.
system_limit() ->
    Result = try [open_port({spawn_driver, "ram_file_drv"}, []) || _ <- lists:seq(1, 2000)] of
                 _ -> opened
             catch error:Reason -> Reason
             end,
    {erlang:system_info(port_limit), Result}.
"#;

fn check(flags: &[&str], function: &str) {
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("OTP 29.1.1 is required");
    let expr = format!("{MODULE}:{function}()");
    let expected = crate::common::erl_peer_eval(flags, &[&beam], &expr)
        .expect("OTP 29.1.1 is required for this test");
    let actual: OwnedTerm = crate::common::peer_eval(flags, &[&beam], &expr);
    similar_asserts::assert_eq!(expected, actual, "{function}");
}

#[test]
fn open_port_start_errors_match_otp() {
    check(&[], "errors");
}

#[test]
fn open_port_start_trace_matches_otp() {
    check(&[], "trace");
}

#[test]
fn open_port_system_limit_matches_otp() {
    check(&["+Q", "1024"], "system_limit");
}

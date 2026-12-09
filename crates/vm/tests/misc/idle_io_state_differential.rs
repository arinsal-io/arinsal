use crate::common;

// The idle runtime must look like erts to the OTP I/O self-checks: port zero is the forker and
// answers `port_info`, and the `check_io_debug` counters ignore the runtime's own wake pipes
// (driver_SUITE:check_io_debug/0 insists on {0, 0, 0, 0} at rest). The enif_select count is left
// out: a one-shot erl may hold its stdin there, which is outside what this test checks.
const SOURCE: &str = r#"
-module(idle_io_state).
-export([forker/0, check_io/0, fallback_info/0, stdin_port/0]).
forker() ->
    [P] = erlang:ports(),
    {P =:= hd(erlang:ports()), erlang:port_info(P),
     [erlang:port_info(P, I) || I <- [name, id, connected, os_pid, monitors, monitored_by,
                                      memory, queue_size, locking, parallelism, registered_name]]}.
check_io() ->
    erts_debug:set_internal_state(available_internal_state, true),
    {Errors, Used, DrvSelects, _EnifSelects} = erts_debug:get_internal_state(check_io_debug),
    {Errors, Used, DrvSelects}.
fallback_info() ->
    hd(erlang:system_info(check_io)).
%% Standard descriptors live in the fallback pollset (select on Darwin, poll on Linux). A port
%% on stdin, which is /dev/null here, reads its end of file through it, and once the port is
%% closed the set has only its wakeup pipe again.
stdin_port() ->
    Port = open_port({fd, 0, 1}, [eof, binary]),
    Read = receive {Port, eof} -> eof; {Port, {data, Data}} -> {data, Data}
           after 5000 -> timeout
           end,
    port_close(Port),
    {Read, settled(50)}.
settled(0) ->
    fallback_size();
settled(N) ->
    case fallback_size() of
        {1, 0} = Size -> Size;
        _ -> timer:sleep(20), settled(N - 1)
    end.
fallback_size() ->
    Info = hd(erlang:system_info(check_io)),
    {proplists:get_value(total_poll_set_size, Info), proplists:get_value(pending_updates, Info)}.
"#;

fn compare(expr: &str) {
    let Some(beam) = common::erl_beam("idle_io_state", SOURCE) else {
        eprintln!("erlc unavailable; skipping idle I/O state differential test");
        return;
    };
    let Some(expected) = common::erl_once("idle_io_state", SOURCE, expr) else {
        eprintln!("erl unavailable; skipping idle I/O state differential test");
        return;
    };
    assert_eq!(expected, common::arinsal_once("idle_io_state", &beam, expr));
}

#[test]
fn forker_port_info_matches_otp_29() {
    compare("idle_io_state:forker()");
}

#[test]
fn idle_check_io_debug_counters_match_otp_29() {
    compare("idle_io_state:check_io()");
}

#[test]
fn fallback_pollset_check_io_info_matches_otp_29() {
    compare("idle_io_state:fallback_info()");
}

#[test]
fn fallback_pollset_reads_stdin_like_otp_29() {
    compare("idle_io_state:stdin_port()");
}

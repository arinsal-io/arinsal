use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;

const MODULE: &str = "open_port_filename_test";
const SOURCE: &str = r#"
-module(open_port_filename_test).
-export([atom_arg/0, unicode_arg/0, unicode_spawn/0, unicode_env/0, binary_arg/0, atom_path/0,
         spawn_args_invalid/0, fd_exhaustion/0, start_errors/0, default_arg0/0]).

atom_arg() -> run("/usr/bin/printf", ["%s", open_port_filename_test]).
%% Names go to the child in the native file name encoding: UTF-8, or latin1 under a non-UTF-8
%% locale, where a code point above 255 is badarg.
unicode_texts() -> [[960], "цвіркун", "Straße über Köln", "plaça i col·lecció", "こおろぎ"].
unicode_arg() -> [run("/usr/bin/printf", ["%s", Text]) || Text <- unicode_texts()].
unicode_spawn() -> [spawn_run("printf %s '" ++ Text ++ "'", []) || Text <- unicode_texts()].
unicode_env() ->
    [spawn_run("printf %s \"$ARINSAL_PORT_TEXT\"", [{env, [{"ARINSAL_PORT_TEXT", Text}]}])
     || Text <- unicode_texts()].
binary_arg() -> run("/usr/bin/printf", ["%s", <<255>>]).
atom_path() -> run('/usr/bin/printf', ["%s", "ok"]).
spawn_args_invalid() ->
    try open_port({spawn, "true"}, [{args, ["ignored"]}])
    catch error:Reason -> Reason
    end.

%% spawn_start: names with a NUL are badarg, the exec check is access(Name, X_OK) relative to
%% the node's own directory (not `cd`).
start_errors() ->
    [try_open(Name, Opts)
     || {Name, Opts} <- [{{spawn_executable, "/bin/ec\0ho"}, []},
                         {{spawn_executable, "/bin/echo"}, [{args, ["a\0b"]}]},
                         {{spawn, "echo a\0b"}, []},
                         {{spawn_executable, "/bin/echo"}, [{cd, "/tm\0p"}]},
                         {{spawn_executable, "arinsal_no_such_program"}, []},
                         {{spawn_executable, "sh"}, [{cd, "/bin"}]},
                         {{spawn_executable, "/etc/passwd"}, []},
                         {{fd, 0, 1}, [exit_status]}]].
try_open(Name, Opts) ->
    try open_port(Name, Opts) of
        Port -> port_close(Port), opened
    catch error:Reason -> {error, Reason}
    end.
%% argv[0] is the name as given when only `args` is set (erts_default_arg0).
default_arg0() -> run("/bin/sh", ["-c", "printf %s \"$0\""]).

fd_exhaustion() -> open_many(128, []).
open_many(0, Ports) -> close_ports(Ports), none;
open_many(N, Ports) ->
    try open_port({spawn_executable, "/bin/cat"}, []) of
        Port -> open_many(N - 1, [Port | Ports])
    catch error:Reason -> close_ports(Ports), Reason
    end.
close_ports(Ports) -> lists:foreach(fun port_close/1, Ports).

run(Path, Args) ->
    try open_port({spawn_executable, Path}, [binary, exit_status, {args, Args}]) of
        Port -> collect(Port, [])
    catch error:Reason -> {error, Reason}
    end.
spawn_run(Command, Opts) ->
    try open_port({spawn, Command}, [binary, exit_status | Opts]) of
        Port -> collect(Port, [])
    catch error:Reason -> {error, Reason}
    end.

collect(Port, Chunks) ->
    receive
        {Port, {data, Data}} -> collect(Port, [Data | Chunks]);
        {Port, {exit_status, Status}} -> {iolist_to_binary(lists:reverse(Chunks)), Status}
    after 5000 ->
        erlang:error(port_timeout)
    end.
"#;

#[test]
fn spawn_executable_filename_terms_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();

    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);

    for function in [
        "atom_arg",
        "unicode_arg",
        "unicode_spawn",
        "unicode_env",
        "binary_arg",
        "atom_path",
        "spawn_args_invalid",
        "start_errors",
        "default_arg0",
    ] {
        let CallResult::Ok(expected) = reference.call(MODULE, function, &[]) else {
            panic!("OTP open_port failed in {function}");
        };
        let actual = vm.eval_scheduled(MODULE, function, &[], 1).unwrap();
        similar_asserts::assert_eq!(expected, actual.term, "open_port {function}");
    }
}

#[test]
fn spawn_port_descriptor_exhaustion_matches_otp() {
    let old_limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    let limit = rustix::process::Rlimit {
        current: Some(64),
        maximum: old_limit.maximum,
    };
    rustix::process::setrlimit(rustix::process::Resource::Nofile, limit)
        .expect("lower descriptor soft limit for the isolated test process");
    let _restore = RestoreFileLimit(old_limit);

    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, "fd_exhaustion", &[]) else {
        panic!("OTP descriptor exhaustion probe failed");
    };

    let actual = crate::common::peer_eval(&[], &[&beam], &format!("{MODULE}:fd_exhaustion()"));
    similar_asserts::assert_eq!(expected, OwnedTerm::atom("emfile"));
    similar_asserts::assert_eq!(actual, expected);
}

struct RestoreFileLimit(rustix::process::Rlimit);

impl Drop for RestoreFileLimit {
    fn drop(&mut self) {
        rustix::process::setrlimit(rustix::process::Resource::Nofile, self.0)
            .expect("restore descriptor limit");
    }
}

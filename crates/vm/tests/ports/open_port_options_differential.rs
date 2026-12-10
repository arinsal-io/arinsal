//! `open_port` settings parsing and the busy message queue limits against OTP 29.1.1:
//! the errors of `open_port/2` (`badopt` for bad settings, `badarg` for the rest of
//! `erts_open_driver`) and the effect of `{busy_limits_msgq, ...}` on the queue of a port.
use arinsal_difftest::{CallResult, RefErl, ScratchDir};
use arinsal_etf::OwnedTerm;
use rustix::fd::OwnedFd;
use rustix::fs::{CWD, Mode, OFlags, openat};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const MODULE: &str = "open_port_options_test";
const SOURCE: &str = r#"
-module(open_port_options_test).
-export([settings/1, names/0, drivers/0, msgq_limits/0]).

try_open(Spec, Opts) ->
    try open_port(Spec, Opts) of
        Port -> port_close(Port), opened
    catch error:Reason -> Reason
    end.

%% One line per case, so a mismatch names the case.
fmt(Cases) -> iolist_to_binary([io_lib:format("~0p~n", [Case]) || Case <- Cases]).

settings(Executable) ->
    Path = binary_to_list(Executable),
    Directory = list_to_atom(filename:dirname(Path)),
    fmt(settings_({spawn_executable, Path}, Directory)).
settings_(Child, Directory) ->
    Limits = [disabled, {1, 2}, {0, 1}, {1, 0}, {5, 3}, {a, b}, {1, 2, 3}, {-1, 5}, 5, {1.0, 2},
              {1, 16#ffffffffffffffff}, {1, 16#fffffffffffffffe}, {16#ffffffffffffffff, 1},
              {1, 1 bsl 64}, {16#fffffffffffffffe, 16#fffffffffffffffe}],
    Busy = [[{Key, L}] || Key <- [busy_limits_port, busy_limits_msgq], L <- Limits],
    All = [[{packet, 1}], [{packet, 2}], [{packet, 3}], [{packet, 0}], [{packet, a}],
           [{packet, 2}, line], [line, {packet, 2}], [{packet, 2}, stream, line],
           [line, stream, {packet, 2}], [line, {packet, 2}, stream], [stream, {packet, 4}],
           [{line, 0}], [{line, -1}], [{line, a}], [{line, 100}], [{line, 100}, {packet, 1}],
           [{line, 100}, line], [line, {line, 7}],
           [{env, foo}], [{env, [foo]}], [{env, [{"A"}]}], [{env, [{"A=B", "x"}]}],
           [{env, [{a, "x"}]}], [{env, [{"A", a}]}], [{env, [{"A", 1}]}],
           [{env, [{"A", false}, {"B", []}, {"C", "1"}]}], [{env, [{"A", "1"} | x]}],
           [{env, [{"A", "bad"}]}, {env, foo}], [{env, foo}, {env, []}],
           [{args, x}], [{args, [a]}], [{args, [1]}], [{args, [<<"x">>]}], [{args, ["x" | y]}],
           [{args, []}], [{arg0, 1}], [{arg0, "n"}], [{arg0, a}], [{args, ["x"]}, {arg0, "n"}],
           [{arg0, "n"}, {args, ["x"]}], [{args, ["x"]}, {args, ["y"]}], [{arg0, bad__}, {arg0, 1}],
           [{cd, []}], [{cd, 1}], [{cd, "/"}], [{cd, Directory}], [{cd, <<"/">>}], [{cd, "/"}, {cd, 1}],
           [{cd, 1}, {cd, []}], [{cd, foo}, {env, foo}],
           [{parallelism, x}], [{parallelism, true}], [{parallelism, false}],
           [binary, eof, hide, overlapped_io, in, out, stream, use_stdio, stderr_to_stdout],
           [nouse_stdio, stderr_to_stdout], [stderr_to_stdout, nouse_stdio], [nouse_stdio],
           [foo], [{foo, 1}], [{packet, 1, 2}], [in], [out], [exit_status], [binary | foo],
           [{busy_limits_port, {1, 2}}, {busy_limits_port, disabled}]],
    [{Opts, try_open(Child, Opts)} || Opts <- All ++ Busy] ++
    [{not_a_list, try_open(Child, binary)}, {not_a_list, try_open(Child, {packet, 1})}].

names() -> fmt(names_()).
names_() ->
    Names = [foo, {}, {spawn}, {spawn, 1}, {spawn, "cat", "x"}, {spawn_executable, []},
             {spawn_executable, a, b}, {spawn_executable, 1}, {spawn, [a]}, {fd, a, 1},
             {fd, 0, a}, {fd, 0}, {fd, 0, 1, 2}, {fd, -1, -1}, {fd, 0, -1}, {fd, 1 bsl 70, 1},
             {fd, 0, 2}],
    Plain = [{Name, try_open(Name, [out])} || Name <- Names],
    Mixed = [{{Name, Opts}, try_open(Name, Opts)}
             || {Name, Opts} <- [{{spawn, "cat"}, [{args, ["x"]}]},
                                 {{spawn_driver, "cat"}, [{arg0, "n"}]},
                                 {{spawn_executable, "/bin/cat"}, [{args, ["x"]}, {cd, 1}]},
                                 {{fd, 0, 2}, [out, {args, []}]},
                                 {{fd, 0, 2}, [out, exit_status]},
                                 {{spawn, "cat"}, [exit_status]},
                                 {{fd, 0, 2}, [out, {busy_limits_port, {1, 2}}]},
                                 {{fd, 0, 2}, [out, {busy_limits_msgq, {1, 2}}]},
                                 {{fd, 0, 2}, [out, {busy_limits_msgq, disabled}]},
                                 {{fd, 0, 2}, [out, {busy_limits_port, bad}, {cd, 1}]},
                                 {bad, [{busy_limits_port, bad}]},
                                 {bad, [binary]}]],
    Plain ++ Mixed.

%% `port_watermarks_set` is only for the sys drivers, `msgq_watermarks_set` for any driver
%% with a busy message queue.
drivers() -> fmt(drivers_()).
drivers_() ->
    [{Opts, try_open({spawn_driver, "tcp_inet"}, Opts)}
     || Opts <- [[{busy_limits_port, {1, 2}}], [{busy_limits_port, disabled}],
                 [{busy_limits_msgq, {1, 2}}], [{busy_limits_msgq, disabled}],
                 [{busy_limits_msgq, {5, 3}}, binary]]].

%% A sleeping child never reads, so the output queue of the port stays above its high limit and
%% a sender is suspended (a busy port); with the port limit disabled the sender is not.
msgq_limits() -> fmt(msgq_limits_()).
msgq_limits_() ->
    [{Opts, busy_sender(Opts)}
     || Opts <- [[{busy_limits_msgq, {1, 4}}],
                 [{busy_limits_port, {1, 2}}, {busy_limits_msgq, {1, 4}}],
                 [{busy_limits_port, disabled}, {busy_limits_msgq, {1, 4}}],
                 [{busy_limits_port, disabled}, {busy_limits_msgq, disabled}],
                 [{busy_limits_port, disabled}, {busy_limits_msgq, {1, 4}}, {busy_limits_msgq, disabled}]]].

busy_sender(Opts) ->
    process_flag(trap_exit, true),
    Port = open_port({spawn_executable, "/bin/sleep"}, [{args, ["30"]}, out | Opts]),
    Parent = self(),
    Chunk = <<0:(4096 * 8)>>,
    Sender = spawn(fun() ->
                           [Port ! {Parent, {command, Chunk}} || _ <- lists:seq(1, 64)],
                           Parent ! sent
                   end),
    Result = receive sent -> not_suspended
             after 500 ->
                     case erlang:process_info(Sender, status) of
                         {status, waiting} -> suspended;
                         Other -> Other
                     end
             end,
    exit(Sender, kill),
    catch port_close(Port),
    Result.
"#;

/// The one-line-per-case text a function returns.
fn text(result: CallResult) -> String {
    match result {
        CallResult::Ok(OwnedTerm::Binary(ref bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        other => format!("{other:?}"),
    }
}

fn check(function: &str, args: &[OwnedTerm]) {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = text(reference.call(MODULE, function, args));
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let mut heap = arinsal_term::VecHeap::new();
    let args: Vec<_> = args
        .iter()
        .map(|arg| arinsal_term::from_owned(arg, &mut heap).unwrap())
        .collect();
    let actual = vm.eval_scheduled(MODULE, function, &args, 1).unwrap();
    similar_asserts::assert_eq!(expected, text(CallResult::Ok(actual.term)), "{function}");
}

struct HeldChild {
    // Unlink the FIFO before dropping the writer, including on panic.
    dir: ScratchDir,
    _hold: OwnedFd,
}

impl HeldChild {
    fn new() -> Self {
        let dir = ScratchDir::new("arinsal-port-options");
        let fifo = dir.join("hold");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "create the port settings fixture FIFO");
        let flags = OFlags::NONBLOCK | OFlags::CLOEXEC;
        let reader = openat(CWD, &fifo, flags | OFlags::RDONLY, Mode::empty()).unwrap();
        let hold = openat(CWD, &fifo, flags | OFlags::WRONLY, Mode::empty()).unwrap();
        drop(reader);
        // The child's own FIFO keeps it alive across options that change its stdio or argv.
        let executable = dir.join("child");
        std::fs::write(
            &executable,
            "#!/bin/sh\nIFS= read -r line < \"${0%/*}/hold\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { dir, _hold: hold }
    }

    fn executable(&self) -> OwnedTerm {
        OwnedTerm::Binary(
            self.dir
                .join("child")
                .as_os_str()
                .as_encoded_bytes()
                .to_vec(),
        )
    }
}

#[test]
fn open_port_settings_match_otp() {
    let child = HeldChild::new();
    check("settings", &[child.executable()]);
}

#[test]
fn open_port_names_match_otp() {
    check("names", &[]);
}

#[test]
fn open_port_driver_watermarks_match_otp() {
    check("drivers", &[]);
}

#[test]
fn busy_limits_msgq_effect_matches_otp() {
    check("msgq_limits", &[]);
}

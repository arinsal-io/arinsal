use similar_asserts::assert_eq;
use std::fs;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// `bin/<tool>` of the OTP root on PATH. The real binary is used rather than a version
/// manager's shim, which would hide the exit signal this test compares.
fn otp_tool(tool: &str) -> String {
    let output = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s\",[code:root_dir()]),halt().",
        ])
        .output()
        .expect("run erl");
    format!("{}/bin/{tool}", String::from_utf8(output.stdout).unwrap())
}
static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

const SOURCE: &str = r#"
-module(halt_fixture).
-export([status0/0, status1/0, status255/0, flush_output/0, no_flush/0,
         busy_timeout/0, closing_port_timeout/0, string/0, non_main/0, abort/0]).
status0() -> erlang:halt(0).
status1() -> erlang:halt(1).
status255() -> erlang:halt(255).
flush_output() -> io:format("before"), erlang:halt(0).
no_flush() -> io:format("before"), erlang:halt(0, [{flush, false}]).
busy_timeout() ->
    Port = open_port({spawn, "cat"}, [binary]),
    true = port_command(Port, binary:copy(<<$x>>, 16 * 1024 * 1024)),
    erlang:halt(0, [{flush_timeout, 0}]).
closing_port_timeout() ->
    process_flag(trap_exit, true),
    Port = open_port({spawn_executable, "/bin/sleep"}, [binary, {args, ["5"]}]),
    true = port_command(Port, binary:copy(<<0>>, 2*1024*1024)),
    {queue_size, Queued} = erlang:port_info(Port, queue_size),
    true = Queued > 0,
    Ref = monitor(port, Port),
    true = exit(Port, shutdown),
    receive {'DOWN', Ref, port, Port, shutdown} -> ok
    after 5000 -> error(exit_not_delivered)
    end,
    erlang:halt(0, [{flush_timeout, 500}]).
string() -> io:format("before"), erlang:halt("msg", [{flush, false}]).
non_main() -> spawn(fun() -> erlang:halt(7) end), receive after 10000 -> ok end.
abort() -> erlang:halt(abort).
"#;

fn fixture() -> std::path::PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "arinsal-halt-{}-{stamp}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("halt_fixture.erl");
    fs::write(&source, SOURCE).unwrap();
    let status = arinsal_difftest::child::timeout()
        .args(["30", &otp_tool("erlc"), "-o"])
        .arg(&dir)
        .arg(&source)
        .status()
        .expect("run OTP 29 erlc under timeout");
    assert!(status.success());
    dir
}

fn arinsal_boot(
    dir: &std::path::Path,
    function: &str,
    dump_path: Option<&std::path::Path>,
) -> Output {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let mut command = arinsal_difftest::child::timeout();
    command
        .args(["30", env!("CARGO_BIN_EXE_arinsal"), "-noshell", "-pa"])
        .arg(dir)
        .args(["-eval", &format!("halt_fixture:{function}().")])
        .current_dir(root);
    if let Some(path) = dump_path {
        command.env("ERL_CRASH_DUMP", path);
    }
    command.output().expect("run booted arinsal under timeout")
}

fn reference_eval(dir: &std::path::Path, function: &str) -> Output {
    arinsal_difftest::child::timeout()
        .args(["30", &otp_tool("erl"), "-noshell", "-pa"])
        .arg(dir)
        .args(["-eval", &format!("halt_fixture:{function}().")])
        .current_dir(dir)
        .output()
        .expect("run OTP 29 erl under timeout")
}

fn reference_eval_with_dump(
    dir: &std::path::Path,
    function: &str,
    dump_path: &std::path::Path,
) -> Output {
    arinsal_difftest::child::timeout()
        .args(["30", &otp_tool("erl"), "-noshell", "-pa"])
        .arg(dir)
        .args(["-eval", &format!("halt_fixture:{function}().")])
        .env("ERL_CRASH_DUMP", dump_path)
        .current_dir(dir)
        .output()
        .expect("run OTP 29 erl under timeout")
}

fn assert_output_matches(expected: &Output, actual: &Output, context: &str) {
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{context} status"
    );
    assert_eq!(actual.stdout, expected.stdout, "{context} stdout");
    assert_eq!(actual.stderr, expected.stderr, "{context} stderr");
}

#[test]
fn halt_exit_status_output_and_port_timeout_match_otp_29() {
    for function in [
        "status0",
        "status1",
        "status255",
        "busy_timeout",
        "non_main",
    ] {
        let dir = fixture();
        let expected = reference_eval(&dir, function);
        let actual = arinsal_boot(&dir, function, None);
        assert_output_matches(&expected, &actual, function);
        let _ = fs::remove_dir_all(dir);
    }

    for function in ["flush_output", "no_flush"] {
        let dir = fixture();
        let expected = reference_eval(&dir, function);
        let actual = arinsal_boot(&dir, function, None);
        assert_output_matches(&expected, &actual, function);
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn halt_counts_ports_already_flushing_like_otp_29() {
    let dir = fixture();
    let expected = reference_eval(&dir, "closing_port_timeout");
    let actual = arinsal_boot(&dir, "closing_port_timeout", None);
    let _ = fs::remove_dir_all(dir);
    assert_eq!(expected.status.code(), Some(255), "OTP flush timeout");
    assert_output_matches(&expected, &actual, "closing_port_timeout");
}

#[test]
fn halt_string_writes_slogan_and_crash_dump_like_otp_29() {
    let dir = fixture();
    let dump_path = dir.join("erl_crash.dump");
    let expected = reference_eval_with_dump(&dir, "string", &dump_path);
    let expected_dump = fs::read(&dump_path).unwrap();
    fs::remove_file(&dump_path).unwrap();
    let actual = arinsal_boot(&dir, "string", Some(&dump_path));
    assert_output_matches(&expected, &actual, "string");
    let actual_dump = fs::read(&dump_path).unwrap();
    assert!(expected_dump.starts_with(b"=erl_crash_dump:0.5\n"));
    assert!(actual_dump.starts_with(b"=erl_crash_dump:0.5\n"));
    assert!(
        expected_dump
            .windows(b"Slogan: msg\n".len())
            .any(|line| line == b"Slogan: msg\n")
    );
    assert!(
        actual_dump
            .windows(b"Slogan: msg\n".len())
            .any(|line| line == b"Slogan: msg\n")
    );
    let _ = fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn halt_abort_signal_and_output_match_otp_29() {
    use std::os::unix::process::ExitStatusExt;

    let dir = fixture();
    let expected = reference_eval(&dir, "abort");
    let actual = arinsal_boot(&dir, "abort", None);
    assert_eq!(actual.status.signal(), expected.status.signal());
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stderr, expected.stderr);
    let _ = fs::remove_dir_all(dir);
}

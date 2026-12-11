use std::path::{Path, PathBuf};

use similar_asserts::assert_eq;

// `+IOt` / `+IOp` build `erts_no_pollsets` pollsets served by `erts_no_poll_threads` poll
// threads (erl_check_io.c erts_init_check_io): `system_info(check_io)` lists every pollset with
// its poll thread count, msacc lists every poll thread, and descriptors hashed to each pollset
// (`fd_hash(fd) % erts_no_pollsets`) are served by that pollset's threads.
fn compare(flags: &[&str], expr: &str) {
    let cli = crate::common::arinsal_binary().expect("build target/debug/arinsal first");
    let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../tmp/check_io_pollsets_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let Some(expected) = crate::common::eval_once(Path::new("erl"), flags, &tmp, expr) else {
        eprintln!("erl unavailable; skipping check_io pollset differential test");
        return;
    };
    let actual = crate::common::eval_once(&cli, flags, &tmp, expr).expect("eval on arinsal");
    let _ = std::fs::remove_dir_all(&tmp);
    assert_eq!(actual, expected, "{flags:?}");
}

#[test]
fn check_io_info_matches_erl() {
    for flags in [
        &[][..],
        &["+IOs", "false"][..],
        &["+IOt", "2", "+IOp", "2"][..],
        &["+IOt", "2", "+IOp", "2", "+IOs", "false"][..],
        &["+IOt", "3", "+IOp", "2"][..],
        &["+IOPt", "50", "+IOPp", "50", "+S", "4:4"][..],
    ] {
        compare(
            flags,
            "{erlang:system_info(check_io), erlang:system_info(kernel_poll)}",
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn check_io_pollset_descriptor_exhaustion_matches_erl() {
    use arinsal_difftest::child::CommandExt;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;

    fn run(node: &Command, limit: &str, scheduler_poll: &str) -> std::process::Output {
        let mut command = arinsal_difftest::child::timeout();
        command
            .args(["15", "/bin/sh", "-c"])
            .arg(r#"ulimit -c 0 && ulimit -n "$1" && shift && exec "$@""#)
            .args(["sh", limit])
            .arg(node.get_program())
            .args([
                "+S",
                "1:1",
                "+A",
                "1",
                "+IOs",
                scheduler_poll,
                "-noshell",
                "-eval",
                "halt().",
            ])
            .envs(
                node.get_envs()
                    .filter_map(|(key, value)| value.map(|value| (key, value))),
            )
            .output_polled()
            .expect("run node with RLIMIT_NOFILE")
    }

    let Some(erl) = arinsal_difftest::reference::erl() else {
        eprintln!("erl unavailable; skipping check_io descriptor exhaustion differential test");
        return;
    };
    let cli = crate::common::arinsal_binary().expect("build target/debug/arinsal first");
    let otp_root = arinsal_difftest::reference::otp_root().expect("OTP root");
    let mut arinsal = Command::new(cli);
    arinsal.env("ARINSAL_OTP_ROOT", otp_root);
    for (limit, scheduler_poll, failure) in [
        (
            "6",
            "true",
            "erts_poll_create_pollset(): Failed to create epoll set",
        ),
        ("7", "true", "create_wakeup_pipe(): Failed to create pipe"),
        ("7", "false", "create_wakeup_pipe(): Failed to create pipe"),
    ] {
        let expected = run(&erl, limit, scheduler_poll);
        let actual = run(&arinsal, limit, scheduler_poll);
        let normalize = |output: std::process::Output| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let line = stderr
                .lines()
                .find_map(|line| line.find(failure).map(|offset| line[offset..].to_string()));
            (output.status.signal(), line, stderr.into_owned())
        };
        let (expected_signal, expected_line, expected_stderr) = normalize(expected);
        let (actual_signal, actual_line, actual_stderr) = normalize(actual);
        assert_eq!(expected_signal, Some(libc::SIGABRT), "{expected_stderr}");
        assert_eq!(
            expected_line,
            Some(format!("{failure}: emfile (24)")),
            "{expected_stderr}"
        );
        assert_eq!(actual_signal, expected_signal, "{actual_stderr}");
        assert_eq!(actual_line, expected_line, "{actual_stderr}");
    }
}

#[test]
fn sys_misc_tracks_unix_driver_data_and_pollsets() {
    let expr = r#"begin
        SysMisc = fun() ->
            {sys_misc, Size} = lists:keyfind(sys_misc, 1, erlang:system_info(allocated_areas)),
            Size
        end,
        Close = fun(P) ->
            Ref = erlang:monitor(port, P),
            true = erlang:port_close(P),
            receive {'DOWN', Ref, port, P, _} -> ok after 5000 -> exit(close_timeout) end
        end,
        Before = SysMisc(),
        Spawn = open_port({spawn_executable, "/bin/cat"}, [in, out, binary]),
        SpawnOpen = SysMisc(),
        Close(Spawn),
        SpawnClosed = SysMisc(),
        Fd = open_port({fd, 0, 1}, [out, binary]),
        FdOpen = SysMisc(),
        Close(Fd),
        {Before, SpawnOpen, SpawnClosed, FdOpen, SysMisc()}
    end"#;
    for flags in [
        &["+IOs", "true"][..],
        &["+IOt", "2", "+IOp", "2", "+IOs", "false"][..],
    ] {
        compare(flags, expr);
    }
}

#[test]
fn poll_threads_in_msacc_match_erl() {
    compare(
        &["+IOt", "3", "+IOp", "2"],
        "begin \
            erlang:system_flag(microstate_accounting, true), \
            lists:sort([{T, I} || #{type := T, id := I} \
                <- erlang:statistics(microstate_accounting), T =:= poll]) \
        end",
    );
}

#[test]
fn tcp_echo_over_every_pollset_matches_erl() {
    // Enough loopback connections that both pollsets of `+IOp 2` serve descriptors; each
    // passive recv waits in the poll thread of its descriptor's pollset.
    compare(
        &["+IOt", "2", "+IOp", "2", "+IOs", "false"],
        "begin \
            {ok, L} = gen_tcp:listen(0, [binary, {ip, {127,0,0,1}}, {active, false}]), \
            {ok, Port} = inet:port(L), \
            Pairs = [begin \
                {ok, C} = gen_tcp:connect({127,0,0,1}, Port, [binary, {active, false}]), \
                {ok, S} = gen_tcp:accept(L), \
                {C, S} \
            end || _ <- lists:seq(1, 8)], \
            R = [begin \
                ok = gen_tcp:send(C, <<N:32>>), \
                {ok, <<N:32>>} = gen_tcp:recv(S, 4, 5000), \
                ok = gen_tcp:send(S, <<(N + 1):32>>), \
                {ok, <<M:32>>} = gen_tcp:recv(C, 4, 5000), \
                M \
            end || {N, {C, S}} <- lists:enumerate(Pairs)], \
            [begin gen_tcp:close(C), gen_tcp:close(S) end || {C, S} <- Pairs], \
            gen_tcp:close(L), \
            R \
        end",
    );
}

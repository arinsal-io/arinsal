use std::path::{Path, PathBuf};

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

//! The exit of a process with an unread priority message and more signals in its queue than one
//! slice of the exit handles. `erl` 29.1.1 dies of it with a segmentation fault
//! (erl_proc_sig_queue.c, erts_proc_sig_handle_exit destroys the priority queue info again after
//! the yield), so there is no reference to compare with.

const MODULE: &str = "exit_priority_queue_yield";

const SOURCE: &str = r#"-module(exit_priority_queue_yield).
-export([run/0]).

run() ->
    %% The one scheduler runs nothing else until the signals are queued.
    process_flag(priority, max),
    process_flag(message_queue_data, off_heap),
    Me = self(),
    P = spawn_opt(fun() -> Me ! alias([priority]), receive never -> ok end end, [{priority, low}]),
    A = receive X -> X end,
    timer:sleep(20),
    erlang:send(A, hello, [priority]),
    exit(P, kill),
    Refs = [begin R = monitor(process, P), P ! N, R end || N <- lists:seq(1, 30000)],
    process_flag(priority, normal),
    [Why] = lists:usort([receive {'DOWN', R, process, P, W} -> W after 60000 -> hang end || R <- Refs]),
    Why.
"#;

#[test]
fn exit_with_a_priority_queue_and_a_long_signal_queue() {
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("erlc");
    let dir = std::env::temp_dir().join(format!("arinsal-{MODULE}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the code directory");
    std::fs::write(dir.join(format!("{MODULE}.beam")), beam).expect("write beam");
    let cli = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let result = crate::common::eval_once(&cli, &["+S", "1"], &dir, &format!("{MODULE}:run()"));
    drop(std::fs::remove_dir_all(&dir));
    assert_eq!(result, Some(arinsal_etf::OwnedTerm::Atom("noproc".into())));
}

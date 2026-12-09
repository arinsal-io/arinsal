//! `net_kernel:start/stop/start` returns the node to `nonode@nohost` as erts does
//! (dist.c setnode_2, set_node_not_alive). The same script runs on `erl` and on Arinsal and the
//! outputs must be equal.
use arinsal_difftest::child::CommandExt as _;
use similar_asserts::assert_eq;
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

fn otp_root() -> std::ffi::OsString {
    std::env::var_os("ARINSAL_OTP_ROOT").unwrap_or_else(|| {
        let output = arinsal_difftest::child::timeout()
            .args([
                "30",
                "erl",
                "-noshell",
                "-eval",
                "io:format(\"~s\",[code:root_dir()]),halt().",
            ])
            .output_polled()
            .expect("OTP 29.1.1 root: set ARINSAL_OTP_ROOT or put erl on PATH");
        String::from_utf8_lossy(&output.stdout).trim().into()
    })
}

fn run(binary: &std::path::Path, expression: &str) -> String {
    let output = arinsal_difftest::child::timeout()
        .env("ARINSAL_OTP_ROOT", otp_root())
        .args(["--kill-after=3", "120"])
        .arg(binary)
        .args([
            "-noshell",
            "-kernel",
            "inet_dist_use_interface",
            "{127,0,0,1}",
            "-eval",
            expression,
        ])
        .stdin(Stdio::null())
        .output_polled()
        .expect("run node");
    assert!(
        output.status.success(),
        "{} exited {}\n{}\n{}",
        binary.display(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn arinsal_binary() -> std::path::PathBuf {
    std::env::current_exe()
        .expect("current test executable")
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .expect("target directory")
        .join("release/arinsal")
}

fn script(tag: &str) -> String {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let (a, b) = (format!("rs_{tag}_a{unique}"), format!("rs_{tag}_b{unique}"));
    format!(
        "P=fun(T) -> io:format(\"~p~n\",[T]) end, \
         P({{start,node(),nodes(),erlang:is_alive()}}), \
         ok=net_kernel:monitor_nodes(true,#{{connection_id=>true,node_type=>all,nodedown_reason=>true}}), \
         {{ok,_}}=net_kernel:start([{a},shortnames]), \
         receive {{nodeup,N1,I1}} -> P({{up,N1=:=node(),I1}}) after 5000 -> P(no_nodeup) end, \
         P({{up,hd(string:split(atom_to_list(node()),\"@\")) =:= \"{a}\",nodes(),erlang:is_alive()}}), \
         C1=erlang:system_info(creation), P({{creation_ok,C1>=4}}), \
         {{error,_}}=net_kernel:start([{b},shortnames]), \
         ok=net_kernel:stop(), \
         receive {{nodedown,_,I2}} -> P({{down,I2}}) after 5000 -> P(no_nodedown) end, \
         timer:sleep(300), \
         P({{stopped,node(),nodes(),erlang:is_alive(),erlang:system_info(creation)}}), \
         {{ok,_}}=net_kernel:start([{b},shortnames]), \
         receive {{nodeup,_,I3}} -> P({{up_again,I3}}) after 5000 -> P(no_nodeup2) end, \
         P({{again,erlang:is_alive(),erlang:system_info(creation)>=4}}), \
         ok=net_kernel:stop(), timer:sleep(300), P({{end_state,node(),erlang:is_alive()}}), halt()."
    )
}

#[test]
fn net_kernel_start_stop_start_matches_erl() {
    let erl = arinsal_difftest::child::timeout()
        .args(["30", "erl", "-noshell", "-eval", "halt()."])
        .status_polled();
    if erl.is_err() {
        eprintln!("skipped: erl is not on PATH");
        return;
    }
    let binary = arinsal_binary();
    assert!(
        binary.exists(),
        "build the release binary first: cargo build --release -p arinsal_erl_main"
    );
    let expected = run(std::path::Path::new("erl"), &script("e"));
    let actual = run(&binary, &script("a"));
    assert!(expected.contains("end_state"), "erl output: {expected}");
    assert_eq!(
        normalize(&actual),
        normalize(&expected),
        "arinsal: {actual}"
    );
}

#[test]
fn setnode_creation_skips_live_incarnations() {
    for (start, live, unused, chosen) in [(3, "[4,5]", 6, 6), (u32::MAX, "[4294967295,4]", 5, 5)] {
        // Keep two external pids alive across setnode/2. GC releases the third one, leaving
        // its entry pending deletion. The registered process satisfies setnode/2 without
        // opening a listening socket.
        let expression = format!(
            "N=pid_creation_test@localhost, A=atom_to_binary(N,utf8), \
             Pid=fun(C) -> binary_to_term(<<131,88,119,(byte_size(A)),A/binary,47:32,0:32,C:32>>) end, \
             Drop=fun() -> is_pid(Pid({unused})) end, true=Drop(), true=erlang:garbage_collect(), \
             Live=[Pid(C) || C <- {live}], \
             K=spawn(fun() -> receive stop -> ok end end), true=register(net_kernel,K), \
             true=erlang:setnode(N,{start}), \
             io:format(\"creation=~p~n\",[{{erlang:system_info(creation),[node(P)=:=N || P <- Live]}}]), \
             halt()."
        );
        let expected = run(std::path::Path::new("erl"), &expression);
        assert_eq!(
            expected.trim(),
            format!("creation={{{chosen},[true,true]}}")
        );
        assert_eq!(run(&arinsal_binary(), &expression), expected);
    }
}

fn normalize(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join("\n")
}

/// bif.c `demonitor` of a monitor by name whose node has no connection yet: the entry is
/// looked up with `erts_sysname_to_connected_dist_entry`, finds no controller and returns
/// `am_false` (`demonitor/2` `info` gives `false`); the monitor's DOWN is `noconnection`.
#[test]
fn demonitor_of_name_monitor_without_connection_matches_erl() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let expression = |tag: &str| {
        format!(
            "{{ok,_}}=net_kernel:start([dm_{tag}{unique},shortnames]), \
             N=list_to_atom(\"dm_nobody{unique}@localhost\"), \
             R=erlang:monitor(process,{{foo,N}}), A=erlang:demonitor(R,[info]), \
             R2=erlang:monitor(process,{{foo,N}}), B=erlang:demonitor(R2,[info,flush]), \
             R3=erlang:monitor(process,{{foo,N}}), \
             C=receive {{'DOWN',R3,_,_,W}} -> W after 10000 -> timeout end, \
             io:format(\"dm=~p~n\",[{{A,B,C}}]), halt()."
        )
    };
    let expected = run(std::path::Path::new("erl"), &expression("e"));
    assert_eq!(expected.trim(), "dm={false,false,noconnection}");
    assert_eq!(run(&arinsal_binary(), &expression("a")), expected);
}

/// A connection port killed while `ERTS_PORT_TASK_DIST_CMD` tasks and suspended busy senders
/// are queued (dist.c erts_dist_command exits the port when the entry is exiting; the
/// port's `ERTS_PTS_FLG_EXIT`, set by erl_port_task.c erts_port_task_free_port, ends the
/// write loop and drops the taken buffers): the node goes down with reason `disconnect`,
/// every sender resumes, and the node can connect again.
#[test]
fn disconnect_with_queued_dist_output_matches_erl() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let expression = |tag: &str| {
        format!(
            "P=fun(T) -> io:format(\"~p~n\",[T]) end, \
             {{ok,_}}=net_kernel:start(['pe_a{tag}{unique}@localhost',shortnames]), \
             {{ok,Peer,B}}=peer:start(#{{name=>pe_b{tag}{unique}, host=>\"localhost\", \
               connection=>standard_io, exec=>os:find_executable(\"erl\"), \
               args=>[\"-setcookie\",atom_to_list(erlang:get_cookie()), \
                      \"-kernel\",\"inet_dist_use_interface\",\"{{127,0,0,1}}\"]}}), \
             pong=net_adm:ping(B), \
             ok=net_kernel:monitor_nodes(true,#{{nodedown_reason=>true}}), \
             Sink=erpc:call(B,erlang,spawn,[timer,sleep,[infinity]]), \
             Big=binary:copy(<<1>>,1 bsl 20), Self=self(), \
             Ss=[spawn(fun() -> [Sink ! {{I,Big}} || I <- lists:seq(1,100)], Self ! {{done,self()}} end) \
                 || _ <- lists:seq(1,4)], \
             timer:sleep(20), \
             P({{disconnect,erlang:disconnect_node(B)}}), \
             P({{down,receive {{nodedown,B,I}} -> I after 10000 -> none end}}), \
             P({{senders,[receive {{done,S}} -> ok after 20000 -> stuck end || S <- Ss]}}), \
             P({{ping,net_adm:ping(B)}}), \
             P({{call,erpc:call(B,erlang,node,[]) =:= B}}), \
             peer:stop(Peer), halt()."
        )
    };
    let expected = run(std::path::Path::new("erl"), &expression("e"));
    assert_eq!(
        normalize(&expected),
        "{disconnect,true}\n{down,#{nodedown_reason => disconnect}}\n{senders,[ok,ok,ok,ok]}\n{ping,pong}\n{call,true}"
    );
    assert_eq!(
        normalize(&run(&arinsal_binary(), &expression("a"))),
        normalize(&expected)
    );
}

/// dist.c `erts_is_this_node_alive` (`erlang:is_alive/0`): a dynamic node name (persistent term
/// `{erts_internal, dynamic_node_name}`) counts as alive for `monitor(process, {Name, Node})` and
/// `monitor_node/2,3`, while `erts_dsig_prepare` still sees `erts_is_alive == 0`, so both go down
/// at once with `noconnection`. Without the dynamic name they raise `badarg` / `notalive`.
#[test]
fn dynamic_node_name_monitors_match_erl() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let expression = format!(
        "P=fun(T) -> io:format(\"~p~n\",[T]) end, \
         N=list_to_atom(\"dn_nobody{unique}@localhost\"), \
         E=fun(F) -> try F() of _ -> ok catch C:R -> {{C,R}} end end, \
         P({{before,E(fun() -> erlang:monitor(process,{{foo,N}}) end), \
             E(fun() -> erlang:monitor_node(N,true) end)}}), \
         ok=erts_internal:dynamic_node_name(true), \
         P({{dyn,erlang:is_alive(),node()}}), \
         R=erlang:monitor(process,{{foo,N}}), \
         P({{mon,receive {{'DOWN',R,process,{{foo,N}},W}} -> W after 10000 -> timeout end}}), \
         true=erlang:monitor_node(N,true), \
         P({{nodedown,receive {{nodedown,N}} -> ok after 10000 -> timeout end}}), \
         ok=erts_internal:dynamic_node_name(false), \
         P({{after_off,E(fun() -> erlang:monitor(process,{{foo,N}}) end), \
             E(fun() -> erlang:monitor_node(N,true) end)}}), \
         halt()."
    );
    let expected = run(std::path::Path::new("erl"), &expression);
    assert_eq!(
        normalize(&expected),
        "{before,{error,badarg},{error,notalive}}\n{dyn,true,nonode@nohost}\n{mon,noconnection}\n{nodedown,ok}\n{after_off,{error,badarg},{error,notalive}}"
    );
    assert_eq!(
        normalize(&run(&arinsal_binary(), &expression)),
        normalize(&expected)
    );
}

/// Senders killed while a busy distribution entry keeps them suspended in the middle of a
/// fragmented send all finish their exit: every spawned process traces `out_exited`. The
/// entry resumes a sender named by its pid through `erts_pid2proc(NULL, 0, pid,
/// ERTS_PROC_LOCK_STATUS)` (erl_process.c erts_resume_processes), which finds no exiting
/// process, so it never releases a suspend that the exit's own send
/// (ERTS_CONTINUE_EXIT_DIST_SEND) takes after `p->rcount = 0`.
#[test]
fn killed_busy_dist_senders_finish_exit_matches_erl() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let expression = |tag: &str| {
        format!(
            "P=fun(T) -> io:format(\"~p~n\",[T]) end, \
             {{ok,_}}=net_kernel:start(['xf_a{tag}{unique}@localhost',shortnames]), \
             {{ok,Peer,B}}=peer:start(#{{name=>xf_b{tag}{unique}, host=>\"localhost\", \
               connection=>standard_io, exec=>os:find_executable(\"erl\"), \
               args=>[\"-setcookie\",atom_to_list(erlang:get_cookie()), \
                      \"-kernel\",\"inet_dist_use_interface\",\"{{127,0,0,1}}\"]}}), \
             pong=net_adm:ping(B), \
             Tracer=spawn(fun() -> process_flag(message_queue_data,off_heap), \
               G=fun G(S,X) -> receive \
                   {{trace,Pid,spawned,_,_}} -> G(S+1,X#{{Pid=>true}}); \
                   {{trace,Pid,out_exited,_}} -> G(S,maps:remove(Pid,X)); \
                   {{trace,_,_,_}} -> G(S,X); \
                   {{trace,_,_,_,_}} -> G(S,X); \
                   {{count,From}} -> From ! {{count,S,map_size(X)}}, G(S,X) end end, \
               G(0,#{{}}) end), \
             Payload=[<<0:100000/unit:8>> || _ <- lists:seq(1,10)], \
             Echo=fun E() -> receive {{From,Msg}} -> From ! erlang:iolist_size(Msg), E() end end, \
             Start=fun St(_,0) -> ok; St(Remote,N) -> \
               Local=spawn_link(fun S() -> Remote ! {{self(),Payload}}, receive _ -> ok end, S() end), \
               receive {{'EXIT',Local,_}} -> St(Remote,N-1) \
               after 100 -> exit(Local,die), \
                 receive {{'EXIT',Local,_}} -> St(Remote,N-1) after 30000 -> exit({{stuck,Local}}) end \
               end end, \
             Pinger=fun() -> process_flag(trap_exit,true), Remote=spawn_link(B,Echo), \
               Start(Remote,40), exit(Remote,die), \
               receive {{'EXIT',Remote,_}} -> ok after 30000 -> exit(remote_stuck) end end, \
             erlang:trace(self(),true,[{{tracer,Tracer}},set_on_spawn,procs,exiting]), \
             Ms=[monitor(process,spawn(Pinger)) || _ <- lists:seq(1,100)], \
             [receive {{'DOWN',M,_,_,R}} -> normal=R after 120000 -> exit(pinger_stuck) end || M <- Ms], \
             erlang:trace(self(),false,[all]), \
             Wait=fun W(T) -> Tracer ! {{count,self()}}, \
               receive {{count,S,0}} -> {{S,0}}; \
                 {{count,S,Missing}} when T =:= 0 -> {{S,Missing}}; \
                 {{count,_,_}} -> timer:sleep(100), W(T-1) \
               after 10000 -> no_count end end, \
             P({{spawned_missing,Wait(100)}}), \
             peer:stop(Peer), halt()."
        )
    };
    let expected = run(std::path::Path::new("erl"), &expression("e"));
    assert_eq!(normalize(&expected), "{spawned_missing,{4100,0}}");
    assert_eq!(
        normalize(&run(&arinsal_binary(), &expression("a"))),
        normalize(&expected)
    );
}

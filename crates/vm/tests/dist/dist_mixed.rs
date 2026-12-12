use arinsal_difftest::child::ReapedChild;
use arinsal_difftest::child::{ChildExt as _, CommandExt as _};
use similar_asserts::assert_eq;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static NEXT_CASE: AtomicUsize = AtomicUsize::new(1);
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn serial_test() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

fn short_hostname() -> String {
    "localhost".to_owned()
}

fn otp_root() -> std::ffi::OsString {
    std::env::var_os("ARINSAL_OTP_ROOT").unwrap_or_else(|| {
        let output = std::process::Command::new("erl")
            .args([
                "-noshell",
                "-eval",
                "io:format(\"~s\",[code:root_dir()]),halt().",
            ])
            .output_polled()
            .expect("OTP 29.1.1 root: set ARINSAL_OTP_ROOT or put erl on PATH");
        String::from_utf8_lossy(&output.stdout).trim().into()
    })
}

fn unique_suffix(id: usize) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}{:x}{id:04x}", std::process::id(), nanos)
}

struct ErlNode {
    child: ReapedChild,
    stdin: Option<ChildStdin>,
}

struct ArinsalNode {
    child: ReapedChild,
    stdin: Option<ChildStdin>,
    node: String,
}

impl Drop for ArinsalNode {
    fn drop(&mut self) {
        drop(self.stdin.take());
        for _ in 0..20 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop_process_group(&mut self.child);
    }
}

impl Drop for ErlNode {
    fn drop(&mut self) {
        drop(self.stdin.take());
        for _ in 0..20 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop_process_group(&mut self.child);
    }
}

fn stop_process_group(child: &mut ReapedChild) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    let pid = child.id();
    drop(
        Command::new("/bin/kill")
            .args(["-KILL", &format!("-{pid}")])
            .status_polled(),
    );
    drop(child.kill());
    drop(child.wait_polled());
}

/// Waits until the node prints `DM_READY`, which its -eval expression does once the
/// registered process that the clients message exists. Boot time depends on machine load,
/// so the deadline only bounds a node that never boots (the node itself runs under
/// `timeout 300`); a fixed sleep after the epmd registration raced -eval.
fn wait_node_ready(stdout: ChildStdout, what: &str) {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut ready = Some(ready_tx);
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line == "DM_READY" {
                if let Some(tx) = ready.take() {
                    let _delivery = tx.send(());
                }
            } else {
                eprintln!("{line}");
            }
        }
    });
    if ready_rx.recv_timeout(Duration::from_secs(300)).is_err() {
        panic!("{what} did not become ready");
    }
}

fn start_erl() -> (ErlNode, String, String, String) {
    start_erl_with(&[])
}

fn start_erl_with(extra: &[&str]) -> (ErlNode, String, String, String) {
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let suffix = unique_suffix(id);
    let node = format!("dm_e{suffix}");
    let cookie = format!("dm_cookie_{suffix}");
    let host = short_hostname();
    let local_node = format!("{node}@{host}");
    let expression = "Port=open_port({fd,0,1},[eof]), register(echo,self()), io:put_chars(\"DM_READY\\n\"), Loop=fun Again() -> receive {Port,eof} -> halt(0); {get_alias,From} -> From ! {remote_alias,erlang:alias()}, Again(); {alias_roundtrip,From,Msg} -> From ! {alias_ack,Msg}, Again(); {From,Msg,Alias} -> Reply={self(),Msg,Port,make_ref()}, From ! {pid,Reply}, {mixed_receiver,node(From)} ! {name,Reply}, Alias ! {alias,Reply}, Again() end end, Loop().";
    let mut child = arinsal_difftest::child::timeout()
        .args([
            "--kill-after=3",
            "300",
            "erl",
            "-noshell",
            "-sname",
            &local_node,
            "-kernel",
            "inet_dist_use_interface",
            "{127,0,0,1}",
            "-setcookie",
            &cookie,
        ])
        .args(extra)
        .args(["-eval", expression])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn_reaped()
        .expect("start timeout-supervised OTP node");
    let stdin = child.stdin.take().expect("Erlang stdin pipe");
    let stdout = child.stdout.take().expect("Erlang stdout pipe");
    let child = ErlNode {
        child,
        stdin: Some(stdin),
    };
    let remote_node = format!("{node}@{host}");
    wait_node_ready(stdout, &format!("OTP node {node}"));
    (child, remote_node, cookie, host)
}

fn arinsal_eval(cookie: &str, host: &str, expression: &str) -> String {
    arinsal_eval_with_dist_buffer(cookie, host, expression, None)
}

fn arinsal_eval_with_dist_buffer(
    cookie: &str,
    host: &str,
    expression: &str,
    busy_limit_kb: Option<&str>,
) -> String {
    arinsal_eval_with(cookie, host, expression, busy_limit_kb, &[])
}

fn arinsal_eval_with(
    cookie: &str,
    host: &str,
    expression: &str,
    busy_limit_kb: Option<&str>,
    extra: &[&str],
) -> String {
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let node = format!("dm_a{}", unique_suffix(id));
    let local_node = format!("{node}@{host}");
    let binary = std::env::current_exe()
        .expect("current test executable")
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .expect("target directory")
        .join("release/arinsal");
    let mut command = arinsal_difftest::child::timeout();
    command.env("ARINSAL_OTP_ROOT", otp_root());
    command.args([
        "--kill-after=3",
        // The call sequence can approach 30 seconds when the host is CPU-loaded.
        "60",
        binary.to_str().expect("UTF-8 arinsal path"),
        "-noshell",
    ]);
    if let Some(limit) = busy_limit_kb {
        command.args(["+zdbbl", limit]);
    }
    command.args(extra);
    let output = command
        .args([
            "-sname",
            &local_node,
            "-kernel",
            "inet_dist_use_interface",
            "{127,0,0,1}",
            "-setcookie",
            cookie,
            "-eval",
            &format!("{expression}, halt()."),
        ])
        .process_group(0)
        .output_polled()
        .expect("run timeout-supervised Arinsal node");
    assert!(
        output.status.success(),
        "Arinsal failed with {}: stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(stdout.contains("DIST_MIXED_OK"), "{stdout}");
    let _ = host;
    stdout
}

fn start_arinsal_server(cookie: &str, host: &str) -> (ArinsalNode, String) {
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let node = format!("dm_s{}", unique_suffix(id));
    let local_node = format!("{node}@{host}");
    let binary = std::env::current_exe()
        .expect("current test executable")
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .expect("target directory")
        .join("release/arinsal");
    let server = "Run=fun() -> Port=open_port({fd,0,1},[eof]), true=register(mixed_receiver,self()), Alias=erlang:alias(), io:put_chars(\"DM_READY\\n\"), Loop=fun Again() -> receive {Port,eof} -> halt(0); {get_handles,Caller} -> Caller ! {handles,self(),Alias}, Again(); {pid,Caller,Msg} -> Caller ! {pid_reply,self(),Msg}, Again(); {name,Caller,Msg} -> Caller ! {name_reply,self(),Msg}, Again(); {alias,Caller,Msg} -> Caller ! {alias_reply,self(),Msg}, Again() end end, Loop() end, try Run() catch Class:Reason:Stack -> io:format(standard_error,\"DIST_SERVER_ERROR ~p:~p~n~p~n\",[Class,Reason,Stack]), erlang:raise(Class,Reason,Stack) end.";
    let mut command = arinsal_difftest::child::timeout();
    command.env("ARINSAL_OTP_ROOT", otp_root());
    let mut child = command
        .args([
            "--kill-after=3",
            "300",
            binary.to_str().expect("UTF-8 arinsal path"),
            "-noshell",
            "-sname",
            &local_node,
            "-kernel",
            "inet_dist_use_interface",
            "{127,0,0,1}",
            "-setcookie",
            cookie,
            "-eval",
            server,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn_reaped()
        .expect("start timeout-supervised Arinsal server");
    let stdin = child.stdin.take().expect("Arinsal stdin pipe");
    let stdout = child.stdout.take().expect("Arinsal stdout pipe");
    let child = ArinsalNode {
        child,
        stdin: Some(stdin),
        node: format!("{node}@{host}"),
    };
    let remote_node = child.node.clone();
    wait_node_ready(stdout, &format!("Arinsal node {node}"));
    (child, remote_node)
}

fn otp_eval(cookie: &str, expression: &str) -> String {
    otp_eval_with_dist_buffer(cookie, expression, None)
}

fn otp_eval_with_dist_buffer(
    cookie: &str,
    expression: &str,
    busy_limit_kb: Option<&str>,
) -> String {
    otp_eval_with(cookie, expression, busy_limit_kb, &[])
}

fn otp_eval_with(
    cookie: &str,
    expression: &str,
    busy_limit_kb: Option<&str>,
    extra: &[&str],
) -> String {
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let node = format!("dm_o{}", unique_suffix(id));
    let local_node = format!("{node}@localhost");
    let mut command = arinsal_difftest::child::timeout();
    command.args([
        "--kill-after=3",
        // Reference call budget: a distributed comparison can exceed 30 seconds under load.
        "300",
        "erl",
        "-noshell",
        "-sname",
        &local_node,
        "-kernel",
        "inet_dist_use_interface",
        "{127,0,0,1}",
        "-setcookie",
        cookie,
    ]);
    if let Some(limit) = busy_limit_kb {
        command.args(["+zdbbl", limit]);
    }
    command.args(extra);
    let output = command
        .args(["-eval", &format!("{expression}, halt().")])
        .process_group(0)
        .stdin(Stdio::null())
        .output_polled()
        .expect("run timeout-supervised OTP client");
    assert!(
        output.status.success(),
        "OTP failed with {}: stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn node_literal(node: &str) -> String {
    format!("'{}'", node.replace('\'', "\\'"))
}

#[test]
fn dist_mixed_connect_ping_and_reconnect() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            "N={n}, ok=net_kernel:monitor_nodes(true, #{{connection_id=>true,node_type=>visible}}), pong=net_adm:ping(N), receive {{nodeup,N,#{{connection_id:=Cid,node_type:=visible}}}} when is_integer(Cid) -> ok after 10000 -> exit(no_nodeup) end, io:format(\"PING_OK~n\"), io:format(\"DISCONNECT ~p~n\",[erlang:disconnect_node(N)]), pong=net_adm:ping(N), receive {{nodeup,N,#{{connection_id:=ReconnectCid,node_type:=visible}}}} when is_integer(ReconnectCid) -> ok after 10000 -> exit(no_reconnect_up) end, ok=net_kernel:monitor_nodes(false, #{{connection_id=>true,node_type=>visible}}), io:format(\"DIST_MIXED_OK connect~n\")"
        ),
    );
}

#[test]
fn dist_mixed_get_dflags_matches_otp_peer() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            "N={n}, pong=net_adm:ping(N), Local=erts_internal:get_dflags(), Remote=rpc:call(N,erts_internal,get_dflags,[]), true=(Local=:=Remote), io:format(\"DIST_MIXED_OK dflags ~p~n\",[Local])"
        ),
    );
}

#[test]
fn dist_mixed_get_dflags_named_arinsal_handshake() {
    let _serial = serial_test();
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let cookie = format!("dm_cookie_{}_{id:04x}", std::process::id() % 100_000);
    let host = short_hostname();
    let (_server, node) = start_arinsal_server(&cookie, &host);
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            "N={n}, pong=net_adm:ping(N), Local=erts_internal:get_dflags(), Remote=rpc:call(N,erts_internal,get_dflags,[]), true=(Local=:=Remote), io:format(\"DIST_MIXED_OK arinsal_dflags ~p~n\",[Local])"
        ),
    );
}

#[test]
fn dist_mixed_pid_name_alias_and_rich_payload() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            "N={n}, pong=net_adm:ping(N), register(mixed_receiver,self()), Big=binary:copy(<<7>>,300000), Ref=make_ref(), Map=#{{a => [1.5,1 bsl 100,<<\"x\">>]}}, ExportFun=fun lists:reverse/1, Msg={{self(),Ref,Map,ExportFun,Big}}, Alias=erlang:alias(), {{echo,N}} ! {{self(),Msg,Alias}}, {{RemotePid,RemotePort,RemoteRef,EchoedMsg}}=receive {{pid,{{RemotePid1,EchoedMsg1,RemotePort1,RemoteRef1}}}} -> {{RemotePid1,RemotePort1,RemoteRef1,EchoedMsg1}} after 10000 -> exit(no_pid_reply) end, {{RemotePid2,RemotePort2,RemoteRef2,EchoedNameMsg}}=receive {{name,{{RemotePid3,EchoedNameMsg1,RemotePort3,RemoteRef3}}}} -> {{RemotePid3,RemotePort3,RemoteRef3,EchoedNameMsg1}} after 10000 -> exit(no_name_reply) end, {{RemotePid4,RemotePort4,RemoteRef4,EchoedAliasMsg}}=receive {{alias,{{RemotePid5,EchoedAliasMsg1,RemotePort5,RemoteRef5}}}} -> {{RemotePid5,RemotePort5,RemoteRef5,EchoedAliasMsg1}} after 10000 -> exit(no_alias_reply) end, true=(EchoedMsg=:=Msg), true=(EchoedNameMsg=:=Msg), true=(EchoedAliasMsg=:=Msg), true=is_pid(RemotePid), true=is_port(RemotePort), true=is_reference(RemoteRef), true=is_pid(RemotePid2), true=is_port(RemotePort2), true=is_reference(RemoteRef2), true=is_pid(RemotePid4), true=is_port(RemotePort4), true=is_reference(RemoteRef4), true=erlang:unalias(Alias), io:format(\"DIST_MIXED_OK payload~n\")"
        ),
    );
}

#[test]
fn dist_mixed_arinsal_fragmented_alias_send() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        "Parent=self(), Monitor=spawn(fun() -> receive {{monitor,_,busy_dist_port,_}}=Event -> Parent ! Event end end), erlang:system_monitor(Monitor,[{{busy_dist_port,true}}]), N={n}, pong=net_adm:ping(N), {{echo,N}} ! {{get_alias,self()}}, Alias=receive {{remote_alias,A}} -> A after 10000 -> exit(no_alias) end, Big=binary:copy(<<11>>,30000000), Alias ! {{alias_roundtrip,self(),Big}}, receive {{alias_ack,Big}} -> ok after 10000 -> exit(no_alias_reply) end, receive {{monitor,_,busy_dist_port,_}} -> ok after 10000 -> exit(no_busy_dist_port) end, io:format(\"DIST_MIXED_OK fragmented_alias~n\")"
    );
    let otp_output = otp_eval_with_dist_buffer(&cookie, &expression, Some("1"));
    assert!(
        otp_output.contains("DIST_MIXED_OK fragmented_alias"),
        "{otp_output}"
    );
    arinsal_eval_with_dist_buffer(&cookie, &host, &expression, Some("1"));
}

/// A process that exits with a message from another node to its alias still in its signal
/// queue drops it with its `ErtsDistExternal`, whole or fragmented (erl_proc_sig_queue.c,
/// erts_proc_sig_handle_exit and erts_proc_sig_cleanup_non_msg_signal). The owner spins until
/// a message the other node sends after the alias message arrives, then exits.
#[test]
fn dist_alias_message_queued_at_exit_is_dropped_like_otp() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), Me=self(), ",
            "One=fun(Size) -> ",
            "T=ets:new(senyal,[public]), ",
            "H=spawn(fun() -> receive go -> ets:insert(T,{{go}}) after 10000 -> ok end end), ",
            "Spin=fun Spin(D) -> case ets:member(T,go) orelse erlang:monotonic_time(millisecond) > D of true -> ok; false -> Spin(D) end end, ",
            "{{P,M}}=spawn_monitor(fun() -> A=alias(), Me ! {{alias,self(),A}}, Spin(erlang:monotonic_time(millisecond)+5000), exit(adeu) end), ",
            "A=receive {{alias,P,A0}} -> A0 after 5000 -> exit(no_alias) end, ",
            "Big=binary:copy(<<\"hola\">>,Size), ",
            "ok=erpc:cast(N,fun() -> A ! {{hola,Big}}, H ! go end), ",
            "R=receive {{'DOWN',M,process,P,Reason}} -> Reason after 5000 -> timeout end, ",
            "true=ets:delete(T), R end, ",
            "[adeu]=lists:usort([One(S) || S <- lists:duplicate(100,1) ++ lists:duplicate(50,100000)]), ",
            "io:format(\"DIST_MIXED_OK alias_at_exit~n\")"
        ),
        n = n
    );
    let otp_output = otp_eval(&cookie, &expression);
    assert!(
        otp_output.contains("DIST_MIXED_OK alias_at_exit"),
        "{otp_output}"
    );
    arinsal_eval(&cookie, &host, &expression);
}

#[test]
fn dist_ctrl_put_data_borrows_aligned_subbinary_like_otp() {
    let _serial = serial_test();
    let expression = r#"
        N = dist_binary_controller@localhost,
        Flags = element(2, erts_internal:get_dflags()) bor 1,
        Parent = self(),
        Payload = binary:copy(<<42>>, 512),
        <<131,Control/binary>> = term_to_binary({2,'',Parent}),
        <<131,Body/binary>> = term_to_binary(Payload),
        Packet = <<131,68,0,Control/binary,Body/binary>>,
        Size = byte_size(Packet),
        Controller = spawn(fun() ->
            _ = erts_internal:new_connection(N),
            D = erlang:setnode(N, self(), {Flags, 1}),
            ok = erlang:dist_ctrl_input_handler(D, self()),
            <<_:64,Aligned:Size/binary,_:64>> = <<0:64,Packet/binary,0:64>>,
            <<_:1,Unaligned:Size/binary,_:7>> = <<0:1,Packet/binary,0:7>>,
            ok = erlang:dist_ctrl_put_data(D, Aligned),
            ok = erlang:dist_ctrl_put_data(D, Unaligned),
            receive stop -> ok end
        end),
        Sizes = [receive B when B =:= Payload -> binary:referenced_byte_size(B)
                 after 10000 -> exit(no_binary) end || _ <- [1,2]],
        Controller ! stop,
        io:format("DIST_CTRL_BINARIES ~w~n", [Sizes])
    "#;
    let marker = "DIST_CTRL_BINARIES";
    let expected = local_eval(false, true, expression, marker);
    assert_eq!(local_eval(true, true, expression, marker), expected);
}

#[test]
fn dist_fragment_sequences_interleave_and_cleanup_matches_otp() {
    let _serial = serial_test();
    let expression = r#"
        N = distseq_fragment_controller@localhost,
        Flags = element(2, erts_internal:get_dflags()) bor 1,
        Parent = self(),
        <<131,Control/binary>> = term_to_binary({2,'',Parent}),
        First = fun(D, Seq, Count, Data) ->
            ok = erlang:dist_ctrl_put_data(D, <<131,69,Seq:64,Count:64,0,Control/binary,Data/binary>>)
        end,
        Last = fun(D, Seq, Data) ->
            ok = erlang:dist_ctrl_put_data(D, <<131,70,Seq:64,1:64,Data/binary>>)
        end,
        Controller = fun(Work) ->
            spawn(fun() ->
                _ = erts_internal:new_connection(N),
                D = erlang:setnode(N,self(),{Flags,1}),
                ok = erlang:dist_ctrl_input_handler(D,self()),
                Work(D)
            end)
        end,
        ok = net_kernel:monitor_nodes(true),
        High = 16#ffffffffffffffff,
        Ids = [8,4,12,2,6,10,14,1,3,5,7,9,11,13,15,High],
        C = Controller(fun(D) ->
            lists:foreach(fun(I) -> First(D,I,2,<<97>>) end, Ids),
            lists:foreach(fun(I) -> Last(D,I,<<(I rem 251)>>) end, lists:reverse(Ids)),
            lists:foreach(fun(I) -> First(D,I,2,<<97>>) end, lists:seq(1,4001)),
            Parent ! pending_sequences,
            receive stop -> ok end
        end),
        receive {nodeup,N} -> ok after 10000 -> exit(no_nodeup) end,
        lists:foreach(fun(I) ->
            Expected = I rem 251,
            receive Expected -> ok after 10000 -> exit({no_fragment,I}) end
        end, lists:reverse(Ids)),
        receive pending_sequences -> C ! stop after 10000 -> exit(no_pending_sequences) end,
        receive {nodedown,N} -> ok after 10000 -> exit(no_nodedown) end,
        _ = Controller(fun(D) ->
            First(D,8,1,<<97,255>>),
            First(D,9,2,<<97>>),
            First(D,9,1,<<97,254>>),
            receive stop -> ok end
        end),
        receive 255 -> ok after 10000 -> exit(no_reconnect_fragment) end,
        receive {nodedown,N} -> ok after 10000 -> exit(duplicate_sequence_accepted) end,
        receive 254 -> exit(duplicate_sequence_dispatched) after 0 -> ok end,
        io:format("DIST_MIXED_OK fragment sequences interleaved, cleaned and reused~n")
    "#;
    let expected = "DIST_MIXED_OK fragment sequences interleaved, cleaned and reused";
    let otp = otp_eval("distseq_cookie", expression);
    assert!(otp.contains(expected), "{otp}");
    let arinsal = arinsal_eval("distseq_cookie", &short_hostname(), expression);
    assert!(arinsal.contains(expected), "{arinsal}");
}

/// dist.c erts_net_message accepts the token field as supplied and keeps the original
/// control fragment when dispatching an exit with an inline reason.
#[test]
fn dist_inline_exit_and_trace_token_match_otp() {
    let _serial = serial_test();
    let expression = r#"
        N = inline_exit_controller@localhost,
        Flags = element(2, erts_internal:get_dflags()) bor 1,
        Me = self(),
        process_flag(trap_exit, true),
        NodeBin = atom_to_binary(N),
        NodeSize = byte_size(NodeBin),
        Remote = binary_to_term(<<131,88,100,NodeSize:16,NodeBin/binary,7:32,0:32,1:32>>),
        Reason = {inline_reason, lists:seq(1,128)},
        {Dead, Ref} = spawn_monitor(fun() -> ok end),
        receive {'DOWN',Ref,process,Dead,normal} -> ok after 10000 -> exit(no_down) end,
        C = spawn(fun() ->
            _ = erts_internal:new_connection(N),
            D = erlang:setnode(N,self(),{Flags,1}),
            ok = erlang:dist_ctrl_input_handler(D,self()),
            Send = fun(Seq, To) ->
                <<131,Body/binary>> = term_to_binary({8,Remote,To,Reason}),
                ok = erlang:dist_ctrl_put_data(D, <<131,69,Seq:64,1:64,0,Body/binary>>)
            end,
            Send(1, Dead),
            Send(2, Me),
            <<131,Control/binary>> = term_to_binary({12,'',Me,undefined}),
            <<131,Payload/binary>> = term_to_binary(token_field_consumed),
            ok = erlang:dist_ctrl_put_data(D, <<131,68,0,Control/binary,Payload/binary>>),
            receive stop -> ok end
        end),
        receive {'EXIT',Remote,Reason} -> ok after 10000 -> exit(no_inline_exit) end,
        receive token_field_consumed -> ok after 10000 -> exit(no_traced_message) end,
        C ! stop,
        io:format("DIST_MIXED_OK inline exit and trace token~n")
    "#;
    let expected = "DIST_MIXED_OK inline exit and trace token";
    let otp = otp_eval("inline_exit_cookie", expression);
    assert!(otp.contains(expected), "{otp}");
    let arinsal = arinsal_eval("inline_exit_cookie", &short_hostname(), expression);
    assert!(arinsal.contains(expected), "{arinsal}");
}

/// dist.c erts_net_message logs the decoded control with %.200T before taking the
/// connection down. Exercise a fragmented control so the formatter needs the live fragment.
#[test]
fn dist_invalid_control_logs_and_disconnects_like_otp() {
    let _serial = serial_test();
    let expression = r#"
        N = invalid_ctl_controller@localhost,
        Flags = element(2, erts_internal:get_dflags()) bor 1,
        ok = logger:add_primary_filter(capture_invalid_control,
            {fun(#{level := error, msg := {"~s~n",[Text]}}, To) ->
                    case lists:prefix("Invalid distribution message: ",Text) of
                        true -> To ! {logged,Text}, stop;
                        false -> ignore
                    end;
                (_,_) -> ignore end, self()}),
        ok = net_kernel:monitor_nodes(true),
        C = spawn(fun() ->
            _ = erts_internal:new_connection(N),
            D = erlang:setnode(N,self(),{Flags,1}),
            ok = erlang:dist_ctrl_input_handler(D,self()),
            Control = {0,lists:seq(100,400)},
            <<131,Body/binary>> = term_to_binary(Control),
            ok = erlang:dist_ctrl_put_data(D, <<131,69,1:64,1:64,0,Body/binary>>),
            receive stop -> ok end
        end),
        receive {nodeup,N} -> ok after 10000 -> exit(no_nodeup) end,
        receive {nodedown,N} -> ok after 10000 -> exit(no_nodedown) end,
        receive {logged,Text} -> io:format("DIST_MIXED_OK ~w~n", [Text])
        after 10000 -> exit(no_invalid_control_log) end,
        C ! stop
    "#;
    let result = |output: String| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK "))
            .expect("the logger captured the invalid control")
            .to_owned()
    };
    let otp = result(otp_eval("invalid_ctl_cookie", expression));
    let arinsal = result(arinsal_eval(
        "invalid_ctl_cookie",
        &short_hostname(),
        expression,
    ));
    assert_eq!(arinsal, otp);
}

/// A corrupted payload (with and without an atom translation table), a corrupted
/// distribution header and a packet without `VERSION_MAGIC` from a process controller log the
/// warning and error texts of external.c (`bad_dist_ext`, `erts_prepare_dist_ext`) and take the
/// connection down, as on `erl`. The local node name and the channel number (the atom index of
/// the peer's name) differ between the runtimes and are masked.
#[test]
fn dist_corrupted_input_logs_and_kills_connection_like_otp() {
    let _serial = serial_test();
    let expression = r#"
        N = baddist_controller@localhost,
        Flags = element(2, erts_internal:get_dflags()) bor 1,
        Parent = self(),
        ok = logger:add_primary_filter(capture_bad_dist_ext,
            {fun(#{level := Level, msg := {F, A}}, To) ->
                    Text = try lists:flatten(io_lib:format(F, A)) catch _:_ -> "" end,
                    case string:find(Text, "channel") of
                        nomatch -> ignore;
                        _ -> To ! {logged, Level, Text}, stop
                    end;
                (_, _) -> ignore end, Parent}),
        <<131,Control/binary>> = term_to_binary({2,'',Parent}),
        ok = net_kernel:monitor_nodes(true),
        Run = fun(Packet) ->
            C = spawn(fun() ->
                _ = erts_internal:new_connection(N),
                D = erlang:setnode(N,self(),{Flags,1}),
                ok = erlang:dist_ctrl_input_handler(D,self()),
                ok = erlang:dist_ctrl_put_data(D, Packet),
                receive stop -> ok end
            end),
            receive {nodeup,N} -> ok after 10000 -> exit(no_nodeup) end,
            receive Unexpected when not is_tuple(Unexpected) -> exit({decoded, Unexpected})
            after 1000 -> ok end,
            receive {nodedown,N} -> ok after 10000 -> exit(no_nodedown) end,
            C ! stop,
            {Level, Text} = receive {logged, L, T} -> {L, T} after 10000 -> exit(no_log) end,
            Masked = lists:flatten(string:replace(Text, atom_to_list(node()), "LOCAL", all)),
            Out = re:replace(Masked, "channel [0-9]+", "channel CHANNEL", [{return, list}]),
            io:format("DIST_MIXED_OK ~p ~p~n", [Level, Out])
        end,
        Run(<<131,68,0,Control/binary,104,2,97>>),
        Run(<<131,68,2,16#88,0,5,3,"foo",6,4,"bar1",Control/binary,104,3,82,0,82,1,107>>),
        Run(<<131,68,2,16#88>>),
        Run(<<130,68,0,Control/binary,97,1>>)
    "#;
    let lines = |output: &str| -> Vec<String> {
        output
            .lines()
            .filter(|line| line.starts_with("DIST_MIXED_OK "))
            .map(str::to_owned)
            .collect()
    };
    let otp = lines(&otp_eval("baddist_cookie", expression));
    assert_eq!(otp.len(), 4, "{otp:?}");
    let arinsal = lines(&arinsal_eval(
        "baddist_cookie",
        &short_hostname(),
        expression,
    ));
    similar_asserts::assert_eq!(arinsal, otp);
}

/// A message larger than the distribution buffer is sent as fragments. The sender parks in
/// `dsend_continue_trap/1` while the queue is busy (dist.c erts_dsig_send,
/// ERTS_DSIG_SEND_CONTINUE): the peer receives the data intact, another process keeps
/// running, and the sender is scheduled in again more than once, on `erl` and on Arinsal.
#[test]
fn dist_mixed_fragmented_send_context_trap() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        "N={n}, pong=net_adm:ping(N), {{echo,N}} ! {{get_alias,self()}}, Alias=receive {{remote_alias,A}} -> A after 10000 -> exit(no_alias) end, Big=binary:copy(<<7>>,30000000), Ticker=spawn(fun() -> (fun Tick(C) -> receive {{stop,F}} -> F ! {{ticks,C}} after 1 -> Tick(C+1) end end)(0) end), Tracer=spawn(fun() -> (fun Count(C) -> receive {{trace,_,in,_}} -> Count(C+1); {{trace,_,_,_}} -> Count(C); {{get,F}} -> F ! {{ins,C}} end end)(0) end), erlang:trace(self(),true,[running,{{tracer,Tracer}}]), Alias ! {{alias_roundtrip,self(),Big}}, Intact=receive {{alias_ack,Big}} -> true after 20000 -> false end, erlang:trace(self(),false,[running]), Tracer ! {{get,self()}}, Ins=receive {{ins,I}} -> I end, Ticker ! {{stop,self()}}, Ticks=receive {{ticks,T}} -> T end, io:format(\"DIST_MIXED_OK frag_ctx intact=~p resumed=~p responsive=~p~n\", [Intact, Ins >= 2, Ticks >= 1])"
    );
    let expected = "DIST_MIXED_OK frag_ctx intact=true resumed=true responsive=true";
    let otp_output = otp_eval_with_dist_buffer(&cookie, &expression, Some("1"));
    assert!(otp_output.contains(expected), "{otp_output}");
    let arinsal_output = arinsal_eval_with_dist_buffer(&cookie, &host, &expression, Some("1"));
    assert!(arinsal_output.contains(expected), "{arinsal_output}");
}

/// A sender killed while parked in `dsend_continue_trap/1` finishes its fragmented send at exit
/// (erl_process.c erts_continue_exit_process, F_FRAGMENTED_SEND): the receiver sees the complete
/// message or none, never a wedged connection, on `erl` and on Arinsal.
#[test]
fn dist_mixed_fragmented_send_sender_killed_while_parked() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        "N={n}, pong=net_adm:ping(N), {{echo,N}} ! {{get_alias,self()}}, Alias=receive {{remote_alias,A}} -> A after 10000 -> exit(no_alias) end, Big=binary:copy(<<9>>,30000000), Me=self(), Sender=spawn(fun() -> Alias ! {{alias_roundtrip,Me,Big}}, receive never -> ok end end), receive after 3 -> ok end, exit(Sender,kill), Outcome=receive {{alias_ack,Big}} -> complete after 8000 -> none end, {{echo,N}} ! {{get_alias,self()}}, Alive=receive {{remote_alias,_}} -> true after 10000 -> false end, io:format(\"DIST_MIXED_OK frag_kill outcome_ok=~p alive=~p~n\", [lists:member(Outcome,[complete,none]), Alive])"
    );
    let expected = "DIST_MIXED_OK frag_kill outcome_ok=true alive=true";
    let otp_output = otp_eval_with_dist_buffer(&cookie, &expression, Some("1"));
    assert!(otp_output.contains(expected), "{otp_output}");
    let arinsal_output = arinsal_eval_with_dist_buffer(&cookie, &host, &expression, Some("1"));
    assert!(arinsal_output.contains(expected), "{arinsal_output}");
}

/// The exit signals of the exit continuation carry the exiting process's sequential trace token
/// (erl_process.c erts_proc_exit_handle_dist_link and proc_exit_handle_pend_spawn_monitors:
/// `erts_dsig_send_exit_tt(..., SEQ_TRACE_TOKEN(c_p))`): the sender's system tracer gets the
/// `{'EXIT', From, Reason}` send event, and a linked peer process receives the token.
#[test]
fn dist_exit_signals_carry_the_seq_trace_token_like_otp() {
    const SCRIPT: &str = r#"
        N = NODE, pong = net_adm:ping(N), Me = self(),
        Tracer = spawn(fun() -> (fun Loop() ->
            receive
                {seq_trace, Label, {send, _, From, To, {'EXIT', From2, Reason}}} ->
                    Me ! {traced, Label, From =:= From2, node(To) =:= N, Reason}, Loop();
                _ -> Loop()
            end end)() end),
        seq_trace:set_system_tracer(Tracer),
        Remote = spawn(N, erlang, apply, [fun() ->
            process_flag(trap_exit, true), Me ! {ready, self()},
            receive {'EXIT', _, R} ->
                Token = seq_trace:get_token(label), seq_trace:set_token([]), Me ! {got, R, Token}
            end end, []]),
        receive {ready, Remote} -> ok after 10000 -> exit(no_ready) end,
        Arm = fun() -> seq_trace:set_token(label, 17), seq_trace:set_token(send, true) end,
        Linked = spawn(fun() -> link(Remote), Me ! linked, receive die -> Arm(), exit(linked_boom) end end),
        receive linked -> ok after 10000 -> exit(no_link) end,
        Linked ! die,
        Got = receive {got, R1, T1} -> {R1, T1} after 10000 -> no_exit end,
        LinkEvent = receive {traced, _, _, _, linked_boom} = E1 -> E1 after 10000 -> no_event end,
        spawn(fun() -> Arm(), spawn_request(N, timer, sleep, [infinity], [link]), exit(pending_boom) end),
        SpawnEvent = receive {traced, _, _, _, pending_boom} = E2 -> E2 after 10000 -> no_event end,
        seq_trace:set_system_tracer(false),
        io:format("DIST_MIXED_OK ~w~n", [{Got, LinkEvent, SpawnEvent}])
    "#;
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let script = SCRIPT.replace("NODE", &node_literal(&node));
    let result = |output: String| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK"))
            .expect("the script prints its result")
            .to_owned()
    };
    let otp = result(otp_eval(&cookie, &script));
    let arinsal = result(arinsal_eval(&cookie, &host, &script));
    assert_eq!(arinsal, otp);
}

/// A remote `spawn_request` by a process with a sequential trace token sends
/// `DOP_SPAWN_REQUEST_TT` (dist.c dsig_send_spawn_request): the sender's system tracer gets two
/// send events to the node, the request without its argument list and then the argument
/// list, and the child starts with the token.
#[test]
fn dist_spawn_request_carries_the_seq_trace_token_like_otp() {
    const SCRIPT: &str = r#"
        N = NODE, pong = net_adm:ping(N), Me = self(),
        Tracer = spawn(fun() -> (fun Loop() ->
            receive
                {seq_trace, Label, {send, {Last, Serial}, From, To, Msg}} ->
                    Shape = case Msg of
                        {spawn_request, _, From2, _, MFA, _} -> {request, From2 =:= From, MFA};
                        Other -> Other
                    end,
                    Me ! {traced, Label, Serial - Last, To =:= N, Shape}, Loop();
                _ -> Loop()
            end end)() end),
        seq_trace:set_system_tracer(Tracer),
        Child = fun(Parent) -> Parent ! {child_token, seq_trace:get_token(label)} end,
        spawn(fun() ->
            seq_trace:set_token(label, 23), seq_trace:set_token(send, true),
            R = spawn_request(N, erlang, apply, [Child, [Me]]),
            seq_trace:set_token([]),
            receive {spawn_reply, R, ok, _} -> ok after 10000 -> exit(no_reply) end
        end),
        E1 = receive {traced, 23, _, _, {request, _, _}} = A -> A after 10000 -> no_event end,
        E2 = receive {traced, 23, _, _, [_, _]} = B -> B after 10000 -> no_event end,
        Token = receive {child_token, T} -> T after 10000 -> no_child end,
        seq_trace:set_system_tracer(false),
        io:format("DIST_MIXED_OK ~w~n", [{E1, E2, Token}])
    "#;
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let script = SCRIPT.replace("NODE", &node_literal(&node));
    let result = |output: String| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK"))
            .expect("the script prints its result")
            .to_owned()
    };
    let otp = result(otp_eval(&cookie, &script));
    let arinsal = result(arinsal_eval(&cookie, &host, &script));
    assert!(!otp.contains("no_"), "{otp}");
    assert_eq!(arinsal, otp);
}

/// A process with remote links and remote watchers exits with a large, non-immediate reason
/// on a 1 KB distribution buffer. The exit signals are sent from the exit continuation's
/// DIST_LINKS and DIST_MONITORS phases (erl_process.c erts_continue_exit_process,
/// erts_proc_exit_handle_dist_link / erts_proc_exit_handle_dist_monitor), which suspend on the
/// busy entry and continue fragmented sends in DIST_SEND: every link and watcher gets the
/// reason intact, on `erl` and on Arinsal.
#[test]
fn dist_mixed_exit_large_reason_dist_links_and_monitors() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), Self=self(), ",
            "Reason={{big_exit,binary:copy(<<5>>,2000000),lists:seq(1,2000)}}, ",
            "H=erlang:md5(term_to_binary(Reason)), ",
            "X=spawn(fun() -> receive go -> exit(Reason) end end), ",
            "Ls=[spawn(N,fun() -> process_flag(trap_exit,true), link(X), Self ! {{ready,self()}}, ",
            "receive {{'EXIT',X,R}} -> Self ! {{link_exit,self(),erlang:md5(term_to_binary(R))}} ",
            "after 60000 -> Self ! {{link_exit,self(),timeout}} end end) || _ <- lists:seq(1,8)], ",
            "Ms=[spawn(N,fun() -> Ref=monitor(process,X), Self ! {{ready,self()}}, ",
            "receive {{'DOWN',Ref,process,X,R}} -> Self ! {{down,self(),erlang:md5(term_to_binary(R))}} ",
            "after 60000 -> Self ! {{down,self(),timeout}} end end) || _ <- lists:seq(1,8)], ",
            "[receive {{ready,P}} -> ok after 20000 -> exit(not_ready) end || P <- Ls ++ Ms], ",
            "X ! go, ",
            "LinkOk=lists:all(fun(P) -> receive {{link_exit,P,H}} -> true; {{link_exit,P,_}} -> false after 60000 -> false end end, Ls), ",
            "DownOk=lists:all(fun(P) -> receive {{down,P,H}} -> true; {{down,P,_}} -> false after 60000 -> false end end, Ms), ",
            "pong=net_adm:ping(N), ",
            "io:format(\"DIST_MIXED_OK exit_dist links=~p downs=~p~n\", [LinkOk,DownOk])"
        ),
        n = n
    );
    let expected = "DIST_MIXED_OK exit_dist links=true downs=true";
    let otp_output = otp_eval_with_dist_buffer(&cookie, &expression, Some("1"));
    assert!(otp_output.contains(expected), "{otp_output}");
    let arinsal_output = arinsal_eval_with_dist_buffer(&cookie, &host, &expression, Some("1"));
    assert!(arinsal_output.contains(expected), "{arinsal_output}");
}

/// The yields of an exit with a non-immediate reason through the distribution phases of
/// erts_continue_exit_process (ERTS_CONTINUE_EXIT_DIST_LINKS and _DIST_MONITORS): each phase
/// runs on the exit's budget, charged what each erts_dsig_send used, and yields where it
/// ends. `out_exiting` trace events count the yields, on `erl` and on Arinsal, against the
/// same OTP peer. Pending spawns are not counted: which spawn replies are still in transit
/// when the exit starts depends on timing, on `erl` as well.
#[test]
fn dist_exit_phase_yields_match_otp() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), Self=self(), ",
            "Yields=fun(Setup) -> ",
            "P=spawn(fun() -> Setup(), Self ! ready, receive go -> exit({{shutdown,dist_exit}}) end end), ",
            "receive ready -> ok end, 1=erlang:trace(P,true,[running,exiting]), ",
            "MRef=monitor(process,P), P ! go, receive {{'DOWN',MRef,_,_,_}} -> ok end, ",
            "TRef=erlang:trace_delivered(P), receive {{trace_delivered,P,TRef}} -> ok end, ",
            "Count=fun C(K) -> receive {{trace,P,out_exiting,_}} -> C(K+1); ",
            "{{trace,P,out_exited,_}} -> K; {{trace,P,_,_}} -> C(K) end end, ",
            "Count(0) end, ",
            "Links=fun(K) -> fun() -> [spawn_link(N,fun() -> receive stop -> ok end end) ",
            "|| _ <- lists:seq(1,K)] end end, ",
            "Monitors=fun(K) -> fun() -> Me=self(), ",
            "[spawn(N,fun() -> monitor(process,Me), Me ! monitoring, ",
            "receive {{'DOWN',_,_,_,_}} -> ok end end) || _ <- lists:seq(1,K)], ",
            "[receive monitoring -> ok end || _ <- lists:seq(1,K)] end end, ",
            "R=[{{links,[Yields(Links(K)) || K <- [10,1000,4000]]}}, ",
            "{{monitors,[Yields(Monitors(K)) || K <- [10,1000,4000]]}}], ",
            "io:format(\"DIST_MIXED_OK exit_yields ~w~n\", [R])"
        ),
        n = n
    );
    let otp_output = otp_eval(&cookie, &expression);
    let line = |output: &str| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK exit_yields"))
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("no result line: {output}"))
    };
    let expected = line(&otp_output);
    let arinsal_output = arinsal_eval(&cookie, &host, &expression);
    similar_asserts::assert_eq!(expected, line(&arinsal_output));
}

/// `erts_debug:get_internal_state(node_and_dist_references)` finds who holds the entry of a
/// connected node: the link and monitors of a process (both directions), a BIF timer message
/// to it, and an ETS table, as setup_reference_table counts them.
#[test]
fn dist_node_references_of_links_monitors_timers_and_ets_match_otp() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), Me=self(), ",
            "erts_debug:set_internal_state(available_internal_state,true), ",
            "R=spawn(N,fun() -> receive {{watch,W}} -> monitor(process,W), Me ! watching, ",
            "receive stop -> ok end end end), ",
            "P=spawn(fun() -> link(R), monitor(process,R), R ! {{watch,self()}}, ",
            "receive {{ping,F}} -> F ! pong end, receive stop -> ok end end), ",
            "receive watching -> ok end, P ! {{ping,self()}}, receive pong -> ok end, ",
            "T=ets:new(node_refs_tab,[named_table]), true=ets:insert(T,{{key,R}}), ",
            "Timer=erlang:send_after(600000,P,{{keep,R}}), ",
            "{{{{node_references,Nodes}},_}}=erts_debug:get_internal_state(node_and_dist_references), ",
            "Of=fun(Id,Types) -> lists:sort([{{Type,Count}} || {{{{Node,_}},_,Referrers}} <- Nodes, ",
            "Node =:= N, {{Referrer,Refs}} <- Referrers, Referrer =:= Id, ",
            "{{Type,Count}} <- Refs, lists:member(Type,Types)]) end, ",
            "Result={{Of({{process,P}},[link,monitor,timer]), Of({{ets,node_refs_tab}},[ets])}}, ",
            "erlang:cancel_timer(Timer), ",
            "io:format(\"DIST_MIXED_OK node_refs ~w~n\", [Result])"
        ),
        n = n
    );
    let line = |output: &str| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK node_refs"))
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("no result line: {output}"))
    };
    let expected = line(&otp_eval(&cookie, &expression));
    let actual = line(&arinsal_eval(&cookie, &host, &expression));
    similar_asserts::assert_eq!(expected, actual);
    assert_eq!(
        actual,
        "DIST_MIXED_OK node_refs {[{link,1},{monitor,3},{timer,1}],[{ets,1}]}"
    );
}

/// The node and dist references of a connection: an external pid on a process heap (`heap`),
/// the net_kernel controller of the dist entry (`control`), the node entry's own reference
/// (`node`) and the local entry's `system` reference, as setup_reference_table counts them
/// through insert_process, insert_erl_node, the `erts_this_dist_entry` insert and the ETS table
/// that keeps the connection's dhandle (net_kernel's `sys_dist`).
#[test]
fn dist_references_of_heap_controller_and_node_entries_match_otp() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), Me=self(), ",
            "erts_debug:set_internal_state(available_internal_state,true), ",
            "R=spawn(N,fun() -> receive stop -> ok end end), ",
            "P=spawn(fun() -> Held=R, Me ! ready, receive stop -> ok end, Held end), ",
            "receive ready -> ok end, ",
            "{{{{node_references,Nodes}},{{dist_references,Dists}}}}=",
            "erts_debug:get_internal_state(node_and_dist_references), ",
            "Heap=[Count || {{{{Node,_}},_,Referrers}} <- Nodes, Node =:= N, ",
            "{{{{process,Pid}},Refs}} <- Referrers, Pid =:= P, {{heap,Count}} <- Refs], ",
            "Ctrl=lists:sort([{{Kind,Type}} || {{Node,_,Referrers}} <- Dists, Node =:= N, ",
            "{{{{Kind,_}},Refs}} <- Referrers, Kind =/= node, Kind =/= system, ",
            "{{Type,_}} <- Refs]), ",
            "NodeRef=[Refs || {{Node,_,Referrers}} <- Dists, Node =:= N, ",
            "{{{{node,{{Node,_}}}},Refs}} <- Referrers], ",
            "Local=[Refs || {{Node,_,Referrers}} <- Dists, Node =:= node(), ",
            "{{{{system,undefined}},Refs}} <- Referrers], ",
            "io:format(\"DIST_MIXED_OK dist_refs ~w~n\", [{{Heap,Ctrl,NodeRef,Local}}])"
        ),
        n = n
    );
    let line = |output: &str| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK dist_refs"))
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("no result line: {output}"))
    };
    let expected = line(&otp_eval(&cookie, &expression));
    let actual = line(&arinsal_eval(&cookie, &host, &expression));
    similar_asserts::assert_eq!(expected, actual);
    assert_eq!(
        actual,
        "DIST_MIXED_OK dist_refs {[1],[{ets,ets},{port,control},{process,heap},{process,heap}],[[{node,1}]],[[{system,1}]]}"
    );
}

/// An external pid in a persistent term keeps a `system` reference of `{system,
/// persistent_term}` (`erts_debug_foreach_persistent_term_off_heap` with
/// `insert_persistent_term`). Once the node is disconnected and the term is erased, the node
/// and dist entries of the lost connection are held by the delayed-delete timers
/// (`erts_debug_callback_timer_foreach` with `try_delete_node` and
/// `prepare_try_delete_dist_entry`), as `{system, delayed_delete_timer}`.
#[test]
fn persistent_term_and_delayed_delete_references_match_otp() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), ",
            "erts_debug:set_internal_state(available_internal_state,true), ",
            "R=spawn(N,fun() -> receive stop -> ok end end), ",
            "ok=persistent_term:put(node_refs_pt_key,R), ",
            "Refs=fun() -> {{{{node_references,Nodes}},{{dist_references,Dists}}}}=",
            "erts_debug:get_internal_state(node_and_dist_references), ",
            "{{lists:sort([{{Id,lists:sort(Rs)}} || {{{{Node,_}},_,Referrers}} <- Nodes, Node =:= N, ",
            "{{{{system,Id}},Rs}} <- Referrers]), ",
            "lists:sort([{{Id,lists:sort(Rs)}} || {{Node,_,Referrers}} <- Dists, Node =:= N, ",
            "{{{{system,Id}},Rs}} <- Referrers])}} end, ",
            "Persistent=Refs(), ",
            "true=persistent_term:erase(node_refs_pt_key), ",
            "true=erlang:disconnect_node(N), timer:sleep(500), ",
            "Delayed=Refs(), ",
            "io:format(\"DIST_MIXED_OK pt_delayed ~w~n\", [{{Persistent,Delayed}}])"
        ),
        n = n
    );
    let line = |output: &str| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK pt_delayed"))
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("no result line: {output}"))
    };
    let expected = line(&otp_eval(&cookie, &expression));
    let actual = line(&arinsal_eval(&cookie, &host, &expression));
    similar_asserts::assert_eq!(expected, actual);
    assert_eq!(
        actual,
        "DIST_MIXED_OK pt_delayed {{[{delayed_delete_timer,[{system,1}]},{persistent_term,[{system,1}]}],[]},{[{delayed_delete_timer,[{system,1}]}],[]}}"
    );
}

/// A message that holds an external pid and stays in the receiver's queue is a `signal`
/// reference of the receiver (`erts_proc_sig_debug_foreach_sig` over the queues, `insert_message`
/// with `SIGNAL_REF`). The receiver keeps its messages off heap, so the message sits in its
/// own heap fragment in both runtimes.
#[test]
fn dist_references_of_a_queued_message_match_otp() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), Me=self(), ",
            "erts_debug:set_internal_state(available_internal_state,true), ",
            "R=spawn(N,fun() -> receive stop -> ok end end), ",
            "P=spawn(fun() -> process_flag(message_queue_data,off_heap), Me ! ready, ",
            "receive stop -> ok end end), ",
            "receive ready -> ok end, P ! {{held,R}}, P ! {{held,R}}, ",
            "{{{{node_references,Nodes}},_}}=",
            "erts_debug:get_internal_state(node_and_dist_references), ",
            "Held=[Refs || {{{{Node,_}},_,Referrers}} <- Nodes, Node =:= N, ",
            "{{{{process,Pid}},Refs}} <- Referrers, Pid =:= P], ",
            "io:format(\"DIST_MIXED_OK queued_refs ~w~n\", [Held])"
        ),
        n = n
    );
    let line = |output: &str| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK queued_refs"))
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("no result line: {output}"))
    };
    let expected = line(&otp_eval(&cookie, &expression));
    let actual = line(&arinsal_eval(&cookie, &host, &expression));
    similar_asserts::assert_eq!(expected, actual);
    assert_eq!(actual, "DIST_MIXED_OK queued_refs [[{signal,2}]]");
}

/// A logger message the system message dispatcher has not delivered yet holds the references of
/// its heap fragment, here the remote group leader of the process that sent it, under the
/// receiver the dispatcher would read (`erts_debug_foreach_sys_msg_in_q` with
/// `insert_sys_msg`). A process with a remote group leader queues `available_internal_state`
/// warnings without pause while another one reads `node_and_dist_references`; every node and
/// dist entry's refc must equal the references found, as `check_node_dist` of
/// erts_test_utils.erl checks them. The system logger is `undefined`, so the dispatcher drops
/// what it delivers. Whether a warning is still queued when the walk runs depends on the
/// dispatcher thread, so a missing walk fails most runs, not all of them. `global:sync()` waits
/// for the connection set-up traffic of `global`: a dist message still being handled by the
/// connect-time processes holds a dist entry reference that the walk cannot see, in `erl` as
/// well (the dist entry's refc is one above the references found, in about 40% of runs on a
/// loaded host, without any system message involved).
#[test]
fn dist_node_references_of_queued_system_messages_match_otp() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), ok=global:sync(), Me=self(), ",
            "erts_debug:set_internal_state(available_internal_state,true), ",
            "R=spawn(N,fun() -> receive stop -> ok end end), ",
            "Old=erlang:system_flag(system_logger,undefined), ",
            "Unbalanced=fun(Entries) -> [Entry || {{Entry,Refc,Referrers}} <- Entries, ",
            "{{Delayed,Found}} <- [lists:foldl(fun({{Referrer,Refs}},{{D,F}}) -> ",
            "{{D orelse Referrer =:= {{system,delayed_delete_timer}} ",
            "orelse Referrer =:= {{system,thread_progress_delete_timer}}, ",
            "F+lists:sum([C || {{_,C}} <- Refs])}} end,{{false,0}},Referrers)], ",
            "Refc =/= Found, not (Refc =:= 0 andalso Found =:= 1 andalso Delayed)] end, ",
            "Check=fun() -> {{{{node_references,Nodes}},{{dist_references,Dists}}}}=",
            "erts_debug:get_internal_state(node_and_dist_references), ",
            "{{Unbalanced(Nodes),Unbalanced(Dists)}} end, ",
            "Warn=fun() -> erts_debug:set_internal_state(available_internal_state,true) end, ",
            "P=spawn(fun() -> group_leader(R,self()), Me ! started, ",
            "(fun Loop() -> receive stop -> Me ! stopped after 0 -> ",
            "[Warn() || _ <- lists:seq(1,100)], Loop() end end)() end), ",
            "receive started -> ok after 10000 -> exit(no_start) end, ",
            "Checks=[Check() || _ <- lists:seq(1,50)], ",
            "P ! stop, receive stopped -> ok after 10000 -> exit(no_stop) end, ",
            "erlang:system_flag(system_logger,Old), R ! stop, ",
            "io:format(\"DIST_MIXED_OK sys_msg_refs ~w~n\", [lists:usort(Checks)])"
        ),
        n = n
    );
    let line = |output: &str| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK sys_msg_refs"))
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("no result line: {output}"))
    };
    let expected = line(&otp_eval(&cookie, &expression));
    let actual = line(&arinsal_eval(&cookie, &host, &expression));
    similar_asserts::assert_eq!(expected, actual);
    assert_eq!(actual, "DIST_MIXED_OK sys_msg_refs [{[],[]}]");
}

/// An exiting process's monitors are in its exit state, not its process struct: a remote
/// watcher's monitor is still counted for it while the exit walk, which takes the 200000
/// origin monitors first, has not reached the local target monitors
/// (erts_debug_proc_monitor_link_foreach). The expectation is hand-written: `erl` 29.1.1
/// segfaults when it builds the reference table while this process is exiting.
#[test]
fn dist_node_references_of_an_exiting_process_count_its_exit_state() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), Me=self(), ",
            "erts_debug:set_internal_state(available_internal_state,true), ",
            "R=spawn(N,fun() -> receive {{watch,W}} -> monitor(process,W), Me ! watching, ",
            "receive stop -> ok end end end), ",
            "Sink=spawn(fun() -> receive stop -> ok end end), ",
            "P=spawn(fun() -> [monitor(process,Sink) || _ <- lists:seq(1,200000)], ",
            "Me ! ready, receive {{ping,F}} -> F ! pong end, receive stop -> ok end end), ",
            "receive ready -> ok end, R ! {{watch,P}}, receive watching -> ok end, ",
            "P ! {{ping,self()}}, receive pong -> ok end, ",
            "Of=fun() -> {{{{node_references,Nodes}},_}}=",
            "erts_debug:get_internal_state(node_and_dist_references), ",
            "[{{Type,Count}} || {{{{Node,_}},_,Referrers}} <- Nodes, Node =:= N, ",
            "{{{{process,Pid}},Refs}} <- Referrers, Pid =:= P, {{Type,Count}} <- Refs, ",
            "Type =:= monitor] end, ",
            "exit(P,kill), ",
            "Gone=fun G() -> case is_process_alive(P) of true -> G(); false -> ok end end, ",
            "ok=Gone(), Exiting=Of(), ",
            "Done=fun D() -> case Of() of [] -> ok; _ -> D() end end, ok=Done(), ",
            "io:format(\"DIST_MIXED_OK exiting_refs ~w~n\", [{{Exiting,Of()}}])"
        ),
        n = n
    );
    let output = arinsal_eval(&cookie, &host, &expression);
    assert!(
        output.contains("DIST_MIXED_OK exiting_refs {[{monitor,2}],[]}"),
        "{output}"
    );
}

#[test]
fn dist_mixed_otp_node_monitor_disconnect_reconnect() {
    let _serial = serial_test();
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let cookie = format!("dm_cookie_{}_{id:04x}", std::process::id() % 100_000);
    let host = short_hostname();
    let (_arinsal, node) = start_arinsal_server(&cookie, &host);
    let n = node_literal(&node);
    let output = otp_eval(
        &cookie,
        &format!(
            "ok=net_kernel:monitor_nodes(true, #{{connection_id=>true,node_type=>all,nodedown_reason=>true}}), pong=net_adm:ping({n}), receive {{nodeup,{n},#{{connection_id:=UpCid,node_type:=visible}}}} when is_integer(UpCid) -> ok after 10000 -> exit(no_up) end, RemotePid=erpc:call({n},erlang,spawn,[timer,sleep,[60000]]), Monitor=monitor(process,RemotePid), true=erlang:disconnect_node({n}), receive {{'DOWN',Monitor,process,RemotePid,noconnection}} -> ok after 10000 -> exit(no_process_down) end, receive {{nodedown,{n},#{{connection_id:=DownCid,node_type:=visible,nodedown_reason:=disconnect}}}} when is_integer(DownCid) -> ok after 10000 -> exit(no_down) end, pong=net_adm:ping({n}), receive {{nodeup,{n},#{{connection_id:=ReconnectCid,node_type:=visible}}}} when is_integer(ReconnectCid) -> ok after 10000 -> exit(no_reconnect_up) end, ok=net_kernel:monitor_nodes(false, #{{connection_id=>true,node_type=>all,nodedown_reason=>true}}), io:format(\"DIST_MIXED_OK otp_node_monitor~n\")"
        ),
    );
    assert!(output.contains("DIST_MIXED_OK"), "{output}");
}

#[test]
fn dist_mixed_otp_to_arinsal_pid_name_alias_and_rich_payload() {
    let _serial = serial_test();
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let cookie = format!("dm_cookie_{}_{id:04x}", std::process::id() % 100_000);
    let host = short_hostname();
    let (_arinsal, node) = start_arinsal_server(&cookie, &host);
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, ok=net_kernel:monitor_nodes(true, #{{connection_id=>true,node_type=>all,nodedown_reason=>true}}), pong=net_adm:ping(N), receive {{nodeup,N,#{{connection_id:=UpCid,node_type:=visible}}}} when is_integer(UpCid) -> ok after 10000 -> exit(no_nodeup) end, ",
            "[{{ok,N}}]=erpc:multicall([N],erlang,node,[]), ",
            "{{[N],[]}}=rpc:multicall([N],erlang,node,[]), ",
            "yes=global:register_name(dist_mixed_global,self()), ok=global:sync(), ",
            "WaitGlobal=fun Again(0) -> false; Again(Count) -> case rpc:call(N,global,whereis_name,[dist_mixed_global]) of P when is_pid(P) -> P; _ -> timer:sleep(50), Again(Count-1) end end, ",
            "true=is_pid(WaitGlobal(100)), ",
            "ok=erpc:cast(N,erlang,send,[self(),cast_message]), ",
            "receive cast_message -> ok after 10000 -> exit(no_cast) end, ",
            "SpawnRef=erlang:spawn_request(N,erlang,node,[]), ",
            "receive {{spawn_reply,SpawnRef,ok,SpawnPid}} when is_pid(SpawnPid) -> ok ",
            "after 10000 -> exit(no_spawn_reply) end, ",
            "{{MonitorPid,MonitorRef}}=spawn_monitor(N,erlang,exit,[mixed_exit]), ",
            "receive {{'DOWN',MonitorRef,process,MonitorPid,mixed_exit}} -> ok ",
            "after 10000 -> exit(no_down) end, ",
            "{{module,timer}}=erpc:call(N,code,ensure_loaded,[timer]), ParentRef=erlang:spawn_request(N,timer,sleep,[60000]), ",
            "ParentPid=receive {{spawn_reply,ParentRef,ok,PPid}} when is_pid(PPid) -> PPid after 10000 -> exit(no_parent_spawn_reply) end, ",
            "Me=self(), {{parent,Me}}=erpc:call(N,erlang,process_info,[ParentPid,parent]), ",
            "true=erpc:call(N,erlang,garbage_collect,[ParentPid]), ",
            "{{parent,Me}}=erpc:call(N,erlang,process_info,[ParentPid,parent]), ",
            "process_flag(trap_exit,true), LinkRef=erlang:spawn_request(N,erlang,exit,[linked_exit],[link]), ",
            "LinkPid=receive {{spawn_reply,LinkRef,ok,LPid}} when is_pid(LPid) -> LPid after 10000 -> exit(no_link_spawn_reply) end, ",
            "receive {{'EXIT',LinkPid,linked_exit}} -> ok after 10000 -> exit(no_link_exit) end, ",
            "{{mixed_receiver,N}} ! {{get_handles,self()}}, ",
            "{{Pid,Alias}}=receive {{handles,P,A}} -> {{P,A}} ",
            "after 10000 -> exit(no_handles) end, ",
            "Big=binary:copy(<<9>>,300000), Big=erpc:call(N,erlang,binary_part,[Big,0,300000]), Ref=make_ref(), ",
            "Map=#{{b => [3.25,1 bsl 130,<<\"mixed\">>]}}, ",
            "LocalFun=fun(Value) -> {{local,Value}} end, ",
            "Msg={{self(),Ref,Map,fun lists:reverse/1,LocalFun,Big,file:read_file_info(\"Cargo.toml\")}}, ",
            "Pid ! {{pid,self(),Msg}}, ",
            "{{pid_reply,Pid,Msg}}=receive Reply1 -> Reply1 ",
            "after 10000 -> exit(no_pid_reply) end, ",
            "{{mixed_receiver,N}} ! {{name,self(),Msg}}, ",
            "{{name_reply,Pid,Msg}}=receive Reply2 -> Reply2 ",
            "after 10000 -> exit(no_name_reply) end, ",
            "Alias ! {{alias,self(),Msg}}, ",
            "{{alias_reply,Pid,Msg}}=receive Reply3 -> Reply3 ",
            "after 10000 -> exit(no_alias_reply) end, ",
            "ok=global:unregister_name(dist_mixed_global), ",
            "io:format(\"DIST_MIXED_OK otp_to_arinsal~n\")"
        ),
        n = n
    );
    let output = otp_eval(&cookie, &expression);
    assert!(output.contains("DIST_MIXED_OK"), "{output}");
}

/// Messages from an OTP node wait undecoded in the receiver's queue (erts_queue_dist_message):
/// `process_info(messages)` decodes them (erts_proc_sig_prep_msgq_for_inspection), atoms that
/// arrive only through the atom cache are translated (ATOM_CACHE_REF), the receive decodes the
/// rest (beam_jit_decode_dist), and a send to a name nobody has is dropped without taking the
/// connection down (dist.c, DOP_REG_SEND). A pid returned by `erpc:call` travels in the
/// monitor-exit payload and must name the Arinsal node (external.c enc_pid, erts_this_node).
/// A distribution controller port carries `ERTS_PORT_SFLG_DISTRIBUTION`: tracer lookups
/// (`ERTS_PORT_SFLGS_INVALID_TRACER_LOOKUP`, `system_profile/2`) reject it, plain port lookups
/// (`trace/3` on the port, `port_info/2`) accept it. Output of an OTP client and of an Arinsal
/// client of the same OTP node must be equal.
#[test]
fn dist_port_distribution_flag_matches_otp() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), [{{N,D}}]=erlang:system_info(dist_ctrl), ",
            "T=fun(F) -> try F() catch C:R -> {{C,R}} end end, ",
            "R=[is_port(D), ",
            "T(fun() -> erlang:system_profile(D,[runnable_ports]) end), ",
            "T(fun() -> erlang:system_profile() end), ",
            "T(fun() -> erlang:trace(D,true,[send]) end), ",
            "T(fun() -> erlang:trace(D,false,[send]) end), ",
            "erlang:port_info(D,name), is_pid(element(2,erlang:port_info(D,connected))), ",
            "T(fun() -> erlang:system_monitor(D,[busy_port]) end), ",
            "pong=net_adm:ping(N)], ",
            "io:format(\"DIST_MIXED_OK sflg ~p~n\",[R])"
        ),
        n = node_literal(&node)
    );
    let expected = otp_eval(&cookie, &expression);
    let actual = arinsal_eval(&cookie, &host, &expression);
    let line = |out: &str| {
        out.lines()
            .find(|line| line.starts_with("DIST_MIXED_OK sflg"))
            .map(str::to_owned)
    };
    assert!(line(&expected).is_some(), "erl output: {expected}");
    assert_eq!(line(&actual), line(&expected), "arinsal output: {actual}");
}

#[test]
fn dist_mixed_otp_messages_decoded_on_receive() {
    let _serial = serial_test();
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let cookie = format!("dm_cookie_{}_{id:04x}", std::process::id() % 100_000);
    let host = short_hostname();
    let (_arinsal, node) = start_arinsal_server(&cookie, &host);
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), ok=net_kernel:monitor_nodes(true), ",
            "Me=self(), ",
            "SpawnRef=erlang:spawn_request(N,fun() -> receive go -> ok end, ",
            "Got=[receive M -> M after 5000 -> timeout end || _ <- [1,2,3]], Me ! {{got,self(),Got}} end,[]), ",
            "Pid=receive {{spawn_reply,SpawnRef,ok,P}} -> P after 10000 -> exit(no_spawn_reply) end, ",
            "New=list_to_atom(\"dist_deferred_\" ++ integer_to_list(erlang:unique_integer([positive]))), ",
            "Msgs=[{{one,New,Me}}, #{{New => [1 bsl 70, <<\"bin\">>]}}, {{three,make_ref(),[New,New]}}], ",
            "[Pid ! M || M <- Msgs], ",
            "{{nobody_registered_here,N}} ! dropped, ",
            "Wait=fun Again(0, Last) -> exit({{no_messages, Last, Msgs}}); Again(C, _) -> ",
            "case erpc:call(N,erlang,process_info,[Pid,messages]) of {{messages,Msgs}} -> ok; ",
            "Other -> timer:sleep(50), Again(C-1, Other) end end, ",
            "ok=Wait(100, none), ",
            "Pid ! go, ",
            "receive {{got,Pid,Msgs}} -> ok after 10000 -> exit(no_got) end, ",
            "receive {{nodedown,N}} -> exit(nodedown) after 200 -> ok end, ",
            "true=lists:member(N,nodes()), ",
            "Pid2=erpc:call(N,erlang,spawn,[fun() -> receive {{ping,F}} -> F ! {{pong,self()}} end end]), ",
            "N=node(Pid2), ",
            "Pid2 ! {{ping,Me}}, ",
            "receive {{pong,Pid2}} -> ok after 10000 -> exit({{no_pong,Pid2}}) end, ",
            "io:format(\"DIST_MIXED_OK deferred_decode~n\")"
        ),
        n = n
    );
    let output = otp_eval(&cookie, &expression);
    assert!(output.contains("DIST_MIXED_OK"), "{output}");
}

/// The client of [`dist_mixed_seq_trace_tokens_cross_both_ways`]: tokens travel in
/// `DOP_SEND_SENDER_TT` / `DOP_REG_SEND_TT` control messages both ways, a reply sent without a
/// token clears the receiver's token (`ERL_MESSAGE_TOKEN == NIL`), and a trapped `exit/2` leaves
/// the receiver without one. Expectations taken from `erl` 29.1.1 node pairs; serials are not
/// compared because the `erl_eval` fun on the far side talks to its code server.
const SEQ_TRACE_CLIENT: &str = concat!(
    "N=@N@, pong=net_adm:ping(N), Me=self(), ",
    "Pid=erpc:call(N,erlang,spawn,[fun() -> process_flag(trap_exit,true), (fun Loop() -> receive ",
    "{echo,F,X} -> F ! {echoed,seq_trace:get_token(),X}, Loop(); ",
    "{clear,F} -> seq_trace:set_token([]), F ! cleared, Loop(); ",
    "{'EXIT',F,R} -> F ! {exit_seen,seq_trace:get_token(),R}, Loop() end end)() end]), ",
    "true=erpc:call(N,erlang,register,[st_echo,Pid]), ",
    "seq_trace:set_token(label,17), Pid ! {echo,Me,a}, ",
    "{0,17,_,_,_}=receive {echoed,T1,a} -> T1 after 10000 -> exit(no_echo_a) end, ",
    "{0,17,_,Pid,_}=seq_trace:get_token(), ",
    "{st_echo,N} ! {echo,Me,b}, ",
    "{0,17,_,_,_}=receive {echoed,T2,b} -> T2 after 10000 -> exit(no_echo_b) end, ",
    "{0,17,_,Pid,_}=seq_trace:get_token(), ",
    "Pid ! {clear,Me}, receive cleared -> ok after 10000 -> exit(no_cleared) end, ",
    "[]=seq_trace:get_token(), ",
    "seq_trace:set_token(label,18), exit(Pid,st_reason), seq_trace:set_token([]), ",
    "[]=receive {exit_seen,T3,st_reason} -> T3 after 10000 -> exit(no_exit_seen) end, ",
    "io:format(\"DIST_MIXED_OK seq_trace~n\")"
);

/// seq_trace tokens of distributed sends, OTP client against an Arinsal echo and Arinsal client
/// against an OTP echo (dist.c erts_dsig_send_msg / erts_net_message `*_TT`,
/// erl_message.c erts_queue_dist_message with the token).
#[test]
fn dist_mixed_seq_trace_tokens_cross_both_ways() {
    let _serial = serial_test();
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let cookie = format!("dm_cookie_{}_{id:04x}", std::process::id() % 100_000);
    let host = short_hostname();
    let (_arinsal, node) = start_arinsal_server(&cookie, &host);
    let output = otp_eval(
        &cookie,
        &SEQ_TRACE_CLIENT.replace("@N@", &node_literal(&node)),
    );
    assert!(output.contains("DIST_MIXED_OK"), "{output}");
    drop(_arinsal);
    let (_erl, node, cookie, host) = start_erl();
    arinsal_eval(
        &cookie,
        &host,
        &SEQ_TRACE_CLIENT.replace("@N@", &node_literal(&node)),
    );
}

/// Signals sent while the connection is pending are encoded with the hopeful flags (a priority
/// send to a name becomes `DOP_ALTACT_SIG_SEND`) and finalized for the peer's flags when output
/// (external.c transcode_dist_obuf); a remote spawn runs with the caller's group leader
/// (dist.c dsig_send_spawn_request). Expectations taken from `erl` 29.1.1 node pairs.
#[test]
fn dist_mixed_pending_signals_and_spawn_group_leader() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            concat!(
                "N={n}, Me=self(), [] = nodes(), ",
                "ok=erlang:send({{echo,N}},{{alias_roundtrip,Me,pending_prio}},[priority]), ",
                "{{echo,N}} ! {{alias_roundtrip,Me,pending_plain}}, ",
                "pending_prio=receive {{alias_ack,A}} -> A after 10000 -> exit(no_prio_ack) end, ",
                "pending_plain=receive {{alias_ack,B}} -> B after 10000 -> exit(no_plain_ack) end, ",
                "GL=group_leader(), GL=erpc:call(N,erlang,group_leader,[]), ",
                "io:format(\"DIST_MIXED_OK pending~n\")"
            ),
            n = n
        ),
    );
}

#[test]
fn dist_mixed_group_leader_targets_and_boxed_leaders_match_otp() {
    let _guard = serial_test();
    let expression = r#"
        Me = self(),
        Old = group_leader(),
        P = erpc:call(N, erlang, spawn, [fun() ->
            receive {report, Requester} ->
                erlang:garbage_collect(),
                Requester ! {seen, group_leader()},
                spawn(fun() -> Requester ! {child_leader, group_leader()} end)
            end
        end]),
        Set = group_leader(Me, P),
        P ! {report, Me},
        Seen = receive {seen, Leader} -> Leader =:= Me after 5000 -> timeout end,
        Child = receive {child_leader, CL} -> CL =:= Me after 5000 -> timeout end,
        SelfSet = group_leader(P, Me),
        erlang:garbage_collect(),
        SelfSeen = group_leader() =:= P,
        {group_leader, Info} = process_info(Me, group_leader),
        true = group_leader(Old, Me),
        io:format("GROUP_LEADER_RESULT ~p~n", [{Set, Seen, Child, SelfSet, SelfSeen, Info =:= P}]),
        io:format("DIST_MIXED_OK group_leader~n")
    "#;
    let marker = "GROUP_LEADER_RESULT";
    let expected = emon_run(false, false, expression, marker);
    assert_eq!(
        expected,
        "GROUP_LEADER_RESULT {true,true,true,true,true,true}"
    );
    assert_eq!(emon_run(true, false, expression, marker), expected);
    assert_eq!(emon_run(false, true, expression, marker), expected);
}

/// A signal larger than `ERTS_DIST_FRAGMENT_SIZE` (a binary inside a 1000-deep list) is
/// encoded in `erts_dsig_send` phases on the sender's reductions, cut into fragments inside the
/// encode (external.c store_in_vec), and arrives intact at an OTP node (1 MB). A 4 MB send
/// fills the busy limit, so it traps and the sender is scheduled out in
/// `erts_internal:dsend_continue_trap/1`, as `erl` 29.1.1 shows in a `running` trace.
#[test]
fn dist_mixed_large_fragmented_send_yields() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            concat!(
                "N={n}, pong=net_adm:ping(N), Me=self(), ",
                "Deep=fun(Sz) -> B=binary:copy(<<\"0123456789abcdef\">>, Sz div 16), ",
                "lists:foldl(fun(I, Acc) -> [I, Acc] end, B, lists:seq(1, 1000)) end, ",
                "D1=Deep(1048576), Sum=erlang:md5(term_to_binary(D1)), ",
                "Pid=erpc:call(N,erlang,spawn,[fun() -> receive {{big,F,T}} -> ",
                "F ! {{got,erlang:md5(term_to_binary(T))}} end end]), ",
                "Pid ! {{big,Me,D1}}, ",
                "receive {{got,Sum}} -> ok after 20000 -> exit(no_big) end, ",
                "D4=Deep(4194304), ",
                "Q=erpc:call(N,erlang,spawn,[fun() -> receive _ -> ok end end]), ",
                "T=spawn(fun() -> receive go -> ok end, Q ! D4, Me ! done end), ",
                "1=erlang:trace(T, true, [running]), T ! go, ",
                "receive done -> ok after 20000 -> exit(no_done) end, timer:sleep(100), ",
                "Outs=fun F() -> receive {{trace,T,out,MFA}} -> [MFA|F()]; {{trace,T,_,_}} -> F() ",
                "after 0 -> [] end end, ",
                "Out=Outs(), ",
                "true=lists:member({{erts_internal,dsend_continue_trap,1}},Out) ",
                "orelse exit({{no_dsend_yield,Out}}), ",
                "io:format(\"DIST_MIXED_OK large~n\")"
            ),
            n = n
        ),
    );
}

/// OTP's `gen_tcp_dist` example (lib/kernel/examples), compiled into a fresh directory: a
/// distribution carrier whose controller is a process (`dist_ctrl_get_data`).
fn gen_tcp_dist_dir() -> arinsal_difftest::ScratchDir {
    let dir = arinsal_difftest::ScratchDir::new("arinsal_gen_tcp_dist");
    let source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gen_tcp_dist.erl");
    let status = Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(&source)
        .status_polled()
        .expect("run erlc");
    assert!(status.success(), "erlc gen_tcp_dist.erl failed");
    dir
}

#[test]
fn dist_mixed_process_controller_large_send() {
    // Both nodes run the gen_tcp_dist carrier: Arinsal's connection is controlled by a process
    // that takes the encoded fragments with dist_ctrl_get_data (erts_dsig_send PHASE_SEND for
    // a process controller, dist_data notification, refc binaries in the returned I/O vector).
    // Killing the controller takes the connection down (erts_do_net_exits from the controller's
    // exit, dist.c), reported to the nodes monitors with reason `killed`.
    let _serial = serial_test();
    let dir = gen_tcp_dist_dir();
    let dir = dir.to_str().expect("UTF-8 temp path");
    let extra = ["-proto_dist", "gen_tcp", "-pa", dir];
    let (_erl, node, cookie, host) = start_erl_with(&extra);
    let n = node_literal(&node);
    arinsal_eval_with(
        &cookie,
        &host,
        &format!(
            concat!(
                "N={n}, pong=net_adm:ping(N), Me=self(), ",
                "Deep=fun(Sz) -> B=binary:copy(<<\"0123456789abcdef\">>, Sz div 16), ",
                "lists:foldl(fun(I, Acc) -> [I, Acc] end, B, lists:seq(1, 1000)) end, ",
                "D1=Deep(1048576), Sum=erlang:md5(term_to_binary(D1)), ",
                "Pid=erpc:call(N,erlang,spawn,[fun() -> receive {{big,F,T}} -> ",
                "F ! {{got,erlang:md5(term_to_binary(T)),T}} end end]), ",
                "Pid ! {{big,Me,D1}}, ",
                "receive {{got,Sum,Back}} -> Sum=erlang:md5(term_to_binary(Back)) ",
                "after 30000 -> exit(no_big) end, ",
                "[{{_,Ctrl}}]=[{{Nd,C}} || {{Nd,C}} <- erlang:system_info(dist_ctrl), Nd=:=N], ",
                "true=is_pid(Ctrl), ",
                // The controller has F_DISTRIBUTION and the dist entry: its exit runs
                // erts_do_net_exits (kill -> killed), the nodes monitors get nodedown.
                "ok=net_kernel:monitor_nodes(true,[nodedown_reason]), exit(Ctrl,kill), ",
                "receive {{nodedown,N,[{{nodedown_reason,killed}}]}} -> ok; ",
                "{{nodedown,N,Info}} -> exit({{nodedown_info,Info}}) ",
                "after 20000 -> exit(no_nodedown) end, ",
                "false=lists:member(N,nodes()), ",
                "io:format(\"DIST_MIXED_OK process controller~n\")"
            ),
            n = n
        ),
        None,
        &extra,
    );
    drop(std::fs::remove_dir_all(dir));
}

#[test]
fn dist_mixed_process_controller_copies_boxed_nodedown_reason() {
    // dist.c (schedule_con_monitor_link_seq_cleanup) copies the reason and retains its
    // off-heap references until the scheduled work sends nodedown.
    let _serial = serial_test();
    let dir = gen_tcp_dist_dir();
    let extra = ["-proto_dist", "gen_tcp", "-pa", dir.to_str().unwrap()];
    let (_erl, node, cookie, host) = start_erl_with(&extra);
    let node = node_literal(&node);
    let expression = format!(
        concat!(
            "N={node}, pong=net_adm:ping(N), ",
            "[Ctrl]=[C || {{Nd,C}} <- erlang:system_info(dist_ctrl), Nd=:=N], ",
            "true=is_pid(Ctrl), ok=net_kernel:monitor_nodes(true,[nodedown_reason]), ",
            "true=exit(Ctrl,{{shutdown,{{cleanup_reason,binary:copy(<<1,2,3>>,256)}}}}), ",
            "receive {{nodedown,N,[{{nodedown_reason,{{cleanup_reason,Bin}}}}]}} -> ",
            "true=(Bin=:=binary:copy(<<1,2,3>>,256)), ",
            "io:format(\"DIST_MIXED_OK boxed nodedown reason~n\") ",
            "after 20000 -> exit(no_boxed_nodedown_reason) end"
        ),
        node = node
    );
    let otp = otp_eval_with(&cookie, &expression, None, &extra);
    let patch = arinsal_eval_with(&cookie, &host, &expression, None, &extra);
    let result = |output: &str| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK"))
            .unwrap()
            .to_owned()
    };
    assert_eq!(result(&patch), result(&otp));
}

#[test]
fn dist_mixed_erpc_rpc_both_directions() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            "N={n}, pong=net_adm:ping(N), N=erpc:call(N,erlang,node,[]), N=rpc:call(N,erlang,node,[]), yes=global:register_name(dist_mixed_arinsal_global,self()), ok=global:sync(), true=is_pid(rpc:call(N,global,whereis_name,[dist_mixed_arinsal_global])), ok=global:unregister_name(dist_mixed_arinsal_global), io:format(\"DIST_MIXED_OK calls~n\")"
        ),
    );
}

#[test]
fn dist_mixed_spawn_and_monitor() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            "N={n}, pong=net_adm:ping(N), {{Pid,Ref}}=spawn_monitor(N,erlang,exit,[mixed_exit]), receive {{'DOWN',Ref,process,Pid,mixed_exit}} -> ok after 10000 -> exit(no_down) end, true=erlang:disconnect_node(N), ReconnectRef=erlang:spawn_request(N,erlang,exit,[reconnected_exit],[monitor]), ReconnectPid=receive {{spawn_reply,ReconnectRef,ok,RPid}} when is_pid(RPid) -> RPid after 10000 -> exit(no_reconnect_spawn_reply) end, receive {{'DOWN',ReconnectRef,process,ReconnectPid,reconnected_exit}} -> ok after 10000 -> exit(no_reconnect_spawn_down) end, process_flag(trap_exit,true), SpawnRef=erlang:spawn_request(N,erlang,exit,[linked_exit],[link,monitor]), LinkedPid=receive {{spawn_reply,SpawnRef,ok,LPid}} when is_pid(LPid) -> LPid after 10000 -> exit(no_spawn_reply) end, receive {{'EXIT',LinkedPid,linked_exit}} -> ok after 10000 -> exit(no_link_exit) end, io:format(\"DIST_MIXED_OK monitor~n\")"
        ),
    );
}

#[test]
fn dist_mixed_spawn_request_resumes_send_like_otp() {
    let _serial = serial_test();
    let expression = r#"
        Parent = self(),
        Payload = lists:seq(1, 200000),
        Sender = spawn(fun() ->
            receive send -> ok end,
            Ref = spawn_request(N, erlang, send, [Parent, {payload, Payload}], []),
            receive {spawn_reply, Ref, ok, Pid} when is_pid(Pid) -> Parent ! spawn_ok
            after 15000 -> exit(no_spawn_reply) end
        end),
        1 = erlang:trace(Sender, true, [running]),
        Sender ! send,
        receive {payload, Payload} -> ok after 15000 -> exit(no_payload) end,
        receive spawn_ok -> ok after 15000 -> exit(no_spawn_ok) end,
        Resumed = receive {trace, Sender, out, {erts_internal,spawn_request_yield,3}} -> true
                  after 2000 -> false end,
        io:format("SPAWN_RESUME ~p~nDIST_MIXED_OK~n", [Resumed])
    "#;
    let expected = emon_run(false, false, expression, "SPAWN_RESUME");
    assert_eq!(expected, "SPAWN_RESUME true");
    assert_eq!(emon_run(false, true, expression, "SPAWN_RESUME"), expected);
}

/// The remote parent is already in the child's link tree when its entry function runs.
#[test]
fn dist_mixed_spawn_request_child_links_match_otp() {
    let _serial = serial_test();
    let expression = r#"
        process_flag(trap_exit, true),
        Parent = self(),
        Ref = spawn_request(N, erlang, apply, [fun() ->
            {links, Links} = process_info(self(), links),
            Parent ! {child_link, lists:member(Parent, Links)},
            receive finish -> exit(child_finished) end
        end, []], [link]),
        Child = receive {spawn_reply, Ref, ok, Pid} -> Pid
                after 10000 -> exit(no_spawn_reply) end,
        Linked = receive {child_link, Present} -> Present
                 after 10000 -> exit(no_child_link_report) end,
        Child ! finish,
        receive {'EXIT', Child, child_finished} -> ok
        after 10000 -> exit(no_child_exit) end,
        io:format("SPAWN_CHILD_LINK ~p~nDIST_MIXED_OK~n", [Linked])
    "#;
    let expected = emon_run(false, false, expression, "SPAWN_CHILD_LINK");
    assert_eq!(expected, "SPAWN_CHILD_LINK true");
    assert_eq!(
        emon_run(false, true, expression, "SPAWN_CHILD_LINK"),
        expected
    );
}

/// Messages, spawn replies and DOWN signals from one remote child share a sender order.
#[test]
fn dist_mixed_spawn_request_message_and_down_order_match_otp() {
    let _serial = serial_test();
    let expression = r#"
        process_flag(message_queue_data, off_heap),
        erts_debug:set_internal_state(available_internal_state, true),
        true = erts_debug:set_internal_state(proc_sig_buffers, true),
        Parent = self(),
        [begin
            Ref = spawn_request(N, erlang, apply, [fun() ->
                Parent ! {sequence, self(), I},
                exit(sequence_done)
            end, []], [monitor]),
            {spawn_reply, Ref, ok, Child} = receive Reply -> Reply
                                           after 10000 -> exit(no_spawn_reply) end,
            {sequence, Child, I} = receive Msg -> Msg after 10000 -> exit(no_message) end,
            {'DOWN', Ref, process, Child, sequence_done} =
                receive Down -> Down after 10000 -> exit(no_down) end
        end || I <- lists:seq(1, 16)],
        io:format("DIST_SENDER_ORDER ok~nDIST_MIXED_OK~n")
    "#;
    let expected = emon_run(false, false, expression, "DIST_SENDER_ORDER");
    assert_eq!(
        emon_run(true, false, expression, "DIST_SENDER_ORDER"),
        expected
    );
}

fn huge_arglist_dir() -> arinsal_difftest::ScratchDir {
    let dir = arinsal_difftest::ScratchDir::new("arinsal_huge_arglist");
    let source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/huge_arglist.erl");
    let status = Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(&source)
        .status_polled()
        .expect("run erlc");
    assert!(status.success(), "erlc huge_arglist.erl failed");
    dir
}

/// process_SUITE spawn_huge_arglist across a connection: each spawn BIF (spawn_request,
/// spawn_monitor, spawn_opt, spawn_link, spawn) starts a child with a 255-element, about 10 MB
/// argument list on the other node, and the child exits with that list. The spawn request
/// carries the argument list as its payload (dist.c dsig_send_spawn_request), which the sender
/// encodes from its own heap in slices across `erts_internal:spawn_request_yield/3`; the
/// request and the exit reasons coming back (`DOP_PAYLOAD_MONITOR_P_EXIT`, `DOP_PAYLOAD_EXIT`)
/// cross the connection in fragments. A remote spawn of a three million element list returns
/// a pid. Arinsal is the sending client and the receiving server. Expectation taken from `erl`
/// 29.1.1 node pairs.
#[test]
fn dist_mixed_spawn_huge_arglist_matches_otp() {
    let _serial = serial_test();
    let dir = huge_arglist_dir();
    let dir = dir.to_str().expect("UTF-8 temp path");
    let expression = format!(
        r#"
        Dir = "{dir}",
        true = code:add_patha(Dir),
        true = rpc:call(N, code, add_patha, [Dir]),
        {{module, huge_arglist}} = rpc:call(N, code, ensure_loaded, [huge_arglist]),
        Result = huge_arglist:run(N),
        io:format("HUGE_ARGLIST ~p~nDIST_MIXED_OK~n", [Result])
    "#
    );
    let marker = "HUGE_ARGLIST";
    let expected = emon_run(false, false, &expression, marker);
    assert_eq!(
        expected,
        "HUGE_ARGLIST [{spawn_request,true}, {spawn_monitor,true}, {spawn_opt,true}, \
         {spawn_link,true}, {spawn,true}, {length,true}]"
    );
    assert_eq!(emon_run(true, false, &expression, marker), expected);
    assert_eq!(emon_run(false, true, &expression, marker), expected);
}

/// A boxed reply tag survives GC while the prepared reply waits in the message queue.
#[test]
fn dist_mixed_boxed_spawn_reply_tag_survives_gc_match_otp() {
    let _serial = serial_test();
    let expression = r#"
        Parent = self(),
        [begin
            process_flag(message_queue_data, Mode),
            Tag = {reply_tag, [Mode, make_ref()], binary:copy(<<42>>, 256)},
            Ref = spawn_request(N, erlang, apply, [fun() ->
                Parent ! {child_ready, self()},
                receive stop -> exit(finished) end
            end, []], [monitor, {reply_tag, Tag}]),
            Child = receive {child_ready, Pid} -> Pid
                    after 10000 -> exit(no_child) end,
            true = erlang:garbage_collect(),
            receive {Tag, Ref, ok, Child} -> ok
            after 10000 -> exit(no_tagged_spawn_reply) end,
            Child ! stop,
            receive {'DOWN', Ref, process, Child, finished} -> ok
            after 10000 -> exit(no_child_down) end,
            ErrorTag = {error_tag, Tag},
            ErrorRef = spawn_request(N, erlang, node, [],
                [{reply_tag, ErrorTag}, invalid_spawn_option]),
            receive {ErrorTag, ErrorRef, error, badopt} -> ok
            after 10000 -> exit(no_tagged_spawn_error) end
        end || Mode <- [on_heap, off_heap]],
        io:format("BOXED_SPAWN_REPLY ok~nDIST_MIXED_OK~n")
    "#;
    let expected = emon_run(false, false, expression, "BOXED_SPAWN_REPLY");
    assert_eq!(
        emon_run(true, false, expression, "BOXED_SPAWN_REPLY"),
        expected
    );
}

/// A valid distribution message to an exited PID does not end its connection.
#[test]
fn dist_mixed_send_to_dead_external_pid_keeps_connection_match_otp() {
    let _serial = serial_test();
    let expression = r#"
        true = monitor_node(N, true),
        {Child, Ref} = spawn_monitor(N, erlang, exit, [finished]),
        receive {'DOWN', Ref, process, Child, finished} -> ok
        after 10000 -> exit(no_child_exit) end,
        late_message = Child ! late_message,
        N = erpc:call(N, erlang, node, []),
        receive {nodedown, N} -> exit(connection_closed) after 0 -> ok end,
        io:format("DIST_DEAD_PID ok~nDIST_MIXED_OK~n")
    "#;
    let expected = emon_run(false, false, expression, "DIST_DEAD_PID");
    assert_eq!(emon_run(false, true, expression, "DIST_DEAD_PID"), expected);
}

/// A parent that exits while its remote `spawn_request(..., [link])` is pending waits for the
/// reply and sends the child its exit reason (erl_process.c:13647
/// proc_exit_handle_pend_spawn_monitors); the remote children do not leak.
#[test]
fn dist_mixed_pending_spawn_link_parent_exit_waits_for_reply() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            concat!(
                "N={n}, pong=net_adm:ping(N), {{module,timer}}=erpc:call(N,code,ensure_loaded,[timer]), ",
                "Before=erpc:call(N,erlang,system_info,[process_count]), ParentRefs=[begin {{_,R}}=spawn_opt(fun() -> erlang:spawn_request(N,timer,sleep,[60000],[link]), exit(parent_exit) end,[monitor]), R end || _ <- lists:seq(1,24)], ",
                "[receive {{'DOWN',R,process,_,parent_exit}} -> ok after 10000 -> exit(parent_exit_timeout) end || R <- ParentRefs], ",
                "Wait=fun Again(0) -> erpc:call(N,erlang,system_info,[process_count]) =< Before+3; Again(Count) -> case erpc:call(N,erlang,system_info,[process_count]) =< Before+3 of true -> true; false -> timer:sleep(50), Again(Count-1) end end, ",
                "true=Wait(200), io:format(\"DIST_MIXED_OK pending_spawn_exit~n\")"
            ),
            n = n
        ),
    );
}

/// A linked remote child of a parent that exits around the time the spawn reply arrives gets
/// the parent's actual exit reason, whether the reply was queued before the exit
/// (erl_proc_sig_queue.c:5927 handle_dist_spawn_reply_exiting) or saved after it
/// (dist.c:552 dist_pend_spawn_exit_save_child_result).
///
/// Each child's own exit reason is read from a `procs` trace on the remote node: erts gives
/// no order between the child's first instruction and the incoming link exit
/// (erl_process.c erl_create_process sends the spawn reply before the child runs), so a
/// child that would trap exits can be killed before it does.
#[test]
fn dist_mixed_spawn_reply_exiting_parent_sends_real_reason() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            concat!(
                "N={n}, pong=net_adm:ping(N), Self=self(), Here=node(), ",
                "_=erpc:call(N,fun() -> T=spawn(fun() -> Loop=fun Loop(Kids,Reasons) when length(Reasons) =:= 24 -> Self ! {{child_reasons,Reasons}}, Loop(Kids,[]); Loop(Kids,Reasons) -> receive {{trace,C,spawned,P,_}} when node(P) =:= Here -> Loop([C|Kids],Reasons); {{trace,C,exit,R}} -> case lists:member(C,Kids) of true -> Loop(Kids,[R|Reasons]); false -> Loop(Kids,Reasons) end; _ -> Loop(Kids,Reasons) end end, Loop([],[]) end), erlang:trace(new_processes,true,[procs,{{tracer,T}}]) end), ",
                "F=fun() -> receive after 20000 -> exit(no_parent_exit) end end, ",
                "Spin=fun Spin(0) -> ok; Spin(K) -> erlang:yield(), Spin(K-1) end, ",
                "[spawn(fun() -> erlang:spawn_request(N,erlang,apply,[F,[]],[link]), case K rem 3 of 0 -> ok; 1 -> Spin(K); 2 -> receive {{spawn_reply,_,ok,_}} -> ok after 10000 -> ok end end, exit({{real_reason,K}}) end) || K <- lists:seq(1,24)], ",
                "Got=receive {{child_reasons,Rs}} -> lists:sort(Rs) after 30000 -> exit(no_child_exit) end, ",
                "Expected=lists:sort([{{real_reason,K}} || K <- lists:seq(1,24)]), ",
                "case Got of Expected -> ok; _ -> exit({{wrong_reasons,Got}}) end, ",
                "io:format(\"DIST_MIXED_OK spawn_reply_exiting~n\")"
            ),
            n = n
        ),
    );
}

/// `spawn_request_abandon/1` of a pending remote request with link: the reply is dropped and
/// the child gets an `abandoned` exit (bif.c:1166, erl_proc_sig_queue.c:5786). A request to
/// a node that cannot be reached is answered `noconnection` when the pending connection is
/// aborted, unless error replies are off (erl_proc_sig_queue.c:4864).
#[test]
fn dist_mixed_spawn_request_abandon_link() {
    let _serial = serial_test();
    let expression = r#"
        Self = self(),
        _ = erpc:call(N, fun() ->
            %% erl_create_process sends the spawn reply before scheduling the child.
            %% Observe its exit even if the exit signal arrives before it runs.
            Tracer = spawn(fun() ->
                (fun AwaitChild() ->
                    receive
                        {trace, Child, spawned, Self,
                            {erts_internal, dist_spawn_init, [{timer, sleep, 1}]}} ->
                            receive
                                {trace, Child, exit, Reason} -> Self ! {abandoned_child_exit, Reason}
                            end;
                        _ -> AwaitChild()
                    end
                end)()
            end),
            erlang:trace(new_processes, true, [procs, {tracer, Tracer}])
        end),
        true = monitor_node(N, true),
        true = net_kernel:disconnect(N),
        receive {nodedown, N} -> ok after 10000 -> exit(no_disconnect) end,
        %% dist.c erts_auto_connect queues auto_connect to net_kernel. Keep the
        %% requests pending there until both abandon calls have run.
        ok = sys:suspend(net_kernel),
        R = erlang:spawn_request(N, timer, sleep, [infinity], [link]),
        true = erlang:spawn_request_abandon(R),
        false = erlang:spawn_request_abandon(R),
        R2 = erlang:spawn_request(N, erlang, node, [], [{reply, no}]),
        true = erlang:spawn_request_abandon(R2),
        ok = sys:resume(net_kernel),
        receive {abandoned_child_exit, Why} -> abandoned = Why
        after 20000 -> exit(no_abandoned_exit) end,
        receive {spawn_reply, R, _, _} = Unexpected -> exit({unexpected, Unexpected})
        after 200 -> ok end,
        {links, [Init]} = process_info(self(), links), Init = whereis(init),
        receive {spawn_reply, R2, _, _} = Unexpected2 -> exit({unexpected, Unexpected2})
        after 500 -> ok end,
        [_, Host] = string:split(atom_to_list(node()), "@"),
        Bad = list_to_atom("dm_nosuch@" ++ Host),
        R4 = erlang:spawn_request(Bad, erlang, node, []),
        receive {spawn_reply, R4, error, noconnection} -> ok
        after 20000 -> exit(no_noconnection) end,
        R5 = erlang:spawn_request(Bad, erlang, node, [], [{reply, success_only}]),
        receive {spawn_reply, R5, _, _} = Unexpected5 -> exit({unexpected, Unexpected5})
        after 3000 -> ok end,
        io:format("DIST_MIXED_OK spawn_request_abandon~n")
    "#;
    let expected = emon_run(
        false,
        false,
        expression,
        "DIST_MIXED_OK spawn_request_abandon",
    );
    assert_eq!(
        emon_run(
            true,
            false,
            expression,
            "DIST_MIXED_OK spawn_request_abandon"
        ),
        expected
    );
}

#[test]
fn dist_mixed_priority_link_and_spawn_request_match_erts() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), ",
            "P=erpc:call(N,erlang,spawn,[timer,sleep,[60000]]), ",
            "true=link(P,[priority]), LinkPriority=element(2,process_info(self(),priority_messages)), ",
            "true=unlink(P), LinkCleared=element(2,process_info(self(),priority_messages)), ",
            "true=erpc:call(N,erlang,exit,[P,kill]), ",
            "process_flag(trap_exit,true), ",
            "R=erlang:spawn_request(N,timer,sleep,[50],[{{link,[priority]}},{{monitor,[priority]}}]), ",
            "SpawnPending=element(2,process_info(self(),priority_messages)), ",
            "P2=receive {{spawn_reply,R,ok,Child}}->Child after 10000->exit(no_spawn_reply) end, ",
            "self()!ordinary, ",
            "WaitQueue=fun Again(0) -> exit(no_exit_and_down); Again(K) -> case element(2,process_info(self(),message_queue_len)) >= 3 of true -> ok; false -> timer:sleep(10), Again(K-1) end end, WaitQueue(3000), ",
            "Flush=fun F() -> receive M -> [M|F()] after 0 -> [] end end, ",
            "Classes=[case M of {{'EXIT',P2,normal}}->exit; {{'DOWN',R,process,P2,normal}}->down; ordinary->ordinary; _->other end || M <- Flush()], ",
            "PriorityFirst=case Classes of [exit,down,ordinary]->true; [down,exit,ordinary]->true; _->false end, ",
            "SpawnCleared=element(2,process_info(self(),priority_messages)), ",
            // Hold the test-owned loopback peer so the request stays outstanding while checked.
            "PeerPid=erpc:call(N,os,getpid,[]), []=os:cmd(\"kill -STOP \"++PeerPid), ",
            "{{AbandonPending,Abandoned}}=try ",
            "R2=erlang:spawn_request(N,timer,sleep,[5000],[{{link,[priority]}},{{monitor,[priority]}}]), ",
            "Pending=element(2,process_info(self(),priority_messages)), ",
            "true=erlang:spawn_request_abandon(R2), Cleared=not element(2,process_info(self(),priority_messages)), ",
            "false=erlang:spawn_request_abandon(R2), {{Pending,Cleared}} ",
            "after []=os:cmd(\"kill -CONT \"++PeerPid) end, timer:sleep(100), ",
            "io:format(\"PRIO_FOLLOWUPS ~p~n\",[[LinkPriority,LinkCleared,SpawnPending,PriorityFirst,SpawnCleared,AbandonPending,Abandoned]]), ",
            "io:format(\"DIST_MIXED_OK prio_followups~n\")"
        ),
        n = n
    );
    let expected = otp_eval(&cookie, &expression);
    let actual = arinsal_eval(&cookie, &host, &expression);
    let expected = expected
        .lines()
        .find(|line| line.starts_with("PRIO_FOLLOWUPS "))
        .expect("OTP priority result marker");
    let actual = actual
        .lines()
        .find(|line| line.starts_with("PRIO_FOLLOWUPS "))
        .expect("Arinsal priority result marker");
    assert_eq!(expected, actual);
}

#[test]
fn dist_mixed_remote_tagged_monitor_down() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            "N={n}, pong=net_adm:ping(N), RemotePid=rpc:call(N,erlang,spawn,[timer,sleep,[60000]]), Tag={{tagged,make_ref()}}, Ref=monitor(process,RemotePid,[{{tag,Tag}}]), rpc:call(N,erlang,exit,[RemotePid,tagged_done]), receive {{Tag,Ref,process,RemotePid,tagged_done}} -> io:format(\"DIST_MIXED_OK tagged_monitor~n\") after 10000 -> exit(no_tagged_down) end"
        ),
    );
}

#[test]
fn dist_mixed_remote_tagged_monitor_connection_down() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            "N={n}, pong=net_adm:ping(N), RemotePid=rpc:call(N,erlang,spawn,[timer,sleep,[60000]]), Tag={{node_down,make_ref()}}, Ref=monitor(process,RemotePid,[{{tag,Tag}}]), true=erlang:disconnect_node(N), receive {{Tag,Ref,process,RemotePid,noconnection}} -> io:format(\"DIST_MIXED_OK tagged_noconnection~n\") after 10000 -> exit(no_tagged_noconnection) end"
        ),
    );
}

#[test]
fn dist_mixed_distributed_term_identity_and_node_monitor() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    arinsal_eval(
        &cookie,
        &host,
        &format!(
            "N={n}, pong=net_adm:ping(N), monitor_node(N,true), Ref=make_ref(), P=self(), Alias=erlang:alias(), {{echo,N}} ! {{self(),{{P,Ref,node()}},Alias}}, receive {{pid,{{Remote,{{P,Ref,LocalNode}},Port,RemoteRef}}}} when LocalNode=:=node(), node(Remote)=:=N, is_port(Port), is_reference(RemoteRef) -> true=erlang:unalias(Alias), ok after 10000 -> exit(identity_roundtrip) end, io:format(\"DIST_MIXED_OK identities~n\")"
        ),
    );
}

/// Links made by a remote process to processes on the tested node, and by those processes to
/// the remote one: remote exits with trap_exit on and off, `{'EXIT', Pid, _}` carrying the very
/// pid the remote sent, local exits reaching the remote end, `process_info(links)` listing the
/// external pid, and unlink from both sides. Run from an OTP client against an OTP node and
/// against an Arinsal node; the results must be equal.
const ELINK_CLIENT: &str = concat!(
    "Me=self(), ",
    "Srv=fun(Trap) -> spawn(N,fun() -> process_flag(trap_exit,Trap), Me ! {ready,self()}, (fun L() -> receive {do,F} -> F(), L(); M -> Me ! {got,self(),M}, L() end end)() end) end, ",
    "Ready=fun(S) -> receive {ready,S} -> ok after 10000 -> exit(no_ready) end end, ",
    "Links=fun(S) -> {links,L} = erpc:call(N,erlang,process_info,[S,links]), L end, ",
    "Quiet=fun(S) -> receive {got,S,M} -> {unexpected,M} after 500 -> quiet end end, ",
    "SA=Srv(true), Ready(SA), ",
    "CA=spawn(fun() -> link(SA), Me ! {linked,self()}, receive go -> exit(r1) end end), ",
    "receive {linked,CA} -> ok end, timer:sleep(300), LA=Links(SA), CA ! go, ",
    "A=receive {got,SA,{'EXIT',PA,RA}} -> {LA=:=[CA],PA=:=CA,node(PA)=:=node(),RA} after 10000 -> no_exit end, ",
    "SB=Srv(false), Ready(SB), MB=monitor(process,SB), ",
    "CB=spawn(fun() -> link(SB), Me ! {linked,self()}, receive go -> exit(r2) end end), ",
    "receive {linked,CB} -> ok end, timer:sleep(300), CB ! go, ",
    "B=receive {'DOWN',MB,process,SB,RB} -> RB after 10000 -> no_down end, ",
    "SC=Srv(true), Ready(SC), ",
    "CC=spawn(fun() -> process_flag(trap_exit,true), link(SC), Me ! {linked,self()}, receive {'EXIT',P,R} -> Me ! {c_exit,P=:=SC,R} end end), ",
    "receive {linked,CC} -> ok end, timer:sleep(300), SC ! {do,fun() -> exit(r3) end}, ",
    "C=receive {c_exit,PC,RC} -> {PC,RC} after 10000 -> no_exit end, ",
    "SD=Srv(true), Ready(SD), ",
    "CD=spawn(fun() -> link(SD), Me ! {linked,self()}, receive unlink -> true=unlink(SD), Me ! unlinked end, receive go -> exit(r4) end end), ",
    "receive {linked,CD} -> ok end, timer:sleep(300), LD1=Links(SD), CD ! unlink, receive unlinked -> ok end, timer:sleep(300), LD2=Links(SD), CD ! go, ",
    "D={LD1=:=[CD],LD2,Quiet(SD)}, ",
    "SE=Srv(true), Ready(SE), ",
    "CE=spawn(fun() -> process_flag(trap_exit,true), link(SE), Me ! {linked,self()}, receive M -> Me ! {e_got,M} end end), ",
    "receive {linked,CE} -> ok end, timer:sleep(300), SE ! {do,fun() -> true=unlink(CE) end}, timer:sleep(300), ",
    "{links,LE} = process_info(CE,links), LE2=Links(SE), SE ! {do,fun() -> exit(r5) end}, ",
    "E={LE,LE2,receive {e_got,ME} -> {unexpected,ME} after 500 -> quiet end}, ",
    "SF=Srv(true), Ready(SF), ",
    "CF=spawn(fun() -> process_flag(trap_exit,true), Me ! {ready_f,self()}, receive go -> exit(r6) end end), ",
    "receive {ready_f,CF} -> ok end, SF ! {do,fun() -> true=link(CF) end}, timer:sleep(300), ",
    "{links,LF} = process_info(CF,links), LF2=Links(SF), CF ! go, ",
    "F=receive {got,SF,{'EXIT',PF,RF}} -> {LF=:=[SF],LF2=:=[CF],PF=:=CF,RF} after 10000 -> no_exit end, ",
    "SG=Srv(true), Ready(SG), ",
    "CG=spawn(fun() -> receive stop -> ok end end), ",
    "SG ! {do,fun() -> true=link(CG), true=unlink(CG) end}, timer:sleep(300), ",
    "{links,LG} = process_info(CG,links), LG2=Links(SG), exit(CG,kill), ",
    "G={LG,LG2,Quiet(SG)}, ",
    "[exit(S,kill) || S <- [SA,SC,SD,SE,SF,SG]], ",
    "io:format(\"ELINK_RESULT ~p~n\",[[A,B,C,D,E,F,G]]), ",
    "io:format(\"DIST_MIXED_OK elink~n\")"
);

fn elink_result(output: &str) -> String {
    output
        .lines()
        .find(|line| line.starts_with("ELINK_RESULT"))
        .unwrap_or_else(|| panic!("no ELINK_RESULT in {output}"))
        .to_owned()
}

#[test]
fn dist_mixed_external_links_match_otp() {
    let _serial = serial_test();
    let expected = {
        let (_erl, node, cookie, _host) = start_erl();
        let n = node_literal(&node);
        let output = otp_eval(
            &cookie,
            &format!("N={n}, pong=net_adm:ping(N), {ELINK_CLIENT}"),
        );
        assert!(output.contains("DIST_MIXED_OK"), "{output}");
        elink_result(&output)
    };
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let cookie = format!("dm_cookie_{}_{id:04x}", std::process::id() % 100_000);
    let host = short_hostname();
    let (_arinsal, node) = start_arinsal_server(&cookie, &host);
    let n = node_literal(&node);
    let output = otp_eval(
        &cookie,
        &format!("N={n}, pong=net_adm:ping(N), {ELINK_CLIENT}"),
    );
    assert!(output.contains("DIST_MIXED_OK"), "{output}");
    assert_eq!(elink_result(&output), expected);
}

/// The Arinsal release binary next to this test's target directory.
fn arinsal_binary() -> std::path::PathBuf {
    std::env::current_exe()
        .expect("current test executable")
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .expect("target directory")
        .join("release/arinsal")
}

/// Run `expression` once on `erl` (`arinsal == false`) or on Arinsal, not distributed or as a
/// short-named loopback node, and return the line starting with `marker`.
fn local_eval(arinsal: bool, distributed: bool, expression: &str, marker: &str) -> String {
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let mut command = arinsal_difftest::child::timeout();
    command.args(["--kill-after=3", "60"]);
    if arinsal {
        command.env("ARINSAL_OTP_ROOT", otp_root());
        command.arg(arinsal_binary());
    } else {
        command.arg("erl");
    }
    // erl logs "Net kernel got {dist_ctrlr,...}" for the fake controllers of these probes before
    // or after the marker line, whichever the logger process gets to first; the marker is
    // compared as the rest of stdout, so the report stays out of it.
    command.args(["-noshell", "-kernel", "logger_level", "emergency"]);
    if distributed {
        let node = format!("dm_l{}@localhost", unique_suffix(id));
        command.args([
            "-sname",
            &node,
            "-kernel",
            "inet_dist_use_interface",
            "{127,0,0,1}",
        ]);
    }
    let output = command
        .args(["-eval", &format!("{expression}, halt().")])
        .process_group(0)
        .stdin(Stdio::null())
        .output_polled()
        .expect("run timeout-supervised node");
    let stdout = String::from_utf8_lossy(&output.stdout).replace('\n', " ");
    let stdout = stdout.split_whitespace().collect::<Vec<_>>().join(" ");
    match stdout.find(marker) {
        Some(start) => stdout[start..].to_owned(),
        None => panic!(
            "no {marker} (arinsal={arinsal}, distributed={distributed}): status={} stdout={stdout} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    }
}

#[test]
fn dist_ctrl_get_data_preserves_fifo_across_queue_handoffs() {
    let _serial = serial_test();
    let expression = r#"
        N = dist_fifo_controller@localhost,
        %% Disable atom-cache headers and fragmentation to decode the pass-through packets.
        Flags = element(2, erts_internal:get_dflags()) band bnot 16#802000,
        Parent = self(),
        Controller = spawn(fun() ->
            Kernel = whereis(net_kernel),
            Kernel ! {self(), {accept_pending, node(), N, hidden}},
            receive {Kernel, {accept_pending, ok}} -> ok
            after 10000 -> exit(no_pending_connection) end,
            D = erlang:setnode(N, self(), {Flags, 1}),
            ok = erlang:dist_ctrl_input_handler(D, self()),
            Address = {net_address, undefined, "localhost", tcp, inet},
            Kernel ! {self(), {nodeup, N, Address, hidden, false}},
            receive {Kernel, inserted, _} -> ok
            after 10000 -> exit(no_inserted_connection) end,
            false = erlang:dist_ctrl_set_opt(D, get_size, true),
            Parent ! {controller_ready, self()},
            (fun Drain() ->
                receive
                    {take, Ref} ->
                        Data = case erlang:dist_ctrl_get_data(D) of
                            none -> none;
                            {Size, Iovec} ->
                                <<112, Terms/binary>> = iolist_to_binary(Iovec),
                                Size = 1 + byte_size(Terms),
                                {_, Used} = binary_to_term(Terms, [used]),
                                binary_to_term(binary:part(Terms, Used, byte_size(Terms) - Used))
                        end,
                        Parent ! {Ref, Data},
                        Drain();
                    stop -> ok
                end
            end)()
        end),
        receive {controller_ready, Controller} -> ok
        after 10000 -> exit(no_controller) end,
        Take = fun() ->
            Ref = make_ref(),
            Controller ! {take, Ref},
            receive {Ref, Data} -> Data after 10000 -> exit(no_data) end
        end,
        {sink, N} ! 1,
        {sink, N} ! 2,
        A = Take(),
        {sink, N} ! 3,
        B = Take(),
        C = Take(),
        Empty = Take(),
        {sink, N} ! 4,
        D = Take(),
        Last = Take(),
        Controller ! stop,
        io:format("QUEUE_FIFO ~w~n", [{A, B, C, Empty, D, Last}])
    "#;
    let expected = local_eval(false, true, expression, "QUEUE_FIFO");
    assert_eq!(expected, "QUEUE_FIFO {1,2,3,none,4,none}");
    assert_eq!(local_eval(true, true, expression, "QUEUE_FIFO"), expected);
}

#[test]
fn dist_monitor_node_registrations_belong_to_one_connection() {
    let _serial = serial_test();
    let expression = r#"
        N = distclean_monitor_controller@localhost,
        %% Hidden: after a visible nodeup rpc and global_name_server send to N, and when that
        %% lands after a stop it auto-connects, so the next accept_pending gets ok_pending or
        %% nok_pending (net_kernel:setup_check) instead of ok.
        Flags = element(2, erts_internal:get_dflags()),
        Parent = self(),
        Start = fun() ->
            Controller = spawn(fun() ->
                %% dist_util:do_mark_pending/4 gives net_kernel the owner that
                %% setnode/3 will name in its dist_ctrlr notification.
                Kernel = whereis(net_kernel),
                Kernel ! {self(), {accept_pending, node(), N, hidden}},
                receive {Kernel, {accept_pending, ok}} -> ok
                after 10000 -> exit(no_pending_connection) end,
                D = erlang:setnode(N, self(), {Flags, 1}),
                ok = erlang:dist_ctrl_input_handler(D, self()),
                %% dist_util:mark_nodeup/3 completes the kernel handshake.
                Address = {net_address, undefined, "localhost", tcp, inet},
                Kernel ! {self(), {nodeup, N, Address, hidden, false}},
                receive {Kernel, inserted, _} -> ok
                after 10000 -> exit(no_inserted_connection) end,
                Parent ! {controller_ready, self()},
                receive stop -> ok end
            end),
            receive {controller_ready, Controller} -> Controller
            after 10000 -> exit(no_controller) end
        end,
        CountDown = fun CountDown(Count) ->
            receive
                {nodedown, N} -> CountDown(Count + 1);
                {nodedown, N, #{connection_id := _}} -> Count
            after 10000 -> exit(no_global_nodedown) end
        end,
        ok = net_kernel:monitor_nodes(true, #{connection_id => true, node_type => all}),
        First = Start(),
        true = erlang:monitor_node(N, true),
        true = erlang:monitor_node(N, true, []),
        First ! stop,
        A = CountDown(0),
        Second = Start(),
        Second ! stop,
        B = CountDown(0),
        Third = Start(),
        process_flag(message_queue_data, off_heap),
        true = erlang:monitor_node(N, true, [allow_passive_connect]),
        true = erlang:monitor_node(N, true),
        true = erlang:monitor_node(N, false),
        {Watcher, WatcherRef} = spawn_monitor(fun() -> true = erlang:monitor_node(N, true), ok end),
        receive {'DOWN', WatcherRef, process, Watcher, normal} -> ok
        after 10000 -> exit(no_watcher_exit) end,
        Third ! stop,
        C = CountDown(0),
        Pending = erts_internal:new_connection(N),
        true = erlang:monitor_node(N, true),
        true = erts_internal:abort_pending_connection(N, Pending),
        D = receive {nodedown, N} -> 1 after 10000 -> exit(no_pending_nodedown) end,
        Fourth = Start(),
        Fourth ! stop,
        E = CountDown(0),
        io:format("DIST_NODE_MONITOR ~w ~w~n", [{A,B}, {C,D,E}])
    "#;
    let marker = "DIST_NODE_MONITOR";
    let expected = local_eval(false, true, expression, marker);
    assert_eq!(expected, "DIST_NODE_MONITOR {2,0} {1,1,0}");
    assert_eq!(local_eval(true, true, expression, marker), expected);
}

#[test]
fn dist_cleanup_yields_with_links_and_named_monitors() {
    let _serial = serial_test();
    let expression = r#"
        N = distclean_walk_controller@localhost,
        Flags = element(2, erts_internal:get_dflags()) bor 1,
        Parent = self(),
        Name = distclean_watched,
        true = register(Name, Parent),
        process_flag(trap_exit, true),
        Count = 121,
        NodeBin = atom_to_binary(N),
        NodeSize = byte_size(NodeBin),
        RemotePid = fun(I) ->
            binary_to_term(<<131,88,100,NodeSize:16,NodeBin/binary,I:32,0:32,1:32>>)
        end,
        RemoteRef = fun(I) ->
            binary_to_term(<<131,90,3:16,100,NodeSize:16,NodeBin/binary,1:32,I:32,0:32,0:32>>)
        end,
        ok = net_kernel:monitor_nodes(true),
        Controller = spawn(fun() ->
            _ = erts_internal:new_connection(N),
            D = erlang:setnode(N, self(), {Flags, 1}),
            ok = erlang:dist_ctrl_input_handler(D, self()),
            lists:foreach(fun(I) ->
                <<131,Body/binary>> = term_to_binary({19,RemotePid(I),Name,RemoteRef(I)}),
                ok = erlang:dist_ctrl_put_data(D, <<131,68,0,Body/binary>>)
            end, lists:seq(1,Count)),
            Parent ! named_monitors_ready,
            receive stop -> ok end
        end),
        receive {nodeup,N} -> ok after 10000 -> exit(no_nodeup) end,
        receive named_monitors_ready -> ok after 10000 -> exit(no_named_monitors) end,
        {monitored_by, Before} = process_info(self(), monitored_by),
        lists:foreach(fun(I) ->
            P = RemotePid(I),
            true = link(P),
            _ = monitor(process,P)
        end, lists:seq(1,Count)),
        Controller ! stop,
        CountDown = fun F(Links, Mons) ->
            receive
                {'EXIT',Pid,noconnection} when node(Pid) =:= N -> F(Links+1, Mons);
                {'DOWN',_,process,Pid,noconnection} when node(Pid) =:= N -> F(Links, Mons+1);
                {nodedown,N} -> {Links, Mons}
            after 10000 -> exit({no_nodedown,Links,Mons}) end
        end,
        {L,M} = CountDown(0,0),
        {monitored_by, After} = process_info(self(), monitored_by),
        io:format("DIST_CLEANUP_WALK ~w~n", [{L,M,length(Before),length(After)}])
    "#;
    let marker = "DIST_CLEANUP_WALK";
    let expected = local_eval(false, true, expression, marker);
    assert_eq!(expected, "DIST_CLEANUP_WALK {121,121,121,0}");
    assert_eq!(local_eval(true, true, expression, marker), expected);
}

/// link/1, monitor/2, send and spawn_request towards a node that cannot be reached: the
/// node is not alive, it is alive but the node does not exist, or `net_kernel` is gone so the
/// auto-connect fails (bif.c link_opt and monitor on ERTS_DSIG_PREP_NOT_ALIVE /
/// ERTS_DSIG_PREP_NOT_CONNECTED, remote_send, erts_internal_dist_spawn_request_4).
/// `net_kernel` is suspended around the four sends so the connection they start stays
/// pending (ERTS_DSIG_PREP_PENDING queues, also with `noconnect`); otherwise the failed
/// setup races the sends, which under qemu take as long as the epmd lookup on both runtimes.
const NOCONN_CLIENT: &str = r#"process_flag(trap_exit,true), Far=list_to_atom("dm_absent_"++integer_to_list(erlang:unique_integer([positive]))++"@localhost"), FarB=atom_to_binary(Far), FarL=byte_size(FarB), Ext=binary_to_term(<<131,88,100,FarL:16,FarB/binary,7:32,0:32,1:32>>), Has=fun() -> {links,Ls}=process_info(self(),links), lists:member(Ext,Ls) end, L1=link(Ext), E1=receive {'EXIT',Ext,R1} -> R1 after 3000 -> timeout end, H1=Has(), L2=link(Ext), E2=receive {'EXIT',Ext,R2} -> R2 after 3000 -> timeout end, {NT,NTM}=spawn_monitor(fun() -> link(Ext), receive after 3000 -> survived end end), NTR=receive {'DOWN',NTM,process,NT,R3} -> R3 after 5000 -> timeout end, M1=monitor(process,Ext), D1=receive {'DOWN',M1,process,O1,R4} -> {O1=:=Ext,R4} after 3000 -> timeout end, D2=try monitor(process,{x,Far}) of M2 -> receive {'DOWN',M2,process,O2,R5} -> {O2=:={x,Far},R5} after 3000 -> timeout end catch error:Er -> {error,Er} end, M3=monitor(process,Ext), DI=demonitor(M3,[info]), DQ=receive {'DOWN',M3,_,_,_} -> got_down after 300 -> quiet end, DIQ=(DI andalso DQ=:=quiet) orelse (not DI andalso DQ=:=got_down), M4=monitor(process,Ext), receive {'DOWN',M4,_,_,_} -> ok after 3000 -> ok end, DF=demonitor(M4,[info]), DF2=demonitor(M4), M5=monitor(process,Ext,[{tag,mytag}]), D5=receive {mytag,M5,process,_,R6} -> R6 after 3000 -> timeout end, NK=whereis(net_kernel), NKS=is_pid(NK) andalso erlang:suspend_process(NK), S1=(Ext ! hi), S2=erlang:send({x,Far},hi), S3=erlang:send(Ext,hi,[noconnect]), S4=erlang:send({x,Far},hi,[noconnect]), NKS andalso erlang:resume_process(NK), SR1=erlang:spawn_request(Far,erlang,self,[],[]), SP1=receive {spawn_reply,SR1,A1,B1} -> {A1,B1} after 5000 -> timeout end, SR2=erlang:spawn_request(Far,erlang,self,[],[{reply_tag,tg},monitor,link]), SP2=receive {tg,SR2,A2,B2} -> {A2,B2} after 5000 -> timeout end, U=unlink(Ext), Mons=process_info(self(),monitors), Q=receive Any -> {unexpected,Any} after 300 -> quiet end, io:format("NOCONN_RESULT ~p~n",[[node()=/=nonode@nohost,L1,E1,H1,L2,E2,NTR,D1,D2,DIQ,DF,DF2,D5,S1,S2,S3,S4,SP1,SP2,U,Mons,Q]])"#;

#[test]
fn dist_mixed_external_pid_of_nonode_uses_its_dist_entry() {
    let _serial = serial_test();
    let expression = r#"
        process_flag(trap_exit, true),
        true = (node() =/= nonode@nohost),
        Name = <<"nonode@nohost">>,
        Len = byte_size(Name),
        Pid = binary_to_term(<<131,88,100,Len:16,Name/binary,7:32,0:32,1:32>>),
        Send = erlang:send(Pid, test, [noconnect]),
        true = link(Pid),
        Ref = monitor(process, Pid),
        Link = receive {'EXIT', Pid, Reason1} -> Reason1 after 5000 -> timeout end,
        Down = receive {'DOWN', Ref, process, Pid, Reason2} -> Reason2
               after 5000 -> timeout end,
        io:format("NONODE_ROUTE ~p~n", [{Send, Link, Down}])
    "#;
    let expected = local_eval(false, true, expression, "NONODE_ROUTE");
    assert_eq!(local_eval(true, true, expression, "NONODE_ROUTE"), expected);
}

#[test]
fn dist_mixed_unavailable_node_links_monitors_match_otp() {
    let _serial = serial_test();
    let without_net_kernel = format!("true=unregister(net_kernel), {NOCONN_CLIENT}");
    for (distributed, expression) in [
        (false, NOCONN_CLIENT),
        (true, NOCONN_CLIENT),
        (true, without_net_kernel.as_str()),
    ] {
        let expected = local_eval(false, distributed, expression, "NOCONN_RESULT");
        let actual = local_eval(true, distributed, expression, "NOCONN_RESULT");
        assert_eq!(
            actual, expected,
            "distributed={distributed} expression={expression}"
        );
    }
}

/// Monitors of remote processes by pid and by `{Name, Node}`, demonitor seen from the
/// monitored side (`monitored_by`), DOWN `noconnection` for both kinds when the connection
/// goes down, the monitored side forgetting the monitors of a lost connection, and a link
/// re-made after an unlink while the connection went down. Run from the tested node against
/// an OTP node and from an OTP node against the tested node.
const EMON_CLIENT: &str = r#"process_flag(trap_exit,true), Me=self(), Srv=fun() -> spawn(N, fun() -> process_flag(trap_exit,true), (fun L() -> receive stop -> ok; _ -> L() end end)() end) end, MB=fun(P) -> {monitored_by,L}=erpc:call(N,erlang,process_info,[P,monitored_by]), L end, P1=Srv(), P2=Srv(), P3=Srv(), true=erpc:call(N,erlang,register,[dm_named,P2]), M1=monitor(process,P1), M2=monitor(process,{dm_named,N}), M5=monitor(process,P1), timer:sleep(300), B1=MB(P1), B2=MB(P2), true=demonitor(M5), timer:sleep(300), B3=MB(P1), A={lists:sort(B1)=:=[Me,Me], B2=:=[Me], B3=:=[Me]}, true=link(P3), timer:sleep(300), true=unlink(P3), true=erlang:disconnect_node(N), true=link(P3), D1=receive {'DOWN',M1,process,O1,R1} -> {O1=:=P1,R1} after 5000 -> timeout end, D2=receive {'DOWN',M2,process,O2,R2} -> {O2=:={dm_named,N},R2} after 5000 -> timeout end, Q5=receive {'DOWN',M5,_,_,_} -> got after 300 -> quiet end, timer:sleep(500), L3=receive {'EXIT',P3,R3} -> {early_exit,R3} after 0 -> none end, Linked=lists:member(P3, element(2,process_info(self(),links))), B4=MB(P1), B5=MB(P2), erpc:call(N,erlang,exit,[P3,kill]), L4=receive {'EXIT',P3,R4} -> R4 after 2000 -> timeout end, M6=monitor(process,P1), erpc:call(N,erlang,exit,[P1,kill]), D6=receive {'DOWN',M6,process,_,R6} -> R6 after 5000 -> timeout end, P2 ! stop, Mons=process_info(self(),monitors), io:format("EMON_RESULT ~p~n",[[A,D1,D2,Q5,L3,Linked,B4,B5,L4,D6,Mons]]), io:format("DIST_MIXED_OK emon~n")"#;

/// `link/1` while the old external link is still unlinking on a connection that went down:
/// the remote end is suspended, so its unlink ack never comes (bif.c link_opt `replace`).
const ELINK_REPLACE_CLIENT: &str = r#"process_flag(trap_exit,true), Me=self(), P3=spawn(N, fun() -> process_flag(trap_exit,true), receive stop -> ok end end), true=link(P3), timer:sleep(300), Sus=spawn(N, fun() -> true=erlang:suspend_process(P3), Me ! suspended, receive resume -> true=erlang:resume_process(P3) end, receive stop -> ok end end), receive suspended -> ok end, true=unlink(P3), spawn(fun() -> erlang:disconnect_node(N), Me ! dc end), Spin=fun S(0) -> gave_up; S(K) -> case nodes() of [] -> down; _ -> S(K-1) end end, Down=Spin(100000000), true=link(P3), receive dc -> ok end, timer:sleep(500), L3=receive {'EXIT',P3,R3} -> {early_exit,R3} after 0 -> none end, Linked=lists:member(P3, element(2,process_info(self(),links))), pong=net_adm:ping(N), Sus ! resume, timer:sleep(300), erpc:call(N,erlang,exit,[P3,kill]), L4=receive {'EXIT',P3,R4} -> R4 after 2000 -> timeout end, Sus ! stop, io:format("REP_RESULT ~p~n",[[Down,L3,Linked,L4]])"#;

fn emon_run(client_arinsal: bool, server_arinsal: bool, expression: &str, marker: &str) -> String {
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let host = short_hostname();
    let (output, _server) = if server_arinsal {
        let cookie = format!("dm_cookie_{}_{id:04x}", std::process::id() % 100_000);
        let (server, node) = start_arinsal_server(&cookie, &host);
        let n = node_literal(&node);
        let output = otp_eval(
            &cookie,
            &format!("N={n}, pong=net_adm:ping(N), {expression}"),
        );
        (output, Some(server))
    } else {
        let (erl, node, cookie, host) = start_erl();
        let n = node_literal(&node);
        let full = format!("N={n}, pong=net_adm:ping(N), {expression}");
        let output = if client_arinsal {
            arinsal_eval(&cookie, &host, &full)
        } else {
            otp_eval(&cookie, &full)
        };
        drop(erl);
        (output, None)
    };
    let flat = output.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("DIST_MIXED_OK"), "{flat}");
    let start = flat
        .find(marker)
        .unwrap_or_else(|| panic!("no {marker} in {flat}"));
    let line = &flat[start..];
    line[..line.find(" DIST_MIXED_OK").unwrap_or(line.len())].to_owned()
}

#[test]
fn dist_mixed_external_monitors_connection_down_match_otp() {
    let _serial = serial_test();
    let expected = emon_run(false, false, EMON_CLIENT, "EMON_RESULT");
    assert_eq!(emon_run(true, false, EMON_CLIENT, "EMON_RESULT"), expected);
    let replace = format!("{ELINK_REPLACE_CLIENT}, io:format(\"DIST_MIXED_OK replace~n\")");
    let expected = emon_run(false, false, &replace, "REP_RESULT");
    assert_eq!(emon_run(true, false, &replace, "REP_RESULT"), expected);
}

/// The monitored side of [`EMON_CLIENT`] on the tested node: incoming DOP_MONITOR_P /
/// DOP_DEMONITOR_P and the target halves dropped with a lost connection.
#[test]
fn dist_mixed_external_monitors_monitored_side_match_otp() {
    let _serial = serial_test();
    let expected = emon_run(false, false, EMON_CLIENT, "EMON_RESULT");
    assert_eq!(emon_run(false, true, EMON_CLIENT, "EMON_RESULT"), expected);
}

/// Signal BIFs with an external pid called from `-eval` reach the BIF through `erl_eval`'s
/// `apply/3`; erts has one `exit_2`/`link_1`/`unlink_1`/`demonitor_2` for every caller (bif.c),
/// so each must route to the distribution as a static call does. The expected values are what
/// erl 29.1.1 returns for the same expression.
#[test]
fn dist_mixed_eval_signal_bifs_to_remote_pid() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), Spawn=fun() -> rpc:call(N,erlang,spawn,[timer,sleep,[60000]]) end, ",
            "P1=Spawn(), R1=monitor(process,P1), true=exit(P1,eval_kill), ",
            "receive {{'DOWN',R1,process,P1,eval_kill}} -> ok after 10000 -> exit(no_exit2_down) end, ",
            "P2=Spawn(), R2=monitor(process,P2), true=apply(erlang,exit,[P2,applied_kill]), ",
            "receive {{'DOWN',R2,process,P2,applied_kill}} -> ok after 10000 -> exit(no_apply_exit2_down) end, ",
            "P3=Spawn(), R3=monitor(process,P3), true=exit(P3,normal), ",
            "receive {{'DOWN',R3,process,P3,_}}=D3 -> exit({{normal_killed,D3}}) after 300 -> ok end, ",
            "process_flag(trap_exit,true), true=link(P3), true=unlink(P3), true=exit(P3,kill), ",
            "receive {{'DOWN',R3,process,P3,killed}} -> ok after 10000 -> exit(no_kill_down) end, ",
            "receive {{'EXIT',P3,_}}=E3 -> exit({{unlinked_exit,E3}}) after 300 -> ok end, ",
            "P4=Spawn(), true=link(P4), true=exit(P4,linked_kill), ",
            "receive {{'EXIT',P4,linked_kill}} -> ok after 10000 -> exit(no_link_exit) end, ",
            "P5=Spawn(), R5=monitor(process,P5), true=demonitor(R5,[flush]), true=exit(P5,kill), ",
            "receive {{'DOWN',R5,_,_,_}}=D5 -> exit({{demonitored_down,D5}}) after 300 -> ok end, ",
            "P6=Spawn(), R6=monitor(process,P6), true=exit(P6,queued), ",
            "Wait=fun W() -> {{messages,Ms}}=process_info(self(),messages), case lists:keymember(R6,2,Ms) of true -> ok; false -> timer:sleep(10), W() end end, ",
            "ok=Wait(), false=demonitor(R6,[flush,info]), {{messages,[]}}=process_info(self(),messages), ",
            "io:format(\"DIST_MIXED_OK eval_signal_bifs~n\")"
        ),
        n = n
    );
    // The reference: the same expression on an erl client node.
    let reference = otp_eval(&cookie, &expression);
    assert!(
        reference.contains("DIST_MIXED_OK eval_signal_bifs"),
        "{reference}"
    );
    arinsal_eval(&cookie, &host, &expression);
}

/// The origin side of monitors of remote processes: by pid and by `{Name, Node}` with the
/// remote exit (`DOP_MONITOR_P_EXIT`), `process_info(monitors)`, demonitor, a name that does
/// not exist (`noproc`), the watcher's exit demonitoring a monitor by pid and one by name
/// (`monitored_by` on the remote side),
/// `spawn_request` with `monitor` (DOWN of the child, and of a child that is still running
/// when the connection goes down) and DOWN `noconnection` on connection loss.
const ORIGIN_CLIENT: &str = r#"Me=self(), Srv=fun() -> spawn(N, fun() -> (fun L() -> receive stop -> ok; {exit,R} -> exit(R); _ -> L() end end)() end) end, MB=fun(P) -> {monitored_by,L}=erpc:call(N,erlang,process_info,[P,monitored_by]), L end, P1=Srv(), P2=Srv(), true=erpc:call(N,erlang,register,[dm_o,P2]), M1=monitor(process,P1), M2=monitor(process,{dm_o,N}), Mons=process_info(self(),monitors), MI=(lists:sort(element(2,Mons))=:=lists:sort([{process,P1},{process,{dm_o,N}}])), P1 ! {exit,boom}, D1=receive {'DOWN',M1,process,O1,R1} -> {O1=:=P1,R1} after 5000 -> timeout end, P2 ! {exit,{shape,[1,2]}}, D2=receive {'DOWN',M2,process,O2,R2} -> {O2=:={dm_o,N},R2} after 5000 -> timeout end, P3=Srv(), M3=monitor(process,P3), timer:sleep(200), B3a=MB(P3), true=demonitor(M3), timer:sleep(200), B3=MB(P3), P3 ! {exit,x}, Q3=receive {'DOWN',M3,_,_,_} -> got after 300 -> quiet end, M4=monitor(process,{dm_absent,N}), D4=receive {'DOWN',M4,process,O4,R4} -> {O4=:={dm_absent,N},R4} after 5000 -> timeout end, P5=Srv(), true=erpc:call(N,erlang,register,[dm_w,P5]), W=spawn(fun() -> monitor(process,P5), monitor(process,{dm_w,N}), Me ! ready, receive stop -> ok end end), receive ready -> ok end, timer:sleep(200), B5a=MB(P5), W ! stop, timer:sleep(300), B5b=MB(P5), R6=erlang:spawn_request(N,erlang,exit,[sr_done],[monitor]), S6=receive {spawn_reply,R6,ok,C6} -> receive {'DOWN',R6,process,O6,RR6} -> {O6=:=C6,RR6} after 5000 -> no_down end after 5000 -> timeout end, R7=erlang:spawn_request(N,erlang,apply,[fun() -> receive stop -> ok end end,[]],[monitor]), C7=receive {spawn_reply,R7,ok,C} -> C after 5000 -> timeout end, timer:sleep(200), MI7={lists:member({process,C7},element(2,process_info(self(),monitors))), MB(C7)=:=[Me]}, P8=Srv(), M8=monitor(process,P8), true=erlang:disconnect_node(N), D7=receive {'DOWN',R7,process,O7,RR7} -> {O7=:=C7,RR7} after 5000 -> timeout end, D8=receive {'DOWN',M8,process,O8,R8} -> {O8=:=P8,R8} after 5000 -> timeout end, MonsEnd=process_info(self(),monitors), Q=receive Any -> {unexpected,Any} after 300 -> quiet end, io:format("ORIGIN_RESULT ~p~n",[[MI,D1,D2,B3a=:=[Me],B3,Q3,D4,B5a=:=[W,W],B5b,S6,MI7,D7,D8,MonsEnd,Q]]), io:format("DIST_MIXED_OK origin~n")"#;

/// [`ORIGIN_CLIENT`] from the tested node against an OTP node, and from an OTP node against
/// the tested node (the monitored side and the child of a monitored `spawn_request`).
#[test]
fn dist_mixed_external_monitors_origin_side_match_otp() {
    let _serial = serial_test();
    let expected = emon_run(false, false, ORIGIN_CLIENT, "ORIGIN_RESULT");
    assert_eq!(
        emon_run(true, false, ORIGIN_CLIENT, "ORIGIN_RESULT"),
        expected
    );
    assert_eq!(
        emon_run(false, true, ORIGIN_CLIENT, "ORIGIN_RESULT"),
        expected
    );
}

/// The client of [`dist_mixed_received_binaries_reference_payload_like_otp`]: a receiver on
/// `N` reports `binary:referenced_byte_size` of the binaries in each message an OTP node
/// sends it.
const RECEIVED_BINARY_CLIENT: &str = concat!(
    "N=@N@, pong=net_adm:ping(N), Me=self(), ",
    "P=erpc:call(N,erlang,spawn,[fun() -> (fun L() -> receive {F,X} -> ",
    "F ! {r,[{byte_size(E),binary:referenced_byte_size(E)} || E <- X]}, L() end end)() end]), ",
    "Msgs=[[binary:copy(<<1>>,64)],[binary:copy(<<1>>,65)],[binary:copy(<<1>>,100)],",
    "[binary:copy(<<1>>,100),binary:copy(<<2>>,400)],[binary:copy(<<3>>,400),binary:copy(<<4>>,1300)],",
    "[binary:copy(<<5>>,1000)],[binary:part(binary:copy(<<6>>,3000),7,2000)]], ",
    "R=[begin P ! {Me,M}, receive {r,S} -> S after 10000 -> timeout end end || M <- Msgs], ",
    "io:format(\"RECEIVED_BINARIES ~w~n\",[R]), ",
    "io:format(\"DIST_MIXED_OK received_binaries~n\")"
);

/// A large binary in a received distribution message references the receive buffer when it is
/// more than a quarter of it, and is copied otherwise (external.c `dec_term` `BINARY_EXT`
/// with `edep->data->binp`, `erts_make_dist_ext_copy`). Compared against an OTP receiver.
#[test]
fn dist_mixed_received_binaries_reference_payload_like_otp() {
    let _serial = serial_test();
    let (_erl, erl_node, cookie, host) = start_erl();
    let (_arinsal, arinsal_node) = start_arinsal_server(&cookie, &host);
    let run = |node: &str| {
        let output = otp_eval(
            &cookie,
            &RECEIVED_BINARY_CLIENT.replace("@N@", &node_literal(node)),
        );
        output
            .lines()
            .find(|line| line.starts_with("RECEIVED_BINARIES"))
            .unwrap_or_else(|| panic!("{output}"))
            .to_owned()
    };
    let expected = run(&erl_node);
    assert_eq!(run(&arinsal_node), expected);
}

#[test]
fn dist_mixed_queued_payloads_decode_after_disconnect() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let expression = r#"
        N = @N@,
        Self = self(),
        Pid = spawn_opt(fun() ->
            Self ! ready,
            Small = receive {small, V} -> V after 10000 -> timeout end,
            Large = receive {large, B} -> {byte_size(B), binary:last(B)}
                    after 10000 -> timeout end,
            Self ! {decoded, Small, Large}
        end, [{message_queue_data, off_heap}]),
        receive ready -> ok after 10000 -> error(receiver_not_ready) end,
        true = erlang:suspend_process(Pid),
        true = register(distref_receiver, Pid),
        To = {distref_receiver, node()},
        ok = erpc:call(N, erlang, send, [To, {small, 7}, []]),
        Large = binary:copy(<<8>>, 262144),
        ok = erpc:call(N, erlang, send, [To, {large, Large}, []]),
        true = net_kernel:disconnect(N),
        true = erlang:resume_process(Pid),
        receive {decoded, 7, {262144, 8}} ->
            io:format("DIST_MIXED_OK queued_payloads_after_disconnect~n");
            Other -> error({unexpected_payloads, Other})
        after 10000 -> error(receiver_timeout)
        end"#
        .replace("@N@", &node_literal(&node));
    let outcome = |output: String| {
        output
            .lines()
            .find(|line| line.starts_with("DIST_MIXED_OK"))
            .unwrap_or_else(|| panic!("{output}"))
            .to_owned()
    };
    let expected = outcome(otp_eval(&cookie, &expression));
    assert_eq!(outcome(arinsal_eval(&cookie, &host, &expression)), expected);
}

/// The client of [`dist_mixed_hashmap_overflows_decode_estimate`]. `Map` has 33 keys whose
/// trie is 16 words larger than `HASHMAP_ESTIMATED_HEAP_SIZE`; `Many` overflows by thousands
/// of words, past the 200 spare words of one chained fragment. Every signal that carries a
/// term is sent: the receiver decodes it, the control message of the unfragmented seq_trace
/// send included. A fragmented control message with such a map is not sent: it crashes `erl`
/// 29.1.1 itself.
const HASHMAP_OVERFLOW_CLIENT: &str = concat!(
    "N=@N@, pong=net_adm:ping(N), Me=self(), ",
    "Map=maps:from_list([{K,0} || K <- lists:seq(65769,65801)]), ",
    "true=erts_debug:flat_size(Map) > 3*33 + 8*33 div 10, ",
    "Many=lists:duplicate(300,Map), Big={binary:copy(<<7>>,300000),Many}, ",
    "Wait=fun(Tag) -> receive {Tag,V} -> V after 10000 -> exit({no_reply,Tag,nodes()}) end end, ",
    "Echo=spawn(N,fun() -> process_flag(trap_exit,true), (fun L() -> receive ",
    "{echo,F,X} -> erlang:garbage_collect(), F ! {echoed,X}, L(); ",
    "{alias,F} -> A=erlang:alias(), F ! {alias_is,A}, L(); ",
    "{hold,F,A} -> F ! {held,A}, L(); ",
    "{'EXIT',_,{r,F,X}} -> erlang:garbage_collect(), F ! {exited,X}, L() end end)() end), ",
    // Messages, unfragmented and fragmented, and a send to an alias.
    "[begin Echo ! {echo,Me,X}, X=Wait(echoed) end || X <- [Map,Many,Big]], ",
    "Echo ! {alias,Me}, Alias=Wait(alias_is), Alias ! {echo,Me,Many}, Many=Wait(echoed), ",
    // Exit signals: exit/2 and a broken link.
    "[begin exit(Echo,{r,Me,X}), X=Wait(exited) end || X <- [Many,Big]], ",
    "[begin spawn(fun() -> link(Echo), Echo ! {hold,self(),x}, receive {held,x} -> ok end, ",
    "exit({r,Me,X}) end), X=Wait(exited) end || X <- [Many,Big]], ",
    // A monitor exit reason decoded by the watcher.
    "[begin P=spawn(fun() -> receive {die,R} -> exit(R) end end), ",
    "spawn(N,fun() -> R=monitor(process,P), Me ! {watching,go}, ",
    "receive {'DOWN',R,process,P,Why} -> erlang:garbage_collect(), Me ! {down,Why} end end), ",
    "go=Wait(watching), P ! {die,X}, X=Wait(down) end || X <- [Many,Big]], ",
    // Messages inspected in the queue while still encoded, then received.
    "Q=spawn(N,fun() -> receive go -> receive {q,X} -> Me ! {queued,X} end end end), ",
    "Q ! {q,Many}, {messages,[{q,Many}]}=erpc:call(N,erlang,process_info,[Q,messages]), ",
    "Q ! go, Many=Wait(queued), ",
    // Spawn arguments.
    "spawn(N,erlang,send,[Me,{spawned,Many}]), Many=Wait(spawned), ",
    // The control message itself: a seq_trace token whose label is the map.
    "seq_trace:set_token(label,Map), Echo ! {echo,Me,token}, token=Wait(echoed), ",
    "{_,Map,_,_,_}=seq_trace:get_token(), seq_trace:set_token([]), ",
    "pong=net_adm:ping(N), io:format(\"DIST_MIXED_OK hashmap_overflow~n\")"
);

/// A hashmap's heap size is an estimate (`HASHMAP_ESTIMATED_HEAP_SIZE`), so the factories that
/// decode distribution input chain heap fragments (erl_message.c erts_reserve_heap__,
/// FACTORY_HEAP_FRAGS and FACTORY_TMP): the same OTP client against an OTP and an Arinsal
/// receiver.
#[test]
fn dist_mixed_hashmap_overflows_decode_estimate() {
    let _serial = serial_test();
    let (_erl, node, cookie, _) = start_erl();
    let output = otp_eval(
        &cookie,
        &HASHMAP_OVERFLOW_CLIENT.replace("@N@", &node_literal(&node)),
    );
    assert!(output.contains("DIST_MIXED_OK"), "{output}");
    drop(_erl);
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let cookie = format!("dm_cookie_{}_{id:04x}", std::process::id() % 100_000);
    let (_arinsal, node) = start_arinsal_server(&cookie, &short_hostname());
    let output = otp_eval(
        &cookie,
        &HASHMAP_OVERFLOW_CLIENT.replace("@N@", &node_literal(&node)),
    );
    assert!(output.contains("DIST_MIXED_OK"), "{output}");
}

/// Incoming `DOP_SPAWN_REQUEST` parses options from the live control Eterms
/// (`erts_parse_spawn_opts`), records `p->u.initial = so->mfa`, and decodes the argument list on
/// the child's heap in `erts_internal:dist_spawn_init/1` (including fragmented payloads).
#[test]
fn dist_mixed_spawn_request_options_and_dist_spawn_init_match_otp() {
    let _serial = serial_test();
    let expression = r#"
        process_flag(trap_exit, true),
        Parent = self(),
        {module, timer} = erpc:call(N, code, ensure_loaded, [timer]),
        Ref1 = erlang:spawn_request(N, timer, sleep, [60000], [
            {priority, high},
            {message_queue_data, off_heap},
            {min_heap_size, 1000},
            {fullsweep_after, 0},
            {async_dist, true}
        ]),
        Pid1 = receive {spawn_reply, Ref1, ok, P1} -> P1 after 10000 -> exit(no_reply1) end,
        Info1 = erpc:call(N, erlang, process_info, [Pid1, [
            initial_call, priority, message_queue_data, async_dist, garbage_collection
        ]]),
        exit(Pid1, kill),
        Gc = proplists:get_value(garbage_collection, Info1),
        Summary1 = {
            proplists:get_value(initial_call, Info1),
            proplists:get_value(priority, Info1),
            proplists:get_value(message_queue_data, Info1),
            proplists:get_value(async_dist, Info1),
            proplists:get_value(min_heap_size, Gc),
            proplists:get_value(fullsweep_after, Gc)
        },
        BadOpts = [
            [invalid_spawn_option],
            [{unknown_opt, 1}],
            [{priority, bogus}],
            [{min_heap_size, -1}],
            [{max_heap_size, 10}, {min_heap_size, 1000}]
        ],
        BadReplies = [begin
            R = erlang:spawn_request(N, erlang, node, [], Opts),
            receive {spawn_reply, R, Kind, Val} -> {Kind, Val}
            after 10000 -> timeout end
        end || Opts <- BadOpts],
        BigBin = binary:copy(<<42>>, 200000),
        TagAtom = list_to_atom("dist_spawn_arg_" ++ integer_to_list(erlang:unique_integer([positive]))),
        Ref2 = erlang:spawn_request(N, erlang, apply, [
            fun(P, Tag, Bin) ->
                {priority, Prio} = process_info(self(), priority),
                P ! {frag_arg_ok, self(), Tag, byte_size(Bin), Prio},
                exit(frag_done)
            end,
            [Parent, TagAtom, BigBin]
        ], [link, monitor, {priority, high}]),
        Pid2 = receive {spawn_reply, Ref2, ok, P2} -> P2 after 10000 -> exit(no_reply2) end,
        FragOk = receive {frag_arg_ok, Pid2, TagAtom, Size, Prio2} -> {Size, Prio2}
                 after 10000 -> exit(no_frag_msg) end,
        Exit2 = receive {'EXIT', Pid2, R2} -> R2 after 10000 -> exit(no_exit2) end,
        Down2 = receive {'DOWN', Ref2, process, Pid2, D2} -> D2 after 10000 -> exit(no_down2) end,
        io:format("DIST_SPAWN_OPTS ~w~n", [{Summary1, BadReplies, FragOk, Exit2, Down2}]),
        io:format("DIST_MIXED_OK dist_spawn_opts~n")
    "#;
    let expected = emon_run(false, false, expression, "DIST_SPAWN_OPTS");
    assert_eq!(
        emon_run(false, true, expression, "DIST_SPAWN_OPTS"),
        expected
    );
}

/// Distribution handles carry a magic ref pointing directly at the `DistEntry` magic binary
/// (`erts_make_dhandle` / `erts_dhandle_to_dist_entry`), and `new_connection` /
/// `abort_pending_connection` resolve entries by node atom.
#[test]
fn dist_dhandle_magic_ref_and_atom_lookup_match_otp() {
    let _serial = serial_test();
    let expression = r#"
        erts_debug:set_internal_state(available_internal_state, true),
        N = dhandle_magic_diff@localhost,
        H = {C, R} = erts_internal:new_connection(N),
        {Addr, Refc, Empty} = erts_debug:get_internal_state({magic_ref, R}),
        H2 = {C2, R2} = erts_internal:new_connection(N),
        HDec = binary_to_term(term_to_binary(H)),
        {AddrDec, _, _} = erts_debug:get_internal_state({magic_ref, element(2, HDec)}),
        A = atomics:new(1, []),
        T = ets:new(t, []),
        Bad = fun(F) -> try F() of V -> {ok, V} catch error:Reason -> {error, Reason} end end,
        Res = {
            is_integer(C), is_reference(R), is_integer(Addr), Refc >= 1, Empty,
            C =:= C2, R =:= R2, HDec =:= H, Addr =:= AddrDec,
            Bad(fun() -> erts_internal:abort_pending_connection(N, {C, make_ref()}) end),
            Bad(fun() -> erts_internal:abort_pending_connection(N, {C, A}) end),
            Bad(fun() -> erts_internal:abort_pending_connection(N, {C, T}) end),
            Bad(fun() -> erts_internal:abort_pending_connection(other@localhost, H) end),
            Bad(fun() -> erts_internal:abort_pending_connection(node(), H) end),
            Bad(fun() -> erlang:dist_get_stat({C, A}) end),
            erts_internal:abort_pending_connection(N, HDec),
            net_kernel:dflag_unicode_io(self()),
            Bad(fun() -> net_kernel:dflag_unicode_io(not_a_pid) end)
        },
        io:format("DIST_DHANDLE_MAGIC ~w~n", [Res])
    "#;
    let marker = "DIST_DHANDLE_MAGIC";
    let expected = local_eval(false, true, expression, marker);
    assert_eq!(local_eval(true, true, expression, marker), expected);
}

/// Dist entry deletion follows the erts thread-progress + `node_tab_delete_delay` pipeline:
/// `erts_schedule_delete_dist_entry` -> `erts_schedule_thr_prgr_later_op` ->
/// `start_timer_delete_dist_entry` -> `prepare_try_delete_dist_entry` -> `try_delete_dist_entry`
/// (aborting & logging pending connections, reviving during delay, and erasing at `refc == -1`).
#[test]
fn dist_entry_thr_prgr_delayed_delete_matches_otp() {
    let _serial = serial_test();
    let expression = r#"
        erts_debug:set_internal_state(available_internal_state, true),
        Self = self(),
        OldLogger = erlang:system_flag(system_logger, Self),

        %% 1. Pending connection GC at delay=0: aborts pending connection (notifying monitors),
        %%    reports active GC to system_logger, and erases entry after thread progress.
        erts_debug:set_internal_state(node_tab_delayed_delete, 0),
        N1 = gc_pending_mon@localhost,
        {P1, P1Ref} = spawn_monitor(fun() ->
            {_, R1} = _H = erts_internal:new_connection(N1),
            Self ! {p1_ready, ref_to_list(R1)},
            receive release -> ok end
        end),
        R1Str = receive {p1_ready, S1} -> S1 end,
        MRef = erlang:monitor(process, {foo, N1}),
        P1 ! release,
        receive {'DOWN', P1Ref, process, P1, normal} -> ok end,
        erts_debug:set_internal_state(wait, thread_progress),
        Down = receive {'DOWN', MRef, process, {foo, N1}, Rsn} -> {down, Rsn}
               after 2000 -> timeout end,
        LogMsg = receive {log, error, Fmt, Args, _Md} ->
                     lists:flatten(io_lib:format(Fmt, Args))
                 after 2000 -> timeout end,
        erlang:system_flag(system_logger, OldLogger),
        {_, R1New} = H1New = erts_internal:new_connection(N1),
        true = erts_internal:abort_pending_connection(N1, H1New),

        %% 2. Revival during delay > 0 preserves the same DistEntry magic binary.
        erts_debug:set_internal_state(node_tab_delayed_delete, 5000),
        N2 = gc_revive_delay@localhost,
        {P2, P2Ref} = spawn_monitor(fun() ->
            {_, R2} = H2 = erts_internal:new_connection(N2),
            true = erts_internal:abort_pending_connection(N2, H2),
            Self ! {r2, ref_to_list(R2)},
            ok
        end),
        R2Str = receive {r2, S2} -> S2 end,
        receive {'DOWN', P2Ref, process, P2, normal} -> ok end,
        erts_debug:set_internal_state(wait, thread_progress),
        {_, R2Revived} = H2Revived = erts_internal:new_connection(N2),
        true = erts_internal:abort_pending_connection(N2, H2Revived),

        %% 3. Timer callback fires after delay > 0 and erases the unreferenced entry.
        erts_debug:set_internal_state(node_tab_delayed_delete, 100),
        N3 = gc_timer_expire@localhost,
        {P3, P3Ref} = spawn_monitor(fun() ->
            {_, R3} = H3 = erts_internal:new_connection(N3),
            true = erts_internal:abort_pending_connection(N3, H3),
            Self ! {r3, ref_to_list(R3)},
            ok
        end),
        R3Str = receive {r3, S3} -> S3 end,
        receive {'DOWN', P3Ref, process, P3, normal} -> ok end,
        erts_debug:set_internal_state(wait, thread_progress),
        timer:sleep(350),
        erts_debug:set_internal_state(wait, thread_progress),
        {_, R3After} = H3After = erts_internal:new_connection(N3),
        true = erts_internal:abort_pending_connection(N3, H3After),

        Res = {
            Down,
            LogMsg,
            ref_to_list(R1New) =/= R1Str,
            ref_to_list(R2Revived) =:= R2Str,
            ref_to_list(R3After) =/= R3Str
        },
        io:format("DIST_ENTRY_GC ~p~n", [Res])
    "#;
    let marker = "DIST_ENTRY_GC";
    let expected = local_eval(false, true, expression, marker);
    assert_eq!(local_eval(true, true, expression, marker), expected);
}

/// A binary in a message from an OTP node references the distribution input buffer when it is
/// over a quarter of it: the inet driver hands its input binary to erts_net_message
/// (inet_port_binary_data → driver_output_binary), erts_prepare_dist_ext keeps it as `binp`
/// and dec_term wraps the binary in it. The referenced sizes on an Arinsal receiver equal those
/// on an OTP receiver.
#[test]
fn dist_mixed_received_binary_references_input_buffer() {
    let _serial = serial_test();
    let client = concat!(
        "N=@N@, pong=net_adm:ping(N), Me=self(), ",
        "P=erpc:call(N,erlang,spawn,[fun() -> (fun Loop() -> receive {B,F} -> ",
        "F ! {sizes,[{byte_size(X),binary:referenced_byte_size(X)} || X <- B]}, Loop() end end)() end]), ",
        "Sizes=[begin P ! {[binary:copy(<<7>>,S) || S <- Ss],Me}, ",
        "receive {sizes,Sz} -> Sz after 10000 -> exit(no_sizes) end end ",
        "|| Ss <- [[300000],[65,1000,300000],[20000,20000],[2000000]]], ",
        "io:format(\"SIZES ~w~n\",[Sizes])"
    );
    let sizes = |output: &str| {
        output
            .lines()
            .find(|line| line.starts_with("SIZES "))
            .unwrap_or_else(|| panic!("no sizes in {output}"))
            .to_owned()
    };
    let id = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let cookie = format!("dm_cookie_{}_{id:04x}", std::process::id() % 100_000);
    let host = short_hostname();
    let arinsal = {
        let (_arinsal, node) = start_arinsal_server(&cookie, &host);
        sizes(&otp_eval(
            &cookie,
            &client.replace("@N@", &node_literal(&node)),
        ))
    };
    let otp = {
        let (_erl, node, cookie, _host) = start_erl();
        sizes(&otp_eval(
            &cookie,
            &client.replace("@N@", &node_literal(&node)),
        ))
    };
    assert_eq!(arinsal, otp);
}

/// `erlang:system_info(dist)` prints the links and monitors a connection holds
/// (dist.c distribution_info: print_monitor_info, print_link_info), on `erl` and on
/// Arinsal: the kind and shape of each "Remote..." line against the same OTP peer.
#[test]
fn dist_info_prints_connection_links_and_monitors_like_otp() {
    let _serial = serial_test();
    let (_erl, node, cookie, host) = start_erl();
    let n = node_literal(&node);
    let expression = format!(
        concat!(
            "N={n}, pong=net_adm:ping(N), Self=self(), ",
            "P=spawn(N, fun() -> receive stop -> ok end end), link(P), monitor(process, P), ",
            "monitor(process, {{rex, N}}), ",
            "W=spawn(N, fun() -> monitor(process, Self), Self ! watching, receive stop -> ok end end), ",
            "receive watching -> ok after 20000 -> exit(no_watch) end, ",
            "D=binary_to_list(erlang:system_info(dist)), ",
            "Ls=[L || L <- string:split(D, \"\\n\", all), lists:prefix(\"Remote\", L)], ",
            "K=lists:sort([hd(string:split(L, \":\")) ++ \"/\" ++ integer_to_list(length(string:lexemes(L, \" \"))) || L <- Ls]), ",
            "P ! stop, W ! stop, ",
            "io:format(\"DIST_MIXED_OK info ~s~n\", [lists:join(\",\", K)])"
        ),
        n = n
    );
    let otp_output = otp_eval(&cookie, &expression);
    let line = otp_output
        .lines()
        .find(|l| l.contains("DIST_MIXED_OK info"))
        .unwrap_or_else(|| panic!("{otp_output}"))
        .to_owned();
    assert!(line.contains("Remote link"), "{line}");
    let arinsal_output = arinsal_eval(&cookie, &host, &expression);
    assert!(
        arinsal_output.contains(&line),
        "erl: {line}\narinsal: {arinsal_output}"
    );
}

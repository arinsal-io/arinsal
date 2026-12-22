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
         busy_timeout/0, closing_port_timeout/0, string/0, non_main/0, abort/0,
         procs/0, process_dump/0, memory_in_transit/0, deep/0]).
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
procs() ->
    ok = file:write_file(os:getenv("ERL_CRASH_DUMP"), erlang:system_info(procs)),
    erlang:halt(0).
memory_in_transit() ->
    Msg = lists:seq(1, 100),
    P = spawn(fun() -> receive go -> ok end end),
    true = erlang:suspend_process(P),
    ok = file:write_file(os:getenv("ERL_CRASH_DUMP") ++ ".pid", pid_to_list(P)),
    %% With one scheduler, P cannot handle the signals and the messages before the dump: they
    %% stay in its outer queue. Behind the exit signal the monitor has to queue, too
    %% (docs/runtime/direct-signals.md).
    erlang:yield(),
    true = exit(P, normal),
    _ = erlang:monitor(process, P),
    [P ! Msg || _ <- lists:seq(1, 200)],
    erlang:halt("transit").
deep() ->
    Big = 1 bsl 100,
    Refc = binary:copy(<<"refc">>, 100),
    Sub = binary:part(Refc, 3, 10),
    Fun = fun() -> Big end,
    Terms = {tuple, [1, 2, 3], #{a => 1, b => <<"heap">>}, Refc, Sub, 3.25, Big, Fun,
             make_ref(), self(), "str"},
    persistent_term:put(deep_key, {pt, [1, 2]}),
    Self = self(),
    P = spawn(fun() -> put(dict_key, {dval, 1.5}), Self ! ready, deep_hold(Terms) end),
    receive ready -> ok end,
    P ! {msg, [x, y], 2.5},
    ok = file:write_file(os:getenv("ERL_CRASH_DUMP") ++ ".pid", pid_to_list(P)),
    erlang:halt("deep").
deep_hold(Terms) -> receive stop -> Terms end.
process_dump() ->
    Self = self(),
    Tracer = spawn(fun() -> receive {trace, _, call, _, Bin} -> Self ! {dump, Bin} end end),
    1 = erlang:trace(self(), true, [call, {tracer, Tracer}]),
    1 = erlang:trace_pattern({lists, reverse, 1}, [{'_', [], [{message, {process_dump}}]}],
                             [local]),
    [1] = lists:reverse([1]),
    receive {dump, Bin} -> ok = file:write_file(os:getenv("ERL_CRASH_DUMP"), Bin) end,
    erlang:halt(0).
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
        drop(fs::remove_dir_all(dir));
    }

    for function in ["flush_output", "no_flush"] {
        let dir = fixture();
        let expected = reference_eval(&dir, function);
        let actual = arinsal_boot(&dir, function, None);
        assert_output_matches(&expected, &actual, function);
        drop(fs::remove_dir_all(dir));
    }
}

#[test]
fn halt_counts_ports_already_flushing_like_otp_29() {
    let dir = fixture();
    let expected = reference_eval(&dir, "closing_port_timeout");
    let actual = arinsal_boot(&dir, "closing_port_timeout", None);
    drop(fs::remove_dir_all(dir));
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
    assert_crash_dump_matches(&expected_dump, &actual_dump);
    drop(fs::remove_dir_all(dir));
}

/// The sections erl_crash_dump.c writes that this runtime ports: the header, the scheduler
/// and run-queue blocks, `info`'s `=memory`, `process_info`'s `=proc` and `=port`, `db_info`,
/// `erts_print_bif_timer_info`, `distribution_info`, `loaded`, `erts_dump_fun_entries`,
/// `erts_deep_process_dump` (without `=proc_messages` and `=binary`, whose count depends on
/// what is in flight at the halt) and `dump_atoms`.
const PORTED_SECTIONS: &[&str] = &[
    "erl_crash_dump",
    "scheduler",
    "dirty_cpu_scheduler",
    "dirty_cpu_run_queue",
    "dirty_io_scheduler",
    "dirty_io_run_queue",
    "memory",
    "hash_table",
    "index_table",
    "allocated_areas",
    "proc",
    "port",
    "ets",
    "timer",
    "node",
    "no_distribution",
    "loaded_modules",
    "mod",
    "fun",
    "proc_dictionary",
    "proc_stack",
    "proc_heap",
    "persistent_terms",
    "literals",
    "atoms",
    "end",
];

fn dump_lines(dump: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(dump)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The ported section tags in file order, one entry per section.
fn ported_section_order(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter_map(|line| line.strip_prefix('='))
        .map(|tag| tag.split(':').next().unwrap_or(tag).to_owned())
        .filter(|tag| PORTED_SECTIONS.contains(&tag.as_str()))
        .collect()
}

/// The distinct key sequences of the `=<tag>` sections: the text before `": "` of every line
/// that is not a stack-trace address line.
fn section_keys(lines: &[String], tag: &str) -> std::collections::BTreeSet<Vec<String>> {
    let mut sections = std::collections::BTreeSet::new();
    let mut current: Option<Vec<String>> = None;
    for line in lines {
        if let Some(rest) = line.strip_prefix('=') {
            if let Some(keys) = current.take() {
                sections.insert(keys);
            }
            if rest.split(':').next() == Some(tag) {
                current = Some(Vec::new());
            }
        } else if let Some(keys) = current.as_mut()
            && !line.starts_with("0x")
        {
            keys.push(
                line.split(": ")
                    .next()
                    .unwrap()
                    .trim_end_matches(':')
                    .to_owned(),
            );
        }
    }
    if let Some(keys) = current {
        sections.insert(keys);
    }
    sections
}

/// `=mod:<name>` sections with their attribute and compilation info lines.
fn module_attributes(lines: &[String]) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut modules = std::collections::BTreeMap::new();
    let mut current: Option<String> = None;
    for line in lines {
        if let Some(name) = line.strip_prefix("=mod:") {
            current = Some(name.to_owned());
            modules.insert(name.to_owned(), Vec::new());
        } else if line.starts_with('=') {
            current = None;
        } else if let Some(name) = &current
            && (line.contains(" attributes: ") || line.contains(" compilation info: "))
        {
            modules.get_mut(name).unwrap().push(line.clone());
        }
    }
    modules
}

fn atom_section(lines: &[String]) -> (usize, usize) {
    let header = lines
        .iter()
        .find_map(|line| line.strip_prefix("Atoms: "))
        .expect("Atoms header")
        .parse()
        .unwrap();
    let start = lines.iter().position(|line| line == "=atoms").unwrap() + 1;
    let end = lines.iter().position(|line| line == "=end").unwrap();
    (header, end - start)
}

fn assert_crash_dump_matches(expected: &[u8], actual: &[u8]) {
    let (expected, actual) = (dump_lines(expected), dump_lines(actual));
    assert_eq!(
        ported_section_order(&actual),
        ported_section_order(&expected),
        "section order"
    );
    // erl_crash_dump_v's header: `=erl_crash_dump:0.5`, ctime, then the keyed lines.
    let keys = |lines: &[String]| {
        lines[2..7]
            .iter()
            .map(|line| line.split(": ").next().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(&actual), keys(&expected), "header lines");
    assert_eq!(actual[2], expected[2], "slogan");
    assert_eq!(actual[4], expected[4], "taints");
    assert!(actual[6].starts_with("Calling Thread: scheduler:"));
    // erts_print_scheduler_info / erts_print_run_queue_info: the same lines in every block.
    for tag in [
        "scheduler",
        "dirty_cpu_scheduler",
        "dirty_cpu_run_queue",
        "dirty_io_scheduler",
        "dirty_io_run_queue",
        "hash_table",
        "index_table",
        "allocated_areas",
        "proc",
        "port",
        "ets",
        "timer",
        "fun",
    ] {
        assert_eq!(
            section_keys(&actual, tag),
            section_keys(&expected, tag),
            "={tag} lines"
        );
    }
    // The same .beam files: loaded() prints their attribute and compile chunks verbatim.
    assert_eq!(
        module_attributes(&actual),
        module_attributes(&expected),
        "loaded modules"
    );
    // dump_atoms writes every atom of the table that the header counts.
    let (count, listed) = atom_section(&actual);
    assert_eq!(count, listed, "atoms listed");
    let (count, listed) = atom_section(&expected);
    assert_eq!(count, listed, "OTP atoms listed");
}

/// The distinct key sequences of the `=proc` sections of a `print_process_info` report
/// outside a crash dump: the keyed lines, without the stack lines between `Stack dump:` and
/// `Internal State:`.
fn proc_report_keys(lines: &[String]) -> std::collections::BTreeSet<Vec<String>> {
    let mut kept = Vec::new();
    let mut in_stack = false;
    for line in lines {
        if line == "Stack dump:" {
            in_stack = true;
            kept.push(line.clone());
        } else if line.starts_with("Internal State: ") || line.starts_with('=') {
            in_stack = false;
            kept.push(line.clone());
        } else if !in_stack {
            kept.push(line.clone());
        }
    }
    section_keys(&kept, "proc")
}

/// `erlang:system_info(procs)` (break.c process_info) and the `{process_dump}` match-spec
/// action (print_process_info of the caller) write the same report lines as OTP 29.
#[test]
fn procs_report_and_process_dump_match_otp_29() {
    for function in ["procs", "process_dump"] {
        let dir = fixture();
        let out = dir.join(format!("{function}.txt"));
        let expected = reference_eval_with_dump(&dir, function, &out);
        assert_eq!(expected.status.code(), Some(0), "OTP {function}");
        let expected_text = dump_lines(&fs::read(&out).unwrap());
        fs::remove_file(&out).unwrap();
        let actual = arinsal_boot(&dir, function, Some(&out));
        assert_eq!(actual.status.code(), Some(0), "{function}: {actual:?}");
        let actual_text = dump_lines(&fs::read(&out).unwrap());
        assert!(expected_text[0].starts_with("=proc:<0."), "{function}");
        assert_eq!(
            proc_report_keys(&actual_text),
            proc_report_keys(&expected_text),
            "{function} =proc lines"
        );
        if function == "procs" {
            assert_eq!(
                section_keys(&actual_text, "port"),
                section_keys(&expected_text, "port"),
                "procs =port lines"
            );
        }
        drop(fs::remove_dir_all(dir));
    }
}

/// The `=proc` lines of the process whose pid the fixture wrote to `<dump>.pid`.
fn dumped_proc(dump: &std::path::Path) -> Vec<String> {
    let pid = fs::read_to_string(dump.with_extension("dump.pid")).unwrap();
    let tag = format!("=proc:{pid}");
    dump_lines(&fs::read(dump).unwrap())
        .into_iter()
        .skip_while(|line| *line != tag)
        .skip(1)
        .take_while(|line| !line.starts_with('='))
        .collect()
}

/// break.c print_process_info prints `erts_process_memory(p, !0)`: a crash dump counts the
/// exit and monitor signals and the messages still in transit to a process (erts_proc_sig_fetch, then
/// erts_proc_sig_signal_size over ERTS_FOREACH_SIG_PRIVQS), to the byte as OTP 29, plus the
/// process structure's words for in-place map updates (docs/runtime/maps-in-place-update.md).
#[test]
fn crash_dump_memory_counts_signals_in_transit_like_otp_29() {
    let dir = fixture();
    let dump = dir.join("erl_crash.dump");
    let run = |program: &str| {
        let mut command = arinsal_difftest::child::timeout();
        command
            .args(["30", program, "+S", "1", "-noshell", "-pa"])
            .arg(&dir)
            .args(["-eval", "halt_fixture:memory_in_transit()."])
            .env("ERL_CRASH_DUMP", &dump)
            .current_dir(&dir);
        command.output().expect("run under timeout")
    };
    let memory = |lines: &[String]| {
        lines
            .iter()
            .find(|line| line.starts_with("Memory: "))
            .cloned()
            .expect("Memory line")
    };
    let expected = run(&otp_tool("erl"));
    assert_eq!(expected.status.code(), Some(1), "OTP: {expected:?}");
    let otp = memory(&dumped_proc(&dump));
    let otp: usize = otp["Memory: ".len()..].parse().expect("OTP memory");
    let map_words = std::mem::size_of::<u64>()
        + std::mem::size_of::<[arinsal_term::erl_process_h::LinearMapSite; 2]>();
    let expected = format!("Memory: {}", otp + map_words);
    fs::remove_file(&dump).unwrap();
    let actual = run(env!("CARGO_BIN_EXE_arinsal"));
    assert_eq!(actual.status.code(), Some(1), "{actual:?}");
    assert_eq!(memory(&dumped_proc(&dump)), expected);
    drop(fs::remove_dir_all(dir));
}

/// A dump line with its addresses (runs of eight or more upper-case hex digits, `%p`'s `0x` +
/// 16 digits, and the `0x%X` of a return address or catch, whose low 32 bits can have fewer
/// digits) replaced by `@`, and the base64 of an `E` (external format) object cut: references
/// and funs encode node-local numbers.
fn deep_shape(line: &str) -> String {
    let upper_hex = |b: &u8| b.is_ascii_digit() || (b'A'..=b'F').contains(b);
    let bytes = line.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"0x")
            && bytes.len() >= i + 18
            && bytes[i + 2..i + 18]
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            out.push('@');
            i += 18;
            continue;
        }
        if bytes[i..].starts_with(b"0x") {
            let digits = bytes[i + 2..].iter().take_while(|b| upper_hex(b)).count();
            if digits > 0 {
                out.push_str("0x@");
                i += 2 + digits;
                continue;
            }
        }
        let run = bytes[i..]
            .iter()
            .take_while(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(*b))
            .count();
        if run >= 8 {
            out.push('@');
            i += run;
        } else if run > 0 {
            out.push_str(&line[i..i + run]);
            i += run;
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    match out.strip_prefix("@:E") {
        Some(rest) => format!("@:E{}", rest.split(':').next().unwrap_or_default()),
        None => out,
    }
}

/// The lines of the section `=<tag>` (whole tag line given), up to the next section.
fn section_body<'a>(lines: &'a [String], tag_line: &str) -> Vec<&'a String> {
    lines
        .iter()
        .skip_while(|line| *line != tag_line)
        .skip(1)
        .take_while(|line| !line.starts_with('='))
        .collect()
}

/// erl_process_dump.c erts_deep_process_dump: the `=proc_messages`, `=proc_dictionary`,
/// `=proc_stack` and `=proc_heap` sections of a process holding a tuple, a list, a map, a refc
/// binary and a sub-binary of it, a float, a bignum, a fun, a reference and a pid, with a
/// message queued and a dictionary entry; then `=persistent_terms`, `=literals` and the
/// `=binary` sections, line for line as OTP 29 up to addresses.
#[test]
fn crash_dump_deep_process_dump_matches_otp_29() {
    let dir = fixture();
    let dump = dir.join("erl_crash.dump");
    let expected = reference_eval_with_dump(&dir, "deep", &dump);
    assert_eq!(expected.status.code(), Some(1), "OTP: {expected:?}");
    let expected_pid = fs::read_to_string(dump.with_extension("dump.pid")).unwrap();
    let expected_lines = dump_lines(&fs::read(&dump).unwrap());
    fs::remove_file(&dump).unwrap();
    let actual = arinsal_boot(&dir, "deep", Some(&dump));
    assert_eq!(actual.status.code(), Some(1), "{actual:?}");
    let actual_pid = fs::read_to_string(dump.with_extension("dump.pid")).unwrap();
    let actual_lines = dump_lines(&fs::read(&dump).unwrap());
    drop(fs::remove_dir_all(dir));

    // The four sections of the fixture process, in order, with the same lines.
    let proc_sections = |lines: &[String], pid: &str| {
        let mut sections = Vec::new();
        for tag in [
            "proc_messages",
            "proc_dictionary",
            "proc_stack",
            "proc_heap",
        ] {
            let tag_line = format!("={tag}:{pid}");
            if lines.contains(&tag_line) {
                let body = section_body(lines, &tag_line);
                sections.push((tag, body.iter().map(|l| deep_shape(l)).collect::<Vec<_>>()));
            }
        }
        sections
    };
    let expected_sections = proc_sections(&expected_lines, &expected_pid);
    assert_eq!(expected_sections.len(), 4, "OTP fixture sections");
    assert_eq!(
        proc_sections(&actual_lines, &actual_pid),
        expected_sections,
        "fixture process sections"
    );

    // The deep sections in the order erts writes them, consecutive repeats folded.
    let deep_order = |lines: &[String]| {
        let mut order: Vec<String> = Vec::new();
        for tag in lines.iter().filter_map(|line| line.strip_prefix('=')) {
            let tag = tag.split(':').next().unwrap_or(tag);
            let deep = tag.starts_with("proc_")
                || ["persistent_terms", "literals", "binary", "atoms"].contains(&tag);
            if deep && order.last().is_none_or(|last| last != tag) {
                order.push(tag.to_owned());
            }
        }
        order
            .into_iter()
            .skip_while(|tag| tag != "persistent_terms")
            .collect::<Vec<_>>()
    };
    assert_eq!(
        deep_order(&actual_lines),
        deep_order(&expected_lines),
        "persistent_terms, literals, binary, atoms order"
    );

    // Every persistent term, as `Key|Value` element lines, in any order (areas are sorted by
    // address).
    let persistent = |lines: &[String]| {
        let mut body: Vec<String> = section_body(lines, "=persistent_terms")
            .iter()
            .map(|l| deep_shape(l))
            .collect();
        body.sort();
        body
    };
    assert_eq!(
        persistent(&actual_lines),
        persistent(&expected_lines),
        "=persistent_terms"
    );
    assert!(persistent(&actual_lines).contains(&"A8:deep_key|H@".to_owned()));

    // The persistent term's area is dumped among the literals.
    for lines in [&expected_lines, &actual_lines] {
        let literals: Vec<String> = section_body(lines, "=literals")
            .iter()
            .map(|l| deep_shape(l))
            .collect();
        for line in [
            "@:t2:A8:deep_key,H@",
            "@:t2:A2:pt,H@",
            "@:lI1|H@",
            "@:lI2|N",
        ] {
            assert!(literals.contains(&line.to_owned()), "=literals {line}");
        }
    }

    // The refc binary of the fixture: `Yc<Binary>:0:190` on its heap, its bytes in the
    // `=binary:<Binary>` section.
    let refc_binary = |lines: &[String], pid: &str| {
        let heap = section_body(lines, &format!("=proc_heap:{pid}"));
        let binary = heap
            .iter()
            .find_map(|line| {
                let (_, rest) = line.split_once(":Yc")?;
                rest.strip_suffix(":0:190").map(str::to_owned)
            })
            .expect("Yc line of the refc binary");
        section_body(lines, &format!("=binary:{binary}"))
            .into_iter()
            .cloned()
            .collect::<Vec<_>>()
    };
    let expected_binary = refc_binary(&expected_lines, &expected_pid);
    assert_eq!(expected_binary.len(), 1);
    assert!(expected_binary[0].starts_with("190:cmVmY3"));
    assert_eq!(
        refc_binary(&actual_lines, &actual_pid),
        expected_binary,
        "=binary"
    );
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
    drop(fs::remove_dir_all(dir));
}

/// The `=allocator:<tag>` blocks of a crash dump in file order, each with the key of every
/// line (the text before `": "`).
fn allocator_blocks(lines: &[String]) -> Vec<(String, Vec<String>)> {
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();
    let mut inside = false;
    for line in lines {
        if let Some(rest) = line.strip_prefix('=') {
            inside = rest.starts_with("allocator:");
            if inside {
                blocks.push((rest.to_owned(), Vec::new()));
            }
        } else if inside {
            let key = line.split(": ").next().unwrap().to_owned();
            blocks.last_mut().unwrap().1.push(key);
        }
    }
    blocks
}

/// erl_alloc.c erts_allocator_info: the same `=allocator:` blocks in the same order, each
/// with the lines `erts_alcu_info`, `erts_mseg_info`, `erts_mmap_info` and
/// `erts_alcu_au_info_options` print.
#[test]
fn crash_dump_allocator_blocks_match_otp_29() {
    let dir = fixture();
    let dump_path = dir.join("erl_crash.dump");
    reference_eval_with_dump(&dir, "string", &dump_path);
    let expected = dump_lines(&fs::read(&dump_path).unwrap());
    fs::remove_file(&dump_path).unwrap();
    arinsal_boot(&dir, "string", Some(&dump_path));
    let actual = dump_lines(&fs::read(&dump_path).unwrap());
    let (expected, actual) = (allocator_blocks(&expected), allocator_blocks(&actual));
    let tags = |blocks: &[(String, Vec<String>)]| {
        blocks
            .iter()
            .map(|(tag, _)| tag.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(tags(&actual), tags(&expected), "=allocator: blocks");
    for ((tag, actual), (_, expected)) in actual.iter().zip(&expected) {
        assert_eq!(actual, expected, "{tag}");
    }
    drop(fs::remove_dir_all(dir));
}

//! Public `prim_tty` API checks against OTP 29.1.1.

use arinsal_difftest::child::{ChildExt as _, CommandExt as _};
use std::fs;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arinsal_etf::{OwnedTerm, decode};

static STDIO: Mutex<()> = Mutex::new(());

fn stdio() -> std::sync::MutexGuard<'static, ()> {
    STDIO.lock().unwrap_or_else(|poison| poison.into_inner())
}
static NEXT: AtomicU64 = AtomicU64::new(1);

const SOURCE: &str = r#"
-module(tty_diff).
-export([pipes/0, window/0, init_raw/0, init_cooked/0, init_disabled/0,
         write_ok/0, write_big/0, select_read/0, chars/0, termcap/0,
         bad/0, closed/0, plain_bifs/0]).
plain_bifs() ->
    F = fun(M, Fun, Args) -> apply(M, Fun, Args) end,
    [a, b] = F(erlang, '++', [[a], [b]]),
    "abc" = F(erlang, atom_to_list, [abc]),
    abc = F(erlang, list_to_atom, ["abc"]),
    [a, b] = [a] ++ [b],
    ok.
pipes() ->
    ok = prim_tty:load(),
    {prim_tty:isatty(stdin), prim_tty:isatty(stdout), prim_tty:isatty(stderr)}.
window() ->
    ok = prim_tty:load(),
    register(tty_parent, self()),
    State = prim_tty:init(#{input => disabled, output => raw}),
    prim_tty:window_size(State).
init_raw() ->
    ok = prim_tty:load(),
    register(tty_parent, self()),
    try prim_tty:init(#{input => raw, output => raw}) of
        State -> {ok, prim_tty:unicode(State), prim_tty:output_mode(State)}
    catch error:Reason -> {error, Reason}
    end.
init_cooked() ->
    ok = prim_tty:load(),
    register(tty_parent, self()),
    State = prim_tty:init(#{input => cooked, output => raw}),
    {ok, prim_tty:unicode(State), prim_tty:output_mode(State),
     maps:get(read, prim_tty:handles(State)) =/= undefined}.
init_disabled() ->
    ok = prim_tty:load(),
    register(tty_parent, self()),
    State = prim_tty:init(#{input => disabled, output => raw}),
    {ok, prim_tty:unicode(State), prim_tty:output_mode(State),
     maps:get(read, prim_tty:handles(State)) =:= undefined}.
write_ok() ->
    ok = prim_tty:load(),
    register(tty_parent, self()),
    State = prim_tty:init(#{input => disabled, output => raw}),
    write_complete(State, [<<"a">>, 10, <<"b\n">>]).
write_big() ->
    ok = prim_tty:load(),
    register(tty_parent, self()),
    State = prim_tty:init(#{input => disabled, output => raw}),
    write_complete(State, [binary:copy(<<16#5a>>, 131072)]).
write_complete(State, Chars) ->
    #{write := WriterRef} = prim_tty:handles(State),
    {ok, _MonitorRef} = prim_tty:write(State, Chars, self()),
    receive
        {WriterRef, ok} -> ok
    after 10000 -> timeout
    end.
select_read() ->
    ok = prim_tty:load(),
    register(tty_parent, self()),
    State = prim_tty:init(#{input => cooked, output => raw}),
    #{read := ReaderRef} = prim_tty:handles(State),
    ok = prim_tty:read(State),
    receive
        {ReaderRef, {data, Bin}} -> {ok, Bin}
    after 3000 -> timeout
    end.
chars() ->
    ok = prim_tty:load(),
    register(tty_parent, self()),
    State = prim_tty:init(#{input => disabled, output => raw}),
    {prim_tty:sizeof_wchar(),
     [prim_tty:wcswidth(Text) || Text <- [<<"A">>, <<"\n">>, <<16#1F600:32/native>>]],
     prim_tty:unicode(State)}.
termcap() ->
    ok = prim_tty:load(),
    register(tty_parent, self()),
    _State = prim_tty:init(#{input => disabled, output => raw}),
    Nums = [prim_tty:tigetnum(C) || C <- ["co", "li", "zz"]],
    Flags = [prim_tty:tigetflag(C) || C <- ["am", "xn", "zz"]],
    Strs = [prim_tty:tigetstr(C) || C <- ["clear", "cup"]],
    Puts = prim_tty:tputs("\e[H", []),
    Info = prim_tty:tinfo(),
    {Nums, Flags, Strs, Puts, Info}.
bad() ->
    {try prim_tty:isatty(other) catch error:R1 -> {error, R1} end,
     try prim_tty:wcswidth(not_binary) catch error:R2 -> {error, R2} end,
     try prim_tty:tty_is_open(x, stdin) catch error:R3 -> {error, R3} end}.
closed() ->
    ok = prim_tty:load(),
    register(tty_parent, self()),
    State = prim_tty:init(#{input => cooked, output => raw}),
    #{read := ReaderRef} = prim_tty:handles(State),
    ok = prim_tty:read(State),
    receive
        {ReaderRef, eof} -> eof
    after 3000 -> timeout
    end.
"#;

fn beam() -> &'static [u8] {
    static BEAM: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    BEAM.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "arinsal-tty-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("tty_diff.erl");
        fs::write(&source, SOURCE).unwrap();
        let output = arinsal_difftest::child::timeout()
            .arg("30")
            .arg("erlc")
            .arg("-o")
            .arg(&dir)
            .arg(&source)
            .output_polled()
            .unwrap();
        assert!(
            output.status.success(),
            "erlc: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        fs::read(dir.join("tty_diff.beam")).unwrap()
    })
}

fn scheduled(function: &str) -> OwnedTerm {
    // erlc runs before the node boots: the node ignores SIGCHLD (erts sys.c).
    let beam = beam();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, beam).unwrap();
    vm.eval_scheduled("tty_diff", function, &[], 1)
        .unwrap_or_else(|error| panic!("{function}: {error}"))
        .term
}

struct SavedFd {
    fd: RawFd,
    saved: RawFd,
}

impl Drop for SavedFd {
    fn drop(&mut self) {
        // SAFETY: both descriptors were created by dup/dup2 in redirect and stay open until here.
        unsafe {
            libc::dup2(self.saved, self.fd);
            libc::close(self.saved);
        }
    }
}

fn redirect(fd: RawFd, onto: RawFd) -> SavedFd {
    // SAFETY: fd is a standard stream kept open by the test process.
    let saved = unsafe { libc::dup(fd) };
    assert!(saved >= 0);
    // SAFETY: onto is a live pipe end and fd is the saved standard stream.
    similar_asserts::assert_eq!(unsafe { libc::dup2(onto, fd) }, fd);
    SavedFd { fd, saved }
}

fn pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [-1; 2];
    // SAFETY: pipe writes two new descriptors into fds on success.
    similar_asserts::assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: both values are fresh descriptors from the successful pipe call.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

fn set_nonblock(fd: RawFd) {
    // SAFETY: fd is a pipe end still owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(flags >= 0);
    similar_asserts::assert_eq!(
        // SAFETY: the same descriptor stays open and the flag word is from F_GETFL.
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0
    );
}

fn temp_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "arinsal-tty-out-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn erl_term(stdin: &[u8], body: &str) -> OwnedTerm {
    let path = temp_path();
    let eval = format!(
        "R = ({body}), ok = file:write_file(\"{}\", term_to_binary(R)), halt().",
        path.display()
    );
    let mut child = arinsal_difftest::child::timeout()
        .args(["30", "erl", "-noshell", "-noinput", "-eval", &eval])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_reaped()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output_polled().unwrap();
    let bytes = fs::read(&path).unwrap_or_default();
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file("erl_crash.dump");
    assert!(
        output.status.success(),
        "erl failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    decode(&bytes).unwrap()
}

fn erl_stdout(stdin: &[u8], body: &str) -> Vec<u8> {
    let mut child = arinsal_difftest::child::timeout()
        .args(["30", "erl", "-noshell", "-noinput", "-eval", body])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_reaped()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output_polled().unwrap();
    let _ = fs::remove_file("erl_crash.dump");
    assert!(
        output.status.success(),
        "erl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// Drains the pipe while the writer runs. `tty_write_nif` returns only after the
/// last byte is written, so an empty pipe after `writer_returned` is the end of
/// the output; no deadline, which would also have to cover the node boot.
fn read_while_writing(fd: RawFd, writer_returned: &AtomicBool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        // Loaded before the read: an empty pipe seen afterwards is final.
        let returned = writer_returned.load(Ordering::Acquire);
        // SAFETY: buf is writable and fd is the pipe read end kept open by the caller.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            out.extend_from_slice(&buf[..n as usize]);
        } else if n == 0 {
            return out;
        } else {
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::WouldBlock if returned => return out,
                std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(1)),
                std::io::ErrorKind::Interrupted => {}
                _ => panic!("{err}"),
            }
        }
    }
}

fn read_available(fd: RawFd, exact: usize) -> Vec<u8> {
    let start = Instant::now();
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    while out.len() < exact {
        if start.elapsed() > Duration::from_secs(8) {
            panic!("read {} of {exact} bytes", out.len());
        }
        let want = exact - out.len();
        // SAFETY: buf is writable and fd is the pipe read end kept open by the caller.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len().min(want)) };
        if n > 0 {
            out.extend_from_slice(&buf[..n as usize]);
        } else if n == 0 {
            break;
        } else {
            let err = std::io::Error::last_os_error();
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            panic!("{err}");
        }
    }
    out
}

/// `++`, `atom_to_list/1` and `list_to_atom/1` are plain BIFs in erts.
#[test]
fn plain_bifs_run_on_the_scheduler() {
    let _lock = stdio();
    let expected = erl_term(
        &[],
        "begin F = fun(M, Fun, Args) -> apply(M, Fun, Args) end, [a, b] = F(erlang, '++', [[a], [b]]), \"abc\" = F(erlang, atom_to_list, [abc]), abc = F(erlang, list_to_atom, [\"abc\"]), [a, b] = [a] ++ [b], ok end",
    );
    beam();
    drop(crate::common::node());
    let result = scheduled("plain_bifs");
    similar_asserts::assert_eq!(result, expected);
}

#[test]
fn isatty_on_pipes_matches_erl() {
    let _lock = stdio();
    let path = temp_path();
    let eval = format!(
        "R = begin ok = prim_tty:load(), {{prim_tty:isatty(stdin), prim_tty:isatty(stdout), prim_tty:isatty(stderr)}} end, ok = file:write_file(\"{}\", term_to_binary(R)), halt().",
        path.display()
    );
    let output = arinsal_difftest::child::timeout()
        .args(["30", "erl", "-noshell", "-noinput", "-eval", &eval])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output_polled()
        .unwrap();
    let _ = fs::remove_file("erl_crash.dump");
    assert!(
        output.status.success(),
        "isatty erl: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = decode(&fs::read(&path).unwrap()).unwrap();
    let _ = fs::remove_file(&path);
    let (in_r, _in_w) = pipe();
    let (_out_r, out_w) = pipe();
    let (_err_r, err_w) = pipe();
    let actual = {
        let _a = redirect(0, in_r.as_raw_fd());
        let _b = redirect(1, out_w.as_raw_fd());
        let _c = redirect(2, err_w.as_raw_fd());
        scheduled("pipes")
    };
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn window_size_error_on_non_tty_matches_erl() {
    let _lock = stdio();
    let expected = erl_term(
        &[],
        "begin ok = prim_tty:load(), register(tty_parent, self()), S = prim_tty:init(#{input => disabled, output => raw}), prim_tty:window_size(S) end",
    );
    let (_read, write) = pipe();
    let actual = {
        let _saved = redirect(1, write.as_raw_fd());
        scheduled("window")
    };
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn tty_init_raw_on_pipe_matches_erts() {
    let _lock = stdio();
    let expected = erl_term(
        &[],
        "begin ok = prim_tty:load(), register(tty_parent, self()), try S = prim_tty:init(#{input => raw, output => raw}), {ok, prim_tty:unicode(S), prim_tty:output_mode(S)} catch error:Reason -> {error, Reason} end end",
    );
    let (_read, write) = pipe();
    let actual = {
        let _saved = redirect(1, write.as_raw_fd());
        scheduled("init_raw")
    };
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn tty_init_cooked_on_pipe_matches_erts() {
    let _lock = stdio();
    let expected = erl_term(
        &[],
        "begin ok = prim_tty:load(), register(tty_parent, self()), S = prim_tty:init(#{input => cooked, output => raw}), {ok, prim_tty:unicode(S), prim_tty:output_mode(S), maps:get(read, prim_tty:handles(S)) =/= undefined} end",
    );
    let (_read, write) = pipe();
    let actual = {
        let _saved = redirect(1, write.as_raw_fd());
        scheduled("init_cooked")
    };
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn tty_init_disabled_on_pipe_matches_erts() {
    let _lock = stdio();
    let expected = erl_term(
        &[],
        "begin ok = prim_tty:load(), register(tty_parent, self()), S = prim_tty:init(#{input => disabled, output => raw}), {ok, prim_tty:unicode(S), prim_tty:output_mode(S), maps:get(read, prim_tty:handles(S)) =:= undefined} end",
    );
    let (_read, write) = pipe();
    let actual = {
        let _saved = redirect(1, write.as_raw_fd());
        scheduled("init_disabled")
    };
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn write_iodata_to_a_pipe_matches_erl_bytes() {
    let _lock = stdio();
    let expected_bytes = erl_stdout(
        &[],
        "ok = prim_tty:load(), register(tty_parent, self()), S = prim_tty:init(#{input => disabled, output => raw}), #{write := WriterRef} = prim_tty:handles(S), {ok, _} = prim_tty:write(S, [<<\"a\">>, 10, <<\"b\\n\">>], self()), receive {WriterRef, ok} -> ok after 10000 -> timeout end, halt().",
    );
    let (read, write) = pipe();
    set_nonblock(read.as_raw_fd());
    let actual = {
        let _saved = redirect(1, write.as_raw_fd());
        scheduled("write_ok")
    };
    let got = read_available(read.as_raw_fd(), expected_bytes.len());
    similar_asserts::assert_eq!(actual, atom("ok"));
    similar_asserts::assert_eq!(got, expected_bytes);
}

#[test]
fn write_finishes_after_partial_nonblocking_pipe() {
    let _lock = stdio();
    let (read, write) = pipe();
    set_nonblock(read.as_raw_fd());
    set_nonblock(write.as_raw_fd());
    let expected = erl_stdout(
        &[],
        "ok = prim_tty:load(), register(tty_parent, self()), S = prim_tty:init(#{input => disabled, output => raw}), #{write := WriterRef} = prim_tty:handles(S), {ok, _} = prim_tty:write(S, [binary:copy(<<16#5a>>, 131072)], self()), receive {WriterRef, ok} -> ok after 10000 -> timeout end, halt().",
    );
    let read_fd = read.as_raw_fd();
    let returned = Arc::new(AtomicBool::new(false));
    let writer_returned = Arc::clone(&returned);
    let reader = std::thread::spawn(move || read_while_writing(read_fd, &writer_returned));
    let actual = {
        let _saved = redirect(1, write.as_raw_fd());
        scheduled("write_big")
    };
    returned.store(true, Ordering::Release);
    let got = reader.join().unwrap();
    similar_asserts::assert_eq!(actual, atom("ok"));
    similar_asserts::assert_eq!(got, expected);
}

#[test]
fn select_and_read_from_a_pipe_deliver_message_and_data() {
    let _lock = stdio();
    let expected = erl_term(
        b"hello",
        "begin ok = prim_tty:load(), register(tty_parent, self()), S = prim_tty:init(#{input => cooked, output => raw}), #{read := ReaderRef} = prim_tty:handles(S), ok = prim_tty:read(S), receive {ReaderRef, {data, Bin}} -> {ok, Bin} after 3000 -> timeout end end",
    );
    let (read, write) = pipe();
    similar_asserts::assert_eq!(
        // SAFETY: the write end is open and the five bytes remain borrowed for the call.
        unsafe { libc::write(write.as_raw_fd(), b"hello".as_ptr().cast(), 5) },
        5
    );
    let actual = {
        let _saved = redirect(0, read.as_raw_fd());
        scheduled("select_read")
    };
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn read_on_closed_pipe_matches_public_eof() {
    let _lock = stdio();
    let expected = erl_term(
        &[],
        "begin ok = prim_tty:load(), register(tty_parent, self()), S = prim_tty:init(#{input => cooked, output => raw}), #{read := ReaderRef} = prim_tty:handles(S), ok = prim_tty:read(S), receive {ReaderRef, eof} -> eof after 3000 -> timeout end end",
    );
    let (read, write) = pipe();
    drop(write);
    let actual = {
        let _saved = redirect(0, read.as_raw_fd());
        scheduled("closed")
    };
    similar_asserts::assert_eq!(actual, expected);
}

#[test]
fn public_width_and_badarg_match_erl() {
    let _lock = stdio();
    let chars = erl_term(
        &[],
        "begin ok = prim_tty:load(), register(tty_parent, self()), S = prim_tty:init(#{input => disabled, output => raw}), {prim_tty:sizeof_wchar(), [prim_tty:wcswidth(Text) || Text <- [<<\"A\">>, <<\"\\n\">>, <<16#1F600:32/native>>]], prim_tty:unicode(S)} end",
    );
    let bad = erl_term(
        &[],
        "begin ok = prim_tty:load(), {try prim_tty:isatty(other) catch error:Reason -> {error, Reason} end, try prim_tty:wcswidth(not_binary) catch error:Reason -> {error, Reason} end, try prim_tty:tty_is_open(x, stdin) catch error:Reason -> {error, Reason} end} end",
    );
    similar_asserts::assert_eq!(scheduled("chars"), chars);
    similar_asserts::assert_eq!(scheduled("bad"), bad);
}

#[test]
fn termcap_wrappers_match_erl() {
    let _lock = stdio();
    let term = "xterm-256color";
    let path = temp_path();
    let eval = format!(
        "R = begin ok = prim_tty:load(), register(tty_parent, self()), _ = prim_tty:init(#{{input => disabled, output => raw}}), Nums = [prim_tty:tigetnum(C) || C <- [\"co\",\"li\",\"zz\"]], Flags = [prim_tty:tigetflag(C) || C <- [\"am\",\"xn\",\"zz\"]], Strs = [prim_tty:tigetstr(C) || C <- [\"clear\",\"cup\"]], Puts = prim_tty:tputs(\"\\e[H\", []), Info = prim_tty:tinfo(), {{Nums, Flags, Strs, Puts, Info}} end, ok = file:write_file(\"{}\", term_to_binary(R)), halt().",
        path.display()
    );
    let output = arinsal_difftest::child::timeout()
        .args(["30", "erl", "-noshell", "-noinput", "-eval", &eval])
        .env("TERM", term)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output_polled()
        .unwrap();
    let _ = fs::remove_file("erl_crash.dump");
    assert!(
        output.status.success(),
        "termcap erl: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = decode(&fs::read(&path).unwrap()).unwrap();
    let _ = fs::remove_file(&path);
    // SAFETY: this test holds STDIO and is the only one publishing TERM.
    unsafe { std::env::set_var("TERM", term) };
    let actual = scheduled("termcap");
    similar_asserts::assert_eq!(normalize(&actual), normalize(&expected));
}

fn normalize(term: &OwnedTerm) -> OwnedTerm {
    match term {
        OwnedTerm::Map(pairs) => {
            let mut pairs: Vec<_> = pairs
                .iter()
                .map(|(key, value)| (normalize(key), normalize(value)))
                .collect();
            pairs.sort_by(|left, right| format!("{:?}", left.0).cmp(&format!("{:?}", right.0)));
            OwnedTerm::Map(pairs)
        }
        OwnedTerm::Tuple(values) => OwnedTerm::Tuple(values.iter().map(normalize).collect()),
        OwnedTerm::List { elems, tail } => OwnedTerm::List {
            elems: elems.iter().map(normalize).collect(),
            tail: Box::new(normalize(tail)),
        },
        other => other.clone(),
    }
}

fn atom(name: &str) -> OwnedTerm {
    OwnedTerm::Atom(name.into())
}

type RawFd = std::os::fd::RawFd;

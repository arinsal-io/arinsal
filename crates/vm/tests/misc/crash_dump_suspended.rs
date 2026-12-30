//! The part of the crash dump that is written while the schedulers stand suspended by a signal,
//! wherever they were (erl_crash_dump.c, erl_crash_dump_v): one of them may own the lock of
//! `malloc`, so the thread that writes the dump must not ask for it, "or it will deadlock".
//!
//! Linux only: macOS suspends nothing before its schedulers have blocked, and the count needs the
//! symbols of glibc.
#![cfg(target_os = "linux")]

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Counts the calls of `malloc` and its family that the thread that suspends the schedulers makes
/// between its first suspend signal and its first resume, a write of four bytes to the pipe the
/// suspended threads read.
const COUNT: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>
extern void *__libc_malloc(size_t), *__libc_calloc(size_t, size_t), *__libc_realloc(void *, size_t);
extern void __libc_free(void *);
static __thread int suspended __attribute__((tls_model("initial-exec")));
static __thread int calls __attribute__((tls_model("initial-exec")));
static int (*real_kill)(pthread_t, int);
__attribute__((constructor)) static void init(void) { real_kill = dlsym(RTLD_NEXT, "pthread_kill"); }
void *malloc(size_t n) { calls += suspended > 0; return __libc_malloc(n); }
void *calloc(size_t n, size_t m) { calls += suspended > 0; return __libc_calloc(n, m); }
void *realloc(void *p, size_t n) { calls += suspended > 0; return __libc_realloc(p, n); }
void free(void *p) { calls += suspended > 0; __libc_free(p); }
int pthread_kill(pthread_t t, int sig) {
    if (sig == SIGRTMIN + 1) suspended++;
    return real_kill(t, sig);
}
ssize_t write(int fd, const void *buf, size_t n) {
    if (suspended > 0 && n == 4) {
        char line[100];
        int threads = suspended;
        suspended = 0;
        int len = snprintf(line, sizeof line, "\nsuspended %d, calls of malloc %d\n", threads, calls);
        syscall(SYS_write, 2, line, len);
    }
    return syscall(SYS_write, fd, buf, n);
}
"#;

const SOURCE: &str = r#"
-module(crash_dump_suspended).
-export([spin/0, alloc/1, churn/0, atoms/1, make_atoms/2]).
-nifs([churn/0, make_atoms/2]).
churn() -> erlang:nif_error(not_loaded).
make_atoms(_, _) -> erlang:nif_error(not_loaded).
%% Every other scheduler runs a process of this module when the dump begins.
spin() ->
    Loops = [spawn_opt(fun loop/0, [{scheduler, I}]) || I <- lists:seq(1, 4)],
    [begin erlang:trace(P, true, [running]), receive {trace, P, in, _} -> ok end end || P <- Loops],
    halt("schedulers run").
loop() -> loop().
%% Every scheduler is in malloc nearly all the time when the dump begins.
alloc(Path) ->
    ok = erlang:load_nif(Path, 0),
    Self = self(),
    [spawn(fun() -> churn(), Self ! go, churning() end) || _ <- lists:seq(1, 8)],
    [receive go -> ok end || _ <- lists:seq(1, 8)],
    halt("schedulers allocate").
churning() -> churn(), churning().
%% Every scheduler adds atoms to the table nearly all the time when the dump begins, so one of
%% them owns its write lock.
atoms(Path) ->
    ok = erlang:load_nif(Path, 0),
    Self = self(),
    [spawn(fun() -> make_atoms(I, 0), Self ! go, making(I, 1) end) || I <- lists:seq(1, 8)],
    [receive go -> ok end || _ <- lists:seq(1, 8)],
    halt("schedulers make atoms").
%% 320000 names at most: the table has room for them.
making(I, N) when N < 20 -> make_atoms(I, N), making(I, N + 1);
making(I, N) -> making(I, N).
"#;

const LIBRARY: &str = r#"
#include <erl_nif.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
static ERL_NIF_TERM churn(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc; (void)argv;
    for (int i = 0; i < 1000; i++) {
        void *volatile a = malloc(2000);
        void *volatile b = malloc(5000);
        free(a);
        free(b);
    }
    return enif_make_int(env, 0);
}
/* 2000 new atoms, each added under the write lock of the atom table. */
static ERL_NIF_TERM make_atoms(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    char name[121];
    int maker, call;
    (void)argc;
    if (!enif_get_int(env, argv[0], &maker) || !enif_get_int(env, argv[1], &call))
        return enif_make_badarg(env);
    memset(name, 'a', sizeof name);
    for (int i = 0; i < 2000; i++) {
        int len = snprintf(name, sizeof name, "crash_dump_suspended_%d_%d_%d", maker, call, i);
        name[len] = '_';
        enif_make_atom_len(env, name, sizeof name - 1);
    }
    return enif_make_int(env, 0);
}
static ErlNifFunc functions[] = {{"churn", 0, churn, 0}, {"make_atoms", 2, make_atoms, 0}};
ERL_NIF_INIT(crash_dump_suspended, functions, NULL, NULL, NULL, NULL)
"#;

fn compiled(name: &str) -> arinsal_difftest::ScratchDir {
    let dir = work_dir(name);
    let file = dir.join("crash_dump_suspended.erl");
    std::fs::write(&file, SOURCE).expect("write source");
    let status = Command::new("erlc")
        .arg("-o")
        .arg(&*dir)
        .arg(&file)
        .status_polled()
        .expect("erlc");
    assert!(status.success(), "erlc");
    dir
}

fn arinsal() -> PathBuf {
    crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`")
}

/// Runs `eval` on four schedulers until the node has written its dump into `dir`; a node that
/// hangs is ended after the limit and has no exit status.
fn dump(program: &Path, dir: &Path, env: &[(&str, &str)], eval: &str) -> (Output, Vec<String>) {
    let file = dir.join("erl_crash.dump");
    drop(std::fs::remove_file(&file));
    let limit = (60 * arinsal_difftest::timeout_scale()).to_string();
    let output = arinsal_difftest::child::timeout()
        .args(["-s", "KILL", &limit])
        .arg(program)
        .args(["+S", "4:4", "-noshell", "-noinput", "-pa"])
        .arg(dir)
        .args(["-eval", eval])
        .envs(env.iter().copied())
        .env("ERL_CRASH_DUMP", &file)
        .env("ERL_CRASH_DUMP_SECONDS", "-1")
        .output_polled()
        .expect("run the node");
    let dump = std::fs::read(&file).unwrap_or_default();
    let lines = String::from_utf8_lossy(&dump)
        .lines()
        .map(str::to_owned)
        .collect();
    (output, lines)
}

/// The line of the counting library. The dump itself shows that the schedulers ran processes of
/// the test: their names and those of their functions were printed inside the count.
fn calls_of_malloc(program: &Path) -> String {
    let dir = compiled("crash-dump-malloc-count");
    let count = compile_so(&dir, "count", COUNT).with_extension("so");
    let (output, lines) = dump(
        program,
        &dir,
        &[("LD_PRELOAD", count.to_str().expect("UTF-8 path"))],
        "crash_dump_suspended:spin().",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{program:?}: {stderr}");
    let schedulers = lines.split(|line| line == "=memory").next().unwrap();
    let running = schedulers
        .iter()
        .filter(|line| {
            line.starts_with("Current Process Program counter:")
                && line.contains("(crash_dump_suspended:")
        })
        .count();
    assert!(running > 0, "{program:?}: {schedulers:#?}");
    assert_eq!(lines.last().map(String::as_str), Some("=end"));
    stderr
        .lines()
        .find(|line| line.starts_with("suspended "))
        .unwrap_or_else(|| panic!("{program:?}: no count: {stderr}"))
        .to_owned()
}

#[test]
fn a_dump_does_not_call_malloc_while_the_schedulers_are_suspended() {
    let expected = calls_of_malloc(Path::new("erl"));
    assert_eq!(expected, "suspended 3, calls of malloc 0");
    assert_eq!(calls_of_malloc(&arinsal()), expected);
}

/// One arena of glibc for all threads, as services are often run to save memory, so that every
/// thread needs the same lock.
#[test]
fn a_dump_ends_while_every_scheduler_allocates() {
    let dir = compiled("crash-dump-allocating");
    let library = compile_so(&dir, "churn", LIBRARY);
    let eval = format!("crash_dump_suspended:alloc({library:?}).");
    for round in 0..10 {
        let (output, lines) = dump(&arinsal(), &dir, &[("MALLOC_ARENA_MAX", "1")], &eval);
        assert_eq!(
            output.status.code(),
            Some(1),
            "round {round}: {}{}",
            String::from_utf8_lossy(&output.stderr),
            lines.join("\n")
        );
        assert_eq!(
            lines.last().map(String::as_str),
            Some("=end"),
            "round {round}"
        );
    }
}

/// "Atoms:" is printed while the schedulers stand suspended, and `atom_table_size` (atom.c) takes
/// no lock while it dumps: a suspended scheduler that was adding an atom owns the write lock.
#[test]
fn a_dump_ends_while_every_scheduler_makes_atoms() {
    let dir = compiled("crash-dump-atoms");
    let library = compile_so(&dir, "churn", LIBRARY);
    let eval = format!("crash_dump_suspended:atoms({library:?}).");
    for (program, rounds) in [(PathBuf::from("erl"), 1), (arinsal(), 10)] {
        for round in 0..rounds {
            let (output, lines) = dump(&program, &dir, &[], &eval);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{program:?}, round {round}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                lines.last().map(String::as_str),
                Some("=end"),
                "{program:?}, round {round}"
            );
        }
    }
}

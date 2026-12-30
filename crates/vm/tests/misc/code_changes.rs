//! Every operation that stores into code while schedulers run it, under load on many schedulers,
//! on one, and on a node that ends (docs/runtime/code-changes.md).
//!
//! The binary under test is built with debug assertions: each store into running code asserts that
//! the schedulers stand still, the end of the stop that a code barrier followed the store, and each
//! scheduler, before it runs a process, that it issued an instruction barrier since the last change.
//! The program's values equal erl's.

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

const SOURCE: &str = include_str!("code_changes.erl");
const TIER2_SYNC_SOURCE: &str = include_str!("../fixtures/tier2/tier2_sync.erl");

const LIBRARY: &str = r#"
#include <unistd.h>
#include <erl_nif.h>

static ERL_NIF_TERM answer(ErlNifEnv *env, const ERL_NIF_TERM argv[]) {
    return enif_make_tuple2(env, enif_make_atom(env, "nif"), argv[0]);
}

static ERL_NIF_TERM nif(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    return answer(env, argv);
}

static ERL_NIF_TERM dirty(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    usleep(2000);
    return answer(env, argv);
}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
    (void)env; (void)priv; (void)info;
    return 0;
}

static int upgrade(ErlNifEnv *env, void **priv, void **old, ERL_NIF_TERM info) {
    (void)env; (void)priv; (void)old; (void)info;
    return 0;
}

static ErlNifFunc functions[] = {
    {"nif", 1, nif, 0},
    {"dirty", 1, dirty, ERL_NIF_DIRTY_JOB_IO_BOUND},
};

ERL_NIF_INIT(code_changes_target, functions, load, NULL, upgrade, NULL)
"#;

/// A directory with the compiled fixture and its library, and the library's path in Erlang syntax.
fn code_dir(name: &str) -> (arinsal_difftest::ScratchDir, String) {
    let dir = work_dir(name);
    for (module, source) in [("code_changes", SOURCE), ("tier2_sync", TIER2_SYNC_SOURCE)] {
        let file = dir.join(format!("{module}.erl"));
        std::fs::write(&file, source).expect("write source");
        let status = Command::new("erlc")
            .arg("-o")
            .arg(&*dir)
            .arg(&file)
            .status_polled()
            .expect("erlc");
        assert!(status.success(), "erlc {module}");
    }
    let library = compile_so(&dir, "code_changes_nif", LIBRARY);
    let path = format!("{:?}", library.to_str().expect("UTF-8 path"));
    (dir, path)
}

fn assert_matches_erl(dir: &Path, flags: &[&str], expr: &str) {
    let expected =
        crate::common::eval_once(Path::new("erl"), flags, dir, expr).expect("reference erl");
    let actual = crate::common::peer_eval_dir(flags, dir, expr);
    similar_asserts::assert_eq!(expected, actual);
}

#[test]
fn code_changes_under_load_on_many_schedulers_match_erl() {
    let (dir, path) = code_dir("code-changes-many");
    assert_matches_erl(
        &dir,
        &["+S", "8:8"],
        &format!("code_changes:run(4, {path})"),
    );
}

#[test]
fn code_changes_on_one_scheduler_match_erl() {
    let (dir, path) = code_dir("code-changes-one");
    assert_matches_erl(
        &dir,
        &["+S", "1:1"],
        &format!("code_changes:run(4, {path})"),
    );
}

#[test]
fn line_breakpoints_under_load_match_erl() {
    let (dir, _) = code_dir("code-changes-lines");
    assert_matches_erl(&dir, &["+D", "+S", "8:8"], "code_changes:lines(5)");
}

/// `halt/1` while other schedulers change code: the node ends with its exit status.
#[test]
fn a_node_ends_while_its_code_changes() {
    let (dir, path) = code_dir("code-changes-halt");
    let cli = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    for (round, schedulers) in ["8:8", "8:8", "2:2", "1:1"].into_iter().enumerate() {
        let output = arinsal_difftest::child::timeout()
            .args(["-s", "KILL", "120"])
            .arg(&cli)
            .args(["+S", schedulers, "-noshell", "-noinput", "-pa"])
            .arg(&*dir)
            .arg("-eval")
            .arg(format!(
                "code_changes:halting({path}, {}).",
                300 + 70 * round
            ))
            .output_polled()
            .expect("run arinsal");
        assert!(
            output.status.success(),
            "round {round}: {:?}: {}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

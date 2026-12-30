//! `load_nif` over functions processes are scheduled out in: each place a process can wait in the
//! Erlang body, reached on purpose (docs/runtime/code-changes.md).
//!
//! The expected values are written down here: OTP 29.1.1 ends with a segmentation fault in every
//! case, as the process resumes in the data of the `call_nif` stub.

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

const LIBRARY: &str = r#"
#include <erl_nif.h>

static ERL_NIF_TERM answer(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    (void)argc;
    return enif_make_tuple2(env, enif_make_atom(env, "nif"), argv[0]);
}

static ErlNifFunc functions[] = {
    {"at_entry", 1, answer, 0},
    {"in_call", 1, answer, 0},
    {"in_receive", 1, answer, 0},
};

ERL_NIF_INIT(nif_replaced_body_target, functions, NULL, NULL, NULL, NULL)
"#;

fn assert_bodies_complete(flags: &[&str]) {
    let dir = work_dir("nif-replaced-body");
    for (module, source) in [
        ("nif_replaced_body", include_str!("nif_replaced_body.erl")),
        (
            "nif_replaced_body_target",
            include_str!("nif_replaced_body_target.erl"),
        ),
    ] {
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
    let library = compile_so(&dir, "nif_replaced_body_nif", LIBRARY);
    let actual =
        crate::common::peer_eval_dir(flags, &dir, &format!("nif_replaced_body:run({library:?})"));
    let expected = crate::common::eval_once(
        Path::new("erl"),
        &[],
        &dir,
        "[{Case, {nif, 2}, {erl, 1}} || Case <- [at_entry, in_call, in_receive]]",
    )
    .expect("reference erl");
    similar_asserts::assert_eq!(expected, actual, "{flags:?}");
}

#[test]
fn a_process_in_a_function_completes_it_after_load_nif() {
    assert_bodies_complete(&["+S", "1:1"]);
    assert_bodies_complete(&["+S", "4:4"]);
}

/// The yield test is longer with frame pointers and with code tags on allocations.
#[test]
fn a_process_in_a_function_completes_it_with_a_longer_entry() {
    assert_bodies_complete(&["+JPperf", "true"]);
    assert_bodies_complete(&["+Muatags", "code"]);
}

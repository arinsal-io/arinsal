//! A dirty NIF called right after `load_nif` belongs to its module like any other call
//! (docs/runtime/code-changes.md).
//!
//! In OTP 29.1.1 a call in the first moments after `load_nif` runs through a copy of the code
//! outside the module. While it runs, `soft_purge` does not see it and unloads the library under
//! it, and when it raises, the name of the function is read from freed memory. The reference
//! therefore makes the same call later.

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

const LIBRARY: &str = r#"
#include <erl_nif.h>
#include <fcntl.h>
#include <unistd.h>

/* Creates the file of the first argument, waits for the file of the second, and raises. */
static ERL_NIF_TERM wait_and_raise(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ErlNifBinary started, go;
    int rounds;
    (void)argc;
    if (!enif_inspect_binary(env, argv[0], &started) || !enif_inspect_binary(env, argv[1], &go))
        return enif_make_atom(env, "no_binary");
    close(open((const char *)started.data, O_CREAT | O_WRONLY, 0600));
    for (rounds = 0; access((const char *)go.data, F_OK) != 0 && rounds < 4000; rounds++)
        usleep(5000);
    return enif_make_badarg(env);
}

static ErlNifFunc functions[] = {
    {"wait_and_raise", 2, wait_and_raise, ERL_NIF_DIRTY_JOB_IO_BOUND},
};

ERL_NIF_INIT(nif_first_call_target, functions, NULL, NULL, NULL, NULL)
"#;

#[test]
fn a_dirty_nif_called_right_after_load_nif_runs_its_module() {
    let dir = work_dir("nif-first-call");
    for (module, source) in [
        ("nif_first_call", include_str!("nif_first_call.erl")),
        (
            "nif_first_call_target",
            include_str!("nif_first_call_target.erl"),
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
    let library = compile_so(&dir, "nif_first_call_nif", LIBRARY);
    let run = |wait: u32| format!("nif_first_call:run({library:?}, {:?}, {wait})", &*dir);
    let expected =
        crate::common::eval_once(Path::new("erl"), &[], &dir, &run(500)).expect("reference erl");
    for schedulers in ["1:1", "4:4"] {
        let actual = crate::common::peer_eval_dir(&["+S", schedulers], &dir, &run(0));
        similar_asserts::assert_eq!(expected, actual, "+S {schedulers}");
    }
}

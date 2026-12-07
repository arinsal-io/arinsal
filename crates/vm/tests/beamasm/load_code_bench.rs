//! Timing of `load_code` on OTP modules, the largest part of loading code: each module is
//! prepared with `erlang:prepare_loading/2` (`beamfile_read`, `load_code` with the
//! transformation engine and `beam_load_emit_op`, `beam_load_finish_emit`) on this node:
//! `cargo nextest run -p arinsal_vm --release --test beamasm --run-ignored only -E
//! 'test(load_code_bench)' --no-capture`.

use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, from_owned, global_atoms};
use std::time::Instant;

const MODULES: &[(&str, &str)] = &[
    ("stdlib", "erl_parse"),
    ("stdlib", "erl_lint"),
    ("stdlib", "lists"),
    ("stdlib", "erl_eval"),
    ("stdlib", "gen_server"),
    ("kernel", "inet"),
    ("kernel", "application_controller"),
    ("kernel", "global"),
];

#[test]
#[ignore = "timing"]
fn load_code_bench() {
    let mut vm = crate::common::node();
    let mut heap = VecHeap::new();
    let mut modules = Vec::new();
    let mut instructions = 0;
    for (app, module) in MODULES {
        let lib = arinsal_difftest::reference::otp_root()
            .expect("OTP root (erl on PATH)")
            .join("lib");
        let dir = std::fs::read_dir(&lib)
            .expect("lib dir")
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{app}-"))
            })
            .expect("application");
        let path = dir.path().join("ebin").join(format!("{module}.beam"));
        let bytes = std::fs::read(&path).expect("beam");
        instructions += arinsal_beamops::disasm::read(&bytes)
            .expect("parse")
            .code
            .len();
        let name = Term::atom(global_atoms().intern(module).unwrap());
        let code = from_owned(&OwnedTerm::Binary(bytes), &mut heap).unwrap();
        modules.push((name, code));
    }
    let rounds: u32 = std::env::var("ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let started = Instant::now();
    for _ in 0..rounds {
        for &(name, code) in &modules {
            let prepared = vm
                .eval_scheduled("erlang", "prepare_loading", &[name, code], 1)
                .unwrap();
            assert!(
                !matches!(&prepared.term, OwnedTerm::Tuple(fields) if fields.first() == Some(&OwnedTerm::atom("error"))),
                "{}",
                prepared.text()
            );
        }
    }
    let elapsed = started.elapsed();
    eprintln!(
        "{} instructions per round, {:.1} ms per round, {:.1} ns per instruction",
        instructions,
        elapsed.as_secs_f64() * 1000.0 / f64::from(rounds),
        elapsed.as_nanos() as f64 / (f64::from(rounds) * instructions as f64)
    );
}

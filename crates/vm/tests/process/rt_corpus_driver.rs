//! Driver of the differential corpora in `tests/fixtures/rt_*.erl` (the gate of the message
//! region and map ownership work): a fixture module exports `cases/0` and `run/1`, and
//! `run(Case)` returns `{Asserted, Observed}`. Every case of the selected group runs on the
//! reference `erl` and on the test node; `Asserted` must be equal, `Observed` (heap words,
//! memory, GC counts) is written for both runtimes to an observation file and never asserted.
//! The reference is part of the gate: a missing or broken `erl` fails the test.

use arinsal_difftest::{CallOptions, CallResult, RefErl, ScratchDir, Vm as _};
use arinsal_etf::OwnedTerm;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// One corpus run: `module` compiled from `source`, the cases `classify` puts in `group`.
pub(crate) struct Corpus<'a> {
    pub module: &'a str,
    pub source: &'a str,
    /// The group of this test.
    pub group: &'a str,
    /// Every group of the module; each case must belong to exactly one of them.
    pub groups: &'a [&'a str],
    pub classify: fn(&OwnedTerm) -> Option<&'static str>,
    /// The module exports `op_shapes/0`: `[{Function, Arity, Op}]` whose compiled body must
    /// contain the map update instruction `Op`.
    pub op_shapes: bool,
    /// The module's object code is put on the code path of both nodes, for cases that load
    /// it again (`code:get_object_code/1`).
    pub code_path: bool,
}

impl Corpus<'_> {
    pub(crate) fn run(&self) {
        let module = self.module;
        let reference = RefErl::start()
            .unwrap_or_else(|error| panic!("reference erl failed to start ({module}): {error}"));
        let beam = crate::common::erl_beam(module, self.source)
            .unwrap_or_else(|| panic!("erlc failed to compile {module}"));
        reference.load(module, &beam).unwrap();
        let cases = match reference.call(module, "cases", &[]) {
            CallResult::Ok(OwnedTerm::List { ref elems, .. }) => elems.clone(),
            other => panic!("{module}:cases() on erl: {other:?}"),
        };
        let selected = self.select(&cases);
        let scratch = ScratchDir::new("arinsal-rt-corpus");
        let nif = build_nif(&scratch);
        if self.op_shapes {
            check_op_shapes(&reference, module, self.source, &scratch);
        }

        let mut vm = crate::common::node();
        load_nif(&reference, &mut vm, &nif);
        crate::common::load_fixture(&mut vm, &beam).unwrap();
        if self.code_path {
            let dir = scratch.path().join("ebin");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("{module}.beam")), &beam).unwrap();
            let dir = [OwnedTerm::charlist(&dir.to_string_lossy())];
            let added = OwnedTerm::atom("true");
            assert_eq!(
                reference.call("code", "add_patha", &dir),
                CallResult::Ok(added.clone())
            );
            assert_eq!(vm.call("code", "add_patha", &dir), CallResult::Ok(added));
        }
        let options = CallOptions {
            timeout_ms: Some(60_000),
            ..CallOptions::default()
        };
        let mut mismatches = Vec::new();
        let mut observations = String::new();
        for case in &selected {
            let expected = reference
                .call_opts(module, "run", std::slice::from_ref(case), &options)
                .result;
            // A case erl itself cannot complete pins nothing: the corpus must be fixed.
            let (expected_asserted, expected_observed) = split(&expected)
                .unwrap_or_else(|| panic!("{module}:run({}) on erl: {expected:?}", pretty(case)));
            let actual = vm.call(module, "run", std::slice::from_ref(case));
            match split(&actual) {
                Some((asserted, observed)) => {
                    if asserted != expected_asserted {
                        mismatches.push(describe(case, expected_asserted, asserted));
                    }
                    record(&mut observations, case, expected_observed, observed);
                }
                None => mismatches.push(format!(
                    "case {}\n    erl:     {expected:?}\n    arinsal: {actual:?}",
                    pretty(case)
                )),
            }
        }
        let file = write_observations(module, self.group, &observations);
        println!(
            "{module} {}: {} cases; observations (not asserted): {}",
            self.group,
            selected.len(),
            file.display()
        );
        assert!(
            mismatches.is_empty(),
            "{} of {} {module} {} cases differ from erl:\n{}",
            mismatches.len(),
            selected.len(),
            self.group,
            mismatches.join("\n")
        );
    }

    /// The cases of this test's group; every case must fall in exactly one known group, and
    /// the group must not be empty.
    fn select(&self, cases: &[OwnedTerm]) -> Vec<OwnedTerm> {
        assert!(self.groups.contains(&self.group));
        let mut selected = Vec::new();
        for case in cases {
            match (self.classify)(case) {
                Some(group) if self.groups.contains(&group) => {
                    if group == self.group {
                        selected.push(case.clone());
                    }
                }
                other => panic!(
                    "{} case {} is in no group of {:?} ({other:?})",
                    self.module,
                    pretty(case),
                    self.groups
                ),
            }
        }
        assert!(
            !selected.is_empty(),
            "{} group {} selects no case",
            self.module,
            self.group
        );
        selected
    }
}

fn pretty(term: &OwnedTerm) -> String {
    arinsal_difftest::pretty(term)
}

/// `{Asserted, Observed}` of a completed case.
fn split(result: &CallResult) -> Option<(&OwnedTerm, &OwnedTerm)> {
    match result {
        CallResult::Ok(OwnedTerm::Tuple(xs))
            if xs.len() == 2 && matches!(xs[0], OwnedTerm::List { .. } | OwnedTerm::Nil) =>
        {
            Some((&xs[0], &xs[1]))
        }
        _ => None,
    }
}

fn describe(case: &OwnedTerm, expected: &OwnedTerm, actual: &OwnedTerm) -> String {
    let mut out = format!("case {}", pretty(case));
    if let (OwnedTerm::List { elems: e, .. }, OwnedTerm::List { elems: a, .. }) = (expected, actual)
        && e.len() == a.len()
    {
        for (e, a) in e.iter().zip(a) {
            if e != a {
                write!(
                    out,
                    "\n    erl:     {}\n    arinsal: {}",
                    pretty(e),
                    pretty(a)
                )
                .expect("write to a String");
            }
        }
        return out;
    }
    write!(
        out,
        "\n    erl:     {}\n    arinsal: {}",
        pretty(expected),
        pretty(actual)
    )
    .expect("write to a String");
    out
}

fn record(out: &mut String, case: &OwnedTerm, erl: &OwnedTerm, arinsal: &OwnedTerm) {
    if matches!(erl, OwnedTerm::Nil) && matches!(arinsal, OwnedTerm::Nil) {
        return;
    }
    let mark = if erl == arinsal { "same" } else { "differs" };
    writeln!(
        out,
        "case {} ({mark})\n  erl:     {}\n  arinsal: {}",
        pretty(case),
        pretty(erl),
        pretty(arinsal)
    )
    .expect("write to a String");
}

fn write_observations(module: &str, group: &str, text: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("rt_corpus");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{module}.{group}.observed.txt"));
    std::fs::write(&file, text).unwrap();
    file
}

/// `fixtures/rt_corpus_nif.c` built against the reference's `erl_nif.h`; the path without
/// the extension, as `erlang:load_nif/2` takes it.
fn build_nif(dir: &Path) -> PathBuf {
    use arinsal_difftest::child::CommandExt as _;
    let root = arinsal_difftest::reference::otp_root().expect("OTP root (erl on PATH)");
    let base = dir.join("rt_corpus_nif");
    let status = std::process::Command::new("cc")
        .args(["-shared", "-fPIC", "-O1"])
        .args(if cfg!(target_os = "macos") {
            &["-undefined", "dynamic_lookup"][..]
        } else {
            &[][..]
        })
        .arg("-I")
        .arg(root.join("usr/include"))
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/rt_corpus_nif.c"
        ))
        .arg("-o")
        .arg(base.with_extension("so"))
        .status_polled()
        .expect("cc");
    assert!(status.success(), "compile rt_corpus_nif.so");
    base
}

/// Load the NIF module on both runtimes.
fn load_nif(reference: &RefErl, vm: &mut crate::common::Vm, nif: &Path) {
    const SOURCE: &str = include_str!("../fixtures/rt_corpus_nif.erl");
    let beam = crate::common::erl_beam("rt_corpus_nif", SOURCE).expect("erlc rt_corpus_nif");
    reference.load("rt_corpus_nif", &beam).unwrap();
    crate::common::load_fixture(vm, &beam).unwrap();
    let path = OwnedTerm::Binary(nif.to_str().unwrap().as_bytes().to_vec());
    let ok = CallResult::Ok(OwnedTerm::atom("ok"));
    let init = std::slice::from_ref(&path);
    assert_eq!(
        reference.call("rt_corpus_nif", "init", init),
        ok,
        "erl load_nif"
    );
    assert_eq!(
        vm.call("rt_corpus_nif", "init", init),
        ok,
        "arinsal load_nif"
    );
}

/// Every `{Function, Arity, Op}` of `op_shapes/0` names a function whose `erlc -S` body holds
/// `Op`: a map update the compiler folded away would make its case pass vacuously.
fn check_op_shapes(reference: &RefErl, module: &str, source: &str, dir: &Path) {
    use arinsal_difftest::child::CommandExt as _;
    let shapes = match reference.call(module, "op_shapes", &[]) {
        CallResult::Ok(OwnedTerm::List { ref elems, .. }) => elems.clone(),
        other => panic!("{module}:op_shapes() on erl: {other:?}"),
    };
    let file = dir.join(format!("{module}.erl"));
    std::fs::write(&file, source).unwrap();
    let status = std::process::Command::new("erlc")
        .arg("-S")
        .arg("-o")
        .arg(dir)
        .arg(&file)
        .status_polled()
        .expect("erlc -S");
    assert!(status.success(), "erlc -S {module}");
    let asm = std::fs::read_to_string(dir.join(format!("{module}.S"))).unwrap();
    let mut missing = Vec::new();
    for shape in &shapes {
        let OwnedTerm::Tuple(xs) = shape else {
            panic!("op shape {shape:?}")
        };
        let (OwnedTerm::Atom(name), OwnedTerm::Int(arity), OwnedTerm::Atom(op)) =
            (&xs[0], &xs[1], &xs[2])
        else {
            panic!("op shape {shape:?}")
        };
        let header = format!("{{function, {name}, {arity}, ");
        let body = asm
            .split_once(&header)
            .map(|(_, rest)| rest.split("{function, ").next().unwrap_or(rest))
            .unwrap_or_else(|| panic!("{module}.S has no {name}/{arity}"));
        if !body.contains(&format!("{{{op},")) {
            missing.push(format!("{name}/{arity} lacks {op}"));
        }
    }
    assert!(missing.is_empty(), "{module} op shapes: {missing:?}");
}

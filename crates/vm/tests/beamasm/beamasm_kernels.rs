use arinsal_difftest::child::CommandExt as _;
use arinsal_term::Term;
use std::process::Command;
use std::time::Instant;

#[test]
fn beam_asm_kernels_match_erts() {
    let dir = std::env::temp_dir().join(format!("arinsal-beamasm-kernels-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kernels.erl");
    let compiled = Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(source)
        .output_polled()
        .expect("erlc must be available");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let beam = std::fs::read(dir.join("kernels.beam")).unwrap();

    let cases = [
        ("tail", 20_000),
        ("list", 600),
        ("fib", 5),
        ("tuple", 600),
        ("binary", 600),
    ];
    // The reference runs before the node boots: the runtime ignores SIGCHLD as erts does
    // (sys.c erts_sys_unix_later_init), so a child spawned afterwards cannot be waited for.
    let references = cases.map(|(function, n)| {
        let expr = format!("io:format(\"~w\", [kernels:{function}({n})]), halt().");
        let started = Instant::now();
        let expected = Command::new("erl")
            .arg("-pa")
            .arg(&dir)
            .args(["-noshell", "-eval", &expr])
            .output_polled()
            .expect("erl must be available");
        let erts_ns = started.elapsed().as_nanos();
        assert!(
            expected.status.success(),
            "{}",
            String::from_utf8_lossy(&expected.stderr)
        );
        (String::from_utf8(expected.stdout).unwrap(), erts_ns)
    });
    let mut vm = crate::common::node();
    similar_asserts::assert_eq!(arinsal_beam::parse(&beam).unwrap().module, "kernels");
    crate::common::load_fixture(&mut vm, &beam).unwrap();

    for ((function, n), (expected, erts_ns)) in cases.into_iter().zip(references) {
        let started = Instant::now();
        let interpreted = vm
            .eval_exported("kernels", function, &[Term::small(n).unwrap()])
            .unwrap();
        let interpreter_ns = started.elapsed().as_nanos();
        let interpreted_term = arinsal_term::to_owned(interpreted.term).unwrap();
        let started = Instant::now();
        let actual = vm
            .eval_scheduled("kernels", function, &[Term::small(n).unwrap()], 1)
            .unwrap();
        let native_ns = started.elapsed().as_nanos();
        similar_asserts::assert_eq!(
            actual.term,
            interpreted_term,
            "{function}/{n} interpreter differential"
        );
        similar_asserts::assert_eq!(actual.text(), expected, "{function}/{n}");
        eprintln!(
            "kernel {function}/{n}: Arinsal (interpreter) {interpreter_ns} ns/op; Arinsal (BeamAsm) {native_ns} ns/op; erts {erts_ns} ns/op"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

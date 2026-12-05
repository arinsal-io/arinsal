use arinsal_difftest::child::CommandExt as _;
use arinsal_term::Term;
use similar_asserts::assert_eq;
use std::process::Command;

#[test]
fn process_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<arinsal_vm::Process>();
}

#[test]
fn benchmark_kernels_match_otp_small_cases() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = std::env::temp_dir().join(format!("arinsal-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let compiled = Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(root.join("crates/vm/tests/fixtures/bench/bench.erl"))
        .output_polled();
    let Ok(compiled) = compiled else {
        eprintln!("erlc unavailable; skipping differential benchmark test");
        return;
    };
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    // The reference runs first: the booted node ignores SIGCHLD for its OS process, as erts'
    // erts_sys_unix_later_init does, so the test process cannot wait for children after it.
    let cases = [("fib", 20), ("trees", 12), ("nbody", 100), ("idle", 0)].map(|(function, n)| {
        let expression = format!("io:format(\"~p\", [bench:{function}({n})]), halt().");
        let otp = Command::new("erl")
            .args(["-noshell", "-pa"])
            .arg(&dir)
            .args(["-eval", &expression])
            .output_polled()
            .unwrap();
        assert!(
            otp.status.success(),
            "{}",
            String::from_utf8_lossy(&otp.stderr)
        );
        (function, n, String::from_utf8(otp.stdout).unwrap())
    });
    let mut vm = crate::common::node_with_dir(&dir);
    for (function, n, expected) in cases {
        let result = vm
            .eval_exported("bench", function, &[Term::small(n).unwrap()])
            .unwrap();
        let actual = if let Some(n) = result.term.as_small() {
            n.to_string()
        } else {
            let mut buffer = arinsal_float::FloatBuffer::uninit();
            // SAFETY: EvalResult keeps the process heap alive while formatting.
            let bytes = arinsal_float::d2s_buffered(
                unsafe { result.term.float_ref() }.unwrap().get(),
                &mut buffer,
            )
            .unwrap();
            std::str::from_utf8(bytes).unwrap().to_owned()
        };
        assert_eq!(actual, expected, "{function}({n})");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn select_tables_match_otp() {
    let dir = std::env::temp_dir().join(format!("arinsal-select-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("select_fast.erl");
    std::fs::write(&source, "-module(select_fast).\n-export([dense/1,sparse/1,arity/1]).\ndense(0)->a; dense(1)->b; dense(2)->c; dense(3)->d; dense(4)->e; dense(_)->other.\nsparse(-100)->a; sparse(0)->b; sparse(100)->c; sparse(1000)->d; sparse(10000)->e; sparse(_)->other.\narity({})->a; arity({1})->b; arity({1,2})->c; arity({1,2,3})->d; arity(_)->other.\n").unwrap();
    let compiled = match Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(&source)
        .output_polled()
    {
        Ok(output) => output,
        Err(_) => {
            eprintln!("erlc unavailable; skipping select differential test");
            return;
        }
    };
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    // The reference runs before the node boots: the node ignores SIGCHLD (erts sys.c).
    let mut cases = Vec::new();
    for (function, values) in [
        ("dense", vec![-1, 0, 1, 2, 3, 4, 5]),
        ("sparse", vec![-100, -1, 0, 100, 1000, 10000]),
    ] {
        for n in values {
            let expression = format!("io:format(\"~p\", [select_fast:{function}({n})]), halt().");
            let otp = Command::new("erl")
                .args(["-noshell", "-pa"])
                .arg(&dir)
                .args(["-eval", &expression])
                .output_polled()
                .unwrap();
            assert!(otp.status.success());
            cases.push((function, n, String::from_utf8(otp.stdout).unwrap()));
        }
    }
    let mut vm = crate::common::node_with_dir(&dir);
    for (function, n, expected) in cases {
        let actual = vm
            .eval_exported("select_fast", function, &[Term::small(n).unwrap()])
            .unwrap();
        assert_eq!(actual.term.to_string(), expected, "{function}({n})");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn continuations_survive_stack_collection() {
    let dir = std::env::temp_dir().join(format!("arinsal-stack-gc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("stack_gc.erl");
    std::fs::write(
        &source,
        "-module(stack_gc).
         -export([run/1]).
         run(N) ->
             {Before, _, _} = erlang:statistics(garbage_collection),
             Value = f(N),
             {After, _, _} = erlang:statistics(garbage_collection),
             {Value, After > Before}.
         f(0)->0; f(N)->T={N,N}, f(N-1)+element(1,T).
        ",
    )
    .unwrap();
    let compiled = match Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(&source)
        .output_polled()
    {
        Ok(output) => output,
        Err(_) => {
            eprintln!("erlc unavailable; skipping stack GC differential test");
            return;
        }
    };
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let otp = Command::new("erl")
        .args(["-noshell", "-pa"])
        .arg(&dir)
        .args(["-eval", "io:format(\"~p\", [stack_gc:run(1000)]), halt()."])
        .output_polled()
        .unwrap();
    assert!(otp.status.success());
    let mut vm = crate::common::node_with_dir(&dir);
    let result = vm
        .eval_exported("stack_gc", "run", &[Term::small(1000).unwrap()])
        .unwrap();
    let actual = arinsal_term::to_owned(result.term).unwrap().to_string();
    let expected = String::from_utf8(otp.stdout).unwrap();
    assert_eq!(expected, "{500500,true}");
    assert_eq!(actual, expected);
    let _ = std::fs::remove_dir_all(dir);
}

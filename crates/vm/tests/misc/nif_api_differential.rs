use arinsal_difftest::child::CommandExt as _;
use arinsal_nif::{LoadInfo, load_nif};
use arinsal_term::{ProcessHeap, Term, to_owned};
use similar_asserts::assert_eq;
use std::path::PathBuf;
use std::process::Command;

/// Build `test_nif.so` and `test_nif.beam` into `tmp/<dir>` with the reference `erl`'s
/// headers; `None` when `erl` is missing.
fn build_test_nif(dir: &str) -> Option<(PathBuf, PathBuf)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let Ok(erl) = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s/usr/include\",[code:root_dir()]), halt().",
        ])
        .output_polled()
    else {
        return None;
    };
    assert!(erl.status.success());
    let include = String::from_utf8(erl.stdout).unwrap();
    let tmp = root.join("tmp").join(dir);
    std::fs::create_dir_all(&tmp).unwrap();
    let source = root.join("crates/nif/tests/c");
    let library = tmp.join("test_nif.so");
    let status = Command::new("cc")
        .args(["-O2", "-fPIC"])
        .args(if cfg!(target_os = "macos") {
            &["-bundle", "-undefined", "dynamic_lookup"][..]
        } else {
            &["-shared"][..]
        })
        .arg(format!("-I{include}"))
        .arg(source.join("test_nif.c"))
        .arg("-o")
        .arg(&library)
        .status_polled()
        .unwrap();
    assert!(status.success());
    assert!(
        Command::new("erlc")
            .arg("-o")
            .arg(&tmp)
            .arg(source.join("test_nif.erl"))
            .status_polled()
            .unwrap()
            .success()
    );
    Some((tmp, library))
}

#[test]
fn c_api_groups_match_otp() {
    let Some((tmp, library)) = build_test_nif("nif_differential") else {
        eprintln!("skipping: erl missing");
        return;
    };
    let expected_path = tmp.join("expected.etf");
    let eval = "Results=[test_nif:basic(42),test_nif:atom_string_probe(),test_nif:compare_probe(),test_nif:system_info_probe(),test_nif:map_probe(),test_nif:iolist_probe(),test_nif:env_probe(),test_nif:binary_probe(),test_nif:resource_probe(),test_nif:resource_binary_probe(),test_nif:dynamic_probe(),test_nif:format_probe(),test_nif:etf_probe(),test_nif:time_probe(),test_nif:hash_probe(),test_nif:ioq_probe(),test_nif:iovec_probe(),test_nif:thread_probe(),try test_nif:exception_probe() catch error:Reason -> Reason end], ok=file:write_file(os:getenv(\"OUT\"),term_to_binary(Results)),halt().";
    let reference = Command::new("erl")
        .arg("-noshell")
        .arg("-pa")
        .arg(&tmp)
        .arg("-eval")
        .arg(eval)
        .env("TEST_NIF_PATH", library.with_extension(""))
        .env("OUT", &expected_path)
        .output_polled()
        .unwrap();
    assert!(
        reference.status.success(),
        "{}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let expected = arinsal_etf::decode(&std::fs::read(expected_path).unwrap()).unwrap();
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let nif = load_nif(
        &library,
        LoadInfo {
            module: "test_nif",
            term: Term::small(0).unwrap(),
        },
    )
    .unwrap();
    let mut heap = ProcessHeap::with_words(65_536);
    let mut actual = Vec::new();
    for (name, args) in [
        ("basic", vec![Term::small(42).unwrap()]),
        ("atom_string_probe", vec![]),
        ("compare_probe", vec![]),
        ("system_info_probe", vec![]),
        ("map_probe", vec![]),
        ("iolist_probe", vec![]),
        ("env_probe", vec![]),
        ("binary_probe", vec![]),
        ("resource_probe", vec![]),
        ("resource_binary_probe", vec![]),
        ("dynamic_probe", vec![]),
        ("format_probe", vec![]),
        ("etf_probe", vec![]),
        ("time_probe", vec![]),
        ("hash_probe", vec![]),
        ("ioq_probe", vec![]),
        ("iovec_probe", vec![]),
        ("thread_probe", vec![]),
        ("exception_probe", vec![]),
    ] {
        let callback = nif.lookup(name, args.len()).unwrap();
        let result = callback.call(&mut heap, &args);
        // An exception is THE_NON_VALUE with the reason in the process' `fvalue`.
        let term = if result.is_non_value() {
            assert_eq!(heap.abi.exc.freason, arinsal_term::exc::EXC_ERROR, "{name}");
            arinsal_term::raw::term_from_bits(heap.abi.exc.fvalue)
        } else {
            result
        };
        actual.push(to_owned(term).unwrap());
    }
    let actual = arinsal_etf::OwnedTerm::List {
        elems: actual,
        tail: Box::new(arinsal_etf::OwnedTerm::Nil),
    };
    assert_eq!(actual, expected);
    drop(heap);
    arinsal_vm::nif_test_support::wait_for_nif_test_aux_work();
    let mut check_heap = ProcessHeap::with_words(1024);
    let destroyed = nif
        .lookup("dtor_count", 0)
        .unwrap()
        .call(&mut check_heap, &[]);
    assert!(destroyed.as_small().unwrap() >= 2);
}

/// `enif_make_resource_binary` builds a BinRef on the resource's magic Binary itself, so
/// `binary:referenced_byte_size/1` is the magic Binary's `orig_size`, and the binary survives
/// sub-binaries, a copy to another process and `term_to_binary` as in OTP.
// Port of erts/emulator/beam/erl_nif.c (enif_make_resource_binary) and erl_bits.c
// (erts_wrap_refc_bitstring), OTP-29.1.1.
#[test]
fn resource_binary_is_a_magic_binary_ref_as_otp() {
    let Some((tmp, library)) = build_test_nif("nif_resource_binary") else {
        eprintln!("skipping: erl missing");
        return;
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let arinsal = root.join("target/debug/arinsal");
    assert!(arinsal.is_file(), "build target/debug/arinsal first");
    let eval = "B = test_nif:resource_binary_probe(), \
        Self = self(), \
        P = spawn(fun() -> receive X -> Self ! {back, X, binary:referenced_byte_size(X)} end end), \
        P ! binary:part(B, 1, 2), \
        Back = receive M -> M end, \
        <<_:3, Odd:13/bits, _/bits>> = B, \
        R = {B, byte_size(B), binary:referenced_byte_size(B), \
             binary:referenced_byte_size(binary:part(B, 1, 1)), Back, Odd, \
             term_to_binary(B), binary_to_term(term_to_binary(B)) =:= B, \
             [C || <<C>> <= B], binary:copy(B, 2)}, \
        erlang:garbage_collect(), \
        io:format(\"~w~n\", [R]), halt().";
    let run = |program: &std::path::Path| {
        let out = Command::new(program)
            .arg("-noshell")
            .arg("-pa")
            .arg(&tmp)
            .arg("-eval")
            .arg(eval)
            .env("TEST_NIF_PATH", library.with_extension(""))
            .output_polled()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let expected = run(std::path::Path::new("erl"));
    assert!(expected.contains(",3,44,"), "{expected}");
    assert_eq!(run(&arinsal), expected);
}

#[test]
fn port_outputv_keeps_resource_binary_segments() {
    let Some((tmp, library)) = build_test_nif("port_resource_binary") else {
        eprintln!("skipping: erl missing");
        return;
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let arinsal = root.join("target/debug/arinsal");
    let otp = arinsal_difftest::child::timeout()
        .args([
            "60",
            "erl",
            "-noshell",
            "-eval",
            "io:format(\"~s/usr/include\", [code:root_dir()]), halt().",
        ])
        .output_polled()
        .unwrap();
    assert!(otp.status.success());
    let include = String::from_utf8(otp.stdout).unwrap();
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-DSMOKE_OUTPUTV"])
        .args(if cfg!(target_os = "macos") {
            &["-undefined", "dynamic_lookup"][..]
        } else {
            &[][..]
        })
        .arg(format!("-I{include}"))
        .arg(root.join("crates/drv/tests/fixtures/smoke_drv.c"))
        .arg("-o")
        .arg(tmp.join("smoke_v_drv.so"))
        .status_polled()
        .unwrap();
    assert!(status.success());

    let eval = "ok = erl_ddll:load_driver(os:getenv(\"DRIVER_PATH\"), smoke_v_drv), \
        P = open_port({spawn_driver, \"smoke_v_drv\"}, [binary]), \
        B = test_nif:resource_binary_probe(), \
        true = port_command(P, [42, B, B, binary:part(B, 1, 2)]), \
        Take = fun() -> receive {P, {data, Data}} -> Data after 5000 -> timeout end end, \
        R = [Take(), Take(), Take(), Take(), Take()], \
        Large = test_nif:resource_binary_probe(large), \
        true = binary_to_term(iolist_to_binary(erlang:term_to_iovec(Large))) =:= Large, \
        true = port_close(P), io:format(\"~p~n\", [R]), halt().";
    let run = |program: &std::path::Path| {
        let out = arinsal_difftest::child::timeout()
            .arg("90")
            .arg(program)
            .args(["-noshell", "-pa"])
            .arg(&tmp)
            .args(["-eval", eval])
            .env("TEST_NIF_PATH", library.with_extension(""))
            .env("DRIVER_PATH", &tmp)
            .output_polled()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let expected = run(std::path::Path::new("erl"));
    assert!(
        expected.contains("vsize=5 size=9 0- 1b 3b 3bs 2b"),
        "{expected}"
    );
    assert_eq!(run(&arinsal), expected);
}

#[test]
fn temporary_objects_match_otp() {
    let Some((tmp, library)) = build_test_nif("nif_tmp_obj") else {
        eprintln!("skipping: erl missing");
        return;
    };
    // The match gives a binary of more than 64 bytes that starts 3 bits into its base.
    let eval = "<<_:3, U:100/binary, _/bits>> = binary:copy(<<7,200,33>>, 40), \
                R = [test_nif:tmp_obj_probe(U, [<<1,2>>, 3, U, [U | <<\"end\">>]], [U, <<1,2>>]) \
                     || _ <- lists:seq(1, 100)], \
                io:format(\"~w\", [lists:usort(R)]), halt().";
    let run = |program: &std::path::Path| {
        let output = Command::new(program)
            .arg("-noshell")
            .arg("-pa")
            .arg(&tmp)
            .arg("-eval")
            .arg(eval)
            .env("TEST_NIF_PATH", library.with_extension(""))
            .output_polled()
            .unwrap();
        assert!(
            output.status.success(),
            "{}: {}{}",
            program.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let expected = run(std::path::Path::new("erl"));
    assert!(expected.starts_with("[{<<"), "{expected}");
    let arinsal = crate::common::arinsal_binary()
        .expect("arinsal binary not found; run `cargo build -p arinsal_erl_main`");
    assert_eq!(run(&arinsal), expected);
}

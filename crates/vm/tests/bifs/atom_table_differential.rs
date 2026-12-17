//! Atom table observables against OTP 29.1.1: `+t`, encodings, and term order.

use arinsal_difftest::child::{ChildExt as _, CommandExt as _};
use similar_asserts::assert_eq;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn run(program: &Path, args: &[&str]) -> (bool, String, String) {
    run_at(program, args, None)
}

fn run_at(program: &Path, args: &[&str], dir: Option<&Path>) -> (bool, String, String) {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    // A temp dir has no .tool-versions: pin both runtimes to the reference OTP root, as the erl script's ERL_ROOTDIR does.
    if let Some(root) = arinsal_difftest::reference::otp_root() {
        if program == Path::new("erl") {
            command = Command::new(root.join("bin/erl"));
            command
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(dir) = dir {
                command.current_dir(dir);
            }
        } else {
            command.env("ERL_ROOTDIR", root);
        }
    }
    let mut child = command
        .spawn_reaped()
        .unwrap_or_else(|error| panic!("spawn {}: {error}", program.display()));
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child.wait_with_output_polled().expect("output");
                return (
                    output.status.success(),
                    String::from_utf8_lossy(&output.stdout).trim().to_string(),
                    String::from_utf8_lossy(&output.stderr).trim().to_string(),
                );
            }
            Ok(None) if started.elapsed() > Duration::from_secs(90) => {
                let pid = child.id();
                drop(Command::new("kill").arg(pid.to_string()).status_polled());
                drop(child.wait_polled());
                panic!("{} timed out", program.display());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => panic!("wait {}: {error}", program.display()),
        }
    }
}

const PROBE: &str = "\
Limit = erlang:system_info(atom_limit),\
Before = erlang:system_info(atom_count),\
_ = list_to_atom(\"atom_tab_probe_zzzz_unique\"),\
After = erlang:system_info(atom_count),\
Bad = element(1, element(2, catch binary_to_atom(<<255,255>>, utf8))),\
Long = element(1, element(2, catch binary_to_atom(list_to_binary(lists:duplicate(256, $q)), utf8))),\
Lat = binary_to_list(atom_to_binary(binary_to_atom(<<255>>, latin1), latin1)),\
Utf = binary_to_list(atom_to_binary(binary_to_atom(<<195,191>>, utf8), utf8)),\
Ord = lists:sort([b, a, ab, aa, list_to_atom([229]), z]),\
io:format(\"~p ~p ~p ~p ~w ~w ~w~n\", [Limit, After - Before, Bad, Long, Lat, Utf, Ord]),\
halt().\
";

#[test]
fn atom_limit_encoding_and_order_match_erl() {
    let arinsal = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal");
    assert!(arinsal.is_file(), "build target/debug/arinsal first");
    let (erl_ok, erl_out, erl_err) = run(Path::new("erl"), &["-noshell", "-eval", PROBE]);
    assert!(erl_ok, "erl failed: {erl_err}");
    let (ok, out, err) = run(&arinsal, &["-noshell", "-eval", PROBE]);
    assert!(ok, "arinsal failed: {err}\n{out}");
    assert_eq!(out, erl_out, "stderr {err}");

    // OTP 29.1.1 boots with 10563 atoms, so `+t 8192` aborts in `index_put_entry`
    // before `-eval`. 12000 is the smallest round limit that still starts.
    let (erl_ok, erl_limit, erl_err) = run(
        Path::new("erl"),
        &[
            "-noshell",
            "+t",
            "12000",
            "-eval",
            "io:format(\"~p~n\", [erlang:system_info(atom_limit)]), halt().",
        ],
    );
    assert!(erl_ok, "{erl_err}");
    let (ok, limit, err) = run(
        &arinsal,
        &[
            "-noshell",
            "+t",
            "12000",
            "-eval",
            "io:format(\"~p~n\", [erlang:system_info(atom_limit)]), halt().",
        ],
    );
    assert!(ok, "{err}");
    assert_eq!(limit, erl_limit);
    assert_eq!(limit, "12000");

    // index.c:89 exits the VM. OTP 29.1.1 boots with about 10562 atoms, so
    // `+t 11000` starts and the 2000 new atoms overflow the index.
    let dir = std::env::temp_dir().join(format!("atom_tab_full_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let overflow = "[list_to_atom(integer_to_list(N)) || N <- lists:seq(1,2000)], halt().";
    let args = ["-noshell", "+t", "11000", "-eval", overflow];
    let (erl_ok, _, erl_err) = run_at(Path::new("erl"), &args, Some(&dir));
    let (ok, out, err) = run_at(&arinsal, &args, Some(&dir));
    drop(std::fs::remove_dir_all(&dir));
    assert!(!erl_ok, "erl should exit: {erl_err}");
    assert!(!ok, "arinsal should exit: {err}\n{out}");
    assert_eq!(err, erl_err);
}

/// `binary_to_atom/2`, `binary_to_existing_atom/2` and `unicode:bin_is_7bit/1` take their bytes
/// through `erts_get_aligned_binary_bytes`: a binary that starts inside a byte is copied, a
/// bitstring with tail bits is a `badarg` (`false` for `bin_is_7bit/1`).
const UNALIGNED_PROBE: &str = "\
Un = fun(B) -> S = byte_size(B), B1 = id(<<7:3,B/binary,32:5>>), <<_:3,U:S/binary,_:5>> = B1, U end,\
T = fun(F) -> try F() of A -> erlang:phash2(A) catch C:E -> {C,E} end end,\
Bins = [<<>>, <<255>>, <<195,191>>, <<195>>, list_to_binary(lists:seq(0,127)), list_to_binary(lists:seq(0,254)), <<0:2048>>],\
R = [{T(fun() -> binary_to_atom(Un(B), Enc) end), T(fun() -> binary_to_existing_atom(Un(B), Enc) end), \
      T(fun() -> binary_to_atom(<<B/binary,1:3>>, Enc) end), unicode:bin_is_7bit(Un(B)), unicode:bin_is_7bit(<<B/binary,1:3>>)} \
     || B <- Bins, Enc <- [latin1, utf8]],\
Atoms = ['', plain, binary_to_atom(<<195,191>>), binary_to_atom(<<240,159,152,128>>)],\
Out = [T(fun() -> atom_to_binary(A, E) end) || A <- Atoms, E <- [utf8, unicode, latin1, 'UTF8']],\
io:format(\"~w~n\", [{R, Out}]),\
halt().\
";

#[test]
fn unaligned_binary_atoms_match_erl() {
    let arinsal = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal");
    assert!(arinsal.is_file(), "build target/debug/arinsal first");
    let probe = format!(
        "Id = fun(X) -> X end, {}",
        UNALIGNED_PROBE.replace("id(", "Id(")
    );
    let (erl_ok, erl_out, erl_err) = run(Path::new("erl"), &["-noshell", "-eval", &probe]);
    assert!(erl_ok, "erl failed: {erl_err}");
    let (ok, out, err) = run(&arinsal, &["-noshell", "-eval", &probe]);
    assert!(ok, "arinsal failed: {err}\n{out}");
    assert_eq!(out, erl_out, "stderr {err}");
}

const MEMORY_DELTA_PROBE: &str = "\
M0 = erlang:memory([atom, atom_used]),\
AA0 = [{K, V} || E <- erlang:system_info(allocated_areas), K <- [element(1, E)], K =:= atom_space orelse K =:= atom_table, V <- [element(2, E)]],\
_ = [list_to_atom(\"atommem_diff_\" ++ integer_to_list(I)) || I <- lists:seq(1, 2048)],\
M1 = erlang:memory([atom, atom_used]),\
AA1 = [{K, V} || E <- erlang:system_info(allocated_areas), K <- [element(1, E)], K =:= atom_space orelse K =:= atom_table, V <- [element(2, E)]],\
DAtom = proplists:get_value(atom, M1) - proplists:get_value(atom, M0),\
DAtomUsed = proplists:get_value(atom_used, M1) - proplists:get_value(atom_used, M0),\
DSpace = proplists:get_value(atom_space, AA1) - proplists:get_value(atom_space, AA0),\
DTable = proplists:get_value(atom_table, AA1) - proplists:get_value(atom_table, AA0),\
io:format(\"~p ~p ~p ~p~n\", [DAtom, DAtomUsed, DSpace, DTable]),\
halt().\
";

#[test]
fn atom_memory_delta_matches_erl() {
    let arinsal = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal");
    assert!(arinsal.is_file(), "build target/debug/arinsal first");
    let (erl_ok, erl_out, erl_err) =
        run(Path::new("erl"), &["-noshell", "-eval", MEMORY_DELTA_PROBE]);
    assert!(erl_ok, "erl failed: {erl_err}");
    let (ok, out, err) = run(&arinsal, &["-noshell", "-eval", MEMORY_DELTA_PROBE]);
    assert!(ok, "arinsal failed: {err}\n{out}");
    assert_eq!(out, erl_out, "stderr {err}");
}

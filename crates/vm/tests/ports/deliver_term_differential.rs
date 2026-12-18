//! erl_drv_output_term specifications beyond driver_deliver_term's fixed-size parts (io.c):
//! more EXT2TERM operands than the inline b2t states, a build stack deeper than
//! DEF_ESTACK_SIZE, flatmaps (sorted by erts_validate_and_sort_flatmap), hashmaps and a duplicate
//! key that fails the delivery.

use arinsal_difftest::ScratchDir;
use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

const EVAL: &str = r#"
ok = erl_ddll:load_driver(".", "deliver_term_drv"),
Port = open_port({spawn_driver, "deliver_term_drv"}, [binary]),
Ext = term_to_binary({ext, [1, 2.5, <<"bin">>], #{k => v}}),
Recv = fun(Cmd) ->
           true = port_command(Port, Cmd),
           Msgs = fun L(Acc) ->
                      receive
                          {Port, res, R} -> lists:reverse([{res, R} | Acc]);
                          {Port, _, _} = M -> L([M | Acc]);
                          {Port, _, _, _} = M -> L([M | Acc])
                      after 10000 -> lists:reverse([timeout | Acc])
                      end
                  end,
           [case M of
                {Port, scalars, {I, U, F, Owner, EmptyTuple, EmptyMap, S}} ->
                    true = (Owner =:= self()),
                    {scalars, {I, U, F, EmptyTuple, EmptyMap, S}};
                {Port, T, A} -> {T, A};
                {Port, T, A, B} -> {T, A, B};
                Other -> Other
            end || M <- Msgs([])]
       end,
Results = [Recv([$e | binary_to_list(Ext)]), Recv("f"), Recv("d"), Recv("h"), Recv("j"), Recv("s")],
true = port_close(Port),
io:format("DELIVER_TERM ~w~n", [Results]),
halt().
"#;

const CONTROL_EVAL: &str = r#"
ok = erl_ddll:load_driver(".", "deliver_term_drv"),
Port = open_port({spawn_driver, "deliver_term_drv"}, [binary]),
Small = <<0,255,42>>,
Large = list_to_binary(lists:seq(0, 100)),
SmallList = binary_to_list(Small),
LargeList = binary_to_list(Large),
SmallList = port_control(Port, 0, Small),
LargeList = port_control(Port, 1, Large),
Small = port_control(Port, 2, Small),
Small = port_control(Port, 3, Small),
Large = port_control(Port, 4, Large),
[] = port_control(Port, 5, []),
badarg = try port_control(Port, 6, []) catch error:Reason -> Reason end,
true = port_close(Port),
io:format("DELIVER_TERM control_ok~n"),
halt().
"#;

fn run(program: &Path, dir: &Path, args: &[&str], eval: &str) -> String {
    let child = arinsal_difftest::child::timeout()
        .args(["60"])
        .arg(program)
        .args(args)
        .args(["-noshell", "-eval", eval])
        .current_dir(dir)
        .output_polled()
        .expect("start driver term probe");
    let stdout = String::from_utf8_lossy(&child.stdout);
    stdout
        .lines()
        .find(|line| line.starts_with("DELIVER_TERM"))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            panic!(
                "{program:?} {:?}: {stdout}{}",
                child.status,
                String::from_utf8_lossy(&child.stderr)
            )
        })
}

fn compile_driver(dir: &Path) {
    let otp = arinsal_difftest::child::timeout()
        .args([
            "60",
            "erl",
            "-noshell",
            "-eval",
            "io:put_chars(code:root_dir()), halt().",
        ])
        .output_polled()
        .expect("locate OTP headers");
    assert!(otp.status.success());
    let root = String::from_utf8(otp.stdout).unwrap();
    let compiled = Command::new("cc")
        .args([
            "-shared",
            "-fPIC",
            #[cfg(target_os = "macos")]
            "-undefined",
            #[cfg(target_os = "macos")]
            "dynamic_lookup",
            "-I",
        ])
        .arg(Path::new(&root).join("usr/include"))
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ports/fixtures/deliver_term_drv.c"))
        .arg("-o")
        .arg(dir.join("deliver_term_drv.so"))
        .status_polled()
        .expect("compile driver term probe driver");
    assert!(compiled.success());
}

#[test]
fn driver_deliver_term_specs_beyond_the_inline_parts_match_otp() {
    let dir = ScratchDir::new("arinsal-deliver-term");
    compile_driver(&dir);
    let expected = run(Path::new("erl"), &dir, &[], EVAL);
    assert!(expected.contains("{res,-1}"), "{expected}");
    let arinsal = crate::common::arinsal_binary().expect("Arinsal CLI built for the gate");
    similar_asserts::assert_eq!(expected, run(&arinsal, &dir, &[], EVAL));
}

#[test]
fn driver_control_reply_storage_matches_otp() {
    let dir = ScratchDir::new("arinsal-control-reply");
    compile_driver(&dir);
    let arinsal = crate::common::arinsal_binary().expect("Arinsal CLI built for the gate");
    for args in [&[][..], &["+n", "a"][..]] {
        let expected = run(Path::new("erl"), &dir, args, CONTROL_EVAL);
        similar_asserts::assert_eq!(expected, run(&arinsal, &dir, args, CONTROL_EVAL));
    }
}

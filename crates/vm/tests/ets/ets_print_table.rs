//! `ets:info(T, data)`: erl_db.c `print_table` with the backends' `db_print` on stdout, compared
//! byte for byte with OTP 29.1.1 (`#Ref<...>` table ids masked). Composite keys hold no atoms:
//! erts hashes an atom inside a term by its index, which differs between boots.

use crate::common::arinsal_binary;
use arinsal_difftest::child::ChildExt as _;
use arinsal_difftest::child::CommandExt as _;
use similar_asserts::assert_eq;
use std::process::Stdio;

const EXPR: &str = r#"
T = ets:new(t, [set]), ets:insert(T, [{a, 1}, {b, "x"}, {{1, 2}, [1, 2]}, {"str", <<"bin">>}]),
true = ets:info(T, data),
B = ets:new(b, [bag, {keypos, 2}]), ets:insert(B, [{r, k, 1}, {r, k, 2}]), ets:info(B, data),
O = ets:new(o, [ordered_set]), ets:insert(O, [{I, I} || I <- lists:seq(1, 20)]),
ets:info(O, data),
C = ets:new(c, [ordered_set, {write_concurrency, true}]), ets:insert(C, {1, 2}),
ets:info(C, data),
Z = ets:new(z, [set, compressed, named_table, public]), ets:insert(Z, [{k, v}, {j, w}]),
ets:safe_fixtable(Z, true), ets:delete(Z, k), ets:info(Z, data),
halt().
"#;

fn stdout_of(program: &std::path::Path) -> Option<String> {
    let child = arinsal_difftest::child::timeout()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args([
            "-s",
            "KILL",
            &(120 * arinsal_difftest::timeout_scale()).to_string(),
        ])
        .arg(program)
        .args(["-noshell", "-noinput", "-eval", EXPR])
        .spawn_reaped()
        .ok()?;
    let output = child.wait_with_output_polled().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let mut masked = String::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find("#Ref<") {
        masked.push_str(&rest[..start]);
        masked.push_str("#Ref<>");
        rest = &rest[start..];
        rest = &rest[rest.find('>').map_or(rest.len(), |end| end + 1)..];
    }
    masked.push_str(rest);
    Some(masked)
}

#[test]
fn ets_info_data_prints_like_otp() {
    let Some(expected) = stdout_of(std::path::Path::new("erl")) else {
        eprintln!("skipping: erl is not available");
        return;
    };
    let cli =
        arinsal_binary().expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let actual = stdout_of(&cli).expect("arinsal run");
    assert!(expected.contains("Buckets: 256\r\n"), "{expected}");
    assert_eq!(actual, expected);
}

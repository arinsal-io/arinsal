//! The module checksum `beamfile_read` computes, against `beam_lib:md5/1`.

use arinsal_test_child::CommandExt;

fn hex(bytes: [u8; 16]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn module_checksum_matches_erl_beam_lib() {
    crate::common::init_test_runtime();
    let Ok(output) = std::process::Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "lists:foreach(fun(M) -> P = code:which(M), {ok,{M,Md5}} = beam_lib:md5(P), io:format(\"~s\\t~s\\n\", [P, [io_lib:format(\"~2.16.0b\", [B]) || <<B>> <= Md5]]) end, [lists, maps, gen_server, code_server, ets, file]), halt().",
        ])
        .output_polled()
    else {
        eprintln!("erl unavailable; skipping");
        return;
    };
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    let mut checked = 0;
    for line in text.lines() {
        let (path, expected_hex) = line.split_once('\t').unwrap();
        let bytes = std::fs::read(path).unwrap();
        let module = super::read(&bytes).unwrap();
        assert_eq!(hex(module.beam.checksum), expected_hex, "{path}");
        checked += 1;
    }
    assert_eq!(checked, 6);
}

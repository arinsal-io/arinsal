//! All kinds of memory taken and given back at random on every scheduler, with the statistics
//! read beside it (`memory_soak.erl`): on the reference `erl`, and here with the allocators as
//! they are by default and with flags that move their carriers and blocks as much as they can.

use arinsal_difftest::RefErl;
use arinsal_difftest::child::CommandExt as _;
use similar_asserts::assert_eq;
use std::path::Path;
use std::process::Command;

/// Where the allocators do most: carriers are abandoned with the first free block and fetched
/// by others, one block carriers are small, no room is kept for the next carrier.
const RESTLESS: &[&str] = &[
    "+MHacul",
    "99",
    "+MBacul",
    "99",
    "+MEacul",
    "99",
    "+MHsbct",
    "32",
    "+MBsbct",
    "32",
    "+MHlmbcs",
    "64",
    "+MBlmbcs",
    "64",
    "+MHas",
    "ageffcaobf",
    "+MBas",
    "aoffcbf",
];
/// Strategies without a carrier pool, all segments given back at once.
const PLAIN: &[&str] = &[
    "+MHas", "gf", "+MBas", "bf", "+MEas", "aobf", "+MHacul", "0", "+MBacul", "0", "+MEacul", "0",
    "+MMmcs", "0", "+P", "1024", "+Q", "1024",
];

fn run(program: &Path, dir: &Path, flags: &[&str], seed: u32) -> String {
    let output = Command::new(program)
        .args(["+S", "4"])
        .args(flags)
        .args(["-noshell", "-pa"])
        .arg(dir)
        .args([
            "-eval",
            &format!("io:format(\"~0p\", [memory_soak:short({seed})]), halt()."),
        ])
        .output_polled()
        .unwrap();
    [output.stdout, output.stderr]
        .iter()
        .map(|text| String::from_utf8_lossy(text))
        .collect()
}

#[test]
fn memory_taken_and_given_back_on_every_scheduler() {
    let erl = RefErl::start().expect("OTP 29 reference runtime");
    let beam = erl
        .compile_named("memory_soak", include_str!("memory_soak.erl"), &[])
        .unwrap();
    drop(erl);
    let dir = std::env::temp_dir().join(format!("arinsal-memory-soak-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("memory_soak.beam"), beam).unwrap();
    // Every operation ran, and `ok`: no broken value, nothing left behind.
    assert_eq!(run(Path::new("erl"), &dir, &[], 1), "[ok]");
    let arinsal = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/arinsal");
    assert!(arinsal.is_file(), "build target/release/arinsal first");
    for (seed, flags) in [(1, &[][..]), (2, RESTLESS), (3, PLAIN)] {
        assert_eq!(run(&arinsal, &dir, flags, seed), "[ok]", "{flags:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

//! Beyond erts: random programs against the in-place map update
//! (`tools/map_token_fuzz/map_token_fuzz.erl`), a fixed range of seeds on `erl` and on this
//! build. No version of a map a program holds may change, and every result, held term and
//! trace message is erl's. `tools/map_token_fuzz/run.sh` runs other seeds, for as long as asked.

use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

const SEEDS: u64 = 100;

/// Seeds whose program made clearly less garbage here than on erl: its updates wrote in place.
/// There are 23 on x86-64 and 20 on aarch64; erl against itself gives up to 3.
const MIN_IN_PLACE: u64 = 12;

/// The runs a limit of memory or time ended compare nothing.
const MAX_INCONCLUSIVE: u64 = 40;

#[test]
fn map_token_random_programs_match_erl() {
    let arinsal = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the repository");
    let out = root.join(format!("tmp/map_token_gate_{}", std::process::id()));
    let output = Command::new(root.join("tools/map_token_fuzz/run.sh"))
        .args(["1", &SEEDS.to_string(), &SEEDS.to_string()])
        .env("ARINSAL_BIN", &arinsal)
        .env("OUT", &out)
        .output_polled()
        .expect("run tools/map_token_fuzz/run.sh");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "in {}:\n{text}", out.display());
    drop(std::fs::remove_dir_all(&out));
    let count = |name: &str| -> u64 {
        text.split_once(&format!(" {name}="))
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no {name} in:\n{text}"))
    };
    assert_eq!(
        (count("seeds"), count("mismatches"), count("compile_errors")),
        (SEEDS, 0, 0),
        "{text}"
    );
    assert!(count("in_place_seeds") >= MIN_IN_PLACE, "{text}");
    assert!(count("inconclusive") <= MAX_INCONCLUSIVE, "{text}");
}

/// Elixir's shapes of the same loops (`fixtures/rt_map_token_shapes.ex`): structs and maps
/// through `Enum.reduce/3`, `reduce_while`, `map_reduce`, `scan`, comprehensions with
/// `reduce`, `Map.update/4`, `put_in`, a rescue and a captured accumulator. No kept version
/// changes and every result is erl's.
#[test]
fn map_token_elixir_shapes_match_erl() {
    let arinsal = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let dir = std::env::temp_dir().join(format!("arinsal-map-shapes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the code directory");
    let run = |command: &mut Command| -> String {
        let output = command.output_polled().expect("run a node");
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{command:?}:\n{text}{err}");
        text
    };
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt_map_token_shapes.ex");
    run(Command::new("elixirc").arg("-o").arg(&dir).arg(source));
    let lib = run(Command::new("elixir").args(["-e", "IO.puts(:code.lib_dir(:elixir))"]));
    let node = |program: &Path| {
        run(Command::new(program)
            .args(["+S", "2", "-noshell", "-pa"])
            .arg(&dir)
            .arg(format!("{}/ebin", lib.trim()))
            .args([
                "-eval",
                "application:ensure_all_started(elixir), 'Elixir.MtfShapes':main(), halt().",
            ]))
    };
    let expected = node(Path::new("erl"));
    let actual = node(&arinsal);
    drop(std::fs::remove_dir_all(&dir));
    assert_eq!(expected.lines().count(), 20 * 19 * 2 * 2);
    similar_asserts::assert_eq!(expected, actual);
    let changed = actual
        .lines()
        .filter(|l| !l.contains(" changed=0 "))
        .count();
    assert_eq!(changed, 0, "a kept version changed:\n{actual}");
}

//! The transformation of every module of OTP's every OTP application on the code path (and of
//! Elixir's standard library when it is installed) yields exactly the specific operations the
//! recorded hashes stand for: a change of the transform engine that alters any output of any of
//! these modules fails here.
//!
//! `BEAMOPS_GOLDEN_WRITE=1 cargo test --release -p arinsal_beamops --test golden` rewrites the
//! fixtures from the current engine.
use arinsal_term_test_symbols as _;

use arinsal_beam::parse;
use arinsal_beamops::{
    BeamOpArg, TAG_A, TAG_F, TAG_I, TAG_L, TAG_N, TAG_O, TAG_P, TAG_Q, TAG_U, TAG_V, TAG_X, TAG_Y,
    transform_module,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn fnv(hash: &mut u64, text: &str) {
    for byte in text.bytes() {
        *hash = (*hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn format_operand(arg: BeamOpArg, keep_type: bool) -> String {
    match arg.ty {
        TAG_U => format!("Unsigned({})", arg.val),
        TAG_I => format!("SmallInt({})", arg.val as i64),
        TAG_A => format!("Atom({:?})", arinsal_beamops::atom_name(arg.val as u32)),
        TAG_X => {
            let index = arg.reg_index();
            let type_index = arg.reg_type();
            if keep_type && type_index != 0 {
                format!("TypedX {{ index: {index}, type_index: {type_index} }}")
            } else {
                format!("X({index})")
            }
        }
        TAG_Y => {
            let index = arg.reg_index();
            let type_index = arg.reg_type();
            if keep_type && type_index != 0 {
                format!("TypedY {{ index: {index}, type_index: {type_index} }}")
            } else {
                format!("Y({index})")
            }
        }
        TAG_F => format!("Label({})", arg.val as u32),
        TAG_P => "Label(0)".to_owned(),
        TAG_N => "Nil".to_owned(),
        TAG_L => format!("FloatRegister({})", arg.val as u32),
        TAG_Q => format!("Literal({})", arg.val as i64),
        TAG_V => format!("ArityVal({})", arg.val),
        TAG_O => "SmallInt(0)".to_owned(),
        other => format!("Tag({other}, {})", arg.val),
    }
}

/// The text of an operation that does not depend on the order in which this process created its
/// atoms: atoms by name, and the key hashes (functions of the atom indexes) left out.
fn stable_text(op: &arinsal_beamops::SpecificOp, keep_type: bool) -> String {
    let hash_at = |index: usize| match op.name() {
        "i_get_hash" => index == 1,
        "i_get_map_element_hash" => index == 3,
        "i_get_map_elements" => index >= 3 && (index - 3) % 3 == 2,
        _ => false,
    };
    let mut text = format!("{}(", op.name());
    for (index, &operand) in op.operands().iter().enumerate() {
        if operand.ty != TAG_A && hash_at(index) {
            text.push_str("Hash, ");
        } else {
            text.push_str(&format_operand(operand, keep_type));
            text.push_str(", ");
        }
    }
    text.push(')');
    text
}

fn hash_module(bytes: &[u8]) -> Option<(u64, u64)> {
    let beam = parse(bytes).ok()?;
    let functions = transform_module(&beam).ok()?;
    let digest = |keep_type: bool| {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for function in &functions {
            fnv(&mut hash, "|function|");
            for op in function {
                fnv(&mut hash, &stable_text(op, keep_type));
            }
        }
        hash
    };
    Some((digest(true), digest(false)))
}

fn erl_output(expression: &str) -> Option<String> {
    let output = std::process::Command::new("erl")
        .args(["-noshell", "-eval", expression])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

fn module_hashes(ebin: &Path, hashes: &mut BTreeMap<String, (u64, u64)>) {
    let Ok(entries) = std::fs::read_dir(ebin) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if path.extension().is_none_or(|extension| extension != "beam") {
            continue;
        }
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let bytes = std::fs::read(&path).expect("beam file");
        if let Some(pair) = hash_module(&bytes) {
            hashes.insert(name, pair);
        }
    }
}

/// The fixture of the target's JIT: the specific ops differ between `jit/arm` and `jit/x86`.
fn fixture(name: &str) -> PathBuf {
    let arch = if cfg!(target_arch = "x86_64") {
        "x86"
    } else {
        "arm"
    };
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(arch)
        .join(name)
}

fn render(hashes: &BTreeMap<String, (u64, u64)>) -> String {
    hashes
        .iter()
        .map(|(name, (typed, plain))| format!("{name} {typed:016x} {plain:016x}\n"))
        .collect()
}

fn check(fixture_name: &str, hashes: &BTreeMap<String, (u64, u64)>) {
    let path = fixture(fixture_name);
    let actual = render(hashes);
    if std::env::var_os("BEAMOPS_GOLDEN_WRITE").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected =
        std::fs::read_to_string(&path).expect("fixture (BEAMOPS_GOLDEN_WRITE=1 makes it)");
    let expected_lines: BTreeMap<_, _> = expected
        .lines()
        .filter_map(|line| line.split_once(' '))
        .collect();
    let mut differing = Vec::new();
    for line in actual.lines() {
        let (name, rest) = line.split_once(' ').unwrap();
        // A module absent from the fixture comes from another OTP build; only recorded modules count.
        if let Some(recorded) = expected_lines.get(name)
            && *recorded != rest
        {
            differing.push(name.to_owned());
        }
    }
    assert!(
        differing.is_empty(),
        "{} modules transform differently: {:?}",
        differing.len(),
        &differing[..differing.len().min(20)]
    );
}

/// One test, so the process creates its atoms in one fixed order: erts sorts select values and map
/// keys by atom, so the output depends on the order of the atoms, and the digests with it.
#[test]
fn modules_transform_as_recorded() {
    arinsal_difftest::start_test_allocators();
    otp_modules_transform_as_recorded();
    elixir_modules_transform_as_recorded();
}

fn otp_modules_transform_as_recorded() {
    arinsal_difftest::start_test_allocators();
    let Some(dirs) = erl_output(
        "io:format(\"~s\", [string:join([P || P <- code:get_path(), P =/= \".\"], \"\\n\")]), halt().",
    ) else {
        eprintln!("erl unavailable; skipping");
        return;
    };
    let mut hashes = BTreeMap::new();
    for dir in dirs.lines() {
        module_hashes(Path::new(dir), &mut hashes);
    }
    assert!(hashes.len() > 200, "OTP modules found: {}", hashes.len());
    check("transform_golden_otp.txt", &hashes);
}

fn elixir_modules_transform_as_recorded() {
    arinsal_difftest::start_test_allocators();
    let Some(dir) = erl_output("io:format(\"~s\", [filename:dirname(code:which(lists))]), halt().")
        .and_then(|_| {
            std::process::Command::new("elixir")
                .args(["-e", "IO.write(:code.lib_dir(:elixir))"])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
        })
    else {
        eprintln!("Elixir unavailable; skipping");
        return;
    };
    let mut hashes = BTreeMap::new();
    module_hashes(&Path::new(&dir).join("ebin"), &mut hashes);
    assert!(hashes.len() > 200, "Elixir modules found: {}", hashes.len());
    check("transform_golden_elixir.txt", &hashes);
}

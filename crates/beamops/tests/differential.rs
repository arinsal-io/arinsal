mod common;
mod erts_ops;
use arinsal_beam::parse;
use arinsal_beamops::transform_module;
use arinsal_term_test_symbols as _;
use erts_ops::{parse_reference_op, specific_signature};
use std::{fs, process::Command};

#[test]
fn otp29_jit_specific_op_names_and_argument_types() {
    if std::env::var_os("BEAMOPS_DIFF").is_none() {
        return;
    }
    common::init_test_runtime();
    let all_modules = [
        "lists",
        "maps",
        "gen_server",
        "ets",
        "string",
        "binary",
        "unicode",
        "Elixir.Enum",
        "Elixir.Map",
        "Elixir.String",
    ];
    let selected = std::env::var("BEAMOPS_MODULES").ok();
    let modules = all_modules
        .into_iter()
        .filter(|module| {
            selected
                .as_ref()
                .is_none_or(|list| list.split(',').any(|candidate| candidate == *module))
        })
        .collect::<Vec<_>>();
    let dir = std::env::temp_dir().join(format!("arinsal-beamops-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let elixir = std::env::var_os("ARINSAL_ELIXIR_ROOT")
        .map(std::path::PathBuf::from)
        .map(|root| {
            if root.ends_with("ebin") {
                root
            } else if root.ends_with("lib") {
                root.join("elixir/ebin")
            } else {
                root.join("lib/elixir/ebin")
            }
        })
        .or_else(|| {
            let output = Command::new("elixir")
                .args(["-e", "IO.write(:code.lib_dir(:elixir))"])
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8(output.stdout).ok())
                .flatten()
                .map(std::path::PathBuf::from)
                .map(|root| root.join("ebin"))
        });
    let Some(elixir) = elixir.filter(|path| path.exists()) else {
        eprintln!("Elixir unavailable; skipping beamops differential test");
        return;
    };
    let atoms = modules
        .iter()
        .map(|m| format!("'{}'", m))
        .collect::<Vec<_>>()
        .join(",");
    let eval = format!(
        "Ms=[{atoms}], lists:foreach(fun(M) -> code:ensure_loaded(M) end, Ms), lists:foreach(fun(M) -> io:format(\"BEAM|~s|~s~n\", [M, code:which(M)]) end, Ms), halt()."
    );
    let status = Command::new("erl")
        .args(["+JDdump", "true", "-noshell", "-pa"])
        .arg(&elixir)
        .args(["-eval", &eval])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let paths = String::from_utf8(status.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('|');
            if parts.next()? != "BEAM" {
                return None;
            }
            Some((parts.next()?.to_owned(), parts.next()?.to_owned()))
        })
        .collect::<std::collections::HashMap<_, _>>();
    let mut failures = Vec::new();
    for module in modules {
        eprintln!("{module}: load BEAM and rewrite");
        let beam_path = paths.get(module).unwrap();
        let beam = parse(&fs::read(beam_path).unwrap()).unwrap();
        eprintln!(
            "{module}: parsed {} instructions",
            beam.code.instructions.len()
        );
        let transformed = transform_module(&beam).unwrap();
        let ours_ops = transformed.into_iter().flatten().collect::<Vec<_>>();
        // Atom and string comments may hold bytes that are not UTF-8.
        let dump = String::from_utf8_lossy(&fs::read(dir.join(format!("{module}.asm"))).unwrap())
            .into_owned();
        let expected_ops = dump
            .lines()
            .filter_map(|line| line.trim().strip_prefix("# "))
            .filter_map(parse_reference_op)
            .collect::<Vec<_>>();
        let ours = ours_ops
            .iter()
            .map(|op| op.name().to_owned())
            .collect::<Vec<_>>();
        let ours_signatures = ours_ops.iter().map(specific_signature).collect::<Vec<_>>();
        let expected = expected_ops
            .iter()
            .map(|op| op.name.clone())
            .collect::<Vec<_>>();
        let expected_signatures = expected_ops
            .iter()
            .map(|op| op.suffix.clone())
            .collect::<Vec<_>>();
        let count = expected.len();
        let matched = lcs_len(&ours, &expected);
        let pairs = lcs_pairs(&ours, &expected);
        let suffix_matched = pairs
            .iter()
            .filter(|(ours_index, expected_index)| {
                ours_signatures[*ours_index] == expected_signatures[*expected_index]
            })
            .count();
        eprintln!(
            "{module}: {matched}/{count} op names matched; argument-type suffix {suffix_matched}/{matched} matched"
        );
        if matched * 200 < count * 199 {
            failures.push(format!("{module}: {matched}/{count}"));
        }
    }
    assert!(
        failures.is_empty(),
        "99.5% specific-op name gate failed: {}",
        failures.join(", ")
    );
}

fn lcs_len(left: &[String], right: &[String]) -> usize {
    let (rows, columns) = if left.len() < right.len() {
        (left, right)
    } else {
        (right, left)
    };
    let mut previous = vec![0_u32; rows.len() + 1];
    let mut current = previous.clone();
    for expected in columns {
        for (index, actual) in rows.iter().enumerate() {
            current[index + 1] = if actual == expected {
                previous[index] + 1
            } else {
                current[index].max(previous[index + 1])
            };
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[rows.len()] as usize
}

fn lcs_pairs(left: &[String], right: &[String]) -> Vec<(usize, usize)> {
    fn row(left: &[String], right: &[String]) -> Vec<u32> {
        let mut previous = vec![0_u32; right.len() + 1];
        let mut current = previous.clone();
        for a in left {
            for (index, b) in right.iter().enumerate() {
                current[index + 1] = if a == b {
                    previous[index] + 1
                } else {
                    current[index].max(previous[index + 1])
                };
            }
            std::mem::swap(&mut previous, &mut current);
            current.fill(0);
        }
        previous
    }

    fn recurse(
        left: &[String],
        right: &[String],
        left_offset: usize,
        right_offset: usize,
        pairs: &mut Vec<(usize, usize)>,
    ) {
        if left.is_empty() || right.is_empty() {
            return;
        }
        if left.len() == 1 {
            if let Some(index) = right.iter().position(|item| item == &left[0]) {
                pairs.push((left_offset, right_offset + index));
            }
            return;
        }
        let middle = left.len() / 2;
        let forward = row(&left[..middle], right);
        let reversed_left = left[middle..].iter().rev().cloned().collect::<Vec<_>>();
        let reversed_right = right.iter().rev().cloned().collect::<Vec<_>>();
        let backward = row(&reversed_left, &reversed_right);
        let split = (0..=right.len())
            .max_by_key(|index| forward[*index] + backward[right.len() - *index])
            .unwrap_or(0);
        recurse(
            &left[..middle],
            &right[..split],
            left_offset,
            right_offset,
            pairs,
        );
        recurse(
            &left[middle..],
            &right[split..],
            left_offset + middle,
            right_offset + split,
            pairs,
        );
    }

    let mut pairs = Vec::new();
    recurse(left, right, 0, 0, &mut pairs);
    pairs
}

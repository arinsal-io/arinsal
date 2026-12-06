//! The instructions erts loads, as its BeamAsm `+JDdump` listings name them (`# i_move_sd`), and
//! the same names for the specific operations of this engine.
#![allow(dead_code)]

use arinsal_beamops::{
    BeamOpArg, SPECIFIC_OP_NAMES, SpecificOp, TAG_A, TAG_F, TAG_I, TAG_L, TAG_N, TAG_P, TAG_Q,
    TAG_U, TAG_V, TAG_X, TAG_Y,
};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

/// The instructions of a `+JDdump` listing, in order.
pub fn listing_ops(listing: &str) -> Vec<ReferenceOp> {
    listing
        .lines()
        .filter_map(|line| line.trim().strip_prefix("# "))
        .filter_map(parse_reference_op)
        .collect()
}

/// `name` or `name_suffix`, the listing's spelling of an instruction.
pub fn spelling(name: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        name.to_owned()
    } else {
        format!("{name}_{suffix}")
    }
}

/// The listing spellings of this engine's specific operations.
pub fn our_spellings(ops: &[SpecificOp]) -> Vec<String> {
    ops.iter()
        .map(|op| spelling(op.name(), &specific_signature(op)))
        .collect()
}

/// Has the `erl` on `PATH` write the `+JDdump` listing of each module into `dir` (`<module>.asm`):
/// every `.beam` is read first, then loaded with `erlang:load_module/2`, which writes the listing
/// of the whole module even when its `-on_load` would replace NIF stubs, and even for a module
/// already loaded (a preloaded one's static NIFs go with the reload, so nothing is read after).
pub fn dump_listings(modules: &[(String, &Path)], dir: &Path) -> std::io::Result<()> {
    let list = dir.join("modules.txt");
    let mut text = String::new();
    for (name, path) in modules {
        text.push_str(&format!("{name}\t{}\n", path.display()));
    }
    std::fs::write(&list, text)?;
    let eval = format!(
        "{{ok, L}} = file:read_file(\"{}\"), \
         Ms = [begin [M, P] = binary:split(Line, <<\"\\t\">>), {{binary_to_atom(M), P}} end \
               || Line <- binary:split(L, <<\"\\n\">>, [global, trim_all])], \
         Bins = [begin {{ok, B}} = file:read_file(P), {{M, B}} end || {{M, P}} <- Ms], \
         Bad = [{{M, R}} || {{M, B}} <- Bins, \
                           R <- [erlang:load_module(M, B)], \
                           element(1, R) =/= module, R =/= {{error, on_load}}], \
         erlang:display(Bad), erlang:halt().",
        list.display()
    );
    let output = Command::new("erl")
        .args(["+JDdump", "true", "-noshell", "-noinput", "-eval", &eval])
        .env("ERL_AFLAGS", "")
        .env("ERL_FLAGS", "")
        .env("ERL_ZFLAGS", "")
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || stdout.trim() != "[]" {
        return Err(std::io::Error::other(format!(
            "erl +JDdump: {}{stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

/// One instruction of an erts `+JDdump` listing: its specific operation and the operand-type
/// suffix (`i_move_sd` is `i_move` with `sd`).
#[derive(Debug)]
pub struct ReferenceOp {
    pub name: String,
    pub suffix: String,
}

pub fn parse_reference_op(text: &str) -> Option<ReferenceOp> {
    // An instruction without operands is printed as its bare name (`timeout_locked`), which
    // must not be read as `timeout` with the suffix `locked`.
    // The commands of `i_bs_match` print as comments with operands (`test_heap 14`) and are
    // not instructions.
    if let Some(name) = SPECIFIC_OP_NAMES
        .iter()
        .find(|name| **name == text.trim_end())
    {
        return Some(ReferenceOp {
            name: (*name).to_owned(),
            suffix: String::new(),
        });
    }
    let name = SPECIFIC_OP_NAMES
        .iter()
        .filter(|name| text.starts_with(&format!("{name}_")))
        .max_by_key(|name| name.len())?;
    Some(ReferenceOp {
        name: (*name).to_owned(),
        suffix: text
            .strip_prefix(&format!("{name}_"))?
            .split_whitespace()
            .next()?
            .to_owned(),
    })
}

fn declarations() -> &'static HashMap<&'static str, Vec<Vec<&'static str>>> {
    static DECLARATIONS: OnceLock<HashMap<&'static str, Vec<Vec<&'static str>>>> = OnceLock::new();
    DECLARATIONS.get_or_init(|| {
        let mut declarations = HashMap::new();
        #[cfg(target_arch = "aarch64")]
        let ops = include_str!("../../tab/arm/ops.tab");
        #[cfg(target_arch = "x86_64")]
        let ops = include_str!("../../tab/x86/ops.tab");
        for raw in ops.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() || line.contains("=>") {
                continue;
            }
            let mut words = line.split_whitespace();
            let Some(name) = words.next() else { continue };
            if SPECIFIC_OP_NAMES.contains(&name) {
                let types = words.collect::<Vec<_>>();
                if types.iter().all(|ty| {
                    *ty == "*"
                        || ty
                            .chars()
                            .all(|ch| "rxyancsSdfjLHBWAIFbPQMteqlo".contains(ch))
                }) {
                    declarations
                        .entry(name)
                        .or_insert_with(Vec::new)
                        .push(types);
                }
            }
        }
        declarations
    })
}

/// The operand-type suffix erts' listing gives `op`.
pub fn specific_signature(op: &SpecificOp) -> String {
    let Some(candidates) = declarations().get(op.name()) else {
        return String::new();
    };
    candidates
        .iter()
        .find_map(|types| signature_for(types, op.operands()))
        .unwrap_or_default()
}

fn signature_for(types: &[&str], operands: &[BeamOpArg]) -> Option<String> {
    let variable = types.contains(&"*");
    let fixed = types.iter().filter(|ty| **ty != "*").count();
    if fixed > operands.len() || (!variable && fixed != operands.len()) {
        return None;
    }
    let mut suffix = String::new();
    for (operand_index, ty) in types.iter().enumerate() {
        if *ty == "*" {
            break;
        }
        let selected = if ty.len() == 1 {
            ty.chars().next()?
        } else {
            let operand = &operands[operand_index];
            let actual = operand_type(*operand);
            let actual = if matches!(operand.ty, TAG_I | TAG_U) && ty.contains('F') {
                'F'
            } else if ty.contains('S') && !matches!(operand.ty, TAG_Q | TAG_L) {
                'S'
            } else {
                actual
            };
            if ty.contains(actual) {
                actual
            } else {
                return None;
            }
        };
        suffix.push(selected);
    }
    Some(suffix)
}

fn operand_type(operand: BeamOpArg) -> char {
    match operand.ty {
        TAG_X => 'x',
        TAG_Y => 'y',
        TAG_L => 'l',
        TAG_P => 'p',
        TAG_F => 'f',
        TAG_A => 'a',
        TAG_Q => 'q',
        TAG_I => 'i',
        TAG_U => 'u',
        TAG_V => 'v',
        TAG_N => 'n',
        _ => '?',
    }
}

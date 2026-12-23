//! The loader instructions and transformation rules Arinsal adds to erts' `tab/<arch>/ops.tab`:
//! the in-place map updates and the map token (`docs/runtime/maps-in-place-update.md`), and the
//! send of `prim_inet` (`docs/runtime/inet-send.md`). The tests that compare the loader with erts
//! (the tables and programs `beam_makeops` generates, the instructions a module loads into)
//! remove exactly these and compare everything else exactly.

use std::collections::BTreeMap;

/// The generic instructions `ops.tab` declares beyond erts.
pub(crate) const GENERIC: [&str; 21] = [
    "call_maps_put_linear",
    "call_maps_put_owned",
    "call_maps_update_linear",
    "call_maps_update_owned",
    "clear_uniq_map",
    "i_call_ext_linear",
    "i_call_fun2_entry",
    "i_call_fun2_linear",
    "i_call_fun_entry",
    "i_call_fun_linear",
    "i_inet_send",
    "i_put_map_assoc_linear",
    "i_put_map_assoc_owned",
    "i_put_map_exact_linear",
    "i_put_map_exact_owned",
    "put_map_assoc_linear",
    "put_map_assoc_owned",
    "put_map_exact_linear",
    "put_map_exact_owned",
    "set_uniq_map",
    "sorted_put_map_assoc_owned",
];

/// A specific instruction: its name and operand types.
type Specific = (&'static str, &'static str);

/// The specific instructions beyond erts, each with the stock instruction that erts loads in
/// its place; `None` for an instruction the loader inserts where erts loads nothing.
pub(crate) const SPECIFIC: [(&str, &str, Option<Specific>); 17] = [
    (
        "call_maps_put_linear",
        "tFe",
        Some(("call_light_bif", "be")),
    ),
    ("call_maps_put_owned", "e", Some(("call_light_bif", "be"))),
    (
        "call_maps_update_linear",
        "tFe",
        Some(("call_light_bif", "be")),
    ),
    (
        "call_maps_update_owned",
        "e",
        Some(("call_light_bif", "be")),
    ),
    ("clear_uniq_map", "", None),
    ("i_call_fun2_entry", "atStt", Some(("i_call_fun2", "atS"))),
    ("i_call_fun2_entry", "FtStt", Some(("i_call_fun2", "FtS"))),
    ("i_call_fun2_linear", "atSt", Some(("i_call_fun2", "atS"))),
    ("i_call_fun2_linear", "FtSt", Some(("i_call_fun2", "FtS"))),
    ("i_call_fun_entry", "ttt", Some(("i_call_fun", "t"))),
    ("i_call_fun_linear", "tt", Some(("i_call_fun", "t"))),
    ("i_inet_send", "", None),
    (
        "put_map_assoc_linear",
        "sdttFI",
        Some(("update_map_assoc", "sdtI")),
    ),
    (
        "put_map_assoc_owned",
        "sdtI",
        Some(("update_map_assoc", "sdtI")),
    ),
    (
        "put_map_exact_linear",
        "sjdttFI",
        Some(("update_map_exact", "sjdtI")),
    ),
    (
        "put_map_exact_owned",
        "sjdtI",
        Some(("update_map_exact", "sjdtI")),
    ),
    ("set_uniq_map", "S", None),
];

/// The predicate of the rules that select them, ahead of erts' rules for the same instruction.
const PREDICATE: &str = "pred map_update_owned";

/// `opc[].name`: the instruction's name, then its operand types after `_` when it has any.
fn print_name(name: &str, types: &str) -> String {
    if types.is_empty() {
        name.to_owned()
    } else {
        format!("{name}_{types}")
    }
}

/// The stock spelling erts loads for an instruction of the listing; `None` for an instruction
/// erts has no counterpart of.
pub(crate) fn stock<'a>(name: &'a str, suffix: &'a str) -> Option<(&'a str, &'a str)> {
    SPECIFIC
        .iter()
        .find(|(ours, types, _)| *ours == name && *types == suffix)
        .map_or(Some((name, suffix)), |&(.., stock)| stock)
}

/// For the listing spelling of an instruction beyond erts, the spelling of the stock
/// instruction erts loads in its place (`None` inside: erts loads none); `None` for a stock
/// instruction.
pub(crate) fn stock_spelling(spelling: &str) -> Option<Option<String>> {
    SPECIFIC
        .iter()
        .find(|(ours, types, _)| print_name(ours, types) == spelling)
        .map(|&(.., stock)| stock.map(|(name, types)| print_name(name, types)))
}

/// The erts numbering of the generic (`gen`) and specific (`opc`) instructions of a
/// `erts_tables_dump`: each table without the instructions beyond erts, renumbered in order.
pub(crate) struct Numbering {
    generic: BTreeMap<u64, u64>,
    specific: BTreeMap<u64, u64>,
}

impl Numbering {
    pub(crate) fn of(tables: &str) -> Self {
        let renumber = |kind: &str, beyond: &dyn Fn(&str) -> bool| {
            let mut map = BTreeMap::new();
            for line in tables.lines() {
                let Some(rest) = line.strip_prefix(kind) else {
                    continue;
                };
                let (index, rest) = rest.split_once(' ').unwrap();
                let name = rest.split('"').nth(1).unwrap();
                if !beyond(name) {
                    let next = map.len() as u64;
                    map.insert(index.parse().unwrap(), next);
                }
            }
            map
        };
        Self {
            generic: renumber("gen ", &|name| GENERIC.contains(&name)),
            specific: renumber("opc ", &|name| {
                SPECIFIC
                    .iter()
                    .any(|(ours, types, _)| name == print_name(ours, types))
            }),
        }
    }

    /// The erts number of a generic instruction; an instruction beyond erts has none, and a
    /// program naming it can only belong to a rule beyond erts.
    fn generic(&self, index: &str) -> String {
        self.generic
            .get(&index.parse::<u64>().unwrap())
            .map_or_else(|| "beyond-erts".to_owned(), u64::to_string)
    }

    fn specific(&self, index: &str) -> String {
        match index.parse::<i64>().unwrap() {
            -1 => "-1".to_owned(),
            index => self.specific[&(index as u64)].to_string(),
        }
    }

    /// The `erts_tables_dump` erts' tables make: the lines of the instructions beyond erts
    /// removed, the others renumbered.
    pub(crate) fn tables(&self, tables: &str) -> String {
        let mut out = String::new();
        for line in tables.lines() {
            let words: Vec<&str> = line.split(' ').collect();
            let line = match words[0] {
                "gen" if !self.generic.contains_key(&words[1].parse().unwrap()) => continue,
                "opc" if !self.specific.contains_key(&words[1].parse().unwrap()) => continue,
                "gen" => {
                    // gen index "name" arity specific num_specific transform
                    let mut words = words.clone();
                    let index = self.generic(words[1]);
                    let specific = self.specific(words[4]);
                    words[1] = &index;
                    words[4] = &specific;
                    words.join(" ")
                }
                "opc" => {
                    let index = self.specific(words[1]);
                    let mut words = words.clone();
                    words[1] = &index;
                    words.join(" ")
                }
                "num_generic_ops" => format!("num_generic_ops {}", self.generic.len()),
                "num_specific_ops" => format!("num_specific_ops {}", self.specific.len()),
                _ => line.to_owned(),
            };
            out.push_str(&line);
            out.push('\n');
        }
        out
    }

    /// The `erts_programs_dump` erts' rules make: the programs of the generic instructions
    /// beyond erts and the rules that select, match or build them removed, the instruction
    /// numbers the other rules build renumbered.
    pub(crate) fn programs(&self, programs: &str) -> String {
        // KEY blocks of RULE sections, each section its header and instructions.
        let mut out = String::new();
        let mut skip_key = false;
        let mut rule: Vec<String> = Vec::new();
        let flush = |rule: &mut Vec<String>, out: &mut String| {
            // A rule beyond erts: selected by the predicate, or matching or building an
            // instruction beyond erts.
            if !rule.iter().any(|line| {
                line.trim_start().starts_with(PREDICATE) || line.ends_with(" beyond-erts")
            }) {
                for line in rule.iter() {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            rule.clear();
        };
        for line in programs.lines() {
            if let Some(key) = line.strip_prefix("KEY ") {
                flush(&mut rule, &mut out);
                skip_key = GENERIC.contains(&key.split('/').next().unwrap());
                if !skip_key {
                    out.push_str(line);
                    out.push('\n');
                }
                continue;
            }
            if skip_key {
                continue;
            }
            if line.starts_with("RULE ") {
                flush(&mut rule, &mut out);
                rule.push(line.to_owned());
                continue;
            }
            let words: Vec<&str> = line.split_whitespace().collect();
            let line = match words.as_slice() {
                [
                    op @ ("new_instr" | "commit_new_instr" | "next_instr" | "rename"),
                    index,
                ] => {
                    let indent = &line[..line.len() - line.trim_start().len()];
                    format!("{indent}{op} {}", self.generic(index))
                }
                // `skip_unless Op Rules`: the second instruction's number.
                ["skip_unless", index, rules] => {
                    let indent = &line[..line.len() - line.trim_start().len()];
                    format!("{indent}skip_unless {} {rules}", self.generic(index))
                }
                _ => line.to_owned(),
            };
            rule.push(line);
        }
        flush(&mut rule, &mut out);
        out
    }
}

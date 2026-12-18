//! The loader instructions and transformation rules Arinsal adds to erts' `tab/<arch>/ops.tab`:
//! the in-place map updates (`docs/runtime/maps-in-place-update.md`). The tests that compare
//! the loader with erts (the tables and programs `beam_makeops` generates, the instructions a
//! module loads into) remove exactly these and compare everything else exactly.

use std::collections::BTreeMap;

/// The generic instructions `ops.tab` declares beyond erts.
pub(crate) const GENERIC: [&str; 6] = [
    "call_maps_put_owned",
    "call_maps_update_owned",
    "i_put_map_assoc_owned",
    "i_put_map_exact_owned",
    "put_map_assoc_owned",
    "put_map_exact_owned",
];

/// The specific instructions beyond erts, each with the stock instruction (and its operand
/// types) that erts loads in its place.
pub(crate) const SPECIFIC: [(&str, &str, &str, &str); 4] = [
    ("call_maps_put_owned", "e", "call_light_bif", "be"),
    ("call_maps_update_owned", "e", "call_light_bif", "be"),
    ("put_map_assoc_owned", "sdtI", "update_map_assoc", "sdtI"),
    ("put_map_exact_owned", "sjdtI", "update_map_exact", "sjdtI"),
];

/// The predicate of the rules that select them, ahead of erts' rules for the same instruction.
const PREDICATE: &str = "pred map_update_owned";

/// The stock spelling erts loads for an instruction of the listing.
pub(crate) fn stock<'a>(name: &'a str, suffix: &'a str) -> (&'a str, &'a str) {
    SPECIFIC
        .iter()
        .find(|(owned, types, _, _)| *owned == name && *types == suffix)
        .map_or((name, suffix), |&(_, _, stock, types)| (stock, types))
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
                    .any(|(owned, types, ..)| name == format!("{owned}_{types}"))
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
    /// beyond erts and the rules that select them removed, the instruction numbers the other
    /// rules build renumbered.
    pub(crate) fn programs(&self, programs: &str) -> String {
        // KEY blocks of RULE sections, each section its header and instructions.
        let mut out = String::new();
        let mut skip_key = false;
        let mut rule: Vec<String> = Vec::new();
        let flush = |rule: &mut Vec<String>, out: &mut String| {
            if !rule
                .iter()
                .any(|line| line.trim_start().starts_with(PREDICATE))
            {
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
                _ => line.to_owned(),
            };
            rule.push(line);
        }
        flush(&mut rule, &mut out);
        out
    }
}

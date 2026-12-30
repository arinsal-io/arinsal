//! `load_nif` of random libraries against erl 29.1.1: entries that name no function, a function
//! outside `-nifs`, the same function twice or illegal flags, in any order; `load` and `upgrade`
//! callbacks that refuse; libraries loaded from `-on_load`, also from one that fails; a second
//! load, an upgrade, a load from old code, and the purge of the old library. Every result,
//! error text and stack trace of a case is compared (docs/runtime/code-changes.md).
//!
//! A table with several faults names the first one erl finds: per entry, in the order of the
//! table, the function that does not exist, then the one outside `-nifs`, then the flags, then
//! the entry that repeats an earlier one. The tables of the last test have many faults each.
//!
//! The cases keep away from the two programs that end OTP: no process waits in a function that
//! is replaced, and erl calls a new NIF half a second after its `load_nif`.

use super::nif_dynamic::{compile_so, work_dir};
use arinsal_difftest::child::CommandExt as _;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> usize {
        (self.next() % n) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

struct Function {
    arity: usize,
    declared: bool,
}

/// One entry of a library's `ErlNifFunc` table.
struct Entry {
    name: String,
    arity: usize,
    flags: u32,
    /// The function of the module that the entry returns the number of.
    index: usize,
}

struct Library {
    entries: Vec<Entry>,
    load_result: i32,
    /// `None`: the library has no `upgrade` callback.
    upgrade_result: Option<i32>,
}

enum OnLoad {
    No,
    Succeeds,
    /// The library is loaded, then `on_load` fails.
    Fails,
}

struct Case {
    module: String,
    functions: Vec<Function>,
    nifs_attribute: bool,
    on_load: OnLoad,
    libraries: [Library; 2],
}

/// How often, in percent, a table is faulty, and an entry of a faulty table names any function
/// of the module, no function, another arity, or illegal flags.
struct Faults {
    table: u64,
    any_function: u64,
    unknown: u64,
    other_arity: u64,
    flags: u64,
}

const SOME_FAULTS: Faults = Faults {
    table: 45,
    any_function: 35,
    unknown: 12,
    other_arity: 12,
    flags: 20,
};

/// Most entries have a fault, and many have two.
const MANY_FAULTS: Faults = Faults {
    table: 100,
    any_function: 70,
    unknown: 15,
    other_arity: 15,
    flags: 45,
};

fn library(
    rng: &mut Rng,
    functions: &[Function],
    nifs_attribute: bool,
    faults: &Faults,
) -> Library {
    let replaceable: Vec<usize> = (0..functions.len())
        .filter(|&i| !nifs_attribute || functions[i].declared)
        .collect();
    let faulty = rng.chance(faults.table);
    let mut entries = Vec::new();
    for _ in 0..1 + rng.below(functions.len() as u64 + 1) {
        let index = if faulty && rng.chance(faults.any_function) || replaceable.is_empty() {
            // Any function, also one outside `-nifs` or one already in the table.
            rng.below(functions.len() as u64)
        } else {
            let fresh: Vec<usize> = replaceable
                .iter()
                .copied()
                .filter(|&i| entries.iter().all(|e: &Entry| e.index != i))
                .collect();
            match fresh.len() {
                0 => break,
                n => fresh[rng.below(n as u64)],
            }
        };
        let unknown = faulty && rng.chance(faults.unknown);
        let other_arity = faulty && rng.chance(faults.other_arity);
        entries.push(Entry {
            name: if unknown {
                "no_such_function".to_owned()
            } else {
                format!("f{index}")
            },
            arity: functions[index].arity + usize::from(other_arity),
            flags: if faulty && rng.chance(faults.flags) {
                [3, 4, 8][rng.below(3)]
            } else {
                [0, 0, 0, 1, 2][rng.below(5)]
            },
            index,
        });
    }
    Library {
        entries,
        load_result: if rng.chance(12) { 7 } else { 0 },
        upgrade_result: match rng.below(8) {
            0 => None,
            1 => Some(3),
            _ => Some(0),
        },
    }
}

fn case(rng: &mut Rng, module: String, faults: &Faults) -> Case {
    let nifs_attribute = rng.chance(60);
    let functions: Vec<Function> = (0..2 + rng.below(4))
        .map(|_| Function {
            arity: rng.below(3),
            declared: rng.chance(70),
        })
        .collect();
    let libraries = [
        library(rng, &functions, nifs_attribute, faults),
        library(rng, &functions, nifs_attribute, faults),
    ];
    Case {
        module,
        nifs_attribute,
        on_load: match rng.below(10) {
            0..=5 => OnLoad::No,
            6..=8 => OnLoad::Succeeds,
            _ => OnLoad::Fails,
        },
        functions,
        libraries,
    }
}

fn erlang_source(case: &Case) -> String {
    let mut source = format!("-module({}).\n", case.module);
    let name_arity = |(i, f): (usize, &Function)| format!("f{i}/{}", f.arity);
    let all: Vec<String> = case.functions.iter().enumerate().map(name_arity).collect();
    if case.nifs_attribute {
        let declared: Vec<String> = case
            .functions
            .iter()
            .enumerate()
            .filter(|(_, f)| f.declared)
            .map(name_arity)
            .collect();
        writeln!(source, "-nifs([{}]).", declared.join(", ")).unwrap();
    }
    writeln!(source, "-export([load/2, hold/1, {}]).", all.join(", ")).unwrap();
    let on_load = match case.on_load {
        OnLoad::No => None,
        OnLoad::Succeeds => Some("ok"),
        OnLoad::Fails => Some("refused"),
    };
    if let Some(result) = on_load {
        write!(
            source,
            "-on_load(init/0).\n\
             init() ->\n    \
             Result = erlang:load_nif(persistent_term:get({{?MODULE, so}}), 5),\n    \
             persistent_term:put({{?MODULE, on_load}}, Result),\n    {result}.\n"
        )
        .unwrap();
    }
    source.push_str("load(So, Info) -> erlang:load_nif(So, Info).\n");
    source.push_str(
        "hold(Main) -> Main ! {self(), held}, \
         receive {load, So, Info} -> Main ! {self(), loaded, load(So, Info)} end.\n",
    );
    for (i, function) in case.functions.iter().enumerate() {
        let args = ["A", "B"][..function.arity].join(", ");
        writeln!(source, "f{i}({args}) -> {{erl, {i}, [{args}]}}.").unwrap();
    }
    source
}

fn c_source(case: &Case, generation: usize) -> String {
    let library = &case.libraries[generation];
    let mut source = format!(
        r#"
#include <erl_nif.h>

static void destroy(ErlNifEnv *env, void *object) {{ (void)env; (void)object; }}

static int open_type(ErlNifEnv *env) {{
    return enif_open_resource_type(env, NULL, "nif_load_random", destroy,
                                   ERL_NIF_RT_CREATE | ERL_NIF_RT_TAKEOVER, NULL) != NULL;
}}

static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {{
    int value = 0, *data;
    enif_get_int(env, info, &value);
    if (!open_type(env) || {load_result} != 0) return {load_result} != 0 ? {load_result} : 99;
    data = enif_alloc(sizeof(int));
    *data = value + {generation};
    *priv = data;
    return 0;
}}

static int upgrade(ErlNifEnv *env, void **priv, void **old_priv, ERL_NIF_TERM info) {{
    int value = 0, *data;
    enif_get_int(env, info, &value);
    if (!open_type(env) || {upgrade_result} != 0) return {upgrade_result} != 0 ? {upgrade_result} : 99;
    data = enif_alloc(sizeof(int));
    *data = *(int *)*old_priv + 1000 + value;
    *priv = data;
    return 0;
}}

static void unload(ErlNifEnv *env, void *priv) {{ (void)env; enif_free(priv); }}

static ERL_NIF_TERM answer(ErlNifEnv *env, int index, int argc, const ERL_NIF_TERM argv[]) {{
    if (argc > 0 && enif_is_identical(argv[0], enif_make_atom(env, "raise")))
        return enif_make_badarg(env);
    return enif_make_tuple4(env, enif_make_atom(env, "nif"), enif_make_int(env, {generation}),
                            enif_make_int(env, index),
                            enif_make_int(env, *(int *)enif_priv_data(env)));
}}
"#,
        load_result = library.load_result,
        upgrade_result = library.upgrade_result.unwrap_or(0),
        generation = generation + 1,
    );
    for index in 0..case.functions.len() {
        writeln!(
            source,
            "static ERL_NIF_TERM f{index}(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) \
             {{ return answer(env, {index}, argc, argv); }}"
        )
        .unwrap();
    }
    source.push_str("static ErlNifFunc functions[] = {\n");
    for entry in &library.entries {
        writeln!(
            source,
            "    {{\"{}\", {}, f{}, {}}},",
            entry.name, entry.arity, entry.index, entry.flags
        )
        .unwrap();
    }
    let upgrade = if library.upgrade_result.is_some() {
        "upgrade"
    } else {
        "NULL"
    };
    writeln!(
        source,
        "}};\nERL_NIF_INIT({}, functions, load, NULL, {upgrade}, unload)",
        case.module
    )
    .unwrap();
    source
}

fn erlc(dir: &Path, files: &[std::path::PathBuf]) {
    let status = Command::new("erlc")
        .arg("-o")
        .arg(dir)
        .args(files)
        .status_polled()
        .expect("erlc");
    assert!(status.success(), "erlc");
}

fn assert_random_libraries_match_erl(seed: u64, cases: usize, flags: &[&str]) {
    let dir = work_dir(&format!("load-random-{seed}"));
    let mut rng = Rng(seed);
    let mut sources = vec![dir.join("nif_load_random.erl")];
    std::fs::write(&sources[0], include_str!("nif_load_random.erl")).expect("write driver");
    let mut terms = Vec::new();
    for number in 0..cases {
        let case = case(
            &mut rng,
            format!("nif_load_random_{seed}_{number}"),
            &SOME_FAULTS,
        );
        let file = dir.join(format!("{}.erl", case.module));
        std::fs::write(&file, erlang_source(&case)).expect("write module");
        sources.push(file);
        let libraries: Vec<String> = (0..2)
            .map(|generation| {
                let name = format!("{}_{}", case.module, generation + 1);
                let library = compile_so(&dir, &name, &c_source(&case, generation));
                format!("{library:?}")
            })
            .collect();
        let functions: Vec<String> = case
            .functions
            .iter()
            .enumerate()
            .map(|(i, f)| format!("{{f{i}, {}}}", f.arity))
            .collect();
        terms.push(format!(
            "{{{}, [{}], {}, {}}}",
            case.module,
            functions.join(", "),
            libraries[0],
            libraries[1]
        ));
    }
    erlc(&dir, &sources);
    let run = |wait: u32| format!("nif_load_random:run([{}], {wait})", terms.join(", "));
    let expected =
        crate::common::eval_once(Path::new("erl"), &[], &dir, &run(500)).expect("reference erl");
    let actual = crate::common::peer_eval_dir(flags, &dir, &run(0));
    similar_asserts::assert_eq!(expected, actual, "seed {seed} {flags:?}");
}

#[test]
fn random_libraries_load_upgrade_and_purge_as_in_erl() {
    assert_random_libraries_match_erl(1, 24, &[]);
}

#[test]
fn random_libraries_on_one_scheduler_as_in_erl() {
    assert_random_libraries_match_erl(2, 24, &["+S", "1:1"]);
}

/// With frame pointers the entry of a function is longer.
#[test]
fn random_libraries_with_frame_pointers_as_in_erl() {
    assert_random_libraries_match_erl(3, 24, &["+JPperf", "true"]);
}

/// Only the first load of each module: nothing calls a NIF, so many tables fit into one node.
#[test]
fn random_tables_with_many_faults_report_the_first_one_as_in_erl() {
    let seed = 4;
    let dir = work_dir(&format!("load-random-{seed}"));
    let mut rng = Rng(seed);
    let mut sources = vec![dir.join("nif_load_random.erl")];
    std::fs::write(&sources[0], include_str!("nif_load_random.erl")).expect("write driver");
    let mut terms = Vec::new();
    for number in 0..160 {
        let mut case = case(
            &mut rng,
            format!("nif_load_random_{seed}_{number}"),
            &MANY_FAULTS,
        );
        case.on_load = OnLoad::No;
        let file = dir.join(format!("{}.erl", case.module));
        std::fs::write(&file, erlang_source(&case)).expect("write module");
        sources.push(file);
        let library = compile_so(&dir, &format!("{}_1", case.module), &c_source(&case, 0));
        terms.push(format!("{{{}, {library:?}}}", case.module));
    }
    erlc(&dir, &sources);
    let run = format!("nif_load_random:tables([{}])", terms.join(", "));
    let expected =
        crate::common::eval_once(Path::new("erl"), &[], &dir, &run).expect("reference erl");
    let actual = crate::common::peer_eval_dir(&[], &dir, &run);
    similar_asserts::assert_eq!(expected, actual);
}

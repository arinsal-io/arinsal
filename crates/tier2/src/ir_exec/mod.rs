//! An interpreter of the IR, independent of the passes and of code generation: it runs a function
//! as built and after every pass on the same arguments, and compares the results, the operation
//! that raises, the calls that leave and the order of the sends.
//!
//! The IR as built (before any pass) stands for the baseline. The IR after a pass may leave for the
//! baseline anywhere; the interpreter then continues the built IR from the same baseline
//! instruction with exactly the registers the exit restores. So every exit is compared by what
//! the baseline computes from it, and a run may be made to leave at the n-th operation that can
//! (`Optimized::exit_at`), also where its operands would never fail.
//!
//! On the way it checks every value against the types the passes proved for it, every block's
//! facts, the facts every instruction of the region is emitted with, and every bounds check the
//! passes removed.

mod false_ranges;
mod machine;
mod region;
mod value;

use self::machine::{Machine, Optimized, Outcome, Program, Stop};
use self::region::Region;
use self::value::{V, atom, from_term, int, list};
use crate::build::ModuleIndex;
use crate::codegen::bs_cursor::insert_cursors;
use crate::codegen::bs_peel::peel_loop_start_match;
use crate::codegen::bs_position::sink_positions;
use crate::codegen::homes::HomePlan;
use crate::codegen::{region_candidate, with_cons_loop};
use crate::image::ReplayedModule;
use arinsal_beamasm::common::types::ArgType;
use arinsal_beamops::{CoverageMode, LoaderState};
use arinsal_opt_ir::{BsSize, Const, FunctionIr, IrOp};
use arinsal_test_child::CommandExt as _;
use arinsal_tier2_rt::Speculation;
use num_traits::ToPrimitive;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The replay of `beam` with its literals bound, and its string table.
fn replay(beam: &[u8]) -> (ReplayedModule, arinsal_term::LiteralAreaOwner, Vec<u8>) {
    arinsal_vm::nif_test_support::erl_init_test_runtime();
    let jit = arinsal_vm::erts_bga();
    let mut stp = Box::new(LoaderState::new());
    let chunks = arinsal_beamops::beamfile_read(beam, &mut stp.beam).expect("BEAM file");
    arinsal_beamjit::beam_load_prepare_emit(jit, &mut stp, None, false, CoverageMode::None)
        .expect("prepare emission");
    arinsal_beamjit::load_code(&mut stp, beam).expect("emit");
    let area = arinsal_beam::beamfile_move_literals(&mut stp.beam);
    let source = arinsal_beamops::capture_tier2_source(&stp.beam, &chunks, area.range());
    arinsal_beamjit::beamasm_delete_assembler(&mut stp);
    let checksum = stp.beam.checksum;
    let strings = stp.strings(beam).to_vec();
    let mut replayed = ReplayedModule::new(jit, &source, checksum, false, CoverageMode::None, None);
    replayed.bind_literals(area.range().0);
    (replayed, area, strings)
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

/// What a function compares its arguments with.
struct Shapes {
    /// Its constants.
    pool: Vec<V>,
    /// The fields it reads from binaries: their width, and the value it matches, if any.
    fields: Vec<(usize, Option<u64>)>,
}

impl Shapes {
    fn of(ir: &FunctionIr, constant: impl Fn(Const) -> Option<V>) -> Self {
        let pool = ir.consts.iter().filter_map(|&(_, c)| constant(c)).collect();
        let fields = ir
            .blocks
            .iter()
            .flat_map(|blk| &blk.insts)
            .filter_map(|inst| match inst.op {
                IrOp::BsGetInteger {
                    size: BsSize::ConstBits(bits),
                    ..
                }
                | IrOp::BsSkip {
                    size: BsSize::ConstBits(bits),
                    ..
                } if bits <= 64 => Some((bits as usize, None)),
                IrOp::BsMatchEq { bits, value, .. } if bits <= 64 => {
                    Some((bits as usize, Some(value)))
                }
                _ => None,
            })
            .collect();
        Self { pool, fields }
    }

    /// A binary of the fields the function reads, their values mostly those it compares with.
    fn binary(&self, rng: &mut Rng) -> V {
        let mut bits = Vec::new();
        for _ in 0..rng.below(10) {
            let (width, value) = match self.fields.len() {
                0 => (8, None),
                n => self.fields[rng.below(n)],
            };
            let value = value.unwrap_or_else(|| match (rng.below(4), self.pool.len()) {
                (0, _) => rng.below(1 << 16) as u64,
                (1.., n @ 1..) => match &self.pool[rng.below(n)] {
                    V::Int(i) => i.to_i64().unwrap_or(1) as u64,
                    _ => rng.below(4) as u64,
                },
                _ => rng.below(4) as u64,
            });
            bits.extend((0..width).rev().map(|k| value >> k & 1 == 1));
        }
        V::Bits(Rc::new(bits))
    }
}

/// The leaves of one argument list.
struct Leaves {
    /// Whether they are all small numbers, which arithmetic takes and comparisons often find equal.
    plain: bool,
    used: Vec<V>,
}

/// A leaf term; often one the arguments already hold, so that comparisons succeed.
fn leaf(rng: &mut Rng, shapes: &Shapes, used: &mut Leaves) -> V {
    if used.plain {
        return int(rng.below(5) as i64);
    }
    if !used.used.is_empty() && rng.below(3) == 0 {
        return used.used[rng.below(used.used.len())].clone();
    }
    let v = fresh_leaf(rng, &shapes.pool);
    used.used.push(v.clone());
    v
}

fn fresh_leaf(rng: &mut Rng, pool: &[V]) -> V {
    const BORDER: i64 = 1 << 59;
    match rng.below(12) {
        0..4 => int(rng.below(9) as i64 - 3),
        4 => [int(BORDER - 1), int(-BORDER), int(BORDER), int(1 << 31)][rng.below(4)].clone(),
        5 => V::Float([0.0, -0.0, 1.0, 2.5, 1e18][rng.below(5)]),
        6 => atom(["true", "false", "undefined", "a"][rng.below(4)]),
        7 => V::Nil,
        _ if !pool.is_empty() => pool[rng.below(pool.len())].clone(),
        _ => int(1),
    }
}

fn argument(rng: &mut Rng, shapes: &Shapes, used: &mut Leaves, depth: usize) -> V {
    match rng.below(if depth == 0 { 1 } else { 8 }) {
        0..3 => leaf(rng, shapes, used),
        3..6 => {
            // Mostly of one shape, as real lists are.
            let (len, same) = (rng.below(7), rng.below(3) != 0);
            let shape = rng.below(3);
            let elems: Vec<V> = (0..len)
                .map(|_| match (same, shape) {
                    (true, 0) => leaf(rng, shapes, used),
                    (true, 1) => V::Tuple(Rc::new(vec![
                        leaf(rng, shapes, used),
                        leaf(rng, shapes, used),
                    ])),
                    _ => argument(rng, shapes, used, depth - 1),
                })
                .collect();
            let tail = if rng.below(12) == 0 {
                leaf(rng, shapes, used)
            } else {
                V::Nil
            };
            list(elems.into_iter(), tail)
        }
        6 => {
            let n = rng.below(4);
            V::Tuple(Rc::new(
                (0..n)
                    .map(|_| argument(rng, shapes, used, depth - 1))
                    .collect(),
            ))
        }
        _ if !shapes.fields.is_empty() && rng.below(4) != 0 => shapes.binary(rng),
        _ => {
            let bits = rng.below(7) * 8 + if rng.below(6) == 0 { rng.below(8) } else { 0 };
            let dense = rng.below(3);
            V::Bits(Rc::new(
                (0..bits).map(|_| rng.below(4) < dense + 1).collect(),
            ))
        }
    }
}

/// The IR after each pass, in the order of the pipeline.
struct Stages {
    irs: Vec<(&'static str, FunctionIr)>,
    plan: Option<Region>,
    /// Whether the install rule admits the region.
    installed: bool,
    /// Passes of the type propagation until it settled.
    rounds: usize,
}

fn stages(index: &ModuleIndex, replayed: &ReplayedModule, function: usize) -> Option<Stages> {
    let (built, stats) = index
        .build_function_with_stats(&replayed.image, function)
        .ok()?;
    let looped = with_cons_loop(built.clone(), Speculation::Ranges);
    let peeled = peel_loop_start_match(&looped);
    let (sunk, _) = sink_positions(&peeled);
    let (last, plan) = match insert_cursors(&sunk) {
        Ok((ir, exits)) => {
            let plan = HomePlan::build_with_cursor_exits(&ir, exits)
                .ok()
                .map(|homes| Region::new(&ir, homes));
            (Some(ir), plan)
        }
        Err(_) => (None, None),
    };
    let mut irs = vec![("facts", built)];
    if looped.cons_loop.is_some() {
        irs.push(("cons_loop", looped.clone()));
    }
    if peeled != looped {
        irs.push(("bs_peel", peeled.clone()));
    }
    if sunk != peeled {
        irs.push(("bs_position", sunk));
    }
    if let (Some(last), Some(_)) = (last, &plan) {
        irs.push(("region", last));
    }
    for (pass, ir) in &irs {
        ir.verify()
            .unwrap_or_else(|e| panic!("after {pass}: {e:?}"));
    }
    Some(Stages {
        irs,
        installed: plan.is_some()
            && region_candidate(replayed, function, index, Speculation::Ranges).is_ok(),
        plan,
        rounds: stats.loop_fixpoint_iters,
    })
}

/// What a corpus exercised.
#[derive(Default)]
struct Coverage {
    /// Compared runs per pass.
    runs: BTreeMap<&'static str, usize>,
    /// Runs that left for the baseline.
    exits: usize,
    skipped: BTreeMap<&'static str, usize>,
    ops: BTreeMap<String, u64>,
    /// What installed regions ran, and what they left to the baseline.
    region_ops: BTreeMap<String, [u64; 2]>,
    rounds: usize,
}

/// Runs every exported function of `beam` on `tries` argument lists through every stage; returns
/// the first difference. With `claim`, the stages are built with this type for every register and
/// what they are compared with without a type.
fn compare_module(
    beam: &[u8],
    claim: Option<ArgType>,
    tries: usize,
    seed: u64,
    seen: &mut Coverage,
) -> Result<(), String> {
    let (mut replayed, _area, strings) = replay(beam);
    let (mut claimed, _claimed_area, _) = replay(beam);
    if let Some(ty) = claim {
        // Entry 0 is the one of an operand without a type.
        replayed.image.types[1..].fill(ArgType::ANY);
        claimed.image.types[1..].fill(ty);
    }
    let index = ModuleIndex::new(&replayed.image);
    let claimed_index = ModuleIndex::new(&claimed.image);
    let functions = replayed.image.functions.len();
    let program = Program {
        reference: (0..functions)
            .filter_map(|f| {
                let ir = index.build_unoptimized(&replayed.image, f).ok()?;
                Some((ir.entry_label, Rc::new(ir)))
            })
            .collect(),
        replayed: &replayed,
        strings: &strings,
    };
    let exported: Vec<u32> = replayed
        .stp
        .beam
        .exports
        .entries()
        .iter()
        .map(|e| e.label as u32)
        .collect();
    for f in 0..functions {
        let label = replayed.image.functions[f].entry_label;
        let (Some(reference), true) = (program.reference.get(&label), exported.contains(&label))
        else {
            continue;
        };
        let Some(stages) = stages(&claimed_index, &claimed, f) else {
            continue;
        };
        seen.rounds = seen.rounds.max(stages.rounds);
        let shapes = Shapes::of(reference, |c| match c {
            Const::Immed(w) => Some(value::immed(w)).filter(|v| !matches!(v, V::Word)),
            Const::Literal(i) => Some(from_term(arinsal_beam::beamfile_get_literal(
                &replayed.stp.beam,
                i,
            )))
            .filter(|v| !matches!(v, V::Opaque(_))),
            _ => None,
        });
        let mut rng = Rng(seed ^ u64::from(label) << 32);
        // Argument lists that took a path of the function no earlier one took: most later ones
        // change one argument of theirs, so that runs get past tests random terms rarely pass.
        let mut kept: Vec<Vec<V>> = Vec::new();
        let mut paths = BTreeSet::new();
        for _ in 0..tries {
            let mut used = Leaves {
                plain: rng.below(2) == 0,
                used: Vec::new(),
            };
            let args: Vec<V> = if kept.is_empty() || rng.below(4) == 0 {
                (0..reference.arity)
                    .map(|_| argument(&mut rng, &shapes, &mut used, 2))
                    .collect()
            } else {
                let mut args = kept[rng.below(kept.len())].clone();
                args.iter().for_each(|arg| leaves(arg, &mut used.used));
                if !args.is_empty() {
                    let changed = rng.below(args.len());
                    args[changed] = if rng.below(2) == 0 {
                        argument(&mut rng, &shapes, &mut used, 2)
                    } else {
                        tweak(&mut rng, &args[changed], &shapes, &mut used)
                    };
                }
                args
            };
            let taken = compare(&program, reference, &stages, &args, &mut rng, seen)?;
            let known = paths.len();
            paths.extend(taken);
            if paths.len() > known {
                kept.push(args);
            }
        }
    }
    Ok(())
}

/// `v` with one leaf changed, one element dropped or one doubled.
fn tweak(rng: &mut Rng, v: &V, shapes: &Shapes, used: &mut Leaves) -> V {
    match v {
        V::Cons(c) => match rng.below(8) {
            0 => c.1.clone(),
            1 => V::Cons(Rc::new((c.0.clone(), v.clone()))),
            2..5 => V::Cons(Rc::new((tweak(rng, &c.0, shapes, used), c.1.clone()))),
            _ => V::Cons(Rc::new((c.0.clone(), tweak(rng, &c.1, shapes, used)))),
        },
        V::Tuple(e) if !e.is_empty() => {
            let mut e = e.to_vec();
            let k = rng.below(e.len());
            e[k] = tweak(rng, &e[k], shapes, used);
            V::Tuple(Rc::new(e))
        }
        V::Bits(b) if !b.is_empty() => {
            let mut b = b.to_vec();
            let k = rng.below(b.len());
            b[k] = !b[k];
            V::Bits(Rc::new(b))
        }
        V::Nil if rng.below(2) == 0 => V::Nil,
        V::Nil => V::Cons(Rc::new((leaf(rng, shapes, used), V::Nil))),
        _ => leaf(rng, shapes, used),
    }
}

/// The leaves of `v`.
fn leaves(v: &V, out: &mut Vec<V>) {
    match v {
        V::Cons(c) => {
            leaves(&c.0, out);
            leaves(&c.1, out);
        }
        V::Tuple(e) => e.iter().for_each(|e| leaves(e, out)),
        V::Bits(_) => {}
        leaf => out.push(leaf.clone()),
    }
}

/// Compares every stage's run on `args` with the reference's; returns the reference's path.
fn compare(
    program: &Program<'_>,
    reference: &FunctionIr,
    stages: &Stages,
    args: &[V],
    rng: &mut Rng,
    seen: &mut Coverage,
) -> Result<machine::Taken, String> {
    let mut none = BTreeMap::new();
    let name = value::atom_text(reference.function);
    let mut machine = Machine::new(program, &mut none);
    let expected: Outcome = match machine.call(reference, args, None) {
        Ok(end) => end,
        Err(Stop::Skipped(why)) => {
            *seen.skipped.entry(why).or_default() += 1;
            return Ok(BTreeSet::new());
        }
        Err(Stop::Broken(what)) => return Err(format!("{name} as built: {what}: {args:?}")),
    };
    let events = std::mem::take(&mut machine.events);
    let taken = std::mem::take(&mut machine.taken);
    for (pass, ir) in &stages.irs {
        let plan = (*pass == "region").then(|| stages.plan.as_ref().expect("the region's plan"));
        // Once as it runs, then leaving at random operations.
        for exit_at in [None, Some(1 + rng.below(8)), Some(1 + rng.below(60))] {
            let how = Optimized {
                ir,
                reference,
                plan,
                exit_at,
            };
            let mut machine = Machine::new(program, &mut seen.ops);
            if plan.is_some() && stages.installed {
                machine.region_ops = Some(&mut seen.region_ops);
            }
            let got = machine.call(ir, args, Some(how));
            match got {
                Ok(got) if got == expected && machine.events == events => {
                    seen.exits += machine.exits;
                    *seen.runs.entry(pass).or_default() += 1;
                }
                Err(Stop::Skipped(why)) => *seen.skipped.entry(why).or_default() += 1,
                got => {
                    return Err(format!(
                        "{name}/{} after {pass}, exit at {exit_at:?}\n  args     {args:?}\n  \
                         expected {expected:?} {events:?}\n  got      {got:?} {:?}",
                        args.len(),
                        machine.events
                    ));
                }
            }
        }
    }
    Ok(taken)
}

/// The modules compiled into `dir`, by name.
fn compiled(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut beams: Vec<_> = files(dir, "beam")
        .iter()
        .map(|path| {
            (
                path.display().to_string(),
                std::fs::read(path).expect("module"),
            )
        })
        .collect();
    beams.sort();
    beams
}

fn files(dir: &Path, extension: &str) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .expect("directory")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == extension))
        .collect()
}

/// Compiles the sources in `dir` with the reference `erlc`.
fn compile(dir: &Path, out: &Path) -> Vec<(String, Vec<u8>)> {
    let mut erlc = arinsal_test_child::timeout();
    erlc.args(["120", "erlc", "-W0", "-o"]);
    let output = erlc
        .arg(out)
        .args(files(dir, "erl"))
        .output_polled()
        .expect("erlc");
    assert!(output.status.success(), "erlc: {output:?}");
    compiled(out)
}

/// Runs `body` with the stack the interpreter's recursion needs.
fn with_stack(body: impl FnOnce() + Send + 'static) {
    let thread = std::thread::Builder::new().stack_size(1 << 30);
    if let Err(panic) = thread.spawn(body).expect("thread").join() {
        std::panic::resume_unwind(panic);
    }
}

fn compare_all(beams: &[(String, Vec<u8>)], tries: usize) -> Coverage {
    let mut seen = Coverage::default();
    let differences: Vec<String> = beams
        .iter()
        .filter_map(|(name, beam)| {
            let difference = compare_module(beam, None, tries, 1, &mut seen).err()?;
            Some(format!("{name}: {difference}"))
        })
        .collect();
    println!(
        "{} modules: at most {} rounds of types, runs {:?}, exits {}, skipped {:?}, operations {:?}, installed regions (run, left) {:?}",
        beams.len(),
        seen.rounds,
        seen.runs,
        seen.exits,
        seen.skipped,
        seen.ops,
        seen.region_ops
    );
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    seen
}

/// `tests/fixtures/ir_exec`: modules of `tier2_fuzz generate` and one by hand. Every pass changes
/// some of them, and every operation the region lowers runs.
#[test]
fn passes_keep_what_generated_functions_compute() {
    with_stack(|| {
        let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ir_exec");
        let test = std::env::current_exe().expect("test binary");
        let out = test.with_file_name("ir_exec_beams");
        std::fs::create_dir_all(&out).expect("output directory");
        let beams = compile(&sources, &out);
        let seen = compare_all(&beams, 100);
        for pass in ["facts", "cons_loop", "bs_peel", "bs_position", "region"] {
            assert!(
                seen.runs.get(pass).is_some_and(|&runs| runs >= 100),
                "{pass} is not covered"
            );
        }
        for op in [
            "Arith",
            "BsCursorCommit",
            "BsCursorLoad",
            "BsEnsureAtLeast",
            "BsGetInteger",
            "BsGetPosition",
            "BsMatchEq",
            "BsSetPosition",
            "BsSkip",
            "ConsCell",
            "GetTupleElement",
            "Guard",
            "GuardBif",
            "MulAdd",
            "PureBif",
            "Switch",
            "UnaryArith",
        ] {
            assert!(seen.ops.contains_key(op), "{op} is not covered");
        }
        // What installed regions run themselves or through the baseline's code, and what they
        // reach and leave to the baseline.
        for op in [
            "BsGetBinary",
            "BsInitWritable",
            "IsTaggedTuple",
            "bif abs",
            "bif binary_part",
            "construct append",
            "construct float",
            "construct integer",
            "construct string",
            "construct utf16",
            "construct utf32",
            "construct utf8",
        ] {
            let ran = seen.region_ops.get(op).map_or(0, |by| by[0]);
            assert!(ran > 0, "no installed region runs {op}");
        }
        for op in [
            "Apply",
            "BsGetFloat",
            "BsGetTail",
            "BsGetUtf16",
            "BsGetUtf8",
            "BsMatchString",
            "BsSkipUtf16",
            "BsSkipUtf8",
            "BsValidateUnicodeRetract",
            "CallFun",
            "Div",
            "Send",
            "value IsNeExact",
        ] {
            let left = seen.region_ops.get(op).map_or(0, |by| by[1]);
            assert!(left > 0, "no installed region reaches {op}");
        }
    });
}

/// Real functions: the list, set and text modules of the reference's `stdlib`.
#[test]
fn passes_keep_what_stdlib_computes() {
    with_stack(|| {
        let mut erl = arinsal_test_child::timeout();
        erl.args(["30", "erl", "-noshell", "-eval"]);
        erl.arg("io:put_chars(code:lib_dir(stdlib)), halt().");
        let output = erl.output_polled().expect("erl");
        assert!(output.status.success(), "erl: {output:?}");
        let ebin = PathBuf::from(String::from_utf8(output.stdout).expect("path")).join("ebin");
        let beams: Vec<_> = [
            "base64",
            "calendar",
            "erl_scan",
            "gb_sets",
            "json",
            "lists",
            "orddict",
            "ordsets",
            "proplists",
            "queue",
            "string",
            "uri_string",
        ]
        .iter()
        .map(|name| {
            let beam = std::fs::read(ebin.join(name).with_extension("beam")).expect("module");
            ((*name).to_owned(), beam)
        })
        .collect();
        let seen = compare_all(&beams, 60);
        assert!(seen.runs["cons_loop"] >= 100, "{:?}", seen.runs);
    });
}

/// The modules compiled into `tmp/ir_exec` of the checkout: a long run by hand.
#[test]
#[ignore = "runs over modules put into tmp/ir_exec by hand"]
fn passes_keep_what_a_corpus_computes() {
    with_stack(|| {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tmp/ir_exec");
        compare_all(&compiled(&dir), 200);
    });
}

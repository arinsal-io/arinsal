//! The x86 code of modules loaded on this node through the real loader (`load_code` with the
//! transformation engine and the node's `beam_load_emit_op`, `x86_load_spans`): the code
//! header of erts/emulator/beam/jit/x86/beam_asm_module.cpp / jit/beam_jit_common.cpp
//! (`codegen`, `getCode`) and the emitters, byte-compared with erts' own code
//! (`erl +JDdump true`), OTP-29.1.1.

use arinsal_test_child::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use arinsal_beamasm::beam_asm_module::BeamCodeHeader;
use arinsal_beamasm::jdump::{
    erts_beams, erts_dump, erts_dump_boot_args, erts_dump_of, full_dump_blocks,
    matches_with_global_jumps_at, module_code_lines,
};
use arinsal_term::Term;
use similar_asserts::assert_eq;

use crate::x86_load_spans::OpSpan;

const SOURCE: &str = include_str!("../../../beamasm/tests/fixtures/x86_first.erl");

fn atom_word(name: &str) -> u64 {
    Term::atom(arinsal_term::global_atoms().intern(name).unwrap()).word()
}

/// Compiles [`SOURCE`] with `erlc`; `None` (the test is skipped) without `erlc`.
fn compile() -> Option<Vec<u8>> {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("arinsal-x86-codegen-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("x86_first.erl");
    std::fs::write(&source, SOURCE).unwrap();
    let status = match Command::new("timeout")
        .arg("60")
        .arg("erlc")
        .arg("+deterministic")
        .arg("-o")
        .arg(&dir)
        .arg(&source)
        .status_polled()
    {
        Ok(status) => status,
        Err(error) => {
            eprintln!("skipping: erlc not available ({error})");
            return None;
        }
    };
    assert!(status.success(), "erlc failed");
    let beam = std::fs::read(dir.join("x86_first.beam")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    Some(beam)
}

fn compile_source_with_dependencies(
    module: &str,
    source: &str,
    dependencies: &[(&str, &str)],
) -> Option<Vec<u8>> {
    compile_source_with_dependencies_and_flags(module, source, dependencies, &[])
}

fn compile_source_with_dependencies_and_flags(
    module: &str,
    source: &str,
    dependencies: &[(&str, &str)],
    flags: &[&str],
) -> Option<Vec<u8>> {
    let dir = std::env::temp_dir().join(format!("arinsal-x86-{module}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    for (dependency, dependency_source) in dependencies {
        std::fs::write(dir.join(format!("{dependency}.erl")), dependency_source).ok()?;
        let status = Command::new("timeout")
            .args(["60", "erlc"])
            .args(["+deterministic", "-o"])
            .arg(&dir)
            .arg(dir.join(format!("{dependency}.erl")))
            .status_polled()
            .ok()?;
        if !status.success() {
            return None;
        }
    }
    std::fs::write(dir.join(format!("{module}.erl")), source).ok()?;
    let status = Command::new("timeout")
        .args(["60", "erlc", "+deterministic", "-pa"])
        .arg(&dir)
        .args(flags)
        .arg("-o")
        .arg(&dir)
        .arg(dir.join(format!("{module}.erl")))
        .status_polled()
        .ok()?;
    let beam = if status.success() {
        std::fs::read(dir.join(format!("{module}.beam"))).ok()?
    } else {
        return None;
    };
    let _ = std::fs::remove_dir_all(&dir);
    Some(beam)
}

#[derive(Default)]
struct DumpMatchProgress {
    checked: std::collections::HashSet<&'static str>,
    line_variants: std::collections::HashSet<usize>,
    failures: std::collections::HashMap<&'static str, String>,
}

fn assert_dump_spans_match(
    dump: &str,
    module_name: &str,
    spans: &[OpSpan],
    code: &[u8],
    target_names: &[&str],
    progress: &mut DumpMatchProgress,
) {
    let dump_blocks = full_dump_blocks(dump);
    let mut occurrences = std::collections::HashMap::<&str, usize>::new();
    for span in spans {
        if !target_names.contains(&span.name) {
            continue;
        }
        if progress.checked.contains(span.name)
            && (span.name != "line_I" || progress.line_variants.contains(&span.code.len()))
        {
            continue;
        }
        let occurrence = occurrences.entry(span.name).or_default();
        let Some(reference) = dump_blocks
            .iter()
            .filter(|(name, _)| name == span.name)
            .nth(*occurrence)
            .map(|(_, lines)| lines)
        else {
            progress.failures.entry(span.name).or_insert_with(|| {
                format!(
                    "{module_name}: erts dump did not contain emitted {}",
                    span.name
                )
            });
            continue;
        };
        *occurrence += 1;
        let expected = module_code_lines(reference, span.name, span.code.start);
        let actual = &code[span.code.clone()];
        match matches_with_global_jumps_at(&expected, actual, &[], span.code.start) {
            Some(true) => {
                progress.checked.insert(span.name);
                if span.name == "line_I" {
                    progress.line_variants.insert(span.code.len());
                }
            }
            _ => {
                progress.failures.entry(span.name).or_insert_with(|| {
                    format!(
                        "{module_name}: {} occurrence {}: expected={expected:?}; actual={actual:02x?}; code={:?}; data={:?}",
                        span.name,
                        *occurrence - 1,
                        span.code,
                        span.data,
                    )
                });
            }
        }
    }
}

#[test]
fn erlc_module_emits_x86_code_header() {
    // `erlc` runs before this process's node starts: the node ignores SIGCHLD as erts does.
    let Some(bytes) = compile() else { return };
    let node = crate::common::node();
    let beam = crate::common::read_beam(&node, &bytes);
    let mut loaded = crate::x86_load_spans::load(&bytes).unwrap();
    let emitted = loaded
        .spans
        .iter()
        .map(|span| span.name)
        .collect::<Vec<_>>();
    for op in [
        "i_func_info_IaaI",
        "i_breakpoint_trampoline",
        "i_test_yield",
        "return",
        "i_select_val_lins_sfI",
        "is_nonempty_list_get_hd_fSd",
        "i_get_tuple_element_sPS",
        "i_call_only_f",
        "int_code_end",
    ] {
        assert!(emitted.contains(&op), "{op} not emitted: {emitted:?}");
    }
    let ba = loaded.ba_mut();
    assert_eq!(ba.functions.len(), beam.beam.code.function_count as usize);

    let in_hdr = BeamCodeHeader {
        num_functions: beam.beam.code.function_count as u64,
        ..BeamCodeHeader::default()
    };
    let (memory, code_hdr) = arinsal_beamjit::beamasm_codegen(ba, &in_hdr).unwrap();
    let base = memory.as_ptr() as usize;
    assert_eq!(ba.get_code_header(), Some(code_hdr));
    assert_eq!(code_hdr % 8, 0);
    assert_eq!(ba.asm.a.offset(), 0, "the buffer is consumed by codegen");

    // The header as erts' codegen leaves it: `num_functions` from `in_hdr`, then the table of
    // each function's `ErtsCodeInfo` and the end of the module code.
    let word = |address: usize| {
        let mut bytes = [0; 8];
        memory.read(address - base, &mut bytes).unwrap();
        u64::from_le_bytes(bytes)
    };
    assert_eq!(word(code_hdr), beam.beam.code.function_count as u64);
    let functions = code_hdr + core::mem::offset_of!(BeamCodeHeader, functions);
    for (i, label) in ba.functions.iter().enumerate() {
        let ci = ba.get_code(*label).unwrap();
        assert_eq!(word(functions + i * 8), ci as u64);
        // The `ErtsCodeInfo`: a 5-byte call, two nops, the breakpoint flag, gen_bp, the MFA.
        assert_eq!(word(ci + 8), 0);
        assert_eq!(word(ci + 16), atom_word("x86_first"));
    }
    let n = ba.functions.len();
    assert_eq!(word(functions + n * 8), (base + ba.asm.get_offset()) as u64);
    assert!(ba.get_code_end().unwrap() < base + ba.asm.get_offset());
}

#[test]
fn requested_module_emitters_match_erts_dump() {
    const MODULE: &str = "x86_rec_trace_bif";
    const EXT_MODULE: &str = "x86_rec_trace_bif_ext";
    const EXT_SOURCE: &str = r#"-module(x86_rec_trace_bif_ext).
-export_record([external]).
-record #external{a=17,b=23}.
"#;
    const SOURCE: &str = r#"-module(x86_rec_trace_bif).
-export([mk/2,get/1,put/2,isr/1,len/1,add/2,send_to/2,load/0,nif/1,init/0,
         get_any/1,put_any/3,accessible/1,call_on_load/0,abs1/1,elem/2,guard/1,
         record_test/2,equal/2,mk_ext/0,get_ext/1]).
-import_record(x86_rec_trace_bif_ext,[external]).
-export_record([r]).
-record #r{a=0,b=1}.
-nifs([nif/1]).
-on_load(init/0).
init() -> ok.
mk(A,B) -> #r{a=A,b=B}.
get(R) -> R#r.a.
put(R,A) -> R#r{a=A}.
isr(R) when is_record(R,r) -> true; isr(_) -> false.
len(X) -> length(X).
add(A,B) -> A+B.
send_to(P,M) -> P ! M.
load() -> erlang:load_nif("none",0).
nif(X) -> X.
get_any(#_{a=A,b=B}=R) -> {A,B,R#_.a,R#_.b};
get_any(_) -> none.
put_any(R,A,B) -> R#_{a=A,b=B}.
accessible(R) -> if is_integer(R#_.a) -> true; true -> false end.
call_on_load() -> erlang:call_on_load_function(?MODULE).
abs1(X) -> erlang:abs(X).
elem(T,I) -> element(I,T).
record_test(R,Tag) -> is_record(R,Tag).
equal(A,B) -> A == B.
mk_ext() -> #external{}.
get_ext(R) -> R#external.a.
guard(X) when is_atom(X), is_function(X,1) -> true; guard(_) -> false.
"#;
    let Some(beam_bytes) =
        compile_source_with_dependencies(MODULE, SOURCE, &[(EXT_MODULE, EXT_SOURCE)])
    else {
        eprintln!("skipping: erlc not available");
        return;
    };
    let Some(dumps) = erts_dump_of(&[(EXT_MODULE, EXT_SOURCE, &[]), (MODULE, SOURCE, &[])]) else {
        return;
    };
    // `erl` and `erlc` ran before this process's node starts: the node ignores SIGCHLD.
    let _node = crate::common::node();
    let mut loaded = crate::x86_load_spans::load(&beam_bytes).unwrap();
    let spans = std::mem::take(&mut loaded.spans);
    let dump_blocks = full_dump_blocks(&dumps[1]);
    let code = loaded.code();
    let mut checked = std::collections::HashSet::new();
    let mut occurrences = std::collections::HashMap::<&str, usize>::new();
    for span in spans {
        if !span.name.starts_with("is_any_native_record")
            && !span.name.starts_with("is_native_record")
            && !span.name.starts_with("is_record_accessible")
            && !span.name.starts_with("i_get_record_elements")
            && !span.name.starts_with("i_create_local_native_record")
            && !span.name.starts_with("i_create_native_record")
            && !span.name.starts_with("i_update_native_record")
            && !span.name.starts_with("get_record_field")
            && !span.name.starts_with("call_bif")
            && !span.name.starts_with("call_nif")
            && !span.name.starts_with("call_light_bif")
            && !span.name.starts_with("send")
            && !span.name.starts_with("i_bif")
            && !span.name.starts_with("nofail_bif")
            && !span.name.starts_with("i_length")
            && !span.name.starts_with("i_call_on_load_function")
            && !span.name.starts_with("i_load_nif")
            && !span.name.starts_with("nif_start")
        {
            continue;
        }
        checked.insert(span.name);
        let occurrence = occurrences.entry(span.name).or_default();
        let reference = dump_blocks
            .iter()
            .filter(|(name, _)| name == span.name)
            .nth(*occurrence)
            .map(|(_, lines)| lines)
            .unwrap_or_else(|| panic!("erts dump did not contain emitted {}", span.name));
        *occurrence += 1;
        let mut expected = module_code_lines(reference, span.name, span.code.start);
        if span.name == "i_call_on_load_function"
            && let Some(probe) = expected.iter().position(|line| line == "call rax")
        {
            // erts logs the sizing probe of `aligned_call(Target)` before rewinding the code
            // offset; only the second `call rax` remains in the machine code.
            expected.remove(probe);
        }
        let actual = &code[span.code.clone()];
        assert_eq!(
            matches_with_global_jumps_at(&expected, actual, &[], span.code.start),
            Some(true),
            "{}: expected={expected:?}; actual={actual:02x?}; code={:?}; data={:?}",
            span.name,
            span.code,
            span.data,
        );
    }
    for prefix in [
        "is_any_native_record",
        "is_native_record",
        "is_record_accessible",
        "i_get_record_elements",
        "i_create_local_native_record",
        "i_update_native_record",
        "i_create_native_record",
        "get_record_field",
        "call_light_bif",
        "send",
        "i_bif1",
        "i_bif2",
        "i_bif3",
        "nofail_bif1",
        "nofail_bif2",
        "i_length_setup",
        "i_length",
        "i_load_nif",
        "nif_start",
        "i_call_on_load_function",
    ] {
        assert!(
            checked.iter().any(|name| name.starts_with(prefix)),
            "{prefix} was not byte-compared: {checked:?}"
        );
    }
}

#[test]
fn unverified_boot_emitters_match_erts_dumps() {
    const MODULES: &[&str] = &[
        "binary",
        "c",
        "erl_eval",
        "gen_server",
        "init",
        "logger_olp",
        "logger_server",
        "ordsets",
        "prim_eval",
        "rand",
        "beam_lib",
        "gb_sets",
    ];
    const TARGETS: &[&str] = &[
        "call_light_bif_be",
        "empty_func_line",
        "func_line_I",
        "i_bif1_sjbd",
        "i_bif2_ssjbd",
        "i_bif3_sssjbd",
        "i_breakpoint_trampoline",
        "i_fadd_lll",
        "i_fdiv_lll",
        "i_fmul_lll",
        "i_fsub_lll",
        "i_length_jtd",
        "i_length_setup_jts",
        "is_any_native_record_fx",
        "is_any_native_record_fy",
        "is_eq_exact_fss",
        "jump_f",
        "line_I",
        "nofail_bif1_sbd",
        "nofail_bif2_ssbd",
        "send",
    ];
    let Some(beams) = erts_beams(MODULES) else {
        eprintln!("skipping: reference BEAM files are unavailable");
        return;
    };
    // The dumps are made before this process's node starts: the node ignores SIGCHLD.
    let (Some(_), Some(boot)) = (erts_dump(MODULES[0]), erts_dump_boot_args()) else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    // Booted as the `erl` that made the dumps, so both have the same atom table.
    let _node = crate::common::node_booted_with(&boot);
    let mut progress = DumpMatchProgress::default();
    for (module_name, beam) in MODULES.iter().zip(beams) {
        if TARGETS
            .iter()
            .all(|target| progress.checked.contains(target))
            && progress.line_variants.contains(&0)
            && progress.line_variants.contains(&1)
        {
            break;
        }
        let Some(dump) = erts_dump(module_name) else {
            panic!("erts boot dump did not contain {module_name}");
        };
        let mut loaded = crate::x86_load_spans::load(&beam).unwrap();
        let spans = std::mem::take(&mut loaded.spans);
        let code = loaded.code();
        assert_dump_spans_match(&dump, module_name, &spans, &code, TARGETS, &mut progress);
    }
    for target in TARGETS {
        assert!(
            progress.checked.contains(target),
            "{target} was not byte-compared in boot modules: {}; mismatches={:?}",
            progress.checked.len(),
            progress.failures
        );
    }
    assert!(
        progress.line_variants.contains(&0) && progress.line_variants.contains(&1),
        "line_I was not checked with and without its flush nop: {:?}; mismatches={:?}",
        progress.line_variants,
        progress.failures
    );
}

#[test]
fn unverified_record_and_coverage_emitters_match_erts_dump() {
    const EXTERNAL: &str = "-module(x86_native_ext).\n\
-export_record([external]).\n\
-record #external{a=1,b=2}.\n";
    const MODULE: &str = "x86_emitters_fixture";
    const SOURCE: &str = r#"-module(x86_emitters_fixture).
-export([init/0, load/0, nif/1, local_make/2, local_get/1, local_get_y/2,
         local_update/2, external_make/2, external_get/1, external_get_y/2,
         external_match/1, external_match_y/2, any_record/1, any_record_y/2,
         is_record_x/1, is_record_y/2, length1/1, is_atom1/1, is_function2/2,
         bif2/2, bif3/3, apply_non_tail/2, apply_tail/2,
         float_add/2, float_sub/2, float_mul/2, float_div/2]).
-nifs([nif/1]).
-on_load(init/0).
-record #local{a=0,b=1}.
-record(old, {a=0,b=1}).
-import_record(x86_native_ext,[external]).
init() -> ok.
load() -> erlang:load_nif("none", 0).
nif(X) -> X.
local_make(A,B) -> #local{a=A,b=B}.
local_get(#local{a=A,b=B}) -> {A,B}.
local_get_y(R,P) -> P ! ok, #local{a=A,b=B} = R, {A,B}.
local_update(R,A) -> R#local{a=A}.
external_make(A,B) -> #external{a=A,b=B}.
external_get(R) -> R#external.a.
external_get_y(R,P) -> P ! ok, R#external.a.
external_match(R) -> case R of #external{a=A} -> A; _ -> false end.
external_match_y(R,P) -> P ! ok, case R of #external{a=A} -> A; _ -> false end.
any_record(R) -> case R of #_{a=A,b=B} -> {A,B}; _ -> false end.
any_record_y(R,P) -> P ! ok, case R of #_{a=A,b=B} -> {A,B}; _ -> false end.
is_record_x(R) -> is_record(R, local).
is_record_y(R,P) -> P ! ok, is_record(R, local).
length1(L) -> length(L).
is_atom1(A) -> is_atom(A).
is_function2(F,A) -> is_function(F,A).
bif2(B,Base) -> binary_to_integer(B,Base).
bif3(I,T,V) -> setelement(I,T,V).
apply_non_tail(F,A) -> {apply(F,A), ok}.
apply_tail(F,A) -> apply(F,A).
float_add(A,B) -> float(A) + float(B).
float_sub(A,B) -> float(A) - float(B).
float_mul(A,B) -> float(A) * float(B).
float_div(A,B) -> float(A) / float(B).
"#;
    let flags = &["+line_coverage"];
    let dependencies = &[("x86_native_ext", EXTERNAL)];
    let Some(beam) =
        compile_source_with_dependencies_and_flags(MODULE, SOURCE, dependencies, flags)
    else {
        eprintln!("skipping: erlc could not compile the byte-parity fixture");
        return;
    };
    let Some(dumps) = erts_dump_of(&[("x86_native_ext", EXTERNAL, &[]), (MODULE, SOURCE, flags)])
    else {
        return;
    };
    // `erl` and `erlc` ran before this process's node starts: the node ignores SIGCHLD.
    let _node = crate::common::node();
    let mut loaded = crate::x86_load_spans::load(&beam).unwrap();
    let spans = std::mem::take(&mut loaded.spans);
    let code = loaded.code();
    let targets = [
        "executable_line_II",
        "get_record_field_jxcad",
        "get_record_field_jycad",
        "i_create_local_native_record_qdtI",
        "i_create_native_record_cdtI",
        "i_get_record_elements_fxI",
        "i_get_record_elements_fyI",
        "i_length_jtd",
        "i_length_setup_jts",
        "i_load_nif",
        "i_update_native_record_sdtI",
        "is_any_native_record_fx",
        "is_any_native_record_fy",
        "is_native_record_fxaa",
        "is_native_record_fyaa",
        "is_record_accessible_fxa",
        "is_record_accessible_fya",
        "nif_start",
        "on_load",
    ];
    let mut progress = DumpMatchProgress::default();
    assert_dump_spans_match(&dumps[1], MODULE, &spans, &code, &targets, &mut progress);
    for target in targets {
        assert!(
            progress.checked.contains(target),
            "{target} was not byte-compared; mismatches={:?}",
            progress.failures
        );
    }
}

//! Test support: erts 29.1.1's own x86 code (`erl +JDdump true`) and GNU `as`, the reference
//! the x86 emitters are byte-compared against (priv-docs/design/x86_ibox_guide.md).

use arinsal_test_child::CommandExt as _;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The boot script both the reference `erl` and the vm tests' node boot with:
/// `start_clean.boot` with one `{progress, Atoms}` instruction first, `Atoms` being every atom
/// an `erl` has after booting and loading [`DUMP_EXTRA_MODULES`]. `init` reads the script with
/// `binary_to_term` before any other process runs, which interns these atoms in this order;
/// whatever boot processes intern later (concurrently, in an order that differs from run to
/// run in erts as in Arinsal) already exists. Both nodes thus get the same atom table, which
/// the code depends on (`i_get_hash`, atom-sorted `i_select_val` tables, map key hashes).
const DUMP_BOOT: &str = "arinsal_jdump";

/// stdlib/kernel modules beyond the boot set loaded in the reference node and dumped.
const DUMP_EXTRA_MODULES: &str = "[compile, gen_statem, ets, maps]";

/// The directory holding the `.asm` files of one `erl +JDdump true` boot with [`DUMP_BOOT`],
/// plus `atoms.bin` dumped from that same process after boot. Shared by all test processes:
/// the first one dumps into a private directory and renames it into place. `None` without
/// `erl`. Extra stdlib modules (`compile`, …) are loaded in the same node so their dumps
/// share `atoms.bin`.
fn dump_dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tmp/x86-jdump-otp29-boot");
        if dump_dir_ready(&dir) {
            return Some(dir);
        }
        std::fs::create_dir_all(dir.parent()?).ok()?;
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_nanos();
        let private = dir.with_file_name(format!(
            "x86-jdump-otp29-boot-{}-{timestamp}",
            std::process::id()
        ));
        std::fs::create_dir(&private).ok()?;
        let script = format!(
            "erts_debug:set_internal_state(available_internal_state,true),\
             lists:foreach(fun(M)-> code:ensure_loaded(M) end, {DUMP_EXTRA_MODULES}),\
             N=erlang:system_info(atom_count),\
             As=[erts_debug:get_internal_state({{atom,I}}) || I <- lists:seq(0,N-1)],\
             {{ok,B}}=file:read_file(filename:join([code:root_dir(),\"bin\",\"start_clean.boot\"])),\
             {{script,Id,Is}}=binary_to_term(B),\
             ok=file:write_file(\"{DUMP_BOOT}.boot\",term_to_binary({{script,Id,[{{progress,As}}|Is]}})),\
             halt()."
        );
        let scripted = Command::new("timeout")
            .args(["60", "erl", "-noshell", "-noinput", "-eval", &script])
            .stdin(std::process::Stdio::null())
            .current_dir(&private)
            .status_polled()
            .is_ok_and(|status| status.success());
        // Boot modules are dumped while they load. Extra stdlib/kernel modules are loaded
        // in this same node so their dumps share the atoms.bin written afterwards.
        let eval = format!(
            "erts_debug:set_internal_state(available_internal_state,true),\
             lists:foreach(fun(M)-> code:ensure_loaded(M) end, {DUMP_EXTRA_MODULES}),\
             N=erlang:system_info(atom_count),\
             {{ok,Fd}}=file:open(\"atoms.bin\",[write,raw,binary]),\
             lists:foreach(fun(I)->\
               A=erts_debug:get_internal_state({{atom,I}}),\
               B=atom_to_binary(A,utf8),\
               ok=file:write(Fd,<<(byte_size(B)):32/little,B/binary>>)\
             end, lists:seq(0,N-1)),\
             ok=file:close(Fd), halt()."
        );
        // The argv of the vm tests' node ([`erts_dump_boot_args`] after `-noshell -noinput`,
        // then the eval carrier's `-pa` and `-run`), so that erts boots through the same init
        // sequence. The carrier's fd port reads the closed stdin and ends; `-eval` runs last.
        let carrier = concat!(env!("CARGO_MANIFEST_DIR"), "/../vm/eval_carrier");
        let dumped = scripted
            && Command::new("timeout")
                .args(["60", "erl", "+JDdump", "true", "-noshell", "-noinput"])
                .args(boot_args(&private))
                .args(["-pa", carrier, "-run", "arinsal_eval_carrier", "start", "0", "1"])
                .args(["-eval", &eval])
                .stdin(std::process::Stdio::null())
                .current_dir(&private)
                .status_polled()
                .is_ok_and(|status| status.success());
        // A concurrent winner leaves a nonempty directory, which rename cannot replace.
        if dumped && dump_dir_ready(&private) && std::fs::rename(&private, &dir).is_ok() {
            return Some(dir);
        }
        let _ = std::fs::remove_dir_all(&private);
        dump_dir_ready(&dir).then_some(dir)
    })
    .as_ref()
}

fn boot_args(dir: &Path) -> [String; 2] {
    [
        "-boot".to_owned(),
        dir.join(DUMP_BOOT).display().to_string(),
    ]
}

/// The init arguments (`-boot <dir>/arinsal_jdump`) the node whose code is compared with
/// [`erts_dump`] boots with, as the reference `erl` did. `None` without `erl`.
pub fn erts_dump_boot_args() -> Option<[String; 2]> {
    Some(boot_args(dump_dir()?))
}

fn dump_dir_ready(dir: &Path) -> bool {
    dir.join("beam_asm_global.asm").exists()
        && dir.join("atoms.bin").exists()
        && dir.join("compile.asm").exists()
        && dir.join(format!("{DUMP_BOOT}.boot")).exists()
}

/// Atom names of [`dump_dir`]'s `erl` process, in index order (`atom.c` slot `i`).
pub fn erts_boot_atom_names() -> Option<Vec<String>> {
    let blob = std::fs::read(dump_dir()?.join("atoms.bin")).ok()?;
    let mut names = Vec::new();
    let mut rest = blob.as_slice();
    while rest.len() >= 4 {
        let len = u32::from_le_bytes(rest[..4].try_into().ok()?) as usize;
        rest = &rest[4..];
        if rest.len() < len {
            return None;
        }
        names.push(String::from_utf8_lossy(&rest[..len]).into_owned());
        rest = &rest[len..];
    }
    (!names.is_empty()).then_some(names)
}

/// Returns the tagged atom word used by the reference dump for `name`.
pub fn erts_boot_atom_word(name: &str) -> u64 {
    let names = erts_boot_atom_names().expect("OTP 29 +JDdump atoms.bin unavailable");
    let index = names
        .iter()
        .position(|atom| atom == name)
        .unwrap_or_else(|| panic!("atom {name:?} missing from OTP 29 +JDdump atoms.bin"));
    arinsal_term::Term::atom(arinsal_term::Atom(index as u32)).word()
}

/// The `<module>.asm` erts emitted for a module loaded at boot (`lists`, `beam_asm_global`, ...).
pub fn erts_dump(module: &str) -> Option<String> {
    // Atom and string comments may hold bytes that are not UTF-8.
    let bytes = std::fs::read(dump_dir()?.join(format!("{module}.asm"))).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Returns the BEAM files that the reference node loaded at boot, in the same OTP build that
/// produced [`erts_dump`].
pub fn erts_beams(modules: &[&str]) -> Option<Vec<Vec<u8>>> {
    if modules.iter().any(|module| {
        module.is_empty()
            || !module
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    }) {
        return None;
    }

    let dir = std::env::temp_dir().join(format!(
        "arinsal-x86-beams-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).ok()?;
    let atoms = modules.join(",");
    let eval = format!(
        "lists:foreach(fun(M) -> {{M,B,_}} = code:get_object_code(M), ok = file:write_file(atom_to_list(M) ++ \".beam\", B) end, [{atoms}]), halt()."
    );
    let output = Command::new("timeout")
        .args(["60", "erl", "-noshell", "-eval"])
        .arg(eval)
        .current_dir(&dir)
        .output_polled()
        .ok()?;
    if !output.status.success() {
        eprintln!(
            "skipping: erl could not retrieve boot module BEAM files ({})",
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
        return None;
    }

    let beams = modules
        .iter()
        .map(|module| std::fs::read(dir.join(format!("{module}.beam"))).ok())
        .collect::<Option<Vec<_>>>();
    let _ = std::fs::remove_dir_all(&dir);
    beams
}

/// Emits old-style BEAM instructions that OTP 29's compiler no longer generates.
pub fn generated_misc_emitters_dump() -> Option<String> {
    static DUMP: OnceLock<Option<String>> = OnceLock::new();
    DUMP.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "arinsal-x86-jdump-misc-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).ok()?;
        let set_tuple_eval = concat!(
            "M=arinsal_port_misc_fixture,",
            "Forms=[{attribute,1,module,M},{attribute,1,export,[{f,0}]},",
            "{function,1,f,0,[{clause,1,[],[],[{integer,1,1}]}]}],",
            "{ok,M,{M,Ex,Attr,Anno,Fs,NL}}=compile:forms(Forms,[to_asm]),",
            "Fs1=[case F of {function,f,0,Entry,Ins}->",
            "{function,f,0,Entry,lists:sublist(Ins,length(Ins)-1)++",
            "[{set_tuple_element,{x,0},{x,1},1},return]}; _->F end || F<-Fs],",
            "{ok,B}=beam_asm:module({M,Ex,Attr,Anno,Fs1,NL},[],[],[]),",
            "{module,M}=code:load_binary(M,\"fixture.beam\",B),halt()."
        );
        let debug_line_eval = concat!(
            "M=arinsal_port_debug_line_fixture,",
            "Forms=[{attribute,1,module,M},{attribute,1,export,[{f,2}]},",
            "{function,1,f,2,[{clause,1,[{var,1,'X'},{var,1,'Y'}],[],[{integer,1,1}]}]}],",
            "{ok,M,{M,Ex,Attr,Anno,Fs,NL}}=compile:forms(Forms,[to_asm]),",
            "Fs1=[case F of {function,f,2,Entry,Ins}->",
            "{function,f,2,Entry,lists:sublist(Ins,length(Ins)-1)++",
            "[{debug_line,{atom,am_line},[{location,\"fixture.erl\",1}],1,2,[]},return]};",
            "_ -> F end || F<-Fs],",
            "{ok,B}=beam_asm:module({M,Ex,Attr,Anno,Fs1,NL},[],[],[]),",
            "code:load_binary(M,\"debug_line.beam\",B),halt()."
        );
        let compare_eval = concat!(
            "M2=arinsal_port_compare_fixture,",
            "Forms2=[{attribute,1,module,M2},{attribute,1,export,[{f,2}]},",
            "{function,1,f,2,[{clause,1,[{var,1,'X'},{var,1,'Y'}],[],[{integer,1,1}]}]}],",
            "{ok,M2,{M2,Ex2,Attr2,Anno2,Fs2,NL2}}=compile:forms(Forms2,[to_asm]),",
            "Fs3=[case F of {function,f,2,Entry,Ins}->",
            "{function,f,2,Entry,lists:sublist(Ins,length(Ins)-1)++",
            "[{is_eq,{f,3},{x,0},{x,1}},return,{label,3},return]}; _->F end || F<-Fs2],",
            "{ok,B2}=beam_asm:module({M2,Ex2,Attr2,Anno2,Fs3,NL2},[],[],[]),",
            "code:load_binary(M2,\"compare.beam\",B2),halt()."
        );
        let i_get_eval = concat!(
            "M=arinsal_port_i_get_fixture,",
            "Forms=[{attribute,1,module,M},{attribute,1,export,[{f,1}]},",
            "{function,1,f,1,[{clause,1,[{var,1,'Key'}],[],",
            "[{call,1,{remote,1,{atom,1,erlang},{atom,1,get}},[{var,1,'Key'}]}]}]}],",
            "{ok,M,{M,Ex,Attr,Anno,Fs,NL}}=compile:forms(Forms,[to_asm]),",
            "{ok,B}=beam_asm:module({M,Ex,Attr,Anno,Fs,NL},[],[],[]),",
            "{module,M}=code:load_binary(M,\"i_get.beam\",B),halt()."
        );
        let run = |options: &[&str], eval: &str| {
            Command::new("timeout")
                .args(["30", "erl", "+JDdump", "true"])
                .args(options)
                .args(["-noshell", "-eval", eval])
                .current_dir(&dir)
                .output_polled()
        };
        let set_tuple_output = run(&[], set_tuple_eval).ok()?;
        assert!(
            set_tuple_output.status.success(),
            "OTP failed to emit the set_tuple_element fixture: {}",
            String::from_utf8_lossy(&set_tuple_output.stderr)
        );
        let debug_line_output = run(&["+D", "+Dibpl", "true"], debug_line_eval).ok()?;
        assert!(
            debug_line_output.status.success(),
            "OTP failed to emit the debug_line fixture: {}",
            String::from_utf8_lossy(&debug_line_output.stderr)
        );
        let compare_output = run(&[], compare_eval).ok()?;
        assert!(
            compare_output.status.success(),
            "OTP failed to emit the comparison fixture: {}",
            String::from_utf8_lossy(&compare_output.stderr)
        );
        let i_get_output = run(&[], i_get_eval).ok()?;
        assert!(
            i_get_output.status.success(),
            "OTP failed to emit the process dictionary fixture: {}",
            String::from_utf8_lossy(&i_get_output.stderr)
        );
        let first = std::fs::read(dir.join("arinsal_port_misc_fixture.asm")).ok()?;
        let debug_line = std::fs::read(dir.join("arinsal_port_debug_line_fixture.asm")).ok()?;
        let second = std::fs::read(dir.join("arinsal_port_compare_fixture.asm")).unwrap_or_else(|error| {
            panic!(
                "OTP did not dump comparison fixture ({error}); status {:?}; stdout: {}; stderr: {}",
                compare_output.status,
                String::from_utf8_lossy(&compare_output.stdout),
                String::from_utf8_lossy(&compare_output.stderr)
            )
        });
        let i_get = std::fs::read(dir.join("arinsal_port_i_get_fixture.asm")).ok()?;
        let _ = std::fs::remove_dir_all(&dir);
        Some(format!(
            "{}\n{}\n{}\n{}",
            String::from_utf8_lossy(&first),
            String::from_utf8_lossy(&debug_line),
            String::from_utf8_lossy(&second),
            String::from_utf8_lossy(&i_get)
        ))
    })
    .clone()
}

/// An asmjit `# <specific-op>` header: the `opc[].name` comment `BeamModuleAssembler::emit`
/// writes. Interior `a.comment("done")` / `comment("get_tail")` / `comment("yield")` lines are
/// the same `# word` shape but are not opcodes (erts/emulator/beam/jit/x86/instr_bs.cpp,
/// instr_bif.cpp).
pub fn is_op_header(line: &str) -> bool {
    let Some(name) = line.strip_prefix("# ") else {
        return false;
    };
    specific_opc_names().contains(name)
}

/// `opc[].name` of the x86 JIT (`beam_opcodes.c`), including the operand-type suffix.
fn specific_opc_names() -> &'static std::collections::HashSet<&'static str> {
    static NAMES: OnceLock<std::collections::HashSet<&'static str>> = OnceLock::new();
    NAMES.get_or_init(|| {
        (0..arinsal_beamops::specific_op_count() as u16)
            .filter_map(arinsal_beamops::specific_op_info)
            .map(|op| op.name)
            .collect()
    })
}

/// One function in an `erl +JDdump true` module dump: the `opc[].name` blocks from its
/// `i_func_label` / `i_func_info` through the op before the next function.
#[derive(Debug, Clone)]
pub struct DumpFunction {
    /// `comment("%T:%T/%d")` from `emit_i_func_info`, e.g. `lists:reverse/2`.
    pub name: String,
    /// Specific-op print names and their instruction lines (inner `#` comments dropped).
    pub ops: Vec<(String, Vec<String>)>,
}

/// Splits a module dump into functions, in emit order. `int_code_end` and later (dispatch
/// table, `.section .rodata`) are not a function.
pub fn dump_functions(dump: &str) -> Vec<DumpFunction> {
    let mut functions = Vec::new();
    let mut pending: Vec<(String, Vec<String>)> = Vec::new();
    let mut current: Option<DumpFunction> = None;
    for (op, lines) in dump_op_blocks(dump) {
        if op == "int_code_end" {
            if let Some(function) = current.take() {
                functions.push(function);
            }
            break;
        }
        let prologue = op.starts_with("i_func_label")
            || op.starts_with("func_line")
            || op == "empty_func_line";
        if prologue {
            if current.as_ref().is_some_and(|function| {
                function
                    .ops
                    .iter()
                    .any(|(name, _)| name.starts_with("i_func_info"))
            }) {
                functions.push(current.take().unwrap());
            }
            pending.push((op, lines));
            continue;
        }
        if op.starts_with("i_func_info") {
            if let Some(function) = current.take() {
                functions.push(function);
            }
            let mut ops = std::mem::take(&mut pending);
            ops.push((op, lines));
            current = Some(DumpFunction {
                name: String::new(),
                ops,
            });
            continue;
        }
        if let Some(function) = current.as_mut() {
            function.ops.push((op, lines));
        } else {
            pending.push((op, lines));
        }
    }
    if let Some(function) = current.take() {
        functions.push(function);
    }
    let mut names = dump_mfa_comments(dump).into_iter();
    for function in &mut functions {
        function.name = names.next().unwrap_or_else(|| "unknown/0".into());
    }
    functions
}

fn dump_mfa_comments(dump: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut after_func_info = false;
    for line in dump.lines() {
        if is_op_header(line) {
            after_func_info = line
                .strip_prefix("# ")
                .is_some_and(|op| op.starts_with("i_func_info"));
            continue;
        }
        if after_func_info
            && let Some(comment) = line.strip_prefix("# ")
            && comment.contains(':')
            && let Some((left, arity)) = comment.rsplit_once('/')
            && left.contains(':')
            && arity.bytes().all(|b| b.is_ascii_digit())
        {
            names.push(comment.to_string());
            after_func_info = false;
        }
    }
    names
}

/// Every `# <op>` block in emit order. A block ends at the next instruction header;
/// `# comment text` and `.section` lines inside it are dropped.
pub fn dump_op_blocks(dump: &str) -> Vec<(String, Vec<String>)> {
    let mut blocks = Vec::new();
    let mut current: Option<(String, Vec<String>)> = None;
    let mut in_code = true;
    for line in dump.lines() {
        if line.starts_with(".section .rodata") {
            in_code = false;
            continue;
        }
        if line.starts_with(".section .text") {
            in_code = true;
            continue;
        }
        if is_op_header(line) {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
            current = Some((line[2..].to_owned(), Vec::new()));
        } else if in_code
            && let Some((_, lines)) = current.as_mut()
            && !line.starts_with('#')
            && !line.starts_with(".section")
        {
            lines.push(line.trim().to_string());
        }
    }
    blocks.extend(current);
    blocks
}

/// The instruction lines of every `# <op>` block in a module dump. A block ends at the next
/// instruction header or label; `# comment text` lines inside it are dropped.
pub fn op_blocks(dump: &str, op: &str) -> Vec<Vec<String>> {
    let is_header = is_op_header;
    let mut blocks = Vec::new();
    let mut current: Option<Vec<String>> = None;
    for line in dump.lines() {
        if is_header(line) || (!line.starts_with(' ') && !line.starts_with('#')) {
            blocks.extend(current.take());
            if line == format!("# {op}") {
                current = Some(Vec::new());
            }
        } else if let Some(block) = current.as_mut()
            && !line.starts_with('#')
        {
            block.push(line.trim().to_string());
        }
    }
    blocks.extend(current);
    blocks
}

static SEQ: AtomicUsize = AtomicUsize::new(0);

/// asmjit dumps function labels as MFA names (`foo/2`, `'-bar/1-fun-0-'/1`). GNU `as` treats
/// `'@…'`, `/` and `$` as syntax, so those tokens become C identifiers.
fn mem_base_is_register(base: &str) -> bool {
    matches!(
        base,
        "rax"
            | "rbx"
            | "rcx"
            | "rdx"
            | "rsi"
            | "rdi"
            | "rbp"
            | "rsp"
            | "r8"
            | "r9"
            | "r10"
            | "r11"
            | "r12"
            | "r13"
            | "r14"
            | "r15"
            | "eax"
            | "ebx"
            | "ecx"
            | "edx"
            | "esi"
            | "edi"
            | "ebp"
            | "esp"
            | "r8d"
            | "r9d"
            | "r10d"
            | "r11d"
            | "r12d"
            | "r13d"
            | "r14d"
            | "r15d"
            | "ax"
            | "bx"
            | "cx"
            | "dx"
            | "si"
            | "di"
            | "bp"
            | "sp"
            | "al"
            | "bl"
            | "cl"
            | "dl"
            | "rip"
            | "eip"
    ) || base.starts_with("xmm")
        || base.starts_with("ymm")
        || base.starts_with("zmm")
}

/// asmjit's `[label+N]` is RIP-relative; GNU `as` Intel syntax needs `[rip+label+N]`.
fn force_rip_relative_labels(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 8);
    let mut rest = line;
    while let Some(index) = rest.find("ptr [") {
        let at = index + "ptr [".len();
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let base: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !base.is_empty() && !mem_base_is_register(&base) {
            out.push_str("rip + ");
        }
    }
    out.push_str(rest);
    out
}

fn rewrite_mfa_idents(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut index = 0;
    while index < line.len() {
        if let Some((end, ident)) = mfa_ident_at(line, index) {
            out.push_str(&ident);
            index = end;
            continue;
        }
        let ch = line[index..].chars().next().unwrap();
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn mfa_ident_at(line: &str, start: usize) -> Option<(usize, String)> {
    let rest = line.get(start..)?;
    let end = if let Some(quoted) = rest.strip_prefix('\'') {
        let close = quoted.find('\'')?;
        let after = quoted.get(close + 1..)?;
        let arity = after.strip_prefix('/')?;
        let digits = arity
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(arity.len());
        (digits > 0).then_some(start + 1 + close + 1 + 1 + digits)?
    } else {
        let slash = rest.find('/')?;
        let name = &rest[..slash];
        if name.is_empty()
            || !name.starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '@' | '-'))
            || !name.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '$' | '-' | '^' | '.')
            })
        {
            return None;
        }
        let arity = rest.get(slash + 1..)?;
        let digits = arity
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(arity.len());
        (digits > 0).then_some(start + slash + 1 + digits)?
    };
    let ident: String = line[start..end]
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    Some((end, ident))
}

/// Assembles erts' Intel-syntax dump `lines` with GNU `as`; `None` without binutils. asmjit's
/// `long` prefix (forced imm64) is spelled `movabs`.
pub fn gnu_as(lines: &[String]) -> Option<Vec<u8>> {
    let mut source = String::from(".intel_syntax noprefix\n.text\n");
    for line in lines {
        writeln!(source, "{}", gnu_as_line(line)).ok()?;
    }
    assemble_sections(&source, &[".text".into()])?.pop()
}

fn gnu_as_line(line: &str) -> String {
    let rewritten = line.replace("long mov ", "movabs ");
    force_rip_relative_labels(&rewrite_mfa_idents(rewritten.trim_start_matches("rex ")))
}

/// Each mask variant has its own section and local labels. GNU `as` sees the same offset
/// and symbol scope as when each variant is assembled in a fresh object file.
pub(super) fn gnu_as_variants(snippets: &[Vec<String>]) -> Option<Vec<Vec<u8>>> {
    let mut source = String::from(".intel_syntax noprefix\n");
    let sections: Vec<String> = (0..snippets.len())
        .map(|index| format!(".text.variant{index}"))
        .collect();
    for (index, (section, lines)) in sections.iter().zip(snippets).enumerate() {
        writeln!(source, ".section {section},\"ax\"").ok()?;
        let lines: Vec<String> = lines.iter().map(|line| gnu_as_line(line)).collect();
        let labels: HashSet<&str> = lines
            .iter()
            .filter_map(|line| line.strip_suffix(':')?.split_whitespace().last())
            .collect();
        for line in &lines {
            let delimiter = |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '.' | '$');
            for token in line.split_inclusive(delimiter) {
                if labels.contains(token.trim_end_matches(delimiter)) {
                    write!(source, ".Lvariant{index}_").ok()?;
                }
                source.push_str(token);
            }
            source.push('\n');
        }
    }
    assemble_sections(&source, &sections)
}

fn assemble_sections(source: &str, sections: &[String]) -> Option<Vec<Vec<u8>>> {
    let dir = std::env::temp_dir().join(format!(
        "arinsal-x86-as-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).ok()?;
    let bytes = (|| {
        let (s, o) = (dir.join("f.s"), dir.join("f.o"));
        std::fs::write(&s, source).ok()?;
        let ok = |cmd: &mut Command| cmd.status_polled().is_ok_and(|status| status.success());
        if !ok(Command::new("as").arg("--64").arg("-o").arg(&o).arg(&s)) {
            return None;
        }
        let mut objcopy = Command::new("objcopy");
        let bins: Vec<PathBuf> = sections.iter().map(|name| dir.join(name)).collect();
        for (section, bin) in sections.iter().zip(&bins) {
            objcopy.args(["--dump-section", &format!("{section}={}", bin.display())]);
        }
        if !ok(objcopy.arg(&o).arg(dir.join("dump.o"))) {
            return None;
        }
        bins.iter().map(|bin| std::fs::read(bin).ok()).collect()
    })();
    let _ = std::fs::remove_dir_all(&dir);
    bytes
}

/// The X or Y register a dump operand `qword ptr [rbx+N]` / `[rsp+N]` addresses.
pub fn beam_register(operand: &str) -> Option<crate::common::args::ArgVal> {
    use crate::common::args::ArgVal;
    let inner = operand.strip_prefix("qword ptr [")?.strip_suffix(']')?;
    let (base, disp) = match inner.split_once('+') {
        Some((base, disp)) => (base, disp.parse::<u32>().ok()?),
        None => (inner, 0),
    };
    if disp % 8 != 0 {
        return None;
    }
    match base {
        "rbx" => Some(ArgVal::xreg(disp / 8)),
        "rsp" => Some(ArgVal::yreg(disp / 8)),
        _ => None,
    }
}

/// erts 29.1.1 x86-64 `Process` field offsets in the dumps (`[r13+N]`), with Arinsal's
/// `ProcessHeader` offset of the same field.
pub const ERTS_PROCESS_OFFSETS: &[(i32, i32)] = {
    use crate::common::process::erts_host_offset;
    use crate::x86::beam_asm::process;
    &[
        (0, process::SELF_PID),
        (80, process::HTOP),
        (88, process::STOP),
        #[cfg(target_os = "linux")]
        (96, process::FRAME_POINTER),
        (erts_host_offset(104), process::FREASON),
        (erts_host_offset(112), process::FVALUE),
        (erts_host_offset(120), process::FCALLS),
        (erts_host_offset(133), process::ARITY),
        (erts_host_offset(192), process::HEAP),
        (erts_host_offset(200), process::HEND),
        (erts_host_offset(248), process::I),
        (erts_host_offset(256), process::CATCHES),
        (erts_host_offset(288), process::FTRACE),
        (erts_host_offset(464), process::CURRENT),
        (erts_host_offset(124), process::FLAGS),
        (erts_host_offset(528), process::OFF_HEAP_OVERHEAD),
        (erts_host_offset(544), process::MBUF),
        (erts_host_offset(568), process::MBUF_SZ),
        (erts_host_offset(584), process::BIN_VHEAP_SZ),
        (erts_host_offset(488), process::HIGH_WATER),
    ]
};

/// asmjit's `kOptimizeForSize` choices the dump text does not show (x86assembler.cpp,
/// kEncodingX86Arith and kEncodingX86Mov): `and r64, imm` and `mov r64, imm` with an unsigned
/// 32-bit immediate are encoded with the 32-bit register, which zero-extends.
fn asmjit_size_optimized(line: &str) -> String {
    const R64: [(&str, &str); 16] = [
        ("rax", "eax"),
        ("rcx", "ecx"),
        ("rdx", "edx"),
        ("rbx", "ebx"),
        ("rsp", "esp"),
        ("rbp", "ebp"),
        ("rsi", "esi"),
        ("rdi", "edi"),
        ("r8", "r8d"),
        ("r9", "r9d"),
        ("r10", "r10d"),
        ("r11", "r11d"),
        ("r12", "r12d"),
        ("r13", "r13d"),
        ("r14", "r14d"),
        ("r15", "r15d"),
    ];
    let Some((op, operands)) = line.split_once(' ') else {
        return line.to_string();
    };
    let Some((dst, imm)) = operands.split_once(", ") else {
        return line.to_string();
    };
    if (op == "and" || op == "mov")
        && imm.parse::<u32>().is_ok()
        && let Some((_, r32)) = R64.iter().find(|(r64, _)| *r64 == dst)
    {
        return format!("{op} {r32}, {imm}");
    }
    line.to_string()
}

fn asmjit_compact_qword_cmp(line: &str) -> Option<String> {
    use arinsal_x64::enc::{
        R8, R9, R10, R11, R12, R13, R14, R15, RAX, RBP, RBX, RCX, RDI, RDX, RSI, RSP, qword_ptr,
    };
    let operands = line.strip_prefix("cmp qword ptr [")?;
    let (address, immediate) = operands.split_once("], ")?;
    let immediate = immediate.parse::<i64>().ok()?;
    i8::try_from(immediate).ok()?;
    let (base, disp) = match address.split_once('+') {
        Some((base, disp)) => (base, disp.parse::<i32>().ok()?),
        None => (address, 0),
    };
    let base = match base {
        "rax" => RAX,
        "rbx" => RBX,
        "rcx" => RCX,
        "rdx" => RDX,
        "rsp" => RSP,
        "rbp" => RBP,
        "rsi" => RSI,
        "rdi" => RDI,
        "r8" => R8,
        "r9" => R9,
        "r10" => R10,
        "r11" => R11,
        "r12" => R12,
        "r13" => R13,
        "r14" => R14,
        "r15" => R15,
        _ => return None,
    };
    let assembler = &mut arinsal_x64::enc::Emitter::new();
    encode(assembler, |e| e.cmp_mi(qword_ptr(base, disp), immediate)).ok()?;
    Some(format!(
        ".byte {}",
        assembler
            .bytes
            .iter()
            .map(|byte| format!("{byte:#04x}"))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Displacement from `registers` (rbx) in an erts dump operand, e.g. `[rbx-56]` or
/// `[rbx+8256]`.
pub fn rbx_disp(line: &str) -> Option<i32> {
    let start = line.find("[rbx")?;
    let inner = line[start + 1..].split(']').next()?;
    let rest = inner.strip_prefix("rbx")?;
    if rest.is_empty() {
        Some(0)
    } else {
        rest.parse().ok()
    }
}

/// Rewrites one erts dump line to Arinsal's layouts: `Process` fields (`[r13+N]`). Scheduler
/// register displacements (`[rbx±N]`) match erts after the `ErtsSchedulerRegisters` layout
/// port, so they are left alone.
pub fn erts_to_arinsal(line: &str) -> String {
    let mut line = asmjit_size_optimized(line.trim_start_matches("rex "))
        .replace(".db ", ".byte ")
        // asmjit's explicit no-base marker has no GNU `as` spelling.
        .replace("[abs ", "[");
    let (form, instruction) = match line.split_once(' ') {
        Some((form @ ("short" | "long"), instruction)) => (form, instruction),
        _ => ("", line.as_str()),
    };
    if let Some((mnemonic, target)) = instruction.split_once(' ')
        && rel32_jump_opcode(mnemonic).is_some()
    {
        match form {
            // GNU `as` picks rel8 itself for a local label in reach.
            "short" if !target.contains("global::") => line = instruction.to_owned(),
            // GNU `as` has no `long` prefix and relaxes local jumps to rel8 when in reach.
            "long" => line = format!("{{disp32}} {instruction}"),
            "" if is_reloc_code_target(target) => line = format!("{{disp32}} {instruction}"),
            _ => {}
        }
    }
    for &(erts, ours) in ERTS_PROCESS_OFFSETS {
        let from = if erts == 0 {
            "[r13]".to_string()
        } else {
            format!("[r13+{erts}]")
        };
        if line.contains(&from) {
            line = line.replace(&from, &format!("[r13+{ours}]"));
            break;
        }
    }
    asmjit_compact_qword_cmp(&line).unwrap_or(line)
}

/// GNU `as` 2.46 may ignore `{disp32}` ("pseudo prefix ahead of label") and emit `jcc rel8`
/// when the target is in reach. asmjit unbound / `a.long_().jcc` jumps are always rel32.
fn asmjit_rel32_jump(line: &str) -> Option<Vec<String>> {
    let rest = line.strip_prefix("{disp32} ")?;
    let (op, target) = rest.split_once(' ')?;
    if target.is_empty() || target.contains(' ') {
        return None;
    }
    let bytes = rel32_jump_opcode(op)?
        .iter()
        .map(|byte| format!("{byte:#04x}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(vec![
        format!(".byte {bytes}"),
        format!(".long {target} - . - 4"),
    ])
}

fn rel32_jump_opcode(mnemonic: &str) -> Option<&'static [u8]> {
    Some(match mnemonic {
        "jmp" => &[0xe9],
        "jo" => &[0x0f, 0x80],
        "jno" => &[0x0f, 0x81],
        "jb" | "jc" | "jnae" => &[0x0f, 0x82],
        "jae" | "jnb" | "jnc" => &[0x0f, 0x83],
        "je" | "jz" => &[0x0f, 0x84],
        "jne" | "jnz" => &[0x0f, 0x85],
        "jbe" | "jna" => &[0x0f, 0x86],
        "ja" | "jnbe" => &[0x0f, 0x87],
        "js" => &[0x0f, 0x88],
        "jns" => &[0x0f, 0x89],
        "jp" | "jpe" => &[0x0f, 0x8a],
        "jnp" | "jpo" => &[0x0f, 0x8b],
        "jl" | "jnge" => &[0x0f, 0x8c],
        "jge" | "jnl" => &[0x0f, 0x8d],
        "jle" | "jng" => &[0x0f, 0x8e],
        "jg" | "jnle" => &[0x0f, 0x8f],
        _ => return None,
    })
}

fn parse_dump_imm(text: &str) -> Option<i64> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16).ok()
    } else {
        text.parse().ok()
    }
}

fn gp_from_dump_name(name: &str) -> Option<arinsal_x64::enc::Gp> {
    use arinsal_x64::enc::{
        R8, R9, R10, R11, R12, R13, R14, R15, RAX, RBP, RBX, RCX, RDI, RDX, RSI, RSP,
    };
    Some(match name {
        "rax" | "eax" | "ax" | "al" => RAX,
        "rcx" | "ecx" | "cx" | "cl" => RCX,
        "rdx" | "edx" | "dx" | "dl" => RDX,
        "rbx" | "ebx" | "bx" | "bl" => RBX,
        "rsp" | "esp" | "sp" | "spl" => RSP,
        "rbp" | "ebp" | "bp" | "bpl" => RBP,
        "rsi" | "esi" | "si" | "sil" => RSI,
        "rdi" | "edi" | "di" | "dil" => RDI,
        "r8" | "r8d" | "r8w" | "r8b" => R8,
        "r9" | "r9d" | "r9w" | "r9b" => R9,
        "r10" | "r10d" | "r10w" | "r10b" => R10,
        "r11" | "r11d" | "r11w" | "r11b" => R11,
        "r12" | "r12d" | "r12w" | "r12b" => R12,
        "r13" | "r13d" | "r13w" | "r13b" => R13,
        "r14" | "r14d" | "r14w" | "r14b" => R14,
        "r15" | "r15d" | "r15w" | "r15b" => R15,
        _ => return None,
    })
    .map(|reg| {
        if name.ends_with('l') && name.len() == 2
            || name.ends_with("il")
            || name.ends_with("pl")
            || name.ends_with('b')
        {
            reg.r8()
        } else if name.ends_with('x') && name.len() == 2
            || name.ends_with('p') && name.len() == 2
            || name.ends_with('i') && name.len() == 2
            || name.ends_with('w')
        {
            reg.r16()
        } else if name.starts_with('e') || name.ends_with('d') {
            reg.r32()
        } else {
            reg
        }
    })
}

fn parse_sized_mem(operand: &str) -> Option<arinsal_x64::enc::Mem> {
    use arinsal_x64::enc::Mem;
    let (size, rest) = operand
        .strip_prefix("byte ptr [")
        .map(|rest| (1_u8, rest))
        .or_else(|| operand.strip_prefix("word ptr [").map(|rest| (2, rest)))
        .or_else(|| operand.strip_prefix("dword ptr [").map(|rest| (4, rest)))
        .or_else(|| operand.strip_prefix("qword ptr [").map(|rest| (8, rest)))?;
    let inner = rest.strip_suffix(']')?;
    if inner.contains('*') {
        return None;
    }
    let (base, disp) = if let Some((base, disp)) = inner.split_once('+') {
        (base, disp.parse().ok()?)
    } else if let Some(minus) = inner.find('-').filter(|&index| index > 0) {
        (inner.get(..minus)?, inner.get(minus..)?.parse().ok()?)
    } else {
        (inner, 0)
    };
    Some(Mem::base_disp(gp_from_dump_name(base)?.r64(), disp, size))
}

/// Encodes one instruction straight through the encoder: the dump comparison needs the
/// encoder's own verdict on an operand form, which the code holder hands to its error handler.
fn encode(
    emitter: &mut arinsal_x64::enc::Emitter,
    f: impl FnOnce(&mut arinsal_x64::enc::Emitter) -> Result<(), arinsal_x64::enc::EncodeError>,
) -> Result<(), arinsal_x64::enc::EncodeError> {
    f(emitter)
}

fn assembler_bytes(
    assemble: impl FnOnce(&mut arinsal_x64::enc::Emitter) -> Option<()>,
) -> Option<String> {
    let assembler = &mut arinsal_x64::enc::Emitter::new();
    assemble(assembler)?;
    let bytes = &assembler.bytes;
    (!bytes.is_empty()).then(|| {
        format!(
            ".byte {}",
            bytes
                .iter()
                .map(|byte| format!("{byte:#04x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// GNU `as` truncates immediates that do not fit in signed imm8 (`0x10b` → `0xb`,
/// `0x7fffff4b` → `0x4b`) and then the three atom-index variants of `cmp mem, imm` assemble to
/// different lengths, so the function comparison reports a mismatch at offset 0 (`i_func_label`).
/// Encode ALU `reg/mem, imm` with the same encoder the x86 emitters use, after atom rewriting.
fn asmjit_encode_alu_imm(line: &str) -> Option<String> {
    let (op, rest) = line.split_once(' ')?;
    if !matches!(op, "and" | "or" | "xor" | "cmp" | "add" | "sub" | "test") {
        return None;
    }
    let (dst, imm) = rest.split_once(", ")?;
    let imm = parse_dump_imm(imm)?;
    if let Some(mem) = parse_sized_mem(dst) {
        return assembler_bytes(|assembler| {
            match op {
                "and" => encode(assembler, |e| e.and_mi(mem, imm)).ok()?,
                "or" => encode(assembler, |e| e.or_mi(mem, imm)).ok()?,
                "xor" => encode(assembler, |e| e.xor_mi(mem, imm)).ok()?,
                "cmp" => encode(assembler, |e| e.cmp_mi(mem, imm)).ok()?,
                "add" => encode(assembler, |e| e.add_mi(mem, imm)).ok()?,
                "sub" => encode(assembler, |e| e.sub_mi(mem, imm)).ok()?,
                "test" => encode(assembler, |e| e.test_mi(mem, imm)).ok()?,
                _ => return None,
            };
            Some(())
        });
    }
    let gp = gp_from_dump_name(dst)?;
    assembler_bytes(|assembler| {
        match op {
            "and" => encode(assembler, |e| e.and_ri(gp, imm)).ok()?,
            "or" => encode(assembler, |e| e.or_ri(gp, imm)).ok()?,
            "xor" => encode(assembler, |e| e.xor_ri(gp, imm)).ok()?,
            "cmp" => encode(assembler, |e| e.cmp_ri(gp, imm)).ok()?,
            "add" => encode(assembler, |e| e.add_ri(gp, imm)).ok()?,
            "sub" => encode(assembler, |e| e.sub_ri(gp, imm)).ok()?,
            "test" => encode(assembler, |e| e.test_ri(gp, imm)).ok()?,
            _ => return None,
        };
        Some(())
    })
}

/// `aligned_call(OperandType)` in beam_asm.hpp:400-415 emits a sizing `call`, rewinds the
/// asmjit cursor, then emits padding and the real `call`. JDdump still logs the probe.
fn strip_aligned_call_probes(lines: &[String]) -> Vec<String> {
    let mut stripped = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        if lines[index].starts_with("call ") {
            let mut next = index + 1;
            while next < lines.len()
                && (lines[next].starts_with(".byte ")
                    || lines[next].starts_with(".db ")
                    || lines[next] == "nop")
            {
                next += 1;
            }
            if next < lines.len() && lines[next] == lines[index] {
                index += 1;
                continue;
            }
        }
        stripped.push(lines[index].clone());
        index += 1;
    }
    stripped
}

/// asmjit `kOptimizedAlign` NOP table (`x86assembler.cpp` Assembler::align, OTP-29.1.1).
const ASMJIT_ALIGN_NOPS: [&[u8]; 9] = [
    &[0x90],
    &[0x66, 0x90],
    &[0x0F, 0x1F, 0x00],
    &[0x0F, 0x1F, 0x40, 0x00],
    &[0x0F, 0x1F, 0x44, 0x00, 0x00],
    &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
    &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
    &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
    &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
];

pub fn asmjit_align_nop_bytes(padding: usize) -> String {
    if padding == 0 {
        return String::new();
    }
    let mut bytes = Vec::with_capacity(padding);
    let mut remaining = padding;
    while remaining > 0 {
        let chunk = remaining.min(ASMJIT_ALIGN_NOPS.len());
        bytes.extend_from_slice(ASMJIT_ALIGN_NOPS[chunk - 1]);
        remaining -= chunk;
    }
    format!(
        ".byte {}",
        bytes
            .iter()
            .map(|byte| format!("{byte:#04x}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

pub fn parse_align_directive(line: &str) -> Option<usize> {
    let rest = line
        .strip_prefix(".balign ")
        .or_else(|| line.strip_prefix("align "))?;
    let width = rest.split(',').next()?.trim();
    let align: usize = width.parse().ok()?;
    align.is_power_of_two().then_some(align)
}

/// Ask GNU `as` for the padding at every alignment in one sizing pass. Like the preceding
/// individual prefix probes, the pass uses fixed-width branch placeholders from `sizing_line`.
/// The real assembly pass substitutes asmjit's `kOptimizedAlign` NOPs for that padding.
fn rewrite_align_directives(variants: &mut [Vec<String>]) -> Option<()> {
    let alignments: Vec<Vec<_>> = variants
        .iter()
        .map(|lines| {
            lines
                .iter()
                .enumerate()
                .filter_map(|(i, line)| parse_align_directive(line).map(|align| (i, align)))
                .collect()
        })
        .collect();
    if alignments.iter().all(Vec::is_empty) {
        return Some(());
    }
    let sizing: Vec<Vec<String>> = variants
        .iter()
        .zip(&alignments)
        .map(|(lines, alignments)| {
            let mut probe = Vec::new();
            let mut start = 0;
            for &(index, align) in alignments {
                probe.extend(lines[start..index].iter().map(|line| sizing_line(line)));
                probe.push(format!(".Lbefore_align{index}:"));
                probe.push(format!(".balign {align}, 0x90"));
                probe.push(format!(".Lafter_align{index}:"));
                start = index + 1;
            }
            for &(index, _) in alignments {
                probe.push(format!(
                    ".long .Lafter_align{index} - .Lbefore_align{index}"
                ));
            }
            probe
        })
        .collect();
    for ((lines, alignments), bytes) in variants
        .iter_mut()
        .zip(alignments)
        .zip(gnu_as_variants(&sizing)?)
    {
        let padding_table = bytes.get(bytes.len().checked_sub(4 * alignments.len())?..)?;
        for ((index, _), &padding) in alignments.into_iter().zip(padding_table.as_chunks::<4>().0) {
            let padding = u32::from_le_bytes(padding) as usize;
            lines[index] = asmjit_align_nop_bytes(padding);
        }
    }
    Some(())
}

/// A dump line whose assembled size matches the original, without undefined labels.
fn sizing_line(line: &str) -> String {
    if line.starts_with(".long ") {
        return ".byte 0x00, 0x00, 0x00, 0x00".into();
    }
    if let Some((dst, _)) = line
        .strip_prefix("lea ")
        .and_then(|rest| rest.split_once(", "))
        && (line.contains("ptr [rip") || line.contains("ptr [L") || line.contains("ptr [label_"))
    {
        return format!("lea {dst}, [rip + 0]");
    }
    // `short jmp L` becomes `jmp L` in `erts_to_arinsal`; GNU `as` of a prefix cannot see L.
    if let Some((op, target)) = line.split_once(' ')
        && op.starts_with('j')
        && !target.contains(' ')
        && is_reloc_code_target(target)
    {
        return ".byte 0xeb, 0x00".into();
    }
    line.to_string()
}

/// A dump branch target whose rel32 depends on code layout outside this snippet.
fn is_reloc_code_target(target: &str) -> bool {
    target.starts_with('L')
        || target.starts_with("label_")
        || target.contains('/')
        || mfa_ident_at(target, 0).is_some_and(|(end, _)| end == target.len())
}

/// RIP-relative `lea` to a label not present in this snippet: keep the 7-byte encoding, mask
/// disp32. Forward labels that *are* in the snippet keep their real displacement.
fn lea_forward_placeholder(
    line: &str,
    fill: u8,
    label_in_snippet: impl Fn(&str) -> bool,
) -> Option<String> {
    let rest = line.strip_prefix("lea ")?;
    let (reg, mem) = rest.split_once(", qword ptr [")?;
    let inner = mem.strip_suffix(']')?;
    let target = inner.split(['+', '-']).next()?.trim();
    if label_in_snippet(target) || !is_reloc_code_target(target) {
        return None;
    }
    let gp = gp_from_dump_name(reg)?;
    let disp = if fill == 0 { 0 } else { -1 };
    let assembler = &mut arinsal_x64::enc::Emitter::new();
    encode(assembler, |e| {
        e.lea(gp, arinsal_x64::enc::Mem::rip(disp, 8))
    })
    .ok()?;
    let bytes = &assembler.bytes;
    (!bytes.is_empty()).then(|| {
        format!(
            ".byte {}",
            bytes
                .iter()
                .map(|byte| format!("{byte:#04x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

fn branch_placeholder(op: &str, fill: u8) -> String {
    let op = op.strip_prefix("{disp32} ").unwrap_or(op);
    let (short, condition) = if let Some(jump) = op.strip_prefix("short j") {
        (true, jump)
    } else if let Some(jump) = op.strip_prefix("j") {
        (false, jump)
    } else {
        (false, op)
    };
    let condition = match condition {
        "mp" => None,
        "o" => Some(0),
        "no" => Some(1),
        "b" | "c" | "nae" => Some(2),
        "ae" | "nb" | "nc" => Some(3),
        "e" | "z" => Some(4),
        "ne" | "nz" => Some(5),
        "be" | "na" => Some(6),
        "a" | "nbe" => Some(7),
        "s" => Some(8),
        "ns" => Some(9),
        "p" | "pe" => Some(10),
        "np" | "po" => Some(11),
        "l" | "nge" => Some(12),
        "ge" | "nl" => Some(13),
        "le" | "ng" => Some(14),
        "g" | "nle" => Some(15),
        _ => None,
    };
    let (opcode, width): (Vec<u8>, usize) = match (short, condition) {
        (_, None) if op == "call" => (vec![0xe8], 4),
        (_, None) if op == "jmp" => (vec![0xe9], 4),
        (true, None) if op == "short jmp" => (vec![0xeb], 1),
        (true, Some(cc)) => (vec![0x70 | cc], 1),
        (false, Some(cc)) => (vec![0x0f, 0x80 | cc], 4),
        _ => panic!("unknown jump `{op}`"),
    };
    let bytes = opcode
        .into_iter()
        .chain(std::iter::repeat_n(fill, width))
        .map(|byte| format!("{byte:#04x}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(".byte {bytes}")
}

/// Absolute immediate too large to be a tagged small / displacement: erts' literals,
/// exports, BIF/NIF pointers, and this crate's dummy function pointers.
pub fn is_address_immediate(value: u64) -> bool {
    value >= (1 << 32)
}

fn rewrite_embedded_atoms(line: &str, atom_variant: usize) -> Option<String> {
    let rest = line
        .strip_prefix(".db ")
        .or_else(|| line.strip_prefix(".byte "))?;
    let mut bytes = Vec::new();
    for part in rest.split(", ") {
        bytes.push(u8::from_str_radix(part.trim_start_matches("0x"), 16).ok()?);
    }
    if bytes.len() < 8 || !bytes.len().is_multiple_of(8) {
        return None;
    }
    let index_bits = match atom_variant {
        0 => 0x80_u64,
        1 => 0x7fff_ffc0 & !0x80,
        2 => 0x100,
        _ => unreachable!(),
    };
    let mut changed = false;
    for chunk in bytes.as_chunks_mut::<8>().0 {
        let mut word = u64::from_le_bytes(*chunk);
        if word & 0x3f == 0x0b {
            word = (word & 0x3f) | index_bits;
            chunk.copy_from_slice(&word.to_le_bytes());
            changed = true;
        }
    }
    changed.then(|| {
        format!(
            ".byte {}",
            bytes
                .iter()
                .map(|byte| format!("{byte:#04x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// Compares `ours` with erts' assembler text, ignoring out-of-span branch relocations,
/// absolute runtime-call targets, process-local atom indices, and absolute immediates for
/// literals/exports/BIF pointers (`>= 1<<32`). `None` without binutils.
pub fn matches_with_global_jumps(lines: &[String], ours: &[u8], unbound: &[&str]) -> Option<bool> {
    matches_with_global_jumps_at(lines, ours, unbound, 0)
}

/// Compares a module instruction at its real code-section offset, preserving erts' alignment.
pub fn matches_with_global_jumps_at(
    lines: &[String],
    ours: &[u8],
    unbound: &[&str],
    code_offset: usize,
) -> Option<bool> {
    let comparison = DumpComparison {
        lines,
        ours,
        unbound,
        code_offset,
    };
    match compare_dump_group(&[comparison]).pop()? {
        DumpMismatch::Match => Some(true),
        DumpMismatch::Mismatch(_) => Some(false),
        DumpMismatch::AssemblyFailed => None,
    }
}

/// One comparison against a function from the erts assembler dump.
pub struct DumpComparison<'a> {
    /// Normalized assembly lines from `+JDdump`.
    pub lines: &'a [String],
    /// Generated bytes for this function.
    pub ours: &'a [u8],
    /// Runtime fragments that are unbound in the generated code.
    pub unbound: &'a [&'a str],
    /// Start of the function in the original code section, including leading alignment.
    pub code_offset: usize,
}

impl DumpComparison<'_> {
    fn assembly_offset(&self) -> usize {
        // The prefix sets the alignment of the snippet. Relocatable addresses and
        // distances within the section are independent of any whole alignment units.
        let alignment = self
            .lines
            .iter()
            .filter_map(|line| parse_align_directive(line))
            .max()
            .unwrap_or(1);
        self.code_offset % alignment
    }
}

/// Outcome of comparing generated code with the erts assembler dump.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DumpMismatch {
    /// The unmasked bytes agree.
    Match,
    /// The first unmasked byte that differs, or the end of the shorter sequence.
    Mismatch(usize),
    /// GNU as did not yield usable bytes for the comparison.
    AssemblyFailed,
}

/// Compare each input and identify its first unmasked difference.
pub fn first_dump_mismatches(comparisons: &[DumpComparison<'_>]) -> Vec<DumpMismatch> {
    // Bound the size of the object containing the variants and their alignment prefixes.
    comparisons
        .chunks(32)
        .flat_map(compare_dump_group)
        .collect()
}

const MASK_VARIANTS: usize = 6;

fn dump_variants(
    comparison: &DumpComparison<'_>,
    all_near: bool,
    short_external: bool,
) -> (Vec<Vec<String>>, bool) {
    let stripped = strip_aligned_call_probes(comparison.lines);
    let lines = stripped.as_slice();
    let unbound = comparison.unbound;
    // `emit_leave_runtime<eCodeIndex>` loads `the_active_code_index` by its process-local
    // address. This symbol moves between the short-lived reference `erl` and this test process.
    let active_code_index = &raw const crate::x86::rt::the_active_code_index as u64;
    let normalized: Vec<String> = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if line.starts_with("mov rdi, ")
                && lines
                    .get(index + 1)
                    .is_some_and(|next| next == "mov edi, dword ptr [rdi]")
            {
                format!("movabs rdi, {active_code_index}")
            } else {
                line.clone()
            }
        })
        .collect();
    let label_line: std::collections::HashMap<&str, usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| line.strip_suffix(':').map(|name| (name, index)))
        .collect();
    let external_label = lines.iter().any(|line| {
        let Some((_, target)) = line.rsplit_once(' ') else {
            return false;
        };
        !label_line.contains_key(target) && is_reloc_code_target(target)
    });
    let placeholder = |fill: u8, atom_variant: usize| -> Vec<String> {
        normalized
            .iter()
            .map(|line| {
                // Atom table indices are process-local. Keep the two tag bytes fixed and vary
                // only the index bits while comparing the x86 instruction encoding.
                if let Some((instruction, immediate)) = line.split_once(", ")
                    && (instruction.starts_with("mov ") || instruction.starts_with("cmp "))
                    && let Ok(value) = immediate.parse::<u32>()
                    && value & 0x3f == 0x0b
                    && i8::try_from(value).is_err()
                {
                    let index_bits = match atom_variant {
                        0 => 0x80,
                        1 => 0x7fff_ffc0 & !0x80,
                        2 => 0x100,
                        _ => unreachable!(),
                    };
                    let value = (value & 0x3f) | index_bits;
                    return format!("{instruction}, {value}");
                }
                // Absolute immediates for literals, exports and BIF/NIF pointers. GNU `as`
                // shortens `mov r64, 0` / `mov r64, -1`, so keep a 10-byte `movabs` and vary
                // the whole 64-bit payload.
                if let Some((instruction, immediate)) = line.split_once(", ")
                    && (instruction.starts_with("mov") || instruction.starts_with("long mov"))
                    && let Ok(value) = immediate.parse::<u64>()
                    && is_address_immediate(value)
                {
                    // Both immediates assemble as 10-byte `movabs`; their XOR is `u64::MAX`.
                    // `0` / `-1` would shorten under GNU `as`.
                    let fill_imm = if fill == 0 {
                        1_u64 << 32
                    } else {
                        !(1_u64 << 32)
                    };
                    let dest = instruction.rsplit(' ').next().unwrap_or(instruction);
                    return format!("movabs {dest}, {fill_imm}");
                }
                if let Some(hex) = line
                    .strip_prefix(".dq ")
                    .or_else(|| line.strip_prefix(".quad "))
                    && let Ok(value) = u64::from_str_radix(hex.trim_start_matches("0x"), 16)
                    && is_address_immediate(value)
                {
                    return format!(
                        ".byte {}",
                        std::iter::repeat_n(fill, 8)
                            .map(|byte| format!("{byte:#04x}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                if let Some(rewritten) = rewrite_embedded_atoms(line, atom_variant) {
                    return rewritten;
                }
                if line.contains("ptr [rip + 0]") && fill != 0 {
                    return line.replace("ptr [rip + 0]", "ptr [rip - 1]");
                }
                // `runtime_call` / `abs_jmp`: asmjit's 6-byte `REX call/jmp rel32` to an
                // absolute address, relocated at load; the address is erts' own.
                if let Some((op, target)) = line.split_once(' ')
                    && (op == "call" || op == "jmp")
                    && target.parse::<u64>().is_ok()
                {
                    let opcode = if op == "call" { 0xe8 } else { 0xe9 };
                    return format!(
                        ".byte 0x40, {opcode:#04x}, {fill:#04x}, {fill:#04x}, {fill:#04x}, {fill:#04x}"
                    );
                }
                if let Some(rewritten) =
                    lea_forward_placeholder(line, fill, |target| label_line.contains_key(target))
                {
                    return rewritten;
                }
                if let Some((op, target)) = line.split_once(" global::") {
                    // A fragment Arinsal does not emit yet is unbound here, so asmjit's rule gives
                    // the near form where erts reached it backward with rel8; with fragments
                    // missing, the layout also moves bound targets out of rel8 reach
                    // (`all_near`).
                    let op = match op.strip_prefix("short ") {
                        Some(near) if all_near || unbound.contains(&target) => near,
                        _ => op,
                    };
                    return branch_placeholder(op, fill);
                }
                // asmjit's `a.long_().jcc(label)` dumps as `long jcc Lnnn`. Module code
                // uses that for dispatch-table thunks (`i_test_yield` → `i_test_yield_shared`).
                let (prefix, operation) = if let Some(near) = line.strip_prefix("{disp32} ") {
                    ("{disp32} ", near)
                } else if let Some(near) = line.strip_prefix("long ")
                    && near.starts_with('j')
                {
                    ("{disp32} ", near)
                } else {
                    ("", line.as_str())
                };
                let Some((op, target)) = operation.split_once(' ') else {
                    return line.clone();
                };
                // Mask rel32 to labels not bound in this snippet (other functions, MFA,
                // global fragments). Bound local labels keep their displacement.
                // `erts_to_arinsal` already forced `{disp32}` on dumped near jumps and
                // stripped `short` so GNU `as` encodes those as rel8; do not re-widen them.
                if (op != "call" && !op.starts_with('j'))
                    || label_line.contains_key(target)
                    || !is_reloc_code_target(target)
                {
                    return line.clone();
                }
                let op = match op.strip_prefix("short ") {
                    Some(near) if all_near => near.to_string(),
                    Some(_) => op.to_string(),
                    None if short_external && op != "call" => format!("short {op}"),
                    None => op.to_string(),
                };
                let op = format!("{prefix}{op}");
                branch_placeholder(&op, fill)
            })
            .map(|line| asmjit_encode_alu_imm(&line).unwrap_or(line))
            .flat_map(|line| asmjit_rel32_jump(&line).unwrap_or_else(|| vec![line]))
            .collect()
    };
    let code_offset = comparison.assembly_offset();
    let mut variants = Vec::with_capacity(MASK_VARIANTS);
    for atom_variant in 0..3 {
        for fill in [0, 0xff] {
            let mut lines = placeholder(fill, atom_variant);
            if code_offset != 0 {
                lines.insert(0, format!(".fill {code_offset}, 1, 0"));
            }
            variants.push(lines);
        }
    }
    (variants, external_label)
}

fn compare_dump_group(comparisons: &[DumpComparison<'_>]) -> Vec<DumpMismatch> {
    let mut variants = Vec::with_capacity(comparisons.len() * MASK_VARIANTS);
    let external_labels: Vec<bool> = comparisons
        .iter()
        .map(|comparison| {
            let (inputs, external_label) = dump_variants(comparison, false, false);
            variants.extend(inputs);
            external_label
        })
        .collect();
    let Some(assembled) = assemble_variants(variants) else {
        return vec![DumpMismatch::AssemblyFailed; comparisons.len()];
    };
    comparisons
        .iter()
        .zip(external_labels)
        .zip(assembled.as_chunks::<MASK_VARIANTS>().0)
        .map(|((comparison, external_label), variants)| {
            let primary = variant_mismatch(comparison, variants);
            if !matches!(primary, DumpMismatch::Mismatch(_)) {
                return primary;
            }
            let mismatch_at = |all_near, short_external| {
                let (inputs, _) = dump_variants(comparison, all_near, short_external);
                let Some(variants) = assemble_variants(inputs) else {
                    return DumpMismatch::AssemblyFailed;
                };
                variant_mismatch(comparison, &variants)
            };
            if !comparison.unbound.is_empty() || external_label {
                let near = mismatch_at(true, false);
                if !matches!(near, DumpMismatch::Mismatch(_)) {
                    return near;
                }
            }
            if external_label {
                let short = mismatch_at(false, true);
                if !matches!(short, DumpMismatch::Mismatch(_)) {
                    return short;
                }
            }
            primary
        })
        .collect()
}

fn assemble_variants(mut variants: Vec<Vec<String>>) -> Option<Vec<Vec<u8>>> {
    rewrite_align_directives(&mut variants)?;
    gnu_as_variants(&variants)
}

fn variant_mismatch(comparison: &DumpComparison<'_>, variants: &[Vec<u8>]) -> DumpMismatch {
    let code_offset = comparison.assembly_offset();
    let mut variants = variants.iter().map(|bytes| bytes.get(code_offset..));
    let Some(Some(baseline)) = variants.next() else {
        return DumpMismatch::AssemblyFailed;
    };
    let mut varying_bits = vec![0; baseline.len()];
    for bytes in variants {
        let Some(bytes) = bytes else {
            return DumpMismatch::AssemblyFailed;
        };
        if bytes.len() != baseline.len() {
            return DumpMismatch::Mismatch(0);
        }
        for (mask, (base, byte)) in varying_bits.iter_mut().zip(baseline.iter().zip(bytes)) {
            *mask |= base ^ byte;
        }
    }
    let ours = comparison.ours;
    let n = ours.len().min(baseline.len());
    for index in 0..n {
        if (ours[index] ^ baseline[index]) & !varying_bits[index] != 0 {
            return DumpMismatch::Mismatch(index);
        }
    }
    if ours.len() != baseline.len() {
        DumpMismatch::Mismatch(n)
    } else {
        DumpMismatch::Match
    }
}

/// True when any `.asm` in the erts dump directory contains a `[rbx±disp]` operand.
#[cfg(test)]
fn dump_has_rbx_disp(disp: i32) -> bool {
    let Some(dir) = dump_dir() else {
        return false;
    };
    let needle = if disp == 0 {
        "[rbx]".to_string()
    } else if disp > 0 {
        format!("[rbx+{disp}]")
    } else {
        format!("[rbx{disp}]")
    };
    std::fs::read_dir(dir).ok().is_some_and(|entries| {
        entries.flatten().any(|entry| {
            entry.path().extension().is_some_and(|ext| ext == "asm")
                && std::fs::read_to_string(entry.path()).is_ok_and(|text| text.contains(&needle))
        })
    })
}

#[test]
fn scheduler_register_displacements_match_erts_dump() {
    use crate::x86::beam_asm::{f_ref_disp, x_ref_disp};
    use crate::{
        ERL_BITS_STATE_DISP, F_REG_ARRAY_DISP, RUNTIME_STACK_DISP, START_TIME_DISP,
        START_TIME_I_DISP, tmp_mem_disp,
    };

    let Some(dump) = erts_dump("beam_asm_global") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let disps: Vec<i32> = dump.lines().filter_map(rbx_disp).collect();
    assert!(
        disps.contains(&RUNTIME_STACK_DISP),
        "beam_asm_global.asm should address runtime_stack at [rbx{RUNTIME_STACK_DISP}]"
    );
    assert!(
        disps.contains(&tmp_mem_disp(0)),
        "beam_asm_global.asm should address TMP_MEM1q at [rbx{}]",
        tmp_mem_disp(0)
    );
    assert!(
        disps.contains(&ERL_BITS_STATE_DISP) || dump_has_rbx_disp(ERL_BITS_STATE_DISP),
        "erts dump should address erl_bits_state at [rbx{ERL_BITS_STATE_DISP}]"
    );
    assert!(
        disps.contains(&START_TIME_I_DISP),
        "process_main should zero start_time_i at [rbx{START_TIME_I_DISP}]"
    );
    assert!(
        disps.contains(&START_TIME_DISP),
        "process_main should zero start_time at [rbx{START_TIME_DISP}]"
    );

    let x1026 = x_ref_disp(1026);
    similar_asserts::assert_eq!(x1026, 1026 * 8);
    // `getXRef(1026)` is the last allocated X slot; boot dumps may not mention it as a
    // literal, so compare our encoding to GNU `as` of erts' dump spelling.
    let assembler = &mut arinsal_x64::enc::Emitter::new();
    encode(assembler, |e| {
        e.mov_rm(
            arinsal_x64::enc::RAX,
            crate::x86::beam_asm::get_x_ref_at(1026, 8),
        )
    })
    .unwrap();
    let ours = assembler.bytes.to_vec();
    if let Some(expected) = gnu_as(&[format!("mov rax, qword ptr [rbx+{x1026}]")]) {
        similar_asserts::assert_eq!(ours, expected);
    }

    let f0 = f_ref_disp(0);
    similar_asserts::assert_eq!(f0, F_REG_ARRAY_DISP);
    let assembler = &mut arinsal_x64::enc::Emitter::new();
    encode(assembler, |e| {
        e.mov_rm(arinsal_x64::enc::RAX, crate::x86::beam_asm::get_f_ref(0, 8))
    })
    .unwrap();
    let ours = assembler.bytes.to_vec();
    if let Some(expected) = gnu_as(&[format!("mov rax, qword ptr [rbx+{f0}]")]) {
        similar_asserts::assert_eq!(ours, expected);
    }
    if let Some(scan) = erts_dump("erl_scan") {
        let f_disps: Vec<i32> = scan.lines().filter_map(rbx_disp).collect();
        assert!(
            f_disps.iter().any(|d| *d >= f0 && (*d - f0) % 8 == 0)
                || dump_has_rbx_disp(f0)
                || dump_has_rbx_disp(f_ref_disp(8)),
            "erl_scan.asm / dump dir should address f_reg_array at [rbx+{f0}] (or f[8])"
        );
    }
}

/// A dummy function pointer that stands in for a BIF or NIF body in an emitted snippet.
pub const TEST_FUNCTION_POINTER: usize = 0x1234_5678_9abc_def0;
/// A dummy export pointer that stands in for an `Export *` in an emitted snippet.
pub const TEST_EXPORT_POINTER: usize = 0x2345_6789_abcd_ef01;

/// The instruction blocks of a whole dump, `# <print name>` each with its lines.
pub fn full_dump_blocks(dump: &str) -> Vec<(String, Vec<String>)> {
    let is_header = |line: &str| {
        line.strip_prefix("# ").is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
    };
    let mut blocks = Vec::new();
    let mut current: Option<(String, Vec<String>)> = None;
    for line in dump.lines() {
        if line.starts_with("global::") {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
            continue;
        }
        if is_header(line) {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
            current = Some((line[2..].to_owned(), Vec::new()));
        } else if let Some((_, lines)) = current.as_mut()
            && !line.starts_with('#')
        {
            lines.push(line.trim().to_owned());
        }
    }
    blocks.extend(current);
    blocks
}

/// The code lines of one dumped instruction block, as GNU `as` reads them at `code_offset`.
pub fn module_code_lines(lines: &[String], op_name: &str, code_offset: usize) -> Vec<String> {
    let mut in_code = true;
    let mut result = lines
        .iter()
        .filter_map(|line| {
            if line.starts_with(".section .rodata") {
                in_code = false;
                return None;
            }
            if line.starts_with(".section .text") {
                in_code = true;
                return None;
            }
            if !in_code {
                return None;
            }
            let line = if let Some((prefix, address)) = line.split_once("ptr [") {
                let address = address.trim_end_matches(']');
                if address.starts_with('L')
                    || address.starts_with("label_")
                    || address.contains('/')
                {
                    format!("{prefix}ptr [rip + 0]")
                } else {
                    erts_to_arinsal(line)
                }
            } else {
                erts_to_arinsal(line)
            };
            let line = line
                .strip_prefix("align ")
                .map(|alignment| format!(".balign {alignment}"))
                .unwrap_or(line);
            let line = line
                .strip_prefix(".dq ")
                .map(|value| format!(".quad {value}"))
                .unwrap_or(line);
            let line = if let Some((op, value)) = line.split_once(", ")
                && op.starts_with("mov ")
                && value
                    .parse::<u64>()
                    .is_ok_and(|value| (1 << 32..1 << 47).contains(&value))
            {
                let register = op.trim_start_matches("mov ");
                let pointer = if (op_name.starts_with("call_light_bif") || op_name == "send")
                    && register == "rcx"
                {
                    TEST_EXPORT_POINTER
                } else if op_name == "i_call_on_load_function" && register == "rcx" {
                    std::ptr::from_ref(&crate::x86::instr_bif::CALL_ON_LOAD_MFA) as usize
                } else {
                    TEST_FUNCTION_POINTER
                };
                format!("{op}, {pointer}")
            } else {
                line
            };
            Some(line)
        })
        .collect::<Vec<_>>();
    let Some((align_at, alignment)) = result.iter().enumerate().find_map(|(index, line)| {
        line.strip_prefix(".balign ")
            .and_then(|alignment| alignment.parse::<usize>().ok())
            .map(|alignment| (index, alignment))
    }) else {
        return result;
    };
    if result[..align_at].iter().any(|line| !line.ends_with(':')) {
        return result;
    }
    let pad = (alignment - code_offset % alignment) % alignment;
    if pad == 0 {
        result.remove(align_at);
        return result;
    }
    let nops: [&[u8]; 9] = [
        &[0x90],
        &[0x66, 0x90],
        &[0x0f, 0x1f, 0x00],
        &[0x0f, 0x1f, 0x40, 0x00],
        &[0x0f, 0x1f, 0x44, 0x00, 0x00],
        &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
        &[0x0f, 0x1f, 0x80, 0x00, 0x00, 0x00, 0x00],
        &[0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0x66, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
    ];
    let mut bytes = Vec::new();
    let mut remaining = pad;
    while remaining > 0 {
        let count = remaining.min(nops.len());
        bytes.extend_from_slice(nops[count - 1]);
        remaining -= count;
    }
    result[align_at] = format!(
        ".byte {}",
        bytes
            .iter()
            .map(|byte| format!("{byte:#04x}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    result
}

/// Compiles `modules` (name, source, extra `erlc` flags) and loads them into
/// `erl +D +JDdump true` (the debugger with line breakpoints on), returning erts' dump of
/// each; `None` (the test is skipped) without `erlc`/`erl`.
pub fn erts_dump_of(modules: &[(&str, &str, &[&str])]) -> Option<Vec<String>> {
    let dir = std::env::temp_dir().join(format!("arinsal-x86-meta-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut loads = String::from("code:add_patha(\".\"), ");
    for (name, source, flags) in modules {
        std::fs::write(dir.join(format!("{name}.erl")), source).unwrap();
        let compiled = Command::new("timeout")
            .args(["60", "erlc"])
            .args(*flags)
            .arg(format!("{name}.erl"))
            .current_dir(&dir)
            .status_polled()
            .is_ok_and(|status| status.success());
        if !compiled {
            eprintln!("skipping: erlc failed or is not available");
            return None;
        }
        loads.push_str(&format!("{{module, _}} = code:load_file({name}), "));
    }
    // A one-shot node: `halt()` ends it once the modules are loaded and dumped.
    let dumped = Command::new("timeout")
        .args(["60", "erl", "+D", "+JDdump", "true", "-noshell", "-eval"])
        .arg(format!("{loads}halt()."))
        .current_dir(&dir)
        .status_polled()
        .is_ok_and(|status| status.success());
    let dumps = modules
        .iter()
        .map(|(name, _, _)| {
            let bytes = std::fs::read(dir.join(format!("{name}.asm"))).ok()?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        })
        .collect::<Option<Vec<_>>>();
    let _ = std::fs::remove_dir_all(&dir);
    if !dumped || dumps.is_none() {
        eprintln!("skipping: erl +JDdump failed or is not available");
    }
    dumps.filter(|_| dumped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gnu_len(line: &str) -> Option<usize> {
        gnu_as(&[line.to_string()]).map(|bytes| bytes.len())
    }

    #[test]
    fn atom_cmp_mem_imm_encoder_keeps_variant_lengths_equal() {
        // The three atom-index fill patterns dump_first_mismatch uses. Byte-sized `cmp al`
        // truncates 0x10b → 0xb under GNU `as`; encoding with the x86 emitter keeps the
        // variants the same length as a qword `cmp`.
        let variants = [0x8b_u32, 0x7fff_ff4b, 0x10b];
        for dst in ["qword ptr [rbx]", "al", "rsi"] {
            let encoded_len: Vec<usize> = variants
                .iter()
                .map(|value| {
                    let line = format!("cmp {dst}, {value}");
                    let encoded = asmjit_encode_alu_imm(&line).unwrap_or(line);
                    gnu_len(&encoded).expect("assemble encoded cmp")
                })
                .collect();
            similar_asserts::assert_eq!(encoded_len[0], encoded_len[1]);
            similar_asserts::assert_eq!(encoded_len[0], encoded_len[2]);
        }
        let truncated = gnu_as(&["cmp al, 267".to_string()]).expect("cmp al, 0x10b");
        similar_asserts::assert_eq!(truncated, vec![0x3c, 0x0b]);
        let encoded = asmjit_encode_alu_imm("cmp al, 267").expect("encode cmp al");
        let bytes = gnu_as(&[encoded]).expect("assemble encoded cmp al");
        similar_asserts::assert_eq!(bytes, vec![0x3c, 0x0b]);
    }

    #[test]
    fn balign_uses_asmjit_optimized_nops_not_gnu_as() {
        similar_asserts::assert_eq!(
            asmjit_align_nop_bytes(6),
            ".byte 0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00"
        );
        let mut variants = [
            [".fill 2, 1, 0", ".balign 8", "nop"]
                .map(str::to_owned)
                .to_vec(),
            ["nop", ".balign 4", "mov rax, rbx", ".balign 8"]
                .map(str::to_owned)
                .to_vec(),
        ];
        rewrite_align_directives(&mut variants).expect("measure GNU as padding");
        similar_asserts::assert_eq!(variants[0][1], asmjit_align_nop_bytes(6));
        similar_asserts::assert_eq!(variants[0][2], "nop");
        similar_asserts::assert_eq!(variants[1][1], ".byte 0x0f, 0x1f, 0x00");
        similar_asserts::assert_eq!(variants[1][3], ".byte 0x90");
    }

    #[test]
    fn gnu_as_variants_preserve_local_label_offsets() {
        let variants = [
            ["jmp join/2", ".byte 0", "{disp32} join/2:", "ret"],
            ["jmp join/2", ".byte 0, 0", "{disp32} join/2:", "ret"],
        ]
        .map(|lines| lines.map(str::to_owned).to_vec());
        let assembled = gnu_as_variants(&variants).expect("assemble variants in separate sections");
        for (bytes, lines) in assembled.into_iter().zip(&variants) {
            similar_asserts::assert_eq!(bytes, gnu_as(lines).expect("assemble variant alone"));
        }
    }

    #[test]
    fn grouped_dump_comparison_keeps_alignment_and_mismatch_offsets() {
        let lines = ["label_1:", "nop", ".balign 8", "jmp label_1"].map(str::to_owned);
        let mut original = vec![".fill 12346, 1, 0".to_owned()];
        original.extend_from_slice(&lines);
        let mut original = [original];
        rewrite_align_directives(&mut original).expect("measure padding at the original offset");
        let bytes = gnu_as(&original[0]).expect("assemble at the original offset");
        let bytes = &bytes[12346..];
        let mut mismatched = bytes.to_vec();
        mismatched[0] = 0xcc;
        let comparisons = [bytes, &mismatched].map(|ours| DumpComparison {
            lines: &lines,
            ours,
            unbound: &[],
            code_offset: 12346,
        });
        similar_asserts::assert_eq!(
            first_dump_mismatches(&comparisons),
            [DumpMismatch::Match, DumpMismatch::Mismatch(0)]
        );
    }

    #[test]
    fn local_near_jnz_is_not_shortened_by_gnu_as() {
        let lines = [
            "test byte ptr [rbx], 2",
            "jnz label_1",
            "nop",
            "label_1:",
            "ret",
        ]
        .into_iter()
        .map(erts_to_arinsal)
        .collect::<Vec<_>>();
        let ours = [
            0xf6, 0x03, 0x02, 0x0f, 0x85, 0x01, 0x00, 0x00, 0x00, 0x90, 0xc3,
        ];
        similar_asserts::assert_eq!(matches_with_global_jumps(&lines, &ours, &[]), Some(true));
    }

    #[test]
    fn jdump_prefixes_jump_mnemonics_and_preserves_mfa_labels() {
        for (dump, rewritten) in [
            ("join/2:", "join/2:"),
            ("jmp/1:", "jmp/1:"),
            ("jmp join/2", "{disp32} jmp join/2"),
            ("long jnz label_1", "{disp32} jnz label_1"),
            ("short jnz label_1", "jnz label_1"),
            ("short jmp global::error", "short jmp global::error"),
            ("jmp rax", "jmp rax"),
        ] {
            similar_asserts::assert_eq!(erts_to_arinsal(dump), rewritten);
        }
    }

    #[test]
    fn dump_functions_keeps_bs_interior_comments_in_the_op() {
        let dump = "\
# i_func_info_IaaI
# m:f/0
    nop
# i_bs_match_fS
    mov rax, 1
# get_tail
    mov rax, 2
# i_bs_create_bin_jItd
    mov rax, 3
# done
    mov rax, 4
# i_move_sd
    ret
";
        let functions = dump_functions(dump);
        assert_eq!(functions.len(), 1);
        let names: Vec<&str> = functions[0]
            .ops
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        similar_asserts::assert_eq!(
            names,
            [
                "i_func_info_IaaI",
                "i_bs_match_fS",
                "i_bs_create_bin_jItd",
                "i_move_sd"
            ]
        );
        similar_asserts::assert_eq!(functions[0].ops[1].1, ["mov rax, 1", "mov rax, 2"]);
        similar_asserts::assert_eq!(functions[0].ops[2].1, ["mov rax, 3", "mov rax, 4"]);
    }

    #[test]
    fn jdump_r13_displacements_are_erts_process_fields() {
        let Some(_) = erts_dump("lists") else {
            eprintln!("skipping: `erl +JDdump true` unavailable");
            return;
        };
        let allowed: std::collections::BTreeSet<i32> =
            crate::common::process::ERTS_X86_64_PROCESS_OFFSETS
                .iter()
                .filter(|(name, _)| *name != "frame_pointer" || cfg!(target_os = "linux"))
                .map(|(_, offset)| crate::common::process::erts_host_offset(*offset))
                .collect();
        let mut unknown = std::collections::BTreeSet::new();
        let mut seen = std::collections::BTreeSet::new();
        let dumps: Vec<String> = ["lists", "erlang", "beam_asm_global", "gen_server", "init"]
            .into_iter()
            .filter_map(erts_dump)
            .collect();
        for dump in &dumps {
            let mut rest = dump.as_str();
            while let Some(at) = rest.find("[r13") {
                rest = &rest[at + 4..];
                let offset = if rest.starts_with(']') {
                    0
                } else if let Some(digits) = rest.strip_prefix('+') {
                    let n = digits.bytes().take_while(u8::is_ascii_digit).count();
                    match digits[..n].parse::<i32>() {
                        Ok(offset) => offset,
                        Err(_) => continue,
                    }
                } else {
                    continue;
                };
                seen.insert(offset);
                if !allowed.contains(&offset) {
                    unknown.insert(offset);
                }
            }
        }
        similar_asserts::assert_eq!(unknown, std::collections::BTreeSet::new());
        assert!(
            seen.contains(&0) && seen.contains(&256),
            "dumps must mention common.id and catches: {seen:?}"
        );
    }

    #[test]
    fn rel32_jump_is_explicit_bytes_and_disp() {
        similar_asserts::assert_eq!(
            asmjit_rel32_jump("{disp32} jnz label_274").unwrap(),
            vec![
                ".byte 0x0f, 0x85".to_string(),
                ".long label_274 - . - 4".to_string(),
            ]
        );
        similar_asserts::assert_eq!(
            asmjit_rel32_jump("{disp32} jmp L800").unwrap(),
            vec![".byte 0xe9".to_string(), ".long L800 - . - 4".to_string(),]
        );
        assert!(asmjit_rel32_jump("jnz label_274").is_none());
    }

    #[test]
    fn align_after_untracked_instruction_uses_asmjit_nops() {
        let Some(_) = gnu_as(&[]) else {
            eprintln!("skipping: GNU binutils unavailable");
            return;
        };
        // start≡2, `mov rbp, rsp` (3) + `add rsp, 16` (4) → offset 9 ≡ 1, 3-byte asmjit NOP.
        let mut variants = [[
            ".fill 2, 1, 0",
            "mov rbp, rsp",
            ".byte 0x48, 0x83, 0xc4, 0x10",
            ".balign 4",
        ]
        .map(str::to_owned)
        .to_vec()];
        rewrite_align_directives(&mut variants).expect("measure GNU as padding");
        similar_asserts::assert_eq!(variants[0][3], asmjit_align_nop_bytes(3));
    }

    #[test]
    fn aligned_call_probe_is_dropped_before_padding() {
        let lines = [
            "long mov rax, 9223372036854775807",
            "call qword ptr [rax+r12*8]",
            ".byte 0x66, 0x90",
            "call qword ptr [rax+r12*8]",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        similar_asserts::assert_eq!(
            strip_aligned_call_probes(&lines),
            vec![
                "long mov rax, 9223372036854775807".to_string(),
                ".byte 0x66, 0x90".to_string(),
                "call qword ptr [rax+r12*8]".to_string(),
            ]
        );
    }
}

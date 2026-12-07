//! The instructions a module loads into, as BeamAsm's `+JDdump` listings name them: each
//! instruction is logged by `BeamModuleAssembler::emit` as `comment(opc[specific_op].name)`
//! (`# i_move_sd`), in erts (`erl +JDdump true`) and in Arinsal (the `arinsal` CLI with the same
//! flag) alike. A listing is written to `<module>.asm` in the node's working directory when the
//! module is loaded.

use arinsal_beamops::SPECIFIC_OP_NAMES;
use arinsal_difftest::child::{ChildExt as _, CommandExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One instruction of a listing: its specific operation and the operand-type suffix
/// (`i_move_sd` is `i_move` with `sd`).
#[derive(Debug)]
pub(crate) struct ListedOp {
    pub name: String,
    pub suffix: String,
}

/// `name` or `name_suffix`, the listing's spelling of an instruction.
pub(crate) fn spelling(name: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        name.to_owned()
    } else {
        format!("{name}_{suffix}")
    }
}

/// The instructions of a `+JDdump` listing, in order.
pub(crate) fn listing_ops(listing: &str) -> Vec<ListedOp> {
    listing
        .lines()
        .filter_map(|line| line.trim().strip_prefix("# "))
        .filter_map(parse_listed_op)
        .collect()
}

/// The instructions of a listing per function: a function starts at its `i_func_label`, and
/// the instructions before the first one (the module preamble) form the first range.
pub(crate) fn listing_functions(listing: &str) -> Vec<Vec<ListedOp>> {
    let mut functions: Vec<Vec<ListedOp>> = vec![Vec::new()];
    for op in listing_ops(listing) {
        if op.name == "i_func_label" && functions.last().is_some_and(|f| !f.is_empty()) {
            functions.push(Vec::new());
        }
        functions.last_mut().expect("a first range").push(op);
    }
    functions.retain(|function| !function.is_empty());
    functions
}

/// `opc[].name` of every specific operation, for lookups by spelling prefix.
fn specific_op_names() -> &'static std::collections::HashSet<&'static str> {
    static NAMES: std::sync::OnceLock<std::collections::HashSet<&'static str>> =
        std::sync::OnceLock::new();
    NAMES.get_or_init(|| SPECIFIC_OP_NAMES.iter().copied().collect())
}

fn parse_listed_op(text: &str) -> Option<ListedOp> {
    let names = specific_op_names();
    // An instruction without operands is printed as its bare name (`timeout_locked`), which
    // must not be read as `timeout` with the suffix `locked`.
    // The commands of `i_bs_match` print as comments with operands (`test_heap 14`) and are
    // not instructions.
    let whole = text.trim_end();
    if names.contains(whole) {
        return Some(ListedOp {
            name: whole.to_owned(),
            suffix: String::new(),
        });
    }
    // The longest name followed by `_`: names hold no whitespace, so the `_` lies in the
    // first word.
    let word = text.split(char::is_whitespace).next()?;
    let (at, _) = word
        .rmatch_indices('_')
        .find(|(at, _)| names.contains(&word[..*at]))?;
    let suffix = match &word[at + 1..] {
        "" => text[at + 1..].split_whitespace().next()?,
        suffix => suffix,
    };
    Some(ListedOp {
        name: word[..at].to_owned(),
        suffix: suffix.to_owned(),
    })
}

/// The reference node, `erl` on `PATH`.
pub(crate) fn erl() -> PathBuf {
    PathBuf::from("erl")
}

/// This build's node, the `arinsal` CLI next to the test executable.
pub(crate) fn arinsal() -> PathBuf {
    crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`")
}

/// Has `program` (`erl` or the arinsal CLI) with `+JDdump true` and `flags` write the listing
/// of each module into `dir` (`<module>.asm`): every `.beam` is read first, then loaded with
/// `erlang:load_module/2`, which writes the listing of the whole module even when its
/// `-on_load` would replace NIF stubs, and even for a module already loaded (a preloaded
/// one's static NIFs go with the reload, so nothing is read after).
pub(crate) fn dump_listings(
    program: &Path,
    flags: &[&str],
    modules: &[(String, &Path)],
    dir: &Path,
) -> std::io::Result<()> {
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
    let mut child = Command::new("timeout")
        .args(["-s", "KILL", "900"])
        .arg(program)
        .args(["+JDdump", "true"])
        .args(flags)
        .args(["-noshell", "-noinput", "-eval", &eval])
        .env("ERL_AFLAGS", "")
        .env("ERL_FLAGS", "")
        .env("ERL_ZFLAGS", "")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (stdout, stderr) = read_output(&mut child)?;
    // Once the test's in-process node has booted, SIGCHLD is ignored as in erts, so the
    // kernel reaps the child: the exit status is gone and the printed result alone tells.
    let status = match child.wait_polled() {
        Ok(status) => Some(status),
        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => None,
        Err(error) => return Err(error),
    };
    if status.is_some_and(|status| !status.success()) || stdout.trim() != "[]" {
        return Err(std::io::Error::other(format!(
            "{} +JDdump: {status:?} {stdout}{stderr}",
            program.display(),
        )));
    }
    Ok(())
}

/// The child's stdout and stderr, read to their end.
fn read_output(child: &mut std::process::Child) -> std::io::Result<(String, String)> {
    let mut stderr = child.stderr.take().expect("piped stderr");
    let stderr = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stderr, &mut text);
        text
    });
    let mut stdout = Vec::new();
    std::io::Read::read_to_end(&mut child.stdout.take().expect("piped stdout"), &mut stdout)?;
    let stderr = stderr.join().unwrap_or_default();
    Ok((
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    ))
}

/// A fresh directory under the test target's scratch directory.
pub(crate) fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("listing-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

/// The listing `program` writes for `beam` (module `module`) loaded with `flags`, read from a
/// scratch directory of its own.
pub(crate) fn module_listing(
    program: &Path,
    flags: &[&str],
    module: &str,
    beam: &[u8],
) -> std::io::Result<String> {
    let dir = scratch_dir(&format!(
        "{module}-{}",
        program.file_name().unwrap_or_default().to_string_lossy()
    ));
    let path = dir.join(format!("{module}.beam"));
    std::fs::write(&path, beam)?;
    let result = dump_listings(program, flags, &[(module.to_owned(), path.as_path())], &dir)
        .and_then(|()| std::fs::read(dir.join(format!("{module}.asm"))))
        // Atom and string comments may hold bytes that are not UTF-8.
        .map(|listing| String::from_utf8_lossy(&listing).into_owned());
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// `erlc` with `flags` of `source` as `module`; `None` without `erlc`.
pub(crate) fn erlc(module: &str, source: &str, flags: &[&str]) -> Option<Vec<u8>> {
    let dir = scratch_dir(&format!("erlc-{module}"));
    let file = dir.join(format!("{module}.erl"));
    std::fs::write(&file, source).ok()?;
    let output = Command::new("erlc")
        .args(flags)
        .arg("-o")
        .arg(&dir)
        .arg(&file)
        .output_polled()
        .ok()?;
    assert!(
        output.status.success(),
        "erlc failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let beam = std::fs::read(dir.join(format!("{module}.beam"))).ok();
    let _ = std::fs::remove_dir_all(&dir);
    beam
}

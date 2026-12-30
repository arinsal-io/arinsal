//! `+JPperf`: the map and the dump name the same code as `erl` does, with the same source
//! lines, and the regions of the optimizing tier (beyond erts) are named in both.
//! Port of erts/emulator/beam/jit/beam_jit_metadata.cpp (`JitPerfDump`, `JitPerfMap`) and
//! beam_jit_common.cpp (`register_metadata`), OTP-29.1.1.

use crate::common::{arinsal_binary, erl_beam, erl_peer_eval, peer_eval};
use arinsal_difftest::child::CommandExt as _;
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

const SOURCE: &str = r#"
-module(perf_target).
-export([sum/2, 'odd name'/1, 'Up'/0, run/1, install/0]).

run(0) -> ok;
run(N) ->
    500000500000 = sum(1000000, 0),
    run(N - 1).

sum(0, Acc) ->
    Acc;
sum(N, Acc) ->
    sum(N - 1,
        Acc + N).

'odd name'(X) ->
    {ok, Y} = X,
    Y.

'Up'() -> fun(X) -> X + 1 end.

install() ->
    erts_debug:set_internal_state(available_internal_state, true),
    erts_debug:get_internal_state({tier2_install, ?MODULE, sum, 2}),
    ok = erts_debug:get_internal_state(tier2_idle),
    erts_debug:get_internal_state({tier2_installed, ?MODULE, sum, 2}).
"#;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("arinsal-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn flags<'a>(&'a self, mode: &'a str) -> [&'a str; 4] {
        let dir = self.0.to_str().expect("UTF-8 temp dir");
        ["+JPperf", mode, "+JPperfdirectory", dir]
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.0)
            .expect("read temp dir")
            .map(|entry| entry.expect("entry").file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn read(&self, prefix: &str) -> Vec<u8> {
        let files = self.files();
        let name = files
            .iter()
            .find(|name| name.starts_with(prefix))
            .unwrap_or_else(|| panic!("no {prefix} file in {files:?}"));
        std::fs::read(self.0.join(name)).expect("read perf file")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

/// A named piece of code: a `JIT_CODE_LOAD` record with the `JIT_CODE_DEBUG_INFO` before it.
#[derive(Debug)]
struct Piece {
    name: String,
    start: u64,
    size: u64,
    index: u64,
    time: u64,
    /// `(address, line, file)`, without the entry that ends the function.
    lines: Vec<(u64, u32, String)>,
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn text_at(bytes: &[u8], at: usize) -> String {
    let len = bytes[at..].iter().position(|&byte| byte == 0).unwrap();
    String::from_utf8(bytes[at..at + len].to_vec()).expect("UTF-8 text")
}

fn parse_dump(bytes: &[u8]) -> Vec<Piece> {
    assert_eq!(u32_at(bytes, 0), 0x4A69_5444, "magic");
    assert_eq!(u32_at(bytes, 4), 1, "version");
    assert_eq!(u32_at(bytes, 8), 40, "header size");
    let mut time = u64_at(bytes, 24);
    let mut pieces = Vec::new();
    let mut lines = Vec::new();
    let mut at = 40;
    while at < bytes.len() {
        let record = &bytes[at..at + u32_at(bytes, at + 4) as usize];
        let now = u64_at(record, 8);
        assert!(now >= time, "the records are in the order of their time");
        time = now;
        match u32_at(record, 0) {
            0 => {
                let name = text_at(record, 56);
                let size = u64_at(record, 40);
                assert_eq!(record.len(), 56 + name.len() + 1 + size as usize);
                assert_eq!(u64_at(record, 24), u64_at(record, 32), "vma and code_addr");
                pieces.push(Piece {
                    name,
                    start: u64_at(record, 32),
                    size,
                    index: u64_at(record, 48),
                    time,
                    lines: std::mem::take(&mut lines),
                });
            }
            2 => {
                let mut entry = 32;
                for _ in 0..u64_at(record, 24) {
                    let file = text_at(record, entry + 16);
                    let next = entry + 16 + file.len() + 1;
                    lines.push((u64_at(record, entry), u32_at(record, entry + 8), file));
                    entry = next;
                }
                assert_eq!(entry, record.len());
                let (_, line, file) = lines.pop().expect("the entry that ends the function");
                assert_eq!((line, file.as_str()), (0, ""));
            }
            id => panic!("unexpected record {id}"),
        }
        at += record.len();
    }
    pieces
}

/// `(name, start, size)` of every line.
fn parse_map(bytes: &[u8]) -> Vec<(String, u64, u64)> {
    let text = std::str::from_utf8(bytes).expect("UTF-8 map");
    text.lines()
        .map(|line| {
            let mut fields = line.splitn(3, ' ');
            let start = fields.next().unwrap().strip_prefix("0x").unwrap();
            let size = fields.next().unwrap();
            let name = fields.next().unwrap().strip_prefix('$').unwrap();
            (
                name.to_owned(),
                u64::from_str_radix(start, 16).unwrap(),
                u64::from_str_radix(size, 16).unwrap(),
            )
        })
        .collect()
}

/// The pieces of the dump in `dir`, which the map in it names alike.
fn pieces(dir: &TempDir) -> Vec<Piece> {
    let pieces = parse_dump(&dir.read("jit-"));
    let dumped: Vec<_> = pieces
        .iter()
        .map(|piece| (piece.name.clone(), piece.start, piece.size))
        .collect();
    assert_eq!(parse_map(&dir.read("perf-")), dumped);
    for (i, piece) in pieces.iter().enumerate() {
        assert_eq!(piece.index, i as u64 + 1);
    }
    pieces
}

fn target() -> Option<Vec<u8>> {
    let beam = erl_beam("perf_target", SOURCE);
    if beam.is_none() {
        eprintln!("erlc unavailable; skipping");
    }
    beam
}

#[test]
fn map_and_dump_name_the_code_as_erl_does() {
    let Some(beam) = target() else { return };
    let expr = "begin 6 = perf_target:sum(3, 0), {module, sofs} = code:ensure_loaded(sofs), ok end";
    let erl_dir = TempDir::new("perf-dump-erl");
    if erl_peer_eval(&erl_dir.flags("true"), &[&beam], expr).is_none() {
        eprintln!("erl unavailable; skipping");
        return;
    }
    let our_dir = TempDir::new("perf-dump");
    peer_eval(&our_dir.flags("true"), &[&beam], expr);
    let (erl, ours) = (pieces(&erl_dir), pieces(&our_dir));

    /// The pieces of a module in code order, each with its lines and files.
    fn module(pieces: &[Piece], name: &str) -> Vec<(String, Vec<(u32, String)>)> {
        let of_module = format!("{name}:");
        pieces
            .iter()
            .filter(|p| p.name.starts_with(&of_module) && !p.name.ends_with("-Optimized"))
            .map(|p| {
                let lines = p.lines.iter().map(|(_, line, file)| (*line, file.clone()));
                (p.name.clone(), lines.collect())
            })
            .collect()
    }
    for name in [
        "erts_beamasm",
        "perf_target",
        "sofs",
        "lists",
        "erlang",
        "init",
    ] {
        let expected = module(&erl, name);
        assert!(expected.len() > 3, "{name} in the dump of erl");
        assert_eq!(module(&ours, name), expected, "{name}");
    }

    let by_name = |pieces: Vec<Piece>| -> BTreeMap<String, Piece> {
        pieces.into_iter().map(|p| (p.name.clone(), p)).collect()
    };
    let (erl, ours) = (by_name(erl), by_name(ours));
    for name in [
        "perf_target:'odd name'/1",
        "perf_target:'Up'/0-CodeInfoPrologue",
        "perf_target::codeHeader",
        "perf_target::codeFooter",
        "global::process_main",
    ] {
        assert!(erl.contains_key(name) && ours.contains_key(name), "{name}");
    }
    // `load_nif` replaces a function in one step (docs/runtime/code-changes.md).
    let erl: BTreeMap<String, Piece> = erl
        .into_iter()
        .filter(|(name, _)| name != "global::call_nif_early")
        .collect();
    // Fragments erts emits for arm64 and never enters; their code is inline where it is used.
    #[cfg(target_arch = "aarch64")]
    let erl: BTreeMap<String, Piece> = erl
        .into_iter()
        .filter(|(name, _)| {
            !["global::bif_nif_epilogue", "global::bs_size_check_shared"].contains(&name.as_str())
        })
        .collect();
    for (name, theirs) in &erl {
        let Some(piece) = ours.get(name) else {
            panic!("{name} is only in the dump of erl");
        };
        if name.ends_with("-CodeInfoPrologue") || name.ends_with("::codeHeader") {
            assert_eq!(piece.size, theirs.size, "{name}");
        } else if !name.starts_with("global::") && !name.ends_with("::codeFooter") {
            let (ours, theirs) = (piece.size as f64, theirs.size as f64);
            assert!(
                ours < 1.5 * theirs + 64.0 && theirs < 1.5 * ours + 64.0,
                "{name}: {ours} bytes, erl {theirs}"
            );
        }
    }
}

#[test]
fn each_mode_writes_the_files_of_erl() {
    for (flags, expected) in [
        (&["true"][..], &["jit-", "perf-"][..]),
        (&["map"], &["perf-"]),
        (&["dump"], &["jit-"]),
        (&["fp"], &[]),
        (&["true", "no_fp"], &["jit-", "perf-"]),
        (&["true", "false"], &[]),
    ] {
        let run = |eval: &dyn Fn(&[&str])| {
            let dir = TempDir::new("perf-modes");
            let mut args = dir.flags(flags[0]).to_vec();
            for flag in &flags[1..] {
                args.extend(["+JPperf", flag]);
            }
            eval(&args);
            let files = dir.files();
            assert!(
                files.len() == expected.len()
                    && files.iter().zip(expected).all(|(f, e)| f.starts_with(e)),
                "+JPperf {flags:?}: {files:?}, expected {expected:?}"
            );
        };
        run(&|args| drop(peer_eval(args, &[], "ok")));
        run(&|args| assert!(erl_peer_eval(args, &[], "ok").is_some()));
    }
}

/// A region is one more piece, named after its function, with the lines of the function. Each
/// load of the module gets a region of its own; the memory of a purged one is used again, and
/// the time of the records tells which code was at an address.
#[test]
fn regions_are_named_with_their_lines_and_every_install_is_recorded() {
    const ROUNDS: usize = 4;
    let Some(beam) = target() else { return };
    let dir = TempDir::new("perf-regions");
    let expr = format!(
        "begin [begin
             code:purge(perf_target), {{module, _}} = code:load_file(perf_target),
             true = perf_target:install(), 6 = perf_target:sum(3, 0)
         end || _ <- lists:seq(1, {ROUNDS})], ok end"
    );
    let result = peer_eval(&dir.flags("true"), &[&beam], &expr);
    assert_eq!(result, OwnedTerm::atom("ok"));
    let pieces = pieces(&dir);
    let named = |name: &str| pieces.iter().filter(|p| p.name == name).collect::<Vec<_>>();
    let baseline = named("perf_target:sum/2");
    let regions = named("perf_target:sum/2-Optimized");
    assert_eq!((baseline.len(), regions.len()), (ROUNDS, ROUNDS));
    // `sum/2`: its head, and the two lines of its last clause.
    let (head, call, add) = (10, 13, 14);
    for (baseline, region) in baseline.iter().zip(&regions) {
        assert!(baseline.time < region.time, "a region follows its module");
        let lines: Vec<u32> = region.lines.iter().map(|&(_, line, _)| line).collect();
        assert!(
            lines.contains(&add) && lines.iter().all(|line| [head, call, add].contains(line)),
            "{region:?}"
        );
        let span = region.start..region.start + region.size;
        assert!(region.lines.is_sorted_by_key(|&(address, ..)| address));
        for (address, _, file) in &region.lines {
            assert!(span.contains(address), "{region:?}");
            assert!(file.ends_with("perf_target.erl"), "{region:?}");
        }
    }
}

/// `perf record`, `perf inject --jit` and `perf report` of a hot loop: the region is there by
/// name and its samples have the lines of the loop.
#[test]
fn perf_reports_the_region_of_a_hot_loop() {
    let Some(beam) = target() else { return };
    let dir = TempDir::new("perf-record");
    std::fs::write(dir.0.join("perf_target.beam"), beam).expect("write beam");
    let perf = |args: &[&str]| {
        let mut command = Command::new("perf");
        command.args(args).current_dir(&dir.0);
        // Not into `~/.debug`.
        command.env("PERF_BUILDID_DIR", dir.0.join("debug"));
        // `arinsal` asks `erl`, a program of its own in the profile, where OTP is otherwise.
        let root = arinsal_difftest::reference::otp_root().expect("OTP root (erl on PATH)");
        command.env("ARINSAL_OTP_ROOT", root);
        command.output_polled()
    };
    let record = ["record", "-q", "-k", "mono", "-e", "cpu-clock:u", "-o"];
    match perf(&[&record[..], &["probe", "true"]].concat()) {
        Ok(output) if output.status.success() => {}
        other => {
            eprintln!("perf record does not work here; skipping: {other:?}");
            return;
        }
    }
    let stdout = |args: &[&str]| {
        let output = perf(args).expect("run perf");
        assert!(output.status.success(), "perf {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    // Under user-mode emulation `perf` records the emulator, not the program.
    let header = stdout(&["report", "--header-only", "-i", "probe"]);
    let arch = header
        .lines()
        .find_map(|line| line.strip_prefix("# arch : "));
    if arch.expect("the architecture in the header") != std::env::consts::ARCH {
        eprintln!("perf records {arch:?}, this program is emulated; skipping");
        return;
    }
    let cli = arinsal_binary().expect("arinsal CLI not built");
    let mut args = [&record[..], &["raw", cli.to_str().unwrap()]].concat();
    args.extend(dir.flags("true"));
    args.extend(["-noshell", "-noinput", "-pa", "."]);
    args.extend(["+S", "1", "-eval", "perf_target:run(1500), halt()."]);
    stdout(&args);
    stdout(&["inject", "--jit", "-i", "raw", "-o", "jitted"]);
    let report = |sort: &str| {
        stdout(&[
            "report", "--stdio", "-i", "jitted", "-g", "none", "-s", sort,
        ])
    };
    /// The rows as `overhead, what`, the largest first.
    fn rows(report: &str) -> Vec<(f64, String)> {
        report
            .lines()
            .filter_map(|line| {
                let (share, what) = line.trim().split_once('%')?;
                Some((share.parse().ok()?, what.trim().to_owned()))
            })
            .collect()
    }
    let symbols = report("sym");
    let rows_by_symbol = rows(&symbols);
    let (region, name) = &rows_by_symbol[0];
    // The baseline of the loop ran until its region was installed.
    let baseline: f64 = rows_by_symbol
        .iter()
        .filter(|(_, name)| name.ends_with("perf_target:sum/2"))
        .map(|(share, _)| share)
        .sum();
    assert!(
        name.ends_with("perf_target:sum/2-Optimized") && *region > 10.0 * baseline,
        "{symbols}"
    );
    let lines = report("srcline");
    for (_, line) in &rows(&lines)[..2] {
        assert!(
            line.ends_with("perf_target.erl:13") || line.ends_with("perf_target.erl:14"),
            "{lines}"
        );
    }
}

//! Random programs of every family of `tools/fuzz` on `erl` and on this build, a fixed range of
//! seeds; `tools/fuzz/night.sh` runs new ones. The other tests here are about the tool: that it
//! finds a difference, drops what varies on `erl` itself, and cuts a program down.

use arinsal_difftest::child::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Seeds of every family.
const SEEDS: usize = 4;

struct Fuzz {
    root: PathBuf,
    out: PathBuf,
}

impl Fuzz {
    fn new(name: &str) -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("the repository")
            .to_path_buf();
        let out = root.join(format!("tmp/fuzz_test_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&out).expect("create the output directory");
        Self { root, out }
    }

    /// The exit status and the output of `run.sh` with `args`, `runtime` in Arinsal's place.
    fn run(&self, runtime: &Path, args: &[&str]) -> (Option<i32>, String) {
        let mut command = Command::new(self.root.join("tools/fuzz/run.sh"));
        command
            .args(args)
            .arg(format!("out={}", self.out.display()))
            .env("ARINSAL_BIN", runtime);
        // The first call compiles the modules, the others use them.
        let ebin = self.out.join("ebin");
        if ebin.is_dir() {
            command.env("FUZZ_EBIN", ebin);
        }
        let output = command.output_polled().expect("run tools/fuzz/run.sh");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.code(), text)
    }

    /// `erl` with a flag that the programs below look for: a runtime that differs.
    fn other_erl(&self) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = self.out.join("other_erl");
        std::fs::write(&path, "#!/bin/sh\nexec erl \"$@\" -other yes\n").expect("write a script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make it executable");
        path
    }

    fn program(&self, module: &str, body: &str) -> String {
        let path = self.out.join(format!("{module}.erl"));
        let text = format!(
            "-module({module}).\n-export([fuzz_cases/0, main/0]).\n\nfuzz_cases() -> [{{main, []}}].\n\n{body}\n"
        );
        std::fs::write(&path, text).expect("write a program");
        format!("file={}", path.display())
    }

    fn done(self) {
        drop(std::fs::remove_dir_all(&self.out));
    }
}

fn count(text: &str, name: &str) -> usize {
    text.lines()
        .find(|line| line.starts_with("programs="))
        .and_then(|line| {
            line.split(' ')
                .find_map(|field| field.strip_prefix(&format!("{name}=")))
        })
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no {name} in:\n{text}"))
}

#[test]
fn random_programs_of_every_family_match_erl() {
    let arinsal = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let fuzz = Fuzz::new("families");
    let (status, text) = fuzz.run(&arinsal, &[&format!("count={SEEDS}")]);
    assert_eq!(
        (
            status,
            count(&text, "different"),
            count(&text, "no_program")
        ),
        (Some(0), 0, 0),
        "in {}:\n{text}",
        fuzz.out.display()
    );
    let programs = count(&text, "programs");
    let families = text.lines().filter(|l| l.contains(" seeds from ")).count();
    assert_eq!((families, programs), (20, 20 * SEEDS), "{text}");
    // What `erl` does differently from run to run compares nothing.
    let nothing = count(&text, "erl_varies") + count(&text, "erl_no_result");
    assert!(nothing * 4 <= programs, "{text}");
    fuzz.done();
}

/// A value, an exception, a message and a cost that differ are found; what is random on `erl`
/// itself is not a difference.
#[test]
fn random_programs_find_what_differs_and_nothing_else() {
    let fuzz = Fuzz::new("detects");
    let other = fuzz.other_erl();
    let erl = Path::new("erl");
    let is_other = "other() -> init:get_argument(other) =/= error.\n";
    let programs = [
        ("fz_value", "main() -> {a, [other()]}.", 1),
        ("fz_error", "main() -> other() andalso error(k1), ok.", 1),
        (
            "fz_message",
            "main() -> self() ! {m, other()}, receive M -> M end.",
            1,
        ),
        (
            "fz_reductions",
            "main() -> other() andalso erlang:bump_reductions(500), ok.",
            1,
        ),
        // Beside something that is another one in each run.
        (
            "fz_beside",
            "main() -> {erlang:unique_integer(), [erlang:monotonic_time(), {b, other()}]}.",
            1,
        ),
        ("fz_same", "main() -> _ = other(), {a, 1.5}.", 0),
        (
            "fz_random",
            "main() -> _ = other(), erlang:unique_integer() + erlang:monotonic_time().",
            0,
        ),
    ];
    for (module, body, expected) in programs {
        let file = fuzz.program(module, &format!("{is_other}{body}"));
        let (status, text) = fuzz.run(&other, &[&file, "options=ets"]);
        assert_eq!(status, Some(expected), "{module}:\n{text}");
        let (status, text) = fuzz.run(erl, &[&file, "options=ets"]);
        assert_eq!(status, Some(0), "{module} on erl twice:\n{text}");
    }
    fuzz.done();
}

/// The shrinker leaves what the difference needs, here one call with one argument.
#[test]
fn random_programs_are_cut_down() {
    let fuzz = Fuzz::new("shrinks");
    let erl = Path::new("erl");
    let (status, text) = fuzz.run(erl, &["show=bifs", "from=1"]);
    assert_eq!(status, Some(0), "{text}");
    let eval = r#"
        Text = "-module(m). -export([fuzz_cases/0, f/1, g/0]). fuzz_cases() -> [{f, [1]}, {g, []}].
                f(X) -> A = [X, {k, X}, 3], B = case A of [_ | T] -> lists:reverse([a, b | T]); _ -> none end,
                        try length(B) + X of N -> {N, g()} catch _:_ -> B end.
                g() -> h(5), [h(I) || I <- [1, 2, 3], I > 1]. h(X) -> X * 2.",
        Split = fun S([], _) -> []; S([{dot, _} = D | Ts], Cur) -> {ok, F} = erl_parse:parse_form(lists:reverse([D | Cur])), [F | S(Ts, [])];
                    S([T | Ts], Cur) -> S(Ts, [T | Cur]) end,
        {ok, Ts, _} = erl_scan:string(Text),
        Has = fun H({call, _, {remote, _, {atom, _, lists}, {atom, _, reverse}}, _}) -> true; H(T) when is_tuple(T) -> H(tuple_to_list(T));
                  H([A | B]) -> H(A) orelse H(B); H(_) -> false end,
        Same = fun(Forms) -> try compile:forms(Forms, [binary, return_errors]) of
                                 R when element(1, R) =:= ok -> Has(Forms);
                                 _ -> false
                             catch _:_ -> false end end,
        {Small, Tried} = fuzz_shrink:shrink(Split(Ts, []), [], Same, 60),
        true = Tried > 0,
        io:put_chars([erl_pp:form(F) || F <- Small]),
        halt()."#;
    let output = Command::new("erl")
        .args(["-noshell", "-pa"])
        .arg(fuzz.out.join("ebin"))
        .args(["-eval", eval])
        .output_polled()
        .expect("run erl");
    let small: String = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .collect();
    assert!(output.status.success(), "{small}");
    assert_eq!(
        small,
        "-module(m).-export([fuzz_cases/0,f/1]).fuzz_cases()->[].f(X)->lists:reverse([])."
    );
    fuzz.done();
}

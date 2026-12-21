//! Beyond erts: how the tier-2 tests compare a run on Arinsal with the same run on erl.
//!
//! Every term must equal erl's, except the reductions a run charged: a region removes work, so
//! it may charge fewer reductions than erl, never more. The tests tag those counts as
//! `{reductions, N}`, as `process_info/2` reports them.

use arinsal_etf::OwnedTerm;

/// `actual` with every `{reductions, N}` that counts no more than erl's at the same place set to
/// erl's count.
pub(crate) fn at_most_erl_reductions(actual: &OwnedTerm, expected: &OwnedTerm) -> OwnedTerm {
    match (actual, expected) {
        (OwnedTerm::Tuple(a), OwnedTerm::Tuple(e)) if a.len() == e.len() => {
            if let (
                [OwnedTerm::Atom(tag), OwnedTerm::Int(fewer)],
                [OwnedTerm::Atom(erl_tag), OwnedTerm::Int(erl)],
            ) = (&a[..], &e[..])
                && tag == "reductions"
                && erl_tag == tag
                && fewer <= erl
            {
                return expected.clone();
            }
            OwnedTerm::Tuple(
                a.iter()
                    .zip(e)
                    .map(|(a, e)| at_most_erl_reductions(a, e))
                    .collect(),
            )
        }
        (OwnedTerm::List { elems: a, tail: at }, OwnedTerm::List { elems: e, tail: et })
            if a.len() == e.len() =>
        {
            OwnedTerm::List {
                elems: a
                    .iter()
                    .zip(e)
                    .map(|(a, e)| at_most_erl_reductions(a, e))
                    .collect(),
                tail: Box::new(at_most_erl_reductions(at, et)),
            }
        }
        _ => actual.clone(),
    }
}

/// `actual` equals erl's `expected`, but for reductions, which may be fewer.
#[track_caller]
pub(crate) fn assert_matches_erl(actual: &OwnedTerm, expected: &OwnedTerm, what: &str) {
    similar_asserts::assert_eq!(
        arinsal: at_most_erl_reductions(actual, expected),
        erl: expected.clone(),
        "{what}"
    );
}

/// `tier2_sync.erl`, the load barrier every tier-2 differential run loads first.
pub(crate) const TIER2_SYNC_SOURCE: &str = include_str!("../fixtures/tier2/tier2_sync.erl");

/// A tier-2 differential run: Erlang (or BEAM assembly) `sources` compiled by `erlc`, and Elixir
/// ones (a module named `Elixir.*`) by `elixirc`, onto one code path with `tier2_sync`, and one
/// expression evaluated in a one-shot `erl` and a one-shot `arinsal` started with `flags`.
pub(crate) struct Tier2Diff<'a> {
    pub sources: &'a [(&'a str, &'a str)],
    pub flags: &'a [&'a str],
    /// Erlang list of modules and `{M, F, A}`s that `tier2_sync:load/1` makes hot first.
    pub hot: &'a str,
    pub expr: &'a str,
}

/// A code directory under the target directory, removed on drop.
struct CodeDir(std::path::PathBuf);

impl Drop for CodeDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

impl Tier2Diff<'_> {
    fn code_dir(&self) -> CodeDir {
        use arinsal_difftest::child::CommandExt as _;
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = CodeDir(
            std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
                "tier2-diff-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            )),
        );
        std::fs::create_dir_all(&dir.0).expect("create code dir");
        for &(module, source) in [("tier2_sync", TIER2_SYNC_SOURCE)]
            .iter()
            .chain(self.sources)
        {
            // BEAM assembly (`erlc -S` output) is assembled as `erlc +from_asm` does.
            let asm = source.starts_with("{module,");
            let elixir = module.starts_with("Elixir.");
            let extension = match (asm, elixir) {
                (true, _) => "S",
                (false, true) => "ex",
                (false, false) => "erl",
            };
            let file = dir.0.join(format!("{module}.{extension}"));
            std::fs::write(&file, source).expect("write source");
            let mut compiler = if elixir {
                std::process::Command::new(crate::tier2_image::elixir_lib().join("../bin/elixirc"))
            } else {
                let mut erlc = std::process::Command::new("erlc");
                erlc.args(asm.then_some("+from_asm"));
                erlc
            };
            let output = compiler
                .arg("-o")
                .arg(&dir.0)
                .arg(&file)
                .output_polled()
                .expect("erlc and elixirc run");
            assert!(
                output.status.success(),
                "erlc {module}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        dir
    }

    /// Runs the expression after `tier2_sync:load(Hot)` on erl and on arinsal. Asserts that
    /// arinsal installed a region for exactly the `installed` functions (`"m:f/a"`, in `hot`
    /// order) and that its value equals erl's but for reductions, which may be fewer; returns
    /// arinsal's value.
    #[track_caller]
    pub(crate) fn assert_matches_erl(&self, installed: &[&str]) -> OwnedTerm {
        let dir = self.code_dir();
        let cli = crate::common::arinsal_binary()
            .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
        let expr = format!(
            "begin I = tier2_sync:load({}), {{I, begin {} end}} end",
            self.hot, self.expr
        );
        let run = |program: &std::path::Path| {
            let result = crate::common::eval_once(program, self.flags, &dir.0, &expr)
                .unwrap_or_else(|| panic!("{} failed to run {}", program.display(), self.expr));
            match &result {
                OwnedTerm::Tuple(parts) if parts.len() == 2 => (parts[0].clone(), parts[1].clone()),
                other => panic!("{}: unexpected {other}", self.expr),
            }
        };
        let ((erl_installed, expected), (regions, actual)) = std::thread::scope(|scope| {
            let reference = scope.spawn(|| run(std::path::Path::new("erl")));
            let actual = run(&cli);
            (reference.join().expect("erl run"), actual)
        });
        assert_eq!(erl_installed, OwnedTerm::atom("none"), "erl ran as arinsal");
        let elems = match &regions {
            OwnedTerm::Nil => &Vec::new(),
            OwnedTerm::List { elems, .. } => elems,
            other => panic!("installed regions: {other}"),
        };
        let regions: Vec<String> = elems
            .iter()
            .map(|mfa| match mfa {
                OwnedTerm::Tuple(t) => match &t[..] {
                    [OwnedTerm::Atom(m), OwnedTerm::Atom(f), OwnedTerm::Int(a)] => {
                        format!("{m}:{f}/{a}")
                    }
                    _ => panic!("installed {mfa}"),
                },
                _ => panic!("installed {mfa}"),
            })
            .collect();
        similar_asserts::assert_eq!(installed: regions, expected: installed, "installed regions");
        assert_matches_erl(&actual, &expected, self.expr);
        actual
    }
}

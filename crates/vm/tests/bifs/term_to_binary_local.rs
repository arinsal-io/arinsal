//! The option `local` of `term_to_binary/2` and `term_to_iovec/2` for every kind of term, with the
//! funs that erl 29.1.1 cannot encode: its bytes for them have a second header inside, or stop the
//! node. What is right for them follows from erl's encoding without the option.

use std::path::Path;

use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallResult, RefErl, ScratchDir};
use arinsal_etf::{EncodeOptions, OwnedTerm};
use arinsal_term::{Term, VecHeap, from_owned};

const MODULE: &str = "term_to_binary_local";
const SOURCE: &str = include_str!("term_to_binary_local.erl");

struct Nodes {
    erl: RefErl,
    beam: Vec<u8>,
}

impl Nodes {
    fn start() -> Self {
        let erl = RefErl::start().expect("OTP 29 reference runtime");
        let beam = erl.compile_named(MODULE, SOURCE, &[]).unwrap();
        erl.load(MODULE, &beam).unwrap();
        crate::common::load_fixture(&mut crate::common::node(), &beam).unwrap();
        Self { erl, beam }
    }

    fn erl(&self, function: &str, args: &[OwnedTerm]) -> OwnedTerm {
        match self.erl.call(MODULE, function, args) {
            CallResult::Ok(term) => term,
            other => panic!("erl, {function}{args:?}: {other:?}"),
        }
    }

    fn arinsal(&self, function: &str, args: &[OwnedTerm]) -> OwnedTerm {
        let mut heap = VecHeap::new();
        let terms: Vec<Term> = args
            .iter()
            .map(|arg| from_owned(arg, &mut heap).unwrap())
            .collect();
        crate::common::node()
            .eval_scheduled(MODULE, function, &terms, 1)
            .unwrap_or_else(|error| panic!("{function}{args:?}: {error}"))
            .term
    }

    fn compare(&self, function: &str, name: OwnedTerm) {
        let expected = self.erl(function, &[OwnedTerm::atom("reference"), name.clone()]);
        let actual = self.arinsal(function, &[OwnedTerm::atom("arinsal"), name.clone()]);
        assert!(
            expected == actual,
            "{function} {name}\nerl:     {expected}\nArinsal: {actual}"
        );
    }
}

fn elements(list: &OwnedTerm) -> &[OwnedTerm] {
    match list {
        OwnedTerm::List { elems, .. } => elems,
        other => panic!("not a list: {other}"),
    }
}

#[test]
fn every_kind_of_term_has_one_header_and_is_read_back() {
    let nodes = Nodes::start();
    let names = nodes.erl("names", &[]);
    assert!(elements(&names).len() > 30);
    for name in elements(&names) {
        nodes.compare("small", name.clone());
    }
}

#[test]
fn a_term_of_several_time_slices_has_one_header_and_is_read_back() {
    let nodes = Nodes::start();
    for name in [
        "exported",
        "local",
        "nested",
        "environment",
        "binaries",
        "integers",
        "map",
    ] {
        nodes.compare("large", OwnedTerm::atom(name));
    }
}

/// What erl gets wrong by itself has no reference: the lists have the wrong cases.
#[test]
fn a_changed_term_is_refused_wherever_the_time_slice_ends() {
    let nodes = Nodes::start();
    assert_eq!(nodes.arinsal("changed", &[]), OwnedTerm::Nil);
}

#[test]
fn an_io_vector_has_the_bytes_and_the_hash_of_the_binary() {
    let nodes = Nodes::start();
    assert_eq!(nodes.arinsal("iovec", &[]), OwnedTerm::Nil);
}

/// The bytes of one start of the runtime are refused by erl and by the next start.
#[test]
fn another_node_refuses_a_term_with_a_fun() {
    let nodes = Nodes::start();
    let binaries = nodes.arinsal("small_binaries", &[]);
    let count = elements(&binaries).len();
    assert_eq!(
        nodes.erl("refused", std::slice::from_ref(&binaries)),
        OwnedTerm::Int(count as i64)
    );
    // The node that wrote them takes them all.
    assert_eq!(
        nodes.arinsal("refused", std::slice::from_ref(&binaries)),
        OwnedTerm::Int(0)
    );

    // erl takes a large one: the check of its hash does not end in the slice of the call.
    let mut binaries = elements(&binaries).to_vec();
    binaries.extend_from_slice(elements(&nodes.arinsal("large_binaries", &[])));
    let count = binaries.len();
    let binaries = OwnedTerm::List {
        elems: binaries,
        tail: Box::new(OwnedTerm::Nil),
    };

    let dir = ScratchDir::new("arinsal-ttb-local");
    std::fs::write(dir.join(format!("{MODULE}.beam")), &nodes.beam).unwrap();
    let file = dir.join("binaries");
    std::fs::write(
        &file,
        arinsal_etf::encode(&binaries, EncodeOptions::default()),
    )
    .unwrap();
    let arinsal = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal");
    assert!(arinsal.is_file(), "build arinsal before this test");
    let output = arinsal_difftest::child::timeout()
        .args(["--kill-after=3", "90"])
        .arg(arinsal)
        .args(["-noshell", "-noinput", "-pa"])
        .arg(dir.path())
        .args([
            "-eval",
            r#"{ok, B} = file:read_file(os:getenv("BINARIES")),
               N = term_to_binary_local:refused(binary_to_term(B)),
               io:format("REFUSED ~p~n", [N]), halt()."#,
        ])
        .env("BINARIES", &file)
        .output_polled()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("REFUSED {count}\n")),
        "{count} binaries: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

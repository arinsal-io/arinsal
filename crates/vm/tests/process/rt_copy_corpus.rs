//! Message copy/send/receive contract corpus against erl 29.1.1 (`fixtures/rt_copy_corpus.erl`),
//! the gate of shared message regions. It asserts what erts' copy.c (size_object_x,
//! copy_struct_x) and erl_message.c (erts_send_message, erts_save_message_in_proc) make
//! semantically observable: full received content, errors, order, flat copy sharing, refc
//! binary and resource release, max_heap_size decisions and sender reductions. Receiver heap
//! words, memory and GC counts are recorded to the observation file, not asserted.

use crate::rt_corpus_driver::Corpus;
use arinsal_etf::OwnedTerm;

const GROUPS: &[&str] = &["graphs_on_heap", "graphs_off_heap", "paths"];

/// `{graph, Graph, Mode, Path, Keep}` by queue mode; `{Special, Mode}` paths.
fn classify(case: &OwnedTerm) -> Option<&'static str> {
    match case {
        OwnedTerm::Tuple(xs) if xs.len() == 5 && xs[0] == OwnedTerm::atom("graph") => {
            match &xs[2] {
                OwnedTerm::Atom(mode) if mode == "on_heap" => Some("graphs_on_heap"),
                OwnedTerm::Atom(mode) if mode == "off_heap" => Some("graphs_off_heap"),
                _ => None,
            }
        }
        OwnedTerm::Tuple(xs) if xs.len() == 2 => Some("paths"),
        _ => None,
    }
}

fn corpus(group: &str) {
    Corpus {
        module: "rt_copy_corpus",
        source: include_str!("../fixtures/rt_copy_corpus.erl"),
        group,
        groups: GROUPS,
        classify,
        op_shapes: false,
        code_path: false,
    }
    .run();
}

#[test]
fn rt_corpus_copy_graphs_on_heap_match_erl() {
    corpus("graphs_on_heap");
}

#[test]
fn rt_corpus_copy_graphs_off_heap_match_erl() {
    corpus("graphs_off_heap");
}

/// Repeated child, self-send, selective receive, death with the message queued, hibernation
/// (with a live tail), send/receive trace, queue inspection by others and by self, GC in a
/// selective receive, interior old-heap roots, adoption then death, alias discard, sender
/// death, rejected enqueue, ETS, persistent_term erase/replace, copy_shared, NIF env and
/// resource, literal purge, seq_trace, queue mode switch, exit payload, reduction sweep,
/// max_heap_size; each in both queue modes.
#[test]
fn rt_corpus_copy_paths_match_erl() {
    corpus("paths");
}

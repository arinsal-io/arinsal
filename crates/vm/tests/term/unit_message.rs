//! Unit tests of `arinsal_term::message` (erl_message.h / erl_proc_sig_queue.h), on the runtime
//! of the one VM image.

use arinsal_term::HeapAlloc;
use arinsal_term::Term;
use arinsal_term::message::*;
use arinsal_term::{TermBuilder, to_owned};
use similar_asserts::assert_eq;
use std::ptr::NonNull;

#[test]
fn signal_tag_distinguishes_external_messages_from_non_message_signals() {
    assert!(!sigtag::is_signal(Term::NON_VALUE.word() as usize));
    let term = Term::small(64).unwrap().word() as usize;
    assert_eq!(sigtag::op(term), sigtag::OP_RECV_MARK);
    assert!(!sigtag::is_signal(term));
    let marker = sigtag::make_tag(sigtag::OP_RECV_MARK, sigtag::TYPE_UNDEFINED, 0);
    assert!(sigtag::is_signal(marker));
}

#[test]
fn port_message_factory_keeps_off_heap_owners_across_fragment_growth() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    for combined in [true, false] {
        for words in [1, 2] {
            let mut node = if combined {
                OwnedSignal::<V>::new_message(MessageWords::prepared(Term::NIL), words)
            } else {
                let mut data = MessageWords::immediate(Term::NIL);
                data.data = Some(MessageData::heap_frag(NodeFragment::new_message_buffer(
                    words,
                )));
                OwnedSignal::<V>::new_message(data, 0)
            };
            let term = node.build_message_factory(|heap| {
                let mut builder = arinsal_term::TermBuilder::new(heap);
                let list = builder.cons(Term::make_small(42), Term::NIL);
                let binary = builder.new_binary_from_data(&[3; 100]);
                builder.tuple2(list, binary)
            });
            node.message_words_mut().term = term;
            let expected = arinsal_etf::OwnedTerm::Tuple(vec![
                arinsal_etf::OwnedTerm::list(vec![arinsal_etf::OwnedTerm::Int(42)]),
                arinsal_etf::OwnedTerm::Binary(vec![3; 100]),
            ]);
            similar_asserts::assert_eq!(arinsal_term::to_owned(term).unwrap(), expected);
        }
    }
}

/// A value type with a host structure of one word, for the tests.
#[derive(Debug, PartialEq)]
struct V(String);

impl SignalHost for V {
    unsafe fn take_host(tag: usize, header: NonNull<u8>) -> Self {
        // SAFETY: the test passes the start of a live `Host`.
        let host = unsafe { header.cast::<Host>().as_ref() };
        V(format!(
            "host {} op {} from {}",
            host.payload,
            sigtag::op(tag),
            host.from.word()
        ))
    }
}

impl std::ops::Deref for V {
    type Target = String;
    fn deref(&self) -> &String {
        &self.0
    }
}

impl std::ops::DerefMut for V {
    fn deref_mut(&mut self) -> &mut String {
        &mut self.0
    }
}

/// A combined message (`m[0] = []`) with an inline fragment of `words`.
fn combined_message(words: usize) -> OwnedSignal<V> {
    OwnedSignal::new_message(
        MessageWords {
            data: Some(MessageData::combined()),
            term: Term::NIL,
            token: Term::NIL,
        },
        words,
    )
}

/// A value-carrying signal tag for the tests.
const SIG: usize = sigtag::make_tag(sigtag::OP_FLUSH, sigtag::TYPE_UNDEFINED, 0);

#[test]
fn a_dist_altact_signal_keeps_its_words_and_message_data_in_its_fragment() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let (alias, token) = (Term::small(7).unwrap(), Term::small(9).unwrap());
    let extra = sigtag::ALTACT_ALIAS | sigtag::ALTACT_TOKEN;
    let tag = sigtag::make_tag(sigtag::OP_ALTACT_MSG, sigtag::TYPE_DIST, extra);
    assert!(sigtag::is_dist_altact(tag) && sigtag::has_hfrag(tag));
    assert!(!sigtag::has_value(tag) && !sigtag::is_host(tag));
    let mut node =
        OwnedSignal::<V>::new_dist_altact(tag, Term::NIL, &[alias, token], dist_ext(&[131, 97, 1]));
    let raw = node.raw_header().cast();
    assert_eq!(
        OwnedSignal::<V>::dist_altact_data_of(raw),
        (Term::NIL, alias, token)
    );
    // erl_proc_sig_queue.c (clear_seq_token_altact_msg): the token word after the alias.
    OwnedSignal::<V>::clear_altact_seq_token_of(raw);
    assert_eq!(
        OwnedSignal::<V>::dist_altact_data_of(raw),
        (Term::NIL, alias, Term::NIL)
    );
    // convert_prepared_sig_to_external_msg: the node becomes the external message.
    let words = OwnedSignal::<V>::dist_altact_external_words_of(raw, Term::NIL);
    node.convert_to_message(words);
    assert!(node.message_words().is_external());
    assert_eq!(
        node.message_words_mut().dist_ext_mut().unwrap().ext(),
        &[131, 97, 1]
    );
    drop(node);
    // A signal dropped before conversion releases its dist ext with it.
    let prio = sigtag::make_tag(
        sigtag::OP_ALTACT_MSG,
        sigtag::TYPE_DIST,
        sigtag::ALTACT_PRIO | sigtag::ALTACT_ALIAS,
    );
    let sender = Term::small(3).unwrap();
    let node = OwnedSignal::<V>::new_dist_altact(
        prio,
        Term::NIL,
        &[sender, alias],
        dist_ext(&[131, 97, 2]),
    );
    assert_eq!(
        OwnedSignal::<V>::dist_altact_data_of(node.raw_header().cast()),
        (sender, alias, Term::NIL)
    );
    drop(node);
}

/// An `ErtsDistExternal` of the encoded `bytes`, its decoded size not yet known.
fn dist_ext(bytes: &'static [u8]) -> arinsal_term::dist_ext::DistExtCopy<'static> {
    use arinsal_term::dist_ext::{ErtsDistExternal, ErtsDistExternalData};
    // The copy borrows `attab` of its source for as long as the test's message lives.
    let ede_data = Box::leak(Box::new(ErtsDistExternalData::new(bytes, None)));
    let edep = Box::leak(Box::new(ErtsDistExternal::new(
        None,
        None,
        ede_data,
        0,
        0,
        Default::default(),
    )));
    arinsal_external::external_dist::erts_make_dist_ext_copy(edep)
}

#[test]
fn an_unfragmented_dist_message_keeps_token_and_dist_ext_in_its_own_fragment() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut token_heap = MessageHeapBlock::with_words(3);
    let token = TermBuilder::new(&mut token_heap)
        .tuple(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
        .unwrap();
    // erl_message.c (erts_queue_dist_message): `data.heap_frag = &mp->hfrag`, the token as
    // the used words, the dist ext at `erts_get_dist_ext`.
    let mut node = OwnedSignal::<V>::new_dist_message(Term::NIL, token, dist_ext(&[131, 97, 7]));
    assert!(node.message_words().is_external());
    assert_eq!(
        node.message_words().data.as_ref().unwrap().header(),
        Some(erts_msg_hfrag(node.as_ptr()))
    );
    assert_eq!(node.fragment_words().map(<[u64]>::len), Some(3));
    assert_eq!(
        to_owned(node.message_words().token).unwrap(),
        to_owned(token).unwrap()
    );
    assert_eq!(
        node.message_words_mut().dist_ext_mut().unwrap().ext(),
        &[131, 97, 7]
    );
    // erts_proc_sig_decode_dist: the own fragment becomes `ERTS_MSG_COMBINED_HFRAG` and
    // the decoded buffer follows it.
    let hfrag = NodeFragment::new_message_buffer(0);
    OwnedSignal::<V>::set_decoded_dist_of(node.as_ptr(), Term::small(7).unwrap(), hfrag);
    assert!(node.message_words().combined());
    assert!(node.message_words_mut().dist_ext_mut().is_none());
    drop(node);
    // erts_cleanup_message of an undecoded message frees its dist ext.
    drop(OwnedSignal::<V>::new_dist_message(
        Term::NIL,
        Term::NIL,
        dist_ext(&[131, 97, 1]),
    ));
}

#[test]
fn a_gen_exit_signal_keeps_its_data_and_token_after_the_used_words() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let reason = Term::small(9).unwrap();
    for with_token in [false, true] {
        let extra = if with_token { sigtag::ALTACT_TOKEN } else { 0 };
        let tag = sigtag::make_tag(sigtag::OP_EXIT, sigtag::TYPE_GEN_EXIT, extra);
        assert!(!sigtag::has_value(tag) && sigtag::has_hfrag(tag));
        // send_gen_exit_signal: the token tuple, then `ErtsExitSignalData` or
        // `ErtsSeqTokenExitSignalData`, then the dist ext of a reason from another node.
        let data_words = ExitSignalData::words(tag);
        assert_eq!(data_words, 4 + usize::from(with_token));
        let words = 3 + data_words + arinsal_term::dist_ext::dist_ext_words(0, 1).unwrap();
        let mut node = OwnedSignal::<V>::new_gen_exit(tag, words);
        let mut heap = node.heap_fragment().unwrap();
        let token = TermBuilder::new(&mut heap)
            .tuple(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
            .unwrap();
        heap.set_exit_signal_data(
            ExitSignalData {
                message: Term::NON_VALUE,
                from: Term::NIL,
                reason: Term::NON_VALUE,
                reference: ExitSignalData::link(true, None),
            },
            with_token.then_some(token),
        );
        heap.place_exit_dist_ext(tag, dist_ext(&[131, 97, 9]));
        assert_eq!(heap.exit_dist_ext(tag).ext(), &[131, 97, 9]);
        let expected = if with_token { token } else { Term::NIL };
        assert_eq!(heap.exit_signal_token(tag), expected);
        // erts_proc_sig_decode_dist: the reason and message replace the non-values and the
        // dist ext copy is freed.
        heap.set_decoded_exit(tag, reason, reason, NodeFragment::new_message_buffer(0));
        // SAFETY: written by set_exit_signal_data and set_decoded_exit above.
        let data = unsafe { heap.exit_signal_data() };
        assert_eq!((data.message, data.reason), (reason, reason));
        assert!(data.normal_kills());
        // clear_seq_token_gen_exit.
        heap.clear_exit_signal_token(tag);
        assert_eq!(heap.exit_signal_token(tag), Term::NIL);
        assert_eq!(node.fragment_words().map(<[u64]>::len), Some(3));
        drop(node);
    }
    // erts_proc_sig_cleanup_non_msg_signal: an undecoded reason's dist ext goes with it.
    let tag = sigtag::make_tag(sigtag::OP_EXIT, sigtag::TYPE_GEN_EXIT, sigtag::ALTACT_TOKEN);
    let words = ExitSignalData::words(tag) + arinsal_term::dist_ext::dist_ext_words(0, 1).unwrap();
    let mut node = OwnedSignal::<V>::new_gen_exit(tag, words);
    let mut heap = node.heap_fragment().unwrap();
    heap.set_exit_signal_data(
        ExitSignalData {
            message: Term::NON_VALUE,
            from: Term::NIL,
            reason: Term::NON_VALUE,
            reference: ExitSignalData::link(false, None),
        },
        Some(Term::NIL),
    );
    heap.place_exit_dist_ext(tag, dist_ext(&[131, 97, 4]));
    drop(node);
}

#[test]
fn a_dist_spawn_reply_reuses_its_tuple_and_message_node() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut source = arinsal_term::VecHeap::new();
    let mut builder = TermBuilder::new(&mut source);
    let reference = builder.local_ref([3, 5, 7]);
    let token = builder.tuple2(Term::NIL, Term::NIL);
    let result = Term::atom(arinsal_term::atoms::BADOPT);
    let from = Term::atom(arinsal_term::atoms::SYSTEM);
    let mut signal = OwnedSignal::<V>::new_dist_spawn_reply(from, reference, result, None, token);
    let node = signal.raw_header().cast();
    let used = arinsal_term::size_object(reference) + 5 + arinsal_term::size_object(token);
    let message = OwnedSignal::<V>::dist_spawn_reply_data_of(node).message;
    assert_eq!(signal.fragment_words().unwrap().len(), used);
    assert_eq!(signal.from(), from);
    assert_eq!(sigtag::xtra(signal.tag()), 1);
    assert!(!signal.is_host() && sigtag::has_hfrag(signal.tag()));
    assert_ne!(OwnedSignal::<V>::dist_spawn_reply_token_of(node), Term::NIL);
    OwnedSignal::<V>::clear_dist_spawn_reply_token_of(node);
    assert_eq!(OwnedSignal::<V>::dist_spawn_reply_token_of(node), Term::NIL);

    let (tag, fragment) = HeapFragmentTerm::new(token).take();
    OwnedSignal::<V>::patch_dist_spawn_reply_tag_of(node, tag);
    signal.convert_to_message(MessageWords::prepared(message));
    OwnedSignal::<V>::attach_dist_spawn_reply_tag_of(node, fragment.unwrap());

    assert_eq!(signal.raw_header().cast(), node);
    assert_eq!(signal.message_words().term, message);
    assert_eq!(
        arinsal_term::raw::Tuple::try_from(message).unwrap().get(0),
        Some(tag)
    );
    assert_eq!(OwnedSignal::<V>::attached_heap_frag_size_of(node), used + 3);
}

#[test]
fn a_message_is_built_in_its_node() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut node = combined_message(8);
    let term = {
        let mut fragment = node.heap_fragment().expect("inline fragment");
        TermBuilder::new(&mut fragment)
            .tuple(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
            .unwrap()
    };
    assert_eq!(node.fragment_words().map(<[u64]>::len), Some(3));
    assert_eq!(OwnedSignal::attached_heap_frag_size_of(node.as_ptr()), 3);
    assert_eq!(node.message_words().term, Term::NIL);
    assert_eq!(
        to_owned(term).unwrap(),
        arinsal_etf::OwnedTerm::tuple(vec![
            arinsal_etf::OwnedTerm::Int(1),
            arinsal_etf::OwnedTerm::Int(2),
        ])
    );
    drop(node);
    let empty = OwnedSignal::new(SIG, V(String::from("abc")));
    assert_eq!(empty.0, "abc");
    assert!(empty.fragment_words().is_none());
    assert_eq!(empty.into_value(), V(String::from("abc")));
}

/// A host structure whose first words are a host node header, with a payload word after.
#[repr(C)]
struct Host {
    header: [u64; NODE_HEADER_BYTES / 8],
    from: Term,
    payload: u64,
}

#[test]
fn a_host_node_makes_its_value_when_taken_out() {
    let mut host = Host {
        header: [0; NODE_HEADER_BYTES / 8],
        from: Term::small(5).unwrap(),
        payload: 7,
    };
    let header = NonNull::from(&mut host).cast::<u8>();
    let node = OwnedSignal::<V>::host_node(
        header,
        sigtag::make_tag(sigtag::OP_MONITOR, sigtag::TYPE_MON_PROC, 0),
    );
    assert!(node.is_host());
    assert_eq!(NODE_HEADER_BYTES, 4 * std::mem::size_of::<usize>());
    assert_eq!(sigtag::op(node.tag()), sigtag::OP_MONITOR);
    assert_eq!(
        node.into_value().0,
        format!("host 7 op 3 from {}", Term::small(5).unwrap().word())
    );
}

#[test]
fn a_host_node_read_in_place_is_replaced_by_an_allocated_one() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut host = Host {
        header: [0; NODE_HEADER_BYTES / 8],
        from: Term::small(5).unwrap(),
        payload: 9,
    };
    let header = NonNull::from(&mut host).cast::<u8>();
    let mut node = OwnedSignal::<V>::host_node(
        header,
        sigtag::make_tag(sigtag::OP_MONITOR, sigtag::TYPE_MON_PROC, 0),
    );
    assert_eq!(
        node.as_str(),
        format!("host 9 op 3 from {}", Term::small(5).unwrap().word())
    );
    assert!(!node.is_host());
    node.push('!');
    assert_eq!(
        node.into_value().0,
        format!("host 9 op 3 from {}!", Term::small(5).unwrap().word())
    );
    let dropped = OwnedSignal::<V>::host_node(
        header,
        sigtag::make_tag(sigtag::OP_MONITOR, sigtag::TYPE_MON_PROC, 0),
    );
    drop(dropped);
}

#[test]
fn a_fragment_that_is_full_refuses_more_words() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut node = OwnedSignal::with_heap_fragment(SIG, V(String::new()), 2);
    let mut fragment = node.heap_fragment().expect("inline fragment");
    assert!(fragment.alloc(2).is_some());
    assert!(fragment.alloc(1).is_none());
    assert_eq!(fragment.used(), 2);
}

#[test]
fn an_unused_combined_fragment_releases_its_msg_block() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let node = OwnedSignal::with_heap_fragment(SIG, V(String::new()), 3);
    let (value, fragment) = node.split_fragment();
    assert_eq!(value, V(String::new()));
    assert!(fragment.is_none());
    let replacement = OwnedSignal::new(SIG, value);
    assert!(replacement.fragment_words().is_none());
}

#[test]
fn dropping_an_undelivered_reply_releases_off_heap_refs_in_both_fragments() {
    use arinsal_term::{HeapFactory, ProcessHeap, RefcBinary};

    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let binary = RefcBinary::new_uninit(128);
    let witness = binary.share().unwrap();
    let mut heap = ProcessHeap::new();
    let mut factory = HeapFactory::selfcontained_message_init(8);
    let older = factory.produce(&mut heap, 8, 0, |builder| {
        builder.refc_bits(&binary, 0, 1024).unwrap()
    });
    let mut reply = factory.produce(&mut heap, 11, 262_144, |builder| {
        let newer = builder.refc_bits(&binary, 0, 1024).unwrap();
        builder.tuple2(older, newer)
    });
    let fragments = factory.trim_and_close(&mut reply);
    assert!(fragments.has_next());
    assert_eq!(witness.ref_count(), Some(4));
    let mut words = 0;
    fragments.for_each_fragment(|fragment| words += fragment.len());
    let message = OwnedSignal::<V>::new_message(
        MessageWords {
            data: Some(MessageData::heap_frag(fragments)),
            term: reply,
            token: Term::NIL,
        },
        0,
    );
    assert_eq!(
        OwnedSignal::attached_heap_frag_size_of(message.as_ptr()),
        words
    );
    drop(message);
    assert_eq!(witness.ref_count(), Some(2));
}

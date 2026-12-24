//! Unit tests of the distribution module.

use super::boolean_value;
use super::dsig::ErtsDSigSendContext;
use super::out_queue::{add_obuf_sizes, free_de_out_queues, update_qsizes};
use crate::node_tables;
use arinsal_external::dist::{DistHeaderFinalize, ErtsDistOutputBuf};
use arinsal_term::{Term, global_atoms};
use std::sync::atomic::Ordering;

use arinsal_external::dist::erts_encode_ext_dist_header_finalize;

/// `dep->dflags` and `dep->cache` of a connection the output tests encode for.
struct TestConn {
    flags: u64,
    cache: node_tables::ErtsDistCache,
}

impl TestConn {
    fn new(flags: u64) -> Self {
        Self {
            flags,
            cache: node_tables::ErtsDistCache::default(),
        }
    }
}
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const SEND_TO_MISSING_NODES: &str = r#"
-module(dist_missing_send_diff).
-export([run/0]).
run() ->
    Small = {unregistered_small, node()} ! small,
    Big = {unregistered_big, node()} ! lists:duplicate(4096, payload),
    Remote = {'unregistered_remote', abc@boromir} ! remote_payload,
    ExportFun = [fun blipp:blapp/7],
    MissingNode = {dummy, dummy@dummy} ! ExportFun,
    {Small, length(Big), Remote, MissingNode}.
"#;

#[test]
fn sends_to_missing_registered_names_match_otp() {
    let Ok(reference) = arinsal_difftest::RefErl::start() else {
        eprintln!("erl unavailable; skipping missing distribution destination differential test");
        return;
    };
    let beam = reference
        .compile_named("dist_missing_send_diff", SEND_TO_MISSING_NODES, &[])
        .unwrap();
    reference.load("dist_missing_send_diff", &beam).unwrap();
    let expected = reference.call("dist_missing_send_diff", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("dist_missing_send_diff", "run", &[], 2)
        .unwrap();
    assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual.term));
}

#[test]
fn create_cache_starts_empty() {
    let mut cache = node_tables::ErtsDistCache::default();
    assert!(
        cache
            .in_arr
            .get_mut()
            .iter()
            .all(|atom| atom.is_non_value())
    );
    assert_eq!(cache.out_arr.get_mut().out(0), None);
}

fn heap_term(heap: &mut arinsal_term::VecHeap, term: &OwnedTerm) -> Term {
    arinsal_term::from_owned(term, heap).unwrap()
}

/// What a sender sets on its context: the control tuple `control` rebuilt in
/// `ctx->ctl_heap`, and the payload.
fn prepare(ctx: &mut ErtsDSigSendContext, control: Term, message: Option<Term>) {
    let arity = arinsal_term::erl_term::tuple_arity(control).unwrap();
    let elements: Vec<Term> = (0..arity)
        .map(|ix| arinsal_term::erl_term::tuple_element(control, ix).unwrap())
        .collect();
    ctx.set_ctl(elements[0].as_small().unwrap(), &elements[1..]);
    ctx.set_msg(message);
}

/// Encode a signal as a send without a process does: its output buffers.
fn queue(state: &TestConn, control: Term, message: Option<Term>) -> ErtsDistOutputBuf {
    let mut ctx = ErtsDSigSendContext::default();
    prepare(&mut ctx, control, message);
    let acmp = arinsal_external::dist::ErtsAtomCacheMap::default();
    let acmp =
        (state.flags & arinsal_external::dist::DFLAG_DIST_HDR_ATOM_CACHE != 0).then_some(&acmp);
    let mut obufs = ctx.encode_no_proc(state.flags, acmp);
    let obuf = obufs.pop_front().unwrap();
    assert!(obufs.is_empty());
    obuf
}

/// Finalize an output buffer as the output path does.
fn pop_wire(state: &mut TestConn, mut packet: ErtsDistOutputBuf) -> Vec<u8> {
    erts_encode_ext_dist_header_finalize(
        &mut packet,
        Some(state.cache.out_arr.get_mut()),
        state.flags,
        &mut 0,
    );
    packet.to_vec()
}

#[test]
fn dist_output_encodes_distribution_header_and_send_control() {
    crate::boot::test_init_atoms();
    let mut state = TestConn::new(node_tables::DFLAG_DIST_DEFAULT);
    let mut heap = arinsal_term::VecHeap::new();
    let control_owned = OwnedTerm::tuple(vec![
        OwnedTerm::Int(2),
        OwnedTerm::Atom("from@host".into()),
        OwnedTerm::Atom("to@host".into()),
    ]);
    let control = heap_term(&mut heap, &control_owned);
    let message = heap_term(&mut heap, &OwnedTerm::Int(9));
    let obuf = queue(&state, control, Some(message));
    let packet = pop_wire(&mut state, obuf);
    assert_eq!(&packet[..3], &[131, 68, 2]);
    let mut cache = arinsal_etf::AtomCache::new();
    let decoded = arinsal_etf::decode_dist_packet(&packet, &mut cache).unwrap();
    let terms = arinsal_etf::decode_dist_payload(&decoded).unwrap();
    assert_eq!(terms[0], control_owned);
    assert_eq!(terms[1], OwnedTerm::Int(9));
    // The second signal finds both atoms in the connection's cache: no atom text.
    let obuf = queue(&state, control, Some(message));
    let again = pop_wire(&mut state, obuf);
    assert!(again.len() < packet.len());
    let decoded = arinsal_etf::decode_dist_packet(&again, &mut cache).unwrap();
    assert_eq!(
        arinsal_etf::decode_dist_payload(&decoded).unwrap()[0],
        control_owned
    );
}

#[test]
fn dist_output_without_header_flags_is_pass_through() {
    crate::boot::test_init_atoms();
    let mut heap = arinsal_term::VecHeap::new();
    let control = heap_term(
        &mut heap,
        &OwnedTerm::tuple(vec![OwnedTerm::Int(2), OwnedTerm::Atom("a".into())]),
    );
    let message = heap_term(&mut heap, &OwnedTerm::Int(9));
    // external.c:enc_atom uses ATOM_EXT for Latin-1 atoms with zero flags.
    // A negotiated connection includes DFLAG_UTF8_ATOMS in DFLAG_DIST_MANDATORY.
    for (flags, expected) in [
        (
            0,
            &[112, 131, 104, 2, 97, 2, 100, 0, 1, b'a', 131, 97, 9][..],
        ),
        (
            node_tables::DFLAG_DIST_MANDATORY,
            &[112, 131, 104, 2, 97, 2, 119, 1, b'a', 131, 97, 9][..],
        ),
    ] {
        let mut state = TestConn::new(flags);
        let obuf = queue(&state, control, Some(message));
        let packet = pop_wire(&mut state, obuf);
        assert_eq!(packet, expected, "distribution flags {flags:#x}");
    }
}

#[test]
fn dist_pending_signal_is_finalized_with_the_connection_flags() {
    crate::boot::test_init_atoms();
    let mut heap = arinsal_term::VecHeap::new();
    let control = heap_term(
        &mut heap,
        &OwnedTerm::tuple(vec![OwnedTerm::Int(2), OwnedTerm::Atom("a".into())]),
    );
    let mut ctx = ErtsDSigSendContext::default();
    prepare(&mut ctx, control, None);
    let mut obufs = ctx.encode_no_proc(node_tables::DFLAG_PENDING_DFLAGS, None);
    let mut packet = obufs.pop_front().unwrap();
    assert!(obufs.is_empty());
    assert_eq!(
        erts_encode_ext_dist_header_finalize(
            &mut packet,
            Some(&mut Default::default()),
            node_tables::DFLAG_DIST_DEFAULT,
            &mut 0
        ),
        DistHeaderFinalize::Done
    );
    assert_eq!(
        packet.to_vec(),
        vec![131, 68, 0, 104, 2, 97, 2, 119, 1, b'a']
    );
}

/// `update_qsizes` / `free_de_out_queues`: `total_qsize` counts every buffer by
/// `size_obuf`, `qsize` leaves out the `ignore_busy` ones, and both return to zero when
/// the queue is freed.
#[test]
fn dist_queue_sizes_keep_ignore_busy_out_of_qsize() {
    crate::nif_test_support::start_nif_test_scheduler();
    let sysname = global_atoms().intern("dist_queue_sizes@localhost").unwrap();
    let dep = node_tables::find_or_insert_dist_entry(sysname);
    let mut heap = arinsal_term::VecHeap::new();
    let control = heap_term(&mut heap, &OwnedTerm::tuple(vec![OwnedTerm::Int(2)]));
    let encode = |ignore_busy: bool| {
        let mut ctx = ErtsDSigSendContext::default();
        prepare(&mut ctx, control, None);
        ctx.ignore_busy = ignore_busy;
        ctx.encode_no_proc(0, None)
    };
    let mut counted = encode(false);
    let mut ignored = encode(true);
    let counted_buf = counted.front_mut().unwrap();
    let ignored_buf = ignored.front_mut().unwrap();
    assert!(!counted_buf.ignore_busy());
    assert!(ignored_buf.ignore_busy());
    // size_obuf: buffer record + ErlIOVec + data + an iov and binv slot per element.
    assert_eq!(
        counted_buf.size_obuf(),
        32 + 32 + counted_buf.size() + 24 * (counted_buf.iovec().len() + 1)
    );
    let (mut size, mut ignore) = (0, 0);
    add_obuf_sizes(&counted_buf, &mut size, &mut ignore);
    add_obuf_sizes(&ignored_buf, &mut size, &mut ignore);
    let counted_size = counted_buf.size_obuf() as i64;
    {
        let mut q = dep.qlock();
        let (mut empty_fill, mut qsize) = (false, 0);
        update_qsizes(
            &dep,
            &q,
            Some(&mut empty_fill),
            Some(&mut qsize),
            size,
            ignore,
        );
        assert!(empty_fill);
        assert_eq!(qsize, counted_size);
        q.out_queue.append(&mut counted);
        q.out_queue.append(&mut ignored);
    }
    assert_eq!(dep.total_qsize.load(Ordering::Relaxed), size);
    assert_eq!(dep.qsize.load(Ordering::Relaxed), size - ignore);
    let obuf = std::mem::take(&mut dep.qlock().out_queue);
    free_de_out_queues(&dep, obuf);
    assert_eq!(dep.total_qsize.load(Ordering::Relaxed), 0);
    assert_eq!(dep.qsize.load(Ordering::Relaxed), 0);
}

#[test]
fn dist_get_size_option_accepts_only_booleans() {
    crate::boot::test_init_atoms();
    assert_eq!(
        boolean_value(Term::atom(arinsal_term::atoms::TRUE)),
        Some(true)
    );
    assert_eq!(
        boolean_value(Term::atom(arinsal_term::atoms::FALSE)),
        Some(false)
    );
    assert_eq!(boolean_value(Term::atom(arinsal_term::atoms::OK)), None);
}

#[test]
fn dist_cached_round_trip_costs_by_payload_size() {
    crate::boot::test_init_atoms();
    use std::time::Instant;

    for size in [0_usize, 32, 128, 1024] {
        let message = OwnedTerm::Binary(vec![0x5a; size]);
        let control = OwnedTerm::tuple(vec![
            OwnedTerm::Int(2),
            OwnedTerm::Pid {
                node: "peer@localhost".into(),
                id: 17,
                serial: 3,
                creation: 4,
            },
            OwnedTerm::Pid {
                node: "local@localhost".into(),
                id: 29,
                serial: 5,
                creation: 4,
            },
        ]);
        let mut outgoing = arinsal_etf::AtomCache::new();
        let first =
            arinsal_etf::encode_dist_packet_terms(&[&control, &message], &mut outgoing, None);
        let mut input = arinsal_etf::AtomCache::new();
        let _ = arinsal_etf::decode_dist_packet(&first, &mut input).unwrap();
        let iterations = 200;
        let encode_started = Instant::now();
        for _ in 0..iterations {
            let _packet =
                arinsal_etf::encode_dist_packet_terms(&[&control, &message], &mut outgoing, None);
        }
        let encode_ns = encode_started.elapsed().as_nanos() / iterations;
        let packet =
            arinsal_etf::encode_dist_packet_terms(&[&control, &message], &mut outgoing, None);
        let _decoded = arinsal_etf::decode_dist_packet(&packet, &mut input).unwrap();
        let decode_started = Instant::now();
        for _ in 0..iterations {
            let decoded = arinsal_etf::decode_dist_packet(&packet, &mut input).unwrap();
            assert_eq!(arinsal_etf::decode_dist_payload(&decoded).unwrap().len(), 2);
        }
        let decode_ns = decode_started.elapsed().as_nanos() / iterations;
        eprintln!("dist payload={size} bytes encode_ns={encode_ns} decode_ns={decode_ns}");
        assert!(!first.is_empty());
    }
}

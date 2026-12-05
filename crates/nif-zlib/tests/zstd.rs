use arinsal_difftest::child::CommandExt as _;
use arinsal_term_test_symbols as _;
mod common;

use std::fs;
use std::process::Command;

use arinsal_etf::{EncodeOptions, OwnedTerm as O, decode, encode};
use arinsal_nif::ERL_NIF_DIRTY_JOB_CPU_BOUND;
use arinsal_term::{ProcessHeap, Term};
use similar_asserts::assert_eq;

fn atom(name: &str) -> O {
    O::atom(name)
}

fn pid(id: u32) -> O {
    O::Pid {
        node: "nonode@nohost".into(),
        id,
        serial: 0,
        creation: 0,
    }
}

fn call(name: &str, args: &[O]) -> O {
    common::zstd_call(name, args).unwrap_or_else(|e| panic!("{name} failed: {e:?}"))
}

fn call_as(name: &str, args: &[O], caller: O) -> O {
    common::zstd_call_as(name, args, Some(caller))
        .unwrap_or_else(|e| panic!("{name} failed: {e:?}"))
}

fn error_reason(result: Result<O, O>) -> O {
    match result {
        Err(reason) => reason,
        Ok(ok) => panic!("expected error, got {ok:?}"),
    }
}

fn chunks(result: O) -> (String, Vec<u8>, Option<O>) {
    let O::Tuple(ref items) = result else {
        panic!("not tuple")
    };
    let O::Atom(tag) = &items[0] else {
        panic!("not atom")
    };
    let mut out = Vec::new();
    let payload = items.last().unwrap();
    if let O::List { elems, .. } = payload {
        for item in elems {
            let O::Binary(b) = item else {
                panic!("not binary")
            };
            out.extend(b);
        }
    } else if let O::Binary(b) = payload {
        out.extend(b);
    }
    (
        tag.clone(),
        out,
        if items.len() == 3 {
            Some(items[1].clone())
        } else {
            None
        },
    )
}

fn reference(cases: &O, body: &str) -> Option<O> {
    if Command::new("erl").arg("-version").output_polled().is_err() {
        eprintln!("skipping OTP differential: erl missing");
        return None;
    }
    let dir = std::env::temp_dir().join(format!(
        "arinsal-zstd-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let input = dir.join("input.etf");
    let output = dir.join("output.etf");
    fs::write(&input, encode(cases, EncodeOptions::default())).unwrap();
    let eval = format!(
        "{{ok, B}} = file:read_file(\"{}\"), Cases = binary_to_term(B), Results = {}, ok = file:write_file(\"{}\", term_to_binary(Results)), halt().",
        input.display(),
        body,
        output.display()
    );
    let result = Command::new("erl")
        .args(["-noshell", "-eval", &eval])
        .output_polled()
        .unwrap();
    assert!(
        result.status.success(),
        "OTP failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let expected = decode(&fs::read(output).unwrap()).unwrap();
    fs::remove_dir_all(dir).unwrap();
    Some(expected)
}

fn random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn cases(count: usize) -> Vec<Vec<u8>> {
    let mut seed = 0x9178_35ab_662e_5d01u64;
    (0..count)
        .map(|i| {
            let n = match i % 100 {
                0 => 1_048_576,
                1 => 0,
                2 => 1,
                3..=8 => (random(&mut seed) % 16) as usize,
                9..=88 => (random(&mut seed) % 8192) as usize,
                _ => (random(&mut seed) % 65536) as usize,
            };
            let mut data = vec![0; n];
            for byte in &mut data {
                *byte = match i % 3 {
                    0 => (random(&mut seed) % 4) as u8,
                    1 => i as u8,
                    _ => random(&mut seed) as u8,
                };
            }
            data
        })
        .collect()
}

fn run_zstd(name: &str, data: &[u8], pledge: bool) -> Vec<u8> {
    let init = if name == "compress" {
        "init_compress_nif"
    } else {
        "init_decompress_nif"
    };
    let stream = if name == "compress" {
        "compress_stream_nif"
    } else {
        "decompress_stream_nif"
    };
    let close = if name == "compress" {
        "compress_close_nif"
    } else {
        "decompress_close_nif"
    };
    let h = call(init, &[]);
    if pledge {
        assert_eq!(
            call(
                "set_pledged_src_size_nif",
                &[h.clone(), O::Int(data.len() as i64)]
            ),
            atom("ok")
        );
    }
    let mut rem = data.to_vec();
    let mut out = Vec::new();
    loop {
        let (tag, part, remaining) = chunks(call(stream, &[h.clone(), O::Binary(rem), O::Int(2)]));
        out.extend(part);
        if tag == "done" {
            break;
        }
        rem = if let Some(O::Binary(ref b)) = remaining {
            b.clone()
        } else {
            Vec::new()
        };
        assert!(tag == "flush" || tag == "continue");
    }
    assert_eq!(call(close, &[h]), atom("ok"));
    out
}

#[test]
fn zstd_nif_table_matches_zstd_nif_c() {
    let functions = common::zstd_library().functions();
    let names: Vec<_> = functions
        .iter()
        .map(|(name, arity, _, flags)| (name.as_str(), *arity, *flags != 0))
        .collect();
    assert_eq!(
        names,
        [
            ("init_compress_nif", 0, false),
            ("init_decompress_nif", 0, false),
            ("load_compress_dictionary_nif", 2, true),
            ("ref_compress_dictionary_nif", 2, false),
            ("set_compress_parameter_nif", 3, false),
            ("get_compress_parameter_nif", 2, false),
            ("set_pledged_src_size_nif", 2, false),
            ("load_decompress_dictionary_nif", 2, true),
            ("ref_decompress_dictionary_nif", 2, false),
            ("set_decompress_parameter_nif", 3, false),
            ("get_decompress_parameter_nif", 2, false),
            ("compress_stream_nif", 3, false),
            ("decompress_stream_nif", 3, false),
            ("compress_reset_nif", 1, false),
            ("decompress_reset_nif", 1, false),
            ("compress_close_nif", 1, false),
            ("decompress_close_nif", 1, false),
            ("create_cdict_nif", 2, true),
            ("create_ddict_nif", 1, true),
            ("getDictId_fromCDict_nif", 1, false),
            ("getDictId_fromDDict_nif", 1, false),
            ("getDictId_fromDict_nif", 1, false),
            ("getDictId_fromFrame_nif", 1, false),
            ("get_frame_header_nif", 1, false),
        ]
    );
    for (name, _, _, flags) in &functions {
        if *flags != 0 {
            assert_eq!(*flags, ERL_NIF_DIRTY_JOB_CPU_BOUND, "{name}");
        }
    }
    assert!(common::zstd_library().lookup("compress_nif", 1).is_none());
}

#[test]
fn otp_zstd_roundtrip_differential() {
    let count = std::env::var("ARINSAL_ZSTD_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200);
    let input = cases(count).into_iter().map(O::Binary).collect::<Vec<_>>();
    let body = "[begin C=iolist_to_binary(zstd:compress(X)), {C, iolist_to_binary(zstd:decompress(C))} end || X <- Cases]";
    let Some(reference_output) = reference(&O::list(input.clone()), body) else {
        return;
    };
    let O::List {
        elems: expected, ..
    } = &reference_output
    else {
        panic!("not list")
    };
    for (i, (data, reference)) in input.iter().zip(expected).enumerate() {
        let O::Binary(data) = data else {
            unreachable!()
        };
        let O::Tuple(parts) = reference else {
            unreachable!()
        };
        let compressed = run_zstd("compress", data, true);
        assert_eq!(
            O::Binary(compressed.clone()),
            parts[0],
            "zstd bytes case {i}"
        );
        assert_eq!(
            run_zstd("decompress", &compressed, false),
            *data,
            "zstd own decode case {i}"
        );
        let O::Binary(otp_compressed) = &parts[0] else {
            unreachable!()
        };
        assert_eq!(
            run_zstd("decompress", otp_compressed, false),
            *data,
            "zstd otp decode case {i}"
        );
    }
}

#[test]
fn closed_context_raises_badarg_for_every_context_nif() {
    let c = call("init_compress_nif", &[]);
    assert_eq!(
        call("compress_reset_nif", std::slice::from_ref(&c)),
        atom("ok")
    );
    assert_eq!(
        call("compress_close_nif", std::slice::from_ref(&c)),
        atom("ok")
    );
    for (name, args) in [
        ("compress_close_nif", vec![c.clone()]),
        ("compress_reset_nif", vec![c.clone()]),
        ("set_pledged_src_size_nif", vec![c.clone(), O::Int(1)]),
        (
            "compress_stream_nif",
            vec![c.clone(), O::Binary(vec![]), O::Int(2)],
        ),
        (
            "get_compress_parameter_nif",
            vec![c.clone(), atom("windowLog")],
        ),
        (
            "set_compress_parameter_nif",
            vec![c.clone(), atom("windowLog"), O::Int(20)],
        ),
    ] {
        assert_eq!(
            error_reason(common::zstd_call(name, &args)),
            atom("badarg"),
            "{name} on a closed context"
        );
    }
    let d = call("init_decompress_nif", &[]);
    assert_eq!(
        call("decompress_close_nif", std::slice::from_ref(&d)),
        atom("ok")
    );
    for name in ["decompress_close_nif", "decompress_reset_nif"] {
        assert_eq!(
            error_reason(common::zstd_call(name, std::slice::from_ref(&d))),
            atom("badarg")
        );
    }
}

#[test]
fn context_resource_types_are_distinct() {
    let c = call("init_compress_nif", &[]);
    let d = call("init_decompress_nif", &[]);
    for (name, args) in [
        ("decompress_close_nif", vec![c.clone()]),
        ("compress_reset_nif", vec![d.clone()]),
        ("set_pledged_src_size_nif", vec![d.clone(), O::Int(1)]),
        ("compress_close_nif", vec![atom("ok")]),
        ("decompress_reset_nif", vec![O::Binary(vec![1])]),
    ] {
        assert_eq!(
            error_reason(common::zstd_call(name, &args)),
            atom("badarg"),
            "{name}"
        );
    }
    assert_eq!(call("compress_close_nif", &[c]), atom("ok"));
    assert_eq!(call("decompress_close_nif", &[d]), atom("ok"));
}

#[test]
fn owner_is_checked_after_closed_and_applies_to_every_context_nif() {
    let (p1, p2) = (pid(21), pid(22));
    let c = call_as("init_compress_nif", &[], p1.clone());
    let d = call_as("init_decompress_nif", &[], p1.clone());
    let foreign = atom("not_on_controlling_process");
    for (name, args) in [
        ("compress_close_nif", vec![c.clone()]),
        ("compress_reset_nif", vec![c.clone()]),
        ("set_pledged_src_size_nif", vec![c.clone(), O::Int(1)]),
        (
            "compress_stream_nif",
            vec![c.clone(), O::Binary(vec![]), O::Int(2)],
        ),
        (
            "get_compress_parameter_nif",
            vec![c.clone(), atom("windowLog")],
        ),
        ("decompress_close_nif", vec![d.clone()]),
        ("decompress_reset_nif", vec![d.clone()]),
        (
            "decompress_stream_nif",
            vec![d.clone(), O::Binary(vec![]), O::Int(2)],
        ),
    ] {
        assert_eq!(
            error_reason(common::zstd_call_as(name, &args, Some(p2.clone()))),
            foreign,
            "{name} from another process"
        );
    }
    assert_eq!(
        common::zstd_call_as(
            "compress_close_nif",
            std::slice::from_ref(&c),
            Some(p1.clone())
        )
        .unwrap(),
        atom("ok")
    );
    assert_eq!(
        error_reason(common::zstd_call_as("compress_close_nif", &[c], Some(p2))),
        atom("badarg")
    );
    assert_eq!(
        common::zstd_call_as("decompress_close_nif", &[d], Some(p1)).unwrap(),
        atom("ok")
    );
}

#[test]
fn stream_exception_resets_session() {
    let compressor = call("init_compress_nif", &[]);
    let (_, frame, _) = chunks(call(
        "compress_stream_nif",
        &[
            compressor,
            O::Binary(b"hello hello hello".to_vec()),
            O::Int(2),
        ],
    ));
    let half = O::Binary(frame[..frame.len() / 2].to_vec());
    let done = O::Tuple(vec![atom("done"), O::Binary(Vec::new())]);
    let dctx = call("init_decompress_nif", &[]);
    let empty = || O::Binary(Vec::new());

    assert_eq!(
        call(
            "decompress_stream_nif",
            &[dctx.clone(), empty(), atom("true")]
        ),
        done
    );
    call("decompress_stream_nif", &[dctx.clone(), half, O::Int(0)]);
    assert!(
        common::zstd_call(
            "decompress_stream_nif",
            &[dctx.clone(), empty(), atom("true")]
        )
        .is_err(),
        "in_use is set: the end op is not an int"
    );
    assert!(
        common::zstd_call(
            "decompress_stream_nif",
            &[dctx.clone(), empty(), atom("foo")]
        )
        .is_err()
    );
    assert_eq!(
        call("decompress_stream_nif", &[dctx, empty(), atom("true")]),
        done
    );
}

#[test]
fn stream_argument_errors() {
    let ctx = call("init_compress_nif", &[]);
    for (data, op) in [
        (O::Atom("abc".into()), O::Int(0)),
        (
            O::List {
                elems: vec![O::Int(1)],
                tail: Box::new(O::Nil),
            },
            O::Int(0),
        ),
        (O::Binary(vec![1]), atom("true")),
        (O::Binary(vec![1]), O::Float(1.5)),
    ] {
        assert_eq!(
            error_reason(common::zstd_call(
                "compress_stream_nif",
                &[ctx.clone(), data, op]
            )),
            atom("badarg")
        );
    }
    let O::Tuple(ref reason) = error_reason(common::zstd_call(
        "compress_stream_nif",
        &[ctx, O::Binary(vec![1]), O::Int(5)],
    )) else {
        panic!("end op 5 must raise a zstd error")
    };
    assert_eq!(reason[0], atom("zstd_error"));
}

#[test]
fn every_compress_parameter_round_trips() {
    let cases: [(&str, O, O); 17] = [
        ("compressionLevel", O::Int(7), O::Int(7)),
        ("windowLog", O::Int(20), O::Int(20)),
        ("hashLog", O::Int(15), O::Int(15)),
        ("chainLog", O::Int(14), O::Int(14)),
        ("searchLog", O::Int(3), O::Int(3)),
        ("minMatch", O::Int(4), O::Int(4)),
        ("targetLength", O::Int(32), O::Int(32)),
        ("strategy", atom("lazy2"), atom("lazy2")),
        ("targetCBlockSize", O::Int(2048), O::Int(2048)),
        ("enableLongDistanceMatching", atom("true"), atom("false")),
        ("ldmHashLog", O::Int(16), O::Int(16)),
        ("ldmMinMatch", O::Int(32), O::Int(32)),
        ("ldmBucketSizeLog", O::Int(4), O::Int(4)),
        ("ldmHashRateLog", O::Int(5), O::Int(5)),
        ("contentSizeFlag", atom("true"), atom("false")),
        ("checksumFlag", atom("true"), atom("false")),
        ("dictIDFlag", atom("true"), atom("false")),
    ];
    for (key, value, read_back) in cases {
        let c = call("init_compress_nif", &[]);
        let key = atom(key);
        assert_eq!(
            call(
                "set_compress_parameter_nif",
                &[c.clone(), key.clone(), value]
            ),
            atom("ok"),
            "set {key:?}"
        );
        assert_eq!(
            call("get_compress_parameter_nif", &[c, key.clone()]),
            read_back,
            "get {key:?}"
        );
    }
}

#[test]
fn decompress_set_reads_the_value_before_the_key() {
    let d = call("init_decompress_nif", &[]);
    assert_eq!(
        error_reason(common::zstd_call(
            "set_decompress_parameter_nif",
            &[d.clone(), atom("windowLogMax"), atom("foo")]
        )),
        atom("badarg")
    );
    let O::Tuple(ref reason) = error_reason(common::zstd_call(
        "set_decompress_parameter_nif",
        &[d.clone(), atom("nokey"), O::Int(1)],
    )) else {
        panic!("invalid key")
    };
    assert_eq!(reason[0], atom("badarg"));
    assert_eq!(
        call(
            "set_decompress_parameter_nif",
            &[d.clone(), atom("windowLogMax"), O::Int(20)]
        ),
        atom("ok")
    );
    assert_eq!(
        call("get_decompress_parameter_nif", &[d, atom("windowLogMax")]),
        O::Int(20)
    );
}

#[test]
fn lone_integer_is_not_an_iolist_like_erts() {
    assert_eq!(
        error_reason(common::zstd_call("getDictId_fromDict_nif", &[O::Int(5)])),
        atom("badarg")
    );
    assert_eq!(
        error_reason(common::zstd_call("get_frame_header_nif", &[O::Int(5)])),
        atom("badarg")
    );
    let ctx = call("init_compress_nif", &[]);
    assert_eq!(
        error_reason(common::zstd_call(
            "load_compress_dictionary_nif",
            &[ctx, O::Int(5)]
        )),
        atom("badarg")
    );
}

#[test]
fn unaligned_byte_sized_bitstring_is_a_dictionary_like_erts() {
    let dict = b"hello hello hello hello dictionary";
    let mut heap = common::process_heap(1 << 16);
    let unaligned = unaligned_binary(&mut heap, dict);
    let level = arinsal_term::from_owned(&O::Int(3), &mut heap).unwrap();
    let library = common::zstd_library();
    let cdict = common::call_as_process(
        library.lookup("create_cdict_nif", 2).unwrap(),
        &mut heap,
        &[unaligned, level],
        Term::pid(1, 0),
    );
    assert!(!cdict.is_non_value(), "create_cdict of unaligned dict");
    let ddict = common::call_as_process(
        library.lookup("create_ddict_nif", 1).unwrap(),
        &mut heap,
        &[unaligned],
        Term::pid(1, 0),
    );
    assert!(!ddict.is_non_value(), "create_ddict of unaligned dict");
}

fn unaligned_binary(heap: &mut ProcessHeap, bytes: &[u8]) -> arinsal_term::Term {
    let mut padded = vec![0_u8; bytes.len() + 1];
    for (index, &byte) in bytes.iter().enumerate() {
        padded[index] |= byte >> 3;
        padded[index + 1] |= byte << 5;
    }
    let total_bits = 3 + bytes.len() * 8;
    let source = arinsal_term::TermBuilder::new(heap)
        .bitstring(&padded, total_bits)
        .unwrap();
    arinsal_term::TermBuilder::new(heap)
        .sub_binary(source, 3, bytes.len() * 8)
        .unwrap()
}

#[test]
fn dictionary_roundtrip_and_frame_header() {
    let dict = O::Binary(b"hello hello hello hello dictionary".to_vec());
    let cdict = call("create_cdict_nif", &[dict.clone(), O::Int(3)]);
    let ddict = call("create_ddict_nif", std::slice::from_ref(&dict));
    let from_c = call("getDictId_fromCDict_nif", std::slice::from_ref(&cdict));
    let from_d = call("getDictId_fromDDict_nif", std::slice::from_ref(&ddict));
    let from_dict = call("getDictId_fromDict_nif", std::slice::from_ref(&dict));
    assert_eq!(from_c, from_d);
    assert_eq!(from_c, from_dict);
    let c = call("init_compress_nif", &[]);
    assert_eq!(
        call("ref_compress_dictionary_nif", &[c.clone(), cdict]),
        atom("ok")
    );
    let compressed = run_stream_once(&c, b"hello hello hello hello");
    let header = call("get_frame_header_nif", &[O::Binary(compressed.clone())]);
    let O::Tuple(ref parts) = header else {
        panic!("not tuple")
    };
    assert_eq!(parts[0], atom("ok"));
    let d = call("init_decompress_nif", &[]);
    assert_eq!(
        call("ref_decompress_dictionary_nif", &[d.clone(), ddict]),
        atom("ok")
    );
    assert_eq!(
        run_zstd_on(&d, &compressed, false),
        b"hello hello hello hello"
    );
}

fn run_stream_once(ctx: &O, data: &[u8]) -> Vec<u8> {
    let mut rem = data.to_vec();
    let mut out = Vec::new();
    loop {
        let (tag, part, remaining) = chunks(call(
            "compress_stream_nif",
            &[ctx.clone(), O::Binary(rem), O::Int(2)],
        ));
        out.extend(part);
        if tag == "done" {
            break;
        }
        rem = if let Some(O::Binary(ref b)) = remaining {
            b.clone()
        } else {
            Vec::new()
        };
    }
    assert_eq!(
        call("compress_close_nif", std::slice::from_ref(ctx)),
        atom("ok")
    );
    out
}

fn run_zstd_on(ctx: &O, data: &[u8], _pledge: bool) -> Vec<u8> {
    let mut rem = data.to_vec();
    let mut out = Vec::new();
    loop {
        let (tag, part, remaining) = chunks(call(
            "decompress_stream_nif",
            &[ctx.clone(), O::Binary(rem), O::Int(2)],
        ));
        out.extend(part);
        if tag == "done" {
            break;
        }
        rem = if let Some(O::Binary(ref b)) = remaining {
            b.clone()
        } else {
            Vec::new()
        };
    }
    out
}

#[test]
fn context_is_freed_with_the_heap_that_holds_its_reference() {
    let owner = {
        let mut heap = common::process_heap(1024);
        let resource =
            common::zstd_call_owned_as(&mut heap, "init_compress_nif", &[], None).unwrap();
        resource_term_owner(&resource, &mut heap)
    };
    // The heap's term and the owned resource are gone: only this handle keeps the context.
    assert_eq!(owner.refc(), 1);
    drop(owner);
}

fn resource_term_owner(resource: &O, heap: &mut ProcessHeap) -> arinsal_term::MagicBin {
    let term = arinsal_term::from_owned(resource, heap).unwrap();
    term.magic_owner()
        .expect("zstd context is a magic reference")
}

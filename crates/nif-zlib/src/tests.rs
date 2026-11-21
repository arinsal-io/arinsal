use std::fs;
use std::process::Command;

use arinsal_etf::{EncodeOptions, OwnedTerm as O, decode, encode};
use similar_asserts::assert_eq;

use super::atom;

/// The built-in `zstd` NIFs take terms, so this runs them on a per-thread process heap and
/// converts arguments and results to `OwnedTerm`. A resource is a magic reference: its
/// `OwnedTerm` form names the live owner, which this heap keeps alive.
mod zstd {
    use std::cell::RefCell;

    use arinsal_bifs::{BifError, Ctx, ProcessHeapHandle};
    use arinsal_etf::OwnedTerm as O;
    use arinsal_term::{ProcessHeap, from_owned, to_owned};

    use crate::{Fault, Outcome};

    thread_local! {
        static HEAP: RefCell<ProcessHeap> = RefCell::new(ProcessHeap::with_words(1 << 20));
    }

    /// Call `zstd:name/N` as process `caller`.
    pub(super) fn dispatch(name: &str, args: &[O], caller: &Option<O>) -> Outcome {
        HEAP.with(|heap| {
            let mut heap = heap.borrow_mut();
            let mut alloc = ProcessHeapHandle(&mut heap);
            let terms = args
                .iter()
                .map(|arg| from_owned(arg, &mut alloc).unwrap())
                .collect::<Vec<_>>();
            let pid = caller
                .as_ref()
                .map(|pid| from_owned(pid, &mut alloc).unwrap());
            let entry = crate::zstd::lookup(name, args.len() as u8).expect("zstd NIF entry");
            crate::set_caller(pid);
            let mut state = arinsal_bifs::BifState::default();
            let mut ctx = Ctx::new(&mut alloc, &mut state);
            let result = entry(&mut ctx, &terms);
            crate::set_caller(None);
            match result {
                Ok(term) => Ok(to_owned(term).unwrap()),
                Err(BifError::Error(reason)) => Err(Fault::Reason(to_owned(reason).unwrap())),
                Err(BifError::Badarg { cause: None }) => Err(Fault::Badarg),
                Err(other) => panic!("unexpected BIF error {other:?}"),
            }
        })
    }
}

fn call_zstd(name: &str, args: &[O]) -> O {
    zstd::dispatch(name, args, &None).unwrap_or_else(|_| panic!("{name} failed"))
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
    if Command::new("erl").arg("-version").output().is_err() {
        eprintln!("skipping OTP differential: erl missing");
        return None;
    }
    let dir = std::env::temp_dir().join(format!(
        "arinsal-zlib-{}-{:?}",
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
        .output()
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
    let h = call_zstd(init, &[]);
    if pledge {
        assert_eq!(
            call_zstd(
                "set_pledged_src_size_nif",
                &[h.clone(), O::Int(data.len() as i64)]
            ),
            atom("ok")
        );
    }
    let mut rem = data.to_vec();
    let mut out = Vec::new();
    loop {
        let (tag, part, remaining) =
            chunks(call_zstd(stream, &[h.clone(), O::Binary(rem), O::Int(2)]));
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
    assert_eq!(call_zstd(close, &[h]), atom("ok"));
    out
}
#[test]
fn otp_zstd_roundtrip_differential() {
    let count = std::env::var("ARINSAL_ZSTD_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2000);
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
            "zstd OTP decode case {i}"
        );
        assert_eq!(parts[1], O::Binary(data.clone()), "OTP decode case {i}");
    }
}

#[test]
fn otp_zstd_dictionary_and_options() {
    let dict = b"common dictionary for the common payload and another common phrase".to_vec();
    let input = cases(100).into_iter().map(O::Binary).collect::<Vec<_>>();
    let body = "[begin D = <<\"common dictionary for the common payload and another common phrase\">>, C=iolist_to_binary(zstd:compress(X, #{dictionary => D, compressionLevel => 5})), P=iolist_to_binary(zstd:decompress(C, #{dictionary => D})), {C,P} end || X <- Cases]";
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
        let h = call_zstd("init_compress_nif", &[]);
        assert_eq!(
            call_zstd(
                "set_compress_parameter_nif",
                &[h.clone(), atom("compressionLevel"), O::Int(5)]
            ),
            atom("ok")
        );
        assert_eq!(
            call_zstd(
                "load_compress_dictionary_nif",
                &[h.clone(), O::Binary(dict.clone())]
            ),
            atom("ok")
        );
        assert_eq!(
            call_zstd(
                "set_pledged_src_size_nif",
                &[h.clone(), O::Int(data.len() as i64)]
            ),
            atom("ok")
        );
        let mut rem = data.clone();
        let mut compressed = Vec::new();
        loop {
            let (tag, part, remainder) = chunks(call_zstd(
                "compress_stream_nif",
                &[h.clone(), O::Binary(rem), O::Int(2)],
            ));
            compressed.extend(part);
            if tag == "done" {
                break;
            }
            rem = if let Some(O::Binary(ref b)) = remainder {
                b.clone()
            } else {
                Vec::new()
            };
        }
        assert_eq!(call_zstd("compress_close_nif", &[h]), atom("ok"));
        assert_eq!(
            O::Binary(compressed.clone()),
            parts[0],
            "dictionary bytes case {i}"
        );
        let dctx = call_zstd("init_decompress_nif", &[]);
        assert_eq!(
            call_zstd(
                "load_decompress_dictionary_nif",
                &[dctx.clone(), O::Binary(dict.clone())]
            ),
            atom("ok")
        );
        let mut rem = compressed;
        let mut plain = Vec::new();
        loop {
            let (tag, part, remainder) = chunks(call_zstd(
                "decompress_stream_nif",
                &[dctx.clone(), O::Binary(rem), O::Int(2)],
            ));
            plain.extend(part);
            if tag == "done" {
                break;
            }
            rem = if let Some(O::Binary(ref b)) = remainder {
                b.clone()
            } else {
                Vec::new()
            };
            assert_eq!(tag, "continue");
        }
        assert_eq!(plain, *data, "dictionary decode case {i}");
        assert_eq!(call_zstd("decompress_close_nif", &[dctx]), atom("ok"));
        assert_eq!(parts[1], O::Binary(data.clone()));
    }
}

#[test]
fn state_and_error_behavior() {
    let c = call_zstd("init_compress_nif", &[]);
    assert!(matches!(
        zstd::dispatch(
            "set_compress_parameter_nif",
            &[c.clone(), atom("bogus"), O::Int(1)],
            &None
        ),
        Err(super::Fault::Reason(O::Tuple(_)))
    ));
    assert!(matches!(
        zstd::dispatch(
            "decompress_stream_nif",
            &[c.clone(), O::Binary(vec![]), O::Int(2)],
            &None
        ),
        Err(super::Fault::Badarg)
    ));
    assert_eq!(
        call_zstd(
            "set_compress_parameter_nif",
            &[c.clone(), atom("checksumFlag"), atom("true")]
        ),
        atom("ok")
    );
    assert_eq!(
        call_zstd(
            "get_compress_parameter_nif",
            &[c.clone(), atom("checksumFlag")]
        ),
        atom("false")
    );
    assert_eq!(
        call_zstd("compress_close_nif", std::slice::from_ref(&c)),
        atom("ok")
    );
    assert!(matches!(
        zstd::dispatch(
            "compress_stream_nif",
            &[c, O::Binary(vec![]), O::Int(2)],
            &None
        ),
        Err(super::Fault::Badarg)
    ));
}

fn error_reason(result: super::Outcome) -> O {
    match result {
        Err(super::Fault::Reason(reason)) => reason,
        Err(super::Fault::Badarg) => atom("badarg"),
        other => panic!("expected error, got {other:?}"),
    }
}
#[test]
fn otp_error_reasons() {
    let body = "[(fun() -> {ok,C}=zstd:context(compress), R=try zstd:set_parameter(C,bogus,1) of _ -> none catch error:E -> E end, zstd:close(C), R end)(), (fun() -> R=try zstd:decompress(<<1,2,3>>) of _ -> none catch error:E -> E end, R end)()]";
    let Some(expected) = reference(&O::Nil, body) else {
        return;
    };
    let O::List { elems, .. } = &expected else {
        panic!("not list")
    };
    let c = call_zstd("init_compress_nif", &[]);
    assert_eq!(
        error_reason(zstd::dispatch(
            "set_compress_parameter_nif",
            &[c, atom("bogus"), O::Int(1)],
            &None
        )),
        elems[0]
    );
    let d = call_zstd("init_decompress_nif", &[]);
    assert_eq!(
        error_reason(zstd::dispatch(
            "decompress_stream_nif",
            &[d, O::Binary(vec![1, 2, 3]), O::Int(2)],
            &None
        )),
        elems[1]
    );
}

#[test]
fn otp_zstd_referenced_dictionaries() {
    let dict = b"common dictionary for the common payload and another common phrase".to_vec();
    let input = cases(20).into_iter().map(O::Binary).collect::<Vec<_>>();
    let body = "[begin D = <<\"common dictionary for the common payload and another common phrase\">>, {ok,CD}=zstd:dict(compress,D,#{compressionLevel=>5}), C=iolist_to_binary(zstd:compress(X,#{dictionary=>CD})), {ok,DD}=zstd:dict(decompress,D), P=iolist_to_binary(zstd:decompress(C,#{dictionary=>DD})), {C,P} end || X <- Cases]";
    let Some(reference_output) = reference(&O::list(input.clone()), body) else {
        return;
    };
    let O::List {
        elems: expected, ..
    } = &reference_output
    else {
        panic!("not list")
    };
    let cd = call_zstd("create_cdict_nif", &[O::Binary(dict.clone()), O::Int(5)]);
    let dd = call_zstd("create_ddict_nif", &[O::Binary(dict)]);
    assert_eq!(
        call_zstd("getDictId_fromCDict_nif", std::slice::from_ref(&cd)),
        O::Int(0)
    );
    assert_eq!(
        call_zstd("getDictId_fromDDict_nif", std::slice::from_ref(&dd)),
        O::Int(0)
    );
    for (i, (data, reference)) in input.iter().zip(expected).enumerate() {
        let O::Binary(data) = data else {
            unreachable!()
        };
        let O::Tuple(parts) = reference else {
            unreachable!()
        };
        let c = call_zstd("init_compress_nif", &[]);
        assert_eq!(
            call_zstd("ref_compress_dictionary_nif", &[c.clone(), cd.clone()]),
            atom("ok")
        );
        assert_eq!(
            call_zstd(
                "set_pledged_src_size_nif",
                &[c.clone(), O::Int(data.len() as i64)]
            ),
            atom("ok")
        );
        let mut rem = data.clone();
        let mut compressed = Vec::new();
        loop {
            let (tag, part, remainder) = chunks(call_zstd(
                "compress_stream_nif",
                &[c.clone(), O::Binary(rem), O::Int(2)],
            ));
            compressed.extend(part);
            if tag == "done" {
                break;
            }
            rem = if let Some(O::Binary(ref b)) = remainder {
                b.clone()
            } else {
                Vec::new()
            };
        }
        let O::Binary(otp_bytes) = &parts[0] else {
            unreachable!()
        };
        if &compressed != otp_bytes {
            let first = compressed.iter().zip(otp_bytes).position(|(a, b)| a != b);
            panic!(
                "cdict bytes case {i}: lengths {} vs {}, first mismatch {first:?}",
                compressed.len(),
                otp_bytes.len()
            );
        }
        let d = call_zstd("init_decompress_nif", &[]);
        assert_eq!(
            call_zstd("ref_decompress_dictionary_nif", &[d.clone(), dd.clone()]),
            atom("ok")
        );
        let mut rem = compressed;
        let mut plain = Vec::new();
        loop {
            let (tag, part, remainder) = chunks(call_zstd(
                "decompress_stream_nif",
                &[d.clone(), O::Binary(rem), O::Int(2)],
            ));
            plain.extend(part);
            if tag == "done" {
                break;
            }
            rem = if let Some(O::Binary(ref b)) = remainder {
                b.clone()
            } else {
                Vec::new()
            };
        }
        assert_eq!(plain, *data, "ddict decode case {i}");
        assert_eq!(parts[1], O::Binary(data.clone()));
    }
}

#[test]
fn caller_pid_controls_resources() {
    let p1 = O::Pid {
        node: "nonode@nohost".into(),
        id: 11,
        serial: 0,
        creation: 0,
    };
    let p2 = O::Pid {
        node: "nonode@nohost".into(),
        id: 12,
        serial: 0,
        creation: 0,
    };
    let c = zstd::dispatch("init_compress_nif", &[], &Some(p1.clone())).unwrap();
    assert_eq!(
        error_reason(zstd::dispatch(
            "compress_close_nif",
            std::slice::from_ref(&c),
            &Some(p2)
        )),
        atom("not_on_controlling_process")
    );
    assert_eq!(
        zstd::dispatch("compress_close_nif", &[c], &Some(p1)).unwrap(),
        atom("ok")
    );
}

#[test]
fn otp_zstd_frame_headers() {
    let input = cases(12).into_iter().map(O::Binary).collect::<Vec<_>>();
    let body = "[zstd:get_frame_header(iolist_to_binary(zstd:compress(X))) || X <- Cases]";
    let Some(reference_output) = reference(&O::list(input.clone()), body) else {
        return;
    };
    let O::List {
        elems: expected, ..
    } = &reference_output
    else {
        panic!("not list")
    };
    for (i, (data, expected)) in input.iter().zip(expected).enumerate() {
        let O::Binary(data) = data else {
            unreachable!()
        };
        let frame = run_zstd("compress", data, true);
        assert_eq!(
            call_zstd("getDictId_fromFrame_nif", &[O::Binary(frame.clone())]),
            O::Int(0)
        );
        let actual = call_zstd("get_frame_header_nif", &[O::Binary(frame)]);
        let O::Tuple(actual_pair) = &actual else {
            panic!("not tuple")
        };
        let O::Tuple(expected_pair) = expected else {
            panic!("not tuple")
        };
        assert_eq!(actual_pair[0], expected_pair[0]);
        let O::Map(actual_fields) = &actual_pair[1] else {
            panic!("not map")
        };
        let O::Map(expected_fields) = &expected_pair[1] else {
            panic!("not map")
        };
        for (key, value) in actual_fields {
            let otp_value = expected_fields
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v)
                .unwrap();
            assert_eq!(value, otp_value, "header field {key:?}, case {i}");
        }
    }
}

#[test]
fn zstd_lookup_is_the_legacy_table() {
    assert!(super::lookup("zstd", "get_frame_header_nif", 1).is_some());
    assert!(super::lookup("zlib", "open_nif", 0).is_none());
}

#[test]
fn zstd_nif_table_matches_zstd_nif_c() {
    for &(name, arity, dirty) in &super::ZSTD_NIF_FUNCS {
        assert!(
            super::lookup("zstd", name, arity).is_some(),
            "zstd:{name}/{arity} has no Rust entry"
        );
        assert_eq!(
            super::dirty_cpu("zstd", name, arity),
            dirty,
            "{name}/{arity}"
        );
    }
    let dirty: Vec<_> = super::ZSTD_NIF_FUNCS
        .iter()
        .filter(|entry| entry.2)
        .map(|entry| entry.0)
        .collect();
    assert_eq!(
        dirty,
        [
            "load_compress_dictionary_nif",
            "load_decompress_dictionary_nif",
            "create_cdict_nif",
            "create_ddict_nif"
        ]
    );
    assert!(super::lookup("zstd", "compress_nif", 1).is_none());
    assert!(!super::dirty_cpu("zlib", "create_cdict_nif", 2));
}

fn context_id(resource: &O) -> u64 {
    let O::MagicRef(handle) = resource else {
        panic!("a zstd context is a magic reference")
    };
    handle.id()
}

#[test]
fn closed_context_raises_badarg_for_every_context_nif() {
    let c = call_zstd("init_compress_nif", &[]);
    assert_eq!(
        call_zstd("compress_reset_nif", std::slice::from_ref(&c)),
        atom("ok")
    );
    assert_eq!(
        call_zstd("compress_close_nif", std::slice::from_ref(&c)),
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
        assert!(
            matches!(
                zstd::dispatch(name, &args, &None),
                Err(super::Fault::Badarg)
            ),
            "{name} on a closed context"
        );
    }
    let d = call_zstd("init_decompress_nif", &[]);
    assert_eq!(
        call_zstd("decompress_close_nif", std::slice::from_ref(&d)),
        atom("ok")
    );
    for name in ["decompress_close_nif", "decompress_reset_nif"] {
        assert!(matches!(
            zstd::dispatch(name, std::slice::from_ref(&d), &None),
            Err(super::Fault::Badarg)
        ));
    }
}

#[test]
fn context_resource_types_are_distinct() {
    let c = call_zstd("init_compress_nif", &[]);
    let d = call_zstd("init_decompress_nif", &[]);
    for (name, args) in [
        ("decompress_close_nif", vec![c.clone()]),
        ("compress_reset_nif", vec![d.clone()]),
        ("set_pledged_src_size_nif", vec![d.clone(), O::Int(1)]),
        ("compress_close_nif", vec![atom("ok")]),
        ("decompress_reset_nif", vec![O::Binary(vec![1])]),
    ] {
        assert!(
            matches!(
                zstd::dispatch(name, &args, &None),
                Err(super::Fault::Badarg)
            ),
            "{name}"
        );
    }
    assert_eq!(call_zstd("compress_close_nif", &[c]), atom("ok"));
    assert_eq!(call_zstd("decompress_close_nif", &[d]), atom("ok"));
}

#[test]
fn forged_or_restored_reference_is_not_a_context() {
    let live = call_zstd("init_compress_nif", &[]);
    let id = context_id(&live);
    for forged in [
        O::Ref {
            node: "nonode@nohost".into(),
            creation: 0,
            ids: vec![id as u32, (id >> 32) as u32, 7],
        },
        O::Ref {
            node: "nonode@nohost".into(),
            creation: 0,
            ids: vec![u32::MAX - 1, 0, u32::MAX],
        },
    ] {
        assert!(matches!(
            zstd::dispatch("compress_close_nif", &[forged], &None),
            Err(super::Fault::Badarg)
        ));
    }
    assert_eq!(call_zstd("compress_close_nif", &[live]), atom("ok"));
}

#[test]
fn owner_is_checked_after_closed_and_applies_to_every_context_nif() {
    let pid = |id| O::Pid {
        node: "nonode@nohost".into(),
        id,
        serial: 0,
        creation: 0,
    };
    let (p1, p2) = (Some(pid(21)), Some(pid(22)));
    let c = zstd::dispatch("init_compress_nif", &[], &p1).unwrap();
    let d = zstd::dispatch("init_decompress_nif", &[], &p1).unwrap();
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
            error_reason(zstd::dispatch(name, &args, &p2)),
            foreign,
            "{name} from another process"
        );
        assert_eq!(
            error_reason(zstd::dispatch(name, &args, &None)),
            foreign,
            "{name} without a caller"
        );
    }
    assert_eq!(
        zstd::dispatch("compress_close_nif", std::slice::from_ref(&c), &p1).unwrap(),
        atom("ok")
    );
    assert_eq!(
        error_reason(zstd::dispatch("compress_close_nif", &[c], &p2)),
        atom("badarg")
    );
    assert_eq!(
        zstd::dispatch("decompress_close_nif", &[d], &p1).unwrap(),
        atom("ok")
    );
}

#[test]
fn context_is_freed_with_the_heap_that_holds_its_reference() {
    use arinsal_bifs::{Ctx, ProcessHeapHandle};
    use arinsal_term::ProcessHeap;
    let mut heap = ProcessHeap::with_words(1024);
    let owner = {
        let mut alloc = ProcessHeapHandle(&mut heap);
        let mut state = arinsal_bifs::BifState::default();
        let mut ctx = Ctx::new(&mut alloc, &mut state);
        let entry = super::zstd::lookup("init_compress_nif", 0).unwrap();
        let resource = entry(&mut ctx, &[]).unwrap();
        arinsal_term::MagicBin::downgrade(&resource.magic_owner().unwrap())
    };
    assert!(owner.upgrade().is_some());
    drop(heap);
    assert!(owner.upgrade().is_none());
}

/// Any exception out of a stream NIF resets the session, not only a zstd error: a bad end op in
/// the middle of a frame ends the frame and clears `in_use`, so the `true` shortcut of a fresh
/// context applies again.
#[test]
fn stream_exception_resets_session() {
    let compressor = call_zstd("init_compress_nif", &[]);
    let (_, frame, _) = chunks(call_zstd(
        "compress_stream_nif",
        &[
            compressor,
            O::Binary(b"hello hello hello".to_vec()),
            O::Int(2),
        ],
    ));
    let half = O::Binary(frame[..frame.len() / 2].to_vec());
    let done = O::Tuple(vec![atom("done"), O::Binary(Vec::new())]);
    let dctx = call_zstd("init_decompress_nif", &[]);
    let empty = || O::Binary(Vec::new());

    assert_eq!(
        call_zstd(
            "decompress_stream_nif",
            &[dctx.clone(), empty(), atom("true")]
        ),
        done
    );
    call_zstd("decompress_stream_nif", &[dctx.clone(), half, O::Int(0)]);
    assert!(
        zstd::dispatch(
            "decompress_stream_nif",
            &[dctx.clone(), empty(), atom("true")],
            &None
        )
        .is_err(),
        "in_use is set: the end op is not an int"
    );
    assert!(
        zstd::dispatch(
            "decompress_stream_nif",
            &[dctx.clone(), empty(), atom("foo")],
            &None
        )
        .is_err()
    );
    assert_eq!(
        call_zstd("decompress_stream_nif", &[dctx, empty(), atom("true")]),
        done
    );
}

/// A non-binary data argument or end op raises `badarg`, a bad end op is passed to zstd, which
/// rejects it with its own error.
#[test]
fn stream_argument_errors() {
    let ctx = call_zstd("init_compress_nif", &[]);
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
        assert!(matches!(
            zstd::dispatch("compress_stream_nif", &[ctx.clone(), data, op], &None),
            Err(crate::Fault::Badarg)
        ));
    }
    let Err(crate::Fault::Reason(O::Tuple(ref reason))) = zstd::dispatch(
        "compress_stream_nif",
        &[ctx, O::Binary(vec![1]), O::Int(5)],
        &None,
    ) else {
        panic!("end op 5 must raise a zstd error")
    };
    assert_eq!(reason[0], atom("zstd_error"));
}

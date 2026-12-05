use arinsal_difftest::child::CommandExt as _;
use arinsal_term_test_symbols as _;
mod common;

use std::fs;
use std::process::Command;

use arinsal_etf::{EncodeOptions, OwnedTerm as O, decode, encode};
use arinsal_term::ProcessHeap;
use similar_asserts::assert_eq;

fn atom(name: &str) -> O {
    O::atom(name)
}

fn number(n: &O) -> i64 {
    match n {
        O::Int(x) => *x,
        _ => panic!("not number"),
    }
}

fn call_on(heap: &mut ProcessHeap, name: &str, args: &[O]) -> O {
    common::call_owned_as(heap, name, args, None).unwrap_or_else(|e| panic!("{name} failed: {e:?}"))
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

fn run_deflate(
    data: &[u8],
    level: i64,
    window: i64,
    mem: i64,
    strategy: i64,
    dict: &[u8],
) -> (O, Vec<u8>) {
    let mut heap = common::process_heap(1 << 20);
    let h = call_on(&mut heap, "open_nif", &[]);
    assert_eq!(
        call_on(
            &mut heap,
            "deflateInit_nif",
            &[
                h.clone(),
                O::Int(level),
                O::Int(8),
                O::Int(window),
                O::Int(mem),
                O::Int(strategy)
            ]
        ),
        atom("ok")
    );
    let checksum = if dict.is_empty() {
        atom("none")
    } else {
        call_on(
            &mut heap,
            "deflateSetDictionary_nif",
            &[h.clone(), O::Binary(dict.to_vec())],
        )
    };
    if !data.is_empty() {
        assert_eq!(
            call_on(
                &mut heap,
                "enqueue_nif",
                &[h.clone(), O::list(vec![O::Binary(data.to_vec())])]
            ),
            atom("ok")
        );
    }
    let mut output = Vec::new();
    loop {
        let (tag, b, _) = chunks(call_on(
            &mut heap,
            "deflate_nif",
            &[h.clone(), O::Int(8192), O::Int(8192), O::Int(4)],
        ));
        output.extend(b);
        if tag == "finished" {
            break;
        }
        assert_eq!(tag, "continue");
    }
    assert_eq!(
        call_on(&mut heap, "deflateEnd_nif", std::slice::from_ref(&h)),
        atom("ok")
    );
    assert_eq!(call_on(&mut heap, "close_nif", &[h]), atom("ok"));
    (checksum, output)
}

fn run_inflate(compressed: &[u8], window: i64, dict: &[u8]) -> Vec<u8> {
    let mut heap = common::process_heap(1 << 20);
    let h = call_on(&mut heap, "open_nif", &[]);
    assert_eq!(
        call_on(
            &mut heap,
            "inflateInit_nif",
            &[h.clone(), O::Int(window), O::Int(2)]
        ),
        atom("ok")
    );
    if window < 0 && !dict.is_empty() {
        assert_eq!(
            call_on(
                &mut heap,
                "inflateSetDictionary_nif",
                &[h.clone(), O::Binary(dict.to_vec())]
            ),
            atom("ok")
        );
    }
    assert_eq!(
        call_on(
            &mut heap,
            "enqueue_nif",
            &[h.clone(), O::list(vec![O::Binary(compressed.to_vec())])]
        ),
        atom("ok")
    );
    let mut output = Vec::new();
    loop {
        let (tag, part, _) = chunks(call_on(
            &mut heap,
            "inflate_nif",
            &[h.clone(), O::Int(8192), O::Int(16384), O::Int(0)],
        ));
        output.extend(part);
        if tag == "need_dictionary" {
            assert_eq!(
                call_on(
                    &mut heap,
                    "inflateSetDictionary_nif",
                    &[h.clone(), O::Binary(dict.to_vec())]
                ),
                atom("ok")
            );
        } else if tag == "finished" {
            break;
        } else {
            assert_eq!(tag, "continue");
        }
    }
    assert_eq!(
        call_on(&mut heap, "inflateEnd_nif", std::slice::from_ref(&h)),
        atom("ok")
    );
    assert_eq!(call_on(&mut heap, "close_nif", &[h]), atom("ok"));
    output
}

#[test]
fn registry_exact() {
    let entries = [
        ("close_nif", 1),
        ("open_nif", 0),
        ("set_controller_nif", 2),
        ("deflateInit_nif", 6),
        ("deflateSetDictionary_nif", 2),
        ("deflateReset_nif", 1),
        ("deflateEnd_nif", 1),
        ("deflateParams_nif", 3),
        ("deflate_nif", 4),
        ("inflateInit_nif", 3),
        ("inflateSetDictionary_nif", 2),
        ("inflateGetDictionary_nif", 1),
        ("inflateReset_nif", 1),
        ("inflateEnd_nif", 1),
        ("inflate_nif", 4),
        ("getStash_nif", 1),
        ("clearStash_nif", 1),
        ("setStash_nif", 2),
        ("enqueue_nif", 2),
    ];
    for (name, arity) in entries {
        assert!(common::has(name, arity), "{name}/{arity}");
    }
    assert_eq!(entries.len(), 19);
}

#[test]
fn otp_zlib_deflate_differential() {
    let count = std::env::var("ARINSAL_ZLIB_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2000);
    let windows = [-15, -9, 9, 15, 25, 31];
    let strategies = ["default", "filtered", "huffman_only", "rle"];
    let mut input = Vec::new();
    for (i, data) in cases(count).into_iter().enumerate() {
        let window = windows[i % windows.len()];
        let dict = if window < 16 && i % 4 == 0 {
            b"dictionary-abcabcabcabc".to_vec()
        } else {
            Vec::new()
        };
        input.push(O::Tuple(vec![
            O::Binary(data),
            O::Int((i % 10) as i64),
            O::Int(window),
            O::Int(1 + (i % 9) as i64),
            atom(strategies[i % 4]),
            O::Binary(dict),
        ]));
    }
    let body = "[begin Z=zlib:open(), ok=zlib:deflateInit(Z,L,deflated,W,M,S), Dsum=case D of <<>> -> none; _ -> zlib:deflateSetDictionary(Z,D) end, Out=iolist_to_binary(zlib:deflate(Z,X,finish)), ok=zlib:deflateEnd(Z), ok=zlib:close(Z), {Dsum,Out} end || {X,L,W,M,S,D} <- Cases]";
    let Some(reference_output) = reference(&O::list(input.clone()), body) else {
        return;
    };
    let O::List {
        elems: expected, ..
    } = &reference_output
    else {
        panic!("not list")
    };
    for (i, (case, reference)) in input.iter().zip(expected).enumerate() {
        let O::Tuple(fields) = case else {
            unreachable!()
        };
        let O::Binary(data) = &fields[0] else {
            unreachable!()
        };
        let O::Binary(dict) = &fields[5] else {
            unreachable!()
        };
        let O::Atom(strategy) = &fields[4] else {
            unreachable!()
        };
        let strategy = match strategy.as_str() {
            "default" => 0,
            "filtered" => 1,
            "huffman_only" => 2,
            "rle" => 3,
            _ => unreachable!(),
        };
        let actual = run_deflate(
            data,
            (i % 10) as i64,
            number(&fields[2]),
            1 + (i % 9) as i64,
            strategy,
            dict,
        );
        assert_eq!(
            &O::Tuple(vec![actual.0, O::Binary(actual.1)]),
            reference,
            "zlib case {i}"
        );
        let O::Tuple(parts) = reference else {
            unreachable!()
        };
        let O::Binary(ref_compressed) = &parts[1] else {
            unreachable!()
        };
        assert_eq!(
            run_inflate(ref_compressed, number(&fields[2]), dict),
            *data,
            "inflate case {i}"
        );
    }
}

#[test]
fn state_and_error_behavior() {
    let mut heap = common::process_heap(1 << 16);
    let h = call_on(&mut heap, "open_nif", &[]);
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "inflate_nif",
            &[h.clone(), O::Int(8192), O::Int(16384), O::Int(0)],
            None
        )),
        atom("not_initialized")
    );
    assert_eq!(
        call_on(
            &mut heap,
            "deflateInit_nif",
            &[
                h.clone(),
                O::Int(6),
                O::Int(8),
                O::Int(15),
                O::Int(8),
                O::Int(0)
            ]
        ),
        atom("ok")
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "deflateInit_nif",
            &[
                h.clone(),
                O::Int(6),
                O::Int(8),
                O::Int(15),
                O::Int(8),
                O::Int(0)
            ],
            None
        )),
        atom("already_initialized")
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "inflate_nif",
            &[h.clone(), O::Int(8192), O::Int(16384), O::Int(0)],
            None
        )),
        atom("not_initialized")
    );
    assert_eq!(
        call_on(&mut heap, "deflateEnd_nif", std::slice::from_ref(&h)),
        atom("ok")
    );
    assert_eq!(
        call_on(
            &mut heap,
            "inflateInit_nif",
            &[h.clone(), O::Int(15), O::Int(2)]
        ),
        atom("ok")
    );
    assert_eq!(
        call_on(
            &mut heap,
            "enqueue_nif",
            &[h.clone(), O::list(vec![O::Binary(vec![1, 2, 3, 4, 5])])]
        ),
        atom("ok")
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "inflate_nif",
            &[h.clone(), O::Int(8192), O::Int(16384), O::Int(0)],
            None
        )),
        atom("data_error")
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "inflateEnd_nif",
            std::slice::from_ref(&h),
            None
        )),
        atom("data_error")
    );
    assert_eq!(
        call_on(&mut heap, "close_nif", std::slice::from_ref(&h)),
        atom("ok")
    );
    assert_eq!(
        error_reason(common::call_owned_as(&mut heap, "close_nif", &[h], None)),
        atom("not_initialized")
    );
}

#[test]
fn otp_error_reasons() {
    let body = "[(fun() -> Z=zlib:open(), R=try zlib:inflate(Z, <<1>>) of _ -> none catch error:E -> E end, zlib:close(Z), R end)(), (fun() -> Z=zlib:open(), zlib:deflateInit(Z), R=try zlib:inflate(Z, <<1>>) of _ -> none catch error:E -> E end, try zlib:deflateEnd(Z) catch _:_ -> ok end, zlib:close(Z), R end)(), (fun() -> Z=zlib:open(), zlib:inflateInit(Z), R=try zlib:inflate(Z, <<1,2,3,4,5>>) of _ -> none catch error:E -> E end, try zlib:inflateEnd(Z) catch _:_ -> ok end, zlib:close(Z), R end)()]";
    let Some(expected) = reference(&O::Nil, body) else {
        return;
    };
    let O::List { elems, .. } = &expected else {
        panic!("not list")
    };
    let mut heap = common::process_heap(1 << 16);
    let h = call_on(&mut heap, "open_nif", &[]);
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "enqueue_nif",
            &[h.clone(), O::list(vec![O::Binary(vec![1])])],
            None
        )),
        elems[0]
    );
    assert_eq!(
        call_on(
            &mut heap,
            "deflateInit_nif",
            &[
                h.clone(),
                O::Int(6),
                O::Int(8),
                O::Int(15),
                O::Int(8),
                O::Int(0)
            ]
        ),
        atom("ok")
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "inflate_nif",
            &[h.clone(), O::Int(8192), O::Int(16384), O::Int(0)],
            None
        )),
        elems[1]
    );
    assert_eq!(
        call_on(&mut heap, "deflateEnd_nif", std::slice::from_ref(&h)),
        atom("ok")
    );
    assert_eq!(
        call_on(
            &mut heap,
            "inflateInit_nif",
            &[h.clone(), O::Int(15), O::Int(2)]
        ),
        atom("ok")
    );
    assert_eq!(
        call_on(
            &mut heap,
            "enqueue_nif",
            &[h.clone(), O::list(vec![O::Binary(vec![1, 2, 3, 4, 5])])]
        ),
        atom("ok")
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "inflate_nif",
            &[h, O::Int(8192), O::Int(16384), O::Int(0)],
            None
        )),
        elems[2]
    );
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
    let mut heap = common::process_heap(1 << 16);
    let h = common::call_owned_as(&mut heap, "open_nif", &[], Some(p1.clone())).unwrap();
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "close_nif",
            std::slice::from_ref(&h),
            Some(p2.clone())
        )),
        atom("not_on_controlling_process")
    );
    assert_eq!(
        common::call_owned_as(
            &mut heap,
            "set_controller_nif",
            &[h.clone(), p2.clone()],
            Some(p1.clone())
        )
        .unwrap(),
        atom("ok")
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "close_nif",
            std::slice::from_ref(&h),
            Some(p1.clone())
        )),
        atom("not_on_controlling_process")
    );
    assert_eq!(
        common::call_owned_as(&mut heap, "close_nif", &[h], Some(p2)).unwrap(),
        atom("ok")
    );
}

#[test]
fn otp_inflate_chunk_protocol() {
    let input = cases(100).into_iter().map(O::Binary).collect::<Vec<_>>();
    let body = "begin P=self(), T=spawn(fun F() -> receive {barrier,N} -> P!{barrier,N}, F(); M -> P!{trace,M}, F() end end), G=fun G(Acc,N) -> receive {barrier,N} -> lists:reverse(Acc); {trace,{trace,_,return_from,{zlib,inflate_nif,4},R}} -> G([R|Acc],N); {trace,_} -> G(Acc,N) end end, erlang:trace_pattern({zlib,inflate_nif,4}, [{'_',[],[{return_trace}]}],[local]), erlang:trace(self(),true,[call,{tracer,T}]), [begin Compressed=zlib:compress(X), Z=zlib:open(), zlib:inflateInit(Z), _=zlib:inflate(Z,Compressed), zlib:inflateEnd(Z), zlib:close(Z), Ref=erlang:trace_delivered(self()), receive {trace_delivered,_,Ref} -> ok end, T!{barrier,I}, {Compressed,G([],I)} end || {X,I} <- lists:zip(Cases,lists:seq(1,length(Cases)))] end";
    let Some(reference_output) = reference(&O::list(input), body) else {
        return;
    };
    let O::List {
        elems: expected, ..
    } = &reference_output
    else {
        panic!("not list")
    };
    for (i, case) in expected.iter().enumerate() {
        let O::Tuple(parts) = case else {
            panic!("not tuple")
        };
        let O::Binary(compressed) = &parts[0] else {
            panic!("not binary")
        };
        let trace: &[O] = match &parts[1] {
            O::List { elems, .. } => elems,
            O::Nil => &[],
            _ => panic!("not trace list"),
        };
        let mut heap = common::process_heap(1 << 20);
        let h = call_on(&mut heap, "open_nif", &[]);
        assert_eq!(
            call_on(
                &mut heap,
                "inflateInit_nif",
                &[h.clone(), O::Int(15), O::Int(2)]
            ),
            atom("ok")
        );
        assert_eq!(
            call_on(
                &mut heap,
                "enqueue_nif",
                &[h.clone(), O::list(vec![O::Binary(compressed.clone())])]
            ),
            atom("ok")
        );
        let mut actual = Vec::new();
        loop {
            let result = call_on(
                &mut heap,
                "inflate_nif",
                &[h.clone(), O::Int(8192), O::Int(16384), O::Int(0)],
            );
            let O::Tuple(fields) = &result else {
                panic!("not tuple")
            };
            let done = fields[0] == atom("finished");
            actual.push(result);
            if done {
                break;
            }
        }
        assert_eq!(&actual, trace, "chunk protocol case {i}");
        assert_eq!(
            call_on(&mut heap, "inflateEnd_nif", std::slice::from_ref(&h)),
            atom("ok")
        );
        assert_eq!(call_on(&mut heap, "close_nif", &[h]), atom("ok"));
    }
}

#[test]
fn direct_nif_chunk_size_edges() {
    let mut heap = common::process_heap(1 << 16);
    let h = call_on(&mut heap, "open_nif", &[]);
    assert_eq!(
        call_on(
            &mut heap,
            "deflateInit_nif",
            &[
                h.clone(),
                O::Int(6),
                O::Int(8),
                O::Int(15),
                O::Int(8),
                O::Int(0)
            ]
        ),
        atom("ok")
    );
    assert_eq!(
        call_on(
            &mut heap,
            "deflate_nif",
            &[h.clone(), O::Int(0), O::Int(0), O::Int(0)]
        ),
        O::Tuple(vec![atom("continue"), O::Nil])
    );
    assert_eq!(
        call_on(
            &mut heap,
            "deflate_nif",
            &[h.clone(), O::Int(1), O::Int(-1), O::Int(0)]
        ),
        atom("mem_error")
    );
    assert_eq!(
        call_on(
            &mut heap,
            "enqueue_nif",
            &[h.clone(), O::list(vec![O::Binary(vec![1])])],
        ),
        atom("ok")
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "deflate_nif",
            &[h.clone(), O::Int(0), O::Int(8192), O::Int(0)],
            None
        )),
        atom("data_error")
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "deflateEnd_nif",
            std::slice::from_ref(&h),
            None
        )),
        atom("data_error")
    );
    assert_eq!(call_on(&mut heap, "close_nif", &[h]), atom("ok"));
}

#[test]
fn stash_and_enqueue_continue() {
    let mut heap = common::process_heap(1 << 16);
    let h = call_on(&mut heap, "open_nif", &[]);
    assert_eq!(
        call_on(
            &mut heap,
            "deflateInit_nif",
            &[
                h.clone(),
                O::Int(6),
                O::Int(8),
                O::Int(15),
                O::Int(8),
                O::Int(0)
            ]
        ),
        atom("ok")
    );
    assert_eq!(
        call_on(&mut heap, "getStash_nif", std::slice::from_ref(&h)),
        atom("empty")
    );
    assert_eq!(
        call_on(&mut heap, "setStash_nif", &[h.clone(), atom("kept")]),
        atom("ok")
    );
    assert_eq!(
        call_on(&mut heap, "getStash_nif", std::slice::from_ref(&h)),
        O::Tuple(vec![atom("ok"), atom("kept")])
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "setStash_nif",
            &[h.clone(), atom("again")],
            None
        )),
        atom("error")
    );
    assert_eq!(
        call_on(&mut heap, "clearStash_nif", std::slice::from_ref(&h)),
        atom("ok")
    );
    assert_eq!(
        error_reason(common::call_owned_as(
            &mut heap,
            "clearStash_nif",
            std::slice::from_ref(&h),
            None
        )),
        atom("error")
    );
    let many = (0..300)
        .map(|i| O::Binary(vec![i as u8]))
        .collect::<Vec<_>>();
    let queued = call_on(&mut heap, "enqueue_nif", &[h.clone(), O::list(many)]);
    let O::Tuple(ref parts) = queued else {
        panic!("enqueue of 300 binaries must continue: {queued:?}")
    };
    assert_eq!(parts[0], atom("continue"));
    assert_eq!(call_on(&mut heap, "close_nif", &[h]), atom("ok"));
}

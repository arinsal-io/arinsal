//! Differential tests for the statically linked `prim_buffer` NIF.
// Port of erts/emulator/nifs/common/prim_buffer_nif.c, OTP-29.1.1.

use std::sync::OnceLock;

use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm as O;
use arinsal_nif::NifLibrary;
use arinsal_term::{ProcessHeap, Term, from_owned, to_owned};

use super::prim_buffer_nif_init;

fn atom(value: &str) -> O {
    O::atom(value)
}

fn library() -> &'static NifLibrary {
    arinsal_vm::ensure_nif_exports();
    static LIBRARY: OnceLock<NifLibrary> = OnceLock::new();
    LIBRARY.get_or_init(|| {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let image = arinsal_nif::static_nif_image(prim_buffer_nif_init(), "prim_buffer").unwrap();
        let library = image.commit(Term::NIL).unwrap();
        library.commit_standalone_types();
        library
    })
}

fn call_terms(heap: &mut ProcessHeap, name: &str, args: &[Term]) -> Result<Term, O> {
    let function = library()
        .lookup(name, args.len())
        .unwrap_or_else(|| panic!("prim_buffer:{name}/{}", args.len()));
    let result = function.call(heap, args);
    if result.is_non_value() {
        Err(to_owned(arinsal_term::raw::term_from_bits(heap.abi.exc.fvalue)).unwrap())
    } else {
        Ok(result)
    }
}

fn call_on_buffer(heap: &mut ProcessHeap, name: &str, buffer: Term, args: &[O]) -> Result<O, O> {
    let mut terms = Vec::with_capacity(args.len() + 1);
    terms.push(buffer);
    terms.extend(args.iter().map(|arg| from_owned(arg, &mut *heap).unwrap()));
    call_terms(heap, name, &terms).map(|term| to_owned(term).unwrap())
}

fn local_read_iovec(heap: &mut ProcessHeap, buffer: Term, size: i64) -> Result<O, O> {
    if size <= 64 {
        return call_on_buffer(heap, "copying_read", buffer, &[O::Int(size)])
            .map(|binary| O::list(vec![binary]));
    }
    let head = call_on_buffer(heap, "peek_head", buffer, &[])?;
    let O::Binary(bytes) = &head else {
        unreachable!()
    };
    let head_size = bytes.len() as i64;
    if head_size - size > 512 && size <= 512 {
        return call_on_buffer(heap, "copying_read", buffer, &[O::Int(size)])
            .map(|binary| O::list(vec![binary]));
    }
    if head_size > size {
        call_on_buffer(heap, "skip", buffer, &[O::Int(size)])?;
        return Ok(O::list(vec![O::Binary(bytes[..size as usize].to_vec())]));
    }
    if head_size == size {
        call_on_buffer(heap, "skip", buffer, &[O::Int(size)])?;
        return Ok(O::list(vec![O::Binary(bytes.clone())]));
    }
    call_on_buffer(heap, "skip", buffer, &[O::Int(head_size)])?;
    let rest = local_read_iovec(heap, buffer, size - head_size)?;
    let O::List { elems, tail } = &rest else {
        unreachable!()
    };
    let mut result = vec![O::Binary(bytes.clone())];
    result.extend(elems.iter().cloned());
    if **tail != O::Nil {
        return Ok(O::List {
            elems: result,
            tail: tail.clone(),
        });
    }
    Ok(O::list(result))
}

fn local_read(heap: &mut ProcessHeap, buffer: Term, size: i64) -> Result<O, O> {
    if size <= 64 {
        call_on_buffer(heap, "copying_read", buffer, &[O::Int(size)])
    } else {
        let value = local_read_iovec(heap, buffer, size)?;
        let O::List { elems, .. } = &value else {
            unreachable!()
        };
        let mut bytes = Vec::new();
        for elem in elems {
            let O::Binary(part) = elem else {
                unreachable!()
            };
            bytes.extend_from_slice(part);
        }
        Ok(O::Binary(bytes))
    }
}

fn normalized(result: Result<O, O>) -> O {
    match result {
        Ok(value) => value,
        Err(reason) => O::Tuple(vec![atom("exception"), atom("error"), reason]),
    }
}

#[derive(Clone, Debug)]
enum Action {
    Nif(&'static str, Vec<O>),
    Read(&'static str, i64),
}

fn action_call(action: &Action, heap: &mut ProcessHeap, buffer: Term) -> Result<O, O> {
    match action {
        Action::Nif("size", _) => call_on_buffer(heap, "size", buffer, &[]),
        Action::Nif("write", args) => call_on_buffer(heap, "write", buffer, &args[1..]),
        Action::Nif("skip", args) => call_on_buffer(heap, "skip", buffer, &args[1..]),
        Action::Nif("find_byte_index", args) => {
            call_on_buffer(heap, "find_byte_index", buffer, &args[1..])
        }
        Action::Nif("try_lock", _) => call_on_buffer(heap, "try_lock", buffer, &[]),
        Action::Nif("unlock", _) => call_on_buffer(heap, "unlock", buffer, &[]),
        Action::Read("read", size) => local_read(heap, buffer, *size),
        Action::Read("read_iovec", size) => local_read_iovec(heap, buffer, *size),
        _ => unreachable!(),
    }
}

fn reference_action(action: &Action) -> O {
    match action {
        Action::Nif(name, args) => O::Tuple(vec![
            atom("nif"),
            atom(name),
            O::list(args.iter().skip(1).cloned().collect()),
        ]),
        Action::Read(name, size) => O::Tuple(vec![atom("read"), atom(name), O::Int(*size)]),
    }
}

fn next(seed: &mut u64) -> u64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *seed
}

#[test]
fn entry_matches_the_otp_static_nif_table() {
    let functions = library().functions();
    let actual = functions
        .iter()
        .map(|(name, arity, _, flags)| (name.as_str(), *arity, *flags))
        .collect::<Vec<_>>();
    similar_asserts::assert_eq!(
        actual,
        [
            ("new", 0, 0),
            ("size", 1, 0),
            ("peek_head", 1, 0),
            ("copying_read", 2, 0),
            ("write", 2, 0),
            ("skip", 2, 0),
            ("find_byte_index", 2, 0),
            ("try_lock", 1, 0),
            ("unlock", 1, 0),
        ]
    );
    assert_eq!(library().module_name(), "prim_buffer");
}

#[test]
fn randomized_sequences_match_otp() {
    library();
    let reference = RefErl::shared().expect("OTP 29.1.1 reference");
    let mut heap = ProcessHeap::with_words(1 << 20);
    let buffer = call_terms(&mut heap, "new", &[]).unwrap();
    let mut seed = 0x6a09_e667_f3bc_c909;
    let mut actions = Vec::with_capacity(3_004);
    actions.push(Action::Nif(
        "write",
        vec![
            O::Nil,
            O::list((0..130).map(|byte| O::Binary(vec![byte as u8])).collect()),
        ],
    ));
    let mut large = vec![0; 1 << 20];
    let last = large.len() - 1;
    large[last] = 0xa5;
    actions.push(Action::Nif(
        "write",
        vec![O::Nil, O::list(vec![O::Binary(large)])],
    ));
    actions.push(Action::Nif("find_byte_index", vec![O::Nil, O::Int(0xa5)]));
    actions.push(Action::Nif("find_byte_index", vec![O::Nil, O::Int(0xa6)]));
    for index in 0..3_000 {
        let choice = next(&mut seed) % 10;
        let action = match choice {
            0 | 1 => {
                let count = (next(&mut seed) % 3) as usize;
                let chunks = (0..count)
                    .map(|_| {
                        let len = (next(&mut seed) % 100) as usize;
                        O::Binary((0..len).map(|_| next(&mut seed) as u8).collect())
                    })
                    .collect();
                Action::Nif("write", vec![O::Nil, O::list(chunks)])
            }
            2 => Action::Nif("size", vec![]),
            3 => Action::Read(
                "read",
                if index % 9 == 0 {
                    -1
                } else {
                    (next(&mut seed) % 180) as i64
                },
            ),
            4 => Action::Read(
                "read_iovec",
                if index % 11 == 0 {
                    -1
                } else {
                    (next(&mut seed) % 180) as i64
                },
            ),
            5 => Action::Nif(
                "skip",
                vec![
                    O::Nil,
                    O::Int(if index % 7 == 0 {
                        -1
                    } else {
                        (next(&mut seed) % 180) as i64
                    }),
                ],
            ),
            6 => Action::Nif(
                "find_byte_index",
                vec![
                    O::Nil,
                    O::Int(if index % 8 == 0 {
                        256
                    } else {
                        (next(&mut seed) % 256) as i64
                    }),
                ],
            ),
            7 => Action::Nif("try_lock", vec![]),
            8 => Action::Nif("unlock", vec![]),
            _ => Action::Nif("size", vec![]),
        };
        actions.push(action);
    }

    let local_results = actions
        .iter()
        .map(|action| normalized(action_call(action, &mut heap, buffer)))
        .collect::<Vec<_>>();

    let source = r#"
-module(nif_buffer_sequence_probe).
-export([run/1]).
run(Actions) -> run(Actions, prim_buffer:new(), []).
run([], _Buffer, Results) -> lists:reverse(Results);
run([Action | Rest], Buffer, Results) ->
    Result = try run_action(Action, Buffer)
             catch Class:Reason -> {exception, Class, Reason}
             end,
    run(Rest, Buffer, [Result | Results]).
run_action({nif, Name, Args}, Buffer) ->
    apply(prim_buffer, Name, [Buffer | Args]);
run_action({read, Name, Size}, Buffer) ->
    apply(prim_buffer, Name, [Buffer, Size]).
"#;
    let beam = reference
        .compile_named("nif_buffer_sequence_probe", source, &[])
        .expect("compile reference sequence probe");
    reference
        .load("nif_buffer_sequence_probe", &beam)
        .expect("load reference sequence probe");
    let reference_actions = O::list(actions.iter().map(reference_action).collect());
    let remote_results =
        match reference.call("nif_buffer_sequence_probe", "run", &[reference_actions]) {
            arinsal_difftest::CallResult::Ok(value) => value,
            other => panic!("reference sequence call: {other:?}"),
        };
    let O::List {
        elems: remote_elems,
        tail,
    } = &remote_results
    else {
        panic!("reference sequence result is not a list: {remote_results:?}");
    };
    assert_eq!(**tail, O::Nil);
    for (index, (expected, actual)) in remote_elems.iter().zip(&local_results).enumerate() {
        if expected != actual {
            panic!(
                "action {index} {:?}: OTP returned {expected:?}, local returned {actual:?}",
                actions[index]
            );
        }
    }
    similar_asserts::assert_eq!(remote_results, O::list(local_results));
}

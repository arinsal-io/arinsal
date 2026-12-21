//! Atom-table and internal term hashes against OTP 29.1.1.
//! `phash2(Term, 1 bsl 32)` is `make_hash2`: the low 32 bits of `atom_hash`.

use arinsal_term::{
    AtomEncoding, AtomError, AtomTable, DEFAULT_ATOM_TABLE_LIMIT, Term, TermBuilder, VecHeap,
    global_atoms, internal_hash,
};
use arinsal_test_child::CommandExt;

fn erl_stdout(expr: &str) -> Option<String> {
    let output = arinsal_test_child::timeout()
        .args(["60", "erl", "-noshell", "-eval", expr])
        .output_polled()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[test]
fn compound_internal_hash_matches_erts_on_stack_markers_and_growth() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let text = erl_stdout(
        "erts_debug:set_internal_state(available_internal_state, true),
         A = {-17}, B = [A | -17],
         Keys = [A, B, [B | A], list_to_tuple(lists:duplicate(40, A)), [1, 2, 3, 4, 5 | A]],
         io:format(\"~w~n\", [[erts_debug:get_internal_state({internal_hash, K}) || K <- Keys]]),
         halt().",
    )
    .expect("OTP must evaluate the compound internal hash fixtures");
    let expected = parse_u64_list(&text).expect("OTP returned a list of internal hashes");

    let mut heap = VecHeap::new();
    let mut terms = TermBuilder::new(&mut heap);
    let negative = Term::make_small(-17);
    let tuple = terms.tuple(&[negative]);
    let improper = terms.cons(tuple, negative);
    let nested = terms.cons(improper, tuple);
    let wide = terms.tuple(&[tuple; 40]);
    let mut bytes = tuple;
    for byte in (1..=5).rev() {
        bytes = terms.cons(Term::make_small(byte), bytes);
    }

    let actual = [tuple, improper, nested, wide, bytes].map(internal_hash);
    similar_asserts::assert_eq!(actual.as_slice(), expected.as_slice());
}

#[test]
fn bitstring_internal_hash_matches_erts_across_alignment_and_chunk_boundaries() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let text = erl_stdout(
        "erts_debug:set_internal_state(available_internal_state, true),
         Data = list_to_binary([(I * 73 + 31) band 255 || I <- lists:seq(0, 255)]),
         Sizes = lists:seq(0, 257) ++ [511, 512, 513, 519, 520, 521, 1025],
         Hashes = [begin
             <<_:Offset, Key:Size/bitstring, _/bitstring>> = Data,
             erts_debug:get_internal_state({internal_hash, {Key, -17}})
         end || Offset <- [0, 3], Size <- Sizes],
         io:format(\"~w~n\", [Hashes]),
         halt().",
    )
    .expect("OTP must evaluate the bitstring internal hash fixtures");
    let expected = parse_u64_list(&text).expect("OTP returned a list of internal hashes");

    let mut heap = VecHeap::new();
    let mut terms = TermBuilder::new(&mut heap);
    let data: Vec<_> = (0_u8..=255)
        .map(|index| index.wrapping_mul(73).wrapping_add(31))
        .collect();
    let binary = terms.binary(&data);
    let mut actual = Vec::new();
    for offset in [0, 3] {
        for size in (0..=257).chain([511, 512, 513, 519, 520, 521, 1025]) {
            let key = terms.sub_binary(binary, offset, size).unwrap();
            actual.push(internal_hash(terms.tuple(&[key, Term::make_small(-17)])));
        }
    }

    similar_asserts::assert_eq!(actual, expected);
}

fn parse_u64_list(text: &str) -> Option<Vec<u64>> {
    let start = text.rfind('[')?;
    let rest = &text[start + 1..];
    let end = rest.find(']')?;
    rest[..end]
        .split(',')
        .map(|part| part.trim().parse().ok())
        .collect()
}

#[test]
fn atom_hash_low_32_matches_make_hash2() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let Some(text) = erl_stdout(
        "Names = [false, true, erlang, '', hello_world_atom,
                  list_to_atom(lists:duplicate(40, $x)),
                  list_to_atom([229, 228, 246]),
                  list_to_atom([16#1F600])],
         io:format(\"~p~n\", [[erlang:phash2(N, 1 bsl 32) || N <- Names]]),
         halt().",
    ) else {
        eprintln!("erl unavailable; skipping atom hash differential");
        return;
    };
    let hashes: Vec<u32> = text
        .trim()
        .trim_matches(['[', ']'])
        .split(',')
        .map(|part| part.trim().parse().expect("hash"))
        .collect();
    let long = "x".repeat(40);
    let names = [
        "false",
        "true",
        "erlang",
        "",
        "hello_world_atom",
        long.as_str(),
        "åäö",
        "😀",
    ];
    similar_asserts::assert_eq!(hashes.len(), names.len());
    let table = global_atoms();
    for (name, hash) in names.into_iter().zip(hashes) {
        let atom = table
            .get(name)
            .unwrap_or_else(|| table.intern(name).unwrap());
        similar_asserts::assert_eq!(table.hash(atom), hash);
    }
}

#[test]
fn latin1_round_trip_and_limits_match_erl() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let Some(text) = erl_stdout(
        "A = list_to_atom([0, 127, 128, 255]),
         Reason = fun(B) -> element(1, element(2, catch binary_to_atom(B, utf8))) end,
         io:format(\"~w ~w ~p ~p ~p~n\", [
             binary_to_list(atom_to_binary(A, utf8)),
             binary_to_list(atom_to_binary(A, latin1)),
             Reason(<<255,255>>),
             Reason(list_to_binary(lists:duplicate(256, $a))),
             Reason(list_to_binary(lists:duplicate(1021, 255)))]),
         halt().",
    ) else {
        eprintln!("erl unavailable; skipping atom encoding differential");
        return;
    };
    let mut parts = text.split_whitespace();
    let utf8 = parts.next().unwrap();
    let latin1 = parts.next().unwrap();
    let bad = parts.next().unwrap();
    let too_long = parts.next().unwrap();
    let too_many_bytes = parts.next().unwrap();

    let table = AtomTable::new(DEFAULT_ATOM_TABLE_LIMIT);
    let atom = table
        .put(&[0, 127, 128, 255], AtomEncoding::Latin1, false)
        .unwrap();
    let stored: Vec<u8> = table.text(atom).bytes().collect();
    similar_asserts::assert_eq!(
        format!("{stored:?}").replace(' ', ""),
        utf8.replace(' ', "")
    );
    similar_asserts::assert_eq!(
        format!("{:?}", table.latin1_bytes(atom).unwrap()).replace(' ', ""),
        latin1.replace(' ', "")
    );
    similar_asserts::assert_eq!(
        table.put(&[255, 255], AtomEncoding::Utf8, false),
        Err(AtomError::BadEncoding)
    );
    similar_asserts::assert_eq!(
        table.put(&vec![b'a'; 256], AtomEncoding::Utf8, false),
        Err(AtomError::TooLong)
    );
    similar_asserts::assert_eq!(
        table.put(&vec![0xff; 1021], AtomEncoding::Utf8, false),
        Err(AtomError::TooLong)
    );
    assert!(bad.contains("badarg"), "{bad}");
    assert!(too_long.contains("system_limit"), "{too_long}");
    assert!(too_many_bytes.contains("system_limit"), "{too_many_bytes}");
}

#[test]
fn static_and_erl_init_atom_indices_match_erl_boot() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let table = AtomTable::new(DEFAULT_ATOM_TABLE_LIMIT);
    arinsal_term::intern_erl_init_atoms_into(&table).unwrap();
    let flavor = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let names = [
        "false",
        "true",
        "_",
        "erts_beamasm",
        "unix",
        flavor,
        "select_delete_trap",
        "spawn_forker",
        "tcp_inet",
        "md5_trap",
        "process_max",
        "TRACE",
        "prim_tty",
        "sleep",
    ];
    let quoted: Vec<String> = names
        .iter()
        .map(|name| format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    let expr = format!(
        "erts_debug:set_internal_state(available_internal_state,true),\
         Names=[{}],\
         io:format(\"~p~n\", [[erts_debug:get_internal_state({{internal_hash,list_to_atom(N)}}) || N <- Names]]),\
         halt().",
        quoted.join(",")
    );
    let Some(text) = erl_stdout(&expr) else {
        eprintln!("erl unavailable; skipping atom index differential");
        return;
    };
    let Some(hashes) = parse_u64_list(&text) else {
        panic!("erts internal_hash list not in stdout: {text:?}");
    };
    similar_asserts::assert_eq!(hashes.len(), names.len());
    for (name, hash) in names.into_iter().zip(hashes) {
        let atom = table
            .get(name)
            .unwrap_or_else(|| table.intern(name).unwrap());
        similar_asserts::assert_eq!(internal_hash(Term::atom(atom)), hash);
    }
}

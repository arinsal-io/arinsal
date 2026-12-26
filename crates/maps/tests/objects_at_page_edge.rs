//! Equality and order read no word outside the two objects, whatever the other object is.
//!
//! Objects of every kind are laid against the end, then the start, of a page between two that
//! cannot be read, and each is compared with each. erl gives the terms and the expected answers.

use arinsal_etf::decode;
use arinsal_term::raw::{Cons, copy_boxed_object_words, term_from_bits};
use arinsal_term::{
    Term, TermBuilder, TermKind, VecHeap, cmp, cmp_exact, copy_term, exact_eq, from_owned,
    key_position, loose_eq,
};
use arinsal_test_child::CommandExt;
use arinsal_vm::nif_test_support::start_nif_test_scheduler;
use std::process::Command;

mod common;
use common::guarded_page;

/// One line for each term: its external form, then for every term `=:=`, `==` and the order.
const TERMS: &str = r#"
    B = fun(L) -> binary_to_term(iolist_to_binary([131 | L])) end,
    N = [119, 3, "a@h"],
    Fun = fun(Arity, Uniq, Env) ->
        Body = [Arity, <<Uniq:128, 1:32, (length(Env)):32>>, 119, 1, "m", 97, 1, 97, 5, 88, N, <<1:32, 0:32, 1:32>>, [[97, X] || X <- Env]],
        B([112, <<(iolist_size(Body) + 4):32>>, Body]) end,
    Big = maps:from_list([{I, I} || I <- lists:seq(1, 300)]),
    Ts = [[1 | 2], [1 | 3], [2 | 2], [1], {}, {1}, {2}, {a}, {1, 2}, {1, 3}, {2, 2}, {1, 2, 3}, {1, 5, 3}, {[], a, b, c},
        0.0, -0.0, 1.0, 1.5, 1 bsl 60, -(1 bsl 60), 1 bsl 64, -(1 bsl 64), (1 bsl 64) + 1, 1 bsl 128, (1 bsl 128) + 1,
        <<>>, <<0>>, <<1>>, <<1:1>>, <<0:1>>, <<"1234567">>, <<"1234567", 1:1>>, <<"12345678">>, <<"12345678", 1:1>>, <<"123456789">>, <<"123456780">>,
        <<"12345670">>, <<"1234567812345678">>, <<"1234567812345670">>, <<"12345678123456781">>, <<"12345678123456701">>, <<"12345678123456782">>, <<1:63>>, <<1:65>>, <<0:65>>, <<1:127>>, <<1:129>>,
        binary:copy(<<7>>, 16), binary:copy(<<7>>, 64), binary:copy(<<7>>, 65), binary:copy(<<7>>, 100), <<(binary:copy(<<7>>, 100))/binary, 1:3>>,
        #{}, #{a => 1}, #{a => 2}, #{b => 1}, #{a => 1, b => 2}, #{1.5 => 1}, Big, Big#{7 := 8}, Big#{0 => 0}]
        ++ [Fun(A, U, E) || A <- [0, 1], U <- [1, 2], E <- [[], [1], [2], [1, 2]]]
        ++ [fun lists:append/1, fun lists:append/2]
        ++ [B([88, N, <<I:32, 0:32, C:32>>]) || I <- [1, 2], C <- [1, 2]]
        ++ [B([120, N, <<I:64, C:32>>]) || I <- [1, 2], C <- [1, 2]]
        ++ [B([90, <<(length(W)):16>>, N, <<1:32>>, [<<X:32>> || X <- W]]) || W <- [[1], [1, 2], [1, 2, 3], [1, 2, 4], [1, 2, 3, 0], [1, 2, 3, 0, 0], [1, 2, 3, 4, 5]]],
    S = fun(true) -> $1; (false) -> $0 end,
    [io:format("~s ~s~n", [binary:encode_hex(term_to_binary(T)),
        [[S(T =:= U), S(T == U), if T < U -> $<; T > U -> $>; true -> $= end] || U <- Ts]]) || T <- Ts],
    halt()."#;

fn bytes_of(hex: &str) -> Vec<u8> {
    let digit = |byte: u8| (byte as char).to_digit(16).unwrap() as u8;
    let pairs = hex.as_bytes().as_chunks::<2>().0;
    pairs
        .iter()
        .map(|p| digit(p[0]) << 4 | digit(p[1]))
        .collect()
}

/// The words of the outermost object alone.
fn object_words(term: Term, words: &[u64]) -> usize {
    match term.classify() {
        TermKind::List => 2,
        // A small map: header, size, keys and values. A large one: header, size and children.
        TermKind::Map if words[0] == 0x12c => 3 + usize::try_from(words[1]).unwrap(),
        TermKind::Map => 2 + 16,
        TermKind::Fun => 2 + (words[0] >> 16 & 255) as usize,
        _ => 1 + (words[0] >> 6) as usize,
    }
}

#[derive(Clone, Copy, Debug)]
enum Edge {
    End,
    Start,
}

/// Moves the outermost object of the term, whose words these are, to an edge of the page. The bits
/// behind a bitstring in its last word are not part of it, and are set.
fn lay(term: Term, words: &[u64], page: &mut [u64], edge: Edge) -> Term {
    page.fill(0x102);
    let at = match edge {
        Edge::End => page.len() - words.len(),
        Edge::Start => 0,
    };
    page[at..at + words.len()].copy_from_slice(words);
    if words[0] & 63 == HEAP_BITS && !words[1].is_multiple_of(64) {
        let unused = u64::MAX >> (words[1] % 64);
        let last = at + 1 + usize::try_from(words[1].div_ceil(64)).unwrap();
        page[last] |= (unused & (0x5555_5555_5555_5555 << (at % 2))).to_be();
    }
    term_from_bits(page[at..].as_ptr() as u64 | term.tagged_word() & 3)
}

/// The header of a bitstring that is an object of its own (erl_term.h, `HEAP_BITS_SUBTAG`).
const HEAP_BITS: u64 = 0x20;

/// The same bitstring as `erts_shrink_binary_term` leaves one that was made for `more` words more
/// and then cut: the size is that of the bits, the header still that of the longer object. The
/// words behind the bits belong to the object and tell nothing.
// erts/emulator/beam/erl_bits.c (erts_shrink_binary_term), OTP-29.1.1.
fn cut_from_longer(words: &[u64], more: usize) -> Vec<u64> {
    let mut cut = words.to_vec();
    cut[0] += (more as u64) << 6;
    cut.extend((0..more).map(|index| 0x0bad_f00d_dead_beef ^ index as u64));
    cut
}

#[test]
fn comparisons_stay_inside_of_both_objects() {
    let Ok(output) = Command::new("erl")
        .args(["-noshell", "-eval", TERMS])
        .output_polled()
    else {
        eprintln!("skipped: erl is not available");
        return;
    };
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{stdout}");
    start_nif_test_scheduler();

    let mut heap = VecHeap::new();
    // The objects, each with the line of its term, and the answers of each line.
    let (mut terms, mut rows) = (Vec::new(), Vec::new());
    for line in stdout.lines() {
        let (bytes, answers) = line.split_once(' ').unwrap();
        let term = from_owned(&decode(&bytes_of(bytes)).unwrap(), &mut heap).unwrap();
        let copy = copy_term(term, &mut heap);
        let mut words = Vec::new();
        if let Some(cell) = Cons::list_val(copy) {
            words.extend([cell.pair().0.tagged_word(), cell.pair().1.tagged_word()]);
        } else {
            copy_boxed_object_words(copy, &mut words);
        }
        // The empty tuple and the empty map are literals of the runtime, and have no size.
        match copy.classify() {
            TermKind::Tuple if words.is_empty() => words.push(0),
            TermKind::Map if words.is_empty() => {
                let keys = TermBuilder::new(&mut heap).tuple(&[]);
                words.extend([0x12c, 0, keys.tagged_word()]);
            }
            _ => {}
        }
        words.truncate(object_words(copy, &words));
        // The line of the term, for its answers.
        let line = rows.len();
        rows.push(answers.as_bytes().as_chunks::<3>().0);
        if words[0] & 63 == HEAP_BITS && Cons::list_val(copy).is_none() {
            for more in [1, 2] {
                terms.push((copy, cut_from_longer(&words, more), line));
            }
        }
        terms.push((copy, words, line));
    }
    assert!(rows.len() > 90 && terms.len() > rows.len() + 40);

    let (left, right) = (guarded_page(), guarded_page());
    for (a, a_words, a_line) in &terms {
        for (b, b_words, b_line) in &terms {
            let answer = rows[*a_line][*b_line];
            for (a_edge, b_edge) in [
                (Edge::End, Edge::End),
                (Edge::Start, Edge::End),
                (Edge::End, Edge::Start),
                (Edge::Start, Edge::Start),
            ] {
                let a = lay(*a, a_words, left, a_edge);
                let b = lay(*b, b_words, right, b_edge);
                let equal = answer[0] == b'1';
                let what = format!("{a_words:x?} {a_edge:?}, {b_words:x?} {b_edge:?}");
                assert_eq!(exact_eq(a, b), equal, "=:= {what}");
                let position = |keys: &[Term]| key_position(keys, a);
                assert_eq!(position(&[b]), equal.then_some(0), "only key {what}");
                let last = position(&[Term::NIL, b]);
                assert_eq!(last, equal.then_some(1), "key {what}");
                assert_eq!(loose_eq(a, b), answer[1] == b'1', "== {what}");
                let order = b"<=>"[(cmp(a, b).signum() + 1) as usize];
                assert_eq!(order as char, answer[2] as char, "order {what}");
                assert!(!equal || cmp_exact(a, b) == 0, "exact order {what}");
            }
        }
    }
}

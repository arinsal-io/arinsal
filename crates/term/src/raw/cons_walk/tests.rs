//! The walk against a cell-by-cell one, over lists whose cells lie at any distance.

use super::*;
use similar_asserts::assert_eq;

/// Cells at the word offsets `places`, the heads 0, 1, 2..., and the final tail `end`.
fn list(places: &[usize], end: Term) -> (Vec<u64>, Term) {
    let mut words = vec![0; places.iter().max().map_or(0, |&at| at + 2)];
    let base = words.as_ptr() as u64;
    let link = |i: usize| {
        places
            .get(i)
            .map_or(end.0, |&at| (base + 8 * at as u64) | 1)
    };
    for (i, &at) in places.iter().enumerate() {
        words[at] = (i as u64) << 4 | 0xf;
        words[at + 1] = link(i + 1);
    }
    let first = Term(link(0));
    (words, first)
}

/// What a walk does: the heads visited, how it ended, the term it ended at, the budget left.
type Trace = (Vec<u64>, &'static str, u64, usize);

fn reference(mut list: Term, mut left: usize, wanted: u64) -> Trace {
    let mut heads = Vec::new();
    loop {
        let Some(cell) = Cons::list_val(list) else {
            return (heads, "tail", list.0, left);
        };
        if left == 0 {
            return (heads, "paused", list.0, left);
        }
        left -= 1;
        let head = cell.head().0 >> 4;
        heads.push(head);
        if head == wanted {
            return (heads, "found", head, left);
        }
        list = cell.tail();
    }
}

fn walked(list: Term, budget: usize, wanted: u64) -> Trace {
    let mut heads = Vec::new();
    let (walked, left) = walk_cells(list, budget, |head| {
        let head = head.0 >> 4;
        heads.push(head);
        (head == wanted).then_some(head)
    });
    let (how, at) = match walked {
        Walked::Found(head) => ("found", head),
        Walked::Tail(tail) => ("tail", tail.0),
        Walked::Paused(cell) => ("paused", cell.0),
    };
    (heads, how, at, left)
}

fn check(places: &[usize]) {
    let cells = places.len();
    for end in [Term::NIL, Term::small(7).unwrap()] {
        let (_words, first) = list(places, end);
        for at in 0..=cells + 1 {
            assert_eq!(walked(first, at, u64::MAX), reference(first, at, u64::MAX));
            assert_eq!(
                walked(first, cells + 1, at as u64),
                reference(first, cells + 1, at as u64)
            );
        }
    }
}

#[test]
fn even_distances() {
    for cells in 0..40 {
        for step in [2, 3, 5, 9] {
            let up: Vec<usize> = (0..cells).map(|i| i * step).collect();
            let down: Vec<usize> = up.iter().rev().copied().collect();
            check(&up);
            check(&down);
        }
    }
}

#[test]
fn a_change_at_every_cell() {
    for change in 1..60 {
        let ahead = (0..60).map(|i| if i < change { 2 * i } else { 2 * i + 3 });
        check(&ahead.collect::<Vec<_>>());
        let back = (0..60).map(|i| if i < change { 200 + 2 * i } else { 2 * i });
        check(&back.collect::<Vec<_>>());
    }
}

#[test]
fn distances_that_keep_changing() {
    let mut random = 1u64;
    for round in 0..60 {
        let mut at = 0;
        let mut places: Vec<usize> = (0..150)
            .map(|_| {
                random = random
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                at += 2 + usize::from((random >> 40) % 8 < round % 9);
                at
            })
            .collect();
        if round % 3 == 0 {
            for i in (1..places.len()).rev() {
                random = random
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                places.swap(i, (random >> 33) as usize % (i + 1));
            }
        }
        check(&places);
    }
}

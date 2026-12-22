//! Every block implementation against a cell-by-cell walk, over lists that ascend, descend, mix
//! and jump, lie partly outside the heap areas, and break at every position of a block.

use super::*;
use similar_asserts::assert_eq;

const NIL: u64 = 0x3b;
const BAD: u64 = 0x100f;

struct List {
    words: Vec<u64>,
    /// Cell index of each list position.
    order: Vec<usize>,
}

impl List {
    fn new(order: Vec<usize>, end: u64) -> Self {
        let cells = order.iter().max().map_or(0, |&m| m + 1);
        let mut words = vec![0; 2 * cells + 2];
        let base = words.as_ptr() as u64;
        for (i, &cell) in order.iter().enumerate() {
            words[2 * cell] = ((i as u64 * 7 + 3) & 255) << 4 | 0xf;
            words[2 * cell + 1] = order.get(i + 1).map_or(end, |&n| base + 16 * n as u64 + 1);
        }
        Self { words, order }
    }

    fn term(&self, position: usize) -> u64 {
        self.words.as_ptr() as u64 + 16 * self.order[position] as u64 + 1
    }

    fn areas(&self, from: usize, to: usize) -> CellAreas {
        let base = self.words.as_ptr() as u64;
        CellAreas {
            young: (base + 16 * from as u64, base + 16 * to as u64),
            old: (0, 0),
            fragment: (0, 0),
        }
    }
}

/// The run a cell-by-cell walk takes: heads and the first list term left.
fn reference<const KIND: u8>(mut list: u64, mut room: usize) -> (Vec<u64>, u64) {
    let mut heads = Vec::new();
    while list & 2 == 0 && room != 0 {
        let head = word(list - 1);
        if byte_heads(KIND) && head & !0xff0 != 0xf {
            break;
        }
        heads.push(head);
        list = word(list + 7);
        room -= 1;
    }
    (heads, list)
}

fn check_kind<const KIND: u8>(list: &List, areas: &CellAreas, room: usize) {
    let (heads, left) = reference::<KIND>(list.term(1), room);
    let mut out = vec![0u64; 2 * room + 2];
    let mut run = Run {
        list: list.term(1),
        out: out.as_mut_ptr().wrapping_add(2).cast(),
        room,
        ticks: usize::MAX,
    };
    // SAFETY: `list` is a well-formed list inside `list.words`, and `out` holds `room` cells.
    unsafe { drive::<KIND>(areas, &mut run) };
    assert_eq!((room - run.room, run.list), (heads.len(), left));
    assert!(usize::MAX - run.ticks <= heads.len());
    let first = out.as_ptr() as u64 + 16;
    if KIND == STORE_BYTES {
        let bytes = heads
            .iter()
            .map(|h| (h >> 4 & 0xff) as u8)
            .collect::<Vec<_>>();
        let stored = out[2..].iter().flat_map(|w| w.to_le_bytes());
        assert_eq!(stored.take(bytes.len()).collect::<Vec<_>>(), bytes);
    }
    if KIND == REVERSE {
        for (i, head) in heads.iter().enumerate() {
            assert_eq!(out[2 * i + 2], *head);
            assert_eq!(out[2 * i + 3], first + 16 * i as u64 - 15);
        }
    }
}

fn check(list: &List, areas: &CellAreas) {
    let cells = list.order.len() - 1;
    for room in [0, 1, 7, 8, 9, cells / 2, cells, cells + 20] {
        check_kind::<COUNT_BYTES>(list, areas, room);
        check_kind::<STORE_BYTES>(list, areas, room);
        check_kind::<COUNT_CELLS>(list, areas, room);
        check_kind::<REVERSE>(list, areas, room);
    }
}

fn has_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    let has = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let has = false;
    has
}

/// One block at `base`: its verdict and the output it wrote, links made relative.
fn block_of<const KIND: u8, const ASC: bool>(base: u64, portable: bool) -> Option<Vec<u64>> {
    let mut out = [0u64; 18];
    let to = out.as_mut_ptr().wrapping_add(2).cast();
    let good = if portable || !has_avx2() {
        // SAFETY: the test passes a block inside its list and `to` addresses eight cells.
        unsafe { Portable::block::<KIND, ASC>(base, to) }
    } else {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: as above, and AVX2 is present.
        unsafe {
            Avx2::block::<KIND, ASC>(base, to)
        }
        #[cfg(not(target_arch = "x86_64"))]
        unreachable!()
    };
    if KIND == REVERSE {
        let start = to as u64;
        out.iter_mut()
            .skip(3)
            .step_by(2)
            .for_each(|w| *w = w.wrapping_sub(start));
    }
    good.then(|| out[2..].to_vec())
}

fn same_blocks<const ASC: bool>(list: &List) {
    let base = block_base::<ASC>(list.term(0));
    macro_rules! same {
        ($($kind:expr),+) => {$(
            assert_eq!(
                block_of::<{ $kind }, ASC>(base, false),
                block_of::<{ $kind }, ASC>(base, true)
            );
        )+};
    }
    same!(COUNT_BYTES, STORE_BYTES, COUNT_CELLS, REVERSE);
    for portable in [false, true] {
        assert_eq!(
            moved::<ASC>(list, portable),
            moved_singly(list),
            "{portable}"
        );
    }
}

/// Sources after the move and the moved cells, addresses made relative; `None` if unmoved.
type Moved = Option<(Vec<u64>, Vec<u64>)>;

fn relative(list: &List, words: &[u64], to: &[u64]) -> (Vec<u64>, Vec<u64>) {
    let (from, start) = (list.words.as_ptr() as u64, to.as_ptr() as u64);
    let map = |&w: &u64| match w {
        w if (start..=start + 129).contains(&w) => w - start + (1 << 32),
        w if (from..from + 8 * list.words.len() as u64).contains(&w) => w - from + (2 << 32),
        w => w,
    };
    (
        words.iter().map(map).collect(),
        to.iter().map(map).collect(),
    )
}

fn moved<const ASC: bool>(list: &List, portable: bool) -> Moved {
    let from = List::new(list.order.clone(), NIL);
    // Rebuild the words, keeping changed heads.
    let mut from = from;
    for (i, w) in from.words.iter_mut().enumerate().step_by(2) {
        *w = list.words[i];
    }
    let mut to = [0u64; 16];
    let base = block_base::<ASC>(from.term(0));
    let top = to.as_mut_ptr() as u64;
    let good = if portable || !has_avx2() {
        // SAFETY: `from` and `to` are private to the test.
        unsafe { Portable::move_block::<ASC>(base, top) }
    } else {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: as above, and AVX2 is present.
        unsafe {
            Avx2::move_block::<ASC>(base, top)
        }
        #[cfg(not(target_arch = "x86_64"))]
        unreachable!()
    };
    let words = std::hint::black_box(&from.words).clone();
    if !good {
        assert_eq!(
            words.iter().step_by(2).collect::<Vec<_>>().len() * 2,
            words.len()
        );
        assert_eq!(to, [0; 16]);
        return None;
    }
    let (words, to) = relative(&from, &words, &to);
    Some((words, to))
}

/// Eight `move_cons`, or `None` when a head is no immediate or a link leaves the block's order.
fn moved_singly(list: &List) -> Moved {
    let mut from = List::new(list.order.clone(), NIL);
    for (i, w) in from.words.iter_mut().enumerate().step_by(2) {
        *w = list.words[i];
    }
    let step = from.term(1).wrapping_sub(from.term(0));
    let mut to = [0u64; 16];
    let top = to.as_ptr() as u64;
    let mut words = from.words.clone();
    for i in 0..8 {
        let cell = 2 * from.order[i];
        let link = from.words[cell + 1];
        if from.words[cell] & 3 != 3 || link != from.term(i).wrapping_add(step) {
            return None;
        }
        to[2 * i] = words[cell];
        to[2 * i + 1] = top + 16 * i as u64 + 17;
        words[cell] = 0;
        words[cell + 1] = top + 16 * i as u64 + 1;
    }
    let (words, to) = relative(&from, &words, &to);
    Some((words, to))
}

#[test]
fn block_implementations_agree() {
    let up = (0..9).collect::<Vec<_>>();
    let down = (0..9).rev().collect::<Vec<_>>();
    for position in 0..9 {
        for head in [0x7f, 0xfff, BAD, 0x1002, 0x1001, NIL, 0] {
            for order in [&up, &down] {
                let mut list = List::new(order.clone(), NIL);
                let cell = list.order[position];
                list.words[2 * cell] = head;
                if order[0] == 0 {
                    same_blocks::<true>(&list);
                } else {
                    same_blocks::<false>(&list);
                }
            }
        }
        // The cell at `position` links two places on.
        let mut order = (0..10).collect::<Vec<_>>();
        order.remove(position + 1);
        same_blocks::<true>(&List::new(order.clone(), NIL));
        order.iter_mut().for_each(|cell| *cell = 9 - *cell);
        same_blocks::<false>(&List::new(order, NIL));
    }
}

fn orders(cells: usize) -> Vec<Vec<usize>> {
    let up = (0..cells).collect::<Vec<_>>();
    let down = (0..cells).rev().collect::<Vec<_>>();
    // Runs of 1 to 19 cells in alternating directions at scattered places.
    let mut mixed = Vec::new();
    let (mut at, mut len) = (0, 1);
    while mixed.len() < cells {
        let run = (at..at + len).collect::<Vec<_>>();
        if len % 2 == 0 {
            mixed.extend(run);
        } else {
            mixed.extend(run.into_iter().rev());
        }
        at += len + len % 3;
        len = len * 5 % 19 + 1;
    }
    let shuffled = (0..cells).map(|i| i * 7 % (cells * 7 + 1)).collect();
    vec![up, down, mixed, shuffled]
}

#[test]
fn blocks_match_a_cell_by_cell_walk() {
    for cells in (2..42).chain([100, 257]) {
        for order in orders(cells) {
            for end in [NIL, BAD, 0x2 | 0x1000] {
                let list = List::new(order.clone(), end);
                let all = list.words.len() / 2;
                check(&list, &list.areas(0, all));
                check(&list, &list.areas(0, 0));
                check(&list, &list.areas(all / 3, all - all / 4));
            }
        }
    }
}

#[test]
fn a_run_breaks_at_every_block_position() {
    for order in &orders(40)[..2] {
        for position in 1..40 {
            // A head that is no byte: 256, a boxed term, a list and another immediate.
            for head in [BAD, 0x1002, 0x1001, NIL] {
                let mut list = List::new(order.clone(), NIL);
                let cell = list.order[position];
                list.words[2 * cell] = head;
                check(&list, &list.areas(0, 40));
            }
            // A link that leaves the block for its own next-but-one cell, or ends the list.
            let mut jump = order.clone();
            jump.remove(position);
            let list = List::new(jump, NIL);
            check(&list, &list.areas(0, list.words.len() / 2));
            let list = List::new(order[..=position].to_vec(), BAD);
            check(&list, &list.areas(0, list.words.len() / 2));
        }
    }
}

#[test]
fn ticks_bound_a_run() {
    for order in orders(300) {
        let list = List::new(order, NIL);
        let areas = list.areas(0, list.words.len() / 2);
        for ticks in 0..40 {
            let mut rest = Term(list.term(1));
            let (cells, used) = count_byte_run(&areas, &mut rest, usize::MAX, ticks);
            assert!(used <= ticks && used <= cells && cells <= 8 * used);
        }
    }
}

/// [`reverse_singly`] for the first `few` of `room` cells, then [`reverse_rest`], against the
/// cell-by-cell walk.
fn check_reversal(list: &List, areas: &CellAreas, few: usize, room: usize) {
    const TAIL: Term = Term(NIL);
    let (heads, left) = reference::<REVERSE>(list.term(0), room);
    let mut out = vec![0u64; 2 * room + 2];
    let start = out.as_mut_ptr();
    let (some, end) = (
        start.wrapping_add(2 * few.min(room)),
        start.wrapping_add(2 * room),
    );
    let (mut top, mut rest, mut reversed) = reverse_singly(start, some, Term(list.term(0)), TAIL);
    if rest.0 & 2 == 0 && top != start && top < end {
        (top, rest, reversed) = reverse_rest(areas, top, end, rest);
    }
    if few != 0 {
        assert_eq!(top as usize, start as usize + 16 * heads.len());
        assert_eq!(rest.0, left);
    }
    let taken = (top as usize - start as usize) / 16;
    let mut at = reversed.0;
    for head in heads[..taken].iter().rev() {
        assert_eq!(word(at - 1), *head);
        at = word(at + 7);
    }
    assert_eq!(at, TAIL.0);
    assert_eq!(std::hint::black_box(&out)[2 * room..], [0, 0]);
}

#[test]
fn a_reversal_continues_from_cells_to_blocks() {
    for cells in (1..45).chain([100, 257]) {
        for order in orders(cells) {
            for end in [NIL, 0x2 | 0x1000] {
                let list = List::new(order.clone(), end);
                let all = list.words.len() / 2;
                for few in [0, 1, 2, FEW, FEW_REVERSED] {
                    for room in [0, 1, 2, 16, 17, 18, 32, 33, 34, cells, cells + 1] {
                        check_reversal(&list, &list.areas(0, all), few, room);
                        check_reversal(&list, &list.areas(all / 3, all - all / 4), few, room);
                    }
                }
            }
        }
    }
}

//! Collections that move live heap fragments, word for word against a model of the order in which
//! erts copies (erl_gc.c: collect_live_heap_frags, the root loop, the sweeps of do_minor and
//! full_sweep_heaps). The collector sets references within a live fragment on the way
//! (docs/runtime/byte-list-building.md); not one word may differ for it.
//!
//! Objects of random kinds refer to anything: their own fragment forwards and backwards, other
//! fragments, live or not, the young heap on both sides of the high-water mark, and the old heap.
#![allow(unsafe_code)]

use arinsal_term::raw::heap_frag::HeapFrag;
use arinsal_term::{GcRootRange, ProcessHeap, Term};
use similar_asserts::assert_eq;
use std::collections::HashMap;

// Header subtags of erts/emulator/beam/erl_term.h.
const ARITY: u64 = 0x00;
const POS_BIG: u64 = 0x08;
const NEG_BIG: u64 = 0x0c;
const FUN: u64 = 0x14;
const FLOAT: u64 = 0x18;
const RECORD: u64 = 0x1c;
const HEAP_BITS: u64 = 0x20;
const SUB_BITS: u64 = 0x24;
const FLATMAP: u64 = 0x12c;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Word {
    Raw(u64),
    /// Area, word offset and tag; no tag is an address within a binary.
    Ref(usize, usize, u64),
    /// The same word as a part of a number or binary: no reference, whatever it looks like.
    Data(usize, usize, u64),
}
use Word::{Data, Raw, Ref};

const OLD: usize = 0;
const YOUNG: usize = 1;
/// The first fragment, the newest one.
const FRAGMENTS: usize = 2;
/// The new young heap while the old one is still there.
const TO: usize = usize::MAX;

struct Random(u64);

impl Random {
    /// xorshift64*.
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as usize % limit
    }
}

/// Words of the object at the start of `words`.
fn object_words(words: &[Word]) -> usize {
    let Raw(header) = words[0] else { return 2 };
    if header & 3 != 0 {
        return 2;
    }
    let arity = (header >> 6) as usize;
    match header & 63 {
        FUN => 2 + (header >> 16 & 0xff) as usize,
        0x2c => {
            let Raw(size) = words[1] else { unreachable!() };
            3 + size as usize
        }
        _ => 1 + arity,
    }
}

/// An object by its offset, the tag of its references, and whether it is a binary.
type Object = (usize, u64, bool);

fn objects(words: &[Word]) -> Vec<Object> {
    let mut at = 0;
    let mut objects = Vec::new();
    while at < words.len() {
        let header = match words[at] {
            Raw(word) if word & 3 == 0 => Some(word),
            _ => None,
        };
        objects.push((
            at,
            if header.is_some() { 2 } else { 1 },
            header.is_some_and(|header| header & 63 == HEAP_BITS),
        ));
        at += object_words(&words[at..]);
    }
    objects
}

const CLOSED_KINDS: usize = 6;
const KINDS: usize = 11;

/// Random objects at the end of area `area`, filled by [`fill`].
fn lay_out(random: &mut Random, count: usize) -> Vec<Word> {
    let kinds = if random.below(3) == 0 {
        KINDS
    } else {
        CLOSED_KINDS
    };
    let mut words = Vec::new();
    for _ in 0..count {
        let header = |subtag, arity: usize| Raw((arity as u64) << 6 | subtag);
        let small = |random: &mut Random| Raw((random.below(1 << 20) as u64) << 4 | 0xf);
        let start = words.len();
        match random.below(kinds) {
            0 | 1 => words.push(small(random)),
            2 => words.push(header(ARITY, random.below(9))),
            3 => words.push(header(FLOAT, 1)),
            4 => words.push(header(
                [POS_BIG, NEG_BIG][random.below(2)],
                1 + random.below(4),
            )),
            5 => words.push(header(HEAP_BITS, 1 + random.below(5))),
            6 => words.push(header(SUB_BITS, 4)),
            7 => words.push(header(RECORD, 1 + random.below(5))),
            8 => words.push(Raw((random.below(4) as u64) << 16 | 1 << 6 | FUN)),
            9 => words.extend([Raw(FLATMAP), Raw(random.below(5) as u64)]),
            _ => words.push(header(ARITY, 40 + random.below(200))),
        }
        words.push(small(random));
        let size = object_words(&words[start..]);
        words.resize_with(start + size, || small(random));
    }
    words
}

/// Put references into the objects of `area` from offset `from` on. One in `outside` leaves the
/// area.
fn fill(random: &mut Random, areas: &mut [Vec<Word>], area: usize, from: usize, outside: usize) {
    let targets: Vec<_> = areas.iter().map(|words| objects(words)).collect();
    let pick = |random: &mut Random, binary: bool| {
        let to = if random.below(outside) == 0 {
            random.below(targets.len())
        } else {
            area
        };
        let fit: Vec<_> = targets[to].iter().filter(|o| !binary || o.2).collect();
        let &&(at, tag, _) = fit.get(random.below(fit.len().max(1)))?;
        Some(Ref(to, at, tag))
    };
    for &(at, ..) in &targets[area] {
        if at < from {
            continue;
        }
        let words = object_words(&areas[area][at..]);
        let fields = match areas[area][at] {
            Raw(header) if header & 3 == 0 => match header & 63 {
                ARITY | RECORD => 1..words,
                FUN | 0x2c => 2..words,
                SUB_BITS => {
                    if let Some(Ref(to, binary, tag)) = pick(random, true) {
                        areas[area][at + 1] = Ref(to, binary + 2, 0);
                        areas[area][at + 4] = Ref(to, binary, tag);
                    } else {
                        areas[area][at] = Raw(4 << 6 | ARITY);
                    }
                    continue;
                }
                _ => {
                    if let Some(Ref(to, target, tag)) = pick(random, false) {
                        areas[area][at + 1 + random.below(words - 1)] = Data(to, target, tag);
                    }
                    continue;
                }
            },
            _ => 0..2,
        };
        for field in fields {
            if random.below(3) != 0
                && let Some(word) = pick(random, false)
            {
                areas[area][at + field] = word;
            }
        }
    }
}

/// The copy as erts makes it.
struct Model<'a> {
    areas: &'a [Vec<Word>],
    major: bool,
    mature: usize,
    moved: HashMap<(usize, usize), (usize, usize)>,
    old: Vec<Word>,
    young: Vec<Word>,
}

impl Model<'_> {
    fn copy(&mut self, area: usize, at: usize, into_old: bool) -> (usize, usize) {
        let (space, to) = if into_old {
            (OLD, &mut self.old)
        } else {
            (TO, &mut self.young)
        };
        let place = (space, to.len());
        let object = &self.areas[area][at..];
        to.extend(&object[..object_words(object)]);
        self.moved.insert((area, at), place);
        place
    }

    fn evacuate(&mut self, word: Word, all_into_old: bool) -> Word {
        let Ref(area, at, tag) = word else {
            return word;
        };
        if area == TO || area == OLD && !self.major {
            return word;
        }
        let mature = !self.major && area == YOUNG && at < self.mature;
        let (space, at) = match self.moved.get(&(area, at)) {
            Some(&place) => place,
            None => self.copy(area, at, all_into_old || mature),
        };
        Ref(space, at, tag)
    }

    fn sweep(&mut self, from: usize, old: bool) {
        let mut at = from;
        loop {
            let space = if old { &self.old } else { &self.young };
            if at == space.len() {
                return;
            }
            let words = object_words(&space[at..]);
            let fields = match space[at] {
                Raw(header) if header & 3 == 0 => match header & 63 {
                    ARITY | RECORD => 1..words,
                    FUN | 0x2c => 2..words,
                    SUB_BITS => 4..5,
                    _ => 0..0,
                },
                _ => 0..2,
            };
            let is_part = matches!(space[at], Raw(header) if header & 63 == SUB_BITS);
            for field in fields {
                let space = if old { &self.old } else { &self.young };
                let word = self.evacuate(space[at + field], old);
                let space = if old { &mut self.old } else { &mut self.young };
                space[at + field] = word;
                if is_part && let Ref(area, binary, _) = word {
                    space[at + 1] = Ref(area, binary + 2, 0);
                }
            }
            at += words;
        }
    }
}

/// The process heap and what the model knows of it.
struct Process {
    heap: Box<ProcessHeap>,
    old: Vec<Word>,
    young: Vec<Word>,
    mature: usize,
}

impl Process {
    /// The words of the heap areas are those of the model.
    fn check(&self) {
        let abi = &self.heap.abi;
        let bases = [abi.old_heap as u64, abi.heap as u64];
        let tops = [abi.old_htop as u64, abi.htop as u64];
        for (area, words) in [&self.old, &self.young].into_iter().enumerate() {
            assert_eq!(((tops[area] - bases[area]) / 8) as usize, words.len());
            for (i, word) in words.iter().enumerate() {
                let expected = match *word {
                    Raw(word) => word,
                    Ref(to, at, tag) => bases[to] + 8 * at as u64 + tag,
                    Data(..) => unreachable!(),
                };
                // SAFETY: a word below the top of a heap area.
                let actual = unsafe { *((bases[area] + 8 * i as u64) as *const u64) };
                assert_eq!(expected, actual, "area {area} word {i}: {word:x?}");
            }
        }
    }

    /// New objects on the heap and in fragments, of which the newest are alive, and a collection.
    fn step(&mut self, random: &mut Random) {
        let first_new = self.young.len();
        let count = random.below(12);
        let new = lay_out(random, count);
        let room = self.heap.words_left();
        if new.len() <= room {
            self.young.extend(new);
        }
        let fragments = 1 + random.below(5);
        let live = random.below(fragments + 1);
        let mut areas = vec![
            std::mem::take(&mut self.old),
            std::mem::take(&mut self.young),
        ];
        for _ in 0..fragments {
            let count = random.below(40);
            areas.push(lay_out(random, count));
        }
        let outside = [usize::MAX, 300, 8][random.below(3)];
        fill(random, &mut areas, YOUNG, first_new, 4);
        for area in FRAGMENTS..areas.len() {
            fill(random, &mut areas, area, 0, outside);
        }

        let abi = &mut self.heap.abi;
        abi.htop = abi.htop.wrapping_add(areas[YOUNG].len() - first_new);
        let mut bases = vec![abi.old_heap as usize, abi.heap as usize];
        let mut live_hf_end = std::ptr::null_mut();
        for (area, words) in areas.iter().enumerate().skip(FRAGMENTS).rev() {
            if area + 1 == FRAGMENTS + live {
                live_hf_end = abi.mbuf.as_ptr();
            }
            let fragment = HeapFrag::new_message_buffer(words.len(), words.len());
            abi.mbuf.push(fragment);
            abi.mbuf_sz += words.len();
            bases.insert(FRAGMENTS, fragment.mem() as usize);
        }
        if live == 0 {
            live_hf_end = abi.mbuf.as_ptr();
        }
        let term = |word: Word| match word {
            Raw(word) => word,
            Ref(area, at, tag) | Data(area, at, tag) => (bases[area] + 8 * at) as u64 + tag,
        };
        for word in areas.iter_mut().flatten() {
            if matches!(word, Data(..)) {
                *word = Raw(term(*word));
            }
        }
        for (area, words) in areas.iter().enumerate().skip(YOUNG) {
            let new = if area == YOUNG { first_new } else { 0 };
            for (i, &word) in words.iter().enumerate().skip(new) {
                // SAFETY: a new word of the heap or of a fragment made above.
                unsafe { ((bases[area] + 8 * i) as *mut u64).write(term(word)) };
            }
        }
        let mut roots: Vec<Word> = Vec::new();
        for _ in 0..random.below(6) {
            let area = random.below(areas.len());
            let objects = objects(&areas[area]);
            if !objects.is_empty() {
                let (at, tag, _) = objects[random.below(objects.len())];
                roots.push(Ref(area, at, tag));
            }
        }
        // The heap words of a root are terms for the collector.
        let mut root_terms: Vec<Term> = roots
            .iter()
            .map(|&root| {
                let word = term(root);
                // SAFETY: a tagged reference to an object made above.
                unsafe { std::mem::transmute::<u64, Term>(word) }
            })
            .collect();

        let gc_args = arinsal_term::GcArgs {
            live_hf_end: live_hf_end as usize,
            ygen_usage: self.heap.young_gen_usage(),
            incoming_binaries: 0,
        };
        let mut major = random.below(5) == 0;
        if !major {
            let mut objv = [GcRootRange::from_slice(&mut root_terms)];
            major = self.heap.minor_collection(&mut objv, 0, gc_args).is_none();
        }
        if major {
            let mut objv = [GcRootRange::from_slice(&mut root_terms)];
            self.heap.major_collection(&mut objv, 0, gc_args);
        }

        let mut model = Model {
            areas: &areas,
            major,
            mature: self.mature,
            moved: HashMap::new(),
            old: if major {
                Vec::new()
            } else {
                areas[OLD].clone()
            },
            young: Vec::new(),
        };
        let tenured_from = model.old.len();
        for (area, words) in areas.iter().enumerate().skip(FRAGMENTS).take(live) {
            for (at, ..) in objects(words) {
                model.copy(area, at, false);
            }
        }
        for root in &mut roots {
            *root = model.evacuate(*root, false);
        }
        model.sweep(0, false);
        model.sweep(tenured_from, true);
        let settle = |word: Word| match word {
            Ref(TO, at, tag) => Ref(YOUNG, at, tag),
            word => word,
        };
        self.old = model.old.into_iter().map(settle).collect();
        self.young = model.young.into_iter().map(settle).collect();
        self.mature = self.young.len();
        self.check();
        let bases = [self.heap.abi.old_heap as u64, self.heap.abi.heap as u64];
        for (root, actual) in roots.into_iter().map(settle).zip(root_terms) {
            let Ref(area, at, tag) = root else {
                unreachable!()
            };
            assert_eq!(bases[area] + 8 * at as u64 + tag, actual.tagged_word());
        }
    }
}

#[test]
fn live_fragments_are_copied_in_the_order_of_erts() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    for seed in 1..=3000u64 {
        let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ seed << 20);
        let words = [300, 3000][random.below(2)];
        let mut process = Process {
            heap: Box::new(ProcessHeap::with_words(words)),
            old: Vec::new(),
            young: Vec::new(),
            mature: 0,
        };
        for _ in 0..8 {
            process.step(&mut random);
        }
    }
}

//! The walk down the tree of a large map, over trees of every shape and with hashes of the
//! test's choice: the lookup fragment of the JIT, the lookup outside compiled code, and insertion.
//!
//! The trees are built here from the layout alone, one object at a time, without the runtime's
//! constructors. What surrounds an object is poison that faults when it is followed, and in turn
//! every object lies against a page that cannot be read. The number of keys in the root is chosen
//! freely: the walk takes it for an estimate only, so any number must give the same answers.

use arinsal_maps::{erts_hashmap_insert, get_map_elements};
use arinsal_term::raw::term_from_bits;
use arinsal_term::{Header, ProcessHeap, Term, internal_hash};
use arinsal_vm::nif_test_support::start_nif_test_scheduler;
use std::collections::BTreeSet;

/// A boxed pointer into the first page, which is never mapped.
const POISON: u64 = 0x102;
/// A multiple of every page size.
const PAGE: usize = 16384;
const LEVELS: usize = 16;

/// A page of words between two that cannot be read.
fn guarded_page() -> &'static mut [u64] {
    // SAFETY: a new private mapping.
    let pages = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            3 * PAGE,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(pages, libc::MAP_FAILED);
    let page = pages.wrapping_byte_add(PAGE);
    // SAFETY: the second page of the new mapping.
    let result = unsafe { libc::mprotect(page, PAGE, libc::PROT_READ | libc::PROT_WRITE) };
    assert_eq!(result, 0);
    // SAFETY: the page is readable, writable, zeroed, and stays mapped; nothing else has it.
    unsafe { std::slice::from_raw_parts_mut(page.cast(), PAGE / 8) }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Entry {
    hash: u64,
    key: Term,
    value: Term,
}

fn small(value: i64) -> Term {
    Term::small(value).unwrap()
}

fn digit(hash: u64, level: usize) -> usize {
    (hash >> (4 * level)) as usize & 15
}

/// Where the objects of a tree lie: among poison, and one of them against a guard page.
struct Memory {
    words: Vec<u64>,
    used: usize,
    edge: &'static mut [u64],
    placed: usize,
    /// The number of the object that lies at the end or at the start of `edge`.
    at_edge: usize,
    at_end: bool,
}

impl Memory {
    fn new() -> Self {
        Self {
            words: vec![POISON; 1 << 14],
            used: 0,
            edge: guarded_page(),
            placed: 0,
            at_edge: usize::MAX,
            at_end: false,
        }
    }

    fn place(&mut self, object: &[u64]) -> u64 {
        let number = self.placed;
        self.placed += 1;
        let slot = if number == self.at_edge {
            self.edge.fill(POISON);
            let start = if self.at_end {
                self.edge.len() - object.len()
            } else {
                0
            };
            &mut self.edge[start..start + object.len()]
        } else {
            // A poisoned word after each object.
            let start = self.used + 1;
            self.used = start + object.len();
            self.words[self.used] = POISON;
            &mut self.words[start..start + object.len()]
        };
        slot.copy_from_slice(object);
        slot.as_ptr() as u64
    }

    /// The tree of `entries`, with one of its objects against a guard page.
    fn tree(&mut self, entries: &[Entry], turn: usize) -> u64 {
        self.at_edge = usize::MAX;
        (self.used, self.placed) = (0, 0);
        self.node(entries, 0);
        self.at_edge = (turn / 2) % self.placed;
        self.at_end = turn.is_multiple_of(2);
        (self.used, self.placed) = (0, 0);
        self.node(entries, 0)
    }

    /// The node at `level` that `entries` share, or the leaf of a single one.
    fn node(&mut self, entries: &[Entry], level: usize) -> u64 {
        if let ([entry], 1..) = (entries, level) {
            return self.place(&[entry.key.tagged_word(), entry.value.tagged_word()]) | 1;
        }
        let mut object = vec![0];
        if level == LEVELS {
            object[0] = (entries.len() as u64) << 6;
            for entry in entries {
                object.push(self.place(&[entry.key.tagged_word(), entry.value.tagged_word()]) | 1);
            }
        } else {
            if level == 0 {
                object.push(entries.len() as u64);
            }
            let mut bitmap = 0;
            for child in 0..16 {
                let below: Vec<Entry> = entries
                    .iter()
                    .copied()
                    .filter(|entry| digit(entry.hash, level) == child)
                    .collect();
                if !below.is_empty() {
                    bitmap |= 1 << child;
                    object.push(self.node(&below, level + 1));
                }
            }
            object[0] = match (level, bitmap) {
                (0, u16::MAX) => Header::make_map_header(2, 1, bitmap),
                (0, _) => Header::make_map_header(3, 1, bitmap),
                _ => Header::make_map_header(1, 0, bitmap),
            }
            .bits();
        }
        self.place(&object) | 2
    }

    /// Writes the number of keys that the root of `map` tells.
    fn set_size(&mut self, map: u64, size: u64) {
        let address = map as usize - 2;
        for words in [&mut *self.edge, &mut self.words] {
            let index = address.wrapping_sub(words.as_ptr() as usize) / 8;
            if index < words.len() {
                words[index + 1] = size;
                return;
            }
        }
        panic!("the root is in neither memory");
    }
}

/// The address of `i_get_map_element_hash_shared` in the running node.
struct Fragment(usize);

fn fragment() -> Fragment {
    start_nif_test_scheduler();
    #[cfg(target_arch = "x86_64")]
    let address = arinsal_vm::erts_bga()
        .bga
        .get_ptr(arinsal_beamasm::beam_asm_global::GlobalLabels::IGetMapElementHashShared)
        .unwrap();
    #[cfg(target_arch = "aarch64")]
    let address = arinsal_vm::erts_bga().get_element_hash_shared();
    Fragment(address)
}

impl Fragment {
    fn get(&self, map: u64, key: Term, hash: u64) -> Option<Term> {
        let (value, found): (u64, u64);
        #[cfg(target_arch = "x86_64")]
        // SAFETY: the fragment reads the map, changes registers that calls change, and returns.
        unsafe {
            std::arch::asm!(
                "call r11",
                "sete cl",
                "movzx ecx, cl",
                in("r11") self.0,
                in("rdi") map,
                in("rsi") key.tagged_word(),
                in("rdx") hash,
                lateout("rax") value,
                lateout("rcx") found,
                clobber_abi("sysv64"),
            )
        };
        #[cfg(target_arch = "aarch64")]
        // SAFETY: as above.
        unsafe {
            std::arch::asm!(
                "blr x16",
                "cset x1, eq",
                in("x16") self.0,
                inlateout("x0") map => value,
                inlateout("x1") key.tagged_word() => found,
                in("x2") hash,
                clobber_abi("C"),
            )
        };
        (found != 0).then(|| term_from_bits(value))
    }
}

/// The lookup outside compiled code.
fn get(map: u64, key: Term, hash: u64) -> Option<Term> {
    let mut staged = [key, small(0), term_from_bits(hash)];
    let found = get_map_elements(term_from_bits(map), &mut staged, 1).unwrap();
    found.then_some(staged[1])
}

/// Sizes around every number that the walk compares with, with all values of the two lowest
/// bits, the tag of a pointer: the size lies where a node has the word before its first child.
fn sizes() -> Vec<u64> {
    let mut sizes = vec![33, 34, 35, 36, (1 << 32) + 50];
    for level in 0..5 {
        for keys in [48_u64, 128] {
            let at = keys << (4 * level);
            sizes.extend(at - 1..at + 4);
        }
    }
    sizes
}

/// The hashes with the digits `path`, then every way to choose the next `levels` ones from
/// `digits`, then a rest that is the same for all.
fn hashes(path: &[usize], digits: &[usize], levels: usize) -> Vec<u64> {
    const REST: u64 = 0x5A3C_96E1_F078_4BD2;
    let mut all = vec![0];
    for level in 0..path.len() + levels {
        let choice = path.get(level).map_or(digits, std::slice::from_ref);
        all = all
            .iter()
            .flat_map(|hash| {
                choice
                    .iter()
                    .map(move |&d| hash | (d as u64) << (4 * level))
            })
            .collect();
    }
    let known = 4 * (path.len() + levels) as u32;
    let rest = REST.checked_shl(known).unwrap_or(0);
    all.iter().map(|hash| hash | rest).collect()
}

/// All answers of both lookups for one tree, against the list it was built from.
fn check(fragment: &Fragment, memory: &mut Memory, tree: &[u64], asked: &[u64], turn: usize) {
    let entries: Vec<Entry> = (1_i64..)
        .zip(tree)
        .map(|(number, &hash)| Entry {
            hash,
            key: small(number),
            value: small(1000 + number),
        })
        .collect();
    let absent = small(-1);
    let map = memory.tree(&entries, turn);
    for size in sizes() {
        memory.set_size(map, size);
        let ask = |key, hash, expected| {
            let answers = [fragment.get(map, key, hash), get(map, key, hash)];
            assert_eq!(
                answers, [expected; 2],
                "key {key:?} hash {hash:#x} size {size} in {tree:x?}"
            );
        };
        for entry in &entries {
            ask(entry.key, entry.hash, Some(entry.value));
            // Another key with the hash of this one.
            ask(absent, entry.hash, None);
        }
        for &hash in asked {
            ask(absent, hash, None);
        }
    }
}

/// Keys that fill the first `full` nodes on the way of `path`, with leaves, or with nodes.
fn fillers(path: &[usize], full: usize, nodes: bool) -> Vec<u64> {
    let mut all = Vec::new();
    for level in 0..full {
        for other in (0..16).filter(|other| *other != path[level]) {
            let mut way = path[..level].to_vec();
            way.push(other);
            let below: &[usize] = if nodes { &[2, 9] } else { &[2] };
            all.extend(hashes(&way, below, 1));
        }
    }
    all
}

#[test]
fn lookups_find_every_key_in_every_small_tree() {
    let fragment = fragment();
    let mut memory = Memory::new();
    let mut turn = 0;
    let digits = [[0, 7, 15], [1, 2, 14], [5, 8, 9]];
    let all_digits: Vec<usize> = (0..16).collect();
    for (shape, (depth, full, nodes)) in [
        (0, 0, false),
        (0, 0, false),
        (0, 0, false),
        (1, 0, false),
        (1, 1, false),
        (1, 1, true),
        (2, 0, false),
        (2, 1, true),
        (2, 2, false),
        (2, 2, true),
        (3, 1, false),
        (3, 3, true),
        (4, 0, false),
        (4, 4, false),
        (5, 4, true),
        (5, 5, false),
        (12, 2, false),
        (13, 0, false),
    ]
    .into_iter()
    .enumerate()
    {
        let digits = digits[shape % 3];
        let path: Vec<usize> = [15, 0, 6].into_iter().cycle().take(depth).collect();
        let rest = fillers(&path, full, nodes);
        // Two levels of nine places in all combinations, and three levels with one or two keys.
        let two = hashes(&path, &digits, 2);
        let three = hashes(&path, &digits, 3);
        let mut asked = three.clone();
        asked.extend(hashes(&path, &all_digits, 1));
        for level in 0..depth {
            let mut way = path[..level].to_vec();
            way.push(3);
            asked.extend(hashes(&way, &[0, 15], 1));
        }
        let mut trees: Vec<Vec<u64>> = (1_u32..1 << two.len())
            .map(|set| {
                (0..two.len())
                    .filter(|place| set >> place & 1 == 1)
                    .map(|place| two[place])
                    .collect()
            })
            .collect();
        for (place, first) in three.iter().enumerate() {
            trees.push(vec![*first]);
            trees.extend(
                three[place + 1..]
                    .iter()
                    .map(|second| vec![*first, *second]),
            );
        }
        for mut tree in trees {
            turn += 1;
            tree.extend(&rest);
            // Both sides of the guard for an object, whatever the number of the turn.
            check(&fragment, &mut memory, &tree, &asked, turn);
        }
    }
}

#[test]
fn lookups_find_every_key_in_collision_nodes() {
    let fragment = fragment();
    let mut memory = Memory::new();
    for turn in 0..625 {
        let path = vec![[15, 0, 6][turn % 3]; 14];
        let places = hashes(&path, &[0, 15], 2);
        // None to four keys for each of four hashes.
        let mut tree = Vec::new();
        let mut counts = turn;
        for place in &places {
            tree.extend(vec![*place; counts % 5]);
            counts /= 5;
        }
        tree.extend(fillers(&path, turn % 4, turn % 8 > 3));
        if !tree.is_empty() {
            check(&fragment, &mut memory, &tree, &places, turn);
        }
    }
}

/// The word that `mix64` of `erl_term_hashing.c` turns into `hash`.
fn unmix(mut hash: u64) -> u64 {
    for factor in [0xC4CE_B9FE_1A85_EC53_u64, 0xFF51_AFD7_ED55_8CCD] {
        let mut inverse = factor;
        for _ in 0..6 {
            inverse = inverse.wrapping_mul(2_u64.wrapping_sub(factor.wrapping_mul(inverse)));
        }
        hash = (hash ^ (hash >> 33)).wrapping_mul(inverse);
    }
    hash ^ (hash >> 33)
}

/// A small integer whose hash begins with the digits `way`; another one for each `number`.
fn key_on(way: &[usize], number: u64) -> Entry {
    let prefix = (0..).zip(way).fold(0, |hash, (level, &digit)| {
        hash | (digit as u64) << (4 * level)
    });
    let key = (0_u64..)
        .map(|n| unmix((n * 0x9E37_79B9 + number) << (4 * way.len()) | prefix))
        // The tag of a small integer.
        .find(|word| word & 15 == 15)
        .map(term_from_bits)
        .unwrap();
    let hash = internal_hash(key);
    assert!((0..).zip(way).all(|(level, &d)| digit(hash, level) == d));
    Entry {
        hash,
        key,
        value: small(number as i64),
    }
}

fn read(address: u64) -> u64 {
    // SAFETY: callers pass the words of live objects, whose sizes come from their headers.
    unsafe { (address as *const u64).read() }
}

/// Whether two trees have the same nodes with the same keys and values.
fn is_same(a: u64, b: u64, level: usize) -> bool {
    if a & 3 != b & 3 {
        return false;
    }
    let (at, bt) = (a & !3, b & !3);
    if a & 3 == 1 {
        return read(at) == read(bt) && read(at + 8) == read(bt + 8);
    }
    let header = Header::from_bits(read(at));
    let first = if level == 0 { 2 } else { 1 };
    let children = u64::from(header.hamt_bitmap().count_ones());
    read(at) == read(bt)
        && (level > 0 || read(at + 8) == read(bt + 8))
        && (first..first + children)
            .all(|index| is_same(read(at + 8 * index), read(bt + 8 * index), level + 1))
}

/// The words of the nodes on the way of `hash`, and of its leaf.
fn path_words(entries: &[Entry], hash: u64) -> usize {
    let mut words = 2 + 1;
    let mut below = entries.to_vec();
    for level in 0.. {
        if level > 0 && below.len() == 1 {
            break;
        }
        words += 1 + BTreeSet::from_iter(below.iter().map(|e| digit(e.hash, level))).len();
        below.retain(|e| digit(e.hash, level) == digit(hash, level));
    }
    words
}

#[test]
fn inserts_build_the_same_tree_in_the_same_words() {
    start_nif_test_scheduler();
    let mut memory = Memory::new();
    let mut expected = Memory::new();
    let mut tried = 0;
    let mut seed = 1_u64;
    let mut random = |below: usize| {
        seed = seed.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
        (seed >> 33) as usize % below
    };
    for turn in 0..6000 {
        let depth = [0, 0, 1, 2, 3, 6, 11][turn % 7];
        let path: Vec<usize> = (0..depth).map(|_| random(16)).collect();
        // Nodes with 1 to 16 children on one way down.
        let mut ways: Vec<Vec<usize>> = Vec::new();
        for level in 0..=depth {
            for _ in 0..[random(8), random(60)][random(2)] {
                let mut way = path[..level].to_vec();
                way.push(random(16));
                ways.push(way);
            }
        }
        let mut last = path.clone();
        last.push(random(16));
        ways.push(last.clone());
        let mut tree: Vec<Entry> = Vec::new();
        for (number, way) in (1..).zip(&ways) {
            let entry = key_on(way, number);
            if !tree.iter().any(|other| other.key == entry.key) {
                tree.push(entry);
            }
        }
        // The new key begins like one of the keys, or with the way of all these nodes.
        let near = tree[random(tree.len())].hash;
        let shared = random(14);
        let near: Vec<usize> = (0..shared).map(|level| digit(near, level)).collect();
        let new = key_on([&near, &path][random(2)], 1000);
        if tree.iter().any(|other| other.key == new.key) {
            continue;
        }
        tried += 1;

        let map = term_from_bits(memory.tree(&tree, turn));
        let before = (memory.words[..=memory.used].to_vec(), memory.edge.to_vec());
        let mut heap = ProcessHeap::with_words(4096);
        let mut insert = |key, value, is_update| {
            let used = heap.used_words();
            // SAFETY: `map` is the root of a tree.
            let new = unsafe { erts_hashmap_insert(map, key, value, is_update, &mut heap) };
            (new, heap.used_words() - used)
        };

        assert_eq!(insert(new.key, new.value, true), (Term::NON_VALUE, 0));
        let old = tree[random(tree.len())];
        assert_eq!(insert(old.key, old.value, true), (map, 0));
        assert_eq!(insert(old.key, old.value, false), (map, 0));

        let mut added = tree.clone();
        added.push(new);
        let (actual, words) = insert(new.key, new.value, false);
        assert_eq!(words, path_words(&added, new.hash));
        assert!(
            is_same(actual.tagged_word(), expected.tree(&added, turn), 0),
            "{new:x?} into {tree:x?}"
        );

        let mut replaced = tree.clone();
        for entry in &mut replaced {
            if entry.key == old.key {
                entry.value = small(-7);
            }
        }
        for is_update in [false, true] {
            let (actual, words) = insert(old.key, small(-7), is_update);
            assert_eq!(words, path_words(&tree, old.hash));
            assert!(
                is_same(actual.tagged_word(), expected.tree(&replaced, turn), 0),
                "{old:x?} replaced in {tree:x?}"
            );
        }
        let after = (memory.words[..=memory.used].to_vec(), memory.edge.to_vec());
        assert!(before == after, "the old map changed");
    }
    assert!(tried > 5000);
}

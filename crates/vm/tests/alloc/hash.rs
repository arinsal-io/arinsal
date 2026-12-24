//! Tests of `arinsal_alloc::hash`.

use arinsal_alloc::hash::*;
use arinsal_alloc::typed::ErtsAlcType;

/// A table keyed by its hash value, for tests that only look at the slot map.
#[repr(C)]
struct KeyEntry {
    bucket: HashBucket,
    key: HashValue,
}

impl HashEntry for KeyEntry {}

struct KeyFunctions;

impl HashFunctions for KeyFunctions {
    type Entry = KeyEntry;
    type Template<'a> = HashValue;

    fn hash(&self, key: &HashValue) -> HashValue {
        *key
    }

    fn cmp(&self, key: &HashValue, obj: &KeyEntry) -> bool {
        *key == obj.key
    }

    fn alloc(&self, key: &HashValue) -> *mut KeyEntry {
        Box::leak(Box::new(KeyEntry {
            bucket: HashBucket::new(),
            key: *key,
        }))
    }

    fn free(&self, _obj: *mut KeyEntry) {
        // Entries live as long as the test, as atom.c's `atom_free` keeps atoms.
    }
}

/// `hash_init` for the atom table's `3 * 3000 / 4` expected entries picks shift 52.
#[test]
fn hash_init_picks_the_shift_of_hash_c() {
    arinsal_alloc::typed::configure(1, 0);
    let hash = Hash::init(
        ErtsAlcType::ATOM_TABLE,
        "atom_tab",
        3 * 3000 / 4,
        KeyFunctions,
    );
    assert_eq!(hash.shift, 52);
}

/// `hash_erase` halves the slots below the shrink threshold, down to the size of `hash_init`.
#[test]
fn slots_follow_the_objects_up_and_down() {
    arinsal_alloc::typed::configure(1, 0);
    let mut hash = Hash::init(
        ErtsAlcType::ATOM_TABLE,
        "atom_tab",
        3 * 3000 / 4,
        KeyFunctions,
    );
    let size_and_objects = |hash: &Hash<KeyFunctions>| (hash.stats().size, hash.num_objects());
    let entries: Vec<_> = (0..6554).map(|key| hash.put(&key)).collect();
    assert_eq!(size_and_objects(&hash), (8192, 6554));
    for &entry in &entries[100..] {
        hash.erase(entry);
    }
    assert_eq!(size_and_objects(&hash), (4096, 100));
    assert!((0..100).all(|key| hash.get(&key).is_some()));
    assert!(hash.get(&100).is_none());
}

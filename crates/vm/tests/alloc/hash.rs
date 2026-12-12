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

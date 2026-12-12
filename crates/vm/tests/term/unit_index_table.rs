//! Unit tests of `arinsal_term` (`crates/term/src/index_table.rs`), on the runtime of the one VM image.

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::*;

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

/// `atom_hash` (atom.c) of `name`: the value `hash_put` stored in its bucket.
fn atom_hvalue(name: &str) -> HashValue {
    let table = global_atoms();
    table.hvalue(table.intern(name).unwrap()) as HashValue
}

#[test]
fn slot_map_matches_hash_h() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    // hash.h:108 (hash_get_slot) with the shift `hash_init` picks for the atom table (the
    // shift itself is asserted by `arinsal_alloc::hash`'s own test).
    let hash = Hash::init(
        ErtsAlcType::ATOM_TABLE,
        "atom_tab",
        3 * 3000 / 4,
        KeyFunctions,
    );
    assert_eq!(hash.slot_of(atom_hvalue("false")), 3389);
    assert_eq!(hash.slot_of(atom_hvalue("ok")), 3104);
}

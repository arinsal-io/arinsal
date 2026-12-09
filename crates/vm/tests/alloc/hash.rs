//! Tests of `arinsal_alloc::hash`.

use arinsal_alloc::hash::*;
use arinsal_alloc::typed::ErtsAlcType;

/// `hash_init` for the atom table's `3 * 3000 / 4` expected entries picks shift 52.
#[test]
fn hash_init_picks_the_shift_of_hash_c() {
    let _ = arinsal_alloc::typed::configure(1, 0);
    let hash = Hash::init(ErtsAlcType::ATOM_TABLE, "atom_tab", 3 * 3000 / 4);
    assert_eq!(hash.shift, 52);
}

//! Tests of `arinsal_alloc::magic_ref` (erl_bif_unique.c magic reference tables), on the runtime
//! of the one VM image: `erl_init` made the tables (`erts_bif_unique_init`) for `+S 4`.

use arinsal_alloc::magic_ref::{
    erts_magic_ref_lookup_bin, erts_magic_ref_remove_bin, erts_magic_ref_save_bin,
};
use similar_asserts::assert_eq;

fn lookup(refn: [u32; 3]) -> Option<usize> {
    erts_magic_ref_lookup_bin(refn, Some)
}

/// `thr_id` of 1..=erts_no_schedulers has its own table keyed by the value alone, so equal values
/// of two schedulers are two entries; every other `thr_id` shares table 0, keyed by `thr_id` and
/// value.
#[test]
fn entries_live_in_the_table_of_their_scheduler() {
    arinsal_vm::nif_test_support::start_test_schedulers(4);
    let key = |thr_id: u32, value: u32| [value, thr_id | (1 << 17), 0];
    for thr_id in [0, 1, 4, 5, 0xffff] {
        let refn = key(thr_id, 7);
        erts_magic_ref_save_bin(refn, 8 + thr_id as usize);
        // An existing entry is kept.
        erts_magic_ref_save_bin(refn, 1);
        assert_eq!(lookup(refn), Some(8 + thr_id as usize));
    }
    assert_eq!(lookup(key(1, 7)), Some(9));
    assert_eq!(lookup(key(4, 7)), Some(12));
    // Table 0 tells equal values of different `thr_id`s apart.
    assert_eq!(lookup(key(0, 7)), Some(8));
    assert_eq!(lookup(key(5, 7)), Some(13));
    erts_magic_ref_remove_bin(key(5, 7));
    assert_eq!(lookup(key(5, 7)), None);
    assert_eq!(lookup(key(0, 7)), Some(8));
    for thr_id in [0, 1, 4, 0xffff] {
        erts_magic_ref_remove_bin(key(thr_id, 7));
        assert_eq!(lookup(key(thr_id, 7)), None);
    }
}

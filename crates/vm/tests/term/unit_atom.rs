//! Unit tests of `arinsal_term` (`crates/term/src/atom.rs`), on the runtime of the one VM image.

use arinsal_term::*;

#[test]
fn hash_matches_atom_hash_samples() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    // `atom_hash` (atom.c) is the value `hash_put` stores in the atom's bucket (hash.h).
    let table = global_atoms();
    let hvalue = |name: &str| table.hvalue(table.intern(name).unwrap());
    assert_eq!(hvalue("false"), 0x6c_8395);
    assert_eq!(hvalue("erlang"), 0x6c9_2847);
    assert_eq!(hvalue("å"), 0xe5);
}

#[test]
fn static_table_is_erts_atom_names_then_bif_tab() {
    similar_asserts::assert_eq!(atoms::PREDEFINED[0], "false");
    similar_asserts::assert_eq!(atoms::PREDEFINED[1], "true");
    similar_asserts::assert_eq!(atoms::FALSE.0, 0);
    similar_asserts::assert_eq!(atoms::TRUE.0, 1);
    similar_asserts::assert_eq!(atoms::PREDEFINED[2], "_");
    similar_asserts::assert_eq!(atoms::PREDEFINED[3], "nonode@nohost");
}

#[test]
fn erl_init_atoms_follow_static_table() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let table = AtomTable::new(DEFAULT_ATOM_TABLE_LIMIT);
    arinsal_term::intern_erl_init_atoms_into(&table).unwrap();
    let start = atoms::PREDEFINED.len() as u32;
    similar_asserts::assert_eq!(table.get("erts_beamasm").unwrap().0, start);
    similar_asserts::assert_eq!(table.get("unix").unwrap().0, start + 1);
    similar_asserts::assert_eq!(table.get("false").unwrap().0, 0);
}

#[test]
fn fresh_table_matches_index_and_hash_shape() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let table = AtomTable::new(DEFAULT_ATOM_TABLE_LIMIT);
    let index = table.index_info();
    let hash = table.hash_info();
    let entries = atoms::PREDEFINED.len() as i32;
    assert_eq!(index.entries, entries);
    assert_eq!(index.limit, DEFAULT_ATOM_TABLE_LIMIT as i32);
    let pages = (entries as usize).div_ceil(1024);
    assert_eq!(index.size, (pages * 1024) as i32);
    assert_eq!(hash.name, "atom_tab");
    assert_eq!(hash.objs, entries);
    assert_eq!(hash.size, 4096);
    assert!(hash.used > 0 && hash.used <= hash.size);
    assert!(hash.depth >= 1);
    assert_eq!(table.hash(atoms::FALSE), 0x6c_8395);
    assert_eq!(table.text(atoms::FALSE), "false");
}

#[test]
fn grow_and_shrink_follow_load_thresholds() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut table = AtomTable::new(DEFAULT_ATOM_TABLE_LIMIT);
    let start = table.len();
    let need = 6554_usize.saturating_sub(start);
    for n in 0..need {
        table.intern(&format!("grow_{n}")).unwrap();
    }
    for ix in (0..table.len()).step_by(1024) {
        let atom = Atom(ix as u32);
        assert_eq!(
            table.intern(table.text(atom)).unwrap(),
            atom,
            "atom index {ix}"
        );
    }
    assert_eq!(table.hash_info().size, 8192);
    assert_eq!(table.hash_info().objs, 6554);
    table.erase_latest_from(100);
    let hash = table.hash_info();
    assert_eq!(hash.size, 4096);
    assert_eq!(hash.objs, 100);
    assert_eq!(table.len(), 100);
    assert_eq!(table.intern(table.text(Atom(0))).unwrap(), Atom(0));
}

#[test]
fn encodings_and_limit() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let table = AtomTable::new(atoms::PREDEFINED.len() + 8);
    let latin = table.put(&[0xe5], AtomEncoding::Latin1, false).unwrap();
    assert_eq!(table.text(latin), "å");
    assert_eq!(table.latin1_bytes(latin).as_deref(), Some(&[0xe5][..]));
    assert_eq!(table.existing(&[0xe5], AtomEncoding::Latin1), Some(latin));
    assert_eq!(
        table.existing("å".as_bytes(), AtomEncoding::Utf8),
        Some(latin)
    );
    assert_eq!(
        table.put(&[0xff], AtomEncoding::Utf8, false),
        Err(AtomError::BadEncoding)
    );
    assert_eq!(
        table.put(&[0xc0, 0x80], AtomEncoding::Utf8, false),
        Err(AtomError::BadEncoding)
    );
    assert_eq!(
        table.put(&vec![b'a'; 256], AtomEncoding::Utf8, false),
        Err(AtomError::TooLong)
    );
    assert_eq!(
        table.put(&vec![0xff; 1021], AtomEncoding::Utf8, false),
        Err(AtomError::TooLong)
    );
    let truncated = table
        .put(&vec![b'z'; 300], AtomEncoding::Utf8, true)
        .unwrap();
    assert_eq!(table.text(truncated).chars().count(), 255);
    let emoji = table.intern("😀").unwrap();
    assert_eq!(table.latin1_bytes(emoji), None);
    let literal = table.utf8_literal(latin);
    assert!(literal.is_literal());
    assert_eq!(table.latin1_is_stored(latin), Some(false));
    assert!(table.latin1_is_stored(emoji).is_none());
    assert_eq!(table.latin1_is_stored(atoms::FALSE), Some(true));
    assert!(table.cmp_atoms(atoms::FALSE, atoms::TRUE) != 0);
    let left = table.intern("cmp_aaaa").unwrap();
    let right = table.intern("cmp_aaab").unwrap();
    assert!(table.cmp_atoms(left, right) < 0);

    let limited = AtomTable::new(atoms::PREDEFINED.len());
    assert_eq!(limited.len(), atoms::PREDEFINED.len());
    assert_eq!(limited.limit(), atoms::PREDEFINED.len());
}

#[test]
fn typed_ll_alloc_and_memory_accounting() {
    // ll_alloc is thread specific: its instances are read on their owner, as erts gathers
    // allocator info on each scheduler.
    arinsal_vm::nif_test_support::run_on_normal_scheduler(|| {
        let ll_before_table = arinsal_alloc::typed::allocator_blocks_bytes("ll_alloc").unwrap();
        let table = AtomTable::new(DEFAULT_ATOM_TABLE_LIMIT);
        let ll_after_table = arinsal_alloc::typed::allocator_blocks_bytes("ll_alloc").unwrap();
        assert!(
            ll_after_table > ll_before_table,
            "atom table init should allocate ATOM_TABLE and ATOM blocks in ll_alloc"
        );

        let table_sz_before = table.table_sz();
        let (res_before, used_before) = table.text_space_sizes();
        assert_eq!(res_before, used_before);

        // Add 2048 new atoms (exactly 2 index pages of 1024 slots).
        let mut expected_text_delta = 0u64;
        let hash_before = table.hash_info().size as usize;
        for i in 0..2048 {
            let name = format!("atommem_unit_{i:04}");
            expected_text_delta += name.len() as u64;
            table.intern(&name).unwrap();
        }
        let ll_after_atoms = arinsal_alloc::typed::allocator_blocks_bytes("ll_alloc").unwrap();
        assert!(
            ll_after_atoms - ll_after_table >= 2048 * std::mem::size_of::<AtomRec>() as u64,
            "ll_alloc blocks should include the 2048 AtomRec entries and 2 index pages"
        );

        let (res_after, used_after) = table.text_space_sizes();
        assert_eq!(res_after - res_before, expected_text_delta);
        assert_eq!(used_after - used_before, expected_text_delta);

        let hash_after = table.hash_info().size as usize;
        let expected_table_delta =
            (2 * 1024 + (hash_after - hash_before)) * std::mem::size_of::<usize>();
        assert_eq!(
            table.table_sz() - table_sz_before,
            expected_table_delta as u64
        );
    });
}

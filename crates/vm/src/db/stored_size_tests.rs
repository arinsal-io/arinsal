//! Tests of the ETS tables.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::dbterm::TreePrefix;
use super::{HashDbTerm, HashPrefix, StoredTerm, TreeDbTerm, dbterm};
use arinsal_term::{Term, TermBuilder, VecHeap, exact_eq, global_atoms};

/// A compressed object without compressed elements is copied out with the size of its
/// stored tuple. A zero size under-reserves the destination heap and the copy overruns it.
#[test]
fn compressed_object_copy_out_reserves_stored_size() {
    crate::nif_test_support::run_on_normal_scheduler(|| {
        let mut source = VecHeap::new();
        let object = TermBuilder::new(&mut source).tuple(&[
            Term::small(0).unwrap(),
            Term::small(7).unwrap(),
            Term::small(1).unwrap(),
        ]);
        let stored = StoredTerm::copy_for_table::<()>(None, object, true, 2);
        let mut out = VecHeap::new();
        let copy = stored.copy_out(2, 0, &mut out).unwrap();
        assert_eq!(out.used_words(), arinsal_term::size_object(copy));
    });
}

/// A source term may point into the DbTerm being overwritten. Keep that block readable until
/// the replacement has been fully copied, as `db_finalize_resize` does.
#[test]
fn overwrite_from_input_reads_its_own_block() {
    crate::nif_test_support::run_on_normal_scheduler(|| {
        let mut source = VecHeap::new();
        let list = {
            let mut builder = TermBuilder::new(&mut source);
            let items: Vec<Term> = (0..40).map(|i| Term::small(i).unwrap()).collect();
            builder.list_from_slice(&items)
        };
        let object = TermBuilder::new(&mut source).tuple2(Term::small(1).unwrap(), list);
        let mut stored = StoredTerm::copy_for_table::<()>(None, object, false, 1);
        let expected = arinsal_term::size_object(object);
        let own = stored.term();
        let replacement = StoredTerm::copy_for_table(None, own, false, 1);
        stored.replace_row(replacement);
        let mut out = VecHeap::new();
        let copy = stored.copy_out(1, 0, &mut out).unwrap();
        assert_eq!(arinsal_term::size_object(copy), expected);
        assert!(arinsal_term::exact_eq(copy, object));
    });
}

/// `copy_shallow` of a stored block equals the structural copy for every term kind,
/// including those whose owners it links into the destination (reference-counted binaries).
#[test]
fn shallow_copy_out_matches_structural_copy() {
    crate::nif_test_support::run_on_normal_scheduler(|| {
        use arinsal_term::{ExportEntry, FunEntry};
        use std::sync::Arc;
        let module = global_atoms().intern("erlang").unwrap();
        let function = global_atoms().intern("length").unwrap();
        let fun_entry = Arc::new(FunEntry {
            dispatch_target: Default::default(),
            pend_purge_address: Default::default(),
            module,
            arity: 1,
            index: 3,
            uniq: [7; 16],
            old_uniq: 9,
            old_index: 2,
        });
        let key = Term::small(1).unwrap();
        let mut source = VecHeap::new();
        let mut cases: Vec<(&str, Term, bool)> = Vec::new();
        macro_rules! object {
            ($name:expr, $shallow:expr, |$b:ident| $element:expr) => {{
                let element = {
                    let mut $b = TermBuilder::new(&mut source);
                    $element
                };
                let object = TermBuilder::new(&mut source).tuple2(key, element);
                cases.push(($name, object, $shallow));
            }};
        }
        object!("immediates", true, |b| b
            .tuple2(Term::small(7).unwrap(), Term::NIL));
        object!("list", true, |b| b.list_from_slice(&[
            Term::small(1).unwrap(),
            Term::small(2).unwrap()
        ]));
        object!("float", true, |b| b.float(1.5));
        object!("bignum", true, |b| b.int_from_i128(1 << 100));
        object!("heap binary", true, |b| b.binary(b"abc"));
        object!("refc binary", true, |b| b.binary(&[7u8; 200]));
        object!("ordinary reference", true, |b| b.local_ref([1, 2, 3]));
        object!("flatmap", true, |b| {
            let inner = b.tuple(&[Term::small(5).unwrap()]);
            b.flatmap_from_pairs(&[(Term::small(1).unwrap(), inner)])
                .unwrap()
        });
        object!("nested", true, |b| {
            let inner = b.tuple2(Term::small(5).unwrap(), Term::NIL);
            let list = b.list_from_slice(&[inner, Term::small(9).unwrap()]);
            b.tuple2(list, inner)
        });
        object!("empty tuple", true, |b| b.tuple(&[]));
        object!("local fun", true, |b| b
            .local_fun(&fun_entry, &[Term::small(42).unwrap()]));
        object!("export fun", true, |b| {
            b.export_fun(Arc::new(ExportEntry::new(module, function, 1)))
        });
        for (name, object, shallow) in cases {
            let stored = StoredTerm::copy_for_table::<()>(None, object, false, 1);
            similar_asserts::assert_eq!(
                arinsal_term::shallow_copyable(stored.term(), stored.words()),
                shallow,
                "{name}: self-contained row"
            );
            let mut out = VecHeap::new();
            let copy = stored.copy_out(1, 0, &mut out).unwrap();
            assert_eq!(
                arinsal_term::to_owned(copy).unwrap(),
                arinsal_term::to_owned(object).unwrap(),
                "{name}"
            );
            assert!(exact_eq(copy, object), "{name}: exact equality");
            if shallow {
                let mut reserved = VecHeap::new();
                stored.copy_out(1, 0, &mut reserved).unwrap();
                assert_eq!(
                    reserved.used_words(),
                    stored.term_size_words(),
                    "{name}: reserved words"
                );
            }
        }
    });
}

#[test]
fn dbterm_layout_matches_erts_word_sizes() {
    use std::mem::size_of;
    crate::nif_test_support::start_nif_test_scheduler();
    similar_asserts::assert_eq!(size_of::<StoredTerm>(), 16);
    similar_asserts::assert_eq!(size_of::<HashPrefix>(), 16);
    similar_asserts::assert_eq!(size_of::<TreePrefix>(), 24);
    similar_asserts::assert_eq!(size_of::<dbterm::Node<HashPrefix>>(), 32);
    similar_asserts::assert_eq!(size_of::<dbterm::Node<TreePrefix>>(), 40);
    similar_asserts::assert_eq!(size_of::<Option<HashDbTerm>>(), 8);
    similar_asserts::assert_eq!(size_of::<Option<TreeDbTerm>>(), 8);

    let mut prefix = <HashPrefix as dbterm::Prefix>::empty();
    similar_asserts::assert_eq!(prefix.hvalue(), 0);
    assert!(!prefix.pseudo_deleted());
    prefix.set_hvalue((1u64 << 63) - 1);
    prefix.set_pseudo_deleted(true);
    similar_asserts::assert_eq!(prefix.hvalue(), (1u64 << 63) - 1);
    assert!(prefix.pseudo_deleted());
    prefix.set_pseudo_deleted(false);
    similar_asserts::assert_eq!(prefix.hvalue(), (1u64 << 63) - 1);
    assert!(!prefix.pseudo_deleted());

    // erl_alloc.c::reply_alloc_info samples active allocator instances on their owner.
    // Scheduler 1 is the only owner in the standalone test scheduler.
    let [before, after_hash, after_tree, after_drop] =
        crate::nif_test_support::run_on_normal_scheduler(|| {
            let mut heap = VecHeap::new();
            let pair = TermBuilder::new(&mut heap)
                .tuple2(Term::small(1).unwrap(), Term::small(2).unwrap());
            let before = arinsal_alloc::typed::ets_allocation_bytes();
            let hash_row = StoredTerm::copy_for_table::<HashPrefix>(None, pair, false, 1);
            let after_hash = arinsal_alloc::typed::ets_allocation_bytes();
            let tree_row = StoredTerm::copy_for_table::<TreePrefix>(None, pair, false, 1);
            let after_tree = arinsal_alloc::typed::ets_allocation_bytes();
            drop((hash_row, tree_row));
            let after_drop = arinsal_alloc::typed::ets_allocation_bytes();
            [before, after_hash, after_tree, after_drop]
        });
    similar_asserts::assert_eq!(after_hash - before, 64);
    similar_asserts::assert_eq!(after_tree - after_hash, 72);
    similar_asserts::assert_eq!(after_drop, before);
}

/// `matchPushExpr` copies an expanded row word by word, `size_object` words of it: the decoder
/// must fill exactly that many, with every pointer inside them but those to the empty tuple.
#[test]
fn an_expanded_row_fills_its_block() {
    crate::nif_test_support::run_on_normal_scheduler(|| {
        use arinsal_term::{ExportEntry, VecHeap};
        let module = global_atoms().intern("erlang").unwrap();
        let function = global_atoms().intern("length").unwrap();
        let mut source = VecHeap::new();
        let mut b = TermBuilder::new(&mut source);
        let empty = arinsal_maps::erts_empty_map();
        let export = b.export_fun(std::sync::Arc::new(ExportEntry::new(module, function, 1)));
        let one = Term::small(1).unwrap();
        let elements = [
            empty,
            b.tuple2(empty, empty),
            b.cons(empty, empty),
            b.flatmap_from_pairs(&[(one, empty)]).unwrap(),
            b.flatmap_from_pairs(&[(empty, one)]).unwrap(),
            b.tuple(&[]),
            export,
            b.tuple2(export, empty),
            b.cons(export, export),
        ];
        for element in elements {
            let object = TermBuilder::new(&mut source).tuple(&[one, element, element]);
            let stored = StoredTerm::copy_for_table::<()>(None, object, true, 1);
            let row = dbterm::TmpDbTerm::new(&stored, 1, 0).unwrap();
            let row = row.dbterm();
            let words = arinsal_term::size_object(row.term());
            similar_asserts::assert_eq!(words, stored.term_size_words());
            assert!(
                arinsal_term::shallow_copyable(row.term(), row.words()),
                "{:?}: a pointer out of the expanded row",
                arinsal_term::to_owned(element)
            );
            assert!(exact_eq(row.term(), object));
        }
    });
}

//! Tests of the hash table storage.
//! Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.

use super::fixed_deletions::add_fixed_deletion;
use super::{HashBucket, HashNode, HashStorage};
use crate::db::dbterm::raw_lockless::HashWriter;
use crate::db::flxctr::FlxCtr;
use crate::db::raw::hash_table::{RESIZE_GROW, RESIZE_NORMAL, RESIZE_SHRINK};
use crate::db::{DB_FINE_LOCKED, DB_FINE_LOCKED_AUTO, DB_FREQ_READ, HashDbTerm};
use similar_asserts::assert_eq;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn adaptive_hash_locks_keep_bucket_addresses_and_item_counters() {
    // The fine locks are frequent-read rwlocks, sized by the late-init topology as in erts.
    crate::nif_test_support::start_nif_test_scheduler();
    let counters = FlxCtr::new(true);
    let mut storage = HashStorage::new();
    storage.db_create_hash(
        &counters,
        crate::db::DB_SET | DB_FINE_LOCKED | DB_FINE_LOCKED_AUTO | DB_FREQ_READ,
        0,
    );
    let bucket = std::ptr::from_mut(storage.segtab.bucket_exclusive(11));
    storage.add_items(&counters, 11, 3);
    let request = AtomicUsize::new(RESIZE_NORMAL);

    request.store(RESIZE_GROW, Ordering::Relaxed);
    assert!(
        storage
            .adapt_number_of_locks(&counters, &request, true, true)
            .is_none()
    );
    assert_eq!(storage.lock_count(), 64);
    assert_eq!(request.load(Ordering::Relaxed), RESIZE_NORMAL);

    request.store(RESIZE_GROW, Ordering::Relaxed);
    assert!(
        storage
            .adapt_number_of_locks(&counters, &request, false, true)
            .is_some()
    );
    assert_eq!(storage.lock_count(), 128);
    assert_eq!(
        std::ptr::from_mut(storage.segtab.bucket_exclusive(11)),
        bucket
    );
    assert_eq!(storage.estimated_items(&counters, 11), 192);

    request.store(RESIZE_SHRINK, Ordering::Relaxed);
    assert!(
        storage
            .adapt_number_of_locks(&counters, &request, false, true)
            .is_some()
    );
    assert_eq!(storage.lock_count(), 64);
    assert_eq!(
        std::ptr::from_mut(storage.segtab.bucket_exclusive(11)),
        bucket
    );
    assert_eq!(storage.estimated_items(&counters, 11), 192);
}

/// Lookups without a lock load these types while a writer has `&mut` to them, which only a
/// type that is not `Unpin` allows: the call below is ambiguous for any other.
#[test]
fn types_that_lookups_share_with_writers_are_pinned() {
    trait Pinned<Case> {
        fn check() {}
    }
    impl<T> Pinned<()> for T {}
    impl<T: Unpin> Pinned<bool> for T {}

    <HashStorage as Pinned<_>>::check();
    <HashBucket as Pinned<_>>::check();
    <HashNode as Pinned<_>>::check();
    <Option<HashDbTerm> as Pinned<_>>::check();
}

#[test]
fn unfix_restores_and_restarts_a_fixdel_tail() {
    crate::nif_test_support::start_nif_test_scheduler();
    let counters = FlxCtr::new(false);
    let mut storage = HashStorage::new();
    storage.db_create_hash(&counters, crate::db::DB_SET, 0);
    let mem_before = counters.read_approx(crate::db::MEM_COUNTER_ID);
    let table_memory = || counters.read_approx(crate::db::MEM_COUNTER_ID) - mem_before;
    let misc_before = crate::db::erts_get_ets_misc_mem_size();
    // The test thread is no scheduler, so it allocates on instance 0; the scheduler
    // instances are owned by their live threads and cannot be read from here.
    let short_lived_bytes = || {
        let info = arinsal_alloc::typed::allocator_info("sl_alloc", 0, false).unwrap();
        info.mbcs.blocks_size() + info.sbcs.blocks_size()
    };
    let short_lived_before = short_lived_bytes();
    assert!(!add_fixed_deletion(&storage.fixdel, &counters, 0, || 1, 1,));
    similar_asserts::assert_eq!(table_memory(), 0);
    similar_asserts::assert_eq!(crate::db::erts_get_ets_misc_mem_size(), misc_before);
    similar_asserts::assert_eq!(short_lived_bytes(), short_lived_before);

    assert!(add_fixed_deletion(&storage.fixdel, &counters, 0, || 1, 0,));
    storage.unfix(HashWriter::exclusive(&counters), || true);
    similar_asserts::assert_eq!(table_memory(), 16);
    similar_asserts::assert_eq!(crate::db::erts_get_ets_misc_mem_size() - misc_before, 16);
    assert!(short_lived_bytes() >= short_lived_before + 16);

    let mut checks = 0;
    storage.unfix(HashWriter::exclusive(&counters), || {
        checks += 1;
        checks == 1
    });
    similar_asserts::assert_eq!(table_memory(), 0);
    similar_asserts::assert_eq!(crate::db::erts_get_ets_misc_mem_size(), misc_before);
    similar_asserts::assert_eq!(short_lived_bytes(), short_lived_before);
    assert!(storage.fixdel.head_mut().is_none());
}

/// `ets:info(T, stats)` beside a process that inserts can load `nslots` before a segment is added
/// and `nactive` after it. Only in a table that is being emptied is the smaller `nslots` true.
#[test]
fn a_growing_table_is_not_taken_for_one_that_is_being_emptied() {
    use crate::db::{NewTable, Protection, TableGuard, TableOptions, TableType, WriteConcurrency};
    use arinsal_term::{Term, TermBuilder, VecHeap};
    crate::nif_test_support::run_on_normal_scheduler(|| {
        let options = TableOptions {
            name: arinsal_term::atoms::TRUE,
            named_table: false,
            table_type: TableType::Set,
            keypos: 1,
            protection: Protection::Public,
            owner: Term::NIL,
            read_concurrency: false,
            write_concurrency: WriteConcurrency::Disabled,
            decentralized_counters: false,
            compressed: false,
        };
        let table = std::mem::ManuallyDrop::new(NewTable::new(options, [0, 1, 2]));
        let table = table.0.table();
        let mut heap = VecHeap::new();
        let row = TermBuilder::new(&mut heap).tuple(&[Term::small(1).unwrap()]);
        let mut guard = TableGuard::Write(table.write());
        (table.common().meth.db_put)(&mut guard, row, false, &mut 0).unwrap();
        drop(guard);
        let nslots = table.read().hash().nslots.swap(255, Ordering::Relaxed);
        for busy in [false, true] {
            table.write().set_busy(busy);
            let stats = super::db_calc_stats_hash(&table.read());
            assert_eq!(stats.max_chain_len, usize::from(!busy));
        }
        table.write().set_busy(false);
        table.read().hash().nslots.store(nslots, Ordering::Relaxed);
    });
}

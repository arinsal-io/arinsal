//! Tests of the ETS tables.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::{LOOKUPS_NONE, NewTable, Protection, TableOptions, TableType, WriteConcurrency};
use arinsal_term::Term;
use std::sync::atomic::Ordering as AtomicOrdering;

/// The one that frees a deleted table walks and frees its rows without a lock and without
/// waiting for lookups, so a late first lookup of a scheduler may not begin.
#[test]
fn a_deleted_table_is_not_shared_with_lookups() {
    crate::nif_test_support::run_on_normal_scheduler(|| {
        for deleted in [false, true] {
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
            if deleted {
                table.common().hide_from_lookups();
            }
            table.share_lookups();
            let lookups = table.common().lookups.load(AtomicOrdering::Relaxed);
            assert_eq!(lookups == LOOKUPS_NONE, deleted);
        }
    });
}

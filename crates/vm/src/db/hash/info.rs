//! Statistics, printing and off-heap traversal of a hash table.
//! Port of erts/emulator/beam/erl_db_hash.c (db_calc_stats_hash, db_print_hash, db_foreach_offheap_hash), OTP-29.1.1.

use super::{HashStorage, RawHashIter};
use crate::db::TableReadGuard;
use std::sync::atomic::Ordering;

/// The result of `db_calc_stats_hash`.
// Port of erts/emulator/beam/erl_db_hash.h (DbHashStats), OTP-29.1.1.
pub(in crate::db) struct DbHashStats {
    pub(in crate::db) avg_chain_len: f32,
    pub(in crate::db) std_dev_chain_len: f32,
    pub(in crate::db) std_dev_expected: f32,
    pub(in crate::db) max_chain_len: usize,
    pub(in crate::db) min_chain_len: usize,
    pub(in crate::db) kept_items: usize,
}

/// `db_print` of `db_hash`: the chain statistics and, with `show`, every bucket.
// Port of erts/emulator/beam/erl_db_hash.c (db_print_hash), OTP-29.1.1.
pub(in crate::db) fn db_print_hash(
    to: &mut dyn std::io::Write,
    show: bool,
    tb: &TableReadGuard<'_>,
) {
    use crate::erl_printf::{erts_print, erts_print_term, erts_printf_buf, erts_println};
    let storage = tb.hash();
    erts_println!(to, "Buckets: {}", storage.nactive());
    let stats = storage.db_calc_stats_hash();
    erts_println!(
        to,
        "Chain Length Avg: {:.6}",
        f64::from(stats.avg_chain_len)
    );
    erts_println!(to, "Chain Length Max: {}", stats.max_chain_len);
    erts_println!(to, "Chain Length Min: {}", stats.min_chain_len);
    erts_println!(
        to,
        "Chain Length Std Dev: {:.6}",
        f64::from(stats.std_dev_chain_len)
    );
    erts_println!(
        to,
        "Chain Length Expected Std Dev: {:.6}",
        f64::from(stats.std_dev_expected)
    );
    if tb.is_fixed() {
        erts_println!(to, "Fixed: {}", stats.kept_items);
    } else {
        erts_println!(to, "Fixed: false");
    }
    if !show {
        return;
    }
    let keypos = tb.keypos();
    let compressed = tb.db_table().is_compressed();
    for slot in 0..storage.nactive() {
        storage.with_bucket(slot, |bucket| {
            let mut list = bucket.head.as_deref();
            if list.is_none() {
                return;
            }
            erts_print!(to, "{slot}: [");
            while let Some(node) = list {
                if node.prefix.pseudo_deleted() {
                    erts_printf_buf(to, b"*");
                }
                if compressed {
                    erts_printf_buf(to, b"key=");
                    erts_print_term(to, node.key(keypos), -1);
                } else {
                    let obj = crate::db::raw::hash_table::uncompressed_dbterm_tuple(node);
                    erts_print_term(to, obj, -1);
                }
                list = node.prefix.next.as_deref();
                if list.is_some() {
                    erts_printf_buf(to, b",");
                }
            }
            erts_printf_buf(to, b"]\n");
        });
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (db_foreach_offheap_hash), OTP-29.1.1.
pub(in crate::db) fn db_foreach_offheap_hash(tb: &TableReadGuard<'_>, func: &mut dyn FnMut(usize)) {
    let hash = tb.hash();
    let nactive = hash.nactive();
    let nslots = hash.nslots.load(Ordering::Relaxed);
    if nactive > nslots {
        debug_assert_eq!(tb.common().status.get() & crate::db::DB_PROTECTION, 0);
    }
    for slot in 0..nactive.min(nslots) {
        let lock = hash.locks.read_thread_safe(slot);
        let mut row = hash.segtab.bucket(slot, &lock).head.as_deref();
        while let Some(node) = row {
            func(node.data.first_oh());
            row = node.prefix.next.as_deref();
        }
    }
}

impl HashStorage {
    /// The chain statistics of the active buckets.
    // Port of erts/emulator/beam/erl_db_hash.c (db_calc_stats_hash), OTP-29.1.1.
    pub(in crate::db) fn db_calc_stats_hash(&self) -> DbHashStats {
        let (lengths, kept_items) = self.chain_lengths();
        let sum: usize = lengths.iter().sum();
        let sq_sum: usize = lengths.iter().map(|length| length * length).sum();
        // The moments are C floats; the expected deviation is double `sqrt` stored in a float.
        let nactive = self.nactive() as f32;
        let avg_chain_len = sum as f32 / nactive;
        let std_dev_chain_len = ((sq_sum as f32 - avg_chain_len * sum as f32) / nactive).sqrt();
        let std_dev_expected =
            (f64::from(avg_chain_len) * (1.0 - 1.0 / f64::from(nactive))).sqrt() as f32;
        DbHashStats {
            avg_chain_len,
            std_dev_chain_len,
            std_dev_expected,
            max_chain_len: lengths.iter().copied().max().unwrap_or(0),
            min_chain_len: lengths.iter().copied().min().unwrap_or(0),
            kept_items,
        }
    }

    /// Chain length and number of pseudo-deleted objects of every bucket.
    // Port of erts/emulator/beam/erl_db_hash.c (db_calc_stats_hash), OTP-29.1.1.
    pub(super) fn chain_lengths(&self) -> (Vec<usize>, usize) {
        let mut kept = 0;
        // db_print_hash: "If crash dumping we set table to thread safe in order to avoid
        // taking any locks".
        let thread_safe = crate::erl_crash_dump::erts_is_crash_dumping();
        let lengths = (0..self.nactive())
            .map(|slot| {
                self.with_bucket_rlock(slot, thread_safe, |bucket| {
                    let mut length = 0;
                    for node in (RawHashIter {
                        next: bucket.head.as_deref(),
                    }) {
                        length += 1;
                        kept += usize::from(node.prefix.pseudo_deleted());
                    }
                    length
                })
                .unwrap_or(0)
            })
            .collect();
        (lengths, kept)
    }
}

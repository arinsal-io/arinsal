//! Statistics, printing and off-heap traversal of a hash table.
//! Port of erts/emulator/beam/erl_db_hash.c (db_calc_stats_hash, db_print_hash, db_foreach_offheap_hash), OTP-29.1.1.

use super::{HashStorage, RawHashIter};
use crate::db::raw::hash_table::HashReadLock;
use crate::db::{DB_PROTECTION, TableReadGuard};
use std::sync::atomic::Ordering;

/// The result of `db_calc_stats_hash`.
// Port of erts/emulator/beam/erl_db_hash.h (DbHashStats), OTP-29.1.1.
#[derive(Default)]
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
    let stats = db_calc_stats_hash(tb);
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
    for slot in 0.. {
        let lock = storage.rlock_print(slot);
        if slot >= storage.nactive() {
            break;
        }
        let mut list = storage.segtab.bucket(slot, &lock).head.as_deref();
        if list.is_none() {
            continue;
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
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (db_foreach_offheap_hash), OTP-29.1.1.
pub(in crate::db) fn db_foreach_offheap_hash(tb: &TableReadGuard<'_>, func: &mut dyn FnMut(usize)) {
    let hash = tb.hash();
    let nactive = hash.nactive();
    let nslots = hash.nslots.load(Ordering::Relaxed);
    if nactive > nslots {
        debug_assert_eq!(tb.common().status.get() & DB_PROTECTION, 0);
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
    /// `RLOCK_HASH` of a walk that may run while crash dumping. The table then counts as thread
    /// safe "in order to avoid taking any locks".
    // Port of erts/emulator/beam/erl_db_hash.c (db_print_hash), OTP-29.1.1.
    fn rlock_print(&self, slot: usize) -> HashReadLock<'_> {
        if crate::erl_crash_dump::erts_is_crash_dumping() {
            self.locks.read_thread_safe(slot)
        } else {
            self.locks.read(slot)
        }
    }
}

/// The chain statistics of the active buckets.
// Port of erts/emulator/beam/erl_db_hash.c (db_calc_stats_hash), OTP-29.1.1.
pub(in crate::db) fn db_calc_stats_hash(tb: &TableReadGuard<'_>) -> DbHashStats {
    let storage = tb.hash();
    // Only a table without access is being emptied. In others `nslots` is not compared: a table
    // that grows or shrinks meanwhile stores it at another moment than `nactive`.
    if tb.common().status.get() & DB_PROTECTION == 0
        && storage.nslots.load(Ordering::Relaxed) < storage.nactive()
    {
        return DbHashStats::default();
    }
    let (mut sum, mut sq_sum, mut kept_items) = (0, 0, 0);
    let (mut min_chain_len, mut max_chain_len) = (usize::MAX, 0);
    let mut ix = 0;
    let mut lock = storage.rlock_print(ix);
    loop {
        let mut len = 0;
        for node in (RawHashIter {
            next: storage.segtab.bucket(ix, &lock).head.as_deref(),
        }) {
            len += 1;
            kept_items += usize::from(node.prefix.pseudo_deleted());
        }
        sum += len;
        sq_sum += len * len;
        min_chain_len = min_chain_len.min(len);
        max_chain_len = max_chain_len.max(len);
        match storage.next_slot_rlock(ix, &mut lock, |ix| storage.rlock_print(ix)) {
            Some(next) => ix = next,
            None => break,
        }
    }
    // The moments are C floats; the expected deviation is double `sqrt` stored in a float.
    let nactive = storage.nactive() as f32;
    let avg_chain_len = sum as f32 / nactive;
    // C compilers contract `sq_sum - avg_chain_len * sum` where the baseline of the processor
    // has a fused multiply-add: on arm64, not on x86-64.
    let squares = if cfg!(target_arch = "aarch64") {
        (-avg_chain_len).mul_add(sum as f32, sq_sum as f32)
    } else {
        sq_sum as f32 - avg_chain_len * sum as f32
    };
    let std_dev_chain_len = (squares / nactive).sqrt();
    let std_dev_expected =
        (f64::from(avg_chain_len) * (1.0 - 1.0 / f64::from(nactive))).sqrt() as f32;
    DbHashStats {
        avg_chain_len,
        std_dev_chain_len,
        std_dev_expected,
        max_chain_len,
        min_chain_len,
        kept_items,
    }
}

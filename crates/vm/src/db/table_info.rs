//! The accessors of a table behind its read guard and the items of ets:info.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::TableReadGuard;
use super::flxctr;
use super::{
    CounterValues, DB_CA_ORDERED_SET, DB_DELETE, DB_EXPLICIT_LOCK_GRANULARITY, DB_FINE_LOCKED,
    DB_FINE_LOCKED_AUTO, DB_FREQ_READ, DB_ORDERED_SET, DB_PRIVATE, DB_PROTECTED, DB_PROTECTION,
    DB_PUBLIC, DB_SET, DbTableCommon, EtsError, MEM_COUNTER_ID, NITEMS_COUNTER_ID, Protection,
    TableType, WriteConcurrency, memory_words_of,
};
use crate::erl_time_sup;
use arinsal_term::{Atom, HeapAlloc, Term, TermBuilder, VecHeap, atoms, global_atoms};
use std::sync::atomic::Ordering as AtomicOrdering;

impl TableReadGuard<'_> {
    pub(super) fn fixed_count(&self) -> usize {
        self.common().fix_count.load(AtomicOrdering::Acquire)
    }

    pub(crate) fn is_fixed(&self) -> bool {
        self.fixed_count() != 0
    }

    /// Whether `ets_delete_1` has set `DB_DELETE` for this table.
    // Port of erts/emulator/beam/erl_db.c (`db_get_table_aux`, `handle_lacking_permission`), OTP-29.1.1.
    pub fn is_detached(&self) -> bool {
        self.common().status.get() & DB_DELETE != 0
    }

    /// `tb->common.status & what` of `db_get_table_aux`, before inspecting the caller or the
    /// transition state.
    // Port of erts/emulator/beam/erl_db.c (db_get_table_aux), OTP-29.1.1.
    #[inline]
    pub fn permits_access(&self, what: u32) -> bool {
        self.common().status.get() & what != 0
    }

    /// The owner, read under the table lock.
    pub fn owner(&self) -> Term {
        self.common().owner.get()
    }

    /// `tb->common.heir`: an internal pid or `none`, read under the table lock.
    pub fn heir(&self) -> Term {
        self.common().heir.get()
    }

    /// `tb->common.heir_started_interval`: the heir's `started_interval` stored by `set_heir`.
    pub fn heir_started_interval(&self) -> u64 {
        self.common().heir_started_interval.get()
    }

    /// `tb->common.heir_data`, unwrapped from its one-tuple `DbTerm` when boxed, as
    /// `give_away_to_heir` reads it; `THE_NON_VALUE` for `{heir, Pid}`.
    // Port of erts/emulator/beam/erl_db.c (give_away_to_heir), OTP-29.1.1.
    pub fn heir_data_term(&self) -> Term {
        self.heir_data().term()
    }

    /// The table's current protection, read under the table lock.
    pub fn protection(&self) -> Protection {
        match self.common().status.get() & DB_PROTECTION {
            DB_PRIVATE => Protection::Private,
            DB_PROTECTED => Protection::Protected,
            DB_PUBLIC => Protection::Public,
            _ => unreachable!("table protection requires an accessible table"),
        }
    }

    /// The creation flag for frequent readers.
    pub fn read_concurrency(&self) -> bool {
        self.common().r#type & DB_FREQ_READ != 0
    }

    /// The creation flags for concurrent writes.
    pub fn write_concurrency(&self) -> WriteConcurrency {
        match self.common().r#type
            & (DB_FINE_LOCKED | DB_FINE_LOCKED_AUTO | DB_EXPLICIT_LOCK_GRANULARITY)
        {
            DB_FINE_LOCKED => WriteConcurrency::Enabled,
            bits if bits == DB_FINE_LOCKED | DB_FINE_LOCKED_AUTO => WriteConcurrency::Auto,
            bits if bits == DB_FINE_LOCKED | DB_EXPLICIT_LOCK_GRANULARITY => {
                WriteConcurrency::Fixed(self.hash().lock_count())
            }
            _ => WriteConcurrency::Disabled,
        }
    }

    /// The table type, which is immutable after creation.
    #[inline]
    pub fn table_type(&self) -> TableType {
        self.db_table().table_type()
    }

    /// `tb->common.status & (DB_SET | DB_ORDERED_SET | DB_CA_ORDERED_SET)`: at most one object
    /// per key, as `do_update_counter` and `do_update_element` require.
    #[inline(always)]
    pub fn is_set_status(&self) -> bool {
        self.common().r#type & (DB_SET | DB_ORDERED_SET | DB_CA_ORDERED_SET) != 0
    }

    /// The one-based, immutable key position.
    #[inline]
    pub fn keypos(&self) -> usize {
        self.db_table().keypos()
    }

    /// The table's `common.counters` (`DbTable.common.counters`).
    pub fn counters(&self) -> &flxctr::FlxCtr {
        &self.common().counters
    }

    /// `ets:info(T, memory)`: the table's byte counter in words.
    // Port of erts/emulator/beam/erl_db.c (table_info: am_memory), OTP-29.1.1.
    pub fn memory_words(&self) -> usize {
        memory_words_of(self.counters().read_approx(MEM_COUNTER_ID)).max(0) as usize
    }

    /// Return one `ets:info/2` value.
    pub fn info_item<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Atom,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        self.info_item_with_counters(common, key, dst, None)
    }

    /// `table_info` of `erl_db.c`, with `size` and `memory` taken from a counter snapshot
    /// (`ets_info_1/2` read them from `erts_flxctr_snapshot`, not from the table).
    pub fn info_item_with_counters<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Atom,
        dst: &mut H,
        counters: Option<CounterValues>,
    ) -> Result<Term, EtsError> {
        use arinsal_term::atoms;
        let bool_term = |value: bool| Term::atom(if value { atoms::TRUE } else { atoms::FALSE });
        let int_term = |value: usize, dst: &mut H| -> Result<Term, EtsError> {
            // Port of erts/emulator/beam/big.c (erts_make_integer), OTP-29.1.1.
            if let Ok(value) = i64::try_from(value)
                && let Some(term) = Term::small(value)
            {
                return Ok(term);
            }
            Ok(TermBuilder::new(dst).int_from_i128(value as i128))
        };
        match key {
            atoms::ID => Ok(common.tid_term(dst)),
            atoms::NAME => Ok(Term::atom(common.the_name())),
            atoms::TYPE => Ok(Term::atom(match self.table_type() {
                TableType::Set => atoms::SET,
                TableType::OrderedSet => atoms::ORDERED_SET,
                TableType::Bag => atoms::BAG,
                TableType::DuplicateBag => atoms::DUPLICATE_BAG,
            })),
            atoms::KEYPOS => Ok(Term::make_small(i64::from(common.keypos))),
            atoms::PROTECTION => Ok(Term::atom(match self.protection() {
                Protection::Private => atoms::PRIVATE,
                Protection::Protected => atoms::PROTECTED,
                Protection::Public => atoms::PUBLIC,
            })),
            atoms::OWNER => Ok(self.owner()),
            // Port of erts/emulator/beam/erl_db.c (table_info), OTP-29.1.1.
            atoms::HEIR => Ok(self.heir()),
            atoms::SIZE => match counters {
                Some(counters) => int_term(counters.size as usize, dst),
                // `(Uint) DB_GET_APPROX_NITEMS(tb)`: a hash counter pushed below zero by
                // pseudo-deleted siblings (db_take_hash) wraps.
                None => int_term(self.counters().read_approx(NITEMS_COUNTER_ID) as usize, dst),
            },
            atoms::MEMORY => match counters {
                Some(counters) => {
                    int_term(memory_words_of(counters.memory_bytes).max(0) as usize, dst)
                }
                None => int_term(self.memory_words(), dst),
            },
            // Port of erts/emulator/beam/erl_db.c (table_info: `ret = erts_this_dist_entry->sysname`).
            atoms::NODE => Ok(Term::atom(arinsal_term::this_node().0)),
            atoms::NAMED_TABLE => Ok(bool_term(self.db_table().is_named())),
            atoms::READ_CONCURRENCY => Ok(bool_term(self.read_concurrency())),
            atoms::WRITE_CONCURRENCY if self.protection() == Protection::Private => {
                Ok(Term::atom(atoms::FALSE))
            }
            atoms::WRITE_CONCURRENCY => Ok(match self.write_concurrency() {
                WriteConcurrency::Disabled => Term::atom(atoms::FALSE),
                WriteConcurrency::Enabled => Term::atom(atoms::TRUE),
                WriteConcurrency::Auto => Term::atom(atoms::AUTO),
                WriteConcurrency::Fixed(count) => {
                    let count = int_term(count, dst)?;
                    TermBuilder::new(dst)
                        .tuple2(Term::atom(atoms::DEBUG_HASH_FIXED_NUMBER_OF_LOCKS), count)
                }
            }),
            atoms::DECENTRALIZED_COUNTERS => Ok(bool_term(self.counters().is_decentralized())),
            atoms::COMPRESSED => Ok(bool_term(self.db_table().is_compressed())),
            // For debugging purposes: print_table(ERTS_PRINT_STDOUT, NULL, true, tb).
            atoms::DATA => {
                let mut out = Vec::new();
                self.print_table(common, &mut out, true);
                crate::erl_printf::erts_print_stdout(&out);
                Ok(Term::atom(atoms::TRUE))
            }
            // `ERTS_IS_ATOM_STR("fixed", What)` and friends: erts has no `am_*` for the
            // debug items and compares the atom text.
            _ => match global_atoms().text(key) {
                "fixed" => Ok(bool_term(self.is_fixed())),
                "safe_fixed" => Ok(self.fixation_info(common, false, dst)),
                "safe_fixed_monotonic_time" => Ok(self.fixation_info(common, true, dst)),
                "stats" => self.stats_term(dst),
                _ => Err(EtsError::BadArg),
            },
        }
    }

    // Port of erts/emulator/beam/erl_db.c (table_info, fixing_procs_info_op), OTP-29.1.1.
    fn fixation_info<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        monotonic: bool,
        dst: &mut H,
    ) -> Term {
        let state = common.lock_fixation();
        if !self.is_fixed() {
            return Term::atom(arinsal_term::atoms::FALSE);
        }
        let mut processes = Term::NIL;
        state.fixing_procs.foreach(|pid, count| {
            let (entry, cell) = dst.halloc_with_extra(5, 100).split_at(3);
            let entry = entry.tuple2_at(pid, Term::make_small(count as i64));
            processes = cell.cons_at(entry, processes);
        });

        let (hp, time) = if monotonic {
            let time = state.time.monotonic + erl_time_sup::ERTS_MONOTONIC_OFFSET_NATIVE;
            if let Some(small) = Term::small(time) {
                (dst.halloc(3), small)
            } else {
                let (integer, hp) = dst.halloc(5).split_at(2);
                let digits = [time.unsigned_abs()];
                let big = if time < 0 {
                    integer.neg_bignum_prefix_at(1, digits)
                } else {
                    integer.pos_bignum_prefix_at(1, digits)
                };
                (hp, big)
            }
        } else {
            // Port of erts/emulator/beam/erl_time_sup.c (make_timestamp_value), OTP-29.1.1.
            let micros = (state.time.monotonic + state.time.offset) / 1_000;
            let seconds = micros / 1_000_000;
            let mega = micros / 1_000_000_000_000;
            let (timestamp, hp) = dst.halloc(7).split_at(4);
            let timestamp = timestamp.tuple3_at(
                Term::make_small(mega),
                Term::make_small(seconds - mega * 1_000_000),
                Term::make_small(micros - seconds * 1_000_000),
            );
            (hp, timestamp)
        };
        hp.tuple2_at(time, processes)
    }

    /// The `ets:info/1` property list with `size` and `memory` from a counter snapshot.
    pub fn info_list_with_counters<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        dst: &mut H,
        counters: Option<CounterValues>,
    ) -> Result<Term, EtsError> {
        use arinsal_term::atoms;
        let names = [
            atoms::ID,
            atoms::DECENTRALIZED_COUNTERS,
            atoms::READ_CONCURRENCY,
            atoms::WRITE_CONCURRENCY,
            atoms::COMPRESSED,
            atoms::MEMORY,
            atoms::OWNER,
            atoms::HEIR,
            atoms::NAME,
            atoms::SIZE,
            atoms::NODE,
            atoms::NAMED_TABLE,
            atoms::TYPE,
            atoms::KEYPOS,
            atoms::PROTECTION,
        ];
        let mut items = Vec::with_capacity(names.len());
        for name in names {
            let value = self.info_item_with_counters(common, name, dst, counters)?;
            items.push(TermBuilder::new(dst).tuple2(Term::atom(name), value));
        }
        Ok(TermBuilder::new(dst).list_from_iter(items))
    }

    fn stats_term<H: HeapAlloc>(&self, dst: &mut H) -> Result<Term, EtsError> {
        let tb = self.db_table();
        if tb.is_tree_table() {
            Ok(Term::atom(arinsal_term::atoms::FALSE))
        } else if tb.is_catree_table() {
            {
                let (bases, depth) = self.catree().stats();
                let routes = Term::small((bases - 1) as i64).ok_or(EtsError::BadArg)?;
                let bases = Term::small(bases as i64).ok_or(EtsError::BadArg)?;
                let depth = Term::small(depth as i64).ok_or(EtsError::BadArg)?;
                Ok(TermBuilder::new(dst).tuple3(routes, bases, depth))
            }
        } else {
            {
                let storage = self.hash();
                let stats = storage.db_calc_stats_hash();
                let mut builder = TermBuilder::new(dst);
                let avg = builder.float(f64::from(stats.avg_chain_len));
                let standard = builder.float(f64::from(stats.std_dev_chain_len));
                let expected = builder.float(f64::from(stats.std_dev_expected));
                // nlocks is 1 without fine locking and DB_HASH_LOCK_CNT (64) when
                // write_concurrency is true or auto. Port of erl_db_hash.c
                // (db_create_hash) and erl_db_hash.h:54, OTP-29.1.1.
                let locks = if self.write_concurrency() == WriteConcurrency::Disabled {
                    1
                } else {
                    storage.lock_count() as i64
                };
                Ok(builder.tuple(&[
                    Term::small(storage.nactive() as i64).ok_or(EtsError::BadArg)?,
                    avg,
                    standard,
                    expected,
                    Term::small(stats.min_chain_len as i64).unwrap(),
                    Term::small(stats.max_chain_len as i64).unwrap(),
                    Term::small(stats.kept_items as i64).unwrap(),
                    Term::small(locks).unwrap(),
                ]))
            }
        }
    }

    /// The table header, the backend's `db_print` and the table information.
    // Port of erts/emulator/beam/erl_db.c (print_table), OTP-29.1.1.
    pub(super) fn print_table(
        &self,
        common: &DbTableCommon,
        to: &mut dyn std::io::Write,
        show: bool,
    ) {
        use crate::erl_printf::{erts_print_term, erts_printf_buf, erts_println};
        let mut hf = VecHeap::new();
        let tid = if self.db_table().is_named() {
            Term::atom(common.the_name())
        } else {
            common.tid_term(&mut hf)
        };
        erts_printf_buf(to, b"Table: ");
        erts_print_term(to, tid, -1);
        erts_printf_buf(to, b"\nName: ");
        erts_print_term(to, Term::atom(common.the_name()), -1);
        erts_printf_buf(to, b"\n");
        (common.meth.db_print)(to, show, self);
        let counters = self.counters();
        erts_println!(
            to,
            "Objects: {}",
            counters.read_approx(NITEMS_COUNTER_ID) as i32
        );
        let memory = counters.read_approx(MEM_COUNTER_ID) as usize;
        erts_println!(to, "Words: {}", memory.div_ceil(size_of::<u64>()));
        for (label, item) in [
            ("Type", atoms::TYPE),
            ("Protection", atoms::PROTECTION),
            ("Compressed", atoms::COMPRESSED),
            ("Write Concurrency", atoms::WRITE_CONCURRENCY),
            ("Read Concurrency", atoms::READ_CONCURRENCY),
        ] {
            erts_printf_buf(to, label.as_bytes());
            erts_printf_buf(to, b": ");
            if let Ok(value) = self.info_item(common, item, &mut hf) {
                erts_print_term(to, value, -1);
            }
            erts_printf_buf(to, b"\n");
        }
    }
}

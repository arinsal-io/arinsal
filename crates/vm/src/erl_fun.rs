//! Port of erts/emulator/beam/erl_fun.c, OTP-29.1.1.

use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::{AtomicUsize, Ordering};

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::FunEntry;
use arinsal_term::erl_code_staged::{StagedObject, StagedTable, StagedTableStatic};

mod raw;

pub(crate) use raw::erts_get_fun_mfa;

pub(crate) struct Fun;

erts_cache_aligned! {
    static TOTAL_ENTRIES_BYTES: AtomicUsize = AtomicUsize::new(0);
}
// Port of erts/emulator/beam/erl_fun.c (fun_tables, fun_rwmutex), OTP-29.1.1.
erts_cache_aligned! {
    static FUN_TABLES: StagedTableStatic<Fun> = StagedTableStatic::new();
}

impl StagedObject for Fun {
    type Object = FunEntry;
    type Template = FunEntry;
    const TABLE_NAME: &'static str = "fun_staged_index";
    const TABLE_SIZE: i32 = 512;
    const TABLE_LIMIT: i32 = 512 * 1024;
    const OBJECT_ALLOC: ErtsAlcType = ErtsAlcType::EXPORT;
    const TABLE_ALLOC: ErtsAlcType = ErtsAlcType::EXPORT_TABLE;

    fn template(entry: &FunEntry) -> &FunEntry {
        entry
    }

    // Port of erl_fun.c (fun_hash, fun_cmp), OTP-29.1.1.
    fn hash(entry: &FunEntry) -> u64 {
        let first = u64::from_ne_bytes(entry.uniq[..8].try_into().unwrap());
        let second = u64::from_ne_bytes(entry.uniq[8..].try_into().unwrap());
        first ^ second ^ u64::from(entry.index)
    }

    fn matches(template: &FunEntry, entry: &FunEntry) -> bool {
        template.module == entry.module
            && template.index == entry.index
            && template.arity == entry.arity
            && template.uniq == entry.uniq
    }

    // Port of erl_fun.c (fun_init), OTP-29.1.1.
    fn initialize(template: &FunEntry) -> FunEntry {
        let mut entry = template.clone();
        entry.dispatch_target = Default::default();
        entry.pend_purge_address = AtomicUsize::new(0);
        entry
    }

    fn stage(entry: &FunEntry, active: usize, staging: usize) {
        entry.stage_fun_code(active, staging);
    }

    fn entry_bytes() -> Option<&'static AtomicUsize> {
        Some(&TOTAL_ENTRIES_BYTES)
    }
}

/// `erts_fun_info(to, to_arg)`: `fun_staged_info`.
// Port of erts/emulator/beam/erl_fun.c (erts_fun_info), OTP-29.1.1.
pub(crate) fn erts_fun_info(to: &mut impl std::io::Write) {
    table().info(to, crate::erl_crash_dump::erts_is_crash_dumping());
}

/// Persistent `fun_tables` and `fun_rwmutex`.
#[inline(always)]
pub(crate) fn table() -> &'static StagedTable<Fun> {
    FUN_TABLES.get()
}

/// `erts_init_fun_table`: `fun_staged_init`.
// Port of erts/emulator/beam/erl_fun.c (erts_init_fun_table), OTP-29.1.1.
pub(crate) fn erts_init_fun_table() {
    FUN_TABLES.init();
}

/// Bytes occupied by shared fun blobs (`erts_fun_entries_sz`).
pub(crate) fn erts_fun_entries_sz() -> usize {
    TOTAL_ENTRIES_BYTES.load(Ordering::Relaxed)
}

/// Finds or inserts the local fun entry through `fun_staged_upsert`.
// Port of erl_fun.c (erts_fun_entry_put, erts_fun_entry_get_or_make_stub), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_fun_entry_get_or_make_stub(candidate: &FunEntry) -> &'static FunEntry {
    table().upsert(candidate)
}
const _: arinsal_term::raw::ErtsFunEntryGetOrMakeStubFn = erts_fun_entry_get_or_make_stub;

/// `erts_dump_fun_entries(to, to_arg)`: one `=fun` section per entry of the active fun table,
/// in index order (`fun_staged_foreach_active(dump_fun_foreach, ...)`).
// Port of erts/emulator/beam/erl_fun.c (erts_dump_fun_entries, dump_fun_foreach), OTP-29.1.1.
pub(crate) fn erts_dump_fun_entries(to: &mut impl std::io::Write) {
    let code_ix = crate::code_ix::erts_active_code_ix();
    for fe in table().objects(code_ix) {
        crate::erl_printf::erts_printf_buf(to, b"=fun\nModule: ");
        crate::erl_printf::erts_print_term(to, arinsal_term::Term::atom(fe.module), -1);
        // `%d` of the `int`-typed fields.
        crate::erl_printf::erts_println!(
            to,
            "\nUniq: {}\nIndex: {}\nAddress: {:#018x}\nRefc: 1",
            fe.old_uniq as i32,
            fe.old_index as i32,
            fe.dispatch_target.address(code_ix)
        );
    }
}

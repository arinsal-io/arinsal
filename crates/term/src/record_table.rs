//! Port of erts/emulator/beam/erl_record.c, OTP-29.1.1.

use crate::code_ix::{erts_active_code_ix, erts_staging_code_ix};
use crate::erl_code_staged::{StagedObject, StagedTable, StagedTableStatic};
use crate::{Atom, Term, TermError};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Definition of a record as built from its field names, before canonicalisation.
pub struct RecordLayout {
    pub(crate) module: Atom,
    pub(crate) name: Atom,
    pub(crate) exported: bool,
    pub(crate) hash: u32,
    /// `(original index, key)` in atom-index order.
    pub(crate) sorted: Vec<(usize, Atom)>,
    /// Sorted position of every field in definition order.
    pub(crate) order: Vec<usize>,
}

impl RecordLayout {
    /// Validate and sort a record definition's fields, computing its portable hash.
    // Port of erts/emulator/beam/erl_record.c:701-779 and beam_file.c:1100-1250, OTP-29.1.1.
    pub fn new(
        module: Atom,
        name: Atom,
        exported: bool,
        keys: impl Iterator<Item = Atom>,
    ) -> Result<Self, TermError> {
        let keys: Vec<Atom> = keys.collect();
        if keys.len() > (1 << 24) - 2 {
            return Err(TermError::SystemLimit);
        }
        let mut sorted: Vec<(usize, Atom)> = keys.iter().copied().enumerate().collect();
        sorted.sort_by_key(|(_, key)| key.0);
        if sorted.windows(2).any(|pair| pair[0].1 == pair[1].1) {
            return Err(TermError::BadArg);
        }
        let mut order = vec![0; keys.len()];
        for (sorted_index, (original_index, _)) in sorted.iter().enumerate() {
            order[*original_index] = sorted_index;
        }
        // The portable hash covers the keys in definition order.
        let mut temp = vec![0_u64; 4 + keys.len()];
        temp[0] = ((3 + keys.len()) as u64) << 6;
        temp[1] = Term::atom(module).bits();
        temp[2] = Term::atom(name).bits();
        temp[3] = bool_term(exported).bits();
        for (i, key) in keys.iter().enumerate() {
            temp[4 + i] = Term::atom(*key).bits();
        }
        let hash = crate::make_hash2(Term::from_ptr(temp.as_mut_ptr(), 2));
        Ok(Self {
            module,
            name,
            exported,
            hash,
            sorted,
            order,
        })
    }

    /// Visibility atom (`true` or `false`).
    pub fn exported_term(&self) -> Term {
        bool_term(self.exported)
    }

    /// Defining module atom.
    pub fn module(&self) -> Atom {
        self.module
    }

    /// Record name atom.
    pub fn name(&self) -> Atom {
        self.name
    }

    /// Portable definition hash (`make_hash2` over module, name, visibility and definition-order keys).
    pub fn hash(&self) -> u32 {
        self.hash
    }

    /// `(original index, key)` pairs sorted by atom index.
    pub fn sorted(&self) -> &[(usize, Atom)] {
        &self.sorted
    }

    /// Sorted position of every field in definition order.
    pub fn order(&self) -> &[usize] {
        &self.order
    }

    /// Return the module's registered canonical definition tuple when it matches this layout.
    // Port of erts/emulator/beam/erl_record.c:106-153 (erts_canonical_record_def), OTP-29.1.1.
    pub fn canonical_definition(&self) -> Option<Term> {
        canonical_definition(self)
    }
}

fn bool_term(value: bool) -> Term {
    Term::atom(if value {
        crate::atoms::TRUE
    } else {
        crate::atoms::FALSE
    })
}

/// Shared record object (`ErtsRecordEntry`, erl_record.h).
#[repr(C)]
pub struct RecordEntry {
    module: Atom,
    name: Atom,
    definitions: [AtomicU64; crate::ERTS_NUM_CODE_IX],
}

impl RecordEntry {
    fn new(module: Atom, name: Atom) -> Self {
        Self {
            module,
            name,
            definitions: Default::default(),
        }
    }
}

/// The object-specific operations of the native record staged table.
pub struct Record;

impl StagedObject for Record {
    type Object = RecordEntry;
    type Template = RecordEntry;
    const TABLE_NAME: &'static str = "record_staged_index";
    const TABLE_SIZE: i32 = 4000;
    const TABLE_LIMIT: i32 = 512 * 1024;
    const OBJECT_ALLOC: ErtsAlcType = ErtsAlcType::RECORD;
    const TABLE_ALLOC: ErtsAlcType = ErtsAlcType::RECORD_TABLE;

    fn template(record: &RecordEntry) -> &RecordEntry {
        record
    }

    // Port of erl_record.c (record_hash, record_cmp), OTP-29.1.1.
    fn hash(record: &RecordEntry) -> u64 {
        u64::from(record.module.0) * u64::from(record.name.0)
    }

    fn matches(template: &RecordEntry, entry: &RecordEntry) -> bool {
        template.module == entry.module && template.name == entry.name
    }

    // Port of erl_record.c (record_init, record_stage), OTP-29.1.1.
    fn initialize(template: &RecordEntry) -> RecordEntry {
        RecordEntry::new(template.module, template.name)
    }

    fn stage(entry: &RecordEntry, active: usize, staging: usize) {
        let definition = entry.definitions[active].load(Ordering::Relaxed);
        entry.definitions[staging].store(definition, Ordering::Relaxed);
    }

    fn entry_bytes() -> Option<&'static AtomicUsize> {
        None
    }
}

erts_cache_aligned! {
    /// `record_tables` and `record_rwmutex` selected by `erl_record.c`.
    static RECORD_TABLES: StagedTableStatic<Record> = StagedTableStatic::new();
}

/// `erts_record_init_table`: `record_staged_init`, built in place during `erl_init`.
// Port of erts/emulator/beam/erl_record.c (erts_record_init_table), OTP-29.1.1.
pub fn erts_record_init_table() {
    RECORD_TABLES.init();
}

/// `record_tables` and `record_rwmutex`.
pub fn table() -> &'static StagedTable<Record> {
    RECORD_TABLES.get()
}

/// Register the `[Definition | Defaults]` literal of `module:name` in staging.
// Port of erl_record.c (erts_record_put) and jit/asm_load.c (beam_load_finalize_code).
pub fn put_record_definition(module: Atom, name: Atom, cons: Term) {
    let ix = erts_staging_code_ix();
    let entry = table().upsert(&RecordEntry::new(module, name));
    entry.definitions[ix].store(cons.bits(), Ordering::Relaxed);
}

/// Forget every definition of `module` (`erts_record_module_delete`).
pub fn delete_module_record_definitions(module: Atom) {
    let ix = erts_staging_code_ix();
    for entry in table().objects(ix).filter(|entry| entry.module == module) {
        entry.definitions[ix].store(Term::NON_VALUE.bits(), Ordering::Relaxed);
    }
}

/// The registered `[Definition | Defaults]` literal of `module:name`.
pub fn find_record_definition(module: Atom, name: Atom) -> Option<Term> {
    let ix = erts_active_code_ix();
    let entry = table().get(&RecordEntry::new(module, name), ix)?;
    let cons = Term(entry.definitions[ix].load(Ordering::Relaxed));
    (!cons.is_non_value()).then_some(cons)
}

/// Port of erts/emulator/beam/erl_record.c:106-153 (erts_canonical_record_def), OTP-29.1.1:
/// the module's registered definition when it has the same visibility, keys and order.
pub(crate) fn canonical_definition(layout: &RecordLayout) -> Option<Term> {
    let cons = find_record_definition(layout.module, layout.name)?;
    let definition = crate::raw::Cons::try_from(cons).ok()?.head();
    let words = crate::term_sequence(definition)?;
    if words.len() != 5 + layout.sorted.len() || words[4] != layout.exported_term() {
        return None;
    }
    let order = crate::term_sequence(words[0])?;
    if order.len() != layout.order.len()
        || order
            .iter()
            .zip(&layout.order)
            .any(|(have, want)| have.as_small() != Some(*want as i64))
    {
        return None;
    }
    let keys_match = layout
        .sorted
        .iter()
        .zip(&words[5..])
        .all(|((_, key), have)| *have == Term::atom(*key));
    keys_match.then_some(definition)
}

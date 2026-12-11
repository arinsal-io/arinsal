//! The native record BIFs of erl_record.c.
//!
//! Port of erts/emulator/beam/erl_record.c (records_create_4, records_update_4,
//! records_get_2, records_get_module_1, records_get_name_1, records_get_field_names_1,
//! records_is_exported_1, records_get_definition_2), OTP-29.1.1. Each BIF is
//! `bif_table[].f` with `(c_p, reg, I)`.

use crate::natives::bif::{bif_badarg, bif_system_limit};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::raw::{Cons, Tuple, Tuple2, cons_at, proper_list_len};
use arinsal_term::{
    Atom, ErtsCodePtr, HeapAlloc, HeapReservation, Term, TermBuilder, TermKind, atoms,
    find_record_definition, map1_at, record_map_pairs, tuple2_at,
};

enum Fail {
    Badarg,
    SystemLimit,
    Tagged(u64, Term),
}

impl Fail {
    fn into_non_value(self, c_p: *mut ProcessHeader) -> u64 {
        match self {
            Self::Badarg => bif_badarg(c_p),
            Self::SystemLimit => bif_system_limit(c_p),
            Self::Tagged(freason, value) => bif_error_value(c_p, freason, value),
        }
    }
}

/// `BIF_ERROR(c_p, freason)` with `c_p->fvalue` set when erts stores a tagged value.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
fn bif_error_value(c_p: *mut ProcessHeader, freason: u64, fvalue: Term) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    p.heap_mut().abi.exc.freason = freason;
    p.heap_mut().abi.exc.fvalue = fvalue.word();
    arinsal_term::THE_NON_VALUE
}

fn ret(c_p: *mut ProcessHeader, result: Result<Term, Fail>) -> u64 {
    match result {
        Ok(value) => crate::native_hooks::raw(value),
        Err(fail) => fail.into_non_value(c_p),
    }
}

/// Build the nested field identifier used by `EXC_BADFIELD` and `EXC_NOVALUE`.
// Port of erts/emulator/beam/erl_record.c (erl_create_local_native_record, records_create_4,
// records_update_4), OTP-29.1.1.
pub(crate) fn field_id(p: &mut crate::CP<'_>, module: Atom, name: Atom, key: Term) -> Term {
    let hp = p.heap_mut().alloc_halloc(6);
    let record_id = tuple2_at(hp, Term::atom(module), Term::atom(name));
    tuple2_at(hp.wrapping_add(3), record_id, key)
}

/// `records:create/4`.
// Port of erts/emulator/beam/erl_record.c (records_create_4), OTP-29.1.1.
pub(crate) extern "C" fn records_create_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module, name, fs, opts] = crate::bif_table::bif_args::<4>(reg);
    let (Some(module_atom), Some(name_atom)) = (module.as_atom(), name.as_atom()) else {
        return crate::native_hooks::from_raw(bif_error_value(
            c_p,
            arinsal_term::exc::EXC_BADRECORD,
            name,
        ));
    };
    let Ok(options) = arinsal_maps::checked_map(opts) else {
        return crate::native_hooks::from_raw(bif_error_value(
            c_p,
            arinsal_term::exc::EXC_BADMAP,
            opts,
        ));
    };
    crate::native_hooks::from_raw(ret(c_p, create(p, module_atom, name_atom, fs, options)))
}

// Port of erts/emulator/beam/erl_record.c (records_create_4), OTP-29.1.1.
fn create(
    p: &mut crate::CP<'_>,
    module: Atom,
    name: Atom,
    mut fs: Term,
    options: arinsal_maps::CheckedMap,
) -> Result<Term, Fail> {
    if options.size() != 1 {
        return Err(Fail::Badarg);
    }
    let exported = match options
        .get(Term::atom(atoms::IS_EXPORTED))
        .and_then(Term::as_atom)
    {
        Some(atoms::TRUE) => true,
        Some(atoms::FALSE) => false,
        _ => return Err(Fail::Badarg),
    };
    let count = usize::try_from(proper_list_len(fs)).map_err(|_| Fail::Badarg)?;
    let mut parsed = Vec::with_capacity(count);
    while let Some(cell) = Cons::list_val(fs) {
        let pair = Tuple2::try_from(cell.head()).map_err(|_| Fail::Badarg)?;
        let (key, value) = pair.pair();
        let Some(key_atom) = key.as_atom() else {
            let badfield = field_id(p, module, name, key);
            return Err(Fail::Tagged(arinsal_term::exc::EXC_BADFIELD, badfield));
        };
        parsed.push((key_atom, value));
        fs = cell.tail();
    }
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
        .native_record(module, name, exported, &parsed)
        .map_err(|error| match error {
            arinsal_term::TermError::BadArg => Fail::Badarg,
            _ => Fail::SystemLimit,
        })
}

/// `records:update/4`.
// Port of erts/emulator/beam/erl_record.c (records_update_4), OTP-29.1.1.
pub(crate) extern "C" fn records_update_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<4>(reg);
    crate::native_hooks::from_raw(ret(c_p, update(p, &args)))
}

fn update(p: &mut crate::CP<'_>, args: &[Term; 4]) -> Result<Term, Fail> {
    let Some(snapshot) = args[0].record_snapshot() else {
        return Err(Fail::Tagged(arinsal_term::exc::EXC_BADRECORD, args[0]));
    };
    let wildcard = Term::atom(atoms::UNDERSCORE);
    if args[2] != wildcard {
        let (Some(module), Some(name)) = (args[1].as_atom(), args[2].as_atom()) else {
            return Err(Fail::Tagged(arinsal_term::exc::EXC_BADRECORD, args[2]));
        };
        if module != snapshot.module || name != snapshot.name {
            return Err(Fail::Tagged(arinsal_term::exc::EXC_BADRECORD, args[2]));
        }
    }
    if args[3].classify() != TermKind::Map {
        return Err(Fail::Tagged(arinsal_term::exc::EXC_BADMAP, args[3]));
    }
    let mut changes = record_map_pairs(args[3]).ok_or(Fail::Badarg)?;
    if changes.is_empty() {
        return Ok(args[0]);
    }
    // The first leftover key after matching the sorted keys against the record is the
    // reported bad field (erl_record.c:855-931).
    changes.sort_by(|a, b| arinsal_term::flat_key_cmp(a.0, b.0).cmp(&0));
    let mut keys = snapshot.fields.clone();
    keys.sort_by_key(|field| field.0);
    let mut next = 0;
    for key in keys {
        if changes
            .get(next)
            .is_some_and(|(candidate, _)| candidate.as_atom() == Some(key))
        {
            next += 1;
        }
    }
    if let Some((key, _)) = changes.get(next) {
        let badfield = field_id(p, snapshot.module, snapshot.name, *key);
        return Err(Fail::Tagged(arinsal_term::exc::EXC_BADFIELD, badfield));
    }
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
        .update_native_record(
            &snapshot,
            &changes
                .iter()
                .map(|(key, value)| (key.as_atom().unwrap(), *value))
                .collect::<Vec<_>>(),
        )
        .map_err(|_| Fail::Badarg)
}

/// `records:get/2`.
// Port of erts/emulator/beam/erl_record.c (records_get_2), OTP-29.1.1.
pub(crate) extern "C" fn records_get_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key, record] = crate::bif_table::bif_args::<2>(reg);
    let Some(key_atom) = key.as_atom() else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let Some(record) = record.record_snapshot() else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let sorted_index = record
        .fields
        .iter()
        .filter(|field| field.0 < key_atom.0)
        .count();
    crate::native_hooks::from_raw(if record.fields.contains(&key_atom) {
        crate::native_hooks::raw(record.values[sorted_index])
    } else {
        bif_badarg(c_p)
    })
}

/// `records:get_module/1`.
// Port of erts/emulator/beam/erl_record.c (records_get_module_1), OTP-29.1.1.
pub(crate) extern "C" fn records_get_module_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [record] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(match record.record_snapshot() {
        Some(record) => crate::native_hooks::raw(Term::atom(record.module)),
        None => bif_badarg(c_p),
    })
}

/// `records:get_name/1`.
// Port of erts/emulator/beam/erl_record.c (records_get_name_1), OTP-29.1.1.
pub(crate) extern "C" fn records_get_name_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [record] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(match record.record_snapshot() {
        Some(record) => crate::native_hooks::raw(Term::atom(record.name)),
        None => bif_badarg(c_p),
    })
}

/// `records:get_field_names/1`.
// Port of erts/emulator/beam/erl_record.c (records_get_field_names_1), OTP-29.1.1.
pub(crate) extern "C" fn records_get_field_names_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [record] = crate::bif_table::bif_args::<1>(reg);
    let Some(snapshot) = record.record_snapshot() else {
        return crate::native_hooks::from_raw(bif_error_value(
            c_p,
            arinsal_term::exc::EXC_BADRECORD,
            record,
        ));
    };
    let hp = p.heap_mut().alloc_halloc(2 * snapshot.fields.len());
    let mut list = Term::NIL;
    for (index, key) in snapshot.fields.into_iter().rev().enumerate() {
        list = cons_at(hp.wrapping_add(2 * index), Term::atom(key), list);
    }
    crate::native_hooks::from_raw(crate::native_hooks::raw(list))
}

/// `records:is_exported/1`.
// Port of erts/emulator/beam/erl_record.c (records_is_exported_1), OTP-29.1.1.
pub(crate) extern "C" fn records_is_exported_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [record] = crate::bif_table::bif_args::<1>(reg);
    let Some(snapshot) = record.record_snapshot() else {
        return crate::native_hooks::from_raw(bif_error_value(
            c_p,
            arinsal_term::exc::EXC_BADRECORD,
            record,
        ));
    };
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(
        if snapshot.is_exported {
            atoms::TRUE
        } else {
            atoms::FALSE
        },
    )))
}

/// `records:get_definition/2`.
// Port of erts/emulator/beam/erl_record.c (records_get_definition_2), OTP-29.1.1.
pub(crate) extern "C" fn records_get_definition_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module, name] = crate::bif_table::bif_args::<2>(reg);
    let (Some(module), Some(name)) = (module.as_atom(), name.as_atom()) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(ret(c_p, definition(p, module, name)))
}

// Port of erts/emulator/beam/erl_record.c (records_get_definition_2), OTP-29.1.1.
fn definition(p: &mut crate::CP<'_>, module: Atom, name: Atom) -> Result<Term, Fail> {
    let entry = find_record_definition(module, name).ok_or(Fail::Badarg)?;
    let (def_term, defaults_term) = Cons::list_val(entry).ok_or(Fail::Badarg)?.pair();
    let definition = Tuple::try_from(def_term).map_err(|_| Fail::Badarg)?;
    let exported = definition.get(4).ok_or(Fail::Badarg)?;
    let order =
        Tuple::try_from(definition.get(0).ok_or(Fail::Badarg)?).map_err(|_| Fail::Badarg)?;
    let defaults = Tuple::try_from(defaults_term).map_err(|_| Fail::Badarg)?;
    let count = definition.arity() - 5;
    if order.arity() != count || defaults.arity() != count {
        return Err(Fail::Badarg);
    }
    let mut heap = HeapReservation::new(p.heap_mut(), 5 * count + 6 + 3);
    let mut builder = TermBuilder::new(&mut heap);
    let mut fields = Term::NIL;
    for index in (0..count).rev() {
        let slot = order
            .get(index)
            .and_then(Term::as_small)
            .ok_or(Fail::Badarg)?;
        let sorted = usize::try_from(slot).map_err(|_| Fail::Badarg)?;
        let default = defaults.get(sorted).ok_or(Fail::Badarg)?;
        let key = definition.get(5 + sorted).ok_or(Fail::Badarg)?;
        let field = if default.classify() == TermKind::Catch {
            key
        } else {
            builder.tuple2(key, default)
        };
        fields = builder.cons(field, fields);
    }
    let options = map1_at(
        builder.heap_alloc().alloc_halloc(6),
        Term::atom(atoms::IS_EXPORTED),
        exported,
    );
    Ok(builder.tuple2(options, fields))
}

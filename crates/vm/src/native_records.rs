//! Runtime helpers of the native record instructions in native code.
// Port of erts/emulator/beam/erl_record.c (native record instructions), OTP-29.1.1.

use crate::CP;
use crate::raw::beam_common_ffi::read_term;
use crate::raw::runtime_ffi::{get_source, put_term_reg};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::raw::{Cons, Tuple, Tuple2, record_view};
use arinsal_term::{Atom, RecordRef, Term, TermKind, atoms, exc};

const DEF_KEYS_INDEX: usize = 5;
const RECORD_HEAD_WORDS: usize = 2;

// Port of erts/emulator/beam/erl_record.c:223-252 (erl_get_record_elements), OTP-29.1.1.
/// Copy the requested fields to their X/Y destinations in sorted key order.
#[unsafe(no_mangle)]
pub extern "C" fn erl_get_record_elements(
    header: *mut ProcessHeader,
    reg: *mut Term,
    source: Term,
    count: usize,
    elements: *const Term,
) -> bool {
    let p = &mut CP::bif_p(header);
    let x = &mut crate::proc_create::raw::registers_at(reg.cast()).x_reg_array;
    let record = record_view(&source).expect("record instruction source");
    let mut next = 0;
    for index in 0..record.len() {
        if read_term(elements, next).as_atom() == record.key(index) {
            put_term_reg(
                read_term(elements, next + 1),
                record.value(index).expect("record field index"),
                x,
                p.heap().abi.stop.cast(),
            );
            next += 2;
            if next == count {
                return true;
            }
        }
    }
    false
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErlGetRecordElementsFn =
    erl_get_record_elements;

/// Construct a local native record from its literal definition and explicit operands.
// Port of erts/emulator/beam/erl_record.c:254-342 (erl_create_local_native_record), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erl_create_local_native_record(
    header: *mut ProcessHeader,
    reg: *mut Term,
    definition: Term,
    live: usize,
    count: usize,
    elements: *const Term,
) -> Term {
    let p = &mut CP::bif_p(header);
    let x = &mut crate::proc_create::raw::registers_at(reg.cast()).x_reg_array;
    let (definition, defaults) = Cons::list_val(definition)
        .expect("record definition literal")
        .pair();
    let def = Tuple::try_from(definition).expect("record definition tuple");
    let defaults = Tuple::try_from(defaults).expect("record defaults tuple");
    let field_count = def.arity() - DEF_KEYS_INDEX;
    let words = RECORD_HEAD_WORDS + field_count;
    if p.heap().heap_words_left() < words {
        p.erts_garbage_collect(words, &mut x[..live]);
    }
    let e = p.heap().abi.stop.cast::<Term>();
    let mut next = 0;
    let mut key = if count == 0 {
        Term::NIL
    } else {
        read_term(elements, 0)
    };
    let mut missing = None;
    p.heap_mut().abi.exc.freason = exc::EXC_NORMAL;
    let result = p
        .heap_mut()
        .write_record_at_htop(definition, field_count, |index| {
            let field = def
                .get(DEF_KEYS_INDEX + index)
                .expect("record definition key");
            if key == field {
                let value = get_source(read_term(elements, next + 1), x, e);
                next += 2;
                key = if next == count {
                    Term::NIL
                } else {
                    read_term(elements, next)
                };
                return value;
            }
            let default = defaults.get(index).expect("record default slot");
            if default.classify() == TermKind::Catch {
                missing.get_or_insert(field);
                Term::NIL
            } else {
                default
            }
        });
    if next < count || missing.is_some() {
        let module = def.get(2).and_then(Term::as_atom).expect("record module");
        let name = def.get(3).and_then(Term::as_atom).expect("record name");
        let (reason, field) = if next < count {
            (exc::EXC_BADFIELD, key)
        } else {
            (exc::EXC_NOVALUE, missing.expect("missing required field"))
        };
        return field_error(p, reason, module, name, field);
    }
    p.heap_mut().abi.htop = p.heap().abi.htop.wrapping_add(words);
    result
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErlCreateLocalNativeRecordFn =
    erl_create_local_native_record;

/// Look up an exported definition and construct the record from its literal.
// Port of erts/emulator/beam/erl_record.c:344-379 (erl_create_native_record), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erl_create_native_record(
    header: *mut ProcessHeader,
    reg: *mut Term,
    definition_id: Term,
    live: usize,
    count: usize,
    elements: *const Term,
) -> Term {
    let (module, name) = record_id(definition_id);
    if let Some(definition) = arinsal_term::find_record_definition(module, name) {
        let def = Cons::list_val(definition)
            .expect("record definition literal")
            .head();
        let def = Tuple::try_from(def).expect("record definition tuple");
        if def.get(4) == Some(Term::atom(atoms::TRUE)) {
            return erl_create_local_native_record(header, reg, definition, live, count, elements);
        }
    }
    bad_record(&mut CP::bif_p(header), definition_id)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErlCreateNativeRecordFn =
    erl_create_native_record;

/// Copy the old record while merging the explicit field operands.
// Port of erts/emulator/beam/erl_record.c:381-466 (erl_update_native_record), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erl_update_native_record(
    header: *mut ProcessHeader,
    reg: *mut Term,
    mut source: Term,
    live: usize,
    count: usize,
    elements: *const Term,
) -> Term {
    let p = &mut CP::bif_p(header);
    let x = &mut crate::proc_create::raw::registers_at(reg.cast()).x_reg_array;
    let mut old = record_view(&source).expect("record instruction source");
    let field_count = old.len();
    let words = RECORD_HEAD_WORDS + field_count;
    if p.heap().heap_words_left() < words {
        x[live] = source;
        p.erts_garbage_collect(words, &mut x[..=live]);
        source = x[live];
        old = record_view(&source).expect("relocated record source");
    }
    let e = p.heap().abi.stop.cast::<Term>();
    let mut next = 0;
    let mut key = read_term(elements, 0);
    let result = p
        .heap_mut()
        .write_record_at_htop(old.definition(), field_count, |index| {
            if key.as_atom() == old.key(index) {
                let value = get_source(read_term(elements, next + 1), x, e);
                next += 2;
                key = if next == count {
                    Term::NIL
                } else {
                    read_term(elements, next)
                };
                value
            } else {
                old.value(index).expect("record field index")
            }
        });
    if next < count {
        return field_error(p, exc::EXC_BADFIELD, old.module(), old.name(), key);
    }
    p.heap_mut().abi.htop = p.heap().abi.htop.wrapping_add(words);
    result
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErlUpdateNativeRecordFn =
    erl_update_native_record;

/// Read a field from a record with the requested local name.
// Port of erts/emulator/beam/erl_record.c:470-510 (erl_get_local_record_field), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erl_get_local_record_field(
    header: *mut ProcessHeader,
    source: Term,
    name: Term,
    field: Term,
) -> Term {
    let p = &mut CP::bif_p(header);
    let Some(record) = record_view(&source) else {
        return bad_record(p, source);
    };
    if name != Term::atom(atoms::UNDERSCORE) && name != Term::atom(record.name()) {
        return bad_record(p, source);
    }
    get_field(p, &record, field)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErlGetLocalRecordFieldFn =
    erl_get_local_record_field;

/// Read a field from an exported record with the requested module and name.
// Port of erts/emulator/beam/erl_record.c:512-572 (erl_get_record_field), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erl_get_record_field(
    header: *mut ProcessHeader,
    source: Term,
    id: Term,
    field: Term,
) -> Term {
    let p = &mut CP::bif_p(header);
    let Some(record) = record_view(&source) else {
        return bad_record(p, source);
    };
    if id != Term::atom(atoms::UNDERSCORE) && record_id(id) != (record.module(), record.name()) {
        return bad_record(p, source);
    }
    if !record.is_exported() {
        return bad_record(p, source);
    }
    get_field(p, &record, field)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErlGetRecordFieldFn = erl_get_record_field;

fn record_id(id: Term) -> (Atom, Atom) {
    let (module, name) = Tuple2::try_from(id)
        .expect("record identifier tuple")
        .pair();
    (
        module.as_atom().expect("record module"),
        name.as_atom().expect("record name"),
    )
}

// Port of erts/emulator/beam/erl_record.c (erl_get_local_record_field, erl_get_record_field), OTP-29.1.1.
fn get_field(p: &mut CP<'_>, record: &RecordRef<'_>, field: Term) -> Term {
    for index in 0..record.len() {
        if record.key(index) == field.as_atom() {
            return record.value(index).expect("record field index");
        }
    }
    field_error(p, exc::EXC_BADFIELD, record.module(), record.name(), field)
}

// Port of erts/emulator/beam/erl_record.c (badrecord in erl_get_record_field), OTP-29.1.1.
fn bad_record(p: &mut CP<'_>, value: Term) -> Term {
    let exc = &mut p.heap_mut().abi.exc;
    exc.fvalue = value;
    exc.freason = exc::EXC_BADRECORD;
    Term::NON_VALUE
}

// Port of erts/emulator/beam/erl_record.c (field errors in erl_create_local_native_record and
// erl_update_native_record), OTP-29.1.1.
fn field_error(p: &mut CP<'_>, reason: u64, module: Atom, name: Atom, key: Term) -> Term {
    let value = crate::natives::erl_record::field_id(p, module, name, key);
    let exc = &mut p.heap_mut().abi.exc;
    exc.fvalue = value;
    exc.freason = reason;
    Term::NON_VALUE
}

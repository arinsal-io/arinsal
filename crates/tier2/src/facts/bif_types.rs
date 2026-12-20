//! Result types of the BIFs a region calls by function pointer (`i_bif1/2/3`, `nofail_bif1/2`).
//! The loader leaves only the BIF's C function in the instruction; the builder names it as
//! erts' raise path does, through `ubif2mfa`, and types its result as the compiler does in
//! `beam_call_types:types/3`. A BIF that is no `ubif` stays untyped.
// Port of erts/emulator/beam/beam_common.c (ubif2mfa) and lib/compiler/src/beam_call_types.erl
// (types/3, the `erlang` ubifs), OTP-29.1.1.

use super::BlockFacts;
use super::fold::{eval_arith_type, eval_pure_bif_type};
use arinsal_opt_ir::{ArithOp, IntRange, MAX_TUPLE_ARITY, PureBifOp, TypeFact, ValueId, type_bits};
use arinsal_spec::BifKind;
use arinsal_term::{Atom, atoms};

/// `SIZE_UPPER_LIMIT` (beam_call_types.erl): the largest byte, bit, map or list size.
const SIZE_UPPER_LIMIT: i64 = (1 << 58) - 1;

/// `ubif2mfa`: the `bif.tab` `ubif` whose C function is `bif_fn`, as `(module, name, arity)`.
/// erts exits on a function that is no ubif (its callers know it is one); the builder sees
/// every `i_bif*` operand and keeps such a result untyped instead.
pub(crate) fn ubif2mfa(bif_fn: u64) -> Option<(Atom, Atom, u32)> {
    arinsal_beamops::bif_table
        .iter()
        .find(|bif| bif.kind == BifKind::Ubif && bif.implementation as usize as u64 == bif_fn)
        .and_then(|bif| {
            Some((
                bif.module.as_atom()?,
                bif.name.as_atom()?,
                u32::try_from(bif.arity).ok()?,
            ))
        })
}

/// `beam_call_types:types(erlang, Name, ArgTypes)`'s return type for the ubif `bif_fn` applied
/// to `args` (a BIF that returns returns a value of this type; one that fails returns none).
pub(crate) fn guard_bif_type(
    bif_fn: u64,
    args: &[ValueId],
    facts: &BlockFacts,
    base_ty: impl Fn(ValueId) -> TypeFact + Copy,
) -> TypeFact {
    let Some((module, name, arity)) = ubif2mfa(bif_fn) else {
        return TypeFact::ANY;
    };
    if module != atoms::ERLANG || args.len() != arity as usize {
        return TypeFact::ANY;
    }
    let arg = |i: usize| facts.get(args[i], base_ty);
    let pure = |op| eval_pure_bif_type(op, args, facts, base_ty);
    let arith = |op| eval_arith_type(op, args[0], args[1], facts, base_ty);
    let sizes = TypeFact::small(0, SIZE_UPPER_LIMIT);
    match (name, arity) {
        (atoms::BYTE_SIZE | atoms::BIT_SIZE | atoms::MAP_SIZE, 1) => sizes,
        (atoms::LENGTH, 1) => {
            let min = i64::from(arg(0).bits == type_bits::CONS);
            TypeFact::small(min, SIZE_UPPER_LIMIT)
        }
        (atoms::TUPLE_SIZE, 1) => {
            let t = arg(0);
            let min = if t.bits & type_bits::TUPLE != 0 && t.bits & !type_bits::TUPLE == 0 {
                i64::from(t.tuple.arity)
            } else {
                0
            };
            if t.bits == type_bits::TUPLE && t.tuple.exact {
                TypeFact::small_exact(min)
            } else {
                TypeFact::small(min, MAX_TUPLE_ARITY)
            }
        }
        (atoms::SIZE, 1)
        | (atoms::ROUND | atoms::TRUNC | atoms::FLOOR | atoms::CEIL, 1)
        | (atoms::BNOT, 1) => TypeFact::INTEGER,
        (atoms::FLOAT, 1) | (atoms::DIV_2, 2) => TypeFact::FLOAT,
        (atoms::ABS, 1) => abs_type(arg(0)),
        (atoms::BINARY_PART, 2 | 3) => TypeFact::BINARY,
        (atoms::NODE, 0 | 1)
        | (atoms::LIST_TO_ATOM | atoms::LIST_TO_EXISTING_ATOM, 1)
        | (atoms::BINARY_TO_ATOM | atoms::BINARY_TO_EXISTING_ATOM, 2) => TypeFact::ATOM,
        (atoms::SELF, 0) => TypeFact::PID,
        (atoms::TL, 1) => pure(PureBifOp::Tl),
        (atoms::ELEMENT, 2) => pure(PureBifOp::Element),
        (atoms::MIN, 2) => pure(PureBifOp::Min),
        (atoms::MAX, 2) => pure(PureBifOp::Max),
        (atoms::PLUS, 2) => arith(ArithOp::Add),
        (atoms::MINUS, 2) => arith(ArithOp::Sub),
        (atoms::TIMES, 2) => arith(ArithOp::Mul),
        (atoms::DIV, 2) => arith(ArithOp::IntDiv),
        (atoms::REM, 2) => arith(ArithOp::Rem),
        (atoms::BAND, 2) => arith(ArithOp::Band),
        (atoms::BOR, 2) => arith(ArithOp::Bor),
        (atoms::BXOR, 2) => arith(ArithOp::Bxor),
        (atoms::BSL, 2) => arith(ArithOp::Bsl),
        (atoms::BSR, 2) => arith(ArithOp::Bsr),
        (atoms::MINUS, 1) => neg_type(arg(0)),
        (atoms::PLUS, 1) => arg(0).meet(TypeFact::NUMBER),
        (atoms::AND | atoms::OR | atoms::XOR, 2)
        | (atoms::NOT, 1)
        | (
            atoms::GT
            | atoms::GE
            | atoms::LT
            | atoms::LE
            | atoms::EQ
            | atoms::EQEQ
            | atoms::NEQ
            | atoms::NEQEQ,
            2,
        )
        | (atoms::IS_MAP_KEY, 2) => TypeFact::BOOLEAN,
        (
            atoms::IS_ATOM
            | atoms::IS_LIST
            | atoms::IS_TUPLE
            | atoms::IS_FLOAT
            | atoms::IS_INTEGER
            | atoms::IS_NUMBER
            | atoms::IS_PID
            | atoms::IS_PORT
            | atoms::IS_REFERENCE
            | atoms::IS_BINARY
            | atoms::IS_BITSTRING
            | atoms::IS_BOOLEAN
            | atoms::IS_MAP
            | atoms::IS_FUNCTION
            | atoms::IS_RECORD,
            _,
        ) => TypeFact::BOOLEAN,
        _ => TypeFact::ANY,
    }
}

/// `types(erlang, abs, [Type])`: a float stays a float, an integer range folds onto `0..`.
fn abs_type(f: TypeFact) -> TypeFact {
    if f.bits == type_bits::FLOAT {
        return TypeFact::FLOAT;
    }
    if f.bits != type_bits::INTEGER {
        return TypeFact::NUMBER;
    }
    let r = f.int_range;
    if r.min.is_some_and(|m| m >= 0) {
        return f;
    }
    let folded = r.join(r.bounds_neg());
    TypeFact::integer_range(IntRange {
        min: Some(0),
        max: folded.max,
    })
}

/// `types(erlang, '-', [Type])`: the negated range of an integer, a float, else a number.
fn neg_type(f: TypeFact) -> TypeFact {
    match f.bits {
        type_bits::INTEGER => TypeFact::integer_range(f.int_range.bounds_neg()),
        type_bits::FLOAT => TypeFact::FLOAT,
        _ => TypeFact::NUMBER,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `bif_table` is defined by the VM.
    use arinsal_vm as _;

    #[test]
    fn size_bifs_name_their_ubif_and_return_smalls() {
        let byte_size = arinsal_beamops::bif_table
            .iter()
            .find(|b| {
                b.kind == BifKind::Ubif
                    && b.name.as_atom() == Some(atoms::BYTE_SIZE)
                    && b.arity == 1
            })
            .expect("byte_size/1 is a ubif");
        let f = byte_size.implementation as usize as u64;
        assert_eq!(ubif2mfa(f), Some((atoms::ERLANG, atoms::BYTE_SIZE, 1)));
        let facts = BlockFacts::default();
        let ty = guard_bif_type(f, &[ValueId(0)], &facts, |_| TypeFact::ANY);
        assert_eq!(ty, TypeFact::small(0, SIZE_UPPER_LIMIT));
        assert!(ty.int_range.is_small());
        assert_eq!(ubif2mfa(0), None);
    }

    #[test]
    fn abs_folds_integer_ranges() {
        let r = TypeFact::small(-5, 3);
        assert_eq!(abs_type(r), TypeFact::small(0, 5));
        assert_eq!(abs_type(TypeFact::small(2, 9)), TypeFact::small(2, 9));
        assert_eq!(abs_type(TypeFact::FLOAT), TypeFact::FLOAT);
        assert_eq!(abs_type(TypeFact::ANY), TypeFact::NUMBER);
    }
}

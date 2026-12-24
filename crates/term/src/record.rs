//! Port of erts/emulator/beam/erl_record.h for native record views, OTP-29.1.1.
use crate::raw::{Cons, Tuple, boxed_word, record_view};
use crate::{ARITY, Atom, RECORD, Term, TermKind};

#[allow(unsafe_code)]
mod raw;
pub(crate) use raw::record_from_header;

/// Owned metadata copied from a live native record.
#[derive(Clone, Debug)]
pub struct RecordSnapshot {
    /// Original native record term.
    pub instance: Term,
    /// Term used as the canonical definition pointer by this record.
    pub definition: Term,
    /// Module defining the record.
    pub module: Atom,
    /// Record name.
    pub name: Atom,
    /// Export visibility.
    pub is_exported: bool,
    /// Definition hash.
    pub hash: u32,
    /// Field names in their original declaration order.
    pub fields: Vec<Atom>,
    /// Values in sorted atom order, matching OTP's instance layout.
    pub values: Vec<Term>,
}

/// Borrowed native record instance and its tuple-tagged definition.
pub struct RecordRef<'a> {
    words: &'a [u64],
    definition: &'a [u64],
    field_order: &'a [u64],
}
impl RecordRef<'_> {
    /// Definition term stored in the `ErtsRecordInstance` header.
    #[inline]
    pub fn definition(&self) -> Term {
        Term(self.words[1])
    }

    /// Number of fields.
    pub fn len(&self) -> usize {
        self.words.len() - 2
    }
    /// Whether the record has no fields.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Defining module.
    pub fn module(&self) -> Atom {
        Term(self.definition[3]).as_atom().unwrap()
    }
    /// Record name.
    pub fn name(&self) -> Atom {
        Term(self.definition[4]).as_atom().unwrap()
    }
    /// Whether the definition was exported.
    pub fn is_exported(&self) -> bool {
        self.definition[5] == Term::atom(crate::atoms::TRUE).bits()
    }
    /// Definition hash used by `phash2`.
    // Port of erts/emulator/beam/beam_file.c (parse_record_chunk_data), OTP-29.1.1.
    pub fn definition_hash(&self) -> u32 {
        let hash = Term(self.definition[2]).as_small().unwrap();
        u32::try_from(hash).expect("record hash comes from make_hash2")
    }
    /// Field key in sorted storage order.
    pub fn key(&self, index: usize) -> Option<Atom> {
        self.definition
            .get(6 + index)
            .and_then(|word| Term(*word).as_atom())
    }
    /// Field value in sorted storage order.
    pub fn value(&self, index: usize) -> Option<Term> {
        self.words.get(2 + index).copied().map(Term)
    }
    /// All field values in sorted storage order.
    pub(crate) fn values(&self) -> &[u64] {
        &self.words[2..]
    }
    /// Original declaration offset of a field in sorted storage order.
    pub fn original_index(&self, index: usize) -> Option<usize> {
        let index = i64::try_from(index).ok()?;
        self.field_order
            .iter()
            .position(|word| Term(*word).as_small() == Some(index))
    }
    /// Sorted storage offset for a field in declaration order.
    pub fn sorted_index(&self, index: usize) -> Option<usize> {
        usize::try_from(Term(*self.field_order.get(index)?).as_small()?).ok()
    }
}
impl Term {
    /// Test for a native record header.
    pub fn is_record(self) -> bool {
        self.header().is_some_and(|h| h & 63 == RECORD)
    }
    /// Copy the record's metadata and field values while its heap remains live.
    // Port of erts/emulator/beam/erl_record.h (RECORD_INST_P, RECORD_DEF_P), OTP-29.1.1.
    pub fn record_snapshot(self) -> Option<RecordSnapshot> {
        let header = self.header()?;
        if header & 63 != RECORD {
            return None;
        }
        let fields_count = (header >> 6) as usize - 1;
        let definition = Term(boxed_word(self, 1));
        let def_header = definition.header()?;
        if def_header & 63 != ARITY || ((def_header >> 6) as usize) < 5 + fields_count {
            return None;
        }
        let order = Term(boxed_word(definition, 1));
        let order_header = order.header()?;
        if order_header & 63 != ARITY || (order_header >> 6) as usize != fields_count {
            return None;
        }
        let mut fields = vec![Atom(0); fields_count];
        let mut values = vec![Term::NIL; fields_count];
        for (sorted_index, value) in values.iter_mut().enumerate() {
            *value = Term(boxed_word(self, 2 + sorted_index));
        }
        for (original_index, field) in fields.iter_mut().enumerate() {
            let sorted_index = Term(boxed_word(order, original_index + 1))
                .as_small()
                .and_then(|n| usize::try_from(n).ok())?;
            if sorted_index >= fields_count {
                return None;
            }
            *field = Term(boxed_word(definition, 6 + sorted_index)).as_atom()?;
        }
        Some(RecordSnapshot {
            instance: self,
            definition,
            module: Term(boxed_word(definition, 3)).as_atom()?,
            name: Term(boxed_word(definition, 4)).as_atom()?,
            is_exported: Term(boxed_word(definition, 5)) == Term::atom(crate::atoms::TRUE),
            hash: Term(boxed_word(definition, 2))
                .as_small()
                .and_then(|n| u32::try_from(n).ok())?,
            fields,
            values,
        })
    }
}

/// Copy the elements of a proper list or tuple while its heap remains live.
pub fn term_sequence(term: Term) -> Option<Vec<Term>> {
    sequence_into(term)
}

/// [`term_sequence`] into inline storage: a stacktrace or an `error_info` pair has at most a
/// handful of fields, so reading one does not allocate.
pub fn term_sequence_small(term: Term) -> Option<smallvec::SmallVec<[Term; 4]>> {
    sequence_into(term)
}

/// [`term_sequence`] for a stacktrace list: the default backtrace depth is eight frames, so the
/// copy stays inline for any list a raise supplies in practice.
pub fn term_sequence_frames(term: Term) -> Option<smallvec::SmallVec<[Term; 16]>> {
    sequence_into(term)
}

fn sequence_into<C: Default + Extend<Term>>(term: Term) -> Option<C> {
    match term.classify() {
        TermKind::Tuple => {
            let mut values = C::default();
            values.extend(Tuple::try_from(term).ok()?.elements());
            Some(values)
        }
        TermKind::Record => {
            let record = record_view(&term)?;
            let mut values = C::default();
            values.extend([Term::atom(record.name())]);
            for index in 0..record.len() {
                values.extend([record.value(record.sorted_index(index)?)?]);
            }
            Some(values)
        }
        TermKind::Nil => Some(C::default()),
        TermKind::List => {
            let mut tail = term;
            let mut values = C::default();
            values.extend(std::iter::from_fn(|| {
                let (head, next) = Cons::try_from(tail).ok()?.pair();
                tail = next;
                Some(head)
            }));
            (tail == Term::NIL).then_some(values)
        }
        _ => None,
    }
}

/// Copy map entries in the map iterator order while its heap remains live.
pub fn record_map_pairs(term: Term) -> Option<Vec<(Term, Term)>> {
    (term.classify() == TermKind::Map).then(|| crate::hamt::pairs(term))
}

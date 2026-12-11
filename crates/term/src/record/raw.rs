//! Port of erts/emulator/beam/erl_record.h, OTP-29.1.1.

use super::{ARITY, RECORD, RecordRef, Term};

impl Term {
    /// Borrow a native record instance and definition.
    ///
    /// # Safety
    /// Both the instance heap and its definition must remain live and unmoved.
    // Port of erts/emulator/beam/erl_record.h (RECORD_INST_P, RECORD_DEF_P), OTP-29.1.1.
    pub unsafe fn record_ref<'a>(self) -> Option<RecordRef<'a>> {
        let header = self.header()?;
        if header & 63 != RECORD {
            return None;
        }
        Some(record_from_header(self, header))
    }
}

// Port of erts/emulator/beam/erl_record.h (RECORD_INST_P, RECORD_DEF_P), OTP-29.1.1.
#[inline(always)]
pub(crate) fn record_from_header<'h>(term: Term, header: u64) -> RecordRef<'h> {
    use crate::raw::{boxed_word, boxed_words_at};

    debug_assert_eq!(header & 63, RECORD);
    let len = (header >> 6) as usize;
    let definition_term = Term(boxed_word(term, 1));
    let def_header = boxed_word(definition_term, 0);
    debug_assert_eq!(def_header & 63, ARITY);
    let definition = boxed_words_at(definition_term, 0, 1 + (def_header >> 6) as usize);
    let order_term = Term(definition[1]);
    let order_header = boxed_word(order_term, 0);
    debug_assert_eq!(order_header & 63, ARITY);
    RecordRef {
        words: boxed_words_at(term, 0, len + 1),
        definition,
        field_order: boxed_words_at(order_term, 1, (order_header >> 6) as usize),
    }
}

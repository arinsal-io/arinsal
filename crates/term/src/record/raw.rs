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
        let len = (header >> 6) as usize;
        // SAFETY: each header describes the complete initialized object on the live source heap.
        unsafe {
            let words = std::slice::from_raw_parts(self.raw_ptr(), len + 1);
            let definition_term = Term(words[1]);
            let def_header = definition_term.header()?;
            if def_header & 63 != ARITY {
                return None;
            }
            let definition = std::slice::from_raw_parts(
                definition_term.raw_ptr(),
                1 + (def_header >> 6) as usize,
            );
            let order_term = Term(definition[1]);
            let field_order = order_term.tuple_ref()?.words();
            Some(RecordRef {
                words,
                definition,
                field_order,
            })
        }
    }
}

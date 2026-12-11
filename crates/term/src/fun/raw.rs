//! Port of erts/emulator/beam/erl_fun.h and erl_term.h, OTP-29.1.1.

use super::{ExportEntry, FUN, FunEntry, FunRef, Term};

impl Term {
    /// Borrow a fun entry and its captured variables.
    ///
    /// # Safety
    /// The owning heap and process-lifetime code-table entry must remain live during the view.
    // Port of erts/emulator/beam/erl_fun.h (ErlFunThing, is_local_fun, fun_num_free), OTP-29.1.1.
    pub unsafe fn fun_ref<'a>(self) -> Option<FunRef<'a>> {
        let h = self.header()?;
        (h & 63 == FUN).then(|| fun_from_header(self, h))
    }
}

// Port of erts/emulator/beam/erl_fun.h (ErlFunThing, is_local_fun, fun_num_free), OTP-29.1.1.
#[inline(always)]
pub(crate) fn fun_from_header<'h>(term: Term, header: u64) -> FunRef<'h> {
    debug_assert_eq!(header & 63, FUN);
    // SAFETY: the caller keeps the fun's heap live. Its header selects the permanent table
    // entry's type and gives the initialized environment's length.
    unsafe {
        let p = term.raw_ptr();
        if header & (1 << 24) != 0 {
            let entry = &*(*p.add(1) as *const ExportEntry);
            FunRef::Export { entry }
        } else {
            let entry = &*(*p.add(1) as *const FunEntry);
            let free_vars = std::slice::from_raw_parts(p.add(2), ((header >> 16) & 255) as usize);
            FunRef::Local { entry, free_vars }
        }
    }
}

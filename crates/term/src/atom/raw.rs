//! Port of erts/emulator/beam/atom.c, OTP-29.1.1.

use super::AtomRec;

impl AtomRec {
    // Port of erts/emulator/beam/atom.c (erts_atom_get_name), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn name(&self) -> &str {
        let bytes = crate::raw::atom_literal_bytes(self.bin, self.len as usize);
        // SAFETY: atom_alloc stores only validated UTF-8 in the immutable literal binary.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }
}

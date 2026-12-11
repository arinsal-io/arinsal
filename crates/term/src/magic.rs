//! Port of erts/emulator/beam/erl_bif_unique.c for the `ErtsMRefThing` side of a magic binary.

use crate::MagicBin;
use crate::raw::magic_bin::thing_block;

impl crate::Term {
    /// `erts_magic_ref_save_bin` for a reference term; other terms are left alone.
    pub fn save_magic_ref(self) {
        if let Some(owner) = self.magic_owner() {
            owner.save_in_table();
        }
    }

    /// A counted reference to the magic owner of a live magic reference term, like
    /// `erts_refc_inc` on `ErtsMRefThing.mb`.
    pub fn magic_owner(self) -> Option<MagicBin> {
        self.magic_word()
            .map(|word| MagicBin::thing_owner(word, true))
    }

    /// Run `visit` on the payload of a magic reference, borrowed from the term without touching
    /// the reference count. `None` when the term is not a magic reference or its payload is
    /// not a `T`.
    // Port of erts/emulator/beam/erl_bif_unique.c / erl_db.c (erts_magic_ref2bin and the
    // `ERTS_MAGIC_BIN_DATA` read in db_get_table_aux), OTP-29.1.1: the magic binary is read
    // through the reference thing, with no refcount write.
    pub fn with_magic_payload<T: crate::MagicPayload, R>(
        self,
        visit: impl FnOnce(&T) -> R,
    ) -> Option<R> {
        let magic = thing_block(self.magic_word()?);
        magic.downcast_ref::<T>().map(visit)
    }

    /// Numbers of a local magic reference, read through its magic binary.
    // Port of erts/emulator/beam/erl_term.h (internal_magic_thing_ref_numbers), OTP-29.1.1.
    pub fn magic_ref_numbers(self) -> Option<[u32; 3]> {
        Some(thing_block(self.magic_word()?).ref_numbers())
    }
}

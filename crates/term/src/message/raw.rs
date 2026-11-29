//! Port of erts/emulator/sys/common/erl_check_io.c (ErtsNifSelectSignalData,
//! prepare_select_msg and erts_io_handle_nif_select), OTP-29.1.1.

use super::{FragmentMut, OwnedSignal, SignalHost};
use crate::Term;
use crate::raw::{
    load, message_fragment_alloc_size, message_fragment_mem, message_fragment_used_size, store,
    term_from_bits,
};
use std::os::fd::RawFd;

impl FragmentMut<'_> {
    /// Store `ErtsNifSelectSignalData` in the two reserved words after the message data.
    pub fn set_nif_select_data(&mut self, message: Term, fd: RawFd) {
        let header = self.header.as_ptr();
        let used = message_fragment_used_size(header);
        assert!(message_fragment_alloc_size(header) >= used + 2);
        let data = message_fragment_mem(header).wrapping_add(used);
        store(data.addr(), message.word());
        store(data.wrapping_add(1).addr(), fd as u32 as u64);
    }
}

impl<T: SignalHost> OwnedSignal<T> {
    /// Read `ErtsNifSelectSignalData` from the prepared message's fragment.
    ///
    /// # Safety
    ///
    /// The node must have been prepared with `FragmentMut::set_nif_select_data` after
    /// allocating the message term. Its used size must still name the same tail.
    pub unsafe fn nif_select_data(&self) -> (Term, RawFd) {
        let header = self.header().expect("a prepared select has a fragment");
        let used = message_fragment_used_size(header.as_ptr());
        let data = message_fragment_mem(header.as_ptr()).wrapping_add(used);
        // SAFETY: The caller guarantees the tail has both initialized words.
        let message = term_from_bits(load(data.addr()));
        let fd = load(data.wrapping_add(1).addr()) as RawFd;
        (message, fd)
    }
}

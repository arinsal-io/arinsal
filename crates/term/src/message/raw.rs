//! Port of erts/emulator/sys/common/erl_check_io.c (ErtsNifSelectSignalData,
//! prepare_select_msg and erts_io_handle_nif_select), OTP-29.1.1.

use super::{FragmentMut, OwnedSignal, SignalHost};
use crate::Term;
use crate::raw::{
    load, message_fragment_alloc_size, message_fragment_mem, message_fragment_used_size, store,
    term_from_bits,
};
use std::os::fd::RawFd;

impl<T: SignalHost> OwnedSignal<T> {
    /// Borrow the value and its inline fragment from the same message node.
    ///
    /// # Safety
    ///
    /// The caller exclusively owns the live, non-host node for the duration of `f`.
    pub unsafe fn with_parts_mut<R>(
        node: std::ptr::NonNull<super::SignalNode<T>>,
        f: impl FnOnce(&mut T, Option<FragmentMut<'_>>) -> R,
    ) -> R {
        let tag = OwnedSignal::tag_of(node);
        assert!(!super::sigtag::is_host(tag));
        let header = super::sigtag::has_hfrag(tag).then(|| FragmentMut {
            header: std::ptr::NonNull::new(
                node.as_ptr()
                    .cast::<u8>()
                    .wrapping_add(super::fragment_header_offset::<T>())
                    .cast(),
            )
            .expect("inline fragment address"),
            _node: std::marker::PhantomData,
        });
        // SAFETY: the queue exclusively lent the non-host node and the inline fragment starts
        // after its value.
        f(unsafe { &mut (*node.as_ptr()).value }, header)
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (area_literal_size, area_literal_copy),
// OTP-29.1.1.
fn area_literal_words(fragment: *mut super::HeapFragment, mut visit: impl FnMut(*mut u64, Term)) {
    let mem = message_fragment_mem(fragment);
    let used = message_fragment_used_size(fragment);
    let mut at = 0;
    while at < used {
        let address = mem.wrapping_add(at);
        let word = load(address as usize);
        match word & 3 {
            1 | 2 => {
                visit(address, Term(word));
                at += 1;
            }
            0 => {
                at += match word & 63 {
                    crate::ARITY | crate::RECORD => 1,
                    crate::FUN => 2,
                    crate::MAP => 1 + ((word >> 8) & 255) as usize,
                    crate::SUB_BITS => {
                        let orig = address.wrapping_add(4);
                        visit(orig, Term(load(orig as usize)));
                        1 + (word >> 6) as usize
                    }
                    _ => 1 + (word >> 6) as usize,
                };
            }
            _ => at += 1,
        }
    }
}

pub(super) fn area_literal_size(
    fragment: *mut super::HeapFragment,
    in_area: &impl Fn(Term) -> bool,
) -> usize {
    let mut size = 0;
    area_literal_words(fragment, |_, term| {
        if in_area(term) {
            size += crate::size_object(term);
        }
    });
    size
}

pub(super) fn area_literal_copy(
    fragment: *mut super::HeapFragment,
    in_area: &impl Fn(Term) -> bool,
    dest: &mut FragmentMut<'_>,
) {
    area_literal_words(fragment, |address, term| {
        if in_area(term) {
            store(
                address as usize,
                crate::copy_term_infallible(term, dest).word(),
            );
        }
    });
}

// Port of erts/emulator/beam/erl_message.c (erts_resize_message_buffer), OTP-29.1.1.
pub(super) fn resize_message_buffer(fragment: &mut super::NodeFragment, root: &mut Term) {
    let (mem, allocated) = fragment.head_bounds();
    let used = message_fragment_used_size(fragment.header.as_ptr());
    if used >= allocated - allocated / 16 {
        return;
    }
    assert!(!fragment.has_next());
    let header_bytes = std::mem::size_of::<super::HeapFragment>();
    let word_bytes = std::mem::size_of::<u64>();
    let block = arinsal_alloc::typed::erts_realloc(
        super::ErtsAlcType::HEAP_FRAG,
        fragment.memory,
        header_bytes + allocated * word_bytes,
        header_bytes + used * word_bytes,
    )
    .expect("message fragment resize");
    fragment.memory = block;
    fragment.header = block.cast();
    // SAFETY: realloc preserved the initialized header and used words, with unique ownership.
    let header = unsafe { fragment.header.as_mut() };
    header.alloc_size = used;
    crate::gc::offset_message_fragment(
        message_fragment_mem(fragment.header.as_ptr()),
        used,
        mem as usize,
        &mut header.off_heap,
        root,
    );
}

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

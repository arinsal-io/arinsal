//! Port of erts/emulator/sys/common/erl_check_io.c (ErtsNifSelectSignalData,
//! prepare_select_msg and erts_io_handle_nif_select), OTP-29.1.1.
//! Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal,
//! get_exit_signal_data and get_heap_frag_eterm), OTP-29.1.1.

use super::{FragmentMut, HeapFragment, NodeFragment, OwnedSignal, SignalHost};
use crate::Term;
use crate::raw::{
    load, message_fragment_alloc_size, message_fragment_mem, message_fragment_used_size, store,
    term_from_bits,
};
use std::os::fd::RawFd;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

/// `ErtsExitSignalData` after the used heap words of a prepared signal.
#[derive(Clone, Copy)]
pub struct ExitSignalData {
    /// Prepared EXIT or DOWN tuple.
    pub message: Term,
    /// Monitored object or exiting process or port.
    pub from: Term,
    /// Exit reason copied into this fragment.
    pub reason: Term,
    /// `u.ref` for DOWN. The link flag and connection ID share this word for EXIT.
    pub reference: Term,
}

impl ExitSignalData {
    /// Number of words following the heap terms.
    pub const WORDS: usize = 4;
    const CONNECTION_LOST: u64 = 2;

    /// The link union member for a connection-loss exit.
    pub fn link(connection_id: Option<u32>) -> Term {
        term_from_bits(connection_id.map_or(0, |id| u64::from(id) << 32 | Self::CONNECTION_LOST))
    }

    /// Connection whose failure generated the exit, when the flag is set.
    pub fn connection_id(self) -> Option<u32> {
        let link = self.reference.word();
        (link & Self::CONNECTION_LOST != 0).then_some((link >> 32) as u32)
    }
}

impl FragmentMut<'_> {
    /// Write `ErtsExitSignalData` after the used words, outside the GC term area.
    pub fn set_exit_signal_data(&mut self, data: ExitSignalData) {
        let header = self.header.as_ptr();
        let used = message_fragment_used_size(header);
        assert_eq!(
            message_fragment_alloc_size(header),
            used + ExitSignalData::WORDS
        );
        let tail = message_fragment_mem(header).wrapping_add(used);
        for (index, word) in [data.message, data.from, data.reason, data.reference]
            .into_iter()
            .enumerate()
        {
            store(tail.wrapping_add(index).addr(), word.word());
        }
    }

    /// Read the exit signal before converting or destroying its message node.
    ///
    /// # Safety
    ///
    /// The reserved tail is initialized as `ErtsExitSignalData`.
    pub unsafe fn exit_signal_data(&self) -> ExitSignalData {
        let header = self.header.as_ptr();
        let used = message_fragment_used_size(header);
        let tail = message_fragment_mem(header).wrapping_add(used);
        let field = |index| term_from_bits(load(tail.wrapping_add(index).addr()));
        ExitSignalData {
            message: field(0),
            from: field(1),
            reason: field(2),
            reference: field(3),
        }
    }

    /// Write the tag in the freshly built DOWN tuple.
    pub fn set_down_tag(&mut self, tag: Term) {
        let header = self.header.as_ptr();
        let mem = message_fragment_mem(header);
        let used = message_fragment_used_size(header);
        assert!(used >= 6, "a prepared DOWN tuple ends the used area");
        let tuple = mem.wrapping_add(used - 6);
        debug_assert_eq!(load(tuple.addr()), 5 << 6 | crate::ARITY);
        store(tuple.wrapping_add(1).addr(), tag.word());
    }

    /// Put a standalone fragment after this combined message's inline fragment.
    pub fn attach_message_buffer(&mut self, buffer: NodeFragment) {
        debug_assert!(buffer.is_message_buffer());
        let header = self.header.as_ptr();
        let old_next = crate::raw::message_fragment_next(header);
        debug_assert!(!buffer.has_next());
        crate::raw::message_fragment_set_next(buffer.header.as_ptr(), old_next);
        crate::raw::message_fragment_set_next(header, buffer.header.as_ptr());
        std::mem::forget(buffer);
    }
}

/// A monitor tag stored as an immediate term or a continuation pointer to its owned buffer.
/// Only the origin process under MAIN takes the word. Final monitor release drops any buffer
/// that was never transferred to a message.
#[derive(Debug)]
#[repr(transparent)]
pub struct HeapFragTerm(AtomicU64);

impl HeapFragTerm {
    /// Save a tag in the monitor, with the boxed term's root in the buffer's final word.
    pub fn new(term: Term) -> Self {
        let word = if term.is_pointer() {
            let words = crate::size_object(term);
            let mut buffer = NodeFragment::new_message_buffer(words + 1);
            let term = crate::copy_struct(term, &mut buffer.fragment_mut(), words)
                .expect("tag fragment sized by size_object");
            let tail = buffer.as_ptr().wrapping_add(words);
            store(tail.addr(), term.word());
            let header = buffer.header.as_ptr().expose_provenance();
            std::mem::forget(buffer);
            header as u64
        } else {
            term.word()
        };
        Self(AtomicU64::new(word))
    }

    /// Transfer the tag and any fragment to the receiver.
    pub fn take(&self) -> (Term, Option<NodeFragment>) {
        let word = self.0.swap(Term::NIL.word(), Ordering::Relaxed);
        if !crate::is_cp(word) {
            return (term_from_bits(word), None);
        }
        let header =
            NonNull::<HeapFragment>::new(std::ptr::with_exposed_provenance_mut(word as usize))
                .expect("a saved tag buffer has an address");
        let buffer = NodeFragment {
            memory: header.cast(),
            header,
        };
        let words = buffer.words();
        let term = term_from_bits(load(words.as_ptr().wrapping_add(words.len()).addr()));
        (term, Some(buffer))
    }
}

impl Drop for HeapFragTerm {
    fn drop(&mut self) {
        drop(self.take().1);
    }
}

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

//! Port of erts/emulator/beam/erl_proc_sig_queue.c (ErtsProcessInfoSig,
//! erts_proc_sig_send_process_info_request, destroy_process_info_sig), OTP-29.1.1.

use crate::{Event, OwnedSignal, Pid};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::message::{HeapFragment, SignalNode, sigtag};
use arinsal_term::{Term, copy_struct, exact_eq, size_object};
use std::mem::{MaybeUninit, offset_of, size_of};
use std::ptr::{NonNull, null_mut};

const OREF_WORDS: usize = 3;
const WORD_BYTES: usize = size_of::<Term>();

#[repr(C)]
struct ErtsProcessInfoSig {
    common: MaybeUninit<SignalNode<()>>,
    mlenoffs: isize,
    requester: Term,
    reference: Term,
    oref_thing: [MaybeUninit<u64>; OREF_WORDS],
    reserve_size: usize,
    len: usize,
    flags: i32,
    item_ix: *mut i32,
    item_extra: *mut Term,
    extra_hfrag: *mut HeapFragment,
}

/// One signal allocation with its resolved selector arrays and optional embedded heap fragment.
pub struct ProcessInfoRequest(NonNull<ErtsProcessInfoSig>);

// SAFETY: the owner moves with the signal. The embedded terms hold their own off-heap owners.
unsafe impl Send for ProcessInfoRequest {}

impl ProcessInfoRequest {
    /// Copy the parsed selectors, optional extra terms and ordinary reference into the signal.
    // Port of erts_proc_sig_send_process_info_request, OTP-29.1.1.
    pub fn new(
        requester: Pid,
        reference: Term,
        items: &[i32],
        extras: Option<&[Term]>,
        flags: i32,
        reserve: usize,
    ) -> Self {
        let len = items.len();
        let extra_sizes = extras.map(|extras| {
            assert_eq!(extras.len(), len);
            let mut sizes = AllocBlock::new(ErtsAlcType::TMP, len)
                .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, len * WORD_BYTES));
            for (index, &extra) in extras.iter().enumerate() {
                let size = if extra.is_pointer() {
                    size_object(extra) as u64
                } else {
                    0
                };
                // SAFETY: index addresses one word of the fresh TMP size array.
                unsafe { sizes.as_mut_ptr().add(index).write(size) };
            }
            sizes
        });
        let extra_words = extra_sizes
            .as_ref()
            .map_or(0, |sizes| sizes.as_slice().iter().sum::<u64>() as usize);
        let items_offset = size_of::<ErtsProcessInfoSig>();
        let extras_offset = items_offset + size_of_val(items).next_multiple_of(WORD_BYTES);
        let fragment_offset = extras_offset + extras.map_or(0, size_of_val);
        let bytes = fragment_offset
            + if extra_words == 0 {
                0
            } else {
                size_of::<HeapFragment>() + extra_words * WORD_BYTES
            };
        let block = erts_alloc_fnf(ErtsAlcType::SIG_DATA, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::SIG_DATA, bytes));
        let base = block.as_ptr();
        let item_ix = base.wrapping_add(items_offset).cast::<i32>();
        let item_extra = extras.map_or(null_mut(), |_| base.wrapping_add(extras_offset).cast());
        let pointer = block.cast::<ErtsProcessInfoSig>();
        // SAFETY: the aligned signal allocation covers this header and all trailing arrays.
        unsafe {
            pointer.as_ptr().write(ErtsProcessInfoSig {
                common: MaybeUninit::uninit(),
                mlenoffs: 0,
                requester: requester.into(),
                reference: Term::NON_VALUE,
                oref_thing: [MaybeUninit::uninit(); OREF_WORDS],
                reserve_size: reserve + WORD_BYTES * extra_words,
                len,
                flags,
                item_ix,
                item_extra,
                extra_hfrag: null_mut(),
            });
        }
        let mut request = Self(pointer);
        // SAFETY: the unpublished header is initialized and exclusively owned.
        let sig = unsafe { request.0.as_mut() };
        let mut ref_heap = arinsal_term::raw::BlockHeap::over_uninit(&mut sig.oref_thing);
        sig.reference = copy_struct(reference, &mut ref_heap, OREF_WORDS);
        // SAFETY: item_ix is the aligned, unpublished array of len indices.
        unsafe { item_ix.copy_from_nonoverlapping(items.as_ptr(), len) };
        if let Some(extras) = extras {
            let mut heap = NonNull::new(base.wrapping_add(fragment_offset).cast())
                .filter(|_| extra_words != 0)
                .map(|header| {
                    // SAFETY: this unused tail has room for the header and all sized extras.
                    let heap = unsafe {
                        arinsal_term::message::init_inline_message_fragment(header, extra_words)
                    };
                    sig.extra_hfrag = header.as_ptr();
                    heap
                });
            let sizes = extra_sizes.as_ref().expect("extras have a size array");
            for (index, (&extra, &words)) in extras.iter().zip(sizes.as_slice()).enumerate() {
                let extra = if words == 0 {
                    extra
                } else {
                    copy_struct(extra, heap.as_mut().expect("extra heap"), words as usize)
                };
                // SAFETY: item_extra has an unpublished slot at every index below len.
                unsafe { item_extra.add(index).write(extra) };
            }
        }
        request
    }

    fn fields(&self) -> &ErtsProcessInfoSig {
        // SAFETY: this owner keeps the signal and its arrays live without a queue mutating them.
        unsafe { self.0.as_ref() }
    }

    /// PID in the signal's requester field.
    pub fn requester(&self) -> Pid {
        Pid::from_internal(self.fields().requester)
    }

    /// Reference backed by the signal's embedded ordinary reference words.
    pub fn reference(&self) -> Term {
        self.fields().reference
    }

    /// Reply heap reserve computed by the sending BIF.
    pub fn reserve_size(&self) -> usize {
        self.fields().reserve_size
    }

    /// Flags calculated by process_info_bif.
    pub fn flags(&self) -> i32 {
        self.fields().flags
    }

    /// The resolved selectors in request order.
    pub fn items(&self) -> &[i32] {
        let sig = self.fields();
        // SAFETY: new initialized every slot and the owned signal retains the array.
        unsafe { std::slice::from_raw_parts(sig.item_ix, sig.len) }
    }

    /// The optional array of owned selector arguments.
    pub fn extras(&self) -> Option<&[Term]> {
        let sig = self.fields();
        if sig.item_extra.is_null() {
            return None;
        }
        // SAFETY: new initialized every slot of the optional array.
        Some(unsafe { std::slice::from_raw_parts(sig.item_extra, sig.len) })
    }

    /// Queue the signal directly from its embedded ErtsNonMsgSignal header.
    pub fn into_signal(self) -> OwnedSignal<Event> {
        let header = self.0.cast();
        std::mem::forget(self);
        OwnedSignal::host_node(header, sigtag::make_tag(sigtag::OP_PROCESS_INFO, 0, 0))
    }

    /// Read flags before the handler removes the signal from the middle queue.
    ///
    /// # Safety
    ///
    /// `header` belongs to a live, queued `ErtsProcessInfoSig`.
    pub unsafe fn queued_flags(header: NonNull<SignalNode<Event>>) -> i32 {
        let flags = header
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(offset_of!(ErtsProcessInfoSig, flags));
        // SAFETY: flags is initialized before enqueue and is never mutated while queued.
        unsafe { flags.cast::<i32>().read() }
    }

    /// Reclaim the request after its header leaves the signal queue.
    ///
    /// # Safety
    ///
    /// The live, removed process info signal was transferred by `into_signal` exactly once.
    pub(crate) unsafe fn take_host(header: NonNull<u8>) -> Self {
        Self(header.cast())
    }

    /// `sizeof(ErtsProcessInfoSig) + (len - 1) * sizeof(int)` of the request at `header`.
    ///
    /// Contract: `header` is a queued process-info signal, not taken out while the call runs.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_signal_size,
    // ERTS_SIG_Q_OP_PROCESS_INFO), OTP-29.1.1.
    pub(crate) fn signal_size(header: NonNull<u8>) -> usize {
        // SAFETY: the contract; `len` is written before the signal is queued and not after.
        let len = unsafe { (*header.cast::<ErtsProcessInfoSig>().as_ptr()).len };
        size_of::<ErtsProcessInfoSig>() + (len.wrapping_sub(1)).wrapping_mul(size_of::<i32>())
    }

    /// The signal header this request owns.
    pub(crate) fn header(&self) -> NonNull<u8> {
        self.0.cast()
    }
}

impl Clone for ProcessInfoRequest {
    fn clone(&self) -> Self {
        let mut copied = Self::new(
            self.requester(),
            self.reference(),
            self.items(),
            self.extras(),
            self.flags(),
            0,
        );
        // SAFETY: the newly allocated copy belongs exclusively to this clone.
        unsafe { copied.0.as_mut().reserve_size = self.reserve_size() };
        copied
    }
}

impl std::fmt::Debug for ProcessInfoRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessInfoRequest")
            .field("requester", &self.requester())
            .field("items", &self.items())
            .finish_non_exhaustive()
    }
}

impl PartialEq for ProcessInfoRequest {
    fn eq(&self, other: &Self) -> bool {
        self.requester() == other.requester() && exact_eq(self.reference(), other.reference())
    }
}

impl Eq for ProcessInfoRequest {}

impl Drop for ProcessInfoRequest {
    // Port of destroy_process_info_sig, OTP-29.1.1.
    fn drop(&mut self) {
        if let Some(fragment) = NonNull::new(self.fields().extra_hfrag) {
            // SAFETY: the embedded fragment and its off-heap list belong to this signal.
            unsafe { arinsal_term::message::cleanup_inline_message_fragment(fragment) };
        }
        erts_free(ErtsAlcType::SIG_DATA, self.0.cast());
    }
}

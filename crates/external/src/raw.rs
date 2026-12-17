//! Pointer writes for the final, pre-sized ETF output buffer, the Binary behind a
//! referenced dist payload, and the live Eterm arrays a size/encode walk indexes.
//!
//! Port of erts/emulator/beam/external.c (`enc_term_int`), OTP-29.1.1. The size pass computed
//! the required output length before `enc_term_int` writes through its byte pointer.

use crate::dist::{ErtsDistOutputBuf, ErtsDistOutputBufMut};
use arinsal_term::Term;

/// Initialize `TTBContext c_buff` inside its final stack storage.
// Port of erts/emulator/beam/external.c (ERTS_INIT_TTBSizeContext,
// ERTS_INIT_TTBEncodeContext), OTP-29.1.1.
#[inline(always)]
pub(crate) fn initialize_ttb_storage(
    storage: &mut std::mem::MaybeUninit<super::TtbContextStorage>,
    dflags: u64,
    level: u8,
    iovec: bool,
) -> &mut super::TtbContextStorage {
    let storage = storage.as_mut_ptr();
    // Compression makes TTBSize use the binary path even for term_to_iovec.
    let iovec = iovec && level == 0;
    // SAFETY: `storage` points to uninitialized, aligned storage for TtbContextStorage. Every
    // field, including the embedded TtbContext, is initialized once before the returned borrow.
    unsafe {
        std::ptr::addr_of_mut!((*storage).context).write(std::mem::MaybeUninit::uninit());
        std::ptr::addr_of_mut!((*storage).initialized).write(false);
        let context = std::ptr::addr_of_mut!((*storage).context).cast::<super::TtbContext>();
        std::ptr::addr_of_mut!((*context).state).write(super::TtbState::Size);
        std::ptr::addr_of_mut!((*context).dflags).write(dflags);
        std::ptr::addr_of_mut!((*context).level).write(level);
        let mut size = super::TtbSizeContext::new(dflags);
        // `context->s.sc.vlen = iovec ? 0 : -1` (compression already cleared iovec).
        if iovec {
            size.vlen = 0;
        }
        std::ptr::addr_of_mut!((*context).size).write(size);
        std::ptr::addr_of_mut!((*context).encode).write(super::TtbEncodeContext::new());
        std::ptr::addr_of_mut!((*context).iov).write(None);
        std::ptr::addr_of_mut!((*storage).initialized).write(true);
        &mut *storage
    }
}

/// `erts_new_binary(p, size, &bytes)`: a binary of `size` bytes whose payload is not
/// initialized, and the output pointer to it.
// Port of erts/emulator/beam/erl_bits.c (erts_new_binary), OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_new_binary<H: arinsal_term::HeapAlloc>(heap: &mut H, size: usize) -> (Term, Ep) {
    let (bin, address) = arinsal_term::TermBuilder::new(heap).bitstring_with_address(size * 8);
    (bin, Ep(std::ptr::with_exposed_provenance_mut(address)))
}

/// `erts_new_binary` for the compressed simple encode, whose payload zlib writes as a byte
/// slice (`erl_zlib_compress2`); it is zeroed first because a Rust slice must be initialized.
// Port of erts/emulator/beam/erl_bits.c (erts_new_binary), OTP-29.1.1.
pub(crate) fn erts_new_binary_bytes<H: arinsal_term::HeapAlloc>(
    heap: &mut H,
    size: usize,
) -> (Term, &mut [u8]) {
    let (bin, ep) = erts_new_binary(heap, size);
    // SAFETY: the fresh payload has `size` writable bytes that only this slice views; it lives
    // no longer than the heap borrow, before the binary can be shrunk or collected.
    let bytes = unsafe {
        ep.0.write_bytes(0, size);
        std::slice::from_raw_parts_mut(ep.0, size)
    };
    (bin, bytes)
}

/// `erts_shrink_binary_term(bin, size)` of the simple encode's fresh binary.
// Port of erts/emulator/beam/erl_bits.c (erts_shrink_binary_term), OTP-29.1.1.
#[inline(always)]
pub(crate) fn shrink_binary_term(bin: Term, size: usize) -> Term {
    // SAFETY: only erts_term_to_binary_simple calls this, on the binary it just allocated with
    // erts_new_binary, after writing its first `size` bytes; no payload view is left.
    unsafe { arinsal_term::raw::erts_shrink_binary_term(bin, size) }
}

/// The `LOCAL_EXT` hash of a context-less `enc_term`: the hash of the bytes from after the
/// hash field at `lext_hash` to `end`, stored in that field.
// Port of erts/emulator/beam/external.c (enc_term_int: `if (dflags & DFLAG_LOCAL_EXT)` at the
// end, `ctx == NULL`), OTP-29.1.1.
#[inline(never)]
pub(crate) fn put_local_ext_hash(lext_hash: Ep, end: Ep) {
    let body = lext_hash.add(4);
    // SAFETY: enc_term wrote every byte from the end of the hash field to `end` in one buffer.
    let bytes = unsafe { std::slice::from_raw_parts(body.0, end.offset_from(body)) };
    lext_hash.put_int32(super::local_term_hash(bytes));
}

/// Access an initialized context in its stack storage.
#[inline(always)]
pub(crate) fn ttb_context_mut(storage: &mut super::TtbContextStorage) -> &mut super::TtbContext {
    debug_assert!(storage.initialized);
    // SAFETY: initialized is set only after all context fields were written; take/cleanup clear it.
    unsafe { storage.context.assume_init_mut() }
}

/// Transfer a stack context into the exported magic binary.
#[inline]
pub(crate) fn take_ttb_context(storage: &mut super::TtbContextStorage) -> super::TtbContext {
    debug_assert!(storage.initialized);
    storage.initialized = false;
    // SAFETY: the initialized flag establishes that the context has a live value. The field is
    // MaybeUninit, so this transfers it without running stack-storage drop glue.
    unsafe { storage.context.assume_init_read() }
}

/// `flatmap_get_keys` / `flatmap_get_values` of a live flatmap.
// Port of erts/emulator/beam/erl_map.h:92-102, OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_key_value_ptrs(map: Term) -> Option<(*const u64, *const u64, usize)> {
    let header = map.header()?;
    if header & 63 != 0x2c || header & 0xc0 != 0 {
        return None;
    }
    // SAFETY: a live flatmap stores size in word 1, the keys tuple in word 2, and `n` values
    // from word 3; the keys tuple is an arity-`n` tuple of live terms.
    unsafe {
        let p = map.raw_ptr();
        let n = *p.add(1) as usize;
        let keys = Term::from_raw_bits(*p.add(2));
        let keys_header = keys.header()?;
        if keys_header & 63 != 0 || (keys_header >> 6) as usize != n {
            return None;
        }
        Some((keys.raw_ptr().add(1), p.add(3), n))
    }
}

/// `RECORD_INST_P(obj)->values`: the address of the first value of a live native record
/// instance, which `record_view` has classified.
// Port of erts/emulator/beam/erl_record.h (ErtsRecordInstance.values), OTP-29.1.1.
#[inline(always)]
pub(crate) fn record_values(term: Term) -> u64 {
    // SAFETY: a live record instance stores its values from word 2 (after the header and the
    // definition).
    unsafe { term.raw_ptr().add(2) as u64 }
}

/// `byte *ep`: the encoder's position in the output buffer. The size pass
/// (`encode_size_struct_int`) has reserved every byte `enc_term_int` writes through it, and
/// the buffer (the result binary, the dist output buffer) does not move while a walk is
/// suspended, so positions saved on the work stack stay valid, as in erts.
// Port of `byte *ep` and put_int8/16/32/64 of erts/emulator/beam/external.c (enc_term_int) and
// erts/emulator/beam/sys.h, OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) struct Ep(*mut u8);

/// Write an unversioned external term and prepend its internal references to the row's chain.
///
/// # Safety
/// `out` must point to a stable, exclusive allocation with space for the result of
/// `erts_encode_ext_size_ets(term)`. The source term must be live and independent of that
/// allocation. Embedded references must be released by the compressed off-heap cleanup.
// Port of erts/emulator/beam/external.c (erts_encode_ext_ets), OTP-29.1.1.
pub unsafe fn erts_encode_ext_ets(
    term: arinsal_term::Term,
    out: *mut u8,
    off_heap: &mut usize,
) -> usize {
    let ep = Ep(out);
    let pass = super::enc_term_int(
        None,
        None,
        term,
        ep,
        super::TERM_TO_BINARY_DFLAGS | super::DFLAG_ETS_COMPRESSED,
        Some(off_heap),
        i64::MAX,
    );
    match pass {
        Ok(pass) => pass.ep.offset_from(ep),
        // erts `enc_term` returns the end pointer: the size pass already accepted the term.
        Err(error) => unreachable!("erts_encode_ext_ets: {error:?}"),
    }
}

// Port of erts/emulator/beam/external.c (BITSTRING_DEF in both encode passes), OTP-29.1.1.
pub(crate) fn ets_bitstring_internal_tag(
    term: arinsal_term::Term,
    pinned: arinsal_term::raw::PinnedBitstring,
) -> u8 {
    let binary = arinsal_term::raw::bitstring_br_val(term).expect("pinned BinRef");
    // SAFETY: the live, pinned bitstring holds the Binary header and its orig_size.
    let size = unsafe { binary.as_ptr().add(3).read() } as usize;
    if pinned.offset == 0
        && pinned.base == binary.as_ptr().wrapping_add(4) as u64
        && pinned.size.is_multiple_of(8)
        && pinned.size / 8 == size
    {
        super::BINARY_INTERNAL_REF
    } else {
        super::BITSTRING_INTERNAL_REF
    }
}

// Port of erts/emulator/beam/external.c (enc_term_int, BITSTRING_DEF), OTP-29.1.1.
pub(crate) fn put_ets_bitstring(
    ep: Ep,
    term: arinsal_term::Term,
    pinned: arinsal_term::raw::PinnedBitstring,
    off_heap: &mut usize,
) -> Ep {
    let tag = ets_bitstring_internal_tag(term, pinned);
    let mut ep = ep.put_int8(tag);
    let owner = arinsal_term::binary_owner(term).expect("pinned BinRef");
    // SAFETY: an off-heap bitstring is a live ErlSubBits whose orig word names its BinRef.
    let sub = unsafe { std::slice::from_raw_parts(term.raw_ptr(), 5) };
    if tag == super::BITSTRING_INTERNAL_REF {
        // SAFETY: the ErlSubBits layout contains five initialized native words.
        let bytes =
            unsafe { std::slice::from_raw_parts(sub.as_ptr().cast(), super::SUB_BITS_BYTES) };
        ep = ep.put(bytes);
    }
    let bin_ref = (sub[4] & !7) as *const u64;
    // SAFETY: the orig word of this live ErlSubBits points to its aligned BinRef.
    let header = unsafe { bin_ref.read() };
    let next = *off_heap;
    *off_heap = ep.word() as usize;
    ep.put(&header.to_ne_bytes())
        .put(&(owner.into_raw() as u64).to_ne_bytes())
        .put(&next.to_ne_bytes())
}

// Port of erts/emulator/beam/external.c (enc_term_int, REF_DEF), OTP-29.1.1.
pub(crate) fn put_ets_magic_ref(ep: Ep, term: arinsal_term::Term, off_heap: &mut usize) -> Ep {
    let ep = ep.put_int8(super::MAGIC_REF_INTERNAL_REF);
    let owner = term.magic_owner().expect("magic reference");
    // SAFETY: the live ErtsMRefThing's first word holds its initialized header.
    let header = unsafe { term.raw_ptr().read() };
    let next = *off_heap;
    *off_heap = ep.word() as usize;
    ep.put(&header.to_ne_bytes())
        .put(&(arinsal_term::MagicBin::into_binary_ref(owner).into_raw() as u64).to_ne_bytes())
        .put(&next.to_ne_bytes())
}

impl Ep {
    /// `output + at`.
    #[inline(always)]
    pub(crate) fn new(output: &mut [u8], at: usize) -> Self {
        debug_assert!(at <= output.len());
        Self(output.as_mut_ptr().wrapping_add(at))
    }

    /// `(byte *) WSTACK_POP(s)`.
    #[inline(always)]
    pub(crate) fn from_word(word: u64) -> Self {
        Self(word as *mut u8)
    }

    /// `(UWord) ep`.
    #[inline(always)]
    pub(crate) fn word(self) -> u64 {
        self.0 as u64
    }

    /// `ep + len`.
    #[inline(always)]
    pub(crate) fn add(self, len: usize) -> Self {
        Self(self.0.wrapping_add(len))
    }

    /// `ep - base`.
    #[inline(always)]
    pub(crate) fn offset_from(self, base: Self) -> usize {
        self.0 as usize - base.0 as usize
    }

    /// `sys_memcpy(ep, bytes, n); ep += n`.
    #[inline(always)]
    pub(crate) fn put(self, bytes: &[u8]) -> Self {
        // SAFETY: the size pass reserved this range of the output (see the type); the source
        // is a live term, atom name or local value, which the private output cannot overlap.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.0, bytes.len()) }
        self.add(bytes.len())
    }

    /// `put_int8(v, ep); ep++`.
    #[inline(always)]
    pub(crate) fn put_int8(self, value: u8) -> Self {
        self.put(&[value])
    }

    /// `put_int16(v, ep); ep += 2`.
    #[inline(always)]
    pub(crate) fn put_int16(self, value: u16) -> Self {
        self.put(&value.to_be_bytes())
    }

    /// `put_int32(v, ep); ep += 4`.
    #[inline(always)]
    pub(crate) fn put_int32(self, value: u32) -> Self {
        self.put(&value.to_be_bytes())
    }

    /// `put_int64(v, ep); ep += 8`.
    #[inline(always)]
    pub(crate) fn put_int64(self, value: u64) -> Self {
        self.put(&value.to_be_bytes())
    }

    /// `copy_binary_to_buffer(ep, dst_offset, src, src_offset, size)`.
    #[inline(always)]
    pub(crate) fn copy_binary_to_buffer(
        self,
        dst_offset: usize,
        src: u64,
        src_offset: usize,
        size: usize,
    ) {
        // Port of erts/emulator/beam/erl_bits.h (copy_binary_to_buffer), OTP-29.1.1: the
        // alignment test comes first, so the byte-aligned copy is one `sys_memcpy` of
        // `BYTE_SIZE(size)` bytes.
        if size == 0 {
            return;
        }
        let destination = self.add(dst_offset / 8);
        let source = (src as *const u8).wrapping_add(src_offset / 8);
        if (dst_offset | src_offset | size).is_multiple_of(8) {
            // SAFETY: `src` is the base of a live bitstring that `ERTS_PIN_BITSTRING` pinned
            // and `src_offset + size` lies inside it; the size pass reserved the destination
            // range, which the source cannot overlap.
            unsafe { std::ptr::copy_nonoverlapping(source, destination.0, size / 8) }
            return;
        }
        let dst_offset = dst_offset % 8;
        // SAFETY: as above, for the bytes the unaligned bit ranges touch.
        let (source, destination) = unsafe {
            (
                std::slice::from_raw_parts(source, (src_offset % 8 + size).div_ceil(8)),
                std::slice::from_raw_parts_mut(destination.0, (dst_offset + size).div_ceil(8)),
            )
        };
        arinsal_term::erl_bits::copy_binary_to_buffer(
            destination,
            dst_offset,
            source,
            src_offset % 8,
            size,
        )
        .expect("the windows hold the copied range");
    }

    /// The `len` encoded bytes at this position (the body `LOCAL_EXT` hashes).
    #[inline]
    pub(crate) fn bytes<'a>(self, len: usize) -> &'a [u8] {
        // SAFETY: the walk has written these bytes of its output buffer and writes nothing
        // while the hash reads them.
        unsafe { std::slice::from_raw_parts(self.0, len) }
    }
}

/// The Binary (`br->val`) that keeps the payload of a byte-aligned off-heap bitstring alive
/// and the payload's address, with one reference taken (`erts_refc_inc` of
/// `store_in_vec_aux`). `None` when the payload is not referenceable: on heap, not
/// byte-aligned, or a binary still writable. The encoder pins the
/// term's writable binary first (`ERTS_PIN_BITSTRING`), so only a binary whose writer is not
/// this term stays writable.
// Port of erts/emulator/beam/external.c (enc_term_int, BITSTRING_DEF: ERTS_PIN_BITSTRING
// and `store_in_vec(ctx, ep, br->val, obj, base, BYTE_SIZE(size))`), OTP-29.1.1.
pub(crate) fn refc_payload(
    term: arinsal_term::Term,
) -> Option<(arinsal_alloc::raw::OwnedBinaryRef, usize)> {
    let view = arinsal_term::raw::BinRef::try_from(term).ok()?;
    let owner = view.retain_owner()?;
    if owner.is_writable() {
        return None;
    }
    if !view.start_bit().is_multiple_of(8) {
        return None;
    }
    let base = view.window().as_ptr() as usize + view.start_bit() / 8;
    Some((owner, base))
}

/// `SysIOVec` (erl_driver.h): `iov_base`, `iov_len`.
pub(crate) const SYSIOVEC_SZ: usize = 16;
/// `ErlDrvBinary *` (erl_driver.h): one `binv` slot.
pub(crate) const BINV_SZ: usize = 8;
/// `Eterm`: one `termv` slot.
pub(crate) const TERMV_SZ: usize = 8;

/// One distribution `iov` entry and the reference held in its `binv` slot.
// Port of erts/emulator/beam/erl_driver.h (ErlIOVec iov/binv), OTP-29.1.1.
pub struct DistIov {
    bin: arinsal_alloc::raw::OwnedBinaryRef,
    base: usize,
    pub(crate) len: usize,
}

impl DistIov {
    /// The owned Binary reference and the original address and length of the element.
    pub fn into_parts(self) -> (arinsal_alloc::raw::OwnedBinaryRef, *const u8, usize) {
        (self.bin, self.base as *const u8, self.len)
    }
}

impl std::fmt::Debug for DistIov {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DistIov").field("len", &self.len).finish()
    }
}

/// Where the `iov[vlen]` and `binv[vlen]` arrays lie among the records in front of the data
/// of a signal's driver Binary (`erts_ttb_iov_init` on the memory of `alloc_dist_obufs`).
/// The slots are written only through [`ObufMeta`] and [`ObufBin`], which keep the slot
/// invariant: a nonempty slot names a span of the signal's Binary or a pinned bitstring.
/// The slot's Binary or rooted bitstring keeps the span alive, including when a resource's
/// bytes are outside its Binary allocation.
#[derive(Clone, Copy, Debug)]
struct IovArrays {
    iov: usize,
    vlen: usize,
    /// `ctx->termv != NULL`: the `termv[vlen]` array follows `binv` (`term_to_iovec`).
    termv: bool,
}

impl IovArrays {
    fn binv(self) -> usize {
        self.iov + SYSIOVEC_SZ * self.vlen
    }

    fn termv(self) -> usize {
        self.binv() + BINV_SZ * self.vlen
    }

    fn end(self) -> usize {
        self.termv() + if self.termv { TERMV_SZ * self.vlen } else { 0 }
    }

    /// Panics when `at .. at + len` touches the arrays: they are written only through the
    /// typed slot operations.
    fn check_outside(self, at: usize, len: usize) {
        assert!(
            len == 0 || at + len <= self.iov || self.end() <= at,
            "a record write stays outside the iov/binv arrays"
        );
    }

    /// The payload offsets of `iov[ix].iov_base`, `iov[ix].iov_len` and `binv[ix]`.
    fn slot(self, ix: usize) -> (usize, usize, usize) {
        assert!(ix < self.vlen, "the size pass counted the I/O vector");
        let at = self.iov + SYSIOVEC_SZ * ix;
        (at, at + 8, self.binv() + BINV_SZ * ix)
    }
}

fn get_word(bytes: &[u8], at: usize) -> usize {
    u64::from_ne_bytes(bytes[at..at + 8].try_into().expect("8 bytes")) as usize
}

fn put_word(bytes: &mut [u8], at: usize, value: usize) {
    bytes[at..at + 8].copy_from_slice(&(value as u64).to_ne_bytes());
}

/// Takes back the counted reference a `binv` slot holds (no refcount change).
///
/// # Safety
/// `header` was stored in a `binv` slot by this module from a reference whose count the
/// slot kept (`std::mem::forget` of a clone), and the slot is cleared before the count is
/// used, so the Binary is live and the count is taken back once.
// Port of erts/emulator/beam/dist.c (free_dist_obuf: `driver_free_binary(binv[i])`, and the
// transfer of `binv` to the port in dist_port_commandv), OTP-29.1.1.
unsafe fn binv_reclaim(header: usize) -> arinsal_alloc::raw::OwnedBinaryRef {
    debug_assert!(header != 0 && header.is_multiple_of(8));
    // SAFETY: the binv slot held one count on this live Binary.
    unsafe { arinsal_alloc::raw::OwnedBinaryRef::from_raw_held(header as *const u64) }
}

/// The counted reference `binv[ix]` holds, as a slot value (the clone's count is kept by the
/// slot).
fn binv_count(bin: &arinsal_alloc::raw::OwnedBinaryRef) -> usize {
    bin.clone().into_raw() as usize
}

/// Releases every counted reference of the slots in `meta` and clears them.
fn release_slots(meta: &mut [u8], arrays: IovArrays) {
    for ix in 0..arrays.vlen {
        let (base, len, binv) = arrays.slot(ix);
        let header = get_word(meta, binv);
        put_word(meta, base, 0);
        put_word(meta, len, 0);
        put_word(meta, binv, 0);
        if header != 0 {
            // SAFETY: a non-null slot was set by binv_count / ObufBin::set_ref (slot
            // invariant) and is cleared above.
            drop(unsafe { binv_reclaim(header) });
        }
    }
}

/// The driver Binary of a signal's output buffers from `alloc_dist_obufs` until `FIN`, owned
/// by the encode (refcount 1): the records (`obuf[]`, `iov[]`, `binv[]`, the fragments'
/// `ErlIOVec`s) at `0..data_off`, the data after. Dropped before `FIN`, it releases the
/// references its slots took (erts_dsend_context_dtor's free_dist_obuf).
// Port of erts/emulator/beam/dist.c (alloc_dist_obufs), external.c (erts_ttb_iov_init),
// OTP-29.1.1.
pub(crate) struct ObufBlock {
    block: Option<arinsal_alloc::typed::BinaryBlock>,
    arrays: IovArrays,
    data_off: usize,
}

impl ObufBlock {
    /// `erts_bin_drv_alloc(size)` with the arrays of `vlen` slots at payload offset `iov`,
    /// cleared, and the data from `data_off`.
    pub(crate) fn alloc(size: usize, iov: usize, vlen: usize, data_off: usize) -> Self {
        let arrays = IovArrays {
            iov,
            vlen,
            termv: false,
        };
        assert!(arrays.end() <= data_off && data_off <= size);
        // erts_bin_drv_alloc never fails (it aborts on out of memory).
        let mut block = arinsal_alloc::typed::BinaryBlock::drv_alloc(size);
        block.bytes_mut_unique().expect("a fresh Binary is unique")[iov..arrays.end()].fill(0);
        Self {
            block: Some(block),
            arrays,
            data_off,
        }
    }

    /// The driver Binary each output buffer will reference.
    // Port of erts/emulator/beam/dist.c (alloc_dist_obufs), OTP-29.1.1.
    pub(crate) fn header(&self) -> usize {
        self.block
            .as_ref()
            .expect("the send owns the Binary until FIN")
            .view()
            .header_ptr() as usize
    }

    /// The records and the data, borrowed for one phase of the encode.
    pub(crate) fn split(&mut self) -> (ObufMeta<'_>, &mut [u8]) {
        let payload = self
            .block
            .as_mut()
            .and_then(|block| block.bytes_mut_unique())
            .expect("the buffer is unique until FIN");
        let base = payload.as_ptr() as usize;
        let data = base + self.data_off..base + payload.len();
        let (meta, bin) = payload.split_at_mut(self.data_off);
        (
            ObufMeta {
                meta,
                arrays: self.arrays,
                data,
            },
            bin,
        )
    }

    /// `FIN`: every element of the signal's own buffer gets its `binv` reference
    /// (`binv[i] = bin` with `erts_refc_inc`), and the Binary becomes shared by the output
    /// buffers.
    // Port of erts/emulator/beam/dist.c (erts_dsig_send, ERTS_DSIG_SEND_PHASE_FIN), OTP-29.1.1.
    pub(crate) fn into_shared(mut self, fragments: usize) -> ErtsDistOutputBufs {
        let mut block = self.block.take().expect("the buffer is owned until FIN");
        let header = block.view().header_ptr() as usize;
        let payload = block
            .bytes_mut_unique()
            .expect("the buffer is unique until FIN");
        let base = payload.as_ptr() as usize;
        let mut refs = 0;
        for ix in 0..self.arrays.vlen {
            let (_, len, binv) = self.arrays.slot(ix);
            if get_word(payload, binv) == 0 && get_word(payload, len) != 0 {
                put_word(payload, binv, header);
                refs += 1;
            }
        }
        for ix in 0..fragments - 1 {
            put_word(payload, OBUF_SZ * ix, base + OBUF_SZ * (ix + 1));
        }
        let last = OBUF_SZ * (fragments - 1);
        put_word(payload, last, 0);
        let bin = block.into_reference();
        debug_assert_eq!(bin.payload_ptr() as usize, base);
        for _ in 0..refs + fragments - 1 {
            // Each populated slot and each fragment owns a count on the Binary.
            binv_count(&bin);
        }
        bin.into_raw();
        ErtsDistOutputBufs {
            first: base,
            fragments,
        }
    }
}

/// `ctx->obuf` and `ctx->fragments`: the contiguous output buffers the send still owns.
// Port of erts/emulator/beam/dist.c (erts_dsig_send, ERTS_DSIG_SEND_PHASE_SEND), OTP-29.1.1.
#[derive(Default)]
pub struct ErtsDistOutputBufs {
    first: usize,
    fragments: usize,
}

impl ErtsDistOutputBufs {
    /// The number of fragments still owned by the send.
    pub fn len(&self) -> usize {
        self.fragments
    }

    /// Whether all fragments have been enqueued.
    pub fn is_empty(&self) -> bool {
        self.fragments == 0
    }

    /// Counts the contiguous prefix the send can enqueue in this slice.
    // Port of erts/emulator/beam/dist.c (erts_dsig_send, ERTS_DSIG_SEND_PHASE_SEND), OTP-29.1.1.
    pub fn count_while(&self, mut accept: impl FnMut(&ErtsDistOutputBuf) -> bool) -> usize {
        for ix in 0..self.fragments {
            let obuf = ObufBin(self.first + OBUF_SZ * ix);
            let buf = std::mem::ManuallyDrop::new(ErtsDistOutputBuf::new(obuf));
            if !accept(&buf) {
                return ix;
            }
        }
        self.fragments
    }

    /// Terminates the accepted fragment chain, links it under the destination's queue lock,
    /// and advances the send to the remaining fragments.
    // Port of erts/emulator/beam/dist.c (erts_dsig_send, ERTS_DSIG_SEND_PHASE_SEND), OTP-29.1.1.
    pub fn enqueue(&mut self, fragments: usize, dst: &mut ErtsDistOutputQueue) {
        if fragments == 0 {
            return;
        }
        assert!(fragments <= self.fragments);
        let last = self.first + OBUF_SZ * (fragments - 1);
        ObufBin(last).set_next(0);
        dst.append(&mut ErtsDistOutputQueue {
            first: self.first,
            last,
        });
        self.fragments -= fragments;
        self.first += OBUF_SZ * fragments;
    }
}

impl Drop for ErtsDistOutputBufs {
    // Port of erts/emulator/beam/dist.c (erts_dsend_context_dtor), OTP-29.1.1.
    fn drop(&mut self) {
        for ix in 0..self.fragments {
            drop(ErtsDistOutputBuf::new(ObufBin(self.first + OBUF_SZ * ix)));
        }
    }
}

impl Drop for ObufBlock {
    fn drop(&mut self) {
        if let Some(payload) = self
            .block
            .as_mut()
            .and_then(|block| block.bytes_mut_unique())
        {
            release_slots(&mut payload[..self.data_off], self.arrays);
        }
    }
}

/// The records of an [`ObufBlock`] during one phase of the encode: the `obuf`/`ErlIOVec`
/// words freely, the `iov`/`binv` slots only as elements whose range is checked.
// Port of erts/emulator/beam/external.c (store_in_vec_aux writes into ctx->iov/binv),
// OTP-29.1.1.
pub(crate) struct ObufMeta<'a> {
    meta: &'a mut [u8],
    arrays: IovArrays,
    /// The addresses of the data of the signal's own buffer.
    data: std::ops::Range<usize>,
}

/// The `ERTS_ALC_T_T2B_VEC` block of a `term_to_iovec` encode: `iov[vlen]`, `binv[vlen]`,
/// `termv[vlen]` and the fragments' `ErlIOVec`s (`erts_ttb_iov_init(ctx, !0, ...)`). A
/// referenced slot keeps its term in `termv` instead of a count (`binv` is not counted), so
/// the block is freed without touching the Binaries (`erts_free(ERTS_ALC_T_T2B_VEC, iov)`).
// Port of erts/emulator/beam/external.c (erts_ttb_iov_size, erts_ttb_iov_init,
// erts_term_to_binary_int TTBSize), OTP-29.1.1.
pub(crate) struct T2bVecBlock {
    meta: Box<[u8]>,
    arrays: IovArrays,
}

impl T2bVecBlock {
    /// `erts_alloc(ERTS_ALC_T_T2B_VEC, erts_ttb_iov_size(!0, vlen, fragments))`, with the
    /// arrays at offset 0.
    pub(crate) fn alloc(size: usize, vlen: usize) -> Self {
        let arrays = IovArrays {
            iov: 0,
            vlen,
            termv: true,
        };
        assert!(arrays.end() <= size);
        Self {
            meta: vec![0; size].into_boxed_slice(),
            arrays,
        }
    }

    /// The records with the result binary's data at addresses `data`.
    pub(crate) fn meta(&mut self, data: std::ops::Range<usize>) -> ObufMeta<'_> {
        ObufMeta {
            meta: &mut self.meta,
            arrays: self.arrays,
            data,
        }
    }

    /// `iov[ix]` as `(iov_base, iov_len)` and `termv[ix]`.
    pub(crate) fn slot(&self, ix: usize) -> (usize, usize, Term) {
        let (b, l, _) = self.arrays.slot(ix);
        let term = arinsal_term::raw::term_from_bits(get_word(
            &self.meta,
            self.arrays.termv() + TERMV_SZ * ix,
        ) as u64);
        (get_word(&self.meta, b), get_word(&self.meta, l), term)
    }
}

impl ObufMeta<'_> {
    /// The same records for a shorter borrow.
    pub(crate) fn reborrow(&mut self) -> ObufMeta<'_> {
        ObufMeta {
            meta: self.meta,
            arrays: self.arrays,
            data: self.data.clone(),
        }
    }

    /// The bytes of `iov[ix]` (`iov[ix].iov_base`, `iov[ix].iov_len`): an own element in the
    /// encoder's data, a referenced one in the Binary of its `termv` term.
    pub(crate) fn iov_bytes(&self, ix: usize) -> &[u8] {
        let (b, l, _) = self.arrays.slot(ix);
        let (base, len) = (get_word(self.meta, b), get_word(self.meta, l));
        if len == 0 {
            return &[];
        }
        // SAFETY: an own element lies inside `data`, the live result binary the encoder wrote
        // up to the current element. A referenced slot names the pinned span of the bitstring
        // `termv[ix]`: the term is reachable from the encoded term (the trap state holds it)
        // and the process has GC disabled while the encode traps (erts_set_gc_state(p, 0)),
        // so the Binary stays live and unwritten for the borrow.
        unsafe { std::slice::from_raw_parts(base as *const u8, len) }
    }

    /// A record word at payload offset `at`.
    pub(crate) fn word(&self, at: usize) -> usize {
        get_word(self.meta, at)
    }

    /// Writes a record word outside the arrays.
    pub(crate) fn set_word(&mut self, at: usize, value: usize) {
        self.arrays.check_outside(at, 8);
        put_word(self.meta, at, value);
    }

    /// The address of the first data byte.
    pub(crate) fn data_base(&self) -> usize {
        self.data.start
    }

    /// The start of the driver Binary's payload.
    pub(crate) fn base(&self) -> usize {
        self.meta.as_ptr() as usize
    }

    /// `iov[ix].iov_len`.
    pub(crate) fn iov_len(&self, ix: usize) -> usize {
        get_word(self.meta, self.arrays.slot(ix).1)
    }

    /// `iov[ix]` = `len` bytes at address `base` of the signal's own data, `binv[ix]` null
    /// until FIN (the reference is taken by [`ObufBlock::into_shared`]).
    pub(crate) fn set_own(&mut self, ix: usize, base: usize, len: usize) {
        let (b, l, binv) = self.arrays.slot(ix);
        assert_eq!(
            get_word(self.meta, binv),
            0,
            "an own element holds no count"
        );
        assert!(
            len == 0 || (self.data.start <= base && base + len <= self.data.end),
            "an own element lies in the signal's data"
        );
        put_word(self.meta, b, base);
        put_word(self.meta, l, len);
        if self.arrays.termv {
            // `ctx->termv[vlen] = THE_NON_VALUE`.
            self.put_term(ix, Term::NON_VALUE);
        }
    }

    /// `iov[ix]` is the pinned bitstring span at `base`. The slot keeps `term` in `termv`
    /// or takes a count on `bin` when `termv` is absent.
    pub(crate) fn set_ref(
        &mut self,
        ix: usize,
        bin: &arinsal_alloc::raw::OwnedBinaryRef,
        term: Term,
        base: usize,
        len: usize,
    ) {
        let (b, l, binv) = self.arrays.slot(ix);
        assert_eq!(get_word(self.meta, binv), 0, "the slot is free");
        put_word(self.meta, b, base);
        put_word(self.meta, l, len);
        if self.arrays.termv {
            put_word(self.meta, binv, bin.header_ptr() as usize);
            self.put_term(ix, term);
        } else {
            put_word(self.meta, binv, binv_count(bin));
        }
    }

    fn put_term(&mut self, ix: usize, term: Term) {
        assert!(ix < self.arrays.vlen);
        put_word(
            self.meta,
            self.arrays.termv() + TERMV_SZ * ix,
            term.tagged_word() as usize,
        );
    }

    /// Releases the references the slots hold (an encode that failed).
    pub(crate) fn release_slots(&mut self) {
        release_slots(self.meta, self.arrays);
    }
}

/// `ErtsDistOutputBuf` in the driver Binary's payload. Pointer fields are stored as
/// addresses. The last word contains `ignore_busy` and padding.
// Port of erts/emulator/beam/erl_node_tables.h (ErtsDistOutputBuf), OTP-29.1.1.
pub(crate) const OBUF_SZ: usize = 32;
pub(crate) const OBUF_BIN: usize = 8;
pub(crate) const OBUF_EIOV: usize = 16;
pub(crate) const OBUF_IGNORE_BUSY: usize = 24;

/// A pointer to an output buffer, kept alive by the count in `obuf->bin`.
// Port of erts/emulator/beam/erl_node_tables.h (ErtsDistOutputBuf), OTP-29.1.1.
pub(crate) struct ObufBin(usize);

impl ObufBin {
    fn next(&self) -> usize {
        self.word(self.0)
    }

    fn set_next(&mut self, next: usize) {
        self.set_word(self.0, next);
    }

    fn header(&self) -> usize {
        self.word(self.0 + OBUF_BIN)
    }

    fn binary(&self) -> arinsal_alloc::raw::BinaryView<'_> {
        // SAFETY: this live buffer owns a count on the driver Binary stored in its record.
        unsafe { arinsal_alloc::raw::BinaryView::from_header(self.header() as *const u64) }
    }

    /// Releases the count held in `obuf->bin` after the `binv` references are gone.
    // Port of erts/emulator/beam/dist.c (free_dist_obuf), OTP-29.1.1.
    pub(crate) fn release(&mut self) {
        // SAFETY: the owner calls this once, after releasing this buffer's I/O slots.
        drop(unsafe {
            arinsal_alloc::raw::OwnedBinaryRef::from_raw_held(self.header() as *const u64)
        });
    }

    /// `obuf->eiov`.
    pub(crate) fn eiov(&self) -> usize {
        self.word(self.0 + OBUF_EIOV)
    }

    /// `obuf->ignore_busy`.
    pub(crate) fn ignore_busy(&self) -> bool {
        (self.word(self.0 + OBUF_IGNORE_BUSY) as u32) != 0
    }

    fn slot(&self, ix: usize) -> (usize, usize, usize) {
        use crate::dist::{EIOV_BINV, EIOV_IOV, EIOV_VSIZE};
        let eiov = self.eiov();
        assert!(ix < self.word(eiov + EIOV_VSIZE));
        let iov = self.word(eiov + EIOV_IOV) + SYSIOVEC_SZ * ix;
        let binv = self.word(eiov + EIOV_BINV) + BINV_SZ * ix;
        (iov, iov + 8, binv)
    }

    /// The payload offset of an address in the data.
    pub(crate) fn data_offset(&self, addr: usize) -> usize {
        let binary = self.binary();
        let offset = addr - binary.bytes_ptr() as usize;
        assert!(offset <= binary.capacity().expect("a driver Binary has a size"));
        offset
    }

    /// A word in this buffer's record, I/O vector, or slots.
    pub(crate) fn word(&self, at: usize) -> usize {
        // SAFETY: callers address only aligned words in this live buffer's records.
        unsafe { (at as *const usize).read() }
    }

    /// Writes a word in this buffer's record, I/O vector, or slots.
    pub(crate) fn set_word(&mut self, at: usize, value: usize) {
        // SAFETY: callers address only aligned words owned exclusively by this buffer.
        unsafe { (at as *mut usize).write(value) }
    }

    /// `len` bytes at payload offset `offset` written by the holder of one output buffer:
    /// `erts_encode_ext_dist_header_finalize` rewrites the buffer's dist header and its
    /// `ErlIOVec` in place although every fragment references the same Binary.
    // Port of erts/emulator/beam/external.c (erts_encode_ext_dist_header_finalize: the header
    // is written backwards into `ob->eiov->iov[1]`), OTP-29.1.1.
    pub(crate) fn bytes_mut(&mut self, offset: usize, len: usize) -> &mut [u8] {
        let binary = self.binary();
        let ptr = binary.bytes_ptr().cast_mut();
        assert!(offset + len <= binary.capacity().expect("a driver Binary has a size"));
        // SAFETY: the finalizer writes only its fragment's header or reserved bytes of its
        // encoded data. The driver Binary is pinned and other fragments have disjoint ranges.
        unsafe { std::slice::from_raw_parts_mut(ptr.add(offset), len) }
    }

    /// The bytes of `iov[ix]`, borrowed for as long as this reference (which keeps the
    /// slot's `binv` count, released only through `&mut self`).
    pub(crate) fn iov_bytes(&self, ix: usize) -> &[u8] {
        let (b, l, _) = self.slot(ix);
        let len = self.word(l);
        if len == 0 {
            return &[];
        }
        let base = self.word(b);
        // SAFETY: the slot names a pinned bitstring span or a span in the signal's Binary.
        // Its count is released only by `take_ref` through `&mut self`.
        unsafe { std::slice::from_raw_parts(base as *const u8, len) }
    }

    /// The Binary retained by `binv[ix]`, borrowed by the port's output callback.
    pub(crate) fn iov_binary(&self, ix: usize) -> *const u64 {
        self.word(self.slot(ix).2) as *const u64
    }

    /// `iov[ix]` with the reference `binv[ix]` holds, taken out of the slot (the slot is
    /// cleared).
    pub(crate) fn take_ref(&mut self, ix: usize) -> Option<DistIov> {
        let (b, l, binv) = self.slot(ix);
        let header = self.word(binv);
        let base = self.word(b);
        let len = self.word(l);
        self.set_word(b, 0);
        self.set_word(l, 0);
        self.set_word(binv, 0);
        if header == 0 {
            debug_assert_eq!(len, 0);
            return None;
        }
        // SAFETY: a non-null slot holds a count set by this module (slot invariant); it was
        // cleared above.
        let bin = unsafe { binv_reclaim(header) };
        Some(DistIov { bin, base, len })
    }

    /// `iov[ix]` = `len` bytes at payload offset `offset` of this Binary; the slot already
    /// holds its reference to this Binary (the header of `iov[1]` moved by finalize).
    pub(crate) fn set_own(&mut self, ix: usize, offset: usize, len: usize) {
        let (b, l, binv) = self.slot(ix);
        assert_eq!(
            self.word(binv),
            self.header(),
            "the slot holds its reference to this Binary"
        );
        let binary = self.binary();
        assert!(len != 0 && offset + len <= binary.capacity().expect("a driver Binary has a size"));
        let base = binary.bytes_ptr() as usize + offset;
        self.set_word(b, base);
        self.set_word(l, len);
    }

    /// The Binary `binv[ix]` references (header address) and the element's payload range in
    /// it.
    #[cfg(test)]
    pub(crate) fn slot_parts(&self, ix: usize) -> (usize, std::ops::Range<usize>) {
        let (b, l, binv) = self.slot(ix);
        let header = self.word(binv);
        let start = self.word(b) - (header + 4 * 8);
        (header, start..start + self.word(l))
    }
}

/// The first and last output buffers. Each node's Binary count belongs to this queue until
/// the node is unlinked. The owner supplies the lock of the containing DistEntry queue.
// Port of erts/emulator/beam/erl_node_tables.h (ErtsDistOutputQueue), OTP-29.1.1.
#[derive(Debug, Default)]
#[repr(C)]
pub struct ErtsDistOutputQueue {
    first: usize,
    last: usize,
}

impl ErtsDistOutputQueue {
    /// Whether the first buffer is null.
    pub fn is_empty(&self) -> bool {
        self.first == 0
    }

    /// Borrows the first buffer while its queue still owns it.
    // Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_1, erts_dist_command), OTP-29.1.1.
    pub fn front_mut(&mut self) -> Option<ErtsDistOutputBufMut<'_>> {
        (!self.is_empty()).then(|| self.borrow(self.first))
    }

    fn borrow(&mut self, addr: usize) -> ErtsDistOutputBufMut<'_> {
        ErtsDistOutputBufMut::new(ErtsDistOutputBuf::new(ObufBin(addr)), self)
    }

    /// Advances to `first->next` and transfers the former first buffer to the caller.
    // Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_1, erts_dist_command), OTP-29.1.1.
    pub fn pop_front(&mut self) -> Option<ErtsDistOutputBuf> {
        if self.is_empty() {
            return None;
        }
        let buf = ObufBin(self.first);
        self.first = buf.next();
        if self.is_empty() {
            self.last = 0;
        }
        Some(ErtsDistOutputBuf::new(buf))
    }

    /// Links the incoming chain at the tail and empties its queue.
    // Port of erts/emulator/beam/dist.c (clear_de_out_queues, erts_dist_command), OTP-29.1.1.
    pub fn append(&mut self, queue: &mut Self) {
        if queue.is_empty() {
            return;
        }
        if self.is_empty() {
            self.first = queue.first;
        } else {
            ObufBin(self.last).set_next(queue.first);
        }
        self.last = queue.last;
        queue.first = 0;
        queue.last = 0;
    }

    /// Walks the leading buffers, retaining the last accepted buffer for a single splice.
    // Port of erts/emulator/beam/dist.c (erts_dist_command: finalize_only), OTP-29.1.1.
    pub fn prefix_while(
        &mut self,
        mut accept: impl FnMut(ErtsDistOutputBufMut<'_>) -> bool,
    ) -> ErtsDistOutputQueuePrefix<'_> {
        let mut next = self.first;
        let mut last = 0;
        while next != 0 && accept(self.borrow(next)) {
            last = next;
            next = ObufBin(next).next();
        }
        ErtsDistOutputQueuePrefix {
            queue: self,
            last,
            next,
        }
    }
}

impl Drop for ErtsDistOutputQueue {
    // Port of erts/emulator/beam/dist.c (free_de_out_queues, erts_dsend_context_dtor),
    // OTP-29.1.1.
    fn drop(&mut self) {
        while let Some(buf) = self.pop_front() {
            drop(buf);
        }
    }
}

/// The split point in the source queue, held until the caller can link the accepted buffers.
// Port of erts/emulator/beam/dist.c (erts_dist_command: finalize_only), OTP-29.1.1.
pub struct ErtsDistOutputQueuePrefix<'a> {
    queue: &'a mut ErtsDistOutputQueue,
    last: usize,
    next: usize,
}

impl ErtsDistOutputQueuePrefix<'_> {
    /// Splices the accepted chain into the destination, leaving the remainder in its source.
    // Port of erts/emulator/beam/dist.c (erts_dist_command: finalize_only), OTP-29.1.1.
    pub fn append_to(self, dst: &mut ErtsDistOutputQueue) {
        if self.last == 0 {
            return;
        }
        if dst.is_empty() {
            dst.first = self.queue.first;
        } else {
            ObufBin(dst.last).set_next(self.queue.first);
        }
        dst.last = self.last;
        if self.next == 0 {
            self.queue.first = 0;
            self.queue.last = 0;
        } else {
            ObufBin(self.last).set_next(0);
            self.queue.first = self.next;
        }
    }
}

// The VM's dist.c and utils.c functions that external.c calls (`bad_dist_ext`). `safe`: a
// call's only precondition is that the definition has this signature, which the `const _`
// checks below and at each definition make the compiler enforce.
unsafe extern "Rust" {
    pub(crate) safe fn erts_kill_dist_connection(dep: &arinsal_term::DistEntryHead, conn_id: u32);
    pub(crate) safe fn erts_send_warning_to_logger_nogl(text: &str);
    pub(crate) safe fn erts_send_error_to_logger_nogl(text: &str);
}

/// Signature of `erts_kill_dist_connection` (dist.h).
pub type ErtsKillDistConnectionFn = fn(&arinsal_term::DistEntryHead, u32);
/// Signature of `erts_send_warning_to_logger_nogl` (global.h).
pub type ErtsSendWarningToLoggerNoglFn = fn(&str);

const _: ErtsKillDistConnectionFn = erts_kill_dist_connection;
/// Signature of `erts_send_error_to_logger_nogl` (global.h).
pub type ErtsSendErrorToLoggerNoglFn = fn(&str);

const _: ErtsSendWarningToLoggerNoglFn = erts_send_warning_to_logger_nogl;
const _: ErtsSendErrorToLoggerNoglFn = erts_send_error_to_logger_nogl;

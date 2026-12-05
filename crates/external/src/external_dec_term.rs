//! `dec_term` of `binary_to_term`: one function over the factory block, the work list being
//! the `next` chain threaded through the heap words not yet filled.
//!
//! Port of erts/emulator/beam/external.c (`dec_term`, `dec_pid`, `dec_sysname`,
//! `B2TDecodeContext`), OTP-29.1.1.

mod raw;
pub use raw::erts_decode_ext_ets;

use super::external_dec_size::ValidatedBytes;
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::pstack::{PStack, SavedPStack};
use arinsal_term::raw::{HeapSlotPtr, copy_to_binary_payload, term_from_bits};
use arinsal_term::{
    Atom, AtomEncoding, FunEntry, HeapAlloc, HeapFactory, HeapReservation, HxNode, Node,
    ProcessHeap, RefcBinary, Term, TermBuilder, TermError, TermKind, global_atoms,
    hashmap_from_unsorted_array_with_random, hashmap_key_hash,
};
use smallvec::SmallVec;

/// `ATOM_CACHE_REF` (external.h).
const ATOM_CACHE_REF: u8 = 82;

// Port of erts/emulator/beam/external.c:1916, OTP-29.1.1.
const B2T_MEMCPY_FACTOR: usize = 8;

/// The ordered states of binary-to-term preparation, sizing and decoding.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum B2tState {
    Prepare,
    UncompressChunk,
    SizeInit,
    Size,
    DecodeInit,
    Decode,
    DecodeList,
    DecodeTuple,
    DecodeString,
    DecodeBinary,
    Done,
}

#[derive(Clone, Copy)]
pub(super) struct Reader<'a> {
    pub(super) validated: ValidatedBytes<'a>,
    cur: raw::Cursor<'a>,
}
impl<'a> Reader<'a> {
    pub(super) fn at(&self) -> usize {
        self.cur.offset(self.validated)
    }
    pub(super) fn set_at(&mut self, at: usize) {
        self.cur = raw::Cursor::at(self.validated, at);
    }
    pub(super) fn cur_peek(&self) -> u8 {
        self.cur.peek()
    }
    pub(super) fn cur_skip(&mut self, n: usize) {
        self.cur.skip(n);
    }
    pub(super) fn take(&mut self, n: usize) -> Result<&'a [u8], TermError> {
        Ok(self.cur.take(n))
    }
    pub(super) fn u8(&mut self) -> Result<u8, TermError> {
        Ok(self.cur.u8())
    }
    pub(super) fn u16(&mut self) -> Result<u16, TermError> {
        Ok(self.cur.u16())
    }
    pub(super) fn u32(&mut self) -> Result<u32, TermError> {
        Ok(self.cur.u32())
    }
    pub(super) fn u64(&mut self) -> Result<u64, TermError> {
        Ok(self.cur.u64())
    }
    // Port of erts/emulator/beam/external.c (dec_term_atom_common, dec_atom), OTP-29.1.1.
    #[inline(always)]
    fn dec_atom_text(
        &mut self,
        len: usize,
        encoding: AtomEncoding,
        safe: bool,
    ) -> Result<Term, TermError> {
        let name = self.cur.take(len);
        let atoms = global_atoms();
        let atom = if safe {
            atoms.existing(name, encoding).ok_or(TermError::BadArg)?
        } else {
            atoms
                .put(name, encoding, false)
                .map_err(|_| TermError::BadArg)?
        };
        Ok(Term::atom(atom))
    }

    // Port of erts/emulator/beam/external.c (dec_term, ATOM_CACHE_REF), OTP-29.1.1.
    fn dec_atom_cache_ref(&mut self, flags: &DecFlags<'_>) -> Result<Term, TermError> {
        let attab = flags.attab.ok_or(TermError::BadArg)?;
        let n = self.cur.u8() as usize;
        attab
            .get(n)
            .map(|&atom| Term::atom(atom))
            .ok_or(TermError::BadArg)
    }

    // Port of erts/emulator/beam/external.c (dec_atom, ATOM_INTERNAL_REF), OTP-29.1.1.
    fn dec_atom_internal_ref(&mut self, tag: u8) -> Result<Term, TermError> {
        let n = if tag == crate::ATOM_INTERNAL_REF2 {
            u32::from(self.u16()?)
        } else {
            let b = self.take(3)?;
            u32::from_be_bytes([0, b[0], b[1], b[2]])
        };
        let atom = Atom(n);
        global_atoms().text(atom).ok_or(TermError::BadArg)?;
        Ok(Term::atom(atom))
    }

    // Port of erts/emulator/beam/external.c (dec_term, STRING_EXT and B2TDecodeString),
    // OTP-29.1.1. The last cdr is NIL until a resumed slice extends the string.
    #[inline]
    fn dec_string(&mut self, hp: &mut HeapSlotPtr, n: i64) {
        for _ in 0..n {
            hp.store(Term::make_small(i64::from(self.cur.u8())).word());
            hp.offset(1).store(make_list(hp.offset(2)));
            *hp = hp.offset(2);
        }
        hp.back(1).store(Term::NIL.word());
    }
}

impl<'a> Reader<'a> {
    /// `dec_atom(edep, ep, objp)`: an atom tag, or `ATOM_CACHE_REF` looked up in
    /// `edep->attab` (an error without a translation table or past its size).
    // Port of erts/emulator/beam/external.c (dec_atom), OTP-29.1.1.
    pub(super) fn dec_atom(&mut self, flags: &DecFlags<'_>) -> Result<Term, TermError> {
        let tag = self.cur.u8();
        let (len, encoding) = match tag {
            100 => (self.cur.u16() as usize, AtomEncoding::Latin1),
            115 => (self.cur.u8() as usize, AtomEncoding::Latin1),
            118 => (self.cur.u16() as usize, AtomEncoding::Utf8),
            119 => (self.cur.u8() as usize, AtomEncoding::Utf8),
            ATOM_CACHE_REF => return self.dec_atom_cache_ref(flags),
            crate::ATOM_INTERNAL_REF2 | crate::ATOM_INTERNAL_REF3
                if self.validated.internal_tags() =>
            {
                return self.dec_atom_internal_ref(tag);
            }
            _ => return Err(TermError::BadArg),
        };
        self.dec_atom_text(len, encoding, flags.safe)
    }

    pub(super) fn new(validated: ValidatedBytes<'a>, at: usize) -> Self {
        Self {
            validated,
            cur: raw::Cursor::at(validated, at),
        }
    }
}

/// `struct dec_term_map`: a map whose keys and values are filled by the `next` chain and that
/// is finished (sorted / hashed) after the whole term was decoded.
// Port of erts/emulator/beam/external.c (struct dec_term_map), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) struct DecTermMap {
    /// `objp` of a hashmap (where the built HAMT goes); `None` for a flatmap.
    objp: Option<HeapSlotPtr>,
    size: usize,
    /// `u.flatmap` or `u.leaf_array`.
    ptr: HeapSlotPtr,
}

/// `B2TDecodeContext` (`ctx->u.dc`).
// Port of erts/emulator/beam/external.c (B2TDecodeContext), OTP-29.1.1.
#[derive(Default)]
pub struct B2tDecodeContext {
    /// Byte offset at the saved cursor.
    pub ep: usize,
    /// `res`: the root word; `next` starts at its address, so the context must not move while
    /// a decode is in progress (it lives in the trap's magic binary, as in erts).
    pub res: u64,
    /// Head of the work list threaded through the output slots.
    pub next: Option<HeapSlotPtr>,
    /// Heap reservation suspended between slices.
    pub factory: Option<HeapFactory>,
    pub(crate) remaining_n: usize,
    pub(crate) remaining_bytes: usize,
    /// `map_array` saved across a yield (`PSTACK_SAVE`).
    pub(crate) map_array: SavedPStack<DecTermMap>,
}

/// `flags` of `dec_term`: `ERTS_DIST_EXT_BTT_SAFE` and `ERTS_DIST_EXT_INTERNAL_NC`;
/// `attab` is `edep->attab` when `edep` has
/// `ERTS_DIST_EXT_ATOM_TRANS_TAB` (a distribution payload), `None` for `edep == NULL`.
pub struct DecFlags<'e> {
    /// Reject new atoms and unknown exports.
    pub safe: bool,
    /// Interpret a NIL node name as the current node.
    pub internal_nc: bool,
    /// Atom translation table from the distribution header.
    pub attab: Option<&'e [Atom]>,
    /// `edep->data->binp` and the offset in its bytes of the input's first byte; `None` for
    /// `edep == NULL` or a NULL `binp`.
    pub binp: Option<(&'e RefcBinary, usize)>,
}

/// The parts of `B2TContext` that `dec_term` uses when it is resumable.
pub struct DecCtx<'c> {
    /// State of the decode walk.
    pub state: &'c mut B2tState,
    /// Reductions remaining in this slice.
    pub reds: &'c mut i64,
    /// Decode state retained between slices.
    pub dc: &'c mut B2tDecodeContext,
}

/// Map heap construction failures to binary-to-term errors.
pub fn map_term_build_error(error: arinsal_term::TermError) -> TermError {
    match error {
        arinsal_term::TermError::SystemLimit => TermError::SystemLimit,
        _ => TermError::BadArg,
    }
}

// Port of erl_term.h (make_list, make_tuple / make_boxed), OTP-29.1.1.
#[inline(always)]
fn make_list(p: HeapSlotPtr) -> u64 {
    p.address() | 1
}
#[inline(always)]
fn make_boxed(p: HeapSlotPtr) -> u64 {
    p.address() | 2
}
#[inline(always)]
fn link(next: Option<HeapSlotPtr>) -> u64 {
    next.map_or(0, HeapSlotPtr::address)
}

/// `hp += words` on the factory (`erts_produce_heap` once the block is used up).
#[inline(always)]
fn produce<H: HeapAlloc + ?Sized>(
    fac: &mut HeapReservation<'_, H>,
    words: usize,
) -> Result<HeapSlotPtr, TermError> {
    fac.alloc(words)
        .and_then(HeapSlotPtr::from_ptr)
        .ok_or(TermError::SystemLimit)
}

/// Advance `dec_term`'s local `hp` through its preallocated block.
// Port of the `hp += words` allocations in erts/emulator/beam/external.c (dec_term), OTP-29.1.1.
#[inline(always)]
fn alloc_from_hp(hp: &mut HeapSlotPtr, words: usize) -> HeapSlotPtr {
    let allocated = *hp;
    *hp = hp.offset(words);
    allocated
}

/// `dec_sysname`: a node name atom, or `NIL_EXT` for this node under `LOCAL_EXT`.
// Port of erts/emulator/beam/external.c (dec_sysname), OTP-29.1.1.
fn dec_sysname(r: &mut Reader<'_>, flags: &DecFlags<'_>) -> Result<Term, TermError> {
    if flags.internal_nc && r.at() < r.validated.as_slice().len() && r.cur_peek() == 106 {
        r.cur_skip(1);
        return Ok(Term::NIL);
    }
    r.dec_atom(flags)
}

/// `dec_is_this_node`.
// Port of erts/emulator/beam/external.c (dec_is_this_node), OTP-29.1.1.
#[inline]
fn dec_is_this_node(sysname: Term, creation: u32) -> bool {
    sysname == Term::NIL || {
        let (node, node_creation) = arinsal_term::this_node();
        sysname == Term::atom(node) && creation == node_creation
    }
}

/// `dec_pid`.
// Port of erts/emulator/beam/external.c (dec_pid), OTP-29.1.1.
fn dec_pid<H: HeapAlloc + ?Sized>(
    r: &mut Reader<'_>,
    fac: &mut HeapReservation<'_, H>,
    tag: u8,
    flags: &DecFlags<'_>,
) -> Result<Term, TermError> {
    let sysname = dec_sysname(r, flags)?;
    let num = r.u32()?;
    let ser = r.u32()?;
    let cre = if tag == 103 {
        let cre = r.u8()? as u32;
        if cre > 3 {
            return Err(TermError::BadArg);
        }
        cre
    } else {
        r.u32()?
    };
    if dec_is_this_node(sysname, cre) {
        Term::pid(num, ser).ok_or(TermError::BadArg)
    } else {
        let node = sysname.as_atom().ok_or(TermError::BadArg)?;
        Ok(TermBuilder::new(fac).external_pid(Node::new(node, cre), num, ser))
    }
}

impl DecCtx<'_> {
    /// Decode from the context's process heap factory, rolling it back on failure.
    // Port of erts/emulator/beam/external.c (dec_term, error and error_map_fixup), OTP-29.1.1.
    #[inline]
    pub fn dec_term(
        mut self,
        heap: &mut ProcessHeap,
        validated: ValidatedBytes<'_>,
        flags: &mut DecFlags<'_>,
    ) -> Result<Option<usize>, TermError> {
        // `&ctx->u.dc.factory`: the factory stays in the context; only its block is opened.
        let mut fac = self
            .dc
            .factory
            .as_mut()
            .expect("initialized decode factory")
            .open(heap);
        let mut reds = *self.reds;
        let result = dec_term_body(
            &mut fac,
            validated,
            self.dc.ep,
            None,
            Some(&mut self),
            flags,
            &mut reds,
        );
        // `factory->hp = hp` on every exit; on `error:` the decoder itself runs
        // `erts_factory_undo`, so its caller only reports badarg.
        let factory = self
            .dc
            .factory
            .as_mut()
            .expect("initialized decode factory");
        factory.park(fac);
        if result.is_err() {
            factory.undo(heap);
        }
        if let Ok(Some(ep)) = result {
            *self.state = B2tState::Done;
            self.dc.ep = ep;
        }
        *self.reds = reds;
        result
    }
}

/// `dec_term(edep, factory, ep, objp, NULL, flags)` on a supplied reservation.
// Port of erts/emulator/beam/external.c (dec_term), OTP-29.1.1.
pub fn dec_term<H: HeapAlloc + ?Sized>(
    fac: &mut HeapReservation<'_, H>,
    validated: ValidatedBytes<'_>,
    ep: usize,
    objp: Option<HeapSlotPtr>,
    flags: &mut DecFlags<'_>,
) -> Result<Option<usize>, TermError> {
    let mut reds = i64::MAX;
    dec_term_body(fac, validated, ep, objp, None, flags, &mut reds)
}

/// The rare tags of `dec_term`, outlined so the hot loop keeps its cursor, `next` and `reds`
/// in registers: the cursor and `next` go in by value and come back.
// Port of erts/emulator/beam/external.c (dec_term, the cases off the hot path), OTP-29.1.1.
#[inline(never)]
fn dec_rare<H: HeapAlloc + ?Sized>(
    tag: u8,
    mut r: Reader<'_>,
    fac: &mut HeapReservation<'_, H>,
    flags: &mut DecFlags<'_>,
    objp: HeapSlotPtr,
    mut next: Option<HeapSlotPtr>,
) -> Result<(usize, Option<HeapSlotPtr>), TermError> {
    match tag {
        110 | 111 => {
            let n = if tag == 110 {
                r.u8()? as usize
            } else {
                r.u32()? as usize
            };
            let neg = r.u8()?;
            let digits = r.take(n)?;
            // Port of erts/emulator/beam/external.c (dec_term BIG cases), OTP-29.1.1.
            let big = TermBuilder::new(&mut *fac)
                .int_from_bytes(digits, neg != 0)
                .map_err(map_term_build_error)?;
            objp.store(big.word());
        }
        99 | 70 => {
            let value = if tag == 70 {
                let value = f64::from_bits(r.u64()?);
                if !value.is_finite() {
                    return Err(TermError::BadArg);
                }
                value
            } else {
                // sys_chars_to_double
                let raw = r.take(31)?;
                let end = raw.iter().position(|byte| *byte == 0).unwrap_or(31);
                let value = std::str::from_utf8(&raw[..end])
                    .map_err(|_| TermError::BadArg)?
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| TermError::BadArg)?;
                if !value.is_finite() {
                    return Err(TermError::BadArg);
                }
                value
            };
            objp.store(TermBuilder::new(&mut *fac).float(value).word());
        }
        103 | 88 => {
            objp.store(Term::NIL.word());
            objp.store(dec_pid(&mut r, fac, tag, flags)?.word());
        }
        102 | 89 | 120 | 101 | 114 | 90 => {
            objp.store(dec_port_or_ref(&mut r, fac, tag, flags)?.word());
        }
        113 => {
            let module = r.dec_atom(flags)?.as_atom().ok_or(TermError::BadArg)?;
            let name = r.dec_atom(flags)?.as_atom().ok_or(TermError::BadArg)?;
            let temp = dec_sub_term(fac, &mut r, flags)?;
            let arity = temp.as_small().ok_or(TermError::BadArg)?;
            if arity < 0 {
                return Err(TermError::BadArg);
            }
            let arity = arity as u32;
            let mfa = (module, name, arity);
            if flags.safe && !raw::active_export_exists(mfa) {
                return Err(TermError::BadArg);
            }
            objp.store(
                TermBuilder::new(&mut *fac)
                    .export_fun_by_mfa(module, name, arity)
                    .word(),
            );
        }
        112 => {
            r.take(4)?; // Skip total size in bytes
            let arity = r.u8()?;
            let uniq: [u8; 16] = r.take(16)?.try_into().map_err(|_| TermError::BadArg)?;
            let index = r.u32()?;
            let num_free = r.u32()? as usize;
            let funp = produce(fac, ERL_FUN_SIZE + num_free)?;
            let module = r.dec_atom(flags)?.as_atom().ok_or(TermError::BadArg)?;
            let old_index = dec_sub_term(fac, &mut r, flags)?
                .as_small()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(TermError::BadArg)?;
            let old_uniq = dec_sub_term(fac, &mut r, flags)?
                .as_small()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(TermError::BadArg)?;
            let pid = dec_sub_term(fac, &mut r, flags)?;
            if pid.classify() != TermKind::Pid {
                return Err(TermError::BadArg);
            }
            let entry = FunEntry {
                dispatch_target: Default::default(),
                pend_purge_address: Default::default(),
                module,
                arity,
                index,
                uniq,
                old_index,
                old_uniq,
                pid,
                dispatch: Default::default(),
                dispatch_epoch: Default::default(),
            };
            let fun =
                TermBuilder::<HeapReservation<'_, H>>::init_decoded_fun(funp, &entry, num_free)
                    .map_err(map_term_build_error)?;
            objp.store(fun.word());
            for i in (0..num_free).rev() {
                let env = funp.offset(ERL_FUN_SIZE + i);
                env.store(link(next));
                next = Some(env);
            }
        }
        crate::ATOM_INTERNAL_REF2 | crate::ATOM_INTERNAL_REF3 => {
            objp.store(r.dec_atom_internal_ref(tag)?.word());
        }
        crate::BINARY_INTERNAL_REF | crate::BITSTRING_INTERNAL_REF
            if r.validated.internal_tags() =>
        {
            let sub_bits = if tag == crate::BITSTRING_INTERNAL_REF {
                Some(r.take(crate::SUB_BITS_BYTES)?)
            } else {
                None
            };
            let bin_ref = r.take(crate::BIN_REF_BYTES)?;
            objp.store(raw::ets_binary(fac, sub_bits, bin_ref)?.word());
        }
        crate::MAGIC_REF_INTERNAL_REF if r.validated.internal_tags() => {
            let thing = r.take(crate::MAGIC_REF_BYTES)?;
            objp.store(raw::ets_magic_ref(fac, thing)?.word());
        }
        67 => {
            let num_fields = r.u32()? as usize;
            let exported = match r.u8()? {
                0 => false,
                1 => true,
                // The other bits in this byte are reserved and must be zero.
                _ => return Err(TermError::BadArg),
            };
            let module = r.dec_atom(flags)?.as_atom().ok_or(TermError::BadArg)?;
            let name = r.dec_atom(flags)?.as_atom().ok_or(TermError::BadArg)?;
            let mut keys = SmallVec::<[Atom; 8]>::new();
            for _ in 0..num_fields {
                keys.push(r.dec_atom(flags)?.as_atom().ok_or(TermError::BadArg)?);
            }
            let (instance, values) = TermBuilder::new(&mut *fac)
                .decoded_native_record(module, name, exported, &keys)
                .map_err(map_term_build_error)?;
            for value in values.iter().rev() {
                value.store(link(next));
                next = Some(*value);
            }
            objp.store(instance.word());
        }
        _ => return Err(TermError::BadArg),
    }
    Ok((r.at(), next))
}

#[allow(clippy::too_many_arguments)]
fn dec_term_body<H: HeapAlloc + ?Sized>(
    fac: &mut HeapReservation<'_, H>,
    validated: ValidatedBytes<'_>,
    ep: usize,
    objp: Option<HeapSlotPtr>,
    mut ctx: Option<&mut DecCtx<'_>>,
    flags: &mut DecFlags<'_>,
    reds: &mut i64,
) -> Result<Option<usize>, TermError> {
    let mut r = Reader::new(validated, ep);
    let mut next: Option<HeapSlotPtr>;
    let mut hp = HeapSlotPtr::from_ptr(fac.cursor()).ok_or(TermError::BadArg)?;
    let mut map_default = [const { std::mem::MaybeUninit::uninit() }; 10];
    let mut map_array = PStack::declare(&mut map_default);
    if let Some(c) = ctx.as_deref_mut() {
        next = c.dc.next;
        r.set_at(c.dc.ep);
        if *c.state != B2tState::Decode {
            let mut n_limit = *reds;
            let mut n = c.dc.remaining_n as i64;
            if *c.state == B2tState::DecodeBinary {
                n_limit *= B2T_MEMCPY_FACTOR as i64;
                *reds -= n / B2T_MEMCPY_FACTOR as i64;
            } else {
                *reds -= n;
            }
            if n > n_limit {
                c.dc.remaining_n -= n_limit as usize;
                n = n_limit;
                *reds = 0;
            } else {
                c.dc.remaining_n = 0;
            }
            match *c.state {
                B2tState::DecodeList => {
                    let mut next_cell = next.ok_or(TermError::BadArg)?;
                    let mut o = next_cell.back(2);
                    while n > 0 {
                        o.store(next_cell.address());
                        o.offset(1).store(make_list(next_cell));
                        next_cell = o;
                        o = o.back(2);
                        n -= 1;
                    }
                    next = Some(next_cell);
                }
                B2tState::DecodeTuple => {
                    let mut o = next.ok_or(TermError::BadArg)?.back(1);
                    while n > 0 {
                        o.store(link(next));
                        next = Some(o);
                        o = o.back(1);
                        n -= 1;
                    }
                }
                B2tState::DecodeString => {
                    // Overwrite the premature NIL from the previous chunk.
                    hp.back(1).store(make_list(hp));
                    r.dec_string(&mut hp, n);
                }
                B2tState::DecodeBinary => {
                    let src = r.take(n as usize)?;
                    copy_to_binary_payload(c.dc.remaining_bytes, src);
                    c.dc.remaining_bytes += n as usize;
                }
                _ => return Err(TermError::BadArg),
            }
            if c.dc.remaining_n == 0 {
                *c.state = B2tState::Decode;
            }
            if *reds <= 0 {
                fac.set_cursor(hp.as_ptr());
                c.dc.next = next;
                c.dc.ep = r.at();
                *reds = 0;
                return Ok(None);
            }
        }
        // Port of erts/emulator/beam/external.c:4408 (dec_term), OTP-29.1.1.
        map_array.change_allocator(ErtsAlcType::SAVED_ESTACK);
        map_array.restore(&mut c.dc.map_array);
    } else {
        next = objp;
        if let Some(root) = objp {
            root.store(0);
        }
    }

    while let Some(current) = next {
        let objp = current;
        next = HeapSlotPtr::from_ptr(objp.load() as *mut u64);
        // `continue_this_obj`: LOCAL_EXT decodes the next tag into the same `objp`.
        loop {
            let tag = r.u8()?;
            match tag {
                98 => objp.store(Term::small(i64::from(r.u32()? as i32)).unwrap().word()),
                97 => objp.store(Term::small(i64::from(r.u8()?)).unwrap().word()),
                100 => {
                    let len = r.cur.u16() as usize;
                    objp.store(
                        r.dec_atom_text(len, AtomEncoding::Latin1, flags.safe)?
                            .word(),
                    );
                }
                115 => {
                    let len = r.cur.u8() as usize;
                    objp.store(
                        r.dec_atom_text(len, AtomEncoding::Latin1, flags.safe)?
                            .word(),
                    );
                }
                118 => {
                    let len = r.cur.u16() as usize;
                    objp.store(r.dec_atom_text(len, AtomEncoding::Utf8, flags.safe)?.word());
                }
                119 => {
                    let len = r.cur.u8() as usize;
                    objp.store(r.dec_atom_text(len, AtomEncoding::Utf8, flags.safe)?.word());
                }
                ATOM_CACHE_REF => objp.store(r.dec_atom_cache_ref(flags)?.word()),
                104 | 105 => {
                    let mut n = if tag == 104 {
                        r.u8()? as i64
                    } else {
                        r.u32()? as i64
                    };
                    if n == 0 {
                        objp.store(arinsal_term::global_empty_tuple().word());
                    } else {
                        let tuple = alloc_from_hp(&mut hp, n as usize + 1);
                        objp.store(make_boxed(tuple));
                        tuple.store((n as u64) << 6);
                        let mut o = tuple.offset(n as usize);
                        if let Some(c) = ctx.as_deref_mut() {
                            if *reds < n {
                                *c.state = B2tState::DecodeTuple;
                                c.dc.remaining_n = (n - *reds) as usize;
                                n = *reds;
                            }
                            *reds -= n;
                        }
                        while n > 0 {
                            o.store(link(next));
                            next = Some(o);
                            o = o.back(1);
                            n -= 1;
                        }
                    }
                }
                106 => objp.store(Term::NIL.word()),
                108 => {
                    let mut nu = r.u32()? as i64;
                    if nu == 0 {
                        next = Some(objp);
                    } else {
                        let list = alloc_from_hp(&mut hp, 2 * nu as usize);
                        objp.store(make_list(list));
                        let mut o = list.offset(2 * nu as usize - 2);
                        o.store(o.offset(1).address());
                        o.offset(1).store(link(next));
                        let mut next_cell = o;
                        o = o.back(2);
                        nu -= 1;
                        if let Some(c) = ctx.as_deref_mut() {
                            if *reds < nu {
                                *c.state = B2tState::DecodeList;
                                c.dc.remaining_n = (nu - *reds) as usize;
                                nu = *reds;
                            }
                            *reds -= nu;
                        }
                        while nu > 0 {
                            o.store(next_cell.address());
                            o.offset(1).store(make_list(next_cell));
                            next_cell = o;
                            o = o.back(2);
                            nu -= 1;
                        }
                        next = Some(next_cell);
                    }
                }
                107 => {
                    let mut n = r.u16()? as i64;
                    if n == 0 {
                        objp.store(Term::NIL.word());
                    } else {
                        objp.store(make_list(hp));
                        if let Some(c) = ctx.as_deref_mut() {
                            if *reds < n {
                                *c.state = B2tState::DecodeString;
                                c.dc.remaining_n = (n - *reds) as usize;
                                n = *reds;
                            }
                            *reds -= n;
                        }
                        r.dec_string(&mut hp, n);
                    }
                }
                109 | 77 => {
                    let mut nu = r.u32()? as usize;
                    let mut size_in_bits = nu * 8;
                    if tag == 77 {
                        let trailing_bits = r.u8()? as usize;
                        if !(1..=8).contains(&trailing_bits) || size_in_bits < 8 {
                            return Err(TermError::BadArg);
                        }
                        size_in_bits -= 8 - trailing_bits;
                    }
                    if let Some((binp, base)) = flags.binp
                        && size_in_bits > ERL_ONHEAP_BITS_LIMIT
                        && nu > binp.len() / 4
                    {
                        // A large binary from a distribution data entry references the entry's
                        // Binary, which then lives until this binary goes; only done when it
                        // is more than a quarter of the entry.
                        let data = base + r.at();
                        r.take(nu)?;
                        fac.set_cursor(hp.as_ptr());
                        let term = TermBuilder::new(&mut *fac)
                            .refc_bits(binp, data * 8, size_in_bits)
                            .map_err(map_term_build_error)?;
                        hp = HeapSlotPtr::from_ptr(fac.cursor()).ok_or(TermError::BadArg)?;
                        objp.store(term.word());
                    } else if size_in_bits <= ERL_ONHEAP_BITS_LIMIT {
                        if ctx.is_some() {
                            // Count reductions but don't bother trying to trap in the
                            // middle, it's short enough not to matter.
                            *reds -= (*reds).min((nu / B2T_MEMCPY_FACTOR) as i64);
                        }
                        let src = r.take(nu)?;
                        let words = 2 + nu.div_ceil(8);
                        let hb = alloc_from_hp(&mut hp, words);
                        hb.store((((words - 1) as u64) << 6) | HEAP_BITS);
                        hb.offset(1).store(size_in_bits as u64);
                        raw::copy_to_heap_payload(hb.offset(2), src);
                        objp.store(make_boxed(hb));
                    } else {
                        fac.set_cursor(hp.as_ptr());
                        let (term, data_addr) = TermBuilder::new(&mut *fac)
                            .bitstring_with_address(size_in_bits)
                            .map_err(map_term_build_error)?;
                        objp.store(term.word());
                        hp = HeapSlotPtr::from_ptr(fac.cursor()).ok_or(TermError::BadArg)?;
                        if let Some(c) = ctx.as_deref_mut() {
                            let n_limit = (*reds).max(0) as usize * B2T_MEMCPY_FACTOR;
                            if nu > n_limit {
                                *c.state = B2tState::DecodeBinary;
                                c.dc.remaining_n = nu - n_limit;
                                c.dc.remaining_bytes = data_addr + n_limit;
                                nu = n_limit;
                                *reds = 0;
                            } else {
                                *reds -= (nu / B2T_MEMCPY_FACTOR) as i64;
                            }
                        }
                        copy_to_binary_payload(data_addr, r.take(nu)?);
                    }
                }
                116 => {
                    let size = r.u32()? as usize;
                    if size <= MAP_SMALL_MAP_LIMIT {
                        let keys;
                        let mut kptr = None;
                        if size == 0 {
                            keys = arinsal_term::global_empty_tuple().word();
                        } else {
                            let tuple = alloc_from_hp(&mut hp, size + 1);
                            tuple.store((size as u64) << 6);
                            keys = make_boxed(tuple);
                            kptr = Some(tuple.offset(size));
                        }
                        let mp = alloc_from_hp(&mut hp, MAP_HEADER_FLATMAP_SZ + size);
                        mp.store(MAP_HEADER_FLATMAP);
                        mp.offset(1).store(size as u64);
                        mp.offset(2).store(keys);
                        objp.store(make_boxed(mp));
                        if let Some(mut kptr) = kptr {
                            let mut vptr = mp.offset(MAP_HEADER_FLATMAP_SZ + size - 1);
                            for _ in 0..size {
                                vptr.store(link(next));
                                kptr.store(vptr.address());
                                next = Some(kptr);
                                vptr = vptr.back(1);
                                kptr = kptr.back(1);
                            }
                        }
                        map_array.push(DecTermMap {
                            objp: None,
                            size,
                            ptr: mp,
                        });
                    } else {
                        let leaf_array = alloc_from_hp(&mut hp, 2 * size);
                        map_array.push(DecTermMap {
                            objp: Some(objp),
                            size,
                            ptr: leaf_array,
                        });
                        let mut hp = leaf_array;
                        for _ in 0..size {
                            hp.offset(1).store(link(next));
                            hp.store(hp.offset(1).address());
                            next = Some(hp);
                            hp = hp.offset(2);
                        }
                    }
                }
                121 => {
                    flags.internal_nc = true;
                    r.take(4)?; // 32-bit hash (verified in decoded_size())
                    continue;
                }
                _ => {
                    fac.set_cursor(hp.as_ptr());
                    let (at, rest) = dec_rare(tag, r, fac, flags, objp, next)?;
                    hp = HeapSlotPtr::from_ptr(fac.cursor()).ok_or(TermError::BadArg)?;
                    r.set_at(at);
                    next = rest;
                }
            }
            break;
        }

        *reds -= 1;
        if *reds <= 0 {
            if let Some(c) = ctx.as_deref_mut() {
                if next.is_some() || *c.state != B2tState::Decode {
                    fac.set_cursor(hp.as_ptr());
                    c.dc.ep = r.at();
                    c.dc.next = next;
                    map_array.save(&mut c.dc.map_array);
                    *reds = 0;
                    return Ok(None);
                }
            } else {
                *reds = i64::MAX;
            }
        }
    }

    fac.set_cursor(hp.as_ptr());
    // Iterate through all the maps bottom-up: hash the keys and build the inner HAMT nodes of
    // hashmaps, check for duplicate keys and sort the keys of flatmaps. From here the factory
    // may produce heap fragments.
    let mut top = map_array.top_mut().copied();
    while let Some(map) = top {
        match map.objp {
            Some(objp) => {
                let mut hxns = Vec::with_capacity(map.size);
                for i in 0..map.size {
                    let leaf = map.ptr.offset(2 * i);
                    let key = term_from_bits(leaf.load());
                    hxns.push(HxNode {
                        hx: hashmap_key_hash(key),
                        skip: 1,
                        i,
                        val: term_from_bits(make_list(leaf)),
                    });
                }
                let mut random = || arinsal_erts_process::sched_random::erts_sched_local_random(0);
                let built = hashmap_from_unsorted_array_with_random(
                    &mut hxns,
                    true,
                    &mut *fac,
                    &mut random,
                )
                .ok_or(TermError::BadArg)?;
                objp.store(built.word());
            }
            None => {
                if !arinsal_term::raw::validate_and_sort_flatmap(term_from_bits(make_boxed(
                    map.ptr,
                ))) {
                    return Err(TermError::BadArg);
                }
            }
        }
        top = map_array.pop().copied();
    }

    Ok(Some(r.at()))
}

/// `dec_term(edep, factory, ep, &temp, NULL, flags)`: a nested decode into a local word.
fn dec_sub_term<H: HeapAlloc + ?Sized>(
    fac: &mut HeapReservation<'_, H>,
    r: &mut Reader<'_>,
    flags: &mut DecFlags<'_>,
) -> Result<Term, TermError> {
    let mut temp: u64 = 0;
    let slot = HeapSlotPtr::from_ptr(&mut temp).ok_or(TermError::BadArg)?;
    let at = dec_term(fac, r.validated, r.at(), Some(slot), flags)?.ok_or(TermError::BadArg)?;
    r.set_at(at);
    Ok(term_from_bits(temp))
}

/// `ERL_ONHEAP_BITS_LIMIT`.
// Port of erts/emulator/beam/erl_bits.h, OTP-29.1.1.
const ERL_ONHEAP_BITS_LIMIT: usize = 64 * 8;
/// `HEAP_BITS_SUBTAG` header bits.
const HEAP_BITS: u64 = 0x20;
/// `MAP_SMALL_MAP_LIMIT`.
const MAP_SMALL_MAP_LIMIT: usize = 32;
/// `MAP_HEADER_FLATMAP` and `MAP_HEADER_FLATMAP_SZ`.
// Port of erts/emulator/beam/erl_map.h, OTP-29.1.1.
const MAP_HEADER_FLATMAP: u64 = 0x12c;
const MAP_HEADER_FLATMAP_SZ: usize = 3;
/// `ERL_FUN_SIZE`: header and entry words of a local fun.
const ERL_FUN_SIZE: usize = 2;

/// `PORT_EXT`/`NEW_PORT_EXT`/`V4_PORT_EXT` and `REFERENCE_EXT`/`NEW_REFERENCE_EXT`/
/// `NEWER_REFERENCE_EXT` of `dec_term`.
// Port of erts/emulator/beam/external.c (dec_term, PORT_EXT .. NEWER_REFERENCE_EXT),
// OTP-29.1.1.
fn dec_port_or_ref<H: HeapAlloc + ?Sized>(
    r: &mut Reader<'_>,
    fac: &mut HeapReservation<'_, H>,
    tag: u8,
    flags: &DecFlags<'_>,
) -> Result<Term, TermError> {
    if matches!(tag, 102 | 89 | 120) {
        let sysname = dec_sysname(r, flags)?;
        let num = if tag == 120 {
            r.u64()?
        } else {
            r.u32()? as u64
        };
        let cre = if tag == 102 {
            let cre = r.u8()? as u32;
            if cre > 3 {
                return Err(TermError::BadArg);
            }
            cre
        } else {
            r.u32()?
        };
        return if dec_is_this_node(sysname, cre) {
            Term::port(num).ok_or(TermError::BadArg)
        } else {
            let node = sysname.as_atom().ok_or(TermError::BadArg)?;
            Ok(TermBuilder::new(fac).external_port(Node::new(node, cre), num))
        };
    }
    let (sysname, cre, ref_words, r0) = match tag {
        101 => {
            let sysname = dec_sysname(r, flags)?;
            let r0 = r.u32()?;
            if r0 >= MAX_REFERENCE {
                return Err(TermError::BadArg);
            }
            let cre = r.u8()? as u32;
            if cre > 3 {
                return Err(TermError::BadArg);
            }
            (sysname, cre, 1, r0)
        }
        114 => {
            let ref_words = r.u16()? as usize;
            let sysname = dec_sysname(r, flags)?;
            let cre = r.u8()? as u32;
            if cre > 3 {
                return Err(TermError::BadArg);
            }
            let r0 = r.u32()?;
            if r0 >= MAX_REFERENCE {
                return Err(TermError::BadArg);
            }
            (sysname, cre, ref_words, r0)
        }
        _ => {
            let ref_words = r.u16()? as usize;
            let sysname = dec_sysname(r, flags)?;
            let cre = r.u32()?;
            let r0 = r.u32()?;
            (sysname, cre, ref_words, r0)
        }
    };
    if ref_words > ERTS_MAX_REF_NUMBERS {
        return Err(TermError::BadArg);
    }
    let mut ref_num = [0u32; ERTS_MAX_REF_NUMBERS];
    ref_num[0] = r0;
    for slot in ref_num.iter_mut().take(ref_words).skip(1) {
        *slot = r.u32()?;
    }
    if !dec_is_this_node(sysname, cre) {
        let node = sysname.as_atom().ok_or(TermError::BadArg)?;
        return TermBuilder::new(fac)
            .external_ref(Node::new(node, cre), &ref_num[..ref_words])
            .map_err(map_term_build_error);
    }
    if r0 >= MAX_REFERENCE {
        // Local refs with more than 18 bits in the first word are rejected: the magic ref
        // table relies on it.
        return Err(TermError::BadArg);
    }
    let mut local_ids = [0; 3];
    local_ids.copy_from_slice(&ref_num[..3]);
    if ref_words == 5 && ref_num[1] & (1 << 16) != 0 {
        TermBuilder::new(fac)
            .local_pid_ref_from_words(local_ids, ref_num[3], ref_num[4])
            .map_err(map_term_build_error)
    } else {
        let saved = (local_ids[1] & (1 << 17) != 0)
            .then(|| arinsal_term::MagicBin::lookup_saved_numbers(local_ids))
            .flatten();
        match saved {
            Some(owner) => Ok(TermBuilder::new(fac).magic_ref(owner)),
            None => Ok(TermBuilder::new(fac).local_ref(local_ids)),
        }
    }
}

/// `MAX_REFERENCE` and `ERTS_MAX_REF_NUMBERS`.
// Port of erts/emulator/beam/erl_node_tables.h / erl_term.h, OTP-29.1.1.
const MAX_REFERENCE: u32 = 1 << 18;
const ERTS_MAX_REF_NUMBERS: usize = 5;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external_dec_size::{B2tSizeState, decoded_size};
    use similar_asserts::assert_eq;

    #[test]
    fn binary_to_term_producer_undoes_failed_resumed_factory() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut bytes = vec![104, 2, 109, 0, 0, 4, 0];
        bytes.extend([7; 1024]);
        bytes.extend([116, 0, 0, 0, 2, 97, 1, 97, 2, 97, 1, 97, 3]);
        let mut size = B2tSizeState::default();
        let mut size_reds = i64::MAX;
        let words = decoded_size(&bytes, &mut size, &mut size_reds)
            .unwrap()
            .unwrap();
        let validated = ValidatedBytes::of(size.validation, &bytes).unwrap();

        let mut heap = ProcessHeap::with_words(16);
        TermBuilder::new(&mut heap).new_binary_from_data(&[3; 1024]);
        let used_before = heap.used_words();
        let owners_before = heap.off_heap_count();
        let fragments_before = heap.fragment_count();
        let mut dc = B2tDecodeContext {
            factory: Some(HeapFactory::proc_prealloc_init(&mut heap, words)),
            ..B2tDecodeContext::default()
        };
        dc.next = HeapSlotPtr::from_ptr(&mut dc.res);
        let mut state = B2tState::Decode;
        let mut reds = 20;
        let mut flags = DecFlags {
            safe: false,
            internal_nc: false,
            attab: None,
            binp: None,
        };
        assert_eq!(
            DecCtx {
                state: &mut state,
                reds: &mut reds,
                dc: &mut dc
            }
            .dec_term(&mut heap, validated, &mut flags),
            Ok(None)
        );
        assert_eq!(heap.off_heap_count(), owners_before + 1);
        assert!(heap.fragment_count() > fragments_before);

        reds = 1024;
        assert_eq!(
            DecCtx {
                state: &mut state,
                reds: &mut reds,
                dc: &mut dc
            }
            .dec_term(&mut heap, validated, &mut flags),
            Err(TermError::BadArg)
        );
        assert!(reds < 1024);
        assert_eq!(heap.off_heap_count(), owners_before);
        assert_eq!(heap.fragment_count(), fragments_before);
        assert_eq!(heap.used_words(), used_before);
    }
}

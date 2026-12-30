//! `dec_term` of `binary_to_term`: one function over the factory block, the work list being
//! the `next` chain threaded through the heap words not yet filled.
//!
//! Port of erts/emulator/beam/external.c (`dec_term`, `dec_pid`, `dec_sysname`,
//! `B2TDecodeContext`), OTP-29.1.1.

mod raw;
pub use raw::{ErtsActiveExportEntryFn, WordPtr, erts_decode_ext_ets};

use super::external_dec_size::ValidatedBytes;
use arinsal_alloc::raw::BinaryView;
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::erl_term::BIG_ARITY_MAX;
use arinsal_term::raw::pstack::{PStack, SavedPStack};
use arinsal_term::raw::{HxNodeArray, copy_to_binary_payload, term_from_bits};
use arinsal_term::{
    Atom, AtomEncoding, FunEntry, HeapAlloc, HeapFactory, HxNode, MAX_SMALL, MIN_SMALL, Node,
    OwnedBinaryRef, RecordLayout, RefcBinary, Term, TermError, TermKind, export_lambda,
    fun_entry_get_or_make_stub, global_atoms, hashmap_from_unsorted_array_with_random,
    hashmap_key_hash, local_fun_header,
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

    /// `n = get_int16(ep)` / `get_int24(ep)` of an `ATOM_INTERNAL_REF2`/`3` tag.
    // Port of erts/emulator/beam/external.c (dec_atom, dec_term: ATOM_INTERNAL_REF2,
    // ATOM_INTERNAL_REF3), OTP-29.1.1.
    fn get_atom_internal_ref(&mut self, tag: u8) -> u32 {
        if tag == crate::ATOM_INTERNAL_REF2 {
            u32::from(self.cur.u16())
        } else {
            let b = self.cur.take(3);
            u32::from_be_bytes([0, b[0], b[1], b[2]])
        }
    }

    /// The atom of an `ATOM_INTERNAL_REF2`/`3` tag in `dec_term`, which asks
    /// `erts_is_atom_index_ok(n)` without the atom table lock.
    // Port of erts/emulator/beam/external.c (dec_term, ATOM_INTERNAL_REF2/3), OTP-29.1.1.
    #[inline(always)]
    fn dec_atom_internal_ref(&mut self, tag: u8) -> Result<Term, TermError> {
        let n = self.get_atom_internal_ref(tag);
        if !global_atoms().erts_is_atom_index_ok(n as usize) {
            return Err(TermError::BadArg);
        }
        Ok(Term::atom(Atom(n)))
    }

    // Port of erts/emulator/beam/external.c (dec_term, STRING_EXT and B2TDecodeString),
    // OTP-29.1.1. The last cdr is NIL until a resumed slice extends the string.
    #[inline]
    fn dec_string(&mut self, hp: &mut WordPtr, n: i64) {
        for _ in 0..n {
            hp.write(Term::make_small(i64::from(self.cur.u8())).word());
            hp.offset(1).write(hp.offset(2).make_list());
            *hp = hp.offset(2);
        }
        hp.back(1).write(Term::NIL.word());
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
            crate::ATOM_INTERNAL_REF2 | crate::ATOM_INTERNAL_REF3 => {
                // dec_atom: the index is checked against `atom_table_size()`, read under the
                // atom table lock.
                let n = self.get_atom_internal_ref(tag);
                if n as usize >= global_atoms().len() {
                    return Err(TermError::BadArg);
                }
                return Ok(Term::atom(Atom(n)));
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
    /// `objp` of a hashmap (where the built HAMT goes); `WordPtr::NULL` for a flatmap.
    objp: WordPtr,
    size: usize,
    /// `u.flatmap` or `u.leaf_array`.
    ptr: WordPtr,
}

/// `B2TDecodeContext` (`ctx->u.dc`): the factory and the walk state `dec_term` resumes from.
/// The two are separate fields so the decoder borrows the factory and the walk at once, as
/// erts passes `&ctx->u.dc.factory` next to `ctx`.
// Port of erts/emulator/beam/external.c (B2TDecodeContext), OTP-29.1.1.
#[derive(Default)]
pub struct B2tDecodeContext {
    /// `u.dc.factory`: closed until `B2TDecodeInit` runs `erts_factory_proc_prealloc_init`.
    pub factory: HeapFactory,
    /// The other members of `u.dc`.
    pub walk: B2tDecodeWalk,
}

/// `B2TDecodeContext` without its factory: the saved cursor, the root word, the `next` chain
/// and the partial list/tuple/string/binary and map state of a yield.
// Port of erts/emulator/beam/external.c (B2TDecodeContext), OTP-29.1.1.
pub struct B2tDecodeWalk {
    /// Byte offset at the saved cursor.
    pub ep: usize,
    /// `res`: the root word; `next` starts at its address, so the context must not move while
    /// a decode is in progress (it lives in the trap's magic binary, as in erts).
    pub res: Term,
    /// Head of the work list threaded through the output slots (`NULL` when empty).
    pub next: WordPtr,
    pub(crate) remaining_n: usize,
    pub(crate) remaining_bytes: usize,
    /// `map_array` saved across a yield (`PSTACK_SAVE`).
    pub(crate) map_array: SavedPStack<DecTermMap>,
}

impl Default for B2tDecodeWalk {
    fn default() -> Self {
        Self {
            ep: 0,
            res: Term::NON_VALUE,
            next: WordPtr::NULL,
            remaining_n: 0,
            remaining_bytes: 0,
            map_array: SavedPStack::default(),
        }
    }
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
    /// `edep->data->binp`, borrowed until a decoded bitstring keeps it.
    pub binp: Option<BinaryView<'e>>,
}

/// The parts of `B2TContext` that `dec_term` uses when it is resumable.
pub struct DecCtx<'c> {
    /// State of the decode walk.
    pub state: &'c mut B2tState,
    /// Reductions remaining in this slice.
    pub reds: &'c mut i64,
    /// Decode state retained between slices.
    pub dc: &'c mut B2tDecodeWalk,
}

/// Map heap construction failures to binary-to-term errors.
pub fn map_term_build_error(error: arinsal_term::TermError) -> TermError {
    match error {
        arinsal_term::TermError::SystemLimit => TermError::SystemLimit,
        _ => TermError::BadArg,
    }
}

/// Write a little-endian external bignum directly onto `hp`, normalizing to a small when it fits.
// Port of erts/emulator/beam/external.c (dec_term, big_loop) and big.c (bytes_to_big), OTP-29.1.1.
fn dec_big(hp: &mut WordPtr, digits: &[u8], negative: bool) -> Result<u64, TermError> {
    let mut end = digits.len();
    while end > 0 && digits[end - 1] == 0 {
        end -= 1;
    }
    if end == 0 {
        return Ok(Term::make_small(0).word());
    }
    let trimmed = &digits[..end];
    if trimmed.len() <= 8 {
        let mut mag = 0_u64;
        for &byte in trimmed.iter().rev() {
            mag = (mag << 8) | u64::from(byte);
        }
        let small_limit = if negative {
            MIN_SMALL.unsigned_abs()
        } else {
            MAX_SMALL as u64
        };
        if mag <= small_limit {
            let value = if negative {
                mag.wrapping_neg() as i64
            } else {
                mag as i64
            };
            return Ok(Term::make_small(value).word());
        }
    }
    let arity = trimmed.len().div_ceil(8);
    if arity > BIG_ARITY_MAX {
        return Err(TermError::SystemLimit);
    }
    let bp = hp.bump(1 + arity);
    bp.write(
        ((arity as u64) << 6)
            | if negative {
                NEG_BIG_SUBTAG
            } else {
                POS_BIG_SUBTAG
            },
    );
    let (chunks, tail) = trimmed.as_chunks::<8>();
    for (index, chunk) in chunks.iter().enumerate() {
        bp.offset(1 + index).write(u64::from_le_bytes(*chunk));
    }
    if !tail.is_empty() {
        let mut last = 0_u64;
        for &byte in tail.iter().rev() {
            last = (last << 8) | u64::from(byte);
        }
        bp.offset(1 + chunks.len()).write(last);
    }
    Ok(bp.make_boxed())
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
fn dec_pid(
    r: &mut Reader<'_>,
    fac: &mut HeapFactory,
    hp: &mut WordPtr,
    tag: u8,
    flags: &DecFlags<'_>,
) -> Result<u64, TermError> {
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
        Term::pid(num, ser).ok_or(TermError::BadArg).map(Term::word)
    } else {
        let node = Node::new(sysname.as_atom().ok_or(TermError::BadArg)?, cre);
        let etp = hp.bump(4);
        etp.write((3 << 6) | EXTERNAL_PID_SUBTAG);
        etp.offset(1).write(std::ptr::from_ref(node.entry()) as u64);
        etp.offset(2).write(0);
        etp.offset(3).write(u64::from(num) | (u64::from(ser) << 32));
        fac.link_node(etp.as_ptr(), node);
        Ok(etp.make_boxed())
    }
}

impl DecCtx<'_> {
    /// Decode from the context's process heap factory, rolling it back on failure.
    // Port of erts/emulator/beam/external.c (dec_term, error and error_map_fixup), OTP-29.1.1.
    #[inline]
    pub fn dec_term(
        mut self,
        fac: &mut HeapFactory,
        validated: ValidatedBytes<'_>,
        flags: &mut DecFlags<'_>,
    ) -> Result<Option<usize>, TermError> {
        // `&ctx->u.dc.factory`: the factory lives in the context across yields; its `p` is
        // the process this slice runs on (GC is disabled while the BIF traps).
        let mut reds = *self.reds;
        let result = dec_term_body::<false>(
            fac,
            validated,
            self.dc.ep,
            WordPtr::NULL,
            Some(&mut self),
            flags,
            &mut reds,
        );
        // On `error:` the decoder itself ran `erts_factory_undo`, so its caller only reports
        // badarg.
        if let Ok(Some(ep)) = result {
            *self.state = B2tState::Done;
            self.dc.ep = ep;
        }
        *self.reds = reds;
        result
    }
}

/// `dec_term(edep, factory, ep, objp, NULL, flags)` on a supplied factory.
// Port of erts/emulator/beam/external.c (dec_term), OTP-29.1.1.
pub fn dec_term(
    fac: &mut HeapFactory,
    validated: ValidatedBytes<'_>,
    ep: usize,
    objp: WordPtr,
    flags: &mut DecFlags<'_>,
) -> Result<Option<usize>, TermError> {
    let mut reds = i64::MAX;
    if validated.internal_tags() {
        dec_term_body::<true>(fac, validated, ep, objp, None, flags, &mut reds)
    } else {
        dec_term_body::<false>(fac, validated, ep, objp, None, flags, &mut reds)
    }
}

/// `ERTS_DIST_EXT_BTT_SAFE`: `dec_term` rejects atoms and exports that do not exist yet.
// Port of erts/emulator/beam/external.h:134, OTP-29.1.1.
pub const ERTS_DIST_EXT_BTT_SAFE: u32 = 0x4;

/// `erts_decode_ext(factory, &ext, flags)` on a body `erts_decode_ext_size` validated: the
/// term built on `heap` and the body bytes `dec_term` consumed (`*ext = ep`), `None`
/// (`THE_NON_VALUE`) when `dec_term` fails. `flags` is 0 or `ERTS_DIST_EXT_BTT_SAFE`.
// Port of erts/emulator/beam/external.c:1313 (erts_decode_ext), OTP-29.1.1.
pub fn erts_decode_ext(
    heap: &mut HeapFactory,
    body: ValidatedBytes<'_>,
    flags: u32,
) -> Option<(Term, usize)> {
    debug_assert_eq!(flags & !ERTS_DIST_EXT_BTT_SAFE, 0);
    let mut result = 0;
    let mut flags = DecFlags {
        safe: flags & ERTS_DIST_EXT_BTT_SAFE != 0,
        internal_nc: false,
        attab: None,
        binp: None,
    };
    let ep = dec_term(heap, body, 0, WordPtr::from_word(&mut result), &mut flags).ok()??;
    Some((term_from_bits(result), ep))
}

/// The rare tags of `dec_term`, outlined so the hot loop keeps its cursor, `hp`, `next` and
/// `reds` in registers: the cursor, `hp` and `next` go in by value and come back.
// Port of erts/emulator/beam/external.c (dec_term, the cases off the hot path), OTP-29.1.1.
#[inline(never)]
fn dec_rare(
    tag: u8,
    mut r: Reader<'_>,
    fac: &mut HeapFactory,
    flags: &mut DecFlags<'_>,
    mut hp: WordPtr,
    objp: WordPtr,
    mut next: WordPtr,
) -> Result<(usize, WordPtr, WordPtr), TermError> {
    match tag {
        110 | 111 => {
            let n = if tag == 110 {
                r.cur.u8() as usize
            } else {
                r.cur.u32() as usize
            };
            let neg = r.cur.u8();
            let digits = r.cur.take(n);
            // Port of erts/emulator/beam/external.c (dec_term BIG cases), OTP-29.1.1.
            objp.write(dec_big(&mut hp, digits, neg != 0)?);
        }
        99 => {
            // Port of erts/emulator/beam/external.c (FLOAT_EXT), OTP-29.1.1.
            // `sys_chars_to_double`. The number ends with the 31 bytes; without a NUL among them
            // erts goes on to the bytes behind.
            let value =
                arinsal_float::list_to_float(r.cur.take(31)).map_err(|_| TermError::BadArg)?;
            let fp = hp.bump(2);
            fp.write(HEADER_FLONUM);
            fp.offset(1).write(value.to_bits());
            objp.write(fp.make_boxed());
        }
        103 | 88 => {
            objp.write(dec_pid(&mut r, fac, &mut hp, tag, flags)?);
        }
        102 | 89 | 120 | 101 | 114 | 90 => {
            objp.write(dec_port_or_ref(&mut r, fac, &mut hp, tag, flags)?);
        }
        113 => {
            let module = r.dec_atom(flags)?.as_atom().ok_or(TermError::BadArg)?;
            let name = r.dec_atom(flags)?.as_atom().ok_or(TermError::BadArg)?;
            fac.set_cursor(hp.as_ptr());
            let temp = dec_sub_term(fac, &mut r, flags)?;
            hp = WordPtr::from_ptr(fac.cursor());
            let arity = temp.as_small().ok_or(TermError::BadArg)?;
            if arity < 0 {
                return Err(TermError::BadArg);
            }
            let arity = arity as u32;
            let mfa = (module, name, arity);
            if flags.safe && !raw::active_export_exists(mfa) {
                return Err(TermError::BadArg);
            }
            let mut lambda = export_lambda(module, name, arity);
            if r.validated.internal_tags() {
                fac.set_cursor(hp.as_ptr());
                lambda = arinsal_term::copy_struct(lambda, fac, ERL_FUN_SIZE);
                hp = WordPtr::from_ptr(fac.cursor());
            }
            objp.write(lambda.word());
        }
        112 => {
            r.cur.skip(4); // Skip total size in bytes
            let arity = r.cur.u8();
            let uniq: [u8; 16] = r.cur.take(16).try_into().map_err(|_| TermError::BadArg)?;
            let index = r.cur.u32();
            let num_free = r.cur.u32() as usize;
            let funp = hp.bump(ERL_FUN_SIZE + num_free);
            fac.set_cursor(hp.as_ptr());
            let module = r.dec_atom(flags)?.as_atom().ok_or(TermError::BadArg)?;
            let old_index = dec_sub_term(fac, &mut r, flags)?
                .as_small()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(TermError::BadArg)?;
            let old_uniq = dec_sub_term(fac, &mut r, flags)?
                .as_small()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(TermError::BadArg)?;
            // Creator pid, discarded.
            let creator = dec_sub_term(fac, &mut r, flags)?;
            if creator.classify() != TermKind::Pid {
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
            };
            let entry_ref = fun_entry_get_or_make_stub(&entry);
            // decoded_size has already validated the environment count against MAX_ARG.
            debug_assert!(u8::try_from(num_free).is_ok());
            let header = local_fun_header(entry_ref.arity, num_free as u8);
            funp.write(header);
            funp.offset(1).write(std::ptr::from_ref(entry_ref) as u64);
            hp = WordPtr::from_ptr(fac.cursor());
            objp.write(funp.make_boxed());
            for i in (0..num_free).rev() {
                let env = funp.offset(ERL_FUN_SIZE + i);
                env.write(next.word());
                next = env;
            }
        }
        crate::ATOM_INTERNAL_REF2 | crate::ATOM_INTERNAL_REF3 => {
            objp.write(r.dec_atom_internal_ref(tag)?.word());
        }
        crate::BINARY_INTERNAL_REF | crate::BITSTRING_INTERNAL_REF
            if r.validated.internal_tags() =>
        {
            fac.set_cursor(hp.as_ptr());
            let sub_bits = if tag == crate::BITSTRING_INTERNAL_REF {
                Some(r.cur.take(crate::SUB_BITS_BYTES))
            } else {
                None
            };
            let bin_ref = r.cur.take(crate::BIN_REF_BYTES);
            objp.write(raw::ets_binary(fac, sub_bits, bin_ref).word());
            hp = WordPtr::from_ptr(fac.cursor());
        }
        crate::MAGIC_REF_INTERNAL_REF if r.validated.internal_tags() => {
            fac.set_cursor(hp.as_ptr());
            let thing = r.cur.take(crate::MAGIC_REF_BYTES);
            objp.write(raw::ets_magic_ref(fac, thing)?.word());
            hp = WordPtr::from_ptr(fac.cursor());
        }
        67 => {
            let num_fields = r.cur.u32() as usize;
            let exported = match r.cur.u8() {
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
            // Port of erts/emulator/beam/external.c:5257-5380 (dec_term, RECORD_EXT) and
            // erl_record.c (erts_canonical_record_def), OTP-29.1.1.
            let layout = RecordLayout::new(module, name, exported, keys.iter().copied())
                .map_err(map_term_build_error)?;
            // The row of a table is copied as one block, so its definition lies in it.
            let canonical = layout
                .canonical_definition()
                .filter(|_| !r.validated.internal_tags());
            let definition = match canonical {
                Some(canonical) => canonical.word(),
                None => {
                    let order = if num_fields == 0 {
                        arinsal_term::global_empty_tuple().word()
                    } else {
                        let order_ptr = hp.bump(num_fields + 1);
                        order_ptr.write((num_fields as u64) << 6);
                        for (index, &sorted_index) in layout.order().iter().enumerate() {
                            order_ptr
                                .offset(1 + index)
                                .write(Term::make_small(sorted_index as i64).word());
                        }
                        order_ptr.make_boxed()
                    };
                    let def = hp.bump(6 + num_fields);
                    def.write(((5 + num_fields) as u64) << 6);
                    def.offset(1).write(order);
                    def.offset(2)
                        .write(Term::make_small(i64::from(layout.hash())).word());
                    def.offset(3).write(Term::atom(layout.module()).word());
                    def.offset(4).write(Term::atom(layout.name()).word());
                    def.offset(5).write(layout.exported_term().word());
                    for (index, &(_, key)) in layout.sorted().iter().enumerate() {
                        def.offset(6 + index).write(Term::atom(key).word());
                    }
                    def.make_boxed()
                }
            };
            let instance = hp.bump(2 + num_fields);
            instance.write((((1 + num_fields) as u64) << 6) | RECORD_SUBTAG);
            instance.offset(1).write(definition);
            for &sorted_index in layout.order().iter().rev() {
                let slot = instance.offset(2 + sorted_index);
                slot.write(next.word());
                next = slot;
            }
            objp.write(instance.make_boxed());
        }
        _ => return Err(TermError::BadArg),
    }
    Ok((r.at(), hp, next))
}

/// `INTERNAL_TAGS`: the input is a field of a table row. Its atoms are indices, and an empty map has
/// a tag of its own. The external format has a loop without these two cases: there they only take
/// registers from the others, and an atom by its index is a case of [`dec_rare`].
#[allow(clippy::too_many_arguments)]
fn dec_term_body<const INTERNAL_TAGS: bool>(
    fac: &mut HeapFactory,
    validated: ValidatedBytes<'_>,
    ep: usize,
    objp: WordPtr,
    mut ctx: Option<&mut DecCtx<'_>>,
    flags: &mut DecFlags<'_>,
    reds_out: &mut i64,
) -> Result<Option<usize>, TermError> {
    let mut r = Reader::new(validated, ep);
    let mut hp = WordPtr::from_ptr(fac.cursor());
    // Port of erts/emulator/beam/external.c:4321 (`SWord reds;`): keep reductions in a local
    // register across the hot loop and store back to `reds_out` on return/yield/error.
    let mut reds = *reds_out;
    let mut map_default = [const { std::mem::MaybeUninit::uninit() }; 10];
    let mut map_array = PStack::declare(&mut map_default);
    // `error:`: the larger of the local `hp` and `factory->hp` is the freshest; then
    // `error_map_fixup:` undoes the factory.
    macro_rules! fail {
        ($err:expr) => {{
            if fac.cursor().addr() < hp.as_ptr().addr() {
                fac.set_cursor(hp.as_ptr());
            }
            fail_map_fixup!($err)
        }};
    }
    macro_rules! fail_map_fixup {
        ($err:expr) => {{
            fac.erts_factory_undo();
            *reds_out = reds;
            return Err($err);
        }};
    }
    macro_rules! try_dec {
        ($expr:expr) => {
            match $expr {
                Ok(v) => v,
                Err(err) => fail!(err),
            }
        };
    }
    let mut next: WordPtr;
    if let Some(c) = ctx.as_deref_mut() {
        next = c.dc.next;
        r.set_at(c.dc.ep);
        if *c.state != B2tState::Decode {
            let mut n_limit = reds;
            let mut n = c.dc.remaining_n as i64;
            if *c.state == B2tState::DecodeBinary {
                n_limit *= B2T_MEMCPY_FACTOR as i64;
                reds -= n / B2T_MEMCPY_FACTOR as i64;
            } else {
                reds -= n;
            }
            if n > n_limit {
                c.dc.remaining_n -= n_limit as usize;
                n = n_limit;
                reds = 0;
            } else {
                c.dc.remaining_n = 0;
            }
            match *c.state {
                B2tState::DecodeList => {
                    let mut next_cell = next;
                    let mut o = next_cell.back(2);
                    while n > 0 {
                        o.write(next_cell.word());
                        o.offset(1).write(next_cell.make_list());
                        next_cell = o;
                        o = o.back(2);
                        n -= 1;
                    }
                    next = next_cell;
                }
                B2tState::DecodeTuple => {
                    let mut o = next.back(1);
                    while n > 0 {
                        o.write(next.word());
                        next = o;
                        o = o.back(1);
                        n -= 1;
                    }
                }
                B2tState::DecodeString => {
                    // Overwrite the premature NIL from the previous chunk.
                    hp.back(1).write(hp.make_list());
                    r.dec_string(&mut hp, n);
                }
                B2tState::DecodeBinary => {
                    let src = r.cur.take(n as usize);
                    copy_to_binary_payload(c.dc.remaining_bytes, src);
                    c.dc.remaining_bytes += n as usize;
                }
                _ => fail!(TermError::BadArg),
            }
            if c.dc.remaining_n == 0 {
                *c.state = B2tState::Decode;
            }
            if reds <= 0 {
                fac.set_cursor(hp.as_ptr());
                c.dc.next = next;
                c.dc.ep = r.at();
                *reds_out = 0;
                return Ok(None);
            }
        }
        // Port of erts/emulator/beam/external.c:4408 (dec_term), OTP-29.1.1.
        map_array.change_allocator(ErtsAlcType::SAVED_ESTACK);
        map_array.restore(&mut c.dc.map_array);
    } else {
        next = objp;
        if !objp.is_null() {
            objp.write(0);
        }
    }

    while !next.is_null() {
        let objp = next;
        next = WordPtr::from_word_bits(objp.read());
        // `continue_this_obj`: LOCAL_EXT decodes the next tag into the same `objp`.
        loop {
            let tag = r.cur.u8();
            match tag {
                98 => objp.write(Term::make_small(i64::from(r.cur.u32() as i32)).word()),
                97 => objp.write(Term::make_small(i64::from(r.cur.u8())).word()),
                100 => {
                    let len = r.cur.u16() as usize;
                    objp.write(
                        try_dec!(r.dec_atom_text(len, AtomEncoding::Latin1, flags.safe)).word(),
                    );
                }
                115 => {
                    let len = r.cur.u8() as usize;
                    objp.write(
                        try_dec!(r.dec_atom_text(len, AtomEncoding::Latin1, flags.safe)).word(),
                    );
                }
                118 => {
                    let len = r.cur.u16() as usize;
                    objp.write(
                        try_dec!(r.dec_atom_text(len, AtomEncoding::Utf8, flags.safe)).word(),
                    );
                }
                119 => {
                    let len = r.cur.u8() as usize;
                    objp.write(
                        try_dec!(r.dec_atom_text(len, AtomEncoding::Utf8, flags.safe)).word(),
                    );
                }
                // Every atom of a table row; in external bytes a case of `dec_rare`.
                crate::ATOM_INTERNAL_REF2 | crate::ATOM_INTERNAL_REF3 if INTERNAL_TAGS => {
                    objp.write(try_dec!(r.dec_atom_internal_ref(tag)).word());
                }
                ATOM_CACHE_REF => objp.write(try_dec!(r.dec_atom_cache_ref(flags)).word()),
                104 | 105 => {
                    let mut n = if tag == 104 {
                        r.cur.u8() as i64
                    } else {
                        r.cur.u32() as i64
                    };
                    if n == 0 {
                        objp.write(arinsal_term::global_empty_tuple().word());
                    } else {
                        let tuple = hp.bump(n as usize + 1);
                        objp.write(tuple.make_boxed());
                        tuple.write((n as u64) << 6);
                        let mut o = tuple.offset(n as usize);
                        if let Some(c) = ctx.as_deref_mut() {
                            if reds < n {
                                *c.state = B2tState::DecodeTuple;
                                c.dc.remaining_n = (n - reds) as usize;
                                n = reds;
                            }
                            reds -= n;
                        }
                        while n > 0 {
                            o.write(next.word());
                            next = o;
                            o = o.back(1);
                            n -= 1;
                        }
                    }
                }
                106 => objp.write(Term::NIL.word()),
                70 => {
                    let value = f64::from_bits(r.cur.u64());
                    if !value.is_finite() {
                        fail!(TermError::BadArg);
                    }
                    let fp = hp.bump(2);
                    fp.write(HEADER_FLONUM);
                    fp.offset(1).write(value.to_bits());
                    objp.write(fp.make_boxed());
                }
                108 => {
                    let mut nu = r.cur.u32() as i64;
                    if nu == 0 {
                        next = objp;
                    } else {
                        let list = hp.bump(2 * nu as usize);
                        objp.write(list.make_list());
                        let mut o = list.offset(2 * nu as usize - 2);
                        o.write(o.offset(1).word());
                        o.offset(1).write(next.word());
                        let mut next_cell = o;
                        o = o.back(2);
                        nu -= 1;
                        if let Some(c) = ctx.as_deref_mut() {
                            if reds < nu {
                                *c.state = B2tState::DecodeList;
                                c.dc.remaining_n = (nu - reds) as usize;
                                nu = reds;
                            }
                            reds -= nu;
                        }
                        while nu > 0 {
                            o.write(next_cell.word());
                            o.offset(1).write(next_cell.make_list());
                            next_cell = o;
                            o = o.back(2);
                            nu -= 1;
                        }
                        next = next_cell;
                    }
                }
                107 => {
                    let mut n = r.cur.u16() as i64;
                    if n == 0 {
                        objp.write(Term::NIL.word());
                    } else {
                        objp.write(hp.make_list());
                        if let Some(c) = ctx.as_deref_mut() {
                            if reds < n {
                                *c.state = B2tState::DecodeString;
                                c.dc.remaining_n = (n - reds) as usize;
                                n = reds;
                            }
                            reds -= n;
                        }
                        r.dec_string(&mut hp, n);
                    }
                }
                109 | 77 => {
                    let mut nu = r.cur.u32() as usize;
                    let mut size_in_bits = nu * 8;
                    if tag == 77 {
                        let trailing_bits = r.cur.u8() as usize;
                        if !(1..=8).contains(&trailing_bits) || size_in_bits < 8 {
                            fail!(TermError::BadArg);
                        }
                        size_in_bits -= 8 - trailing_bits;
                    }
                    if let Some(binp) = flags.binp
                        && let binp_len = binp.capacity().unwrap_or(0)
                        && size_in_bits > ERL_ONHEAP_BITS_LIMIT
                        && nu > binp_len / 4
                    {
                        // A large binary from a distribution data entry references the entry's
                        // Binary, which then lives until this binary goes; only done when it
                        // is more than a quarter of the entry.
                        let ep = validated.as_slice().as_ptr().wrapping_add(r.at()) as usize;
                        let start = ep.wrapping_sub(binp.bytes_ptr() as usize);
                        // ERTS_ASSERT(ErtsInArea(ep, data, refc_binary->orig_size)).
                        assert!(start <= binp_len && nu <= binp_len - start);
                        let owner = OwnedBinaryRef::retain(binp);
                        r.cur.skip(nu);
                        objp.write(write_refc_bitstring(
                            fac,
                            &mut hp,
                            owner,
                            binp.bytes_ptr(),
                            (binp_len / 8) as u64,
                            start * 8,
                            size_in_bits,
                        ));
                    } else if size_in_bits <= ERL_ONHEAP_BITS_LIMIT {
                        if ctx.is_some() {
                            // Count reductions but don't bother trying to trap in the
                            // middle, it's short enough not to matter.
                            reds -= reds.min((nu / B2T_MEMCPY_FACTOR) as i64);
                        }
                        let src = r.cur.take(nu);
                        let words = 2 + nu.div_ceil(8);
                        let hb = hp.bump(words);
                        hb.write((((words - 1) as u64) << 6) | HEAP_BITS);
                        hb.offset(1).write(size_in_bits as u64);
                        raw::copy_to_heap_payload(hb.offset(2), src);
                        objp.write(hb.make_boxed());
                    } else {
                        let binary = RefcBinary::new_uninit(size_in_bits.div_ceil(8));
                        let bytes = binary.as_ptr();
                        let data_addr = bytes as usize;
                        let size_words = (binary.len() / 8) as u64;
                        objp.write(write_refc_bitstring(
                            fac,
                            &mut hp,
                            binary.into_reference(),
                            bytes,
                            size_words,
                            0,
                            size_in_bits,
                        ));
                        if let Some(c) = ctx.as_deref_mut() {
                            let n_limit = reds.max(0) as usize * B2T_MEMCPY_FACTOR;
                            if nu > n_limit {
                                *c.state = B2tState::DecodeBinary;
                                c.dc.remaining_n = nu - n_limit;
                                c.dc.remaining_bytes = data_addr + n_limit;
                                nu = n_limit;
                                reds = 0;
                            } else {
                                reds -= (nu / B2T_MEMCPY_FACTOR) as i64;
                            }
                        }
                        copy_to_binary_payload(data_addr, r.cur.take(nu));
                    }
                }
                116 => {
                    let size = r.cur.u32() as usize;
                    if size == 0 {
                        objp.write(arinsal_maps::erts_empty_map().word());
                    } else if size <= MAP_SMALL_MAP_LIMIT {
                        let tuple = hp.bump(size + 1);
                        tuple.write((size as u64) << 6);
                        let mut kptr = tuple.offset(size);
                        let mp = hp.bump(MAP_HEADER_FLATMAP_SZ + size);
                        mp.write(MAP_HEADER_FLATMAP);
                        mp.offset(1).write(size as u64);
                        mp.offset(2).write(tuple.make_boxed());
                        objp.write(mp.make_boxed());
                        let mut vptr = mp.offset(MAP_HEADER_FLATMAP_SZ + size - 1);
                        for _ in 0..size {
                            vptr.write(next.word());
                            kptr.write(vptr.word());
                            next = kptr;
                            vptr = vptr.back(1);
                            kptr = kptr.back(1);
                        }
                        map_array.push(DecTermMap {
                            objp: WordPtr::NULL,
                            size,
                            ptr: mp,
                        });
                    } else {
                        let leaf_array = hp.bump(2 * size);
                        map_array.push(DecTermMap {
                            objp,
                            size,
                            ptr: leaf_array,
                        });
                        let mut leaf = leaf_array;
                        for _ in 0..size {
                            leaf.offset(1).write(next.word());
                            leaf.write(leaf.offset(1).word());
                            next = leaf;
                            leaf = leaf.offset(2);
                        }
                    }
                }
                // Only in a table row: `decoded_size` rejects the tag in external bytes.
                crate::EMPTY_MAP_INTERNAL_REF if INTERNAL_TAGS => {
                    r.cur.skip(4);
                    let mp = hp.bump(MAP_HEADER_FLATMAP_SZ);
                    mp.write(MAP_HEADER_FLATMAP);
                    mp.offset(1).write(0);
                    mp.offset(2)
                        .write(arinsal_term::global_empty_tuple().word());
                    objp.write(mp.make_boxed());
                }
                121 => {
                    flags.internal_nc = true;
                    r.cur.skip(4); // 32-bit hash (verified in decoded_size())
                    continue;
                }
                _ => {
                    let (at, new_hp, rest) = try_dec!(dec_rare(tag, r, fac, flags, hp, objp, next));
                    hp = new_hp;
                    r.set_at(at);
                    next = rest;
                }
            }
            break;
        }

        reds -= 1;
        if reds <= 0 {
            if let Some(c) = ctx.as_deref_mut() {
                if !next.is_null() || *c.state != B2tState::Decode {
                    fac.set_cursor(hp.as_ptr());
                    c.dc.ep = r.at();
                    c.dc.next = next;
                    if !map_array.is_empty() {
                        map_array.save(&mut c.dc.map_array);
                    }
                    *reds_out = 0;
                    return Ok(None);
                }
            } else {
                reds = i64::MAX;
            }
        }
    }

    fac.set_cursor(hp.as_ptr());
    // Iterate through all the maps bottom-up: hash the keys and build the inner HAMT nodes of
    // hashmaps, check for duplicate keys and sort the keys of flatmaps. From here the factory
    // may produce heap fragments.
    while let Some(map) = map_array.top_mut().copied() {
        if !map.objp.is_null() {
            let Some(built) = large_map(map, fac) else {
                fail_map_fixup!(TermError::BadArg);
            };
            map.objp.write(built.word());
        } else if !arinsal_term::raw::validate_and_sort_flatmap(term_from_bits(
            map.ptr.make_boxed(),
        )) {
            fail_map_fixup!(TermError::BadArg);
        }
        map_array.pop();
    }

    *reds_out = reds;
    Ok(Some(r.at()))
}

/// The tree of the large map whose pairs were decoded to `map`; `None` if a key comes twice. Not
/// inline, or the decoder has fewer registers for terms without such a map.
// Port of erts/emulator/beam/external.c (dec_term: the maps with `objp`), OTP-29.1.1.
#[inline(never)]
fn large_map(map: DecTermMap, fac: &mut HeapFactory) -> Option<Term> {
    let mut hxns = HxNodeArray::new(map.size, ErtsAlcType::TMP);
    for i in 0..map.size {
        let leaf = map.ptr.offset(2 * i);
        hxns.push(HxNode {
            hx: hashmap_key_hash(term_from_bits(leaf.read())),
            val: term_from_bits(leaf.make_list()),
        });
    }
    let mut random = || arinsal_erts_process::sched_random::erts_sched_local_random(0);
    hashmap_from_unsorted_array_with_random(&mut hxns, true, fac, &mut random)
}

/// `dec_term(edep, factory, ep, &temp, NULL, flags)`: a nested decode into a local word.
fn dec_sub_term(
    fac: &mut HeapFactory,
    r: &mut Reader<'_>,
    flags: &mut DecFlags<'_>,
) -> Result<Term, TermError> {
    let mut temp: u64 = 0;
    let at = dec_term(
        fac,
        r.validated,
        r.at(),
        WordPtr::from_word(&mut temp),
        flags,
    )?
    .ok_or(TermError::BadArg)?;
    r.set_at(at);
    Ok(term_from_bits(temp))
}

/// `ERL_ONHEAP_BITS_LIMIT`.
// Port of erts/emulator/beam/erl_bits.h, OTP-29.1.1.
const ERL_ONHEAP_BITS_LIMIT: usize = 64 * 8;
/// `HEAP_BITS_SUBTAG` header bits.
const HEAP_BITS: u64 = 0x20;
/// `HEADER_FLONUM`: arity 1 float header (`(1 << 6) | FLOAT_SUBTAG`).
// Port of erts/emulator/beam/erl_term.h (HEADER_FLONUM), OTP-29.1.1.
const HEADER_FLONUM: u64 = (1 << 6) | 0x18;
/// `POS_BIG_SUBTAG` and `NEG_BIG_SUBTAG`.
// Port of erts/emulator/beam/erl_term.h, OTP-29.1.1.
const POS_BIG_SUBTAG: u64 = 0x08;
const NEG_BIG_SUBTAG: u64 = 0x0c;
/// `MAP_SMALL_MAP_LIMIT`.
const MAP_SMALL_MAP_LIMIT: usize = 32;
/// `MAP_HEADER_FLATMAP` and `MAP_HEADER_FLATMAP_SZ`.
// Port of erts/emulator/beam/erl_map.h, OTP-29.1.1.
const MAP_HEADER_FLATMAP: u64 = 0x12c;
const MAP_HEADER_FLATMAP_SZ: usize = 3;
/// `ERL_FUN_SIZE`: header and entry words of a local fun.
const ERL_FUN_SIZE: usize = 2;
/// `RECORD_SUBTAG`: native record instance header subtag.
// Port of erts/emulator/beam/erl_term.h (RECORD_SUBTAG), OTP-29.1.1.
const RECORD_SUBTAG: u64 = 0x1c;
/// `SUB_BITS_SUBTAG` and `BIN_REF_SUBTAG` header subtags.
// Port of erts/emulator/beam/erl_term.h, OTP-29.1.1.
const SUB_BITS_SUBTAG: u64 = 0x24;
const BIN_REF_SUBTAG: u64 = 0x28;
/// External thing header subtags and local reference headers.
// Port of erts/emulator/beam/erl_term.h, OTP-29.1.1.
const REF_SUBTAG: u64 = 0x10;
const REF_THING_HEADER: u64 = (2 << 6) | REF_SUBTAG;
const PID_REF_THING_HEADER: u64 = (3 << 6) | REF_SUBTAG;
const EXTERNAL_PID_SUBTAG: u64 = 0x30;
const EXTERNAL_PORT_SUBTAG: u64 = 0x34;
const EXTERNAL_REF_SUBTAG: u64 = 0x38;

/// `erts_wrap_refc_bitstring`: write the 3-word `BinRef` and 5-word `SubBits` directly through
/// `hp` and link the `BinRef` onto the factory's off-heap list.
// Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring) and erl_bits.h
// (erl_sub_bits_init), OTP-29.1.1.
#[inline]
fn write_refc_bitstring(
    fac: &mut HeapFactory,
    hp: &mut WordPtr,
    owner: OwnedBinaryRef,
    bytes: *const u8,
    size_words: u64,
    start_bit: usize,
    bit_len: usize,
) -> u64 {
    let binary_header = owner.header_ptr() as u64;
    let ref_ptr = hp.bump(8);
    let sub_ptr = ref_ptr.offset(3);
    ref_ptr.write((2 << 6) | BIN_REF_SUBTAG);
    ref_ptr.offset(1).write(binary_header);
    let base = bytes as usize;
    let start = (base & 3) * 8 + start_bit;
    sub_ptr.write((4 << 6) | SUB_BITS_SUBTAG);
    sub_ptr.offset(1).write((base & !3) as u64);
    sub_ptr.offset(2).write(start as u64);
    sub_ptr.offset(3).write((start + bit_len) as u64);
    sub_ptr.offset(4).write(ref_ptr.make_boxed());
    fac.link_bin_ref(ref_ptr.as_ptr(), false, size_words, Some(owner));
    sub_ptr.make_boxed()
}

/// `PORT_EXT`/`NEW_PORT_EXT`/`V4_PORT_EXT` and `REFERENCE_EXT`/`NEW_REFERENCE_EXT`/
/// `NEWER_REFERENCE_EXT` of `dec_term`.
// Port of erts/emulator/beam/external.c (dec_term, PORT_EXT .. NEWER_REFERENCE_EXT),
// OTP-29.1.1.
fn dec_port_or_ref(
    r: &mut Reader<'_>,
    fac: &mut HeapFactory,
    hp: &mut WordPtr,
    tag: u8,
    flags: &DecFlags<'_>,
) -> Result<u64, TermError> {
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
            Term::port(num).ok_or(TermError::BadArg).map(Term::word)
        } else {
            let node = Node::new(sysname.as_atom().ok_or(TermError::BadArg)?, cre);
            let etp = hp.bump(4);
            etp.write((3 << 6) | EXTERNAL_PORT_SUBTAG);
            etp.offset(1).write(std::ptr::from_ref(node.entry()) as u64);
            etp.offset(2).write(0);
            etp.offset(3).write(num);
            fac.link_node(etp.as_ptr(), node);
            Ok(etp.make_boxed())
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
        let node = Node::new(sysname.as_atom().ok_or(TermError::BadArg)?, cre);
        let words = 3 + ref_words / 2 + 1;
        let etp = hp.bump(words);
        etp.write((((words - 1) as u64) << 6) | EXTERNAL_REF_SUBTAG);
        etp.offset(1).write(std::ptr::from_ref(node.entry()) as u64);
        etp.offset(2).write(0);
        etp.offset(3)
            .write((ref_words as u64) | (u64::from(ref_num[0]) << 32));
        if ref_words > 1 {
            let hi = if ref_words > 2 {
                u64::from(ref_num[2]) << 32
            } else {
                0
            };
            etp.offset(4).write(u64::from(ref_num[1]) | hi);
        }
        if ref_words > 3 {
            let hi = if ref_words > 4 {
                u64::from(ref_num[4]) << 32
            } else {
                0
            };
            etp.offset(5).write(u64::from(ref_num[3]) | hi);
        }
        fac.link_node(etp.as_ptr(), node);
        return Ok(etp.make_boxed());
    }
    if r0 >= MAX_REFERENCE {
        // Local refs with more than 18 bits in the first word are rejected: the magic ref
        // table relies on it.
        return Err(TermError::BadArg);
    }
    let mut local_ids = [0; 3];
    local_ids.copy_from_slice(&ref_num[..3]);
    if ref_words == 5 && ref_num[1] & (1 << 16) != 0 {
        let pid_data = u64::from(ref_num[3]) | (u64::from(ref_num[4]) << 32);
        if term_from_bits(pid_data).as_pid_data().is_none() {
            return Err(TermError::BadArg);
        }
        let rtp = hp.bump(4);
        rtp.write(PID_REF_THING_HEADER);
        rtp.offset(1)
            .write((u64::from(local_ids[0]) << 32) | 0xffff_ffff);
        rtp.offset(2)
            .write((u64::from(local_ids[2]) << 32) | u64::from(local_ids[1]));
        rtp.offset(3).write(pid_data);
        Ok(rtp.make_boxed())
    } else {
        let saved = (local_ids[1] & (1 << 17) != 0)
            .then(|| arinsal_term::MagicBin::lookup_saved_numbers(local_ids))
            .flatten();
        match saved {
            Some(owner) => {
                let mrtp = hp.bump(3);
                let words = (owner.orig_size() / 8) as u64;
                mrtp.write(REF_THING_HEADER);
                mrtp.offset(1)
                    .write(arinsal_term::MagicBin::as_ptr(&owner) as u64);
                mrtp.offset(2).write(0);
                fac.link_magic_ref(mrtp.as_ptr(), owner);
                fac.add_bin_vheap(words);
                Ok(mrtp.make_boxed())
            }
            None => {
                let rtp = hp.bump(3);
                rtp.write(REF_THING_HEADER);
                rtp.offset(1)
                    .write((u64::from(local_ids[0]) << 32) | 0xffff_ffff);
                rtp.offset(2)
                    .write((u64::from(local_ids[2]) << 32) | u64::from(local_ids[1]));
                Ok(rtp.make_boxed())
            }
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
    use arinsal_term::{ProcessHeap, TermBuilder};
    use similar_asserts::assert_eq;

    /// `erts_decode_ext_size` is `-1` exactly where erts rejects the bytes, and does not look
    /// past the term.
    #[test]
    fn erts_decode_ext_size_rejects_what_erts_rejects() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        use crate::external_dec_size::erts_decode_ext_size;
        for bad in [
            &[][..],
            &[130, 97, 1],
            &[131],
            &[131, 104, 2, 97, 1],
            &[131, 108, 0, 0, 0, 5, 97, 1],
            &[131, 255],
        ] {
            assert!(erts_decode_ext_size(bad).is_none(), "{bad:?}");
        }
        // The tags that hold addresses, and those a table row alone has, never come from outside.
        for tag in [
            crate::BINARY_INTERNAL_REF,
            crate::BITSTRING_INTERNAL_REF,
            crate::MAGIC_REF_INTERNAL_REF,
            crate::EMPTY_MAP_INTERNAL_REF,
        ] {
            let mut bytes = [0; 66];
            bytes[..2].copy_from_slice(&[131, tag]);
            assert!(erts_decode_ext_size(&bytes).is_none(), "{tag}");
        }
        // A reference without an id word: `dec_term` would read one behind the bytes, as erts does.
        for tag in [90, 114] {
            let bytes = [131, tag, 0, 0, 119, 1, 97, 0, 0, 0, 0];
            assert!(erts_decode_ext_size(&bytes).is_none(), "{tag}");
        }
        // `erts_encode_ext_ets` writes no `LOCAL_EXT`, and no size pass of a table row takes one.
        let local = [crate::ext_format::LOCAL_EXT, 0, 0, 0, 0, 97, 1];
        assert!(crate::external_dec_size::erts_decode_ext_size_ets(&local).is_err());
        assert_eq!(erts_decode_ext_size(&[131, 97, 1, 97, 2]).unwrap().0, 0);
        // `LARGE_BIG_EXT` is limited to `BIG_ARITY_MAX` words, leading zeroes included.
        let big = |n: u32| {
            let mut bytes = vec![131, 111];
            bytes.extend_from_slice(&n.to_be_bytes());
            bytes.resize(bytes.len() + 1 + n as usize, 0);
            bytes
        };
        assert!(erts_decode_ext_size(&big(524_280)).is_some());
        assert!(erts_decode_ext_size(&big(524_281)).is_none());
    }

    /// `parse_decompressed_literals` (beam_file.c): a literal with a heap size decodes into one
    /// `ERTS_ALC_T_PREPARED_CODE` fragment of exactly that size; one of size 0 (a global
    /// literal) decodes on the dummy factory. Both re-encode to the bytes `erl` produced.
    #[test]
    fn literal_entries_decode_into_the_literal_fragment() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        use crate::external_dec_size::erts_decode_ext_size;
        // term_to_binary({a, [1,2|b], #{k => <<"x">>}, 1 bsl 70, 1.5, "str", fun lists:map/2})
        let rich: &[u8] = &[
            131, 104, 7, 119, 1, 97, 108, 0, 0, 0, 2, 97, 1, 97, 2, 119, 1, 98, 116, 0, 0, 0, 1,
            119, 1, 107, 109, 0, 0, 0, 1, 120, 110, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 64, 70, 63, 248,
            0, 0, 0, 0, 0, 0, 107, 0, 3, 115, 116, 114, 113, 119, 5, 108, 105, 115, 116, 115, 119,
            3, 109, 97, 112, 97, 2,
        ];
        let (words, body) = erts_decode_ext_size(rich).unwrap();
        assert!(words > 0);
        let mut factory = HeapFactory::literal_fragment_init(words);
        let (value, _) = erts_decode_ext(&mut factory, body, 0).unwrap();
        assert_eq!(crate::encode_term_to_binary(value).unwrap(), rich);
        let mut fragments = factory.close_literal_fragments();
        assert_eq!(fragments.used_frag_sz(), words);
        fragments.free();

        // term_to_binary(fun lists:map/2)
        let export: &[u8] = &[
            131, 113, 119, 5, 108, 105, 115, 116, 115, 119, 3, 109, 97, 112, 97, 2,
        ];
        let (words, body) = erts_decode_ext_size(export).unwrap();
        assert_eq!(words, 0);
        let (value, _) = erts_decode_ext(&mut HeapFactory::dummy_init(), body, 0).unwrap();
        assert_eq!(crate::encode_term_to_binary(value).unwrap(), export);
    }

    #[test]
    fn empty_map_ext_needs_no_literal_fragment() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let empty = [131, 116, 0, 0, 0, 0];
        let (words, body) = crate::external_dec_size::erts_decode_ext_size(&empty).unwrap();
        assert_eq!(words, 0);
        let (value, _) = erts_decode_ext(&mut HeapFactory::dummy_init(), body, 0).unwrap();
        assert_eq!(value, arinsal_maps::erts_empty_map());
        assert_eq!(crate::encode_term_to_binary(value).unwrap(), empty);
        assert_eq!(arinsal_term::size_object(value), 3);
    }

    /// Without a NUL among the 31 bytes of a text float erts reads what lies behind them.
    #[test]
    fn a_text_float_ends_with_its_31_bytes() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let mut bytes = b"\x83\x681\x63".to_vec();
        bytes[2] = 2;
        bytes.extend(b"2.50000000000000000000000000000");
        bytes.extend([97, b'7']);
        let (words, body) = crate::external_dec_size::erts_decode_ext_size(&bytes).unwrap();
        let mut heap = ProcessHeap::with_words(words);
        let mut factory = HeapFactory::proc_prealloc_init(&mut heap, words);
        let (value, _) = erts_decode_ext(&mut factory, body, 0).unwrap();
        factory.erts_factory_close();
        let expected = TermBuilder::new(&mut heap).float(2.5);
        let expected = TermBuilder::new(&mut heap).tuple2(expected, Term::make_small(55));
        assert!(arinsal_term::exact_eq(value, expected));
    }

    #[test]
    fn binary_to_term_producer_undoes_failed_resumed_factory() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let mut bytes = vec![104, 2, 109, 0, 0, 4, 0];
        bytes.extend([7; 1024]);
        bytes.extend([116, 0, 0, 0, 2, 97, 1, 97, 2, 97, 1, 97, 3]);
        let mut size = B2tSizeState::default();
        let mut size_reds = i64::MAX;
        let mut validation = None;
        let words = decoded_size(&bytes, &mut size, &mut size_reds, &mut validation)
            .unwrap()
            .unwrap();
        let validated = ValidatedBytes::of(validation, &bytes).unwrap();

        let mut heap = ProcessHeap::with_words(16);
        TermBuilder::new(&mut heap).new_binary_from_data(&[3; 1024]);
        let used_before = heap.used_words();
        let owners_before = heap.off_heap_count();
        let fragments_before = heap.fragment_count();
        let mut dc = B2tDecodeContext {
            factory: HeapFactory::proc_prealloc_init(&mut heap, words),
            ..B2tDecodeContext::default()
        };
        dc.walk.next = WordPtr::from_ptr((&raw mut dc.walk.res).cast());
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
                dc: &mut dc.walk
            }
            .dec_term(&mut dc.factory, validated, &mut flags),
            Ok(None)
        );
        assert_eq!(heap.off_heap_count(), owners_before + 1);
        assert!(heap.fragment_count() > fragments_before);

        reds = 1024;
        assert_eq!(
            DecCtx {
                state: &mut state,
                reds: &mut reds,
                dc: &mut dc.walk
            }
            .dec_term(&mut dc.factory, validated, &mut flags),
            Err(TermError::BadArg)
        );
        assert!(reds < 1024);
        assert_eq!(heap.off_heap_count(), owners_before);
        assert_eq!(heap.fragment_count(), fragments_before);
        assert_eq!(heap.used_words(), used_before);
    }

    #[test]
    fn dec_term_decodes_immediate_on_zero_word_heap() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let bytes = [97_u8, 42];
        let mut size = B2tSizeState::default();
        let mut reds = i64::MAX;
        let mut validation = None;
        let words = decoded_size(&bytes, &mut size, &mut reds, &mut validation)
            .unwrap()
            .unwrap();
        assert_eq!(words, 0);
        let validated = ValidatedBytes::of(validation, &bytes).unwrap();
        let mut heap = ProcessHeap::with_words(0);
        let mut reservation = HeapFactory::proc_prealloc_init(&mut heap, words);
        let mut result = 0_u64;
        let mut flags = DecFlags {
            safe: false,
            internal_nc: false,
            attab: None,
            binp: None,
        };
        let used = dec_term(
            &mut reservation,
            validated,
            0,
            WordPtr::from_word(&mut result),
            &mut flags,
        )
        .unwrap()
        .unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(term_from_bits(result).as_small(), Some(42));
    }

    #[test]
    fn dec_term_writes_floats_and_bignums_on_single_reservation() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        // Tuple of: NEW_FLOAT_EXT(-3.5), SMALL_BIG_EXT(0 with leading zero),
        // SMALL_BIG_EXT(MIN_SMALL), SMALL_BIG_EXT(MAX_SMALL + 1), SMALL_BIG_EXT(-(1 << 100)).
        let mut bytes = vec![104, 5];
        bytes.push(70);
        bytes.extend_from_slice(&(-3.5_f64).to_bits().to_be_bytes());
        bytes.extend_from_slice(&[110, 2, 0, 0, 0]);
        let min_mag = MIN_SMALL.unsigned_abs().to_le_bytes();
        bytes.extend_from_slice(&[110, 8, 1]);
        bytes.extend_from_slice(&min_mag);
        let above_max = (MAX_SMALL as u64 + 1).to_le_bytes();
        bytes.extend_from_slice(&[110, 8, 0]);
        bytes.extend_from_slice(&above_max);
        let mut neg_pow100 = vec![0_u8; 13];
        neg_pow100[12] = 0x10;
        bytes.extend_from_slice(&[110, 13, 1]);
        bytes.extend_from_slice(&neg_pow100);

        let mut size = B2tSizeState::default();
        let mut reds = i64::MAX;
        let mut validation = None;
        let words = decoded_size(&bytes, &mut size, &mut reds, &mut validation)
            .unwrap()
            .unwrap();
        let validated = ValidatedBytes::of(validation, &bytes).unwrap();
        let mut heap = ProcessHeap::with_words(words + 8);
        let mut reservation = HeapFactory::proc_prealloc_init(&mut heap, words);
        let start = reservation.cursor();
        let limit = start.wrapping_add(words);
        let mut result = 0_u64;
        let mut flags = DecFlags {
            safe: false,
            internal_nc: false,
            attab: None,
            binp: None,
        };
        let used = dec_term(
            &mut reservation,
            validated,
            0,
            WordPtr::from_word(&mut result),
            &mut flags,
        )
        .unwrap()
        .unwrap();
        assert_eq!(used, bytes.len());
        assert!(reservation.cursor() >= start && reservation.cursor() <= limit);
        reservation.erts_factory_close();

        let tuple = term_from_bits(result);
        let elems: Vec<_> = (0..5)
            .map(|i| arinsal_term::erl_term::tuple_element(tuple, i).unwrap())
            .collect();
        assert_eq!(elems[0].float_value(), Some(-3.5));
        assert_eq!(elems[1].as_small(), Some(0));
        assert_eq!(elems[2].as_small(), Some(MIN_SMALL));
        assert_eq!(elems[3].as_small(), None);
        let expected_above_max =
            TermBuilder::new(&mut heap).int_from_i128(i128::from(MAX_SMALL) + 1);
        let expected_neg_pow100 = TermBuilder::new(&mut heap).int_from_i128(-(1_i128 << 100));
        assert_eq!(arinsal_term::cmp_exact(elems[3], expected_above_max), 0);
        assert_eq!(arinsal_term::cmp_exact(elems[4], expected_neg_pow100), 0);
        assert_eq!(heap.fragment_count(), 0);
    }

    #[test]
    fn dec_term_writes_external_identities_records_and_refc_bins_via_hp() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        // Tuple of 10 elements covering:
        // 0: NEW_PID_EXT (external), 1: V4_PORT_EXT (external),
        // 2..6: NEWER_REFERENCE_EXT (external with 1, 2, 3, 4, 5 words),
        // 7: NEWER_REFERENCE_EXT (local ordinary),
        // 8: RECORD_EXT (unsorted keys b, a -> values 2, 1),
        // 9: BINARY_EXT (100 bytes -> off-heap refc binary).
        let mut bytes = vec![104, 10];
        let push_atom = |buf: &mut Vec<u8>, s: &str| {
            buf.push(119);
            buf.push(s.len() as u8);
            buf.extend_from_slice(s.as_bytes());
        };
        // 0: NEW_PID_EXT
        bytes.push(88);
        push_atom(&mut bytes, "peer@host");
        bytes.extend_from_slice(&42u32.to_be_bytes());
        bytes.extend_from_slice(&7u32.to_be_bytes());
        bytes.extend_from_slice(&3u32.to_be_bytes());
        // 1: V4_PORT_EXT
        bytes.push(120);
        push_atom(&mut bytes, "peer@host");
        bytes.extend_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());
        bytes.extend_from_slice(&3u32.to_be_bytes());
        // 2..6: NEWER_REFERENCE_EXT with 1..=5 words
        for len in 1u16..=5 {
            bytes.push(90);
            bytes.extend_from_slice(&len.to_be_bytes());
            push_atom(&mut bytes, "peer@host");
            bytes.extend_from_slice(&5u32.to_be_bytes());
            for w in 0..u32::from(len) {
                bytes.extend_from_slice(&(0x100 + w).to_be_bytes());
            }
        }
        // 7: local NEWER_REFERENCE_EXT
        let (this_atom, this_cre) = arinsal_term::this_node();
        let this_name = global_atoms().text(this_atom);
        bytes.push(90);
        bytes.extend_from_slice(&3u16.to_be_bytes());
        push_atom(&mut bytes, this_name);
        bytes.extend_from_slice(&this_cre.to_be_bytes());
        bytes.extend_from_slice(&11u32.to_be_bytes());
        bytes.extend_from_slice(&22u32.to_be_bytes());
        bytes.extend_from_slice(&33u32.to_be_bytes());
        // 8: RECORD_EXT {mod:rec, exported=1, fields=[z, a], values=[9, 4]}
        bytes.push(67);
        bytes.extend_from_slice(&2u32.to_be_bytes());
        bytes.push(1);
        push_atom(&mut bytes, "dec_rec_mod");
        push_atom(&mut bytes, "dec_rec_name");
        push_atom(&mut bytes, "z_field");
        push_atom(&mut bytes, "a_field");
        bytes.extend_from_slice(&[97, 9, 97, 4]);
        // 9: BINARY_EXT (100 bytes -> off-heap refc binary)
        bytes.push(109);
        bytes.extend_from_slice(&100u32.to_be_bytes());
        bytes.extend((0u8..100).map(|i| i.wrapping_mul(3)));

        let mut size = B2tSizeState::default();
        let mut reds = i64::MAX;
        let mut validation = None;
        let words = decoded_size(&bytes, &mut size, &mut reds, &mut validation)
            .unwrap()
            .unwrap();
        let validated = ValidatedBytes::of(validation, &bytes).unwrap();
        let mut heap = ProcessHeap::with_words(words + 32);
        let mut reservation = HeapFactory::proc_prealloc_init(&mut heap, words);
        let start = reservation.cursor();
        let limit = start.wrapping_add(words);
        let mut result = 0_u64;
        let mut flags = DecFlags {
            safe: false,
            internal_nc: false,
            attab: None,
            binp: None,
        };
        let used = dec_term(
            &mut reservation,
            validated,
            0,
            WordPtr::from_word(&mut result),
            &mut flags,
        )
        .unwrap()
        .unwrap();
        assert_eq!(used, bytes.len());
        assert!(reservation.cursor() >= start && reservation.cursor() <= limit);
        reservation.erts_factory_close();
        assert_eq!(heap.fragment_count(), 0);

        let tuple = term_from_bits(result);
        let elems: Vec<_> = (0..10)
            .map(|i| arinsal_term::erl_term::tuple_element(tuple, i).unwrap())
            .collect();
        let peer = global_atoms().intern("peer@host").unwrap();
        assert_eq!(elems[0].classify(), TermKind::Pid);
        assert_eq!(elems[1].classify(), TermKind::Port);
        let expected_pid = TermBuilder::new(&mut heap).external_pid(Node::new(peer, 3), 42, 7);
        let expected_port =
            TermBuilder::new(&mut heap).external_port(Node::new(peer, 3), 0x0102_0304_0506_0708);
        assert_eq!(arinsal_term::cmp_exact(elems[0], expected_pid), 0);
        assert_eq!(arinsal_term::cmp_exact(elems[1], expected_port), 0);
        for len in 1usize..=5 {
            let ids: Vec<u32> = (0..len as u32).map(|w| 0x100 + w).collect();
            let expected_ref = TermBuilder::new(&mut heap).external_ref(Node::new(peer, 5), &ids);
            assert_eq!(arinsal_term::cmp_exact(elems[1 + len], expected_ref), 0);
        }
        let expected_local_ref = TermBuilder::new(&mut heap).local_ref([11, 22, 33]);
        assert_eq!(arinsal_term::cmp_exact(elems[7], expected_local_ref), 0);
        assert_eq!(elems[8].classify(), TermKind::Record);
        let snap = elems[8].record_snapshot().unwrap();
        let z_atom = global_atoms().intern("z_field").unwrap();
        let a_atom = global_atoms().intern("a_field").unwrap();
        assert_eq!(snap.module, global_atoms().intern("dec_rec_mod").unwrap());
        assert_eq!(snap.name, global_atoms().intern("dec_rec_name").unwrap());
        assert!(snap.is_exported);
        assert_eq!(snap.fields, vec![z_atom, a_atom]);
        // `snap.values` is stored in sorted atom-index order; map each original field to its value.
        let (z_val, a_val) = if z_atom.0 < a_atom.0 {
            (snap.values[0], snap.values[1])
        } else {
            (snap.values[1], snap.values[0])
        };
        assert_eq!(z_val.as_small(), Some(9));
        assert_eq!(a_val.as_small(), Some(4));
        let span = arinsal_term::binary_span(elems[9]).unwrap();
        assert_eq!(span.bytes().len(), 100);
        assert_eq!(span.bytes()[17], 17u8.wrapping_mul(3));
    }
}

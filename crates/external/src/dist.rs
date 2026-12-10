//! The distribution encoder: the atom cache map of one signal, the dist header and the
//! encoding of the control message and payload from heap terms.
//!
//! Port of erts/emulator/beam/external.c (erts_init_atom_cache_map, insert_acache_map,
//! get_iix_acache_map, erts_finalize_atom_cache_map, erts_encode_dist_ext_size,
//! erts_encode_dist_ext, erts_encode_ext_dist_header_setup,
//! erts_encode_ext_dist_header_finalize, erts_encode_ext_dist_header_fragment) and the
//! `ErtsAtomCache` of erts/emulator/beam/dist.h, OTP-29.1.1.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicI16, AtomicU16, AtomicU32, AtomicUsize};

use arinsal_term::{Atom, Term, global_atoms};

use crate::raw::Ep;
use crate::{EncodeError, TtbContext, raw};

pub use arinsal_term::ERTS_ATOM_CACHE_SIZE;
/// `ERTS_USE_ATOM_CACHE_SIZE`: the slots `atom2cix` maps to.
const ERTS_USE_ATOM_CACHE_SIZE: u32 = 2039;
/// `ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES`.
const ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES: usize = 255;
/// `ERTS_DIST_FRAGMENT_SIZE`.
pub const ERTS_DIST_FRAGMENT_SIZE: usize = 64 * 1024;

pub const DFLAG_DIST_HDR_ATOM_CACHE: u64 = 0x2000;
pub const DFLAG_FRAGMENTS: u64 = 0x80_0000;

const VERSION_MAGIC: u8 = 131;
const DIST_HEADER: u8 = 68;
const DIST_FRAG_HEADER: u8 = 69;
const DIST_FRAG_CONT: u8 = 70;
const PASS_THROUGH: u8 = 112;
const ERTS_DIST_HDR_LONG_ATOMS_FLG: u8 = 1;

/// `atom2cix`.
fn atom2cix(atom: Atom) -> usize {
    (atom.0 % ERTS_USE_ATOM_CACHE_SIZE) as usize
}

pub use arinsal_term::ErtsAtomCache;

/// `ErtsAtomCacheMap`: the atoms of one signal that go through the connection's atom cache,
/// collected by the size pass and turned into `ATOM_CACHE_REF`s by the encode pass. The size
/// pass inserts through a shared reference, so the fields are relaxed atomics: plain loads and
/// stores as the C ints, and the map stays `Sync` so a parked send keeps its exported copy in
/// the context's magic binary without a lock (dist.c `struct exported_ctx`).
pub struct ErtsAtomCacheMap {
    /// `cache[cix].iix`, -1 when unused.
    iix: Box<[AtomicI16]>,
    /// `cache[cix].atom`.
    atom: Box<[AtomicU32]>,
    /// `cix[iix]`.
    cix: [AtomicU16; ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES],
    /// `sz`.
    sz: AtomicUsize,
    /// `long_atoms`.
    long_atoms: AtomicBool,
    /// `hdr_sz`: set by `erts_finalize_atom_cache_map`.
    hdr_sz: AtomicUsize,
}

impl Default for ErtsAtomCacheMap {
    /// `erts_init_atom_cache_map`.
    fn default() -> Self {
        Self {
            iix: (0..ERTS_ATOM_CACHE_SIZE)
                .map(|_| AtomicI16::new(-1))
                .collect(),
            atom: (0..ERTS_ATOM_CACHE_SIZE)
                .map(|_| AtomicU32::new(0))
                .collect(),
            cix: std::array::from_fn(|_| AtomicU16::new(0)),
            sz: AtomicUsize::new(0),
            long_atoms: AtomicBool::new(false),
            hdr_sz: AtomicUsize::new(0),
        }
    }
}

impl Clone for ErtsAtomCacheMap {
    /// The `sys_memcpy` of the map into an exported context (dist.c
    /// erts_dsend_export_trap_context).
    fn clone(&self) -> Self {
        Self {
            iix: self
                .iix
                .iter()
                .map(|v| AtomicI16::new(v.load(Relaxed)))
                .collect(),
            atom: self
                .atom
                .iter()
                .map(|v| AtomicU32::new(v.load(Relaxed)))
                .collect(),
            cix: std::array::from_fn(|i| AtomicU16::new(self.cix[i].load(Relaxed))),
            sz: AtomicUsize::new(self.sz.load(Relaxed)),
            long_atoms: AtomicBool::new(self.long_atoms.load(Relaxed)),
            hdr_sz: AtomicUsize::new(self.hdr_sz.load(Relaxed)),
        }
    }
}

impl std::fmt::Debug for ErtsAtomCacheMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErtsAtomCacheMap")
            .field("sz", &self.sz.load(Relaxed))
            .finish()
    }
}

impl ErtsAtomCacheMap {
    /// `erts_reset_atom_cache_map`.
    pub fn reset(&self) {
        self.long_atoms.store(false, Relaxed);
        for i in 0..self.sz.load(Relaxed) {
            self.iix[self.cix[i].load(Relaxed) as usize].store(-1, Relaxed);
        }
        self.sz.store(0, Relaxed);
    }

    /// `insert_acache_map`.
    pub(crate) fn insert(&self, atom: Atom) {
        let sz = self.sz.load(Relaxed);
        if sz < ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES {
            let ix = atom2cix(atom);
            if self.iix[ix].load(Relaxed) < 0 {
                self.iix[ix].store(sz as i16, Relaxed);
                self.cix[sz].store(ix as u16, Relaxed);
                self.sz.store(sz + 1, Relaxed);
                self.atom[ix].store(atom.0, Relaxed);
            }
        }
    }

    /// `get_iix_acache_map`.
    pub(crate) fn get_iix(&self, atom: Atom) -> Option<u8> {
        let ix = atom2cix(atom);
        let iix = self.iix[ix].load(Relaxed);
        (iix >= 0 && self.atom[ix].load(Relaxed) == atom.0).then_some(iix as u8)
    }

    /// `erts_finalize_atom_cache_map`: whether any atom needs a 2-byte length, and
    /// `hdr_sz`, the room the header needs when every atom is a new cache entry.
    pub fn finalize(&self) {
        let table = global_atoms();
        let sz = self.sz.load(Relaxed);
        let mut long_atoms = false;
        let mut hdr_sz = 0;
        // Make sure cache update instructions fit.
        let min_sz = (2 + 4) * sz;
        for i in 0..sz {
            let atom = Atom(self.atom[self.cix[i].load(Relaxed) as usize].load(Relaxed));
            let len = table.text(atom).map_or(0, str::len);
            if len > 255 {
                long_atoms = true;
            }
            // Enough for a new atom cache value.
            hdr_sz += 1 + 1 + len;
        }
        if long_atoms {
            // 2 bytes per atom for the length.
            hdr_sz += sz;
        }
        hdr_sz += erts_dist_hdr_atom_cache_flag_bytes(sz);
        self.long_atoms.store(long_atoms, Relaxed);
        self.hdr_sz.store(hdr_sz.max(min_sz), Relaxed);
    }
}

/// `ERTS_DIST_HDR_ATOM_CACHE_FLAG_BYTES`.
fn erts_dist_hdr_atom_cache_flag_bytes(no_atoms: usize) -> usize {
    no_atoms / 2 + 1
}

/// `ErtsExtSzRes`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErtsExtSzRes {
    /// `ERTS_EXT_SZ_OK`.
    Ok,
    /// `ERTS_EXT_SZ_YIELD`.
    Yield,
    /// `ERTS_EXT_SZ_SYSTEM_LIMIT`.
    SystemLimit,
}

/// `TTBSizeContext` of a dist encode: what the size pass keeps across the terms of one
/// signal (`vlen`, `fragment_size`, `extra_size`) and the saved walk of the current term
/// (`wstack`, here the term's size context).
// Port of erts/emulator/beam/dist.h (TTBSizeContext, ERTS_INIT_TTBSizeContext), OTP-29.1.1.
pub struct TtbDistSizeContext {
    dflags: u64,
    fragment_size: usize,
    /// `last_result`, `extra_size` and `vlen`, which the walk updates for referenced binaries.
    iov: TtbIovSize,
    /// `wstack.wstart != NULL`: the walk of the term being sized.
    walk: Option<Box<TtbContext>>,
}

impl TtbDistSizeContext {
    /// `ERTS_INIT_TTBSizeContext`.
    pub fn new(dflags: u64) -> Self {
        Self {
            dflags,
            fragment_size: usize::MAX,
            iov: TtbIovSize {
                last_result: 0,
                extra_size: 0,
                vlen: -1,
            },
            walk: None,
        }
    }
}

/// The I/O vector part of a dist `TTBSizeContext`: binaries the encode will reference
/// instead of copying count in `extra_size` (they are not in the signal's buffer) and in
/// `vlen`. `last_result` is the size where the previous referenced binary ended; here it is
/// relative to the walk of the current term.
// Port of erts/emulator/beam/dist.h (TTBSizeContext: last_result, extra_size, vlen),
// OTP-29.1.1.
pub(crate) struct TtbIovSize {
    pub(crate) last_result: usize,
    pub(crate) extra_size: usize,
    pub(crate) vlen: isize,
}

/// `erts_encode_dist_ext_size`: the budgeted size pass of one term of a signal, which also
/// enters the term's atoms in the atom cache map. `szp` accumulates the data size of the
/// signal's terms; on `Ok`, `fragmentsp` and `vlenp` give the fragments and I/O vector
/// length the signal needs.
// Port of erts/emulator/beam/external.c (erts_encode_dist_ext_size), OTP-29.1.1.
pub fn erts_encode_dist_ext_size(
    term: Term,
    acmp: Option<&ErtsAtomCacheMap>,
    ctx: &mut TtbDistSizeContext,
    szp: &mut usize,
    redsp: &mut i64,
    vlenp: &mut isize,
    fragmentsp: &mut usize,
) -> ErtsExtSzRes {
    let mut sz = *szp;
    if ctx.walk.is_none() {
        // First call for this term; `ctx` holds what the previous terms of the signal need.
        if ctx.iov.vlen < 0 {
            // First term as well.
            ctx.iov.vlen = 0;
            if ctx.dflags & DFLAG_FRAGMENTS != 0 {
                ctx.fragment_size = ERTS_DIST_FRAGMENT_SIZE;
            }
        }
        if ctx.dflags & (DFLAG_DIST_HDR_ATOM_CACHE | DFLAG_FRAGMENTS) == 0 {
            sz += 1; // VERSION_MAGIC
        }
        ctx.walk = Some(Box::new(TtbContext::start(
            term,
            crate::TERM_TO_BINARY_DFLAGS,
            0,
        )));
        ctx.iov.last_result = 0;
    }
    let walk = ctx.walk.as_mut().expect("size walk started above");
    // encode_size_struct_int handles at least one object per call (`--r <= 0`).
    let budget = (*redsp).max(1) as usize;
    let (done, consumed) = match walk.step_size_acmp(acmp, Some(&mut ctx.iov), budget) {
        Ok(step) => step,
        Err(_) => {
            ctx.walk = None;
            return ErtsExtSzRes::SystemLimit;
        }
    };
    *redsp -= consumed as i64;
    if !done {
        return ErtsExtSzRes::Yield;
    }
    let output = walk.output_size().expect("size pass done");
    // The walk counts the VERSION_MAGIC of a term_to_binary; the dist encode counted its own.
    sz += output - 1;
    ctx.walk = None;
    // Each fragment uses one element for the driver header, one for the fragment header
    // and (at least) one for data.
    let total_size = sz + ctx.iov.extra_size;
    let fragments = (total_size.max(1) - 1) / ctx.fragment_size + 1;
    *szp = sz;
    *fragmentsp = fragments;
    *vlenp = ctx.iov.vlen + 3 * fragments as isize;
    ErtsExtSzRes::Ok
}

/// Byte sizes of the records `alloc_dist_obufs` places in front of the data of a signal's
/// driver Binary (64-bit layout of the C structs).
// Port of erts/emulator/beam/erl_node_tables.h (ErtsDistOutputBuf), erl_driver.h (SysIOVec,
// ErlIOVec, ErlDrvBinary *), OTP-29.1.1.
use raw::{BINV_SZ, OBUF_BIN, OBUF_EIOV, OBUF_IGNORE_BUSY, OBUF_SZ, SYSIOVEC_SZ};
pub use raw::{ErtsDistOutputBufs, ErtsDistOutputQueue};
const ERLIOVEC_PTR_SZ: usize = 8; // ErlIOVec *
const ERLIOVEC_SZ: usize = 32; // ErlIOVec: vsize, size, iov, binv

/// `erts_ttb_iov_size(use_termv, vlen, fragments)`.
// Port of erts/emulator/beam/external.c (erts_ttb_iov_size), OTP-29.1.1.
pub(crate) fn erts_ttb_iov_size(use_termv: bool, vlen: usize, fragments: usize) -> usize {
    debug_assert!(vlen > 0 && fragments > 0);
    let termv = if use_termv { raw::TERMV_SZ * vlen } else { 0 };
    SYSIOVEC_SZ * vlen
        + BINV_SZ * vlen
        + termv
        + ERLIOVEC_PTR_SZ * fragments
        + ERLIOVEC_SZ * fragments
}

/// Field offsets inside an `ErlIOVec` record.
pub(crate) const EIOV_VSIZE: usize = 0;
const EIOV_SIZE: usize = 8;
pub(crate) const EIOV_IOV: usize = 16;
pub(crate) const EIOV_BINV: usize = 24;

/// `TTBEncodeContext` of a dist encode. The I/O vector (`iov`, `binv`) and the fragments'
/// `ErlIOVec`s are records in the signal's driver Binary in front of the data
/// (`erts_ttb_iov_init` on the memory `alloc_dist_obufs` allocated); the context keeps
/// their offsets and the address of the data.
// Port of erts/emulator/beam/dist.h (TTBEncodeContext, ERTS_INIT_TTBEncodeContext,
// erts_ttb_iov_init), OTP-29.1.1.
pub struct TtbDistEncodeContext {
    /// `wstack.wstart != NULL`: the walk of the term being encoded.
    walk: Option<Box<TtbContext>>,
    /// `cptr`: the start of the bytes not yet stored in the I/O vector (a data offset).
    cptr: usize,
    /// `vlen`: I/O vector elements used so far.
    vlen: usize,
    /// `frag_ix`, -1 before the first fragment.
    frag_ix: isize,
    fragment_size: usize,
    /// `debug_vlen`: the elements the arrays have room for (the size pass's `vlen`).
    debug_vlen: usize,
    /// `ctx->iov`, `ctx->binv`, `ctx->fragment_eiovs`: payload offsets of the arrays.
    iov: usize,
    binv: usize,
    fragment_eiovs: usize,
    /// The address of the first data byte (data offsets are relative to it).
    data_base: usize,
    /// `payload_ixp` of a pending-connection encode.
    payload_ixp: Option<usize>,
}

/// The I/O vector records of a dist encode as the encoder reaches them: the context and the
/// part of the Binary in front of the data (`meta`).
pub(crate) struct DistIovSink<'a> {
    pub(crate) ctx: &'a mut TtbDistEncodeContext,
    pub(crate) meta: raw::ObufMeta<'a>,
}

impl DistIovSink<'_> {
    /// `store_in_vec` at the encoder's position `ep`, with the referenced bitstring term.
    pub(crate) fn store_in_vec(
        &mut self,
        ep: usize,
        refc_binary: Option<(arinsal_alloc::raw::OwnedBinaryRef, Term, usize, usize)>,
    ) {
        self.ctx.store_in_vec(&mut self.meta, ep, refc_binary);
    }

    /// The bytes of a fun from its size field `size_p` up to `ep`, whose referenced binaries
    /// are only in the I/O vector.
    // Port of erts/emulator/beam/external.c (enc_term_int, ENC_PATCH_FUN_SIZE, and
    // calc_iovec_fun_size), OTP-29.1.1.
    pub(crate) fn fun_size(&self, base: Ep, ep: Ep, size_p: Ep) -> usize {
        let ep = ep.offset_from(base);
        let size_p = size_p.offset_from(base);
        if size_p >= self.ctx.cptr {
            // Still in the same iovec buffer as the start of the fun.
            return ep - size_p;
        }
        let size_p = self.ctx.data_base + size_p;
        let mut fun_size = ep - self.ctx.cptr;
        for ix in (0..self.ctx.vlen).rev() {
            let iov_base = self.meta.word(self.ctx.iov + SYSIOVEC_SZ * ix);
            let iov_len = self.meta.iov_len(ix);
            if (iov_base..iov_base + iov_len).contains(&size_p) {
                return fun_size + iov_base + iov_len - size_p;
            }
            fun_size += iov_len;
        }
        unreachable!("the fun's size field lies in the I/O vector")
    }
}

impl TtbDistEncodeContext {
    /// `ERTS_INIT_TTBEncodeContext` + `erts_ttb_iov_init` at payload offset `ptr`.
    pub(crate) fn new(
        ptr: usize,
        use_termv: bool,
        vlen: usize,
        fragment_size: usize,
        data_base: usize,
    ) -> Self {
        let iov = ptr;
        let binv = iov + SYSIOVEC_SZ * vlen;
        let termv = if use_termv { raw::TERMV_SZ * vlen } else { 0 };
        // `sizeof(ErlIOVec *) * fragments` of erts_ttb_iov_size stays unused here, as in erts.
        let fragment_eiovs = binv + BINV_SZ * vlen + termv;
        Self {
            walk: None,
            cptr: 0,
            vlen: 0,
            frag_ix: -1,
            fragment_size,
            debug_vlen: vlen,
            iov,
            binv,
            fragment_eiovs,
            data_base,
            payload_ixp: None,
        }
    }

    /// `store_in_vec`: the bytes of the signal's buffer from `cptr` up to `ep`, then the
    /// referenced binary `refc_binary` (`len` bytes at `offset`), go into the fragments' I/O
    /// vectors.
    // Port of erts/emulator/beam/external.c (store_in_vec), OTP-29.1.1.
    pub(crate) fn store_in_vec(
        &mut self,
        meta: &mut raw::ObufMeta<'_>,
        ep: usize,
        refc_binary: Option<(arinsal_alloc::raw::OwnedBinaryRef, Term, usize, usize)>,
    ) {
        let cp = self.cptr;
        if cp != ep {
            // Save data in the common binary.
            self.store_in_vec_aux(meta, None, self.data_base + cp, ep - cp);
            self.cptr = ep;
        }
        if let Some((bin, term, base, len)) = refc_binary {
            // Save the off-heap binary.
            self.store_in_vec_aux(meta, Some((&bin, term)), base, len);
        }
    }

    /// `ctx->vlen`.
    pub(crate) fn vlen(&self) -> usize {
        self.vlen
    }

    /// `ctx->frag_ix + 1`.
    pub(crate) fn fragments(&self) -> usize {
        (self.frag_ix + 1) as usize
    }

    /// `store_in_vec_aux`: `len` bytes at address `ptr` of `bin` (`None`: the signal's
    /// buffer) go into the current fragment, a new fragment starting whenever one reaches
    /// `fragment_size`; each element is at most `MAX_SYSIOVEC_IOVLEN` long and holds its own
    /// reference to its binary (`erts_refc_inc`). The references to the signal's own buffer
    /// are taken in `FIN`, when the buffer is complete (their `binv` slot is null until
    /// then).
    // Port of erts/emulator/beam/external.c (store_in_vec_aux), OTP-29.1.1.
    fn store_in_vec_aux(
        &mut self,
        meta: &mut raw::ObufMeta<'_>,
        bin: Option<(&arinsal_alloc::raw::OwnedBinaryRef, Term)>,
        mut ptr: usize,
        mut len: usize,
    ) {
        let mut iov_len;
        if self.frag_ix >= 0 {
            let feiovp = self.fragment_eiovs + ERLIOVEC_SZ * self.frag_ix as usize;
            let size = meta.word(feiovp + EIOV_SIZE);
            debug_assert!(0 < size && size <= self.fragment_size);
            if size != self.fragment_size {
                // Current fragment not full yet.
                iov_len = (self.fragment_size - size).min(len);
                self.store_iov_data(meta, bin, &mut ptr, &mut len, iov_len);
            }
        }
        while len != 0 {
            // Start a new fragment.
            self.frag_ix += 1;
            let feiovp = self.fragment_eiovs + ERLIOVEC_SZ * self.frag_ix as usize;
            meta.set_word(feiovp + EIOV_VSIZE, 2);
            meta.set_word(feiovp + EIOV_SIZE, 0);
            meta.set_word(feiovp + EIOV_IOV, self.iov + SYSIOVEC_SZ * self.vlen);
            meta.set_word(feiovp + EIOV_BINV, self.binv + BINV_SZ * self.vlen);
            // Entries for the driver header and the dist header.
            for _ in 0..2 {
                debug_assert!(self.vlen < self.debug_vlen);
                meta.set_own(self.vlen, 0, 0);
                self.vlen += 1;
            }
            iov_len = len.min(self.fragment_size);
            self.store_iov_data(meta, bin, &mut ptr, &mut len, iov_len);
        }
    }

    fn store_iov_data(
        &mut self,
        meta: &mut raw::ObufMeta<'_>,
        bin: Option<(&arinsal_alloc::raw::OwnedBinaryRef, Term)>,
        ptr: &mut usize,
        len: &mut usize,
        mut iov_len: usize,
    ) {
        let feiovp = self.fragment_eiovs + ERLIOVEC_SZ * self.frag_ix as usize;
        loop {
            let iov_len_left = iov_len.saturating_sub(crate::MAX_SYSIOVEC_IOVLEN);
            iov_len -= iov_len_left;
            debug_assert!(self.vlen < self.debug_vlen);
            match bin {
                None => meta.set_own(self.vlen, *ptr, iov_len),
                // The slot keeps the count (released by free_dist_obuf).
                Some((bin, term)) => meta.set_ref(self.vlen, bin, term, *ptr, iov_len),
            }
            let vsize = meta.word(feiovp + EIOV_VSIZE);
            meta.set_word(feiovp + EIOV_VSIZE, vsize + 1);
            let size = meta.word(feiovp + EIOV_SIZE);
            meta.set_word(feiovp + EIOV_SIZE, size + iov_len);
            self.vlen += 1;
            *ptr += iov_len;
            *len -= iov_len;
            iov_len = iov_len_left;
            if iov_len == 0 {
                break;
            }
        }
    }
}

/// `erts_encode_dist_ext`: the budgeted encode of one term of a signal into `buf` at
/// `*ext`, stored in the fragments' I/O vectors when done. Returns whether the term is
/// done; `fragmentsp` gets the fragments used so far.
// Port of erts/emulator/beam/external.c (erts_encode_dist_ext), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub fn erts_encode_dist_ext(
    term: Term,
    obufs: &mut ErtsDistObufs,
    ext: &mut usize,
    flags: u64,
    acmp: Option<&ErtsAtomCacheMap>,
    ctx: &mut TtbDistEncodeContext,
    fragmentsp: &mut usize,
    reds: &mut i64,
) -> Result<bool, EncodeError> {
    let (mut meta, buf) = obufs.block.split();
    let meta = &mut meta;
    if ctx.walk.is_none() {
        ctx.cptr = *ext;
        if flags & (DFLAG_DIST_HDR_ATOM_CACHE | DFLAG_PENDING_CONNECT | DFLAG_FRAGMENTS) == 0 {
            buf[*ext] = VERSION_MAGIC;
            *ext += 1;
        }
        if flags & DFLAG_PENDING_CONNECT != 0 {
            let payload_ix = ctx.vlen;
            if payload_ix != 0 {
                // We potentially need a version magic on the payload: the byte stays out of
                // the I/O vector until transcode_dist_obuf prepends it.
                *ext += 1;
                ctx.cptr = *ext;
                let at = ctx.payload_ixp.expect("pending header set up");
                buf[at..at + 4].copy_from_slice(&(payload_ix as u32).to_be_bytes());
            }
        }
        let mut walk = Box::new(TtbContext::start(term, crate::TERM_TO_BINARY_DFLAGS, 0));
        // The size pass ran in erts_encode_dist_ext_size.
        walk.size.done = true;
        // `use_iov = !!ctx->iov`: a dist encode has an I/O vector, so a large byte-aligned
        // binary is not a budgeted ENC_BIN_COPY (`copy_payload == 0`). erts references the
        // binary in the I/O vector; here its bytes go into the buffer at once.
        walk.iovec = true;
        ctx.walk = Some(walk);
    }
    let mut walk = ctx.walk.take().expect("encode walk started above");
    let base = Ep::new(buf, 0);
    let dflags = walk.dflags;
    let (encode, cold) = (&mut walk.encode, &mut walk.cold);
    let mut iov = DistIovSink {
        ctx: &mut *ctx,
        meta: meta.reborrow(),
    };
    let pass = crate::enc_term_int(
        Some(encode),
        acmp,
        None,
        base,
        base.add(*ext),
        dflags,
        Some(&mut iov),
        None,
        cold,
        (*reds).max(1),
    )?;
    let done = pass.done;
    *ext = pass.ep.offset_from(base);
    if *ext > buf.len() {
        return Err(EncodeError::SystemLimit);
    }
    *reds = if done { pass.reds } else { 0 };
    if done {
        ctx.store_in_vec(meta, *ext, None);
    } else {
        ctx.walk = Some(walk);
    }
    *fragmentsp = if done {
        (ctx.frag_ix + 1) as usize
    } else {
        ctx.frag_ix.max(0) as usize
    };
    Ok(done)
}

/// `erts_encode_ext_dist_header_size`.
// Port of erts/emulator/beam/external.c (erts_encode_ext_dist_header_size), OTP-29.1.1.
pub fn erts_encode_ext_dist_header_size(
    dflags: u64,
    acmp: Option<&ErtsAtomCacheMap>,
    fragments: usize,
) -> usize {
    if dflags & DFLAG_PENDING_CONNECT != 0 {
        // HOPEFUL_DATA + hopeful flags + hopeful ix + payload ix.
        HOPEFUL_HDR_SZ
    } else if acmp.is_none() && dflags & DFLAG_FRAGMENTS == 0 {
        1 // PASS_THROUGH
    } else {
        // VERSION_MAGIC, DIST_HEADER, dist header flags, number of internal cache entries.
        let mut fix_sz = 1 + 1 + 1 + 1;
        if fragments > 1 {
            fix_sz += 8 + 8; // sequence id, number of fragments
        }
        if let Some(acmp) = acmp {
            fix_sz += acmp.hdr_sz.load(Relaxed);
        }
        fix_sz
    }
}

/// `erts_encode_ext_dist_header_setup`: the internal dist header, written backwards just
/// before the control message at `ctl_ext`; returns where it starts. With an atom cache the
/// cache update instructions are internal (`cix`, atom index) and are rewritten for the wire
/// by [`erts_encode_ext_dist_header_finalize`] against the connection's cache.
// Port of erts/emulator/beam/external.c (erts_encode_ext_dist_header_setup), OTP-29.1.1.
pub fn erts_encode_ext_dist_header_setup(
    dflags: u64,
    obufs: &mut ErtsDistObufs,
    ctl_ext: usize,
    acmp: Option<&ErtsAtomCacheMap>,
    fragments: usize,
    from: u64,
    ec: &mut TtbDistEncodeContext,
) -> usize {
    let (_, buf) = obufs.block.split();
    let mut ep = ctl_ext;
    if dflags & DFLAG_PENDING_CONNECT != 0 {
        ep -= 4;
        ec.payload_ixp = Some(ep);
        buf[ep..ep + 4].copy_from_slice(&0u32.to_be_bytes());
        ep -= 4;
        buf[ep..ep + 4].copy_from_slice(&ERTS_NO_HIX.to_be_bytes());
        ep -= 8;
        // The hopeful flags: no hopeful encodings are recorded.
        buf[ep..ep + 8].copy_from_slice(&0u64.to_be_bytes());
        ep -= 1;
        buf[ep] = HOPEFUL_DATA;
        return ep;
    }
    if acmp.is_none() && dflags & DFLAG_FRAGMENTS == 0 {
        ep -= 1;
        buf[ep] = PASS_THROUGH;
        return ep;
    }
    let dist_hdr_flags = if acmp.is_some_and(|acmp| acmp.long_atoms.load(Relaxed)) {
        ERTS_DIST_HDR_LONG_ATOMS_FLG
    } else {
        0
    };
    match acmp {
        Some(acmp) => {
            for i in (0..acmp.sz.load(Relaxed)).rev() {
                let cix = acmp.cix[i].load(Relaxed);
                let aval = acmp.atom[cix as usize].load(Relaxed);
                ep -= 4;
                buf[ep..ep + 4].copy_from_slice(&aval.to_be_bytes());
                ep -= 2;
                buf[ep..ep + 2].copy_from_slice(&cix.to_be_bytes());
            }
            ep -= 1;
            buf[ep] = acmp.sz.load(Relaxed) as u8;
        }
        None => {
            // A dist header without an atom cache: 0 in the atom cache size slot.
            ep -= 1;
            buf[ep] = 0;
        }
    }
    ep -= 1;
    buf[ep] = dist_hdr_flags;
    if fragments > 1 {
        ep -= 8;
        buf[ep..ep + 8].copy_from_slice(&(fragments as u64).to_be_bytes());
        ep -= 8;
        buf[ep..ep + 8].copy_from_slice(&from.to_be_bytes());
        ep -= 1;
        buf[ep] = DIST_FRAG_HEADER;
    } else {
        ep -= 1;
        buf[ep] = DIST_HEADER;
    }
    ep -= 1;
    buf[ep] = VERSION_MAGIC;
    ep
}

/// `erts_encode_ext_dist_header_fragment`: the header of a continuation fragment at `*hdrp`.
// Port of erts/emulator/beam/external.c (erts_encode_ext_dist_header_fragment), OTP-29.1.1.
fn erts_encode_ext_dist_header_fragment(
    buf: &mut [u8],
    hdrp: &mut usize,
    fragment: u64,
    from: u64,
) -> usize {
    let start = *hdrp;
    buf[start] = VERSION_MAGIC;
    buf[start + 1] = DIST_FRAG_CONT;
    buf[start + 2..start + 10].copy_from_slice(&from.to_be_bytes());
    buf[start + 10..start + 18].copy_from_slice(&fragment.to_be_bytes());
    *hdrp = start + ERTS_DIST_FRAGMENT_HEADER_SIZE;
    start
}

/// `ERTS_DIST_FRAGMENT_HEADER_SIZE`: magic, header, sequence id, fragment id.
pub const ERTS_DIST_FRAGMENT_HEADER_SIZE: usize = 1 + 1 + 8 + 8;

/// `HOPEFUL_DATA` (external.h): the first byte of a signal encoded toward a pending connection.
const HOPEFUL_DATA: u8 = b'H';
/// `ERTS_NO_HIX` (external.h).
const ERTS_NO_HIX: u32 = u32::MAX;
/// `1 + 8 + 4 + 4`: HOPEFUL_DATA, hopeful flags, hopeful ix, payload ix
/// (erts_encode_ext_dist_header_size with `DFLAG_PENDING_CONNECT`).
const HOPEFUL_HDR_SZ: usize = 1 + 8 + 4 + 4;

/// `DFLAG_PENDING_CONNECT` (dist.h): internal flag of a signal encoded before the connection is
/// set up.
pub const DFLAG_PENDING_CONNECT: u64 = 0x20_0000;
const DFLAG_DIST_MONITOR: u64 = 0x08;
const DFLAG_DIST_MONITOR_NAME: u64 = 0x20;
const DFLAG_SEND_SENDER: u64 = 0x8_0000;
const DFLAG_EXIT_PAYLOAD: u64 = 0x40_0000;
const DFLAG_SPAWN: u64 = 1 << 32;
const DFLAG_ALIAS: u64 = 0x8 << 32;
const DFLAG_ALTACT_SIG: u64 = 0x20 << 32;
const DFLAG_NATIVE_RECORDS: u64 = 0x40 << 32;
/// `DFLAG_DIST_HOPEFULLY` (dist.h): the optimistic flags a signal toward a pending connection
/// is encoded with; `transcode_dist_obuf` repairs the signal when the peer lacks them.
pub const DFLAG_DIST_HOPEFULLY: u64 = DFLAG_DIST_MONITOR
    | DFLAG_DIST_MONITOR_NAME
    | DFLAG_SPAWN
    | DFLAG_ALTACT_SIG
    | DFLAG_ALIAS
    | DFLAG_NATIVE_RECORDS;

const SMALL_INTEGER_EXT: u8 = 97;
const SMALL_TUPLE_EXT: u8 = 104;
const LARGE_TUPLE_EXT: u8 = 105;
const NEW_PID_EXT: u8 = 88;
const ATOM_UTF8_EXT: u8 = 118;
const SMALL_ATOM_UTF8_EXT: u8 = 119;

const DOP_SEND: u8 = 2;
const DOP_REG_SEND: u8 = 6;
const DOP_EXIT2: u8 = 8;
const DOP_SEND_TT: u8 = 12;
const DOP_REG_SEND_TT: u8 = 16;
const DOP_EXIT2_TT: u8 = 18;
const DOP_MONITOR_P: u8 = 19;
const DOP_DEMONITOR_P: u8 = 20;
const DOP_MONITOR_P_EXIT: u8 = 21;
const DOP_SEND_SENDER: u8 = 22;
const DOP_SEND_SENDER_TT: u8 = 23;
const DOP_PAYLOAD_EXIT2: u8 = 26;
const DOP_PAYLOAD_EXIT2_TT: u8 = 27;
const DOP_SPAWN_REQUEST: u8 = 29;
const DOP_SPAWN_REQUEST_TT: u8 = 30;
const DOP_ALIAS_SEND: u8 = 33;
const DOP_ALIAS_SEND_TT: u8 = 34;
const DOP_ALTACT_SIG_SEND: u8 = 37;

const ERTS_DOP_ALTACT_SIG_FLG_TOKEN: u8 = 1 << 1;
const ERTS_DOP_ALTACT_SIG_FLG_ALIAS: u8 = 1 << 2;
const ERTS_DOP_ALTACT_SIG_FLG_NAME: u8 = 1 << 3;
const ERTS_DOP_ALTACT_SIG_FLG_EXIT: u8 = 1 << 4;

pub use raw::DistIov;

/// `ErtsDistOutputBuf`: one fragment of an encoded signal in a distribution output queue.
/// The buffer record, its `ErlIOVec` and the `iov`/`binv` arrays are in the signal's driver
/// Binary (`alloc_dist_obufs`), which every fragment holds one reference to (`obuf->bin`);
/// this handle owns the buffer after it is unlinked. `eiov->iov[0]` is reserved for the
/// driver, `iov[1]` is the dist header and `iov[2..vsize]` the data; every element with a
/// `binv` slot holds a reference to its Binary.
// Port of erts/emulator/beam/erl_node_tables.h (ErtsDistOutputBuf), OTP-29.1.1.
pub struct ErtsDistOutputBuf {
    bin: raw::ObufBin,
}

impl std::fmt::Debug for ErtsDistOutputBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErtsDistOutputBuf")
            .field("size", &self.size())
            .finish()
    }
}

impl ErtsDistOutputBuf {
    pub(crate) fn new(bin: raw::ObufBin) -> Self {
        Self { bin }
    }

    fn record(&self, at: usize) -> usize {
        self.bin.word(at)
    }

    fn set_record(&mut self, at: usize, value: usize) {
        self.bin.set_word(at, value);
    }

    /// `obuf->eiov`: the address of the buffer's `ErlIOVec`.
    fn eiov(&self) -> usize {
        self.bin.eiov()
    }

    fn vsize(&self) -> usize {
        self.record(self.eiov() + EIOV_VSIZE)
    }

    /// The bytes of `eiov->iov[ix]`.
    fn iov(&self, ix: usize) -> &[u8] {
        self.bin.iov_bytes(ix)
    }

    /// `eiov->iov[ix]` with the reference `binv[ix]` holds, taken out of the slot.
    fn take_binv(&mut self, ix: usize) -> Option<DistIov> {
        self.bin.take_ref(ix)
    }

    /// The signal dropped by `transcode_dist_obuf`: the `binv` references of `iov[1..]`
    /// released, the buffer a tick (`vsize = 1`, `size = 0`).
    fn free_to_tick(&mut self) {
        for ix in 1..self.vsize() {
            drop(self.take_binv(ix));
        }
        let eiov = self.eiov();
        self.set_record(eiov + EIOV_VSIZE, 1);
        self.set_record(eiov + EIOV_SIZE, 0);
    }

    /// The bytes this buffer puts on the wire (`eiov->size`).
    pub fn size(&self) -> usize {
        self.record(self.eiov() + EIOV_SIZE)
    }

    /// `size_obuf`: what the buffer counts for in the queue sizes of its entry, the buffer
    /// record, its `ErlIOVec` and its `iov`/`binv` arrays included.
    // Port of erts/emulator/beam/dist.c (size_obuf), OTP-29.1.1.
    pub fn size_obuf(&self) -> usize {
        // sizeof(ErtsDistOutputBuf) + sizeof(ErlIOVec), then per element sizeof(SysIOVec)
        // and sizeof(ErlDrvBinary*), on a 64-bit build.
        OBUF_SZ + ERLIOVEC_SZ + self.size() + (SYSIOVEC_SZ + BINV_SZ) * self.vsize()
    }

    /// `obuf->ignore_busy`.
    pub fn ignore_busy(&self) -> bool {
        self.bin.ignore_busy()
    }

    /// The I/O vector the buffer is output as (`eiov->iov[1..vsize]`): the header, then the
    /// data. An empty vector is a tick (a signal transcoded away).
    pub fn iovec(&self) -> Vec<&[u8]> {
        (1..self.vsize())
            .map(|ix| self.iov(ix))
            .filter(|part| !part.is_empty())
            .collect()
    }

    /// The port callback borrows the I/O vector and its `binv` references until it returns.
    // Port of erts/emulator/beam/dist.c (dist_port_commandv), OTP-29.1.1.
    pub fn iov_with_binaries(&self) -> impl Iterator<Item = (&[u8], *const u64)> {
        (1..self.vsize()).filter_map(|ix| {
            let bytes = self.iov(ix);
            (!bytes.is_empty()).then(|| (bytes, self.bin.iov_binary(ix)))
        })
    }

    /// Transfers `binv` references to the process controller's returned I/O vector.
    // Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_1), OTP-29.1.1.
    pub fn take_iov(&mut self) -> Vec<DistIov> {
        let mut iov = Vec::with_capacity(self.vsize());
        for ix in 1..self.vsize() {
            if let Some(entry) = self.take_binv(ix)
                && entry.len != 0
            {
                iov.push(entry);
            }
        }
        iov
    }

    /// The bytes of [`Self::iovec`] in one buffer.
    pub fn to_vec(&self) -> Vec<u8> {
        self.iovec().concat()
    }

    /// The data elements (`iov[2..vsize]`): the Binary each references (header address),
    /// the payload offset in it and the length.
    #[cfg(test)]
    fn data_elements(&self) -> Vec<(usize, std::ops::Range<usize>)> {
        (2..self.vsize())
            .map(|ix| self.bin.slot_parts(ix))
            .collect()
    }
}

impl Drop for ErtsDistOutputBuf {
    /// `free_dist_obuf(obuf, !0)`: the `binv` references, then `erts_bin_release(obuf->bin)`.
    // Port of erts/emulator/beam/dist.c (free_dist_obuf), OTP-29.1.1.
    fn drop(&mut self) {
        for ix in 0..self.vsize() {
            drop(self.take_binv(ix));
        }
        self.bin.release();
    }
}

/// Exclusive access to a linked buffer while its queue retains ownership of the node.
// Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_1, erts_dist_command), OTP-29.1.1.
pub struct ErtsDistOutputBufMut<'a> {
    buf: std::mem::ManuallyDrop<ErtsDistOutputBuf>,
    queue: std::marker::PhantomData<&'a mut ErtsDistOutputQueue>,
}

impl<'a> ErtsDistOutputBufMut<'a> {
    pub(crate) fn new(buf: ErtsDistOutputBuf, _queue: &'a mut ErtsDistOutputQueue) -> Self {
        Self {
            buf: std::mem::ManuallyDrop::new(buf),
            queue: std::marker::PhantomData,
        }
    }

    /// Finalizes a queued buffer without transferring its ownership.
    // Port of erts/emulator/beam/external.c (erts_encode_ext_dist_header_finalize), OTP-29.1.1.
    pub fn finalize(
        &mut self,
        cache: Option<&mut ErtsAtomCache>,
        dflags: u64,
        reds: &mut i64,
    ) -> DistHeaderFinalize {
        erts_encode_ext_dist_header_finalize(&mut self.buf, cache, dflags, reds)
    }
}

impl std::ops::Deref for ErtsDistOutputBufMut<'_> {
    type Target = ErtsDistOutputBuf;

    fn deref(&self) -> &Self::Target {
        &self.buf
    }
}

/// What `erts_encode_ext_dist_header_finalize` left for its caller.
#[derive(Debug, Eq, PartialEq)]
pub enum DistHeaderFinalize {
    /// The buffer is ready for output; an empty buffer is a tick.
    Done,
    /// A `DOP_SPAWN_REQUEST[_TT]` toward a peer without `DFLAG_SPAWN` was turned into a tick;
    /// the caller decodes this control message (`transcode_decode_ctl_msg`) and answers the
    /// spawning process with `notsup` (`erts_proc_sig_send_dist_spawn_reply`).
    SpawnNotSupported(Vec<u8>),
}

/// Finalize an output buffer for the connection when it is taken for output: a signal
/// encoded toward a pending connection is transcoded for the connection's `dflags`; the
/// internal atom cache instructions of a dist header are rewritten in place as the wire
/// header (`iov[1]` grows backwards into the room the encode reserved), updating the
/// connection's output atom `cache`. `reds` is decremented by the reductions used.
// Port of erts/emulator/beam/external.c (erts_encode_ext_dist_header_finalize), OTP-29.1.1.
pub fn erts_encode_ext_dist_header_finalize(
    ob: &mut ErtsDistOutputBuf,
    cache: Option<&mut ErtsAtomCache>,
    dflags: u64,
    reds: &mut i64,
) -> DistHeaderFinalize {
    let ep = ob.iov(1);
    let hdr_len = ep.len();
    let hdr_base = ep.as_ptr() as usize;
    if ep.is_empty() {
        return DistHeaderFinalize::Done;
    }
    if ep[0] == HOPEFUL_DATA {
        return transcode_dist_obuf(ob, dflags, reds);
    }
    if ep[0] == PASS_THROUGH {
        debug_assert_eq!(hdr_len, 1);
        return DistHeaderFinalize::Done;
    }
    if ep[1] == DIST_FRAG_CONT {
        debug_assert_eq!(ep[0], VERSION_MAGIC);
        debug_assert_eq!(hdr_len, ERTS_DIST_FRAGMENT_HEADER_SIZE);
        return DistHeaderFinalize::Done;
    }
    // A DIST_HEADER is built only for a connection with DFLAG_DIST_HDR_ATOM_CACHE, whose
    // `dep->cache` exists.
    let cache = cache.expect("dep->cache of a DFLAG_DIST_HDR_ATOM_CACHE connection");
    let mut ip = 2;
    let mut frag = None;
    if ep[1] == DIST_FRAG_HEADER {
        // Skip the seq id and frag id.
        frag = Some((get_int64(&ep[2..10]), get_int64(&ep[10..18])));
        ip += 16;
    }
    let dist_hdr_flags = ep[ip];
    let long_atoms = dist_hdr_flags & ERTS_DIST_HDR_LONG_ATOMS_FLG != 0;
    let ci = ep[ip + 1] as usize;
    ip += 2;
    // `instr_buf`: the cache update instructions, copied before the header is rewritten
    // over them.
    let mut instr_buf = [0u8; (2 + 4) * ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES];
    let sz = (2 + 4) * ci;
    instr_buf[..sz].copy_from_slice(&ep[ip..ip + sz]);
    debug_assert_eq!(ip + sz, hdr_len);
    // The header is written backwards, ending where the internal header ends: the encode
    // reserved `erts_encode_ext_dist_header_size` bytes (every atom a new entry) in front.
    let end = ob.bin.data_offset(hdr_base) + hdr_len;
    let mut wire_len = 1 + 1 + 1 + if frag.is_some() { 16 } else { 0 };
    let table = global_atoms();
    if ci > 0 {
        wire_len += erts_dist_hdr_atom_cache_flag_bytes(ci);
        for iix in 0..ci {
            let instr = &instr_buf[6 * iix..6 * iix + 6];
            let cix = u16::from_be_bytes([instr[0], instr[1]]) as usize;
            let atom = Atom(u32::from_be_bytes([instr[2], instr[3], instr[4], instr[5]]));
            wire_len += 1;
            if cache.out(cix) != Some(atom) {
                let len = table.text(atom).map_or(0, str::len);
                wire_len += if long_atoms { 2 } else { 1 } + len;
            }
        }
    }
    let start = end - wire_len;
    let wire = ob.bin.bytes_mut(start, wire_len);
    let mut ep = wire_len;
    if ci > 0 {
        let flgs_bytes = erts_dist_hdr_atom_cache_flag_bytes(ci);
        let mut flags = vec![0u8; flgs_bytes];
        for iix in (0..ci).rev() {
            let instr = &instr_buf[6 * iix..6 * iix + 6];
            let cix = u16::from_be_bytes([instr[0], instr[1]]) as usize;
            let atom = Atom(u32::from_be_bytes([instr[2], instr[3], instr[4], instr[5]]));
            let new = cache.out(cix) != Some(atom);
            if new {
                cache.set_out(cix, atom);
                let name = table.text(atom).unwrap_or_default();
                ep -= name.len();
                wire[ep..ep + name.len()].copy_from_slice(name.as_bytes());
                if long_atoms {
                    ep -= 2;
                    wire[ep..ep + 2].copy_from_slice(&(name.len() as u16).to_be_bytes());
                } else {
                    ep -= 1;
                    wire[ep] = name.len() as u8;
                }
            }
            ep -= 1;
            wire[ep] = cix as u8;
            let nibble = (u8::from(new) << 3) | ((cix >> 8) as u8 & 7);
            flags[iix / 2] |= nibble << ((iix % 2) * 4);
        }
        flags[ci / 2] |= dist_hdr_flags << ((ci % 2) * 4);
        ep -= flgs_bytes;
        wire[ep..ep + flgs_bytes].copy_from_slice(&flags);
        // Was ERTS_PORT_REDS_DIST_CMD_FINALIZE.
        *reds -= 3;
    }
    ep -= 1;
    wire[ep] = ci as u8;
    match frag {
        Some((seq_id, frag_id)) => {
            ep -= 8;
            wire[ep..ep + 8].copy_from_slice(&frag_id.to_be_bytes());
            ep -= 8;
            wire[ep..ep + 8].copy_from_slice(&seq_id.to_be_bytes());
            ep -= 1;
            wire[ep] = DIST_FRAG_HEADER;
        }
        None => {
            ep -= 1;
            wire[ep] = DIST_HEADER;
        }
    }
    ep -= 1;
    wire[ep] = VERSION_MAGIC;
    debug_assert_eq!(ep, 0);
    let eiov = ob.eiov();
    let size = ob.size();
    ob.set_record(eiov + EIOV_SIZE, size - hdr_len + wire_len);
    ob.bin.set_own(1, start, wire_len);
    *reds = (*reds).max(0);
    DistHeaderFinalize::Done
}

fn get_int64(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes.try_into().expect("8 bytes"))
}

/// `ERTS_TRANSCODE_REDS_FACT` (external.c).
const ERTS_TRANSCODE_REDS_FACT: i64 = 4;

/// Rewrite, in place, a signal encoded toward a pending connection for the flags the
/// connection got: drop what the peer cannot take (the buffer becomes a tick), rewrite
/// `DOP_ALTACT_SIG_SEND` as the plain operation inside `iov[2]`, prepend the version magic
/// on the payload (`iov[payload_ix]`) and replace the hopeful header in `iov[1]` by the real
/// one. `reds` is decremented by the reductions used.
// Port of erts/emulator/beam/external.c (transcode_dist_obuf), OTP-29.1.1.
fn transcode_dist_obuf(
    ob: &mut ErtsDistOutputBuf,
    dflags: u64,
    reds: &mut i64,
) -> DistHeaderFinalize {
    if *reds < 0 {
        return DistHeaderFinalize::Done;
    }
    // HOPEFUL_DATA header always present in io vector element 1:
    // 'H', hopeful flags (8), hopeful ix (4), payload ix (4).
    let hdr = ob.iov(1);
    debug_assert_eq!(hdr[0], HOPEFUL_DATA);
    debug_assert_eq!(hdr.len(), HOPEFUL_HDR_SZ);
    // Currently, the hopeful flags and IX are not used.
    let payload_ix = u32::from_be_bytes(hdr[13..17].try_into().expect("4 bytes")) as usize;
    // Control message always begins in vector element 2.
    let ep = ob.iov(2);
    let b = |i: usize| ep.get(i).copied().unwrap_or(0);
    debug_assert!(b(0) == SMALL_TUPLE_EXT || b(0) == LARGE_TUPLE_EXT);
    let op = (b(0) == SMALL_TUPLE_EXT && b(2) == SMALL_INTEGER_EXT).then(|| (b(1), b(3)));
    let drop_monitor = !dflags & (DFLAG_DIST_MONITOR | DFLAG_DIST_MONITOR_NAME) != 0
        && matches!(
            op,
            Some((4, DOP_MONITOR_P | DOP_MONITOR_P_EXIT | DOP_DEMONITOR_P))
        );
    let drop_alias = dflags & DFLAG_ALIAS == 0
        && matches!(op, Some((3 | 4, DOP_ALIAS_SEND | DOP_ALIAS_SEND_TT)));
    if drop_monitor || drop_alias {
        // Drop the packet by converting it to an empty (tick) packet.
        ob.free_to_tick();
        return DistHeaderFinalize::Done;
    }
    if dflags & DFLAG_SPAWN == 0
        && matches!(
            op,
            Some((6, DOP_SPAWN_REQUEST)) | Some((8, DOP_SPAWN_REQUEST_TT))
        )
    {
        // The receiver does not support distributed spawn: a tick, and the spawning process
        // is told `notsup` by the caller, which decodes the control message
        // (transcode_decode_ctl_msg: iov[2..payload_ix]).
        debug_assert!(payload_ix >= 3);
        let ctl: Vec<u8> = (2..payload_ix).flat_map(|ix| ob.iov(ix).to_vec()).collect();
        ob.free_to_tick();
        *reds = (*reds - 4).max(0);
        return DistHeaderFinalize::SpawnNotSupported(ctl);
    }
    let mut payload_moved_to_control = false;
    if dflags & DFLAG_ALTACT_SIG == 0
        && let Some((tuple_size @ (4 | 5), DOP_ALTACT_SIG_SEND)) = op
    {
        let mut tuple_size = tuple_size;
        // The flags were encoded as a SMALL_INTEGER_EXT.
        assert_eq!(b(4), SMALL_INTEGER_EXT, "Invalid altact msg flags");
        let flags = b(5);
        let token = flags & ERTS_DOP_ALTACT_SIG_FLG_TOKEN != 0;
        let pick = |tt: u8, plain: u8| if token { tt } else { plain };
        let dist_op = if flags & ERTS_DOP_ALTACT_SIG_FLG_EXIT != 0 {
            if flags & ERTS_DOP_ALTACT_SIG_FLG_ALIAS != 0 {
                0
            } else if dflags & DFLAG_EXIT_PAYLOAD != 0 {
                pick(DOP_PAYLOAD_EXIT2_TT, DOP_PAYLOAD_EXIT2)
            } else {
                pick(DOP_EXIT2_TT, DOP_EXIT2)
            }
        } else if flags & ERTS_DOP_ALTACT_SIG_FLG_ALIAS != 0 {
            if dflags & DFLAG_ALIAS == 0 {
                0
            } else {
                pick(DOP_ALIAS_SEND_TT, DOP_ALIAS_SEND)
            }
        } else if flags & ERTS_DOP_ALTACT_SIG_FLG_NAME != 0 {
            pick(DOP_REG_SEND_TT, DOP_REG_SEND)
        } else if dflags & DFLAG_SEND_SENDER != 0 {
            pick(DOP_SEND_SENDER_TT, DOP_SEND_SENDER)
        } else {
            pick(DOP_SEND_TT, DOP_SEND)
        };
        if dist_op == 0 {
            // Drop the signal and send a tick instead.
            ob.free_to_tick();
            *reds = (*reds - 1).max(0);
            return DistHeaderFinalize::Done;
        }
        let ep_len = ep.len();
        let ep_off = ob.bin.data_offset(ep.as_ptr() as usize);
        let ctl = ob.bin.bytes_mut(ep_off, ep_len);
        // `ptr`: the last byte before SenderPid.
        let mut ptr = 5;
        match dist_op {
            // Drop the flags element, write the new operation, one element less.
            DOP_ALIAS_SEND | DOP_ALIAS_SEND_TT | DOP_SEND_SENDER | DOP_SEND_SENDER_TT
            | DOP_PAYLOAD_EXIT2 | DOP_PAYLOAD_EXIT2_TT => tuple_size -= 1,
            // Reason follows the control message as its last element: same tuple size, and
            // no version magic before it.
            DOP_EXIT2 | DOP_EXIT2_TT => payload_moved_to_control = true,
            DOP_REG_SEND | DOP_REG_SEND_TT | DOP_SEND | DOP_SEND_TT => {
                ptr += 1;
                let sender_start = ptr;
                assert_eq!(ctl[sender_start], NEW_PID_EXT, "Unexpected pid encoding");
                ptr += 1;
                let tag = ctl[ptr];
                ptr += 1;
                let n = match tag {
                    ATOM_UTF8_EXT => {
                        let n = u16::from_be_bytes([ctl[ptr], ctl[ptr + 1]]) as usize;
                        ptr += 2;
                        n
                    }
                    SMALL_ATOM_UTF8_EXT => {
                        let n = ctl[ptr] as usize;
                        ptr += 1;
                        n
                    }
                    _ => panic!("Unexpected pid encoding"),
                };
                ptr += n + 4 /* ID */ + 4 /* serial */ + 4 /* creation */;
                // `ptr` is the first byte of ToPid / ToName.
                if dist_op == DOP_SEND || dist_op == DOP_SEND_TT {
                    // Write the empty atom over the end of SenderPid.
                    ptr -= 1;
                    ctl[ptr] = 0;
                    ptr -= 1;
                    ctl[ptr] = SMALL_ATOM_UTF8_EXT;
                    tuple_size -= 1;
                    ptr -= 1;
                    *reds -= 1;
                } else {
                    // Move SenderPid two bytes earlier to make room for the empty atom
                    // between it and ToName.
                    let new_sender_start = sender_start - 2;
                    ctl.copy_within(sender_start..ptr, new_sender_start);
                    ptr -= 1;
                    ctl[ptr] = 0;
                    ptr -= 1;
                    ctl[ptr] = SMALL_ATOM_UTF8_EXT;
                    ptr = new_sender_start - 1;
                    *reds -= 2;
                }
            }
            _ => panic!("Unexpected fallback dist operation"),
        }
        // altact_sig_fallback_common: write the operation and tuple header backwards.
        ctl[ptr] = dist_op;
        ctl[ptr - 1] = SMALL_INTEGER_EXT;
        ctl[ptr - 2] = tuple_size;
        ptr -= 3;
        ctl[ptr] = SMALL_TUPLE_EXT;
        *reds -= 1;
        ob.bin.set_own(2, ep_off + ptr, ep_len - ptr);
        let eiov = ob.eiov();
        let size = ob.size();
        ob.set_record(eiov + EIOV_SIZE, size - ptr);
    }
    let start_r = *reds * ERTS_TRANSCODE_REDS_FACT;
    let mut r = start_r;
    // Replace the hopeful data header with the actual header.
    let eiov = ob.eiov();
    let hdr = ob.iov(1);
    let hdr_off = ob.bin.data_offset(hdr.as_ptr() as usize);
    let mut size = ob.size() - hdr.len();
    let header: &[u8] = if dflags & (DFLAG_DIST_HDR_ATOM_CACHE | DFLAG_FRAGMENTS) != 0 {
        // Encoded without atom caching but the receiver expects a dist header: an empty
        // one is prepended.
        &[VERSION_MAGIC, DIST_HEADER, 0]
    } else {
        if payload_ix != 0 && !payload_moved_to_control {
            debug_assert!(0 < payload_ix && payload_ix < ob.vsize());
            // Prepend version magic on payload: the encode left the byte before it free.
            let payload = ob.iov(payload_ix);
            let len = payload.len();
            let off = ob.bin.data_offset(payload.as_ptr() as usize) - 1;
            ob.bin.bytes_mut(off, 1)[0] = VERSION_MAGIC;
            ob.bin.set_own(payload_ix, off, len + 1);
            size += 1;
            r -= 1;
        }
        &[PASS_THROUGH, VERSION_MAGIC]
    };
    ob.bin
        .bytes_mut(hdr_off, header.len())
        .copy_from_slice(header);
    ob.bin.set_own(1, hdr_off, header.len());
    size += header.len();
    ob.set_record(eiov + EIOV_SIZE, size);
    r -= 1;
    *reds = (*reds - ((start_r - r) / ERTS_TRANSCODE_REDS_FACT + 1)).max(0);
    DistHeaderFinalize::Done
}
/// `ctx->obuf` of `ErtsDSigSendContext` from `ERTS_DSIG_SEND_PHASE_ALLOC` to
/// `ERTS_DSIG_SEND_PHASE_FIN`: the one driver Binary `alloc_dist_obufs` allocates for the
/// output buffers of every fragment, their I/O vectors and the data, uniquely owned by the
/// send until `FIN` hands it to the output buffers.
// Port of erts/emulator/beam/dist.c (alloc_dist_obufs), OTP-29.1.1.
pub struct ErtsDistObufs {
    block: raw::ObufBlock,
}

impl std::fmt::Debug for ErtsDistObufs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErtsDistObufs").finish_non_exhaustive()
    }
}

/// `alloc_dist_obufs(&ctx->obuf, &ctx->u.ec, data_size, fragments, vlen)`: one driver
/// Binary of the exact size for the output buffers of every fragment, their I/O vectors and
/// the data (`erts_ttb_iov_init` on it), each `obuf[ix].eiov` pointing at its fragment's
/// `ErlIOVec`. Returns the buffers and the encode context (`ctx->u.ec`).
// Port of erts/emulator/beam/dist.c (alloc_dist_obufs) and external.c (erts_ttb_iov_init),
// OTP-29.1.1.
pub fn alloc_dist_obufs(
    data_size: usize,
    fragments: usize,
    vlen: isize,
    ignore_busy: bool,
) -> (ErtsDistObufs, TtbDistEncodeContext) {
    let vlen = usize::try_from(vlen).expect("the size pass set vlen");
    let obsz = OBUF_SZ * fragments;
    let iov_sz = erts_ttb_iov_size(false, vlen, fragments);
    let size = obsz + iov_sz + data_size;
    let data_off = obsz + iov_sz;
    let mut block = raw::ObufBlock::alloc(size, obsz, vlen, data_off);
    let header = block.header();
    let (mut meta, _) = block.split();
    let fragment_size = if fragments > 1 {
        ERTS_DIST_FRAGMENT_SIZE
    } else {
        usize::MAX
    };
    let data_base = meta.data_base();
    let ec = TtbDistEncodeContext::new(obsz, false, vlen, fragment_size, data_base);
    for ix in 0..fragments {
        let obuf = OBUF_SZ * ix;
        let eiov = meta.base() + ec.fragment_eiovs + ERLIOVEC_SZ * ix;
        meta.set_word(obuf + OBUF_BIN, header);
        meta.set_word(obuf + OBUF_EIOV, eiov);
        meta.set_word(obuf + OBUF_IGNORE_BUSY, usize::from(ignore_busy));
    }
    (ErtsDistObufs { block }, ec)
}

/// The fields of the send context the `ERTS_DSIG_SEND_PHASE_FIN` buffer setup reads.
#[derive(Clone, Copy, Debug)]
pub struct DsigFin {
    /// `ctx->fragments`.
    pub fragments: usize,
    /// `ctx->alloced_fragments`.
    pub alloced_fragments: usize,
    /// `ctx->dhdrp`.
    pub dhdrp: usize,
    /// `ctx->dhdr_ext_size`.
    pub dhdr_ext_size: usize,
    /// `ctx->from`.
    pub from: u64,
}

impl ErtsDistObufs {
    /// The references stored so far go with the buffer (`erts_dsend_context_dtor`).
    pub fn release_slots(&mut self) {
        self.block.split().0.release_slots();
    }

    /// The buffer part of `ERTS_DSIG_SEND_PHASE_FIN`: the fragment count in the
    /// `DIST_FRAG_HEADER`, the `DIST_FRAG_CONT` headers after the data (`ctx->extp`) in
    /// `iov[1]` of each fragment's `ErlIOVec`, and the references the elements of the signal's
    /// own buffer hold (`binv`), taken now that the buffer is complete. One output buffer per
    /// fragment, each holding a reference to the Binary; the output buffers a size pass that
    /// over-counted allocated are dropped (`free_dist_obuf(&ctx->obuf[fix], 0)`).
    // Port of erts/emulator/beam/dist.c (erts_dsig_send, ERTS_DSIG_SEND_PHASE_FIN), OTP-29.1.1.
    pub fn fin(
        mut self,
        ec: TtbDistEncodeContext,
        fin: DsigFin,
        extp: &mut usize,
    ) -> ErtsDistOutputBufs {
        let (mut meta, bin) = self.block.split();
        let data_base = meta.data_base();
        let mut fid = fin.fragments as u64;
        debug_assert!(fid >= 1);
        debug_assert!(fin.alloced_fragments >= fin.fragments);
        if fin.alloced_fragments > 1 {
            // Update the frag_id in the DIST_FRAG_HEADER.
            let at = fin.dhdrp + 1 + 1 + 8;
            bin[at..at + 8].copy_from_slice(&(fin.fragments as u64).to_be_bytes());
        }
        for fix in 0..fin.fragments {
            let (hdr, sz) = if fix == 0 {
                (fin.dhdrp, fin.dhdr_ext_size)
            } else {
                fid -= 1;
                let hdr = erts_encode_ext_dist_header_fragment(bin, extp, fid, fin.from);
                (hdr, *extp - hdr)
            };
            let eiov = ec.fragment_eiovs + ERLIOVEC_SZ * fix;
            debug_assert!(meta.word(eiov + EIOV_VSIZE) >= 3);
            let size = meta.word(eiov + EIOV_SIZE);
            meta.set_word(eiov + EIOV_SIZE, size + sz);
            let slot = (meta.word(eiov + EIOV_IOV) - ec.iov) / SYSIOVEC_SZ + 1;
            debug_assert_eq!(meta.iov_len(slot), 0);
            meta.set_own(slot, data_base + hdr, sz);
            let iov = meta.base() + meta.word(eiov + EIOV_IOV);
            let binv = meta.base() + meta.word(eiov + EIOV_BINV);
            meta.set_word(eiov + EIOV_IOV, iov);
            meta.set_word(eiov + EIOV_BINV, binv);
        }
        debug_assert!(fid == 1);
        // binv[1] and the data elements of the signal's own buffer get their references
        // now that the buffer is complete.
        self.block.into_shared(fin.fragments)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_term::{TermBuilder, VecHeap};
    use similar_asserts::assert_eq;

    const DFLAGS: u64 = DFLAG_DIST_HDR_ATOM_CACHE | DFLAG_FRAGMENTS;

    /// The encode phases of `erts_dsig_send` (dist.c, `INIT` .. `FIN`) for a send that does
    /// not trap, on the external.c functions they call: `ctl` and `msg` with the connection's
    /// flags, `acmp` the atom cache map when the flags use it, `from` naming the fragments.
    fn encode(
        ctl: Term,
        msg: Option<Term>,
        dflags: u64,
        acmp: Option<&ErtsAtomCacheMap>,
        from: u64,
    ) -> Vec<ErtsDistOutputBuf> {
        let acmp = acmp.filter(|_| dflags & DFLAG_DIST_HDR_ATOM_CACHE != 0);
        if let Some(acmp) = acmp {
            acmp.reset();
        }
        let mut sc = TtbDistSizeContext::new(dflags);
        let (mut data_size, mut vlen, mut fragments) = (0, 0, 0);
        for term in std::iter::once(ctl).chain(msg) {
            loop {
                let mut reds = CONTEXT_REDS;
                match erts_encode_dist_ext_size(
                    term,
                    acmp,
                    &mut sc,
                    &mut data_size,
                    &mut reds,
                    &mut vlen,
                    &mut fragments,
                ) {
                    ErtsExtSzRes::Ok => break,
                    ErtsExtSzRes::Yield => {}
                    ErtsExtSzRes::SystemLimit => panic!("too large"),
                }
            }
        }
        if let Some(acmp) = acmp {
            acmp.finalize();
        }
        let dhdr_ext_size = erts_encode_ext_dist_header_size(dflags, acmp, fragments);
        let size = dhdr_ext_size + data_size + (fragments - 1) * ERTS_DIST_FRAGMENT_HEADER_SIZE;
        let (mut obuf, mut ec) = alloc_dist_obufs(size, fragments, vlen, false);
        let alloced_fragments = fragments;
        let mut extp = dhdr_ext_size;
        let dhdrp = erts_encode_ext_dist_header_setup(
            dflags, &mut obuf, extp, acmp, fragments, from, &mut ec,
        );
        let dhdr_ext_size = extp - dhdrp;
        for term in std::iter::once(ctl).chain(msg) {
            loop {
                let mut reds = CONTEXT_REDS;
                let done = erts_encode_dist_ext(
                    term,
                    &mut obuf,
                    &mut extp,
                    dflags,
                    acmp,
                    &mut ec,
                    &mut fragments,
                    &mut reds,
                )
                .unwrap();
                if done {
                    break;
                }
            }
        }
        let fin = DsigFin {
            fragments,
            alloced_fragments,
            dhdrp,
            dhdr_ext_size,
            from,
        };
        let mut queue = ErtsDistOutputQueue::default();
        let mut obufs = obuf.fin(ec, fin, &mut extp);
        obufs.enqueue(obufs.len(), &mut queue);
        std::iter::from_fn(|| queue.pop_front()).collect()
    }

    /// `CONTEXT_REDS` (erl_vm.h).
    const CONTEXT_REDS: i64 = 4000;

    /// Encode a signal to the end and finalize its buffers against `cache`, as the output
    /// path does.
    fn encode_signal(
        ctl: Term,
        msg: Option<Term>,
        dflags: u64,
        cache: &mut ErtsAtomCache,
        map: &ErtsAtomCacheMap,
        from: u64,
    ) -> Vec<Vec<u8>> {
        arinsal_term::set_this_node(global_atoms().intern("n@h").unwrap(), 7);
        encode(ctl, msg, dflags, Some(map), from)
            .into_iter()
            .map(|mut ob| {
                assert_eq!(
                    erts_encode_ext_dist_header_finalize(&mut ob, Some(cache), dflags, &mut 0),
                    DistHeaderFinalize::Done
                );
                ob.to_vec()
            })
            .collect()
    }

    /// A signal encoded toward a pending connection: its one output buffer.
    fn pending(ctl: Term, msg: Option<Term>) -> ErtsDistOutputBuf {
        arinsal_term::set_this_node(global_atoms().intern("n@h").unwrap(), 7);
        let mut obufs = encode(ctl, msg, DFLAG_PENDING_CONNECT, None, 1);
        assert_eq!(obufs.len(), 1);
        obufs.pop().unwrap()
    }

    fn ctl(heap: &mut VecHeap, atom: &str) -> Term {
        let atom = Term::atom(global_atoms().intern(atom).unwrap());
        TermBuilder::new(heap)
            .tuple(&[Term::small(2).unwrap(), atom])
            .unwrap()
    }

    #[test]
    fn atoms_go_through_the_connection_cache() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let mut heap = VecHeap::new();
        let ctl = ctl(&mut heap, "dist_enc_test_atom");
        let atom = global_atoms().intern("dist_enc_test_atom").unwrap();
        let cix = atom2cix(atom);
        let mut cache = ErtsAtomCache::default();
        let map = ErtsAtomCacheMap::default();
        let first = encode_signal(ctl, None, DFLAGS, &mut cache, &map, 1);
        let name = b"dist_enc_test_atom";
        let mut expected = vec![131, 68, 1, 8 | ((cix >> 8) as u8 & 7), cix as u8];
        expected.push(name.len() as u8);
        expected.extend_from_slice(name);
        expected.extend_from_slice(&[104, 2, 97, 2, 82, 0]);
        assert_eq!(first, vec![expected]);
        assert_eq!(cache.out(cix), Some(atom));
        // The second signal names the cached atom only.
        let again = encode_signal(ctl, None, DFLAGS, &mut cache, &map, 2);
        assert_eq!(
            again,
            vec![vec![
                131,
                68,
                1,
                (cix >> 8) as u8 & 7,
                cix as u8,
                104,
                2,
                97,
                2,
                82,
                0
            ]]
        );
    }

    #[test]
    fn internal_pids_are_named_by_this_node() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let mut heap = VecHeap::new();
        let pid = Term::pid_from_data((1 << arinsal_term::ptab::PID_NUM_SIZE) | 5);
        let ctl = TermBuilder::new(&mut heap)
            .tuple(&[Term::small(1).unwrap(), pid])
            .unwrap();
        let mut cache = ErtsAtomCache::default();
        let map = ErtsAtomCacheMap::default();
        let out = encode_signal(ctl, None, 0, &mut cache, &map, 1);
        assert_eq!(
            out,
            vec![vec![
                112, 131, 104, 2, 97, 1, 88, 119, 3, b'n', b'@', b'h', 0, 0, 0, 5, 0, 0, 0, 1, 0,
                0, 0, 7
            ]]
        );
    }

    fn tuple(heap: &mut VecHeap, elems: &[Term]) -> Term {
        TermBuilder::new(heap).tuple(elems).unwrap()
    }

    fn small(n: i64) -> Term {
        Term::small(n).unwrap()
    }

    fn atom(name: &str) -> Term {
        Term::atom(global_atoms().intern(name).unwrap())
    }

    /// A pending signal finalized for `dflags`.
    fn transcoded(ctl: Term, msg: Option<Term>, dflags: u64) -> (Vec<u8>, DistHeaderFinalize) {
        let mut ob = pending(ctl, msg);
        assert_eq!(ob.to_vec()[0], HOPEFUL_DATA);
        let result = erts_encode_ext_dist_header_finalize(&mut ob, None, dflags, &mut 0);
        (ob.to_vec(), result)
    }

    /// The same signal encoded directly for a connected peer with `dflags`.
    fn direct(ctl: Term, msg: Option<Term>, dflags: u64) -> Vec<u8> {
        let mut cache = ErtsAtomCache::default();
        let map = ErtsAtomCacheMap::default();
        let mut out = encode_signal(ctl, msg, dflags, &mut cache, &map, 1);
        assert_eq!(out.len(), 1);
        out.pop().unwrap()
    }

    #[test]
    fn pending_signals_are_finalized_with_the_connection_flags() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let mut heap = VecHeap::new();
        let ctl = ctl(&mut heap, "a");
        let body = [104, 2, 97, 2, 119, 1, b'a'];
        let mut header = vec![131, 68, 0];
        header.extend_from_slice(&body);
        header.extend_from_slice(&body);
        assert_eq!(
            transcoded(ctl, Some(ctl), DFLAGS),
            (header, DistHeaderFinalize::Done)
        );
        let mut pass = vec![112, 131];
        pass.extend_from_slice(&body);
        pass.push(131);
        pass.extend_from_slice(&body);
        assert_eq!(
            transcoded(ctl, Some(ctl), 0),
            (pass, DistHeaderFinalize::Done)
        );
        // Signals encoded for a connected peer without a dist header are left alone.
        let mut ob = encode(ctl, None, 0, None, 1).pop().unwrap();
        let before = ob.to_vec();
        assert_eq!(
            erts_encode_ext_dist_header_finalize(&mut ob, None, DFLAGS, &mut 0),
            DistHeaderFinalize::Done
        );
        assert_eq!(ob.to_vec(), before);
    }

    #[test]
    fn altact_signals_are_rewritten_for_peers_without_altact_sig() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let mut heap = VecHeap::new();
        let me = Term::pid_from_data((1 << arinsal_term::ptab::PID_NUM_SIZE) | 5);
        let to = Term::pid_from_data((2 << arinsal_term::ptab::PID_NUM_SIZE) | 9);
        let msg = atom("hello");
        let name = atom("server");
        let flg_name = i64::from(ERTS_DOP_ALTACT_SIG_FLG_NAME);
        let flg_exit = i64::from(ERTS_DOP_ALTACT_SIG_FLG_EXIT);
        let flg_alias = i64::from(ERTS_DOP_ALTACT_SIG_FLG_ALIAS);
        let cases = [
            // {DOP_ALTACT_SIG_SEND, PRIO, Me, To} -> {DOP_SEND, '', To}
            (
                tuple(&mut heap, &[small(37), small(1), me, to]),
                tuple(&mut heap, &[small(2), atom(""), to]),
                0,
                true,
            ),
            // ... -> {DOP_SEND_SENDER, Me, To}
            (
                tuple(&mut heap, &[small(37), small(1), me, to]),
                tuple(&mut heap, &[small(22), me, to]),
                DFLAG_SEND_SENDER,
                true,
            ),
            // NAME -> {DOP_REG_SEND, Me, '', Name}
            (
                tuple(&mut heap, &[small(37), small(1 | flg_name), me, name]),
                tuple(&mut heap, &[small(6), me, atom(""), name]),
                DFLAG_FRAGMENTS,
                true,
            ),
            // NAME + token -> {DOP_REG_SEND_TT, Me, '', Name, Token}
            (
                tuple(
                    &mut heap,
                    &[small(37), small(3 | flg_name), me, name, small(7)],
                ),
                tuple(&mut heap, &[small(16), me, atom(""), name, small(7)]),
                0,
                true,
            ),
            // EXIT with payload -> {DOP_PAYLOAD_EXIT2, Me, To}
            (
                tuple(&mut heap, &[small(37), small(1 | flg_exit), me, to]),
                tuple(&mut heap, &[small(26), me, to]),
                DFLAG_EXIT_PAYLOAD,
                true,
            ),
        ];
        for (altact, plain, dflags, with_msg) in cases {
            let msg = with_msg.then_some(msg);
            assert_eq!(
                transcoded(altact, msg, dflags),
                (direct(plain, msg, dflags), DistHeaderFinalize::Done)
            );
        }
        // EXIT without DFLAG_EXIT_PAYLOAD: the reason moves into the control message,
        // {DOP_EXIT2, Me, To, Reason}.
        let altact = tuple(&mut heap, &[small(37), small(1 | flg_exit), me, to]);
        let plain = tuple(&mut heap, &[small(8), me, to, msg]);
        assert_eq!(transcoded(altact, Some(msg), 0).0, direct(plain, None, 0));
        // An alias exit and an alias message to a peer without DFLAG_ALIAS are ticks.
        let alias_exit = tuple(&mut heap, &[small(37), small(flg_exit | flg_alias), me, to]);
        assert_eq!(transcoded(alias_exit, Some(msg), 0).0, Vec::<u8>::new());
        let alias_send = tuple(&mut heap, &[small(37), small(flg_alias), me, to]);
        assert_eq!(transcoded(alias_send, Some(msg), 0).0, Vec::<u8>::new());
        // With DFLAG_ALIAS the alias message is a DOP_ALIAS_SEND.
        let plain = tuple(&mut heap, &[small(33), me, to]);
        assert_eq!(
            transcoded(alias_send, Some(msg), DFLAG_ALIAS).0,
            direct(plain, Some(msg), DFLAG_ALIAS)
        );
        // A peer with DFLAG_ALTACT_SIG gets the signal as encoded.
        let altact = tuple(&mut heap, &[small(37), small(1), me, to]);
        assert_eq!(
            transcoded(altact, Some(msg), DFLAG_ALTACT_SIG).0,
            direct(altact, Some(msg), DFLAG_ALTACT_SIG)
        );
    }

    #[test]
    fn pending_signals_are_transcoded_in_place() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        // transcode_dist_obuf rewrites the buffer's own I/O vector: the data elements keep
        // referencing the signal's Binary and the refc binary of the payload, and the
        // payload gets its version magic in the byte the encode left in front of it.
        let mut heap = VecHeap::new();
        let data: Vec<u8> = (0..4096).map(|i| (i * 3) as u8).collect();
        let mut builder = TermBuilder::new(&mut heap);
        let bin = builder.binary(&data);
        let msg = builder.tuple(&[bin, Term::small(5).unwrap()]).unwrap();
        let (owner, _) = crate::raw::refc_payload(bin).expect("a refc binary");
        let refs = owner.ref_count().unwrap();
        let me = Term::pid_from_data((1 << arinsal_term::ptab::PID_NUM_SIZE) | 5);
        let to = Term::pid_from_data((2 << arinsal_term::ptab::PID_NUM_SIZE) | 9);
        let altact = tuple(&mut heap, &[small(37), small(1), me, to]);
        let mut ob = pending(altact, Some(msg));
        let before: Vec<usize> = ob.data_elements().iter().map(|(h, _)| *h).collect();
        assert!(before.contains(&(owner.header_ptr() as usize)));
        let result = erts_encode_ext_dist_header_finalize(&mut ob, None, 0, &mut 0);
        assert_eq!(result, DistHeaderFinalize::Done);
        let after: Vec<usize> = ob.data_elements().iter().map(|(h, _)| *h).collect();
        assert_eq!(before, after);
        let plain = tuple(&mut heap, &[small(2), atom(""), to]);
        assert_eq!(ob.to_vec(), direct(plain, Some(msg), 0));
        assert_eq!(ob.size(), ob.to_vec().len());
        drop(ob);
        assert_eq!(owner.ref_count().unwrap(), refs);
    }

    #[test]
    fn unsupported_signals_become_ticks() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let mut heap = VecHeap::new();
        let me = Term::pid_from_data((1 << arinsal_term::ptab::PID_NUM_SIZE) | 5);
        let monitor = tuple(&mut heap, &[small(19), me, atom("x"), small(1)]);
        assert_eq!(transcoded(monitor, None, 0).0, Vec::<u8>::new());
        assert_eq!(
            transcoded(monitor, None, DFLAG_DIST_MONITOR | DFLAG_DIST_MONITOR_NAME).0,
            direct(monitor, None, 0)
        );
        let spawn = tuple(
            &mut heap,
            &[small(29), small(1), me, me, atom("mfa"), Term::NIL],
        );
        let (ob, result) = transcoded(spawn, Some(Term::NIL), 0);
        assert!(ob.is_empty());
        let mut ctl = direct(spawn, None, 0);
        ctl.drain(..2);
        assert_eq!(result, DistHeaderFinalize::SpawnNotSupported(ctl));
    }

    #[test]
    fn large_signals_are_fragmented() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        // A binary of two fragments and a bit inside a list: the fragments cut the encoded
        // stream at ERTS_DIST_FRAGMENT_SIZE and concatenate to the plain encoding.
        let mut heap = VecHeap::new();
        let data: Vec<u8> = (0..(ERTS_DIST_FRAGMENT_SIZE * 2 + 10))
            .map(|i| i as u8)
            .collect();
        let mut builder = TermBuilder::new(&mut heap);
        let bin = builder.binary(&data);
        let msg = builder.list_from_slice(&[bin, Term::small(1).unwrap()]);
        let ctl = ctl(&mut heap, "a");
        let mut cache = ErtsAtomCache::default();
        let map = ErtsAtomCacheMap::default();
        let out = encode_signal(ctl, Some(msg), DFLAGS, &mut cache, &map, 9);
        assert_eq!(out.len(), 3);
        assert_eq!(&out[0][..2], &[131, 69]);
        assert_eq!(&out[0][2..10], &9u64.to_be_bytes());
        assert_eq!(&out[0][10..18], &3u64.to_be_bytes());
        assert_eq!(&out[1][..2], &[131, 70]);
        assert_eq!(&out[1][10..18], &2u64.to_be_bytes());
        assert_eq!(&out[2][..2], &[131, 70]);
        assert_eq!(&out[2][10..18], &1u64.to_be_bytes());
        // Header: magic, 'E', seq, frag, 1 atom ('a', new) with its flags byte.
        let first_hdr = 18 + 1 + 1 + 1 + 1 + 1;
        assert_eq!(out[0].len() - first_hdr, ERTS_DIST_FRAGMENT_SIZE);
        assert_eq!(out[1].len() - 18, ERTS_DIST_FRAGMENT_SIZE);
        let mut stream = out[0][first_hdr..].to_vec();
        stream.extend_from_slice(&out[1][18..]);
        stream.extend_from_slice(&out[2][18..]);
        let plain = crate::encode_term_to_binary(msg).unwrap();
        // The control message {2, a} as an ATOM_CACHE_REF, then the payload.
        assert_eq!(&stream[..6], &[104, 2, 97, 2, 82, 0]);
        assert_eq!(&stream[6..], &plain[1..]);
    }

    #[test]
    fn large_binaries_are_referenced_in_the_iovec() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        // A refc binary over ERL_ONHEAP_BITS_LIMIT is referenced by the output buffers, not
        // copied into the signal's buffer; the wire bytes are the plain encoding.
        let mut heap = VecHeap::new();
        let data: Vec<u8> = (0..(ERTS_DIST_FRAGMENT_SIZE + 1000))
            .map(|i| (i * 7) as u8)
            .collect();
        let mut builder = TermBuilder::new(&mut heap);
        let bin = builder.binary(&data);
        let msg = builder.tuple(&[bin, Term::small(5).unwrap()]).unwrap();
        let (owner, base) = crate::raw::refc_payload(bin).expect("a refc binary");
        let offset = base - owner.payload_ptr() as usize;
        let refs = owner.ref_count().unwrap();
        let ctl = ctl(&mut heap, "a");
        let map = ErtsAtomCacheMap::default();
        let mut obufs = encode(ctl, Some(msg), DFLAGS, Some(&map), 3);
        assert_eq!(obufs.len(), 2);
        let referenced: usize = obufs
            .iter()
            .flat_map(|ob| ob.data_elements())
            .filter(|(header, _)| *header == owner.header_ptr() as usize)
            .map(|(_, range)| {
                assert!(range.start >= offset);
                range.len()
            })
            .sum();
        assert_eq!(referenced, data.len());
        // One reference per element that points into the binary.
        assert!(owner.ref_count().unwrap() > refs);
        let mut cache = ErtsAtomCache::default();
        let mut stream = Vec::new();
        for (i, ob) in obufs.iter_mut().enumerate() {
            erts_encode_ext_dist_header_finalize(ob, Some(&mut cache), DFLAGS, &mut 0);
            let bytes = ob.to_vec();
            let hdr = if i == 0 { 18 + 5 } else { 18 };
            stream.extend_from_slice(&bytes[hdr..]);
        }
        let plain = crate::encode_term_to_binary(msg).unwrap();
        assert_eq!(&stream[6..], &plain[1..]);
        drop(obufs);
        assert_eq!(owner.ref_count().unwrap(), refs);
    }

    #[test]
    fn writable_binaries_are_pinned_and_referenced() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        // ERTS_PIN_BITSTRING: a writable binary (a private-append target) is pinned by the
        // encode, then referenced in the I/O vector like any refc binary.
        let mut heap = VecHeap::new();
        let data: Vec<u8> = (0..4000).map(|i| (i * 11) as u8).collect();
        let bin = TermBuilder::new(&mut heap).writable_binary(&data, data.len() * 8, 8192);
        assert!(
            crate::raw::refc_payload(bin).is_none(),
            "writable before the encode"
        );
        let ctl = ctl(&mut heap, "a");
        let map = ErtsAtomCacheMap::default();
        let mut obufs = encode(ctl, Some(bin), DFLAGS, Some(&map), 3);
        assert_eq!(obufs.len(), 1);
        assert!(
            crate::raw::refc_payload(bin).is_some(),
            "pinned by the encode"
        );
        // The control message and binary header, then the binary itself.
        let elements = obufs[0].data_elements();
        assert_eq!(elements.len(), 3);
        assert_eq!(elements[2].1.len(), data.len());
        let mut cache = ErtsAtomCache::default();
        erts_encode_ext_dist_header_finalize(&mut obufs[0], Some(&mut cache), DFLAGS, &mut 0);
        let bytes = obufs[0].to_vec();
        let plain = crate::encode_term_to_binary(bin).unwrap();
        assert_eq!(&bytes[7 + 6..], &plain[1..]);
    }

    #[test]
    fn referenced_bitstrings_copy_their_trailing_bits() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let mut heap = VecHeap::new();
        let data: Vec<u8> = (0..1001).map(|i| (i * 13) as u8).collect();
        let bits = 1000 * 8 + 3;
        let msg = TermBuilder::new(&mut heap).bitstring(&data, bits);
        let referenced = crate::raw::refc_payload(msg).is_some();
        let ctl = ctl(&mut heap, "a");
        let map = ErtsAtomCacheMap::default();
        let mut obufs = encode(ctl, Some(msg), DFLAGS, Some(&map), 3);
        assert_eq!(obufs.len(), 1);
        if referenced {
            // The control message, the payload up to the trailing-bits byte, the binary,
            // then that byte.
            let elements = obufs[0].data_elements();
            assert_eq!(elements.len(), 4);
            assert_eq!(elements[2].1.len(), 1000);
            assert_eq!(elements[3].1.len(), 1);
        }
        let mut cache = ErtsAtomCache::default();
        erts_encode_ext_dist_header_finalize(&mut obufs[0], Some(&mut cache), DFLAGS, &mut 0);
        let bytes = obufs[0].to_vec();
        let plain = crate::encode_term_to_binary(msg).unwrap();
        // Header with one new atom (7 bytes), the control message {2, a} (6 bytes).
        assert_eq!(&bytes[7 + 6..], &plain[1..]);
    }
}

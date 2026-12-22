//! The `term_to_binary` encoder: size pass, encoding pass, compression and the I/O vector.
// The erts functions the unit-tested code reaches are the VM's.
#[cfg(test)]
use arinsal_vm as _;

// Port of erts/emulator/beam/external.c (erts_encode_ext_size, encode_size_struct_int,
// enc_term_int, erts_term_to_binary_int), OTP-29.1.1.

pub mod dist;
pub mod external_dec_size;
pub mod external_dec_term;
pub mod external_dist;
mod raw;

use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::{
    Cons, DEF_WSTACK_SIZE, PinnedBitstring, SavedWordStack, Tuple, Tuple2, WStackDefault,
    WordStack, erts_pin_bitstring, float_value, fun_view, record_view, term_at_pointer,
    term_from_bits, with_bignum_digits,
};
pub use external_dec_term::ErtsActiveExportEntryFn;
use raw::Ep;
pub use raw::erts_encode_ext_ets;
pub use raw::{
    ErtsKillDistConnectionFn, ErtsSendErrorToLoggerNoglFn, ErtsSendWarningToLoggerNoglFn,
};

use arinsal_term::erl_term::{TagValDef, tag_val_def};
use arinsal_term::{
    Atom, FunRef, HeapAlloc, RefcBinary, Term, TermBuilder, TermKind, atoms, cmp_exact,
    global_atoms,
};
use flate2::{Compress, Compression, FlushCompress, Status};

/// Why an encode failed: `BADARG` or `SYSTEM_LIMIT`, the only reasons erts raises.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodeError {
    /// `BADARG`.
    BadArg,
    /// `SYSTEM_LIMIT`.
    SystemLimit,
}

static LOCAL_NODE_HASH: AtomicU32 = AtomicU32::new(0);

/// `erts_late_init_external`: the hash that identifies this node in `LOCAL_EXT`, from the host
/// name, the OS pid, the time offset and the monotonic time at boot.
// Port of erts/emulator/beam/external.c (erts_late_init_external), OTP-29.1.1.
pub fn erts_late_init_external(time_offset_nanos: i64, monotonic_raw_nanos: u32) {
    let uname = rustix::system::uname();
    let hostname = uname.nodename().to_bytes();
    let hostname = &hostname[..hostname.len().min(255)];
    let pid = std::process::id().to_string();
    let mut node_id = Vec::with_capacity(8 + hostname.len() + pid.len());
    node_id.extend_from_slice(&time_offset_nanos.to_le_bytes());
    node_id.extend_from_slice(hostname);
    node_id.extend_from_slice(pid.as_bytes());
    LOCAL_NODE_HASH.store(
        block_hash(&node_id, monotonic_raw_nanos),
        AtomicOrdering::Relaxed,
    );
}

/// `local_node_hash`: 0 until `erts_late_init_external` ran, as the C static.
fn local_node_hash() -> u32 {
    LOCAL_NODE_HASH.load(AtomicOrdering::Relaxed)
}

/// Incremental Jenkins block hash used by `LOCAL_EXT`.
// Port of erts_block_hash_init/erts_block_hash in
// erts/emulator/beam/erl_term_hashing.c:450-577, OTP-29.1.1.
pub struct BlockHashWalk {
    a: u32,
    b: u32,
    c: u32,
    length: usize,
    cursor: usize,
    hash: Option<u32>,
}

/// The last bytes of a block, fewer than 12, as the little-endian words added to the three
/// state words. The lowest byte of the third holds the length and gets none.
// Port of erts/emulator/beam/erl_term_hashing.c (block_hash_final_bytes), OTP-29.1.1.
#[inline(always)]
fn block_hash_tail(bytes: &[u8]) -> [u32; 3] {
    let mut words = [0u8; 12];
    let (head, last) = words.split_at_mut(8);
    let split = bytes.len().min(8);
    head[..split].copy_from_slice(&bytes[..split]);
    last[1..=bytes.len() - split].copy_from_slice(&bytes[split..]);
    let word =
        |ix: usize| u32::from_le_bytes([words[ix], words[ix + 1], words[ix + 2], words[ix + 3]]);
    [word(0), word(4), word(8)]
}

impl BlockHashWalk {
    /// `erts_block_hash_init` over `length` bytes with the hash of this node as the seed, as
    /// `LOCAL_EXT` uses it.
    pub fn local(length: usize) -> Self {
        Self::new(length, local_node_hash())
    }

    /// The hash once `step` reported the end of the data.
    pub fn hash(&self) -> Option<u32> {
        self.hash
    }

    fn new(length: usize, initial: u32) -> Self {
        Self {
            a: 0x9e37_79b9,
            b: 0x9e37_79b9,
            c: initial,
            length,
            cursor: 0,
            hash: None,
        }
    }

    /// `erts_block_hash` with `budget` bytes: whether the data is done and the bytes hashed.
    pub fn step(&mut self, bytes: &[u8], budget: usize) -> (bool, usize) {
        if self.hash.is_some() {
            return (true, 0);
        }
        debug_assert_eq!(bytes.len(), self.length);
        let remaining = self.length - self.cursor;
        let (full, yields) = if budget < remaining {
            let full = budget / 12 * 12;
            if remaining > full + 12 {
                (full + 12, true)
            } else {
                (remaining - remaining % 12, false)
            }
        } else {
            (remaining - remaining % 12, false)
        };
        let end = self.cursor + full;
        let (chunks, remaining_chunks) = bytes[self.cursor..end].as_chunks::<12>();
        debug_assert!(remaining_chunks.is_empty());
        for chunk in chunks {
            self.a = self
                .a
                .wrapping_add(u32::from_le_bytes(chunk[0..4].try_into().unwrap()));
            self.b = self
                .b
                .wrapping_add(u32::from_le_bytes(chunk[4..8].try_into().unwrap()));
            self.c = self
                .c
                .wrapping_add(u32::from_le_bytes(chunk[8..12].try_into().unwrap()));
            (self.a, self.b, self.c) = block_hash_mix(self.a, self.b, self.c);
        }
        self.cursor = end;
        if yields {
            return (false, full);
        }

        let remaining_bytes = &bytes[self.cursor..];
        self.c = self.c.wrapping_add(self.length as u32);
        let [a, b, c] = block_hash_tail(remaining_bytes);
        self.a = self.a.wrapping_add(a);
        self.b = self.b.wrapping_add(b);
        self.c = self.c.wrapping_add(c);
        self.cursor = self.length;
        self.c = block_hash_mix(self.a, self.b, self.c).2;
        self.hash = Some(self.c);
        (true, full + remaining_bytes.len())
    }
}

/// `ErtsIovBlockHashState`: the block hash of an I/O vector, equal to [`BlockHashWalk`] over
/// the flattened bytes.
// Port of erts/emulator/beam/erl_term_hashing.c (erts_iov_block_hash_init,
// erts_iov_block_hash), OTP-29.1.1.
struct IovBlockHashWalk {
    a: u32,
    b: u32,
    c: u32,
    /// `state->iov`: the first element hashed.
    first: usize,
    tot_len: usize,
    vix: usize,
    ix: usize,
}

impl IovBlockHashWalk {
    /// `erts_iov_block_hash_init(&state, &iov[first], vlen - first, local_node_hash)`.
    fn local(first: usize) -> Self {
        Self {
            a: 0x9e37_79b9,
            b: 0x9e37_79b9,
            c: local_node_hash(),
            first,
            tot_len: 0,
            vix: 0,
            ix: 0,
        }
    }

    fn block_hash_buffer(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<12>();
        debug_assert!(rest.is_empty());
        for chunk in chunks {
            self.a = self
                .a
                .wrapping_add(u32::from_le_bytes(chunk[0..4].try_into().unwrap()));
            self.b = self
                .b
                .wrapping_add(u32::from_le_bytes(chunk[4..8].try_into().unwrap()));
            self.c = self
                .c
                .wrapping_add(u32::from_le_bytes(chunk[8..12].try_into().unwrap()));
            (self.a, self.b, self.c) = block_hash_mix(self.a, self.b, self.c);
        }
    }

    /// `block_hash_final_bytes`.
    fn final_bytes(&mut self, bytes: &[u8]) -> u32 {
        self.c = self.c.wrapping_add(self.tot_len as u32);
        let [a, b, c] = block_hash_tail(bytes);
        self.a = self.a.wrapping_add(a);
        self.b = self.b.wrapping_add(b);
        self.c = self.c.wrapping_add(c);
        block_hash_mix(self.a, self.b, self.c).2
    }

    /// `erts_iov_block_hash` with `*sizep = size` over `iov[first..vlen]` of the encoder's
    /// I/O vector: the hash when done, and the bytes hashed.
    fn step(&mut self, iov: &raw::ObufMeta<'_>, vlen: usize, size: usize) -> (Option<u32>, usize) {
        const N: usize = 12;
        let first = self.first;
        let iov = |vix: usize| iov.iov_bytes(first + vix);
        let vlen = vlen - first;
        let mut buf = [0u8; N];
        let mut vix = self.vix;
        let mut ix = self.ix;
        let mut cix = 0;
        let chunk_sz = (size - size % N).saturating_add(N);
        let final_len;
        'done: {
            loop {
                // We may have empty vectors...
                while ix == iov(vix).len() {
                    vix += 1;
                    if vix == vlen {
                        final_len = 0;
                        break 'done;
                    }
                    ix = 0;
                }
                let csz = chunk_sz - cix;
                let bytes = iov(vix);
                let left = bytes.len() - ix;
                if left >= N {
                    let bsz = if csz <= left { csz } else { left - left % N };
                    self.block_hash_buffer(&bytes[ix..ix + bsz]);
                    cix += bsz;
                    ix += bsz;
                } else {
                    let mut bix = 0;
                    let mut bytes = bytes;
                    let mut bsz = left;
                    loop {
                        buf[bix..bix + bsz].copy_from_slice(&bytes[ix..ix + bsz]);
                        bix += bsz;
                        cix += bsz;
                        ix += bsz;
                        if bix == N {
                            let full = buf;
                            self.block_hash_buffer(&full);
                            break;
                        }
                        vix += 1;
                        if vix == vlen {
                            // `no_final_bytes = bsz`, as erts: only the last copy's bytes
                            // are final (a buffer filled from several elements loses the
                            // earlier ones; erl's own decoder then rejects the hash).
                            final_len = bsz;
                            break 'done;
                        }
                        ix = 0;
                        bytes = iov(vix);
                        bsz = bytes.len().min(N - bix);
                    }
                }
                if cix >= chunk_sz {
                    break;
                }
            }
            // yield
            self.tot_len += cix;
            self.vix = vix;
            self.ix = ix;
            return (None, cix);
        }
        self.tot_len += cix;
        let hash = self.final_bytes(&buf[..final_len]);
        (Some(hash), cix)
    }
}

fn block_hash(bytes: &[u8], initial: u32) -> u32 {
    let mut walk = BlockHashWalk::new(bytes.len(), initial);
    let (done, _) = walk.step(bytes, usize::MAX);
    debug_assert!(done);
    walk.hash.expect("unlimited block hash completes")
}

#[inline]
fn block_hash_mix(mut a: u32, mut b: u32, mut c: u32) -> (u32, u32, u32) {
    a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 13);
    b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 8);
    c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 13);
    a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 12);
    b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 16);
    c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 5);
    a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 3);
    b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 10);
    c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 15);
    (a, b, c)
}

// Port of erts/emulator/beam/external.c:4046-4105, OTP-29.1.1.
pub fn local_term_hash(bytes: &[u8]) -> u32 {
    block_hash(bytes, local_node_hash())
}

// Port of erts/emulator/beam/dist.h (DFLAG_*, TERM_TO_BINARY_DFLAGS), OTP-29.1.1.
const DFLAG_NEW_FLOATS: u64 = 0x800;
const DFLAG_UTF8_ATOMS: u64 = 0x1_0000;
/// `term_to_binary(Term, [local])` (internal).
const DFLAG_LOCAL_EXT: u64 = 0x10 << 32;
/// `DFLAG_ATOM_CACHE`, reused by `term_to_binary(Term, [deterministic])`.
const DFLAG_DETERMINISTIC: u64 = 0x02;
/// The flags of `term_to_binary/1` (and the mandatory flags of a dist encode).
const TERM_TO_BINARY_DFLAGS: u64 = DFLAG_NEW_FLOATS | DFLAG_UTF8_ATOMS;
const DFLAG_ETS_COMPRESSED: u64 = 0x8000;
// Port of erts/emulator/beam/external.h (VERSION_MAGIC, COMPRESSED, LOCAL_EXT), OTP-29.1.1.
const VERSION_MAGIC: u8 = 131;
const COMPRESSED: u8 = 80;
const LOCAL_EXT: u8 = 121;
const ATOM_INTERNAL_REF2: u8 = b'I';
const ATOM_INTERNAL_REF3: u8 = b'K';
const BINARY_INTERNAL_REF: u8 = b'J';
const BITSTRING_INTERNAL_REF: u8 = b'L';
const MAGIC_REF_INTERNAL_REF: u8 = b'N';
const BIN_REF_BYTES: usize = 3 * size_of::<u64>();
const SUB_BITS_BYTES: usize = 5 * size_of::<u64>();
const MAGIC_REF_BYTES: usize = 3 * size_of::<u64>();

/// Count the unversioned external bytes of a live compressed ETS field.
// Port of erts/emulator/beam/external.c (erts_encode_ext_size_ets), OTP-29.1.1.
pub fn erts_encode_ext_size_ets(term: Term) -> usize {
    let flags = TERM_TO_BINARY_DFLAGS | DFLAG_ETS_COMPRESSED;
    match encode_size_struct_int(None, None, term, flags, 0, 0) {
        Ok(size) => size.result,
        // `ASSERT(res == ERTS_EXT_SZ_OK)`: ETS stores only terms the size pass accepts.
        Err(error) => unreachable!("erts_encode_ext_size_ets: {error:?}"),
    }
}

/// The flags and the compression level of a `term_to_binary/2` option list.
// Port of erts/emulator/beam/external.c:1480-1560 (parse_t2b_opts), OTP-29.1.1.
fn parse_t2b_opts(opts: Term) -> Result<(u64, u8), EncodeError> {
    let mut flags = TERM_TO_BINARY_DFLAGS;
    let mut level = 0;
    let mut deterministic = false;
    let mut local = false;
    let mut tail = opts;
    while tail != Term::NIL {
        let (head, next) = Cons::try_from(tail)
            .map_err(|_| EncodeError::BadArg)?
            .pair();
        tail = next;
        match head.as_atom() {
            Some(atoms::COMPRESSED) => level = 6,
            Some(atoms::DETERMINISTIC) => deterministic = true,
            Some(atoms::LOCAL) => local = true,
            _ => {
                let (name, value) = Tuple2::try_from(head)
                    .map_err(|_| EncodeError::BadArg)?
                    .pair();
                let name = name.as_atom().ok_or(EncodeError::BadArg)?;
                let value = value.as_small().ok_or(EncodeError::BadArg)?;
                match (name, value) {
                    (atoms::COMPRESSED, 0..=9) => level = value as u8,
                    (atoms::MINOR_VERSION, 0) => {
                        flags = TERM_TO_BINARY_DFLAGS & !(DFLAG_NEW_FLOATS | DFLAG_UTF8_ATOMS);
                    }
                    (atoms::MINOR_VERSION, 1) => flags = TERM_TO_BINARY_DFLAGS & !DFLAG_UTF8_ATOMS,
                    (atoms::MINOR_VERSION, 2) => flags = TERM_TO_BINARY_DFLAGS,
                    _ => return Err(EncodeError::BadArg),
                }
            }
        }
    }
    if deterministic && local {
        return Err(EncodeError::BadArg);
    }
    if local {
        flags |= DFLAG_LOCAL_EXT;
    }
    if deterministic {
        flags |= DFLAG_DETERMINISTIC;
    }
    Ok((flags, level))
}

/// `erts_encode_ext_size_2`: size an external term with a frame-local work stack and no TTB
/// context, plus the version byte.
// Port of erts/emulator/beam/external.c (erts_encode_ext_size_2), OTP-29.1.1.
pub fn erts_encode_ext_size_2(term: Term, dflags: u64) -> Result<usize, EncodeError> {
    let pass = encode_size_struct_int(None, None, term, dflags, 0, 0)?;
    // `ERTS_EXT_SZ_YIELD` needs a context; without one the pass always finishes.
    debug_assert!(pass.done);
    Ok(pass.result + 1 /* VERSION_MAGIC */)
}

/// `erts_encode_ext_size`: `erts_encode_ext_size_2` with the `term_to_binary/1` flags.
// Port of erts/emulator/beam/external.c (erts_encode_ext_size), OTP-29.1.1.
pub fn erts_encode_ext_size(term: Term) -> Result<usize, EncodeError> {
    erts_encode_ext_size_2(term, TERM_TO_BINARY_DFLAGS)
}

/// The distribution flags of a `term_to_binary/2` option list (`parse_t2b_opts` without the
/// compression level, as `external_size_2` uses it).
// Port of erts/emulator/beam/external.c (external_size_2: parse_t2b_opts), OTP-29.1.1.
pub fn erts_parse_t2b_opts_flags(opts: Term) -> Result<u64, EncodeError> {
    Ok(parse_t2b_opts(opts)?.0)
}

// Port of erts/emulator/beam/external.c (enc_term_int, BIG_DEF) and big.c (big_bytes,
// big_to_bytes), OTP-29.1.1.
fn big_to_bytes(digits: &[u64], negative: bool, mut ep: Ep) -> Ep {
    let last = digits[digits.len() - 1];
    let byte_count = (digits.len() - 1) * 8 + (64 - last.leading_zeros() as usize).div_ceil(8);
    ep = if byte_count < 256 {
        ep.put(&[110, byte_count as u8])
    } else {
        ep.put_int8(111).put_int32(byte_count as u32)
    };
    ep = ep.put_int8(u8::from(negative));
    for index in 0..byte_count {
        ep = ep.put_int8((digits[index / 8] >> ((index % 8) * 8)) as u8);
    }
    ep
}

/// `enc_atom` with the atom table already in hand, one record lookup per atom.
// Port of erts/emulator/beam/external.c:2877 (enc_atom), OTP-29.1.1.
#[inline(always)]
fn enc_atom(atoms: Atoms<'_>, atom: Atom, mut ep: Ep, dflags: u64) -> Ep {
    if dflags & DFLAG_ETS_COMPRESSED != 0 {
        return if atom.0 < 1 << 16 {
            ep.put_int8(ATOM_INTERNAL_REF2).put_int16(atom.0 as u16)
        } else {
            ep.put_int8(ATOM_INTERNAL_REF3)
                .put(&atom.0.to_be_bytes()[1..])
        };
    }
    // Port of external.c (enc_atom): an atom of the dist header's cache map is an
    // ATOM_CACHE_REF to its internal index.
    if let Some(acmp) = atoms.acmp
        && let Some(iix) = acmp.get_iix(atom)
    {
        return ep.put(&[82, iix]);
    }
    let entry = global_atoms().entry(atom);
    let name = entry.name;
    if dflags & DFLAG_UTF8_ATOMS == 0 && entry.latin1_chars >= 0 {
        let chars = entry.latin1_chars as usize;
        ep = ep.put_int8(100).put_int16(chars as u16);
        if chars == entry.len {
            ep = ep.put(name.as_bytes());
        } else {
            for character in name.chars() {
                ep = ep.put_int8(character as u8);
            }
        }
        return ep;
    }
    let bytes = name.as_bytes();
    ep = if entry.len <= 255 {
        ep.put(&[119, entry.len as u8])
    } else {
        ep.put_int8(118).put_int16(entry.len as u16)
    };
    ep.put(bytes)
}

/// The atom table and, for a dist encode, the message's atom cache map (`acmp` of erts'
/// `enc_term_int` / `encode_size_struct_int`).
#[derive(Clone, Copy)]
struct Atoms<'a> {
    acmp: Option<&'a dist::ErtsAtomCacheMap>,
}

// Port of erts/emulator/beam/external.c:encode_atom_size, OTP-29.1.1.
#[inline(always)]
fn atom_size_in(atoms: Atoms<'_>, atom: Atom, dflags: u64) -> Result<usize, EncodeError> {
    if dflags & DFLAG_ETS_COMPRESSED != 0 {
        return Ok(3 + usize::from(atom.0 >= 1 << 16));
    }
    let entry = global_atoms().atom_tab(atom);
    let size = if dflags & DFLAG_UTF8_ATOMS != 0 || entry.latin1_chars() < 0 {
        let len = entry.utf8_len();
        2 + len + usize::from(len > 255)
    } else {
        3 + entry.latin1_chars() as usize
    };
    // Port of external.c (encode_atom_size): the full size is counted and the atom is
    // entered in the cache map (insert_acache_map).
    if let Some(acmp) = atoms.acmp {
        acmp.insert(atom);
    }
    Ok(size)
}

/// One cons of `ENC_ONE_CONS`: returns the head and queues the tail.
// Port of erts/emulator/beam/external.c (encode_one_cons), OTP-29.1.1.
#[inline(always)]
fn encode_one_cons(stack: &mut WStack<'_>, cons: Cons<'_>) -> Result<Term, EncodeError> {
    let len_cnt = stack.pop_word();
    let (head, tail) = cons.pair();
    if is_list_term(tail) {
        stack.push3(len_cnt + 1, ENC_ONE_CONS, tail.word());
    } else {
        let list_lenp = Ep::from_word(stack.pop_word());
        list_lenp.put_int32(u32::try_from(len_cnt).map_err(|_| EncodeError::SystemLimit)?);
        push_term_task(stack, ENC_TERM, tail);
    }
    Ok(head)
}

// Port of erts/emulator/beam/external.c:encode_small_size, OTP-29.1.1.
fn small_size(value: i64) -> usize {
    if (0..256).contains(&value) {
        2
    } else if i32::try_from(value).is_ok() {
        5
    } else {
        let magnitude = value.unsigned_abs();
        big_size((64 - magnitude.leading_zeros() as usize).div_ceil(8))
    }
}

fn big_size(digits: usize) -> usize {
    1 + if digits < 256 { 1 } else { 4 } + 1 + digits
}

fn bignum_size(term: Term) -> Result<usize, EncodeError> {
    with_bignum_digits(term, |digits, _| {
        let Some(last) = digits.last() else {
            return 0;
        };
        let significant = (64 - last.leading_zeros() as usize).div_ceil(8);
        (digits.len() - 1) * 8 + significant
    })
    .filter(|size| *size > 0)
    .map(big_size)
    .ok_or(EncodeError::BadArg)
}

// Port of erts/emulator/beam/external.c (enc_term_int, SMALL_DEF), OTP-29.1.1.
#[inline(always)]
fn enc_small(n: i64, ep: Ep) -> Ep {
    if (0..256).contains(&n) {
        ep.put(&[97, n as u8])
    } else if let Ok(word) = i32::try_from(n) {
        ep.put_int8(98).put_int32(word as u32)
    } else {
        big_to_bytes(&[n.unsigned_abs()], n < 0, ep)
    }
}

/// The nested `enc_term(acmp, make_small(n), ep, dflags, off_heap)` of funs, which has a
/// `LOCAL_EXT` header of its own.
// Port of erts/emulator/beam/external.c (enc_term_int, FUN_DEF), OTP-29.1.1.
fn enc_term_small(n: i64, ep: Ep, dflags: u64) -> Ep {
    if dflags & DFLAG_LOCAL_EXT == 0 {
        return enc_small(n, ep);
    }
    let lext_hash = ep.put_int8(121);
    let start = lext_hash.add(4);
    let end = enc_small(n, start);
    lext_hash.put_int32(local_term_hash(start.bytes(end.offset_from(start))));
    end
}

/// Leading byte-valued elements of a list and whether the whole list is a string.
// Port of erts/emulator/beam/external.c (is_external_string), OTP-29.1.1.
fn external_string_prefix(mut term: Term, first: Cons<'static>) -> (usize, bool) {
    let mut len = 0usize;
    let mut first = Some(first);
    loop {
        let cell = match first.take() {
            Some(cell) => cell,
            None => match Cons::try_from(term) {
                Ok(cell) => cell,
                Err(_) => return (len, term == Term::NIL),
            },
        };
        // A small integer in 0..=255: the low four tag bits are 1111 and the value is above.
        let head = cell.head().word();
        if head & 15 != 15 || head >> 4 > 255 {
            return (len, false);
        }
        len += 1;
        if len > 0xffff {
            return (len, false);
        }
        term = cell.tail();
    }
}

fn exact_key_cmp(left: Term, right: Term) -> isize {
    // Port of erts/emulator/beam/external.c:3217 (CMP_TERM), OTP-29.1.1.
    cmp_exact(left, right)
}

/// `DECLARE_WSTACK` of the encoder passes (`DEF_WSTACK_SIZE`).
type WStack<'a> = WordStack<'a, DEF_WSTACK_SIZE>;

// Port of LIST_TAIL_OP / HASHMAP_NODE_OP / TERM_ARRAY_OP(N) in
// erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
const LIST_TAIL_OP: u64 = 0;
const HASHMAP_NODE_OP: u64 = 1 << 2;
const fn term_array_op(n: u64) -> u64 {
    n << 6
}

/// `ERL_ONHEAP_BITS_LIMIT` (erl_bits.h).
const ERL_ONHEAP_BITS_LIMIT: usize = 64 * 8;
/// `ERL_ONHEAP_BINARY_LIMIT` (erl_bits.h).
const ERL_ONHEAP_BINARY_LIMIT: usize = 64;
/// Bytes (bits, in `ENC_BIN_COPY`) copied per yield count.
const TERM_TO_BINARY_MEMCPY_FACTOR: i64 = 8;
/// `MAX_SYSIOVEC_IOVLEN` (erl_io_queue.h): the largest `iov_len` of one I/O vector element.
pub(crate) const MAX_SYSIOVEC_IOVLEN: usize = 1 << 31;

// Port of ENC_* in erts/emulator/beam/external.c:3200-3209, OTP-29.1.1.
const ENC_TERM: u64 = 0;
const ENC_ONE_CONS: u64 = 1;
const ENC_PATCH_FUN_SIZE: u64 = 2;
const ENC_BIN_COPY: u64 = 3;
const ENC_MAP_PAIR: u64 = 4;
const ENC_HASHMAP_NODE: u64 = 5;
const ENC_START_SORTING_MAP: u64 = 7;
const ENC_LAST_ARRAY_ELEMENT: u64 = 10;

/// `signed_val(x)` of a small.
#[inline(always)]
fn signed_val(term: Term) -> i64 {
    (term.word() as i64) >> 4
}

/// `atom_val(x)`.
#[inline(always)]
fn atom_val(term: Term) -> Atom {
    Atom((term.word() >> 6) as u32)
}

#[inline(always)]
fn is_list_term(term: Term) -> bool {
    term.word() & 3 == 1
}

// Port of WSTACK_PUSH2(s, ENC_TERM, obj) in erts/emulator/beam/external.c, OTP-29.1.1.
#[inline(always)]
fn push_term_task(stack: &mut WStack<'_>, command: u64, term: Term) {
    stack.push2(command, term.word());
}

// Port of WSTACK_PUSH2(s, ENC_LAST_ARRAY_ELEMENT+i-1, ptr), OTP-29.1.1.
#[inline(always)]
fn push_tuple_pointer_task(stack: &mut WStack<'_>, command: u64, pointer: u64) {
    stack.push2(command, pointer);
}

// Port of WSTACK_PUSH4(s, kptr, vptr, ENC_MAP_PAIR, size), OTP-29.1.1.
#[inline(always)]
fn push_flatmap_task(stack: &mut WStack<'_>, kptr: u64, vptr: u64, remaining: u64) {
    stack.push4(kptr, vptr, ENC_MAP_PAIR, remaining);
}

// Port of the `WSTACK_PUSH` / `WSTACK_PUSH2` calls that push a node, OTP-29.1.1.
#[inline(always)]
fn push_task(stack: &mut WStack<'_>, command: Option<u64>, term: Term) {
    match command {
        // Size-pass HASHMAP_NODE_OP is header-tagged: WSTACK_PUSH2(node, HASHMAP_NODE_OP).
        Some(HASHMAP_NODE_OP) => stack.push2(term.word(), HASHMAP_NODE_OP),
        Some(command) => stack.push2(command, term.word()),
        None => stack.push(term.word()),
    }
}

// Port of the saved integer WSTACK words in erts/emulator/beam/external.c (enc_term_int).
#[inline(always)]
fn pop_stack_small(stack: &mut WStack<'_>) -> usize {
    usize::try_from(stack.pop_word()).expect("WSTACK integer fits usize")
}

// Port of WSTACK_PUSH2(s, ptr, TERM_ARRAY_OP(remaining)), OTP-29.1.1.
#[inline(always)]
fn push_size_tuple_array(stack: &mut WStack<'_>, pointer: u64, remaining: usize) {
    stack.push2(pointer, term_array_op(remaining as u64));
}

/// Pop the next object of the size pass, resolving the operation words.
// Port of the pop section of erts/emulator/beam/external.c (encode_size_struct_int),
// OTP-29.1.1.
#[inline(always)]
fn size_pop(stack: &mut WStack<'_>) -> Result<Option<Term>, EncodeError> {
    if stack.is_empty() {
        return Ok(None);
    }
    let obj = stack.pop_word();
    if obj & 3 != 0 {
        return Ok(Some(term_from_bits(obj)));
    }
    match obj {
        LIST_TAIL_OP => {
            let tail = term_from_bits(stack.pop_word());
            if is_list_term(tail) {
                let (head, rest) = Cons::try_from(tail)
                    .map_err(|_| EncodeError::BadArg)?
                    .pair();
                stack.push2(rest.word(), LIST_TAIL_OP);
                Ok(Some(head))
            } else {
                Ok(Some(tail))
            }
        }
        HASHMAP_NODE_OP => {
            let node = term_from_bits(stack.pop_word());
            Ok(Some(push_hashmap_node_tasks(
                stack,
                node,
                Some(HASHMAP_NODE_OP),
                None,
            )?))
        }
        op if op == term_array_op(1) => Ok(Some(term_at_pointer(stack.pop_word()))),
        op => {
            let remaining = op >> 6;
            let pointer = stack.pop_word();
            stack.push2(pointer + 8, term_array_op(remaining - 1));
            Ok(Some(term_at_pointer(pointer)))
        }
    }
}

// Port of erts/emulator/beam/external.c:5812-5825 (HASHMAP_NODE_OP), OTP-29.1.1.
#[inline(always)]
fn push_hashmap_root_tasks(
    stack: &mut WStack<'_>,
    map: Term,
    node_command: u64,
    term_command: Option<u64>,
) -> Result<(), EncodeError> {
    let children = arinsal_term::MapNodeChildren::new(map).ok_or(EncodeError::BadArg)?;
    for child in children.rev() {
        let command = if matches!(child.classify(), TermKind::List | TermKind::Tuple) {
            Some(node_command)
        } else {
            term_command
        };
        push_task(stack, command, child);
    }
    Ok(())
}

// Port of erts/emulator/beam/external.c:3404-3419 (ENC_HASHMAP_NODE), OTP-29.1.1.
#[inline(always)]
fn push_hashmap_node_tasks(
    stack: &mut WStack<'_>,
    node: Term,
    node_command: Option<u64>,
    value_command: Option<u64>,
) -> Result<Term, EncodeError> {
    if node.classify() == TermKind::List {
        let (key, value) = arinsal_term::hashmap_leaf_pair(node).ok_or(EncodeError::BadArg)?;
        push_task(stack, value_command, value);
        return Ok(key);
    }
    let children = arinsal_term::MapNodeChildren::new(node).ok_or(EncodeError::BadArg)?;
    let mut children = children;
    let last = children.next().ok_or(EncodeError::BadArg)?;
    for child in children.rev() {
        push_task(stack, node_command, child);
    }
    let (key, value) = arinsal_term::hashmap_leaf_pair(last).ok_or(EncodeError::BadArg)?;
    push_task(stack, value_command, value);
    Ok(key)
}

#[inline(always)]
fn push_sorted_map_tasks(stack: &mut WStack<'_>, pairs: Vec<(Term, Term)>) {
    // Port of erts/emulator/beam/external.c:3491-3510 (ENC_PUSH_SORTED_MAP), OTP-29.1.1.
    for (key, value) in pairs.into_iter().rev() {
        push_term_task(stack, ENC_TERM, value);
        push_term_task(stack, ENC_TERM, key);
    }
}

struct MapSort {
    source: Vec<(Term, Term)>,
    destination: Vec<(Term, Term)>,
    width: usize,
    start: usize,
    left: usize,
    middle: usize,
    right: usize,
    output: usize,
}

impl MapSort {
    fn new(source: Vec<(Term, Term)>) -> Self {
        let len = source.len();
        Self {
            source,
            destination: vec![(Term::NIL, Term::NIL); len],
            width: 1,
            start: 0,
            left: 0,
            middle: 0,
            right: 0,
            output: 0,
        }
    }

    fn step(&mut self, budget: usize) -> usize {
        let len = self.source.len();
        let mut consumed = 0;
        while consumed < budget && self.width < len {
            if self.start >= len {
                std::mem::swap(&mut self.source, &mut self.destination);
                self.width = self.width.saturating_mul(2);
                self.start = 0;
                self.left = 0;
                self.middle = 0;
                self.right = 0;
                self.output = 0;
                continue;
            }
            if self.middle == self.start && self.output == self.start {
                self.middle = self.start.saturating_add(self.width).min(len);
                self.right = self
                    .start
                    .saturating_add(self.width.saturating_mul(2))
                    .min(len);
                self.left = self.start;
                self.output = self.start;
            }
            if self.output == self.right {
                self.start = self.right;
                self.middle = self.start;
                continue;
            }
            let right_index = self.middle + self.output - self.left;
            let take_left = self.left < self.middle
                && (right_index >= self.right
                    || exact_key_cmp(self.source[self.left].0, self.source[right_index].0) <= 0);
            let selected = if take_left {
                let pair = self.source[self.left];
                self.left += 1;
                pair
            } else {
                self.source[right_index]
            };
            self.destination[self.output] = selected;
            self.output += 1;
            consumed += 1;
        }
        consumed
    }

    fn is_done(&self) -> bool {
        self.width >= self.source.len()
    }

    fn finish(self) -> Vec<(Term, Term)> {
        self.source
    }
}

/// `TERM_TO_BINARY_LOOP_FACTOR`: bytes of encoding per reduction.
pub const TERM_TO_BINARY_LOOP_FACTOR: usize = 32;
const TERM_TO_BINARY_COMPRESS_CHUNK: usize = 1 << 18;
const CONTEXT_REDS: usize = 4000;

/// What one pass of `erts_term_to_binary_int` produced.
pub enum TtbStep {
    /// The result and the reductions to bump (`BUMP_REDS`).
    Done(Term, usize),
    /// The context ran out of reductions and must be exported.
    Yield,
    /// `THE_NON_VALUE` (SYSTEM_LIMIT or an encode error), with the reductions to bump.
    Failed(EncodeError, usize),
}

impl TtbContext {
    /// Releases the resources owned by a context when its stack copy finishes.
    // Port of erts/emulator/beam/external.c (ttb_context_destructor), OTP-29.1.1.
    #[inline(always)]
    fn cleanup(&mut self) {
        match self.state {
            // `TTBSize`: only `s.sc.wstack` can be saved.
            TtbState::Size => self.size.wstack = SavedWordStack::new(),
            // `TTBEncode`, `TTBCompress`: the result binaries.
            TtbState::Encode(_) | TtbState::Compress(_) => {
                self.release_encode();
            }
        }
        if self.iov.is_some() {
            self.iov = None;
        }
    }

    /// `context->alive == 0`: the result has left the context, which owns nothing more, so the
    /// stack context is abandoned without a destructor as erts abandons `c_buff`.
    pub fn is_released(&self) -> bool {
        matches!(self.state, TtbState::Size) && self.iov.is_none() && self.encode.map_sort.is_none()
    }

    /// The `TTBEncode` and `TTBCompress` cases of `ttb_context_destructor`.
    #[inline(never)]
    fn release_encode(&mut self) {
        self.state = TtbState::Size;
        self.size.wstack = SavedWordStack::new();
        self.encode.work = SavedWordStack::new();
    }
}

impl Drop for TtbContext {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Stack storage for the initial `TTBContext c_buff`; it is initialized at its final address
/// and has no drop glue for the context itself. A context moves out only when erts exports it.
pub struct TtbContextStorage {
    context: std::mem::MaybeUninit<TtbContext>,
    initialized: bool,
}

impl TtbContextStorage {
    /// Initialize the context fields in caller-owned stack storage.
    // Port of erts/emulator/beam/external.c (erts_term_to_binary_int), OTP-29.1.1.
    #[inline(always)]
    pub fn initialize(
        storage: &mut std::mem::MaybeUninit<Self>,
        options_term: Option<Term>,
        iovec: bool,
    ) -> Result<&mut Self, EncodeError> {
        // The one-argument BIFs pass the constant TERM_TO_BINARY_DFLAGS.
        let (dflags, level) = match options_term {
            None => (TERM_TO_BINARY_DFLAGS, 0),
            Some(opts) => parse_t2b_opts(opts)?,
        };
        Ok(raw::initialize_ttb_storage(storage, dflags, level, iovec))
    }

    /// The active context in its original stack or exported magic-binary storage.
    #[inline(always)]
    pub fn context_mut(&mut self) -> &mut TtbContext {
        raw::ttb_context_mut(self)
    }

    /// Transfer the initialized context into its magic binary on the first yield.
    #[inline]
    pub fn take(&mut self) -> TtbContext {
        raw::take_ttb_context(self)
    }

    /// Release resources without running a Rust destructor on the stack context.
    #[inline]
    pub fn cleanup(&mut self) {
        if self.initialized {
            self.context_mut().cleanup();
            self.initialized = false;
        }
    }
}

/// The `for (;;) switch (context->state)` loop of `erts_term_to_binary_int`: runs the passes
/// of the context with `chunk` units of work until the result is built or the work runs out.
// Port of erts/emulator/beam/external.c (erts_term_to_binary_int), OTP-29.1.1.
pub fn erts_term_to_binary_int<H: HeapAlloc>(
    heap: &mut H,
    term: Term,
    context: &mut TtbContext,
    reds: i64,
) -> TtbStep {
    // `Sint reds = ERTS_BIF_REDS_LEFT(p) * TERM_TO_BINARY_LOOP_FACTOR; initial_reds = reds;`:
    // one counter that the passes decrement; the caller bumps what they used.
    let initial_reds = reds;
    let mut reds = reds;
    // `BUMP_REDS(p, (initial_reds - reds) / TERM_TO_BINARY_LOOP_FACTOR)`.
    macro_rules! used_reds {
        () => {
            ((initial_reds - reds) / TERM_TO_BINARY_LOOP_FACTOR as i64) as usize
        };
    }
    loop {
        match &mut context.state {
            TtbState::Size => {
                let dflags = context.size.dflags;
                let size = match encode_size_struct_int(
                    Some(&mut context.size),
                    None,
                    term,
                    dflags,
                    reds,
                    1, // VERSION_MAGIC
                ) {
                    Ok(pass) if pass.done => {
                        reds = pass.reds;
                        pass.result
                    }
                    Ok(_) => return TtbStep::Yield,
                    Err(error) => return TtbStep::Failed(error, used_reds!()),
                };
                // The LOCAL_EXT headers of nested fun encodes come on top of the sized result.
                let total = size + context.size.local_headers;
                let level = context.level;
                let vlen = context.size.vlen;
                let fragment_size = context.size.fragment_size;
                let mut fragments = 1;
                if vlen >= 0 {
                    let total_size = total + context.size.extra_size;
                    fragments = (total_size - 1) / fragment_size + 1;
                } else if size <= ERL_ONHEAP_BINARY_LIMIT {
                    // Finish in one go, BUMP_REDS(p, 1).
                    return match erts_term_to_binary_simple(heap, term, total, level, dflags) {
                        Ok(value) => TtbStep::Done(value, 1),
                        Err(error) => TtbStep::Failed(error, used_reds!()),
                    };
                }
                // erts_bin_nrml_alloc(size): the encode pass writes into orig_bytes.
                let mut result_bin = RefcBinary::new_uninit(total);
                // `result_bin->orig_bytes[0] = (byte)VERSION_MAGIC`.
                Ep::from_word(result_bin.orig_bytes() as u64).put_int8(VERSION_MAGIC);
                if vlen >= 0 {
                    let vlen = vlen as usize + 3 * fragments;
                    let sz = dist::erts_ttb_iov_size(true, vlen, fragments);
                    let data = result_bin.orig_bytes() as usize;
                    // `ctx->cptr = &result_bin->orig_bytes[0]`.
                    context.iov = Some(Box::new(T2bVec {
                        block: raw::T2bVecBlock::alloc(sz, vlen),
                        ec: dist::TtbDistEncodeContext::new(0, true, vlen, fragment_size, data),
                    }));
                }
                // Next state immediately, no need to export context.
                context.state = TtbState::Encode(result_bin);
            }
            TtbState::Encode(result_bin) => {
                let bytes = result_bin.orig_bytes();
                let data = bytes as usize..bytes as usize + result_bin.len();
                let bytes = Ep::from_word(bytes as u64);
                let dflags = context.dflags;
                let mut ec = EncodeCtx {
                    ec: &mut context.encode,
                    iov: context.iov.as_deref_mut().map(|vec| dist::DistIovSink {
                        ctx: &mut vec.ec,
                        meta: vec.block.meta(data),
                        base: bytes,
                    }),
                };
                let endp =
                    match enc_term_int(Some(&mut ec), None, term, bytes.add(1), dflags, None, reds)
                    {
                        Ok(pass) if pass.done => {
                            reds = pass.reds;
                            pass.ep
                        }
                        Ok(_) => return TtbStep::Yield,
                        Err(error) => return TtbStep::Failed(error, used_reds!()),
                    };
                let real_size = endp.offset_from(bytes);
                debug_assert!(real_size <= result_bin.len());
                let tmp = result_bin.bytes().as_ptr() as usize;
                result_bin.realloc(real_size);
                let realloc_offset = (result_bin.bytes().as_ptr() as usize).wrapping_sub(tmp);
                let level = context.level;
                let bump = used_reds!();
                if level == 0 || real_size < 6 {
                    // return_normal: `context->s.ec.result_bin = NULL`.
                    let TtbState::Encode(result_bin) =
                        std::mem::replace(&mut context.state, TtbState::Size)
                    else {
                        unreachable!("TTBEncode owns the result binary")
                    };
                    if let Some(vec) = context.iov.take() {
                        // `ctx->iov`.
                        let value = return_normal_iov(heap, *vec, result_bin, realloc_offset);
                        return TtbStep::Done(value, bump);
                    }
                    let bit_len = result_bin.len() * 8;
                    let value = TermBuilder::new(heap).refc_binary(result_bin, bit_len);
                    return TtbStep::Done(value, bump);
                }
                // Continue with compression...
                let TtbState::Encode(source) =
                    std::mem::replace(&mut context.state, TtbState::Size)
                else {
                    unreachable!("TTBEncode owns the result binary")
                };
                let stream = Compress::new(Compression::new(u32::from(level)), true);
                let mut destination = RefcBinary::new_uninit(real_size);
                destination.bytes_mut_unique().expect("private destination")[0] = 131;
                context.state = TtbState::Compress(TtbCompressContext {
                    stream,
                    source,
                    destination,
                });
            }
            TtbState::Compress(compress) => {
                let encode_reds = used_reds!();
                let reds_left = (initial_reds as usize / TERM_TO_BINARY_LOOP_FACTOR)
                    .saturating_sub(encode_reds);
                let max = reds_left * TERM_TO_BINARY_COMPRESS_CHUNK / CONTEXT_REDS;
                let TtbCompressContext {
                    stream,
                    source,
                    destination,
                } = compress;
                let input = &source.bytes()[1..];
                let output = destination.bytes_mut_unique().expect("private destination");
                let input_at = stream.total_in() as usize;
                let output_at = 6 + stream.total_out() as usize;
                let mut count = (output.len() - output_at).min(TERM_TO_BINARY_COMPRESS_CHUNK);
                if max < count {
                    count = max + 1;
                }
                let status = stream.compress(
                    &input[input_at..],
                    &mut output[output_at..output_at + count],
                    FlushCompress::Finish,
                );
                let end = 6 + stream.total_out() as usize;
                let compressed = match status {
                    Ok(Status::StreamEnd) => {
                        output[1] = 80;
                        output[2..6].copy_from_slice(&(input.len() as u32).to_be_bytes());
                        true
                    }
                    Ok(Status::Ok) if end < output.len() => return TtbStep::Yield,
                    _ => false,
                };
                let bump =
                    encode_reds + (end - output_at) * CONTEXT_REDS / TERM_TO_BINARY_COMPRESS_CHUNK;
                let TtbState::Compress(TtbCompressContext {
                    stream,
                    source,
                    mut destination,
                }) = std::mem::replace(&mut context.state, TtbState::Size)
                else {
                    unreachable!("TTBCompress owns both binaries");
                };
                drop(stream);
                context.iov = None;
                let binary = if compressed {
                    destination.realloc(end);
                    drop(source);
                    destination
                } else {
                    drop(destination);
                    source
                };
                let bit_len = binary.len() * 8;
                let value = TermBuilder::new(heap).refc_binary(binary, bit_len);
                return TtbStep::Done(value, bump);
            }
        }
    }
}

/// The I/O vector of a `term_to_iovec` encode: the `ERTS_ALC_T_T2B_VEC` block and the
/// `TTBEncodeContext` fields that address it (`iov`, `binv`, `termv`, `fragment_eiovs`, `vlen`,
/// `frag_ix`, `cptr`).
// Port of erts/emulator/beam/dist.h (TTBEncodeContext), external.c (erts_ttb_iov_init),
// OTP-29.1.1.
struct T2bVec {
    block: raw::T2bVecBlock,
    ec: dist::TtbDistEncodeContext,
}

/// The `ctx->iov` branch of `return_normal`: a list with one bitstring per used element,
/// the referenced input bitstrings reused or shrunk, the own elements sub bitstrings of one
/// speculative BinRef to `result_bin`, which is linked only when one of them uses it.
// Port of erts/emulator/beam/external.c (erts_term_to_binary_int, return_normal), OTP-29.1.1.
fn return_normal_iov<H: HeapAlloc>(
    heap: &mut H,
    vec: T2bVec,
    result_bin: RefcBinary,
    realloc_offset: usize,
) -> Term {
    let T2bVec { block, ec, .. } = vec;
    let vlen = ec.vlen();
    let fragments = ec.fragments();
    debug_assert!(vlen >= 3 * fragments);
    let orig = result_bin.bytes().as_ptr() as usize;
    let mut builder = TermBuilder::new(heap);
    builder.iovec_list(
        result_bin,
        (2..vlen).rev().filter_map(|ix| {
            let (base, len, term) = block.slot(ix);
            // An empty slot for a header.
            (base != 0).then(|| {
                if term.is_non_value() {
                    arinsal_term::IovecSegment::Own {
                        offset: base.wrapping_add(realloc_offset) - orig,
                        len,
                    }
                } else {
                    arinsal_term::IovecSegment::Term { term, len }
                }
            })
        }),
        vlen - 2 * fragments,
    )
}

/// `TTBSizeContext`: the state of `encode_size_struct_int` across a yield, and for
/// `term_to_iovec` and the dist size pass the I/O vector counts (`vlen >= 0`).
// Port of erts/emulator/beam/dist.h (TTBSizeContext), OTP-29.1.1.
pub struct TtbSizeContext {
    dflags: u64,
    fragment_size: usize,
    /// Where the previous referenced binary ended.
    last_result: usize,
    /// Bytes of referenced binaries, which are not in the output buffer.
    extra_size: usize,
    /// `ctx->result` saved at a yield.
    result: usize,
    /// `ctx->obj` saved at a yield; `Some` exactly while the work stack is saved
    /// (`ctx->wstack.wstart != NULL`).
    obj: Option<Term>,
    /// The saved work stack (`WSTACK_SAVE`).
    wstack: SavedWordStack,
    /// I/O vector elements; `-1` without an I/O vector.
    vlen: isize,
    /// The `LOCAL_EXT` headers of the nested `enc_term` calls of funs, which erts does not size.
    local_headers: usize,
}

impl TtbSizeContext {
    /// `ERTS_INIT_TTBSizeContext(ctx, flags)`.
    // Port of erts/emulator/beam/dist.h (ERTS_INIT_TTBSizeContext), OTP-29.1.1.
    #[inline(always)]
    pub fn new(dflags: u64) -> Self {
        Self {
            dflags,
            fragment_size: usize::MAX,
            last_result: 0,
            extra_size: 0,
            result: 0,
            obj: None,
            wstack: SavedWordStack::new(),
            vlen: -1,
            local_headers: 0,
        }
    }
}

/// `TTBEncodeContext`: the state of `enc_term_int` across a yield.
// Port of erts/emulator/beam/dist.h (TTBEncodeContext), OTP-29.1.1.
struct TtbEncodeContext {
    /// `ctx->wstack`: the saved work stack (`WSTACK_SAVE`); saved exactly while the walk yields.
    work: SavedWordStack,
    /// `ctx->obj` saved at a yield; the non-value resumes in the outer loop.
    obj: Term,
    /// `ctx->ep` saved at a yield.
    ep: u64,
    /// `map_array`, `next_map_element` and `ycf_yield_state` of a deterministic map sort.
    map_sort: Option<Box<MapSort>>,
    /// `ctx->continue_make_lext_hash`: the walk is done and the `LOCAL_EXT` hash yielded.
    continue_make_lext_hash: bool,
    /// `ctx->lext_hash`: where the 32-bit `LOCAL_EXT` hash goes.
    lext_hash: u64,
    /// `ctx->lext_vlen`: the I/O vector element the `LOCAL_EXT` hash starts at.
    lext_vlen: usize,
    /// `ctx->lext_state`.
    lext_state: LextState,
}

/// `union { ErtsBlockHashState block; ErtsIovBlockHashState iov_block; } lext_state`.
// Port of erts/emulator/beam/dist.h (TTBEncodeContext.lext_state), OTP-29.1.1.
enum LextState {
    /// Not started.
    Unset,
    Block(BlockHashWalk),
    IovBlock(IovBlockHashWalk),
}

impl TtbEncodeContext {
    /// `ERTS_INIT_TTBEncodeContext`.
    // Port of erts/emulator/beam/dist.h (ERTS_INIT_TTBEncodeContext), OTP-29.1.1.
    #[inline(always)]
    fn new() -> Self {
        Self {
            work: SavedWordStack::new(),
            obj: Term::NON_VALUE,
            ep: 0,
            map_sort: None,
            continue_make_lext_hash: false,
            lext_hash: 0,
            lext_vlen: 0,
            lext_state: LextState::Unset,
        }
    }
}

/// The `TTBEncodeContext *ctx` that `enc_term_int` receives: the walk saved across a yield and,
/// for `term_to_iovec` and the dist encoder, the I/O vector (`ctx->iov`, `ctx->cptr`,
/// `ctx->vlen`), which erts keeps in the same struct.
// Port of erts/emulator/beam/dist.h (TTBEncodeContext), OTP-29.1.1.
pub(crate) struct EncodeCtx<'a, 'b> {
    ec: &'a mut TtbEncodeContext,
    iov: Option<dist::DistIovSink<'b>>,
}

/// `TTBCompressContext`: the zlib stream of the `TTBCompress` state across a yield.
// Port of erts/emulator/beam/external.c (TTBCompressContext), OTP-29.1.1.
struct TtbCompressContext {
    stream: Compress,
    source: RefcBinary,
    destination: RefcBinary,
}

/// `TTBContext.state` with the members of its union.
enum TtbState {
    /// `TTBSize`: the walk is sizing the term.
    Size,
    /// `TTBEncode` into `s.ec.result_bin`, a refc binary of the sized length.
    Encode(RefcBinary),
    /// `TTBCompress`: `s.cc.result_bin` (the plain encoding) and `s.cc.destination_bin`.
    Compress(TtbCompressContext),
}

/// `TTBContext`: the state of one `term_to_binary` call, which lives on the caller's stack and
/// is copied into a magic binary only when the call yields.
// Port of erts/emulator/beam/external.c (TTBContext), OTP-29.1.1.
pub struct TtbContext {
    /// `TTBContext.state`.
    state: TtbState,
    dflags: u64,
    /// The zlib level; 0 encodes without compression.
    level: u8,
    size: TtbSizeContext,
    encode: TtbEncodeContext,
    /// `s.ec.iov`: the I/O vector block of a `term_to_iovec` encode (`ERTS_ALC_T_T2B_VEC`).
    iov: Option<Box<T2bVec>>,
}

/// `erts_term_to_binary_simple`: the whole encoding fits an on-heap binary, so it is encoded
/// in one go into a binary allocated with the sized length and shrunk to the bytes written.
// Port of erts/emulator/beam/external.c (erts_term_to_binary_simple), OTP-29.1.1.
fn erts_term_to_binary_simple<H: HeapAlloc>(
    heap: &mut H,
    term: Term,
    size: usize,
    level: u8,
    dflags: u64,
) -> Result<Term, EncodeError> {
    if level != 0 {
        let mut buf = [0u8; 256];
        let mut tmp;
        let bytes: &mut [u8] = if buf.len() < size {
            tmp = vec![0u8; size];
            &mut tmp
        } else {
            &mut buf
        };
        let base = Ep::new(bytes, 0);
        let endp = enc_term(None, term, base, dflags, None)?;
        let real_size = endp.offset_from(base);
        assert!(
            real_size <= size,
            "erts_term_to_binary_simple: buffer overflow: {} byte(s)",
            real_size - size
        );
        // Don't compress if compression actually increases the size: zlib gets no more out
        // buffer than the uncompressed format minus the 5 bytes of the COMPRESSED tag.
        let dest_len = real_size.saturating_sub(5);
        let (bin, out_bytes) = raw::erts_new_binary_bytes(heap, real_size + 1);
        out_bytes[0] = VERSION_MAGIC;
        let mut compressor = Compress::new(Compression::new(u32::from(level)), true);
        let compressed = out_bytes.get_mut(6..6 + dest_len).is_some_and(|dest| {
            matches!(
                compressor.compress(&bytes[..real_size], dest, FlushCompress::Finish),
                Ok(Status::StreamEnd)
            )
        });
        let final_size = if compressed {
            out_bytes[1] = COMPRESSED;
            out_bytes[2..6].copy_from_slice(&(real_size as u32).to_be_bytes());
            compressor.total_out() as usize + 6
        } else {
            out_bytes[1..=real_size].copy_from_slice(&bytes[..real_size]);
            real_size + 1
        };
        return Ok(raw::shrink_binary_term(bin, final_size));
    }
    let (bin, bytes) = raw::erts_new_binary(heap, size);
    let endp = enc_term(None, term, bytes.put_int8(VERSION_MAGIC), dflags, None)?;
    let real_size = endp.offset_from(bytes);
    assert!(
        real_size <= size,
        "erts_term_to_binary_simple: buffer overflow: {} byte(s)",
        real_size - size
    );
    Ok(raw::shrink_binary_term(bin, real_size))
}

/// `enc_term`: `enc_term_int` without a context, which writes the `LOCAL_EXT` header and its
/// hash over the encoded term in one go.
// Port of erts/emulator/beam/external.c (enc_term), OTP-29.1.1.
#[inline(always)]
fn enc_term(
    acmp: Option<&dist::ErtsAtomCacheMap>,
    obj: Term,
    ep: Ep,
    dflags: u64,
    off_heap: Option<&mut usize>,
) -> Result<Ep, EncodeError> {
    let pass = enc_term_int(None, acmp, obj, ep, dflags, off_heap, i64::MAX)?;
    debug_assert!(pass.done);
    Ok(pass.ep)
}

/// Encode one term with the default `term_to_binary/1` options without running its BIF body.
///
/// Port of erts/emulator/beam/external.c (`erts_encode_ext`, `erts_encode_ext_size`), OTP-29.1.1.
pub fn encode_term_to_binary(term: Term) -> Result<Vec<u8>, EncodeError> {
    let size = erts_encode_ext_size(term)?;
    let mut out = vec![0u8; size];
    let base = Ep::new(&mut out, 0);
    let endp = enc_term(
        None,
        term,
        base.put_int8(VERSION_MAGIC),
        TERM_TO_BINARY_DFLAGS,
        None,
    )?;
    let written = endp.offset_from(base);
    out.truncate(written);
    Ok(out)
}

/// `enc_pid`: `enc_internal_pid` / `enc_external_pid`.
// Port of erts/emulator/beam/external.c:2967-3030 (enc_internal_pid, enc_external_pid,
// enc_pid), OTP-29.1.1.
fn enc_pid(table: Atoms<'_>, pid: Term, ep: Ep, dflags: u64) -> Result<Ep, EncodeError> {
    let mut ep = ep.put_int8(88);
    let (number, serial, creation) = if let Some((number, serial)) = pid.as_pid() {
        let creation = if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
            // INTERNAL_LOCAL_NODE
            ep = ep.put_int8(106);
            0
        } else {
            let (sysname, creation) = arinsal_term::this_node();
            ep = enc_atom(table, sysname, ep, dflags);
            creation
        };
        (number, serial, creation)
    } else {
        let (number, serial) = pid.external_pid_number_serial();
        let (sysname, creation) = pid.external_node_name_creation();
        ep = enc_atom(table, sysname, ep, dflags);
        (number, serial, creation)
    };
    ep = ep.put_int32(number);
    ep = ep.put_int32(serial);
    Ok(ep.put_int32(creation))
}

/// `encode_pid_size`: `encode_internal_pid_size` / `encode_external_pid_size`.
// Port of erts/emulator/beam/external.c:5529-5555 (encode_pid_size), OTP-29.1.1.
fn encode_pid_size(table: Atoms<'_>, pid: Term, dflags: u64) -> Result<usize, EncodeError> {
    let nlen = if pid.as_pid().is_some() {
        if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
            1
        } else {
            atom_size_in(table, arinsal_term::this_node().0, dflags)?
        }
    } else {
        atom_size_in(table, pid.external_node_name_creation().0, dflags)?
    };
    Ok(1 + nlen + 4 + 4 + 4)
}

/// `PORT_DEF` / `EXTERNAL_PORT_DEF` of `enc_term_int`.
// Port of erts/emulator/beam/external.c:3670-3704 (enc_term_int, PORT_DEF), OTP-29.1.1.
fn enc_port(table: Atoms<'_>, port: Term, ep: Ep, dflags: u64) -> Ep {
    let mut ep = ep.put_int8(120);
    let (number, creation) = if let Some(number) = port.as_port() {
        let creation = if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
            // INTERNAL_LOCAL_NODE
            ep = ep.put_int8(106);
            0
        } else {
            let (sysname, creation) = arinsal_term::this_node();
            ep = enc_atom(table, sysname, ep, dflags);
            creation
        };
        (number, creation)
    } else {
        let (sysname, creation) = port.external_node_name_creation();
        ep = enc_atom(table, sysname, ep, dflags);
        (port.external_port_number(), creation)
    };
    ep = ep.put_int64(number);
    ep.put_int32(creation)
}

/// `PORT_DEF` / `EXTERNAL_PORT_DEF` of `encode_size_struct_int`.
// Port of erts/emulator/beam/external.c:5680-5695 (encode_size_struct_int, PORT_DEF),
// OTP-29.1.1.
fn encode_port_size(table: Atoms<'_>, port: Term, dflags: u64) -> Result<usize, EncodeError> {
    let nlen = if port.as_port().is_some() {
        if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
            1
        } else {
            atom_size_in(table, arinsal_term::this_node().0, dflags)?
        }
    } else {
        atom_size_in(table, port.external_node_name_creation().0, dflags)?
    };
    Ok(1 + nlen + 8 + 4)
}

/// `EXTERNAL_REF_DEF` of `enc_term_int`.
// Port of erts/emulator/beam/external.c:3610-3624, 3654-3669 (enc_term_int,
// EXTERNAL_REF_DEF), OTP-29.1.1.
fn enc_external_ref(table: Atoms<'_>, obj: Term, ep: Ep, dflags: u64) -> Ep {
    let mut ep = ep.put_int8(90);
    let (ref_num, i) = obj.external_ref_numbers_n();
    ep = ep.put_int16(i as u16);
    let (sysname, creation) = obj.external_node_name_creation();
    ep = enc_atom(table, sysname, ep, dflags);
    ep = ep.put_int32(creation);
    for num in &ref_num[..i] {
        ep = ep.put_int32(*num);
    }
    ep
}

/// `REF_DEF` of `encode_size_struct_int`: an internal reference read in place.
// Port of erts/emulator/beam/external.c:5662-5679 (encode_size_struct_int, REF_DEF), OTP-29.1.1.
#[inline(never)]
fn internal_ref_size(table: Atoms<'_>, obj: Term, dflags: u64) -> Result<usize, EncodeError> {
    let (_, i) = obj.internal_ref_numbers_n();
    let nlen = if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
        1
    } else {
        atom_size_in(table, arinsal_term::this_node().0, dflags)?
    };
    Ok(1 + 2 + nlen + 4 + 4 * i)
}

/// `REF_DEF` of `enc_term_int`: `NEWER_REFERENCE_EXT` of an internal reference read in place.
// Port of erts/emulator/beam/external.c:3626-3667 (enc_term_int, REF_DEF), OTP-29.1.1.
#[inline(never)]
fn enc_internal_ref(table: Atoms<'_>, term: Term, ep: Ep, dflags: u64) -> Ep {
    let mut ep = ep.put_int8(90);
    term.save_magic_ref();
    let (ref_num, i) = term.internal_ref_numbers_n();
    ep = ep.put_int16(i as u16);
    let creation = if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
        // INTERNAL_LOCAL_NODE
        ep = ep.put_int8(106);
        0
    } else {
        let (sysname, creation) = arinsal_term::this_node();
        ep = enc_atom(table, sysname, ep, dflags);
        creation
    };
    ep = ep.put_int32(creation);
    for num in &ref_num[..i] {
        ep = ep.put_int32(*num);
    }
    ep
}

/// What `encode_size_struct_int` returns: whether it finished, `*reds` and `*res`.
// Port of erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
struct SizePass {
    done: bool,
    /// `*reds`.
    reds: i64,
    /// `*res`.
    result: usize,
}

/// `encode_size_struct_int`: size the term with `r` yield counts, a loop over a frame-local
/// work stack; on running out of counts only the stack, the pending object and the size so far
/// are saved into the context. Returns whether the pass finished.
///
/// One out-of-line function shared by every caller (`erts_encode_ext_size_2`,
/// `erts_encode_ext_size_ets`, the `term_to_binary` and dist size passes), as the `static`
/// function of `external.c` that beam.smp keeps out of line: the walker's code and its tag
/// dispatch do not move with the code of whichever BIF calls it.
// Port of erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
#[inline(never)]
fn encode_size_struct_int(
    mut ctx: Option<&mut TtbSizeContext>,
    acmp: Option<&dist::ErtsAtomCacheMap>,
    mut obj: Term,
    dflags: u64,
    reds: i64,
    mut result: usize,
) -> Result<SizePass, EncodeError> {
    let mut default = WStackDefault::new();
    let mut stack = WStack::declare(&mut default);
    let table = Atoms { acmp };
    macro_rules! add {
        ($size:expr) => {{
            result += $size;
        }};
    }
    let mut r = 0;
    // `int vlen = -1; ... vlen = ctx->vlen;`: a local of the walk, written back to the ctx at
    // yield and at the end; `vlen < 0` is a size pass without an I/O vector.
    let mut vlen: isize = -1;
    match ctx.as_deref_mut() {
        None => {
            if dflags & DFLAG_LOCAL_EXT != 0 {
                result += 5;
            }
        }
        Some(context) => {
            // Port of erts/emulator/beam/external.c:5593 (encode_size_struct_int), OTP-29.1.1.
            stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
            r = reds;
            vlen = context.vlen;
            match context.obj.take() {
                None => {
                    context.last_result = result;
                    if dflags & DFLAG_LOCAL_EXT != 0 {
                        result += 5;
                        if vlen >= 0 {
                            vlen += 1;
                        }
                    }
                }
                Some(saved) => {
                    // Restore the saved stack.
                    stack.restore(&mut context.wstack);
                    result = context.result;
                    obj = saved;
                }
            }
        }
    }
    loop {
        if let Some(context) = ctx.as_deref_mut() {
            r -= 1;
            if r <= 0 {
                context.obj = Some(obj);
                context.result = result;
                context.vlen = vlen;
                stack.save(&mut context.wstack);
                return Ok(SizePass {
                    done: false,
                    reds: 0,
                    result,
                });
            }
        }
        match tag_val_def(obj) {
            TagValDef::Nil => result += 1,
            TagValDef::Atom => result += atom_size_in(table, atom_val(obj), dflags)?,
            TagValDef::Small => result += small_size(signed_val(obj)),
            TagValDef::Big => result += bignum_size(obj)?,
            TagValDef::List => {
                let Some(cons) = Cons::list_val(obj) else {
                    unreachable!("list tag")
                };
                let (len, is_string) = external_string_prefix(obj, cons);
                r -= (len / 2) as i64;
                if is_string {
                    result += len + 2 + 1;
                } else {
                    result += 5;
                    let (head, rest) = cons.pair();
                    stack.push2(rest.word(), LIST_TAIL_OP);
                    obj = head;
                    continue;
                }
            }
            TagValDef::Tuple => {
                let tuple = Tuple::try_from(obj).map_err(|_| EncodeError::BadArg)?;
                let arity = tuple.arity();
                result += if arity <= 0xff { 2 } else { 5 };
                if arity > 1 {
                    let pointer = tuple.element_pointer(1).ok_or(EncodeError::BadArg)?;
                    push_size_tuple_array(&mut stack, pointer, arity - 1);
                }
                if let Some(first) = tuple.get(0) {
                    obj = first;
                    continue;
                }
            }
            TagValDef::Float => {
                result += if dflags & DFLAG_NEW_FLOATS == 0 {
                    32
                } else {
                    9
                };
            }
            TagValDef::Bitstring => {
                // Port of erts/emulator/beam/external.c (encode_size_struct_int,
                // BITSTRING_DEF), OTP-29.1.1.
                let pinned = erts_pin_bitstring(obj);
                let size = pinned.size;
                let wire_size = size.wrapping_add(7) >> 3;
                if wire_size >= u32::MAX as usize {
                    return Err(EncodeError::SystemLimit);
                }
                // `copy_payload = size <= ERL_ONHEAP_BITS_LIMIT || BIT_OFFSET(offset) != 0 ||
                // vlen < 0`: only a dist encode (`vlen >= 0`) references a large aligned refc
                // payload in the I/O vector.
                let copy_payload =
                    size <= ERL_ONHEAP_BITS_LIMIT || !pinned.offset.is_multiple_of(8) || vlen < 0;
                // `(dflags & DFLAG_ETS_COMPRESSED) && (br != NULL)`
                if pinned.is_off_heap() && dflags & DFLAG_ETS_COMPRESSED != 0 {
                    result += 1 + BIN_REF_BYTES;
                    if raw::ets_bitstring_internal_tag(obj, pinned) == BITSTRING_INTERNAL_REF {
                        result += SUB_BITS_BYTES;
                    }
                } else {
                    let tail_bits = size % 8;
                    result += if tail_bits == 0 { 1 + 4 } else { 1 + 4 + 1 };
                    if copy_payload {
                        result += wire_size;
                    } else if let Some(context) = ctx.as_deref_mut() {
                        let csz = result - context.last_result;
                        context.last_result = result;
                        // Trailing bits, if any.
                        result += usize::from(tail_bits != 0);
                        let size = size / 8;
                        vlen +=
                            (2 + csz / MAX_SYSIOVEC_IOVLEN + size / MAX_SYSIOVEC_IOVLEN) as isize;
                        context.extra_size += size;
                    }
                }
            }
            TagValDef::Map => {
                let checked = arinsal_maps::checked_map(obj).map_err(|_| EncodeError::BadArg)?;
                match checked.kind() {
                    arinsal_maps::CheckedMapKind::Flatmap(_) => {
                        let size = checked.size();
                        add!(5);
                        if size > 0 {
                            let (kptr, vptr, n) =
                                raw::flatmap_key_value_ptrs(obj).ok_or(EncodeError::BadArg)?;
                            debug_assert_eq!(n, size);
                            // WSTACK_PUSH4(values, TERM_ARRAY_OP(size), keys, TERM_ARRAY_OP(size))
                            stack.push4(
                                vptr as u64,
                                term_array_op(n as u64),
                                kptr as u64,
                                term_array_op(n as u64),
                            );
                        }
                    }
                    arinsal_maps::CheckedMapKind::Hashmap(_) => {
                        let children =
                            arinsal_term::MapNodeChildren::new(obj).ok_or(EncodeError::BadArg)?;
                        if children.is_head() {
                            add!(5);
                        }
                        push_hashmap_root_tasks(&mut stack, obj, HASHMAP_NODE_OP, None)?;
                    }
                }
            }
            TagValDef::Pid | TagValDef::ExternalPid => add!(encode_pid_size(table, obj, dflags)?),
            TagValDef::Ref if dflags & DFLAG_ETS_COMPRESSED != 0 && obj.is_magic_ref() => {
                result += 1 + MAGIC_REF_BYTES;
            }
            TagValDef::Ref => add!(internal_ref_size(table, obj, dflags)?),
            TagValDef::Port | TagValDef::ExternalPort => {
                add!(encode_port_size(table, obj, dflags)?)
            }
            TagValDef::ExternalRef => {
                // Port of erts/emulator/beam/external.c:5654-5661 (EXTERNAL_REF_DEF), OTP-29.1.1.
                let nlen = atom_size_in(table, obj.external_node_name_creation().0, dflags)?;
                let (_, i) = obj.external_ref_numbers_n();
                add!(1 + 2 + nlen + 4 + 4 * i);
            }
            TagValDef::Fun => {
                let fun = fun_view(&obj).ok_or(EncodeError::BadArg)?;
                match &fun {
                    FunRef::Export { entry } => {
                        add!(
                            1 + atom_size_in(table, entry.module(), dflags)?
                                + atom_size_in(table, entry.function(), dflags)?
                                + small_size(i64::from(entry.arity()))
                        );
                        // Port of external.c EXPORT_EXT: the arity is emitted by a nested enc_term.
                        if dflags & DFLAG_LOCAL_EXT != 0
                            && let Some(context) = ctx.as_deref_mut()
                        {
                            context.local_headers += 5;
                        }
                    }
                    FunRef::Local { entry, free_vars } => {
                        add!(
                            1 + 4
                                + 1
                                + 16
                                + 4
                                + 4
                                + atom_size_in(table, entry.module, dflags)?
                                + small_size(i64::from(entry.old_index))
                                + small_size(i64::from(entry.old_uniq))
                        );
                        // Port of external.c FUN_DEF: old_index and old_uniq use nested enc_term.
                        if dflags & DFLAG_LOCAL_EXT != 0
                            && let Some(context) = ctx.as_deref_mut()
                        {
                            context.local_headers += 10;
                        }
                        // Port of external.c FUN_DEF: `erts_init_process_id` is the creator pid.
                        result += encode_pid_size(
                            table,
                            arinsal_term::ptab::erts_init_process_id(),
                            dflags,
                        )?;
                        // `funp->env`.
                        let env = free_vars.as_ptr();
                        let free = free_vars.len();
                        if free > 1 {
                            stack.push2(
                                env.wrapping_add(1) as u64,
                                term_array_op((free - 1) as u64),
                            );
                        }
                        if free != 0 {
                            obj = term_at_pointer(env as u64);
                            continue;
                        }
                    }
                }
            }
            TagValDef::Record => {
                let record = record_view(&obj).ok_or(EncodeError::BadArg)?;
                let mut size = 1
                    + 4
                    + 1
                    + atom_size_in(table, record.module(), dflags)?
                    + atom_size_in(table, record.name(), dflags)?;
                for index in 0..record.len() {
                    let sorted = record.sorted_index(index).ok_or(EncodeError::BadArg)?;
                    size = size
                        .checked_add(atom_size_in(
                            table,
                            record.key(sorted).ok_or(EncodeError::BadArg)?,
                            dflags,
                        )?)
                        .ok_or(EncodeError::SystemLimit)?;
                }
                add!(size);
                // `values = instance->values`.
                let values = raw::record_values(obj);
                let size = record.len();
                if size > 1 {
                    stack.push2(values + 8, term_array_op((size - 1) as u64));
                }
                if size != 0 {
                    obj = term_at_pointer(values);
                    continue;
                }
            }
            _ => return Err(EncodeError::BadArg),
        }
        match size_pop(&mut stack)? {
            Some(next) => obj = next,
            None => break,
        }
    }
    if let Some(context) = ctx {
        r = r.max(0);
        if vlen >= 0 {
            let csz = result - context.last_result;
            if csz != 0 {
                vlen += (csz / MAX_SYSIOVEC_IOVLEN + 1) as isize;
            }
            context.vlen = vlen;
        }
    }
    Ok(SizePass {
        done: true,
        reds: r,
        result,
    })
}

/// What `enc_term_int` returns: whether it finished (0) or yielded (-1), `*reds` and `*res`.
// Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
struct EncodePass {
    done: bool,
    reds: i64,
    ep: Ep,
}

/// `enc_term_int`: one out-of-line function shared by every encoder (`erts_term_to_binary_int`
/// and `_simple`, `erts_encode_ext`, `erts_encode_ext_ets`, the dist encoder), as the `static`
/// function of `external.c` that beam.smp keeps out of line: its tag dispatch does not move with
/// the code of whichever caller it would otherwise be inlined into.
// Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
#[inline(never)]
fn enc_term_int(
    mut ctx: Option<&mut EncodeCtx<'_, '_>>,
    acmp: Option<&dist::ErtsAtomCacheMap>,
    obj: Term,
    mut ep: Ep,
    dflags: u64,
    mut off_heap: Option<&mut usize>,
    mut r: i64,
) -> Result<EncodePass, EncodeError> {
    let table = Atoms { acmp };
    // The stack, the object and `ep` live in locals so that the output writes cannot alias
    // them; erts keeps them in registers (`DECLARE_WSTACK`, `obj`, `ep`).
    let mut default = WStackDefault::new();
    let mut stack = WStack::declare(&mut default);
    let mut term = obj;
    let mut use_iov = false;
    // Where the `LOCAL_EXT` hash goes.
    let mut lext_hash = Ep::from_word(0);
    // `map_array` of a deterministic map sort.
    let mut map_sort = None;
    // `goto continue_make_lext_hash_*`: the walk finished before the hash yielded.
    let mut continue_make_lext_hash = false;
    // Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
    'start: {
        if let Some(context) = ctx.as_deref_mut() {
            stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
            use_iov = context.iov.is_some();
            if context.ec.work.is_saved() {
                // Restore saved stacks and byte pointer.
                stack.restore(&mut context.ec.work);
                ep = Ep::from_word(context.ec.ep);
                term = context.ec.obj;
                map_sort = context.ec.map_sort.take();
                lext_hash = Ep::from_word(context.ec.lext_hash);
                break 'start;
            }
            if context.ec.continue_make_lext_hash {
                lext_hash = Ep::from_word(context.ec.lext_hash);
                ep = Ep::from_word(context.ec.ep);
                continue_make_lext_hash = true;
                break 'start;
            }
        }
        // We only pass here once at the start of the encoding...
        if dflags & DFLAG_LOCAL_EXT != 0 {
            ep = ep.put_int8(LOCAL_EXT);
            lext_hash = ep;
            ep = ep.add(4); // 32-bit hash
            if let Some(context) = ctx.as_deref_mut() {
                context.ec.lext_hash = lext_hash.word();
                if let Some(sink) = context.iov.as_mut() {
                    sink.store_in_vec(ep, None);
                    // Current vlen is now where to start calculating the hash.
                    context.ec.lext_vlen = sink.ctx.vlen();
                }
            }
        }
    }
    // `if (ctx && --r <= 0)`: save the stack, the byte pointer and the object, and yield.
    macro_rules! count_or_yield {
        () => {{
            if let Some(context) = ctx.as_deref_mut() {
                r -= 1;
                if r <= 0 {
                    stack.save(&mut context.ec.work);
                    context.ec.ep = ep.word();
                    context.ec.obj = term;
                    context.ec.map_sort = map_sort;
                    return Ok(EncodePass {
                        done: false,
                        reds: 0,
                        ep,
                    });
                }
            }
        }};
    }
    if !continue_make_lext_hash {
        'walk: loop {
            // L_jump_start
            match tag_val_def(term) {
                TagValDef::Nil => ep = ep.put_int8(106),
                TagValDef::Atom => ep = enc_atom(table, atom_val(term), ep, dflags),
                TagValDef::Small => ep = enc_small(signed_val(term), ep),
                TagValDef::Big => {
                    ep = with_bignum_digits(term, |digits, negative| {
                        big_to_bytes(digits, negative, ep)
                    })
                    .ok_or(EncodeError::BadArg)?;
                }
                TagValDef::List => {
                    let Some(cons) = Cons::list_val(term) else {
                        unreachable!("list tag")
                    };
                    let (len, is_string) = external_string_prefix(term, cons);
                    if is_string {
                        ep = ep.put_int8(107).put_int16(len as u16);
                        let mut cursor = term;
                        while let Some(cell) = Cons::list_val(cursor) {
                            ep = ep.put_int8(signed_val(cell.head()) as u8);
                            cursor = cell.tail();
                        }
                        r -= len as i64;
                    } else {
                        r -= (len / 2) as i64;
                        ep = ep.put_int8(108);
                        // Patch list length when we find end of list.
                        stack.push2(ep.word(), 1);
                        ep = ep.add(4);
                        // goto encode_one_cons
                        term = encode_one_cons(&mut stack, cons)?;
                        count_or_yield!();
                        continue;
                    }
                }
                TagValDef::Tuple => {
                    let tuple = Tuple::try_from(term).map_err(|_| EncodeError::BadArg)?;
                    let arity = tuple.arity();
                    ep = if arity <= 0xff {
                        ep.put(&[104, arity as u8])
                    } else {
                        ep.put_int8(105).put_int32(arity as u32)
                    };
                    if let Some(pointer) = tuple.element_pointer(0) {
                        push_tuple_pointer_task(
                            &mut stack,
                            ENC_LAST_ARRAY_ELEMENT + arity as u64 - 1,
                            pointer,
                        );
                    }
                }
                TagValDef::Float => {
                    let f = float_value(term).ok_or(EncodeError::BadArg)?;
                    ep = if dflags & DFLAG_NEW_FLOATS != 0 {
                        ep.put_int8(70).put_int64(f.to_bits())
                    } else {
                        let s = format!("{f:.20e}");
                        let (mantissa, exponent) = s.split_once('e').unwrap();
                        let exp: i32 = exponent.parse().unwrap();
                        let rendered = format!(
                            "{mantissa}e{}{:02}",
                            if exp < 0 { '-' } else { '+' },
                            exp.abs()
                        );
                        // Don't leave garbage after the float.
                        let mut buf = [0; 31];
                        buf[..rendered.len()].copy_from_slice(rendered.as_bytes());
                        ep.put_int8(99).put(&buf)
                    };
                }
                TagValDef::Bitstring => {
                    let pinned = erts_pin_bitstring(term);
                    if let Some(head) = off_heap.as_deref_mut().filter(|_| pinned.is_off_heap()) {
                        ep = raw::put_ets_bitstring(ep, term, pinned, head);
                    } else {
                        let PinnedBitstring {
                            base: src,
                            offset,
                            size,
                            ..
                        } = pinned;
                        let tail_bits = size % 8;
                        let wire_size = size.wrapping_add(7) >> 3;
                        let copy_payload =
                            size <= ERL_ONHEAP_BITS_LIMIT || !offset.is_multiple_of(8) || !use_iov;
                        // Port of erts/emulator/beam/external.c (enc_term_int, BITSTRING_DEF:
                        // `switch (encoding)` then `if (copy_payload) ... else if (use_iov)`),
                        // OTP-29.1.1.
                        if tail_bits == 0 {
                            ep = ep.put_int8(109).put_int32(wire_size as u32);
                        } else {
                            ep = ep
                                .put_int8(77)
                                .put_int32(wire_size as u32)
                                .put_int8(tail_bits as u8);
                            if copy_payload {
                                // The unused bits at the end of the binary are cleared; the used
                                // ones are copied in later.
                                ep.add(wire_size - 1).put_int8(0);
                            } else {
                                // The trailing bits, which the I/O vector cannot address, are
                                // copied here.
                                ep.put_int8(0);
                                ep.copy_binary_to_buffer(
                                    0,
                                    src,
                                    offset + size - tail_bits,
                                    tail_bits,
                                );
                            }
                        }
                        if copy_payload {
                            let data_dst = ep;
                            ep = ep.add(wire_size);
                            if ctx.is_some()
                                && wire_size > r.wrapping_mul(TERM_TO_BINARY_MEMCPY_FACTOR) as usize
                            {
                                // WSTACK_PUSH6(s, data_dst, base, 0, offset, ENC_BIN_COPY, size)
                                stack.push(data_dst.word());
                                stack.push(src);
                                stack.push(0);
                                stack.push(offset as u64);
                                stack.push2(ENC_BIN_COPY, size as u64);
                            } else {
                                data_dst.copy_binary_to_buffer(0, src, offset, size);
                            }
                        } else {
                            // `use_iov`: reference the stored data (`br->val`) directly.
                            let (bin, bin_base) =
                                raw::refc_payload(term).ok_or(EncodeError::BadArg)?;
                            let sink = ctx
                                .as_deref_mut()
                                .and_then(|context| context.iov.as_mut())
                                .ok_or(EncodeError::BadArg)?;
                            sink.store_in_vec(ep, Some((bin, term, bin_base, size / 8)));
                            ep = ep.add(usize::from(tail_bits != 0));
                        }
                    }
                }
                TagValDef::Ref if dflags & DFLAG_ETS_COMPRESSED != 0 && term.is_magic_ref() => {
                    ep = raw::put_ets_magic_ref(
                        ep,
                        term,
                        off_heap.as_deref_mut().expect("ETS chain"),
                    );
                }
                // `if (is_non_value(obj)) goto outer_loop;` of a resumed walk.
                TagValDef::Invalid if term.is_non_value() => {}
                TagValDef::Map => {
                    let checked =
                        arinsal_maps::checked_map(term).map_err(|_| EncodeError::BadArg)?;
                    match checked.kind() {
                        arinsal_maps::CheckedMapKind::Flatmap(_) => {
                            let len = checked.size();
                            ep = ep.put_int8(116);
                            ep = ep.put_int32(
                                u32::try_from(len).map_err(|_| EncodeError::SystemLimit)?,
                            );
                            if len > 0 && dflags & DFLAG_DETERMINISTIC != 0 {
                                let pairs = arinsal_maps::term_to_binary_pairs(term)
                                    .map_err(|_| EncodeError::BadArg)?;
                                map_sort = Some(Box::new(MapSort::new(pairs)));
                                stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                            } else if len > 0 {
                                let (kptr, vptr, n) =
                                    raw::flatmap_key_value_ptrs(term).ok_or(EncodeError::BadArg)?;
                                debug_assert_eq!(n, len);
                                // WSTACK_PUSH4(s, kptr, vptr, ENC_MAP_PAIR, size)
                                push_flatmap_task(&mut stack, kptr as u64, vptr as u64, n as u64);
                            }
                        }
                        arinsal_maps::CheckedMapKind::Hashmap(_) => {
                            let children = arinsal_term::MapNodeChildren::new(term)
                                .ok_or(EncodeError::BadArg)?;
                            if children.is_head() {
                                let len = checked.size();
                                ep = ep.put_int8(116);
                                ep = ep.put_int32(
                                    u32::try_from(len).map_err(|_| EncodeError::SystemLimit)?,
                                );
                                if len > 0 && dflags & DFLAG_DETERMINISTIC != 0 {
                                    let pairs = arinsal_maps::term_to_binary_pairs(term)
                                        .map_err(|_| EncodeError::BadArg)?;
                                    map_sort = Some(Box::new(MapSort::new(pairs)));
                                    stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                                } else {
                                    push_hashmap_root_tasks(
                                        &mut stack,
                                        term,
                                        ENC_HASHMAP_NODE,
                                        Some(ENC_TERM),
                                    )?;
                                }
                            } else {
                                push_hashmap_root_tasks(
                                    &mut stack,
                                    term,
                                    ENC_HASHMAP_NODE,
                                    Some(ENC_TERM),
                                )?;
                            }
                        }
                    }
                }
                TagValDef::Pid | TagValDef::ExternalPid => ep = enc_pid(table, term, ep, dflags)?,
                TagValDef::Ref => ep = enc_internal_ref(table, term, ep, dflags),
                TagValDef::Port | TagValDef::ExternalPort => ep = enc_port(table, term, ep, dflags),
                TagValDef::ExternalRef => ep = enc_external_ref(table, term, ep, dflags),
                TagValDef::Fun => match fun_view(&term).ok_or(EncodeError::BadArg)? {
                    FunRef::Export { entry } => {
                        ep = ep.put_int8(113);
                        ep = enc_atom(table, entry.module(), ep, dflags);
                        ep = enc_atom(table, entry.function(), ep, dflags);
                        ep = enc_term_small(i64::from(entry.arity()), ep, dflags);
                    }
                    FunRef::Local { entry, free_vars } => {
                        ep = ep.put_int8(112);
                        stack.push2(ENC_PATCH_FUN_SIZE, ep.word());
                        ep = ep.add(4);
                        ep = ep.put_int8(entry.arity);
                        ep = ep.put(&entry.uniq);
                        ep = ep.put_int32(entry.index);
                        ep = ep.put_int32(free_vars.len() as u32);
                        ep = enc_atom(table, entry.module, ep, dflags);
                        ep = enc_term_small(i64::from(entry.old_index), ep, dflags);
                        ep = enc_term_small(i64::from(entry.old_uniq), ep, dflags);
                        ep = enc_pid(
                            table,
                            arinsal_term::ptab::erts_init_process_id(),
                            ep,
                            dflags,
                        )?;
                        let view = fun_view(&term).ok_or(EncodeError::BadArg)?;
                        for i in (0..view.num_free()).rev() {
                            push_term_task(
                                &mut stack,
                                ENC_TERM,
                                view.free(i).ok_or(EncodeError::BadArg)?,
                            );
                        }
                    }
                },
                TagValDef::Record => {
                    // Port of erts/emulator/beam/external.c:4010-4031, OTP-29.1.1.
                    let record = record_view(&term).ok_or(EncodeError::BadArg)?;
                    ep = ep.put_int8(67);
                    ep = ep.put_int32(record.len() as u32);
                    ep = ep.put_int8(u8::from(record.is_exported()));
                    ep = enc_atom(table, record.module(), ep, dflags);
                    ep = enc_atom(table, record.name(), ep, dflags);
                    for i in 0..record.len() {
                        let sorted = record.sorted_index(i).ok_or(EncodeError::BadArg)?;
                        ep = enc_atom(
                            table,
                            record.key(sorted).ok_or(EncodeError::BadArg)?,
                            ep,
                            dflags,
                        );
                    }
                    for i in (0..record.len()).rev() {
                        let sorted = record.sorted_index(i).ok_or(EncodeError::BadArg)?;
                        push_term_task(
                            &mut stack,
                            ENC_TERM,
                            record.value(sorted).ok_or(EncodeError::BadArg)?,
                        );
                    }
                }
                _ => return Err(EncodeError::BadArg),
            }
            // outer_loop
            loop {
                let Some(object_word) = stack.pop() else {
                    break 'walk;
                };
                let command = stack.pop_word();
                match command {
                    ENC_TERM => term = term_from_bits(object_word),
                    ENC_ONE_CONS => {
                        let Some(cons) = Cons::list_val(term_from_bits(object_word)) else {
                            unreachable!("list tag")
                        };
                        term = encode_one_cons(&mut stack, cons)?;
                    }
                    ENC_PATCH_FUN_SIZE => {
                        let size_p = Ep::from_word(object_word);
                        let fun_sz = match ctx.as_deref().and_then(|context| context.iov.as_ref()) {
                            Some(iov) => iov.fun_size(ep, size_p),
                            None => ep.offset_from(size_p),
                        };
                        size_p.put_int32(
                            u32::try_from(fun_sz).map_err(|_| EncodeError::SystemLimit)?,
                        );
                        continue;
                    }
                    ENC_BIN_COPY => {
                        let size = object_word as usize;
                        let src_offset = pop_stack_small(&mut stack);
                        let dst_offset = pop_stack_small(&mut stack);
                        let src = stack.pop_word();
                        let dst = Ep::from_word(stack.pop_word());
                        let n = r.wrapping_mul(TERM_TO_BINARY_MEMCPY_FACTOR) as usize;
                        if size > n {
                            dst.copy_binary_to_buffer(dst_offset, src, src_offset, n);
                            stack.push(dst.word());
                            stack.push(src);
                            stack.push((dst_offset + n) as u64);
                            stack.push((src_offset + n) as u64);
                            stack.push2(ENC_BIN_COPY, (size - n) as u64);
                            term = Term::NON_VALUE;
                            r = 0; // yield
                        } else {
                            dst.copy_binary_to_buffer(dst_offset, src, src_offset, size);
                            r -= size as i64 / TERM_TO_BINARY_MEMCPY_FACTOR;
                            continue;
                        }
                    }
                    ENC_MAP_PAIR => {
                        let pairs_left = object_word - 1;
                        let vptr = stack.pop_word();
                        let kptr = stack.pop_word();
                        term = term_at_pointer(kptr);
                        let value = term_at_pointer(vptr);
                        if pairs_left > 0 {
                            push_flatmap_task(&mut stack, kptr + 8, vptr + 8, pairs_left);
                        }
                        push_term_task(&mut stack, ENC_TERM, value);
                    }
                    ENC_HASHMAP_NODE => {
                        let node = term_from_bits(object_word);
                        term = push_hashmap_node_tasks(
                            &mut stack,
                            node,
                            Some(ENC_HASHMAP_NODE),
                            Some(ENC_TERM),
                        )?;
                    }
                    ENC_START_SORTING_MAP => {
                        let mut sorting = map_sort.take().ok_or(EncodeError::BadArg)?;
                        r -= sorting.step(r.max(1) as usize) as i64;
                        if sorting.is_done() {
                            push_sorted_map_tasks(&mut stack, (*sorting).finish());
                            continue;
                        }
                        map_sort = Some(sorting);
                        stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                        term = Term::NON_VALUE;
                        r = 0; // yield
                    }
                    ENC_LAST_ARRAY_ELEMENT => term = term_at_pointer(object_word),
                    command => {
                        // ENC_LAST_ARRAY_ELEMENT+1 and upwards
                        debug_assert!(command > ENC_LAST_ARRAY_ELEMENT);
                        term = term_at_pointer(object_word);
                        push_tuple_pointer_task(&mut stack, command - 1, object_word + 8);
                    }
                }
                break;
            }
            count_or_yield!();
        }
    }
    if !continue_make_lext_hash
        && let Some(sink) = ctx.as_deref_mut().and_then(|context| context.iov.as_mut())
    {
        sink.store_in_vec(ep, None);
    }
    if dflags & DFLAG_LOCAL_EXT != 0 {
        let Some(context) = ctx else {
            // Do it all at once...
            raw::put_local_ext_hash(lext_hash, ep);
            return Ok(EncodePass {
                done: true,
                reds: r,
                ep,
            });
        };
        let start = lext_hash.add(4); // 32 bit hash value
        if !continue_make_lext_hash {
            context.ec.lext_state = match context.iov.as_ref() {
                Some(_) => LextState::IovBlock(IovBlockHashWalk::local(context.ec.lext_vlen)),
                None => LextState::Block(BlockHashWalk::local(ep.offset_from(start))),
            };
        }
        // Do 128 bytes per reduction...
        let chunk_len = (r as usize).wrapping_mul(128);
        let (hash, chunk_len) = match &mut context.ec.lext_state {
            LextState::IovBlock(state) => {
                let sink = context.iov.as_ref().ok_or(EncodeError::BadArg)?;
                state.step(&sink.meta, sink.ctx.vlen(), chunk_len)
            }
            LextState::Block(state) => {
                let (done, chunk_len) = state.step(start.bytes(ep.offset_from(start)), chunk_len);
                (done.then(|| state.hash()).flatten(), chunk_len)
            }
            LextState::Unset => unreachable!("lext_state initialized above"),
        };
        let Some(hash) = hash else {
            // Yield; more work calculating hash...
            context.ec.ep = ep.word();
            context.ec.continue_make_lext_hash = true;
            return Ok(EncodePass {
                done: false,
                reds: 0,
                ep,
            });
        };
        r -= (chunk_len / 128) as i64;
        lext_hash.put_int32(hash);
    }
    Ok(EncodePass {
        done: true,
        reds: r,
        ep,
    })
}

#[cfg(test)]
mod block_hash_tests {
    use super::block_hash_tail;

    /// The words are what `block_hash_final_bytes` adds byte by byte.
    #[test]
    fn tail_words_equal_the_bytewise_sum() {
        let bytes: Vec<u8> = (0..11u8).map(|i| i.wrapping_mul(37) ^ 0xa5).collect();
        for len in 0..=bytes.len() {
            let mut want = [0u32; 3];
            for (ix, byte) in bytes[..len].iter().enumerate() {
                // From the ninth on a byte goes one place higher, past the length.
                let at = if ix < 8 { ix } else { ix + 1 };
                want[at / 4] += u32::from(*byte) << (8 * (at % 4));
            }
            similar_asserts::assert_eq!(block_hash_tail(&bytes[..len]), want, "{len} bytes");
        }
    }
}

#[cfg(test)]
mod map_sort_tests {
    #[test]
    fn reports_encode_walk_layout() {
        use super::*;
        eprintln!(
            "TtbContext={} WStack={} TtbEncodeContext={} BlockHashWalk={} Compress={} out={} work={}",
            std::mem::size_of::<TtbContext>(),
            std::mem::size_of::<WordStack<'_>>(),
            std::mem::size_of::<TtbEncodeContext>(),
            std::mem::size_of::<BlockHashWalk>(),
            std::mem::size_of::<Option<Compress>>(),
            std::mem::size_of::<Vec<u8>>(),
            std::mem::size_of::<Vec<Term>>(),
        );
    }

    use super::MapSort;
    use arinsal_term::Term;

    #[test]
    fn bottom_up_map_sort_runs_across_budget_boundaries() {
        let input = (0..33)
            .rev()
            .map(|key| (Term::small(key).unwrap(), Term::NIL))
            .collect();
        let mut sort = MapSort::new(input);
        while !sort.is_done() {
            sort.step(1);
        }
        let keys: Vec<_> = sort
            .finish()
            .into_iter()
            .map(|(key, _)| key.as_small().unwrap())
            .collect();
        assert_eq!(keys, (0..33).collect::<Vec<_>>());
    }
}

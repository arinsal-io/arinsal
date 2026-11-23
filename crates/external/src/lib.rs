//! The `term_to_binary` encoder: size pass, encoding pass, compression and iovec splits.
#[cfg(test)]
use arinsal_term_test_symbols as _;
// Port of erts/emulator/beam/external.c (erts_encode_ext_size, encode_size_struct_int,
// enc_term_int, erts_term_to_binary_int), OTP-29.1.1.

pub mod dist;
mod raw;

use std::cmp::Ordering;
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

use arinsal_term::raw::{
    BinRef, Cons, DEF_WSTACK_SIZE, SavedWordStack, Tuple, WStackDefault, WordStack,
    allocate_iolist_binary, finish_iolist_binary_output, term_at_pointer, term_from_bits,
    with_iolist_binary_output,
};
use arinsal_term::{
    Atom, FunRef, HeapAlloc, Identity, RefcBinary, Term, TermBuilder, TermKind, atoms, cmp_exact,
    global_atoms,
};
use flate2::{Compress, Compression, FlushCompress, Status};
use num_bigint::{BigInt, Sign};
use num_traits::ToPrimitive;
use smallvec::SmallVec;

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
        for (index, byte) in remaining_bytes.iter().enumerate() {
            match index {
                0..=3 => self.a = self.a.wrapping_add((*byte as u32) << (8 * index)),
                4..=7 => self.b = self.b.wrapping_add((*byte as u32) << (8 * (index - 4))),
                _ => self.c = self.c.wrapping_add((*byte as u32) << (8 * (index - 7))),
            }
        }
        self.cursor = self.length;
        self.c = block_hash_mix(self.a, self.b, self.c).2;
        self.hash = Some(self.c);
        (true, full + remaining_bytes.len())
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

#[derive(Default, Clone, Copy)]
struct EncodeOpts {
    minor: u8,
    compressed: Option<u8>,
    deterministic: bool,
    /// `term_to_binary(Term, [local])`. Port of external.c LOCAL_EXT, OTP-29.1.1.
    local: bool,
    local_node: Option<(arinsal_term::Atom, u32)>,
    /// A dist encode (`erts_encode_dist_ext`): appended after the dist header, with
    /// `ATOM_CACHE_REF`s, so the output is not the sized `term_to_binary` buffer.
    dist: bool,
}

/// `TERM_TO_BINARY_DFLAGS` as the encoder's options: minor version 2, no compression.
// Port of erts/emulator/beam/dist.h (TERM_TO_BINARY_DFLAGS), OTP-29.1.1.
const TERM_TO_BINARY_DFLAGS: EncodeOpts = EncodeOpts {
    minor: 2,
    compressed: None,
    deterministic: false,
    local: false,
    local_node: None,
    dist: false,
};

// Port of erts/emulator/beam/external.c:1480-1535 (parse_t2b_opts), OTP-29.1.1.
fn options(term: Option<Term>) -> Result<EncodeOpts, EncodeError> {
    let mut opts = TERM_TO_BINARY_DFLAGS;
    let Some(mut tail) = term else {
        return Ok(opts);
    };
    while tail != Term::NIL {
        // SAFETY: BIF arguments remain on stable live heaps throughout this call.
        let (head, next) = unsafe { tail.cons_ref() }.ok_or(EncodeError::BadArg)?;
        tail = next;
        match head.as_atom() {
            Some(atoms::COMPRESSED) => opts.compressed = Some(6),
            Some(atoms::DETERMINISTIC) => opts.deterministic = true,
            Some(atoms::LOCAL) => opts.local = true,
            _ => {
                // SAFETY: BIF arguments remain on stable live heaps throughout this call.
                let tuple = unsafe { head.tuple_ref() }.ok_or(EncodeError::BadArg)?;
                if tuple.len() != 2 {
                    return Err(EncodeError::BadArg);
                }
                let name = tuple
                    .get(0)
                    .and_then(Term::as_atom)
                    .ok_or(EncodeError::BadArg)?;
                let value = tuple
                    .get(1)
                    .unwrap()
                    .as_small()
                    .ok_or(EncodeError::BadArg)?;
                match (name, value) {
                    (atoms::COMPRESSED, 0..=9) => opts.compressed = Some(value as u8),
                    (atoms::MINOR_VERSION, 0..=2) => opts.minor = value as u8,
                    _ => return Err(EncodeError::BadArg),
                }
            }
        }
    }
    Ok(opts)
}

/// `erts_encode_ext_size_2`: size an external term with a stack work stack and no TTB context.
// Port of erts/emulator/beam/external.c:739-741 (`erts_encode_ext_size_2`), OTP-29.1.1.
#[inline(always)]
pub fn erts_encode_ext_size(
    args: &[Term],
    node_source: fn() -> (Atom, u32),
) -> Result<usize, EncodeError> {
    let mut opts = options(args.get(1).copied())?;
    opts.compressed = None;
    let mut default = WStackDefault::new();
    let mut stack = WStack::declare(&mut default);
    let pass = encode_size_struct_int(
        None,
        opts,
        Some(node_source),
        Some(args[0]),
        &mut stack,
        None,
        None,
        usize::MAX,
        0,
    )?;
    if pass.done {
        Ok(pass.encoded)
    } else {
        Err(EncodeError::SystemLimit)
    }
}

trait ByteOutput {
    fn len(&self) -> usize;
    fn push(&mut self, byte: u8);
    fn extend_from_slice(&mut self, bytes: &[u8]);
    fn extend_zeroed(&mut self, len: usize);
    fn patch(&mut self, at: usize, bytes: &[u8]);
    fn mask_last(&mut self, mask: u8);
    fn slice(&self, range: std::ops::Range<usize>) -> &[u8];
    fn slice_mut(&mut self, range: std::ops::Range<usize>) -> &mut [u8];
    fn failed(&self) -> bool {
        false
    }

    /// `store_in_vec(ctx, ep, br->val, obj, base, size)`: reference `len` bytes at `offset`
    /// of the Binary `bin` in the output's I/O vector instead of copying them. Only the
    /// output of a dist encode has an I/O vector (`ctx->iov`).
    fn store_in_vec(
        &mut self,
        _bin: arinsal_alloc::raw::OwnedBinaryRef,
        _offset: usize,
        _len: usize,
    ) -> Result<(), EncodeError> {
        Err(EncodeError::BadArg)
    }

    fn write_bitstring(
        &mut self,
        term: Term,
        start: usize,
        bit_count: usize,
    ) -> Result<(), EncodeError> {
        let byte_count = bit_count.div_ceil(8);
        let start_at = self.len();
        self.extend_zeroed(byte_count);
        let destination = self.slice_mut(start_at..start_at + byte_count);
        if destination.len() != byte_count {
            return Err(EncodeError::SystemLimit);
        }
        arinsal_term::erl_bits::copy_bitstring_range(term, start, destination, bit_count)
            .map_err(|_| EncodeError::BadArg)
    }
}

impl ByteOutput for Vec<u8> {
    fn len(&self) -> usize {
        Vec::len(self)
    }

    fn push(&mut self, byte: u8) {
        Vec::push(self, byte);
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        Vec::extend_from_slice(self, bytes);
    }

    fn extend_zeroed(&mut self, len: usize) {
        self.resize(self.len() + len, 0);
    }

    fn patch(&mut self, at: usize, bytes: &[u8]) {
        self[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn mask_last(&mut self, mask: u8) {
        *self.last_mut().expect("ETF output has a last byte") &= mask;
    }

    fn slice(&self, range: std::ops::Range<usize>) -> &[u8] {
        &self[range]
    }

    fn slice_mut(&mut self, range: std::ops::Range<usize>) -> &mut [u8] {
        &mut self[range]
    }
}

impl<A> ByteOutput for SmallVec<A>
where
    A: smallvec::Array<Item = u8>,
{
    fn len(&self) -> usize {
        SmallVec::len(self)
    }

    fn push(&mut self, byte: u8) {
        SmallVec::push(self, byte);
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        SmallVec::extend_from_slice(self, bytes);
    }

    fn extend_zeroed(&mut self, len: usize) {
        self.resize(self.len() + len, 0);
    }

    fn patch(&mut self, at: usize, bytes: &[u8]) {
        self[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn mask_last(&mut self, mask: u8) {
        *self.last_mut().expect("ETF output has a last byte") &= mask;
    }

    fn slice(&self, range: std::ops::Range<usize>) -> &[u8] {
        &self[range]
    }

    fn slice_mut(&mut self, range: std::ops::Range<usize>) -> &mut [u8] {
        &mut self[range]
    }
}

struct OutputSlice<'a> {
    bytes: &'a mut [u8],
    position: usize,
    failed: bool,
    /// The I/O vector of a dist encode (`ctx->iov`), which referenced binaries go into.
    iov: Option<dist::DistIovSink<'a>>,
}

impl<'a> OutputSlice<'a> {
    fn new(bytes: &'a mut [u8], position: usize) -> Self {
        Self {
            bytes,
            position,
            failed: false,
            iov: None,
        }
    }
}

impl ByteOutput for OutputSlice<'_> {
    fn len(&self) -> usize {
        self.position
    }

    fn push(&mut self, byte: u8) {
        raw::write_byte_validated(self.bytes, self.position, byte);
        self.position = self.position.saturating_add(1);
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        let end = self.position.saturating_add(bytes.len());
        raw::write_validated(self.bytes, self.position, bytes);
        self.position = end;
    }

    fn extend_zeroed(&mut self, len: usize) {
        let end = self.position.saturating_add(len);
        raw::zero_validated(self.bytes, self.position, len);
        self.position = end;
    }

    fn patch(&mut self, at: usize, bytes: &[u8]) {
        raw::write_validated(self.bytes, at, bytes);
    }

    fn mask_last(&mut self, mask: u8) {
        raw::mask_validated(self.bytes, self.position - 1, mask);
    }

    fn slice(&self, range: std::ops::Range<usize>) -> &[u8] {
        &self.bytes[range]
    }

    fn slice_mut(&mut self, range: std::ops::Range<usize>) -> &mut [u8] {
        &mut self.bytes[range]
    }

    fn failed(&self) -> bool {
        self.failed
    }

    fn store_in_vec(
        &mut self,
        bin: arinsal_alloc::raw::OwnedBinaryRef,
        offset: usize,
        len: usize,
    ) -> Result<(), EncodeError> {
        let iov = self.iov.as_mut().ok_or(EncodeError::BadArg)?;
        iov.store_in_vec(self.position, Some((bin, offset, len)));
        Ok(())
    }

    fn write_bitstring(
        &mut self,
        term: Term,
        start: usize,
        bit_count: usize,
    ) -> Result<(), EncodeError> {
        // The copy fills every byte of the range, so it needs no zeroed bytes first.
        let end = self.position.saturating_add(bit_count.div_ceil(8));
        let destination = self
            .bytes
            .get_mut(self.position..end)
            .ok_or(EncodeError::SystemLimit)?;
        arinsal_term::erl_bits::copy_bitstring_range(term, start, destination, bit_count)
            .map_err(|_| EncodeError::BadArg)?;
        self.position = end;
        Ok(())
    }
}

fn int_bytes(out: &mut impl ByteOutput, n: &BigInt) {
    if let Some(n) = n.to_i64() {
        if let Ok(byte) = u8::try_from(n) {
            out.extend_from_slice(&[97, byte]);
            return;
        }
        if let Ok(word) = i32::try_from(n) {
            out.push(98);
            out.extend_from_slice(&word.to_be_bytes());
            return;
        }
    }
    let (sign, digits) = n.to_bytes_le();
    if digits.len() < 256 {
        out.extend_from_slice(&[110, digits.len() as u8]);
    } else {
        out.push(111);
        out.extend_from_slice(&(digits.len() as u32).to_be_bytes());
    }
    out.push(u8::from(sign == Sign::Minus));
    out.extend_from_slice(&digits);
}

/// `enc_atom` with the atom table already in hand, one record lookup per atom.
// Port of erts/emulator/beam/external.c:2877 (enc_atom), OTP-29.1.1.
#[inline(always)]
fn atom_bytes_in(
    atoms: Atoms<'_>,
    out: &mut impl ByteOutput,
    atom: Atom,
    minor: u8,
) -> Result<(), EncodeError> {
    // Port of external.c (enc_atom): an atom of the dist header's cache map is an
    // ATOM_CACHE_REF to its internal index.
    if let Some(acmp) = atoms.acmp
        && let Some(iix) = acmp.get_iix(atom)
    {
        out.extend_from_slice(&[82, iix]);
        return Ok(());
    }
    let entry = atoms.table.entry(atom).ok_or(EncodeError::BadArg)?;
    let name = entry.name;
    if minor <= 1 && entry.latin1_chars >= 0 {
        let chars = entry.latin1_chars as usize;
        out.extend_from_slice(&[100, (chars >> 8) as u8, chars as u8]);
        if chars == entry.len {
            out.extend_from_slice(name.as_bytes());
        } else {
            for character in name.chars() {
                out.push(character as u8);
            }
        }
        return Ok(());
    }
    let bytes = name.as_bytes();
    if entry.len <= 255 {
        out.extend_from_slice(&[119, entry.len as u8]);
    } else {
        out.extend_from_slice(&[118, (entry.len >> 8) as u8, entry.len as u8]);
    }
    out.extend_from_slice(bytes);
    Ok(())
}

/// The atom table and, for a dist encode, the message's atom cache map (`acmp` of erts'
/// `enc_term_int` / `encode_size_struct_int`).
#[derive(Clone, Copy)]
struct Atoms<'a> {
    table: &'a arinsal_term::AtomTable,
    acmp: Option<&'a dist::ErtsAtomCacheMap>,
}

// Port of erts/emulator/beam/external.c:encode_atom_size, OTP-29.1.1.
#[inline(always)]
fn atom_size_in(atoms: Atoms<'_>, atom: Atom, minor: u8) -> Result<usize, EncodeError> {
    let entry = atoms.table.entry(atom).ok_or(EncodeError::BadArg)?;
    // Port of external.c (encode_atom_size): the full size is counted and the atom is
    // entered in the cache map (insert_acache_map).
    if let Some(acmp) = atoms.acmp {
        acmp.insert(atom);
    }
    Ok(if minor <= 1 && entry.latin1_chars >= 0 {
        3 + entry.latin1_chars as usize
    } else if entry.len <= 255 {
        2 + entry.len
    } else {
        3 + entry.len
    })
}

/// Read the local node name and creation the first time a pid, port or reference needs them.
#[inline(always)]
fn resolve_local_node(opts: &mut EncodeOpts, source: Option<fn() -> (Atom, u32)>) {
    if opts.local_node.is_none()
        && let Some(source) = source
    {
        opts.local_node = Some(source());
    }
}

/// One cons of `ENC_ONE_CONS`: returns the head and queues the tail.
// Port of erts/emulator/beam/external.c (encode_one_cons), OTP-29.1.1.
#[inline(always)]
fn encode_one_cons(
    stack: &mut WStack<'_>,
    out: &mut impl ByteOutput,
    cons: Cons<'_>,
) -> Result<Term, EncodeError> {
    let len_cnt = pop_stack_small(stack);
    let (head, tail) = cons.pair();
    if is_list_term(tail) {
        stack.push3(stack_small(len_cnt + 1)?, ENC_ONE_CONS, tail.word());
    } else {
        let len_at = pop_stack_small(stack);
        out.patch(
            len_at,
            &u32::try_from(len_cnt)
                .map_err(|_| EncodeError::SystemLimit)?
                .to_be_bytes(),
        );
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
    term.with_bignum_digits_mut(|digits| {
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

// Port of erts/emulator/beam/external.c:3542 (SMALL_DEF), OTP-29.1.1.
fn write_small(out: &mut impl ByteOutput, n: i64) {
    if (0..256).contains(&n) {
        out.push(97);
        out.push(n as u8);
    } else if let Ok(word) = i32::try_from(n) {
        out.push(98);
        out.extend_from_slice(&word.to_be_bytes());
    } else {
        int_bytes(out, &BigInt::from(n));
    }
}

// Port of erts/emulator/beam/external.c:3986-3999 (nested enc_term in FUN_DEF/EXPORT_EXT), OTP-29.1.1.
fn write_nested_small(out: &mut impl ByteOutput, n: i64, opts: EncodeOpts) {
    if opts.local {
        let mut body = SmallVec::<[u8; 5]>::new();
        write_small(&mut body, n);
        out.push(121);
        out.extend_from_slice(&local_term_hash(&body).to_be_bytes());
        out.extend_from_slice(&body);
    } else {
        write_small(out, n);
    }
}

fn fun_of<'a>(term: Term) -> Result<FunRef<'a>, EncodeError> {
    // SAFETY: the live source heap retains the fun entry and its environment.
    unsafe { term.fun_ref() }.ok_or(EncodeError::BadArg)
}

fn record_of<'a>(term: Term) -> Result<arinsal_term::RecordRef<'a>, EncodeError> {
    // SAFETY: the live record retains its definition and values.
    unsafe { term.record_ref() }.ok_or(EncodeError::BadArg)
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

fn exact_key_cmp(left: Term, right: Term) -> Ordering {
    // Port of erts/emulator/beam/external.c:3217 (CMP_TERM), OTP-29.1.1.
    cmp_exact(left, right)
}

enum FastEncodeKind<'h> {
    Small(i64),
    Atom(Atom),
    Nil,
    List(Cons<'h>),
    Tuple(Tuple<'h>),
    Rare(TermKind),
}

#[inline(always)]
// Port of tag_val_def dispatch in erts/emulator/beam/external.c
// (encode_size_struct_int / enc_term_int), OTP-29.1.1.
fn fast_encode_kind<'h>(term: Term) -> FastEncodeKind<'h> {
    let bits = term.word();
    match bits & 3 {
        1 => match Cons::try_from(term) {
            Ok(cons) => FastEncodeKind::List(cons),
            Err(_) => FastEncodeKind::Rare(term.classify()),
        },
        2 => match Tuple::try_from(term) {
            Ok(tuple) => FastEncodeKind::Tuple(tuple),
            Err(_) => FastEncodeKind::Rare(term.classify()),
        },
        3 if bits & 15 == 15 => FastEncodeKind::Small((bits as i64) >> 4),
        3 => match bits & 63 {
            11 => FastEncodeKind::Atom(Atom((bits >> 6) as u32)),
            0x3b => FastEncodeKind::Nil,
            _ => FastEncodeKind::Rare(term.classify()),
        },
        _ => FastEncodeKind::Rare(term.classify()),
    }
}

/// The rare terms of `encode_size_struct_int` (maps, bignums, bitstrings, pids, ports, refs,
/// funs, records), out of line so that the common-term loop stays compact. Returns the size, the
/// extra bytes of nested `LOCAL_EXT` headers and the next object when the term has elements.
// Port of erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
#[cold]
#[inline(never)]
fn size_rare(
    kind: TermKind,
    obj: Term,
    opts: &mut EncodeOpts,
    node_source: Option<fn() -> (Atom, u32)>,
    stack: &mut WStack<'_>,
    table: Atoms<'_>,
) -> Result<(usize, usize, Option<Term>), EncodeError> {
    let minor = opts.minor;
    let mut added = 0usize;
    let mut local_headers = 0usize;
    let mut next = None;
    macro_rules! add {
        ($size:expr) => {{
            added = $size;
        }};
    }
    match kind {
        TermKind::Map => {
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
                    push_hashmap_root_tasks(stack, obj, HASHMAP_NODE_OP, None)?;
                }
            }
        }
        TermKind::Pid | TermKind::Port | TermKind::Ref => {
            // Port of erts/emulator/beam/external.c:5613-5636 (REF_DEF sizing), OTP-29.1.1.
            let internal = is_internal_identity(obj);
            if internal && !opts.local {
                resolve_local_node(opts, node_source);
            }
            let identity = obj.identity().ok_or(EncodeError::BadArg)?;
            let identity = local_identity(identity, internal, opts.local, opts.local_node);
            let node_size = if opts.local && internal {
                1
            } else {
                atom_size_in(
                    table,
                    match identity {
                        Identity::Pid { node, .. }
                        | Identity::Port { node, .. }
                        | Identity::Ref { node, .. } => node,
                    },
                    minor,
                )?
            };
            let size = match identity {
                Identity::Pid { .. } => 1 + node_size + 12,
                Identity::Port { .. } => 1 + node_size + 12,
                Identity::Ref { ids, .. } => 1 + 2 + node_size + 4 + 4 * ids.len(),
            };
            add!(size);
        }
        TermKind::Fun => {
            let fun = fun_of(obj)?;
            match &fun {
                FunRef::Export { entry } => {
                    add!(
                        1 + atom_size_in(table, entry.module(), minor)?
                            + atom_size_in(table, entry.function(), minor)?
                            + small_size(i64::from(entry.arity()))
                    );
                    // Port of external.c EXPORT_EXT: the arity is emitted by a nested enc_term.
                    if opts.local {
                        local_headers += 5;
                    }
                }
                FunRef::Local { entry, .. } => {
                    add!(
                        1 + 4
                            + 1
                            + 16
                            + 4
                            + 4
                            + atom_size_in(table, entry.module, minor)?
                            + small_size(i64::from(entry.old_index))
                            + small_size(i64::from(entry.old_uniq))
                    );
                    // Port of external.c FUN_DEF: old_index and old_uniq use nested enc_term.
                    if opts.local {
                        local_headers += 10;
                    }
                    stack.push(entry.pid.word());
                    let free = fun.num_free();
                    if free > 1 {
                        let pointer = raw::fun_env_ptr(obj, 1).ok_or(EncodeError::BadArg)?;
                        stack.push2(pointer, term_array_op((free - 1) as u64));
                    }
                    if free != 0 {
                        next = Some(term_at_pointer(
                            raw::fun_env_ptr(obj, 0).ok_or(EncodeError::BadArg)?,
                        ));
                    }
                }
            }
        }
        TermKind::Record => {
            let record = record_of(obj)?;
            let mut size = 1
                + 4
                + 1
                + atom_size_in(table, record.module(), minor)?
                + atom_size_in(table, record.name(), minor)?;
            for index in 0..record.len() {
                let sorted = record.sorted_index(index).ok_or(EncodeError::BadArg)?;
                size = size
                    .checked_add(atom_size_in(
                        table,
                        record.key(sorted).ok_or(EncodeError::BadArg)?,
                        minor,
                    )?)
                    .ok_or(EncodeError::SystemLimit)?;
            }
            add!(size);
            let values = record.len();
            if values > 1 {
                let pointer = raw::record_value_ptr(obj, 1).ok_or(EncodeError::BadArg)?;
                stack.push2(pointer, term_array_op((values - 1) as u64));
            }
            if values != 0 {
                next = Some(term_at_pointer(
                    raw::record_value_ptr(obj, 0).ok_or(EncodeError::BadArg)?,
                ));
            }
        }
        _ => return Err(EncodeError::BadArg),
    }
    Ok((added, local_headers, next))
}

/// The rare terms of `enc_term_int` (maps, pids, ports, refs, funs, records), out of line so
/// that the common-term loop stays compact.
// Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn enc_rare<O: ByteOutput>(
    kind: TermKind,
    term: Term,
    out: &mut O,
    stack: &mut WStack<'_>,
    opts: &mut EncodeOpts,
    node_source: Option<fn() -> (Atom, u32)>,
    table: Atoms<'_>,
    cold: &mut Option<Box<EncodeCold>>,
) -> Result<(), EncodeError> {
    match kind {
        TermKind::Map => {
            let checked = arinsal_maps::checked_map(term).map_err(|_| EncodeError::BadArg)?;
            match checked.kind() {
                arinsal_maps::CheckedMapKind::Flatmap(_) => {
                    let len = checked.size();
                    out.push(116);
                    out.extend_from_slice(
                        &u32::try_from(len)
                            .map_err(|_| EncodeError::SystemLimit)?
                            .to_be_bytes(),
                    );
                    if len > 0 && opts.deterministic {
                        let pairs = arinsal_maps::term_to_binary_pairs(term)
                            .map_err(|_| EncodeError::BadArg)?;
                        cold.get_or_insert_with(Default::default).map_sort =
                            Some(Box::new(MapSort::new(pairs)));
                        stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                    } else if len > 0 {
                        let (kptr, vptr, n) =
                            raw::flatmap_key_value_ptrs(term).ok_or(EncodeError::BadArg)?;
                        debug_assert_eq!(n, len);
                        // WSTACK_PUSH4(s, kptr, vptr, ENC_MAP_PAIR, size)
                        push_flatmap_task(stack, kptr as u64, vptr as u64, n as u64);
                    }
                }
                arinsal_maps::CheckedMapKind::Hashmap(_) => {
                    let children =
                        arinsal_term::MapNodeChildren::new(term).ok_or(EncodeError::BadArg)?;
                    if children.is_head() {
                        let len = checked.size();
                        out.push(116);
                        out.extend_from_slice(
                            &u32::try_from(len)
                                .map_err(|_| EncodeError::SystemLimit)?
                                .to_be_bytes(),
                        );
                        if len > 0 && opts.deterministic {
                            let pairs = arinsal_maps::term_to_binary_pairs(term)
                                .map_err(|_| EncodeError::BadArg)?;
                            cold.get_or_insert_with(Default::default).map_sort =
                                Some(Box::new(MapSort::new(pairs)));
                            stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                        } else {
                            push_hashmap_root_tasks(stack, term, ENC_HASHMAP_NODE, Some(ENC_TERM))?;
                        }
                    } else {
                        push_hashmap_root_tasks(stack, term, ENC_HASHMAP_NODE, Some(ENC_TERM))?;
                    }
                }
            }
        }
        TermKind::Pid | TermKind::Port | TermKind::Ref => {
            let internal = is_internal_identity(term);
            if internal && !opts.local {
                resolve_local_node(opts, node_source);
            }
            let identity = local_identity(
                term.identity().ok_or(EncodeError::BadArg)?,
                internal,
                opts.local,
                opts.local_node,
            );
            match identity {
                Identity::Pid {
                    node,
                    creation,
                    index,
                    serial,
                } => {
                    out.push(88);
                    // Port of erts/emulator/beam/external.c:3651 (local pid node), OTP-29.1.1.
                    write_node(out, table, node, internal, *opts)?;
                    out.extend_from_slice(&index.to_be_bytes());
                    out.extend_from_slice(&serial.to_be_bytes());
                    out.extend_from_slice(&local_creation(creation, internal, *opts).to_be_bytes());
                }
                Identity::Port { node, creation, id } => {
                    out.push(120);
                    write_node(out, table, node, internal, *opts)?;
                    out.extend_from_slice(&id.to_be_bytes());
                    out.extend_from_slice(&local_creation(creation, internal, *opts).to_be_bytes());
                }
                Identity::Ref {
                    node,
                    creation,
                    ids,
                } => {
                    // Port of erts/emulator/beam/external.c (enc_term, reference
                    // case), OTP-29.1.1: the numbers leave the term.
                    term.save_magic_ref();
                    out.push(90);
                    out.extend_from_slice(&(ids.len() as u16).to_be_bytes());
                    write_node(out, table, node, internal, *opts)?;
                    out.extend_from_slice(&local_creation(creation, internal, *opts).to_be_bytes());
                    for id in ids {
                        out.extend_from_slice(&id.to_be_bytes());
                    }
                }
            }
        }
        TermKind::Fun => match fun_of(term)? {
            FunRef::Export { entry } => {
                out.push(113);
                atom_bytes_in(table, out, entry.module(), opts.minor)?;
                atom_bytes_in(table, out, entry.function(), opts.minor)?;
                write_nested_small(out, i64::from(entry.arity()), *opts);
            }
            FunRef::Local { entry, free_vars } => {
                out.push(112);
                let at = out.len();
                out.extend_from_slice(&[0; 4]);
                out.push(entry.arity);
                out.extend_from_slice(&entry.uniq);
                out.extend_from_slice(&entry.index.to_be_bytes());
                out.extend_from_slice(&(free_vars.len() as u32).to_be_bytes());
                atom_bytes_in(table, out, entry.module, opts.minor)?;
                write_nested_small(out, i64::from(entry.old_index), *opts);
                write_nested_small(out, i64::from(entry.old_uniq), *opts);
                stack.push2(ENC_PATCH_FUN_SIZE, stack_small(at)?);
                let view = fun_of(term)?;
                for i in (0..view.num_free()).rev() {
                    push_term_task(stack, ENC_TERM, view.free(i).ok_or(EncodeError::BadArg)?);
                }
                push_term_task(stack, ENC_TERM, entry.pid);
            }
        },
        TermKind::Record => {
            // Port of erts/emulator/beam/external.c:4010-4031, OTP-29.1.1.
            let record = record_of(term)?;
            out.push(67);
            out.extend_from_slice(&(record.len() as u32).to_be_bytes());
            out.push(u8::from(record.is_exported()));
            atom_bytes_in(table, out, record.module(), opts.minor)?;
            atom_bytes_in(table, out, record.name(), opts.minor)?;
            for i in 0..record.len() {
                let sorted = record.sorted_index(i).ok_or(EncodeError::BadArg)?;
                atom_bytes_in(
                    table,
                    out,
                    record.key(sorted).ok_or(EncodeError::BadArg)?,
                    opts.minor,
                )?;
            }
            for i in (0..record.len()).rev() {
                let sorted = record.sorted_index(i).ok_or(EncodeError::BadArg)?;
                push_term_task(
                    stack,
                    ENC_TERM,
                    record.value(sorted).ok_or(EncodeError::BadArg)?,
                );
            }
        }
        _ => return Err(EncodeError::BadArg),
    }
    Ok(())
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

#[inline(always)]
fn stack_small(value: usize) -> Result<u64, EncodeError> {
    u64::try_from(value).map_err(|_| EncodeError::SystemLimit)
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
                    || exact_key_cmp(self.source[self.left].0, self.source[right_index].0)
                        != Ordering::Greater);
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

/// What one pass of `erts_term_to_binary_int` produced.
pub enum TtbStep {
    /// The result and the reductions to bump (`BUMP_REDS`).
    Done(Term, usize),
    /// The context ran out of reductions and must be exported.
    Yield,
    /// `THE_NON_VALUE` (SYSTEM_LIMIT or an encode error), with the work done.
    Failed(EncodeError, usize),
}

/// The reductions `term_to_binary` charges for `work` units: one for an encoding that fits an
/// on-heap binary, `work / TERM_TO_BINARY_LOOP_FACTOR` otherwise.
fn charge_for(context: &TtbContext, work: usize) -> usize {
    if context.finishes_simple() {
        1
    } else {
        work / TERM_TO_BINARY_LOOP_FACTOR
    }
}

impl TtbContext {
    /// Releases the writable staging binaries of a context that failed.
    // Port of erts/emulator/beam/external.c (ttb_context_destructor), OTP-29.1.1.
    pub fn abandon(&mut self) {
        match &self.state {
            TtbState::EncodeStaged(output) => finish_iolist_binary_output(*output),
            TtbState::Compress {
                source,
                destination,
            } => {
                finish_iolist_binary_output(*source);
                finish_iolist_binary_output(*destination);
            }
            _ => {}
        }
    }

    /// Releases the resources owned by a context when its stack copy finishes.
    // Port of erts/emulator/beam/external.c (ttb_context_destructor), OTP-29.1.1.
    fn cleanup(&mut self) {
        if self.alive {
            self.abandon();
            self.alive = false;
        }
        self.state = TtbState::Size;
        self.size.work = SavedWordStack::new();
        self.encode.work = SavedWordStack::new();
        self.compress = TtbCompressContext::default();
        self.cold = None;
    }

    #[inline(always)]
    fn returned(&mut self) {
        self.alive = false;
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
    pub fn initialize(
        storage: &mut std::mem::MaybeUninit<Self>,
        term: Term,
        options_term: Option<Term>,
        iovec: bool,
        node_source: fn() -> (Atom, u32),
    ) -> Result<&mut Self, EncodeError> {
        let opts = options(options_term)?;
        Ok(raw::initialize_ttb_storage(
            storage,
            term,
            opts,
            iovec,
            Some(node_source),
        ))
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
    context: &mut TtbContext,
    chunk: usize,
) -> TtbStep {
    let mut work = 0usize;
    macro_rules! tri {
        ($e:expr) => {
            match $e {
                Ok(value) => value,
                Err(error) => return TtbStep::Failed(error, work),
            }
        };
    }
    loop {
        match &mut context.state {
            TtbState::Size => {
                let (sized, size_work) = tri!(context.step_size(chunk.saturating_sub(work)));
                work += size_work;
                if !sized {
                    return TtbStep::Yield;
                }
                if context.finishes_simple() {
                    // erts_term_to_binary_simple: finish in one go, BUMP_REDS(p, 1).
                    let value = tri!(context.encode_simple_binary(heap));
                    context.returned();
                    return TtbStep::Done(value, 1);
                }
                let size = tri!(context.output_size().ok_or(EncodeError::SystemLimit));
                if context.uses_compression() {
                    let output = tri!(
                        allocate_iolist_binary(heap, size).map_err(|_| EncodeError::SystemLimit)
                    );
                    context.state = TtbState::EncodeStaged(output);
                } else {
                    // erts_bin_nrml_alloc(size): the result binary the pass fills in place.
                    let binary = RefcBinary::new_uninit(size);
                    context.state = TtbState::Encode(Some(binary));
                }
            }
            TtbState::Encode(binary) => {
                // The result binary leaves the state while the pass fills it.
                let mut binary = binary.take();
                let size = tri!(context.output_size().ok_or(EncodeError::SystemLimit));
                let budget = chunk.saturating_sub(work);
                let bytes = tri!(
                    binary
                        .as_mut()
                        .and_then(RefcBinary::bytes_mut_unique)
                        .ok_or(EncodeError::SystemLimit)
                );
                let (done, encode_work) = tri!(context.step_into(bytes, budget));
                work += encode_work;
                if !done {
                    context.state = TtbState::Encode(binary);
                    return TtbStep::Yield;
                }
                let binary = binary.take().expect("the result binary");
                let value = tri!(install_refc_binary(heap, binary, size));
                context.returned();
                return TtbStep::Done(value, charge_for(context, work));
            }
            TtbState::EncodeStaged(output) => {
                let output = *output;
                let budget = chunk.saturating_sub(work);
                let encoded = tri!(
                    with_iolist_binary_output(output, |bytes| context.step_into(bytes, budget))
                        .ok_or(EncodeError::SystemLimit)
                );
                let (done, encode_work) = tri!(encoded);
                work += encode_work;
                if !done {
                    return TtbStep::Yield;
                }
                finish_iolist_binary_output(output);
                // The deflate stream starts: the destination holds the 6-byte header.
                let size = tri!(context.output_size().ok_or(EncodeError::SystemLimit));
                let destination =
                    tri!(allocate_iolist_binary(heap, size).map_err(|_| EncodeError::SystemLimit));
                tri!(
                    with_iolist_binary_output(destination, |bytes| {
                        bytes[..6].copy_from_slice(&[131, 80, 0, 0, 0, 0]);
                        bytes[2..6].copy_from_slice(&((size - 1) as u32).to_be_bytes());
                    })
                    .ok_or(EncodeError::SystemLimit)
                );
                context.state = TtbState::Compress {
                    source: output,
                    destination,
                };
            }
            TtbState::Iovec => {
                let (done, step_work) = tri!(context.step(chunk.saturating_sub(work)));
                work += step_work;
                if !done {
                    return TtbStep::Yield;
                }
                let bump = charge_for(context, work);
                let value = tri!(finish_iovec(heap, context));
                context.returned();
                return TtbStep::Done(value, bump);
            }
            TtbState::Compress {
                source,
                destination,
            } => {
                let (source, destination) = (*source, *destination);
                if !context.compression_output_full() {
                    let budget = chunk.saturating_sub(work).max(1);
                    let plain = tri!(BinRef::try_from(source).map_err(|_| EncodeError::BadArg));
                    let plain = tri!(plain.bytes().ok_or(EncodeError::BadArg));
                    let progress = tri!(
                        with_iolist_binary_output(destination, |bytes| {
                            context.compress_into(&plain[1..], &mut bytes[6..], budget)
                        })
                        .ok_or(EncodeError::SystemLimit)
                    );
                    let progress = tri!(progress);
                    work += progress.1;
                    if !progress.0 && !context.compression_output_full() {
                        return TtbStep::Yield;
                    }
                }
                if context.compression_is_useful() {
                    let payload = tri!(
                        context
                            .compressed_payload_len()
                            .ok_or(EncodeError::SystemLimit)
                    );
                    let final_size =
                        tri!(6usize.checked_add(payload).ok_or(EncodeError::SystemLimit));
                    tri!(
                        final_size
                            .checked_mul(8)
                            .ok_or(EncodeError::SystemLimit)
                            .and_then(|bits| arinsal_term::writable_resize_private(
                                destination,
                                bits
                            )
                            .map_err(|_| EncodeError::SystemLimit))
                    );
                    finish_iolist_binary_output(destination);
                    context.returned();
                    return TtbStep::Done(destination, charge_for(context, work));
                }
                if context.compression_output_full() || context.compression_finished() {
                    // Compression did not pay: the plain encoding is the result.
                    finish_iolist_binary_output(destination);
                    context.returned();
                    return TtbStep::Done(source, charge_for(context, work));
                }
                return TtbStep::Yield;
            }
        }
    }
}

/// The `iovec` branch of `return_normal`: the parts of the encoding as a list of binaries, or
/// the one compressed binary.
// Port of erts/emulator/beam/external.c (erts_term_to_binary_int, return_normal), OTP-29.1.1.
fn finish_iovec<H: HeapAlloc>(heap: &mut H, context: &mut TtbContext) -> Result<Term, EncodeError> {
    let mut builder = TermBuilder::new(heap);
    let (parts, compressed) = context.finish_iovec()?;
    let terms = parts
        .iter()
        .map(|bytes| builder.binary(bytes).map_err(|_| EncodeError::SystemLimit))
        .collect::<Result<Vec<_>, _>>()?;
    if compressed {
        Ok(terms[0])
    } else {
        builder
            .list_from_iter(terms)
            .map_err(|_| EncodeError::SystemLimit)
    }
}

/// Build the heap term of a refc binary that holds a finished encoding of `size` bytes.
pub fn install_refc_binary<H: HeapAlloc>(
    heap: &mut H,
    binary: RefcBinary,
    size: usize,
) -> Result<Term, EncodeError> {
    TermBuilder::new(heap)
        .refc_binary(binary, size * 8)
        .map_err(|_| EncodeError::SystemLimit)
}

/// Result of [`TtbContext::encode_into_refc`].
pub enum RefcEncoded {
    /// The finished binary term.
    Done(Term),
    /// The reduction budget ran out; the binary holds the bytes written so far.
    Partial(RefcBinary),
}

/// `TTBSizeContext`: the state of `encode_size_struct_int` across a yield.
// Port of erts/emulator/beam/external.c (TTBSizeContext), OTP-29.1.1.
struct TtbSizeContext {
    /// The saved work stack (`WSTACK_SAVE`).
    work: SavedWordStack,
    /// The object that was about to be sized when the pass yielded.
    current: Option<Term>,
    /// Size returned by `encode_size_struct_int` before the encoder's final binary resize.
    encoded: usize,
    /// Bytes emitted by `enc_term_int`, including recursively encoded local fun fields.
    output: usize,
    /// Whether the size pass has finished.
    done: bool,
}

/// `TTBEncodeContext`: the state of `enc_term_int` across a yield.
// Port of erts/emulator/beam/external.c (TTBEncodeContext), OTP-29.1.1.
struct TtbEncodeContext {
    /// The saved work stack (`WSTACK_SAVE`).
    work: SavedWordStack,
    current: Option<Term>,
    written: usize,
    direct_started: bool,
    free_first: bool,
}

/// `TTBCompressContext`: the zlib stream of the `TTBCompress` state across a yield.
// Port of erts/emulator/beam/external.c (TTBCompressContext), OTP-29.1.1.
#[derive(Default)]
struct TtbCompressContext {
    stream: Option<Compress>,
    finished: bool,
}

/// `TTBContext.state` with the members of its union.
pub enum TtbState {
    /// `TTBSize`: the walk is sizing the term.
    Size,
    /// `TTBEncode` into `s.ec.result_bin`, a refc binary of the sized length.
    Encode(Option<RefcBinary>),
    /// `TTBEncode` of a result that is compressed next: the plain encoding is staged in a
    /// writable binary.
    EncodeStaged(Term),
    /// `TTBEncode` of `term_to_iovec`, whose parts are cut from the encoded bytes.
    Iovec,
    /// `TTBCompress`: `s.cc.result_bin` (the plain encoding) and `s.cc.destination_bin`.
    Compress {
        /// The plain encoding.
        source: Term,
        /// The compressed output.
        destination: Term,
    },
}

/// `TTBContext`: the state of one `term_to_binary` call, which lives on the caller's stack and
/// is copied into a magic binary only when the call yields.
// Port of erts/emulator/beam/external.c (TTBContext), OTP-29.1.1.
pub struct TtbContext {
    /// `TTBContext.state`.
    pub state: TtbState,
    /// Whether the context still owns its in-progress output buffers.
    alive: bool,
    opts: EncodeOpts,
    size: TtbSizeContext,
    encode: TtbEncodeContext,
    compress: TtbCompressContext,
    iovec: bool,
    /// State that the plain `term_to_binary` path never touches (`s.cc`, the iovec splits, the
    /// deterministic map sort and the local hash), out of line so that the context stays small.
    cold: Option<Box<EncodeCold>>,
    /// Whether to record the boundaries of large binaries for `term_to_iovec`.
    record_splits: bool,
    /// Where to read the node name and creation when the first pid, port or reference needs
    /// them; erts reads `erts_this_node` only when `enc_internal_pid` runs.
    node_source: Option<fn() -> (Atom, u32)>,
}

/// The rarely used parts of an [`TtbContext`]: the owned output buffer of `step`, the iovec
/// split points, the deterministic map sort, the local-hash walk and the zlib stream.
#[derive(Default)]
struct EncodeCold {
    out: Vec<u8>,
    splits: Vec<(usize, usize)>,
    map_sort: Option<Box<MapSort>>,
    local_hash: Option<BlockHashWalk>,
}

impl TtbContext {
    fn cold(&mut self) -> &mut EncodeCold {
        self.cold.get_or_insert_with(Default::default)
    }

    /// Empty state used after the source term has been fully encoded.
    pub fn completed() -> Self {
        Self {
            state: TtbState::Size,
            alive: false,
            opts: EncodeOpts::default(),
            size: TtbSizeContext {
                work: SavedWordStack::new(),
                current: None,
                encoded: 0,
                output: 0,
                done: true,
            },
            encode: TtbEncodeContext {
                work: SavedWordStack::new(),
                current: None,
                written: 0,
                direct_started: false,
                free_first: false,
            },
            compress: TtbCompressContext::default(),
            iovec: false,
            cold: None,
            record_splits: false,
            node_source: None,
        }
    }

    /// Begin encoding a `term_to_binary/1,2` argument vector.
    #[inline]
    pub fn new(args: &[Term]) -> Result<Self, EncodeError> {
        // Port of erts/emulator/beam/external.c (term_to_binary_1, term_to_iovec_1), OTP-29.1.1:
        // the one-argument BIFs pass the constant TERM_TO_BINARY_DFLAGS; only the two-argument
        // ones run parse_t2b_opts.
        let opts = match args.get(1) {
            None => TERM_TO_BINARY_DFLAGS,
            Some(list) => options(Some(*list))?,
        };
        Ok(Self::start(args[0], opts))
    }

    /// Use the running node identity when encoding locally tagged pids, ports, and refs.
    pub fn set_local_node(&mut self, node: arinsal_term::Atom, creation: u32) {
        self.opts.local_node = Some((node, creation));
    }

    /// Like [`Self::set_local_node`], but `source` runs only if the term holds a pid, port or
    /// reference.
    pub fn set_local_node_source(&mut self, source: fn() -> (Atom, u32)) {
        self.node_source = Some(source);
    }

    #[inline(always)]
    fn start(term: Term, opts: EncodeOpts) -> Self {
        let mut encoded_size = 1;
        if opts.local {
            // Port of erts/emulator/beam/external.c:3305 (encode LOCAL_EXT), OTP-29.1.1.
            encoded_size += 5;
        }
        let output_size = encoded_size;
        Self {
            state: TtbState::Size,
            alive: true,
            opts,
            size: TtbSizeContext {
                work: SavedWordStack::new(),
                current: Some(term),
                encoded: encoded_size,
                output: output_size,
                done: false,
            },
            encode: TtbEncodeContext {
                work: SavedWordStack::new(),
                current: Some(term),
                written: 0,
                direct_started: false,
                free_first: true,
            },
            compress: TtbCompressContext::default(),
            iovec: false,
            cold: None,
            record_splits: false,
            node_source: None,
        }
    }

    /// Mark the walk as `term_to_iovec`, which references large aligned binaries in place.
    pub fn set_iovec(&mut self, iovec: bool) {
        self.iovec = iovec;
        self.record_splits = iovec;
    }

    /// Size reported by `encode_size_struct_int` after its pass.
    pub fn encoded_size(&self) -> Option<usize> {
        self.size.done.then_some(self.size.encoded)
    }

    /// Number of bytes emitted by `enc_term_int` after the result binary is resized.
    pub fn output_size(&self) -> Option<usize> {
        self.size.done.then_some(self.size.output)
    }

    /// Whether zlib compression is active for this encoder.
    pub fn uses_compression(&self) -> bool {
        self.opts.compressed.is_some_and(|level| level > 0)
    }

    /// Whether `erts_term_to_binary_simple` finishes the call: an encoding that fits an
    /// on-heap binary and is not an iovec.
    // Port of erts/emulator/beam/external.c (TTBSize, simple path), OTP-29.1.1.
    pub fn finishes_simple(&self) -> bool {
        let plain = self.opts.compressed.is_none_or(|level| level == 0);
        !(self.iovec && plain) && self.size.encoded <= 64
    }

    /// Advance the size pass used before result allocation.
    pub fn step_size(&mut self, budget: usize) -> Result<(bool, usize), EncodeError> {
        self.step_size_acmp(None, None, budget)
    }

    /// The size pass with the dist atom cache map, which collects the atoms of the term
    /// (`encode_size_struct_int(ctx, acmp, ...)`).
    fn step_size_acmp(
        &mut self,
        acmp: Option<&dist::ErtsAtomCacheMap>,
        iov: Option<&mut dist::TtbIovSize>,
        budget: usize,
    ) -> Result<(bool, usize), EncodeError> {
        if self.size.done {
            return Ok((true, 0));
        }
        let mut default = WStackDefault::new();
        let mut stack = WStack::declare(&mut default);
        let opts = self.opts;
        let node_source = self.node_source;
        let pass = encode_size_struct_int(
            Some(&mut self.size),
            opts,
            node_source,
            None,
            &mut stack,
            acmp,
            iov,
            budget,
            0,
        )?;
        self.opts = pass.opts;
        let done = pass.done;
        if done {
            self.size.done = true;
        }
        Ok((done, pass.consumed))
    }

    /// Encode at most `budget` pending terms and patch records into the owned byte buffer.
    pub fn step(&mut self, budget: usize) -> Result<(bool, usize), EncodeError> {
        let (sized, size_work) = self.step_size(budget)?;
        if !sized {
            return Ok((false, budget));
        }
        let mut output = std::mem::take(&mut self.cold().out);
        if output.is_empty() {
            output.push(131);
            if self.opts.local {
                output.extend_from_slice(&[121, 0, 0, 0, 0]);
            }
        }
        let pass = {
            let (encode, cold) = (&mut self.encode, &mut self.cold);
            enc_term_int(
                Some(encode),
                None,
                self.opts,
                self.node_source,
                self.record_splits,
                self.iovec,
                self.size.output,
                cold,
                None,
                budget,
                &mut output,
                size_work,
            )?
        };
        self.opts = pass.opts;
        self.cold().out = output;
        Ok((pass.done, pass.consumed))
    }

    /// Encode into the already allocated final binary, retaining the cursor across traps.
    pub fn step_into(
        &mut self,
        output: &mut [u8],
        budget: usize,
    ) -> Result<(bool, usize), EncodeError> {
        let (sized, size_work) = self.step_size(budget)?;
        if !sized {
            return Ok((false, budget));
        }
        if output.len() != self.size.output {
            return Err(EncodeError::SystemLimit);
        }
        if !self.encode.direct_started {
            let mut writer = OutputSlice::new(output, 0);
            writer.push(131);
            if self.opts.local {
                writer.extend_from_slice(&[121, 0, 0, 0, 0]);
            }
            if writer.failed() {
                return Err(EncodeError::SystemLimit);
            }
            self.encode.written = writer.len();
            self.encode.direct_started = true;
            if let Some(cold) = self.cold.as_mut() {
                cold.out.clear();
            }
        }
        let mut writer = OutputSlice::new(output, self.encode.written);
        let pass = {
            let (encode, cold) = (&mut self.encode, &mut self.cold);
            enc_term_int(
                Some(encode),
                None,
                self.opts,
                self.node_source,
                self.record_splits,
                self.iovec,
                self.size.output,
                cold,
                None,
                budget,
                &mut writer,
                size_work,
            )?
        };
        self.opts = pass.opts;
        let mut done = pass.done;
        let used = pass.consumed;
        self.encode.written = writer.len();
        if writer.failed() {
            return Err(EncodeError::SystemLimit);
        }
        if done && self.opts.local {
            let written = self.encode.written;
            let hash_walk = self
                .cold()
                .local_hash
                .get_or_insert_with(|| BlockHashWalk::local(written - 6));
            let remaining_work = budget.saturating_sub(used);
            let hash_budget = (remaining_work / 32).saturating_mul(128);
            let (hash_done, hash_work) = hash_walk.step(writer.slice(6..written), hash_budget);
            let consumed = (hash_work / 128).saturating_mul(32);
            if hash_done {
                let hash = hash_walk.hash().ok_or(EncodeError::SystemLimit)?;
                writer.patch(2, &hash.to_be_bytes());
            } else {
                done = false;
            }
            let used = used.saturating_add(consumed);
            if writer.failed() {
                return Err(EncodeError::SystemLimit);
            }
            return Ok((done, used));
        }
        if writer.failed() {
            return Err(EncodeError::SystemLimit);
        }
        Ok((done, used))
    }

    /// Encode into a fresh refc binary of the sized length, as `erts_term_to_binary_int` fills
    /// `erts_bin_nrml_alloc(size)` before the ProcBin is built. Returns the finished term, or
    /// the partly filled binary if the budget ran out.
    // Port of erts/emulator/beam/external.c:2519-2582 (erts_term_to_binary_int), OTP-29.1.1.
    pub fn encode_into_refc<H: HeapAlloc>(
        &mut self,
        heap: &mut H,
        budget: usize,
    ) -> Result<(RefcEncoded, usize), EncodeError> {
        let size = self.output_size().ok_or(EncodeError::SystemLimit)?;
        let mut binary = RefcBinary::new_uninit(size);
        let (done, work) = self.step_into(
            binary.bytes_mut_unique().ok_or(EncodeError::SystemLimit)?,
            budget,
        )?;
        if !done {
            return Ok((RefcEncoded::Partial(binary), work));
        }
        let term = install_refc_binary(heap, binary, size)?;
        Ok((RefcEncoded::Done(term), work))
    }

    /// Encode a simple result directly into its final binary, using erts' stack buffer only
    /// for the compression source on the compressed simple path.
    // Port of erts/emulator/beam/external.c:2250-2319 (`erts_term_to_binary_simple`), OTP-29.1.1.
    pub fn encode_simple_binary<H: HeapAlloc>(
        &mut self,
        heap: &mut H,
    ) -> Result<Term, EncodeError> {
        let size = self.output_size().ok_or(EncodeError::SystemLimit)?;
        if size > 64 || !self.finishes_simple() {
            return Err(EncodeError::BadArg);
        }
        let term = self.encode.current.take().ok_or(EncodeError::SystemLimit)?;
        let mut builder = TermBuilder::new(heap);
        if let Some(level) = self.opts.compressed.filter(|level| *level > 0) {
            let mut plain = [0; 64];
            let written = self.encode_simple_into(term, &mut plain[..size])?;
            let result = builder.binary_from_fn_with_len(size, |destination| {
                if written >= 6 {
                    let mut compressor = Compress::new(Compression::new(level as u32), true);
                    let status = compressor
                        .compress(
                            &plain[1..written],
                            &mut destination[6..],
                            FlushCompress::Finish,
                        )
                        .map_err(|_| arinsal_term::TermError::SystemLimit)?;
                    let compressed_len = usize::try_from(compressor.total_out())
                        .map_err(|_| arinsal_term::TermError::SystemLimit)?;
                    if status == Status::StreamEnd && compressed_len + 6 <= written {
                        destination[0] = 131;
                        destination[1] = 80;
                        destination[2..6].copy_from_slice(&((written - 1) as u32).to_be_bytes());
                        return Ok(compressed_len + 6);
                    }
                }
                destination[..written].copy_from_slice(&plain[..written]);
                Ok(written)
            });
            return result.map_err(|_| EncodeError::SystemLimit);
        }
        let mut encode_error = None;
        let result = builder.binary_from_fn_with_len(size, |destination| {
            self.encode_simple_into(term, destination).map_err(|error| {
                encode_error = Some(error);
                match error {
                    EncodeError::BadArg => arinsal_term::TermError::BadArg,
                    EncodeError::SystemLimit => arinsal_term::TermError::SystemLimit,
                }
            })
        });
        if let Some(error) = encode_error {
            return Err(error);
        }
        result.map_err(|_| EncodeError::SystemLimit)
    }

    fn encode_simple_into(&mut self, term: Term, output: &mut [u8]) -> Result<usize, EncodeError> {
        let mut out = OutputSlice::new(output, 0);
        out.push(131);
        if self.opts.local {
            out.extend_from_slice(&[121, 0, 0, 0, 0]);
        }
        let pass = enc_term_int(
            None,
            Some(term),
            self.opts,
            self.node_source,
            self.record_splits,
            self.iovec,
            self.size.output,
            &mut self.cold,
            None,
            usize::MAX,
            &mut out,
            0,
        )?;
        self.opts = pass.opts;
        if !pass.done || out.failed() {
            return Err(EncodeError::SystemLimit);
        }
        if self.opts.local {
            let written = out.len();
            let hash = local_term_hash(out.slice(6..written));
            out.patch(2, &hash.to_be_bytes());
        }
        Ok(out.len())
    }

    /// Continue the zlib stream directly into the destination's reserved byte range.
    // Port of erts/emulator/beam/external.c:2750-2807 (TTBCompress), OTP-29.1.1.
    pub fn compress_into(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        budget: usize,
    ) -> Result<(bool, usize), EncodeError> {
        let level = self
            .opts
            .compressed
            .filter(|level| *level > 0)
            .ok_or(EncodeError::BadArg)?;
        let compress = &mut self.compress;
        let compressor = compress
            .stream
            .get_or_insert_with(|| Compress::new(Compression::new(level as u32), true));
        let input_at =
            usize::try_from(compressor.total_in()).map_err(|_| EncodeError::SystemLimit)?;
        let output_at =
            usize::try_from(compressor.total_out()).map_err(|_| EncodeError::SystemLimit)?;
        if input_at > input.len() || output_at > output.len() {
            return Err(EncodeError::SystemLimit);
        }
        if output_at == output.len() {
            return Ok((compress.finished, 0));
        }
        let end = output_at.saturating_add(budget.max(1)).min(output.len());
        let before = compressor.total_out();
        let status = compressor
            .compress(
                &input[input_at..],
                &mut output[output_at..end],
                FlushCompress::Finish,
            )
            .map_err(|_| EncodeError::SystemLimit)?;
        let written = usize::try_from(compressor.total_out() - before)
            .map_err(|_| EncodeError::SystemLimit)?;
        compress.finished = status == Status::StreamEnd;
        Ok((compress.finished, written))
    }

    /// Whether the compressed stream fits the size of its plain ETF binary.
    pub fn compression_is_useful(&self) -> bool {
        self.compress.finished
            && self.compress.stream.as_ref().is_some_and(|compressor| {
                compressor.total_out().saturating_add(6) <= self.size.output as u64
            })
    }

    /// Whether the zlib stream reached its final block.
    pub fn compression_finished(&self) -> bool {
        self.compress.finished
    }

    /// Number of compressed payload bytes emitted so far.
    pub fn compressed_payload_len(&self) -> Option<usize> {
        self.compress
            .stream
            .as_ref()
            .and_then(|compressor| usize::try_from(compressor.total_out()).ok())
    }

    /// Whether the destination has no remaining compressed payload capacity.
    pub fn compression_output_full(&self) -> bool {
        self.compress.stream.as_ref().is_some_and(|compressor| {
            compressor.total_out() >= self.size.output.saturating_sub(6) as u64
        })
    }

    /// Finish compression and return the serialized byte vector.
    pub fn finish_binary(self) -> Result<Vec<u8>, EncodeError> {
        self.finish_binary_buffer().map(SmallVec::into_vec)
    }

    /// Finish as an inline buffer when the ETF output is small.
    pub fn finish_binary_buffer(mut self) -> Result<SmallVec<[u8; 64]>, EncodeError> {
        self.patch_local_hash();
        if self.opts.compressed.is_some_and(|level| level > 0) {
            return encode_bytes(self.take_out(), self.opts).map(SmallVec::from_vec);
        }
        Ok(SmallVec::from_vec(self.take_out()))
    }

    fn take_out(&mut self) -> Vec<u8> {
        self.cold.take().map(|cold| cold.out).unwrap_or_default()
    }

    fn patch_local_hash(&mut self) {
        if self.opts.local {
            let out = &mut self.cold().out;
            let hash = local_term_hash(&out[6..]);
            out[2..6].copy_from_slice(&hash.to_be_bytes());
        }
    }

    /// Finish as `term_to_iovec/1,2`, preserving large-binary split boundaries.
    pub fn finish_iovec(&mut self) -> Result<(Vec<Vec<u8>>, bool), EncodeError> {
        self.patch_local_hash();
        if self.opts.compressed.is_some_and(|level| level > 0) {
            return Ok((vec![encode_bytes(self.take_out(), self.opts)?], true));
        }
        let EncodeCold { out, splits, .. } = *self.cold.take().unwrap_or_default();
        let mut at = 0;
        let mut parts = Vec::new();
        for (start, end) in splits {
            if start > at {
                parts.push(out[at..start].to_vec());
            }
            parts.push(out[start..end].to_vec());
            at = end;
        }
        if at < out.len() {
            parts.push(out[at..].to_vec());
        }
        Ok((parts, false))
    }
}

/// Encode one term with the default `term_to_binary/1` options without running its BIF body.
///
/// Port of erts/emulator/beam/external.c:3305 (`erts_term_to_binary`), OTP-29.1.1.
pub fn encode_term_to_binary(term: Term) -> Result<Vec<u8>, EncodeError> {
    let mut walk = TtbContext::new(&[term])?;
    walk.step(usize::MAX)?;
    walk.finish_binary()
}

// Port of erts/emulator/beam/external.c:3244 (enc_term, local pid/port/ref identity), OTP-29.1.1.
fn local_identity(
    identity: Identity,
    internal: bool,
    local: bool,
    local_node: Option<(arinsal_term::Atom, u32)>,
) -> Identity {
    if !internal || local {
        return identity;
    }
    let Some((local_node, local_creation)) = local_node else {
        return identity;
    };
    match identity {
        Identity::Pid {
            node,
            creation: 0,
            index,
            serial,
        } if node == atoms::NONAME => Identity::Pid {
            node: local_node,
            creation: local_creation,
            index,
            serial,
        },
        Identity::Port {
            node,
            creation: 0,
            id,
        } if node == atoms::NONAME => Identity::Port {
            node: local_node,
            creation: local_creation,
            id,
        },
        Identity::Ref {
            node,
            creation: 0,
            ids,
        } if node == atoms::NONAME => Identity::Ref {
            node: local_node,
            creation: local_creation,
            ids,
        },
        other => other,
    }
}

// Port of is_internal_pid/is_internal_port/is_internal_ref in
// erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
fn is_internal_identity(term: Term) -> bool {
    match term.classify() {
        TermKind::Pid => term.as_pid().is_some(),
        TermKind::Port => term.as_port().is_some(),
        TermKind::Ref => term.local_ref_numbers().is_some() || term.is_magic_ref(),
        _ => false,
    }
}

// Port of erts/emulator/beam/external.c:2974-3019, 3651, 3686, OTP-29.1.1.
fn write_node(
    out: &mut impl ByteOutput,
    atoms: Atoms<'_>,
    node: arinsal_term::Atom,
    internal: bool,
    opts: EncodeOpts,
) -> Result<(), EncodeError> {
    if opts.local && internal {
        out.push(106);
        Ok(())
    } else {
        atom_bytes_in(atoms, out, node, opts.minor)
    }
}

// Port of erts/emulator/beam/external.c:2978-3019, 3651, 3686, OTP-29.1.1.
fn local_creation(creation: u32, internal: bool, opts: EncodeOpts) -> u32 {
    if opts.local && internal { 0 } else { creation }
}

fn encode_bytes(plain: Vec<u8>, opts: EncodeOpts) -> Result<Vec<u8>, EncodeError> {
    if let Some(level) = opts.compressed.filter(|n| *n > 0) {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), Compression::new(level as u32));
        z.write_all(&plain[1..])
            .map_err(|_| EncodeError::SystemLimit)?;
        let bytes = z.finish().map_err(|_| EncodeError::SystemLimit)?;
        // Port of erts/emulator/beam/external.c:2276-2300, OTP-29.1.1.
        if bytes.len() + 5 < plain.len() {
            let mut compressed = vec![131, 80];
            compressed.extend_from_slice(&((plain.len() - 1) as u32).to_be_bytes());
            compressed.extend_from_slice(&bytes);
            return Ok(compressed);
        }
    }
    Ok(plain)
}

/// `encode_size_struct_int`: size the term with `budget` yield counts, a loop over a
/// frame-local work stack; on running out of budget only the stack, the pending object and
/// the sizes so far are saved into the context. Returns whether the pass finished.
// Port of erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
struct SizePass {
    done: bool,
    consumed: usize,
    encoded: usize,
    opts: EncodeOpts,
}

#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "Keep the explicit inputs of erts encode_size_struct_int visible."
)]
fn encode_size_struct_int(
    mut ctx: Option<&mut TtbSizeContext>,
    mut opts: EncodeOpts,
    node_source: Option<fn() -> (Atom, u32)>,
    initial_term: Option<Term>,
    stack: &mut WStack<'_>,
    acmp: Option<&dist::ErtsAtomCacheMap>,
    mut iov: Option<&mut dist::TtbIovSize>,
    budget: usize,
    initial_consumed: usize,
) -> Result<SizePass, EncodeError> {
    if let Some(context) = ctx.as_deref_mut() {
        stack.restore(&mut context.work);
    }
    let table = Atoms {
        table: global_atoms(),
        acmp,
    };
    let minor = opts.minor;
    let mut total = ctx.as_deref().map_or(1, |context| context.encoded);
    let mut output_total = ctx.as_deref().map_or(1, |context| context.output);
    if ctx.is_none() && opts.local {
        total += 5;
        output_total += 5;
    }
    let mut work = initial_consumed;
    let mut obj = match ctx.as_deref_mut() {
        Some(context) => match context.current.take() {
            Some(obj) => obj,
            None => match size_pop(stack)? {
                Some(obj) => obj,
                None => {
                    return Ok(SizePass {
                        done: true,
                        consumed: work,
                        encoded: total,
                        opts,
                    });
                }
            },
        },
        None => match initial_term {
            Some(obj) => obj,
            None => match size_pop(stack)? {
                Some(obj) => obj,
                None => {
                    return Ok(SizePass {
                        done: true,
                        consumed: work,
                        encoded: total,
                        opts,
                    });
                }
            },
        },
    };
    macro_rules! save {
        ($pending:expr, $save_stack:expr) => {{
            if let Some(context) = ctx.as_deref_mut() {
                if $save_stack {
                    stack.save(&mut context.work);
                }
                context.current = $pending;
                context.encoded = total;
                context.output = output_total;
            }
        }};
    }
    macro_rules! add {
        ($size:expr) => {{
            let size = $size;
            total = total.checked_add(size).ok_or(EncodeError::SystemLimit)?;
            output_total = output_total
                .checked_add(size)
                .ok_or(EncodeError::SystemLimit)?;
        }};
    }
    loop {
        // `if (ctx && --r <= 0)` of erts: yield before sizing `obj`.
        if ctx.is_some() && work + 1 >= budget {
            save!(Some(obj), true);
            return Ok(SizePass {
                done: false,
                consumed: work,
                encoded: total,
                opts,
            });
        }
        work += 1;
        match fast_encode_kind(obj) {
            FastEncodeKind::Small(value) => add!(small_size(value)),
            FastEncodeKind::Atom(atom) => add!(atom_size_in(table, atom, minor)?),
            FastEncodeKind::Nil => add!(1),
            FastEncodeKind::List(cons) => {
                // Port of erts/emulator/beam/external.c (is_external_string), OTP-29.1.1.
                let (len, is_string) = external_string_prefix(obj, cons);
                work += len / 2;
                if is_string {
                    add!(3 + len);
                } else {
                    add!(5);
                    let (head, rest) = cons.pair();
                    stack.push2(rest.word(), LIST_TAIL_OP);
                    obj = head;
                    continue;
                }
            }
            FastEncodeKind::Tuple(tuple) => {
                let arity = tuple.arity();
                add!(if arity <= 255 { 2 } else { 5 });
                if arity > 0 {
                    if arity > 1 {
                        let pointer = tuple.element_pointer(1).ok_or(EncodeError::BadArg)?;
                        push_size_tuple_array(stack, pointer, arity - 1);
                    }
                    obj = tuple.get(0).ok_or(EncodeError::BadArg)?;
                    continue;
                }
            }
            FastEncodeKind::Rare(TermKind::Bitstring) => {
                // ERTS_PIN_BITSTRING: a writable binary is pinned in place (shrunk, no longer
                // writable), so the dist encode can reference it.
                // Port of erts/emulator/beam/external.c (encode_size_struct_int, BITSTRING_DEF)
                // and erl_bits.c (erts_pin_writable_binary), OTP-29.1.1.
                arinsal_term::raw::pin_writable_bitstring(obj);
                let bits =
                    arinsal_term::erl_bits::bitstring_bit_len(obj).ok_or(EncodeError::BadArg)?;
                let len = bits.div_ceil(8);
                let header: usize = if bits.is_multiple_of(8) { 5 } else { 6 };
                // Port of erts/emulator/beam/external.c (encode_size_struct_int, BITSTRING_DEF
                // with `copy_payload == 0`), OTP-29.1.1: a dist encode (`vlen >= 0`) references
                // a large aligned refc payload in the I/O vector.
                if let Some(iov) = iov.as_deref_mut()
                    && bits > ERL_ONHEAP_BITS_LIMIT
                    && raw::refc_payload(obj).is_some()
                {
                    add!(header);
                    let csz = output_total - iov.last_result;
                    iov.last_result = output_total;
                    // Trailing bits, if any.
                    add!(usize::from(!bits.is_multiple_of(8)));
                    let size = bits / 8;
                    iov.vlen +=
                        (2 + csz / MAX_SYSIOVEC_IOVLEN + size / MAX_SYSIOVEC_IOVLEN) as isize;
                    iov.extra_size += size;
                } else {
                    add!(header.checked_add(len).ok_or(EncodeError::SystemLimit)?);
                }
            }
            FastEncodeKind::Rare(TermKind::Number) => {
                if obj.header().is_some_and(|header| header & 63 == 0x18) {
                    add!(if minor == 0 { 32 } else { 9 });
                } else {
                    add!(bignum_size(obj)?);
                }
            }
            FastEncodeKind::Rare(kind) => {
                let (size, local_headers, next) =
                    size_rare(kind, obj, &mut opts, node_source, stack, table)?;
                total = total.checked_add(size).ok_or(EncodeError::SystemLimit)?;
                output_total = output_total
                    .checked_add(size + local_headers)
                    .ok_or(EncodeError::SystemLimit)?;
                if let Some(next) = next {
                    obj = next;
                    continue;
                }
            }
        }
        match size_pop(stack)? {
            Some(next) => obj = next,
            None => {
                save!(None, false);
                return Ok(SizePass {
                    done: true,
                    consumed: work,
                    encoded: total,
                    opts,
                });
            }
        }
    }
}

// Port of erts/emulator/beam/external.c:3253 (enc_term_int), OTP-29.1.1.
struct EncodePass {
    done: bool,
    consumed: usize,
    opts: EncodeOpts,
}

#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "Keep the explicit inputs of erts enc_term_int visible."
)]
fn enc_term_int(
    mut ctx: Option<&mut TtbEncodeContext>,
    initial_term: Option<Term>,
    mut opts: EncodeOpts,
    node_source: Option<fn() -> (Atom, u32)>,
    record_splits: bool,
    iovec: bool,
    expected_size: usize,
    cold: &mut Option<Box<EncodeCold>>,
    acmp: Option<&dist::ErtsAtomCacheMap>,
    budget: usize,
    out: &mut impl ByteOutput,
    mut consumed: usize,
) -> Result<EncodePass, EncodeError> {
    let table = Atoms {
        table: global_atoms(),
        acmp,
    };
    // The stack and the pending object live in locals so that the output writes cannot
    // alias them; erts keeps them in registers (`DECLARE_WSTACK`, `obj`).
    let mut default = WStackDefault::new();
    let mut stack = WStack::declare(&mut default);
    if let Some(context) = ctx.as_deref_mut() {
        stack.restore(&mut context.work);
    }
    let mut cur = match ctx.as_deref_mut() {
        Some(context) => context.current.take(),
        None => initial_term,
    };
    let mut free_first = ctx.as_deref().is_none_or(|context| context.free_first);
    loop {
        if ctx.is_some()
            && consumed + 1 >= budget
            && !(free_first && (cur.is_some() || !stack.is_empty()))
        {
            break;
        }
        let term = if let Some(term) = cur.take() {
            term
        } else {
            // outer_loop
            let Some(object_word) = stack.pop() else {
                break;
            };
            let command = stack.pop_word();
            if command == ENC_TERM {
                term_from_bits(object_word)
            } else if command == ENC_ONE_CONS {
                let list = term_from_bits(object_word);
                let cons = Cons::try_from(list).map_err(|_| EncodeError::BadArg)?;
                encode_one_cons(&mut stack, out, cons)?
            } else if command == ENC_MAP_PAIR {
                let remaining = object_word;
                let vptr = stack.pop_word();
                let kptr = stack.pop_word();
                let key = term_at_pointer(kptr);
                let value = term_at_pointer(vptr);
                if remaining > 1 {
                    push_flatmap_task(&mut stack, kptr + 8, vptr + 8, remaining - 1);
                }
                push_term_task(&mut stack, ENC_TERM, value);
                key
            } else if command >= ENC_LAST_ARRAY_ELEMENT {
                // ENC_LAST_ARRAY_ELEMENT+N: a tuple element pointer and count.
                let remaining = command - ENC_LAST_ARRAY_ELEMENT + 1;
                let pointer = object_word;
                let element = term_at_pointer(pointer);
                if remaining > 1 {
                    push_tuple_pointer_task(&mut stack, command - 1, pointer + 8);
                }
                element
            } else if command == ENC_PATCH_FUN_SIZE {
                consumed += 1;
                let at = usize::try_from(object_word).map_err(|_| EncodeError::BadArg)?;
                let size = u32::try_from(out.len() - at).map_err(|_| EncodeError::SystemLimit)?;
                out.patch(at, &size.to_be_bytes());
                continue;
            } else if command == ENC_BIN_COPY {
                let term = term_from_bits(object_word);
                let bits = pop_stack_small(&mut stack);
                let copied = pop_stack_small(&mut stack);
                let start = pop_stack_small(&mut stack);
                // Port of erts/emulator/beam/external.c:3368 (ENC_BIN_COPY), OTP-29.1.1.
                let len = bits.div_ceil(8);
                let available = budget.saturating_sub(consumed);
                if available == 0 {
                    stack.push(stack_small(start)?);
                    stack.push(stack_small(copied)?);
                    stack.push(stack_small(bits)?);
                    stack.push2(ENC_BIN_COPY, term.word());
                    break;
                }
                let amount = len.saturating_sub(copied).min(available);
                let bit_count = (amount * 8).min(bits.saturating_sub(copied * 8));
                out.write_bitstring(term, copied * 8, bit_count)?;
                consumed += amount;
                if copied + amount < len {
                    stack.push(stack_small(start)?);
                    stack.push(stack_small(copied + amount)?);
                    stack.push(stack_small(bits)?);
                    stack.push2(ENC_BIN_COPY, term.word());
                } else {
                    if !bits.is_multiple_of(8) {
                        out.mask_last(0xff << (8 - bits % 8));
                    }
                    if len > 64 && record_splits {
                        cold.get_or_insert_with(Default::default)
                            .splits
                            .push((start, out.len()));
                    }
                }
                continue;
            } else if command == ENC_HASHMAP_NODE {
                let node = term_from_bits(object_word);
                cur = Some(push_hashmap_node_tasks(
                    &mut stack,
                    node,
                    Some(ENC_HASHMAP_NODE),
                    Some(ENC_TERM),
                )?);
                continue;
            } else if command == ENC_START_SORTING_MAP {
                debug_assert_eq!(object_word, Term::NON_VALUE.word());
                let mut sorting = cold
                    .get_or_insert_with(Default::default)
                    .map_sort
                    .take()
                    .ok_or(EncodeError::BadArg)?;
                let work_budget = budget.saturating_sub(consumed).max(1);
                consumed += sorting.step(work_budget);
                if sorting.is_done() {
                    push_sorted_map_tasks(&mut stack, (*sorting).finish());
                } else {
                    cold.get_or_insert_with(Default::default).map_sort = Some(sorting);
                    stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                }
                continue;
            } else {
                return Err(EncodeError::BadArg);
            }
        };
        if !std::mem::take(&mut free_first) {
            consumed += 1;
        }
        match fast_encode_kind(term) {
            FastEncodeKind::Small(n) => write_small(out, n),
            FastEncodeKind::Atom(atom) => {
                atom_bytes_in(table, out, atom, opts.minor)?;
            }
            FastEncodeKind::Nil => out.push(106),
            FastEncodeKind::Rare(TermKind::Number) => {
                if let Some(header) = term.header() {
                    if header & 63 == 0x18 {
                        // SAFETY: a live boxed FLOAT has one initialized data word.
                        let f = unsafe { term.float_ref() }
                            .ok_or(EncodeError::BadArg)?
                            .get();
                        if opts.minor == 0 {
                            let s = format!("{f:.20e}");
                            let (mantissa, exponent) = s.split_once('e').unwrap();
                            let exp: i32 = exponent.parse().unwrap();
                            let rendered = format!(
                                "{mantissa}e{}{:02}",
                                if exp < 0 { '-' } else { '+' },
                                exp.abs()
                            );
                            out.push(99);
                            out.extend_from_slice(rendered.as_bytes());
                            out.extend_zeroed(31 - rendered.len());
                        } else {
                            out.push(70);
                            out.extend_from_slice(&f.to_bits().to_be_bytes());
                        }
                    } else {
                        // SAFETY: a live boxed integer has initialized magnitude words.
                        let n = unsafe { term.big_ref() }
                            .ok_or(EncodeError::BadArg)?
                            .to_bigint();
                        int_bytes(out, &n);
                    }
                }
            }
            FastEncodeKind::List(cons) => {
                // Port of erts/emulator/beam/external.c:3703 (LIST_DEF), OTP-29.1.1.
                let (len, is_string) = external_string_prefix(term, cons);
                if is_string {
                    out.push(107);
                    out.extend_from_slice(&(len as u16).to_be_bytes());
                    let first = cons.head().as_small().ok_or(EncodeError::BadArg)?;
                    out.push(first as u8);
                    let mut cursor = cons.tail();
                    for _ in 1..len {
                        // external_string_prefix already walked these cons cells.
                        let cell = Cons::try_from(cursor).map_err(|_| EncodeError::BadArg)?;
                        out.push(cell.head().as_small().ok_or(EncodeError::BadArg)? as u8);
                        cursor = cell.tail();
                    }
                    consumed += len;
                } else {
                    // Port of erts/emulator/beam/external.c (LIST_DEF), OTP-29.1.1.
                    consumed += len / 2;
                    out.push(108);
                    let len_at = out.len();
                    out.extend_from_slice(&0u32.to_be_bytes());
                    // `WSTACK_PUSH2(s, ep, 1)` then `goto encode_one_cons`.
                    stack.push2(stack_small(len_at)?, 1);
                    cur = Some(encode_one_cons(&mut stack, out, cons)?);
                }
            }
            FastEncodeKind::Tuple(tuple) => {
                let arity = tuple.arity();
                if arity <= 255 {
                    out.extend_from_slice(&[104, arity as u8]);
                } else {
                    out.push(105);
                    out.extend_from_slice(&(arity as u32).to_be_bytes());
                }
                if arity > 0 {
                    // WSTACK_PUSH2(s, ENC_LAST_ARRAY_ELEMENT+i-1, ptr)
                    let pointer = tuple.element_pointer(0).ok_or(EncodeError::BadArg)?;
                    push_tuple_pointer_task(
                        &mut stack,
                        ENC_LAST_ARRAY_ELEMENT + arity as u64 - 1,
                        pointer,
                    );
                }
            }
            FastEncodeKind::Rare(TermKind::Bitstring) => {
                // ERTS_PIN_BITSTRING before the base is read: pinning may move the bytes.
                // Port of erts/emulator/beam/external.c (enc_term_int, BITSTRING_DEF) and
                // erl_bits.c (erts_pin_writable_binary), OTP-29.1.1.
                arinsal_term::raw::pin_writable_bitstring(term);
                // SAFETY: the binary owner remains live and no append runs during encoding.
                let view = unsafe { term.binary_ref() }.ok_or(EncodeError::BadArg)?;
                let bits = view.bit_len();
                let len = bits.div_ceil(8);
                let n = u32::try_from(len)
                    .map_err(|_| EncodeError::SystemLimit)?
                    .to_be_bytes();
                if bits.is_multiple_of(8) {
                    out.extend_from_slice(&[109, n[0], n[1], n[2], n[3]]);
                } else {
                    out.extend_from_slice(&[77, n[0], n[1], n[2], n[3], (bits % 8) as u8]);
                }
                let start = out.len();
                if len != 0 {
                    // Port of erts/emulator/beam/external.c (BITSTRING_DEF), OTP-29.1.1.
                    let aligned = view.start_bit().is_multiple_of(8);
                    let copy_payload = bits <= ERL_ONHEAP_BITS_LIMIT || !iovec || !aligned;
                    let left = budget.saturating_sub(consumed);
                    let referenced = if !copy_payload && opts.dist {
                        raw::refc_payload(term)
                    } else {
                        None
                    };
                    if let Some((bin, offset)) = referenced {
                        // Reference the stored data directly; the trailing bits, which the
                        // I/O vector cannot address, are copied after it.
                        out.store_in_vec(bin, offset, bits / 8)?;
                        if !bits.is_multiple_of(8) {
                            out.write_bitstring(term, bits / 8 * 8, bits % 8)?;
                            out.mask_last(0xff << (8 - bits % 8));
                        }
                    } else if copy_payload && len > left.saturating_mul(8) {
                        stack.push(stack_small(start)?);
                        stack.push(stack_small(0)?);
                        stack.push(stack_small(bits)?);
                        stack.push2(ENC_BIN_COPY, term.word());
                    } else {
                        if aligned && bits.is_multiple_of(8) {
                            // copy_binary_to_buffer: one memcpy of the payload.
                            let from = view.start_bit() / 8;
                            out.extend_from_slice(
                                view.bytes()
                                    .get(from..from + len)
                                    .ok_or(EncodeError::BadArg)?,
                            );
                        } else {
                            out.write_bitstring(term, 0, bits)?;
                            if bits % 8 != 0 {
                                out.mask_last(0xff << (8 - bits % 8));
                            }
                        }
                        if len > 64 && record_splits {
                            cold.get_or_insert_with(Default::default)
                                .splits
                                .push((start, out.len()));
                        }
                    }
                }
            }
            FastEncodeKind::Rare(kind) => {
                enc_rare(
                    kind,
                    term,
                    out,
                    &mut stack,
                    &mut opts,
                    node_source,
                    table,
                    cold,
                )?;
            }
        }
    }
    let done = stack.is_empty()
        && cur.is_none()
        && cold.as_ref().is_none_or(|cold| cold.map_sort.is_none());
    if let Some(context) = ctx {
        if !done {
            stack.save(&mut context.work);
        }
        context.current = cur;
        context.free_first = !done;
    }
    if out.failed() || (done && !iovec && !opts.dist && out.len() != expected_size) {
        return Err(EncodeError::SystemLimit);
    }
    Ok(EncodePass {
        done,
        consumed: if done { consumed } else { budget.max(consumed) },
        opts,
    })
}

#[cfg(test)]
mod map_sort_tests {
    #[test]
    fn reports_encode_walk_layout() {
        use super::*;
        eprintln!(
            "TtbContext={} WStack={} EncodeCold={} BlockHashWalk={} EncodeOpts={} Compress={} out={} splits={} work={}",
            std::mem::size_of::<TtbContext>(),
            std::mem::size_of::<WordStack<'_>>(),
            std::mem::size_of::<EncodeCold>(),
            std::mem::size_of::<BlockHashWalk>(),
            std::mem::size_of::<EncodeOpts>(),
            std::mem::size_of::<Option<Compress>>(),
            std::mem::size_of::<Vec<u8>>(),
            std::mem::size_of::<Vec<(usize, usize)>>(),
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

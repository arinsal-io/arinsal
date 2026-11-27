//! Stable external `phash2` hashing for implemented term kinds.
// Port of erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
use crate::raw::Cons;
use crate::raw::estack::{ErtsEStack, ErtsSavedEStack};
use crate::{
    ARITY, BIN_REF, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FLOAT, FUN, HEAP_BITS, MAP, NEG_BIG,
    POS_BIG, RECORD, REF, SUB_BITS, Term, TermKind, global_atoms,
};
use arinsal_alloc::typed::ErtsAlcType;

const H: u32 = 0x9e37_79b9;

// Port of erts/emulator/beam/erl_term_hashing.c:426 (MIX), OTP-29.1.1.
#[inline(always)]
fn mix(mut a: u32, mut b: u32, mut c: u32) -> u32 {
    a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 13);
    b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 8);
    c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 13);
    a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 12);
    b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 16);
    c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 5);
    a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 3);
    b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 10);
    c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 15);
    c
}
#[inline(always)]
fn combine(hash: &mut u32, a: u32, b: u32, constant: u32) {
    *hash = mix(constant.wrapping_add(a), constant.wrapping_add(b), *hash);
}
fn atom_hash(text: &str) -> u32 {
    crate::atom::otp_atom_hash(text)
}
fn block_hash(bytes: &[u8], initial: u32) -> u32 {
    // Port of erts/emulator/beam/erl_term_hashing.c:454-515, OTP-29.1.1.
    let mut a = H;
    let mut b = H;
    let mut c = initial;
    let (chunks, remaining) = bytes.as_chunks::<12>();
    for block in chunks {
        a = a.wrapping_add(u32::from_le_bytes(block[0..4].try_into().unwrap()));
        b = b.wrapping_add(u32::from_le_bytes(block[4..8].try_into().unwrap()));
        c = c.wrapping_add(u32::from_le_bytes(block[8..12].try_into().unwrap()));
        let result = mix_state(a, b, c);
        (a, b, c) = result;
    }
    c = c.wrapping_add(bytes.len() as u32);
    for (i, byte) in remaining.iter().enumerate() {
        match i {
            0..=3 => a = a.wrapping_add((*byte as u32) << (8 * i)),
            4..=7 => b = b.wrapping_add((*byte as u32) << (8 * (i - 4))),
            // Jenkins reserves the low byte of `c` for the total length.
            _ => c = c.wrapping_add((*byte as u32) << (8 * (i - 7))),
        }
    }
    mix(a, b, c)
}
fn mix_state(mut a: u32, mut b: u32, mut c: u32) -> (u32, u32, u32) {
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

const HASH_MAP_TAIL: Term = Term(1 << 6);
const HASH_MAP_PAIR: Term = Term(2 << 6);

/// `ErtsMakeHash2TrapLocation` with its member of the `trap_location_state` union.
// Port of erts/emulator/beam/erl_term_hashing.c (ErtsMakeHash2TrapLocation,
// ErtsMakeHash2Context), OTP-29.1.1.
enum TrapLocation {
    /// `hash2_common_1` and `hash2_common_2`, which resume at `hash2_common`.
    Common,
    /// `hash2_common_3`, which resumes with the saved term.
    Common3,
    /// `tag_primary_list`: `ctx.ptr`, `ctx.sh` and `ctx.c`.
    List { ptr: Term, sh: u32, c: u32 },
    /// `record_subtag`: the fields below `i` are left.
    Record { i: usize },
    /// `arityval_subtag`: the elements below `i` are left.
    Arityval { i: usize },
    /// `hamt_subtag_head_flatmap`: the pairs below `i` are left.
    Flatmap { i: usize },
    /// `map_subtag`: the first `i` node slots are pushed.
    Map { i: usize },
    /// `fun_subtag`: the environment words below `num_free` are left.
    Fun { num_free: usize },
    /// `neg_big_subtag`: the first `i` digits are hashed.
    Big { i: usize },
    /// `sub_binary_subtag_1` and, with a copy buffer, `sub_binary_subtag_2`.
    Binary(BinaryJob),
}

/// The saved state of a binary hashed in several slices.
// Port of ErtsMakeHash2Context_SUB_BINARY_SUBTAG, OTP-29.1.1.
struct BinaryJob {
    processed: usize,
    state: (u32, u32, u32),
    /// `buf` and `done`, used only when the binary starts inside a byte.
    copy: Option<(Vec<u8>, bool)>,
}

/// What one call of the trapping binary case produced: the hash, or the trap location.
enum BinaryStep {
    Done { hash: u32, left: i64 },
    Trap(BinaryJob),
}

/// Bytes of a binary hashed per iteration.
// Port of `BLOCK_HASH_BYTES_PER_ITER` in erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
const BLOCK_HASH_BYTES_PER_ITER: usize = 12;

/// Bytes copied while trapping on a bit-offset binary.
// Port of `BINARY_BUF_SIZE` in erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
const BINARY_BUFFER_SIZE: usize = BLOCK_HASH_BYTES_PER_ITER * 256;

/// Iterations `phash2` runs per reduction left.
// Port of `ITERATIONS_PER_RED` in `make_hash2_helper`, erts/emulator/beam/erl_term_hashing.c,
// OTP-29.1.1.
pub const HASH2_ITERATIONS_PER_RED: i64 = 64;

/// Progress of [`make_hash2_helper`].
pub enum Hash2Progress {
    /// The hash, and the iterations the run consumed.
    Done {
        /// The hash value.
        hash: u32,
        /// `max_iterations - iterations_until_trap`.
        used: i64,
    },
    /// The iteration budget ran out: the state to save in the magic binary.
    Yield(ErtsMakeHash2Context),
}

/// The state of a trapped `make_hash2_helper`, kept in the magic binary.
// Port of erts/emulator/beam/erl_term_hashing.c (ErtsMakeHash2Context), OTP-29.1.1.
pub struct ErtsMakeHash2Context {
    trap_location: TrapLocation,
    term: Term,
    hash: u32,
    hash_xor_pairs: u32,
    /// `ESTACK_SAVE`d stack.
    stack: ErtsSavedEStack<Term, 16>,
}

/// `hash2_save_trap_state`; the caller creates or rewrites the magic binary.
// Port of erts/emulator/beam/erl_term_hashing.c (hash2_save_trap_state), OTP-29.1.1.
#[cold]
#[inline(never)]
fn hash2_save_trap_state(
    hash_xor_pairs: u32,
    hash: u32,
    term: Term,
    s: ErtsEStack<'_, Term, 16>,
    trap_location: TrapLocation,
) -> Hash2Progress {
    let mut stack = ErtsSavedEStack::new();
    s.save(&mut stack);
    Hash2Progress::Yield(ErtsMakeHash2Context {
        trap_location,
        term,
        hash,
        hash_xor_pairs,
        stack,
    })
}

/// `SINT32_HASH` or `NOT_SSMALL28_HASH` of a small integer.
// Port of erts/emulator/beam/erl_term_hashing.c (IS_SSMALL28, SINT32_HASH, NOT_SSMALL28_HASH),
// OTP-29.1.1.
#[inline(always)]
fn small_hash_into(hash: &mut u32, n: i64) {
    if ((n >> 27).wrapping_add(1) as u64) < 2 {
        let signed = n as i32;
        if signed < 0 {
            combine(hash, signed.wrapping_neg() as u32, 0, H);
        }
        combine(hash, signed as u32, 0, H);
    } else {
        let mag = n.unsigned_abs();
        combine(
            hash,
            mag as u32,
            (mag >> 32) as u32,
            H.wrapping_mul(if n < 0 { 10 } else { 11 }),
        );
    }
}

fn small_hash(n: i64) -> u32 {
    let mut hash = 0;
    small_hash_into(&mut hash, n);
    hash
}

/// `make_hash2` of an atom or small integer, the cases erts handles before creating its ESTACK.
// Port of erts/emulator/beam/erl_term_hashing.c (make_hash2_helper, the immediate cases),
// OTP-29.1.1.
#[inline(always)]
pub fn hash2_immediate(term: Term) -> Option<u32> {
    simple_hash(term)
}

#[inline]
fn simple_hash(term: Term) -> Option<u32> {
    let word = term.word();
    match word & 15 {
        11 if word & 63 == 11 => Some(
            global_atoms()
                .hash(crate::Atom((word >> 6) as u32))
                .unwrap(),
        ),
        15 => Some(small_hash((word as i64) >> 4)),
        _ => None,
    }
}

#[inline(always)]
fn aligned_binary<'a>(view: &'a crate::BinaryRef<'_>, size: usize, bitsize: usize) -> &'a [u8] {
    let needed = size + usize::from(bitsize != 0);
    let start = view.start_bit() / 8;
    &view.bytes()[start..start + needed]
}

/// Copies a forward bit range to a zero-offset buffer, matching `erts_copy_bits_fwd`.
// Port of erts_copy_bits_fwd used by make_hash2_helper, OTP-29.1.1.
fn copy_bit_range(source: &[u8], start_bit: usize, destination: &mut [u8], bit_len: usize) {
    destination.fill(0);
    let source_byte = start_bit / 8;
    let bit_offset = start_bit % 8;
    let whole_bytes = bit_len / 8;
    if bit_offset == 0 {
        destination[..whole_bytes].copy_from_slice(&source[source_byte..source_byte + whole_bytes]);
    } else {
        for (index, byte) in destination[..whole_bytes].iter_mut().enumerate() {
            let current = source[source_byte + index];
            let next = source.get(source_byte + index + 1).copied().unwrap_or(0);
            *byte = (current << bit_offset) | (next >> (8 - bit_offset));
        }
    }
    let tail_bits = bit_len % 8;
    if tail_bits > 0 {
        let bit = start_bit + whole_bytes * 8;
        let first = source[bit / 8];
        let value = if bit.is_multiple_of(8) {
            first
        } else {
            let next = source.get(bit / 8 + 1).copied().unwrap_or(0);
            (first << (bit % 8)) | (next >> (8 - bit % 8))
        };
        destination[whole_bytes] = value & (u8::MAX << (8 - tail_bits));
    }
}

// Port of `block_hash_buffer` in erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
fn block_hash_buffer(state: &mut (u32, u32, u32), bytes: &[u8]) {
    let (mut a, mut b, mut c) = *state;
    for block in bytes.as_chunks::<BLOCK_HASH_BYTES_PER_ITER>().0 {
        a = a.wrapping_add(u32::from_le_bytes(block[0..4].try_into().unwrap()));
        b = b.wrapping_add(u32::from_le_bytes(block[4..8].try_into().unwrap()));
        c = c.wrapping_add(u32::from_le_bytes(block[8..12].try_into().unwrap()));
        (a, b, c) = mix_state(a, b, c);
    }
    *state = (a, b, c);
}

// Port of `block_hash_final_bytes` in erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
fn block_hash_final_bytes(state: (u32, u32, u32), remaining: &[u8], full_length: usize) -> u32 {
    let (mut a, mut b, mut c) = state;
    c = c.wrapping_add(full_length as u32);
    for (i, byte) in remaining.iter().enumerate() {
        match i {
            0..=3 => a = a.wrapping_add((*byte as u32) << (8 * i)),
            4..=7 => b = b.wrapping_add((*byte as u32) << (8 * (i - 4))),
            _ => c = c.wrapping_add((*byte as u32) << (8 * (i - 7))),
        }
    }
    mix(a, b, c)
}

/// `atom_tab(atom_val(term))->slot.bucket.hvalue` as a `Uint32`.
#[inline(always)]
fn atom_hvalue(atom: crate::Atom) -> u32 {
    global_atoms().hash(atom).unwrap()
}

/// `tuple_val` of a live tuple.
#[inline(always)]
fn tuple_of<'a>(term: Term) -> crate::TupleRef<'a> {
    // SAFETY: the owning heap remains live and unmoved during the walk.
    unsafe { term.tuple_ref() }.expect("a tuple")
}

/// `RECORD_INST_P` of a live native record.
#[inline(always)]
fn record_of<'a>(term: Term) -> crate::RecordRef<'a> {
    // SAFETY: the record instance and definition remain live during the walk.
    unsafe { term.record_ref() }.expect("a record")
}

/// `fun_val` of a live fun.
#[inline(always)]
fn fun_of<'a>(term: Term) -> crate::FunRef<'a> {
    // SAFETY: the owning heap and process-lifetime fun entry remain live during the walk.
    unsafe { term.fun_ref() }.expect("a fun")
}

/// `ERTS_GET_BITSTRING` of a live bitstring.
#[inline(always)]
fn bitstring_of<'a>(term: Term) -> crate::BinaryRef<'a> {
    // SAFETY: the source heap and the binary's backing store remain live during the walk.
    unsafe { term.binary_ref() }.expect("a bitstring")
}

/// Push a flatmap or leaf pair behind its `HASH_MAP_PAIR` marker.
#[inline(always)]
fn push_map_pair(s: &mut ErtsEStack<'_, Term, 16>, pair: Term) {
    let (key, value) = Cons::try_from(pair)
        .expect("a hashmap leaf is a cons")
        .pair();
    s.push(HASH_MAP_PAIR);
    s.push(value);
    s.push(key);
}

/// Push one slot of a HAMT node: a leaf, a collision node or a subtree.
// Port of the MAP_SUBTAG loop body of make_hash2_helper,
// erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
#[inline(always)]
fn push_map_child(s: &mut ErtsEStack<'_, Term, 16>, child: Term) {
    if child.bits() & 3 == 1 {
        push_map_pair(s, child);
    } else if child.header().is_some_and(|header| header & 63 == ARITY) {
        for leaf in crate::ops::children(child) {
            push_map_pair(s, leaf);
        }
    } else {
        s.push(child);
    }
}

/// Hash `term_param`, or go on from `context`, with `max_iterations` before a trap.
// Port of erts/emulator/beam/erl_term_hashing.c:858 (make_hash2_helper), OTP-29.1.1. The simple
// cases before the estack are `hash2_immediate`. The hash, the term, the iteration count and the
// ESTACK pointers are locals; a trap copies them into the context.
#[inline(always)]
fn make_hash2_helper<const CAN_TRAP: bool>(
    term_param: Term,
    context: Option<&mut ErtsMakeHash2Context>,
    max_iterations: i64,
) -> Hash2Progress {
    let mut default = [const { std::mem::MaybeUninit::uninit() }; 16];
    let mut s = ErtsEStack::new(&mut default);
    // Port of erts/emulator/beam/erl_term_hashing.c:1004 (make_hash2_helper), OTP-29.1.1.
    s.change_allocator(ErtsAlcType::SAVED_ESTACK);
    let mut left = max_iterations;
    let mut term = term_param;
    let mut hash = 0;
    let mut hash_xor_pairs = 0;

    macro_rules! trap_location_no_red {
        ($location:expr) => {{
            if CAN_TRAP && left <= 0 {
                return hash2_save_trap_state(hash_xor_pairs, hash, term, s, $location);
            }
        }};
    }
    macro_rules! trap_location {
        ($location:expr) => {{
            if CAN_TRAP {
                left -= 1;
                trap_location_no_red!($location);
            }
        }};
    }
    // hash2_common: combine the last hash with the stack's top and leave the next term in `term`.
    macro_rules! hash2_common {
        () => {{
            loop {
                if s.is_empty() {
                    return Hash2Progress::Done {
                        hash,
                        used: max_iterations - left,
                    };
                }
                term = s.pop();
                if term == HASH_MAP_TAIL {
                    hash = s.pop().word() as u32;
                    combine(&mut hash, hash_xor_pairs, 0, H.wrapping_mul(19));
                    hash_xor_pairs = s.pop().word() as u32;
                    trap_location!(TrapLocation::Common);
                } else if term == HASH_MAP_PAIR {
                    hash_xor_pairs ^= hash;
                    hash = 0;
                    trap_location!(TrapLocation::Common);
                } else {
                    break;
                }
            }
        }};
    }
    // The loops of the compound cases, from their start or from a trap location. Each leaves the
    // next term in `term`, or goes to hash2_common by breaking `$common`.
    macro_rules! list {
        ($cell:expr, $sh:expr, $c:expr) => {{
            let mut cell: Cons<'_> = $cell;
            let (mut sh, mut c): (u32, u32) = ($sh, $c);
            loop {
                let (head, tail) = cell.pair();
                let byte = head.word() >> 4;
                if head.word() & 15 != 15 || byte > u64::from(u8::MAX) {
                    if c > 0 {
                        combine(&mut hash, sh, 0, H.wrapping_mul(4));
                    }
                    s.push(tail);
                    term = head;
                    break;
                }
                sh = (sh << 8).wrapping_add(byte as u32);
                if c == 3 {
                    combine(&mut hash, sh, 0, H.wrapping_mul(4));
                    c = 0;
                    sh = 0;
                } else {
                    c += 1;
                }
                term = tail;
                let Ok(next) = Cons::try_from(tail) else {
                    if c > 0 {
                        combine(&mut hash, sh, 0, H.wrapping_mul(4));
                    }
                    break;
                };
                cell = next;
                trap_location!(TrapLocation::List { ptr: term, sh, c });
            }
        }};
    }
    macro_rules! elements {
        ($words:expr, $i:expr, $location:ident :: $field:ident) => {{
            let words: &[u64] = $words;
            let mut i: usize = $i;
            while i > 1 {
                i -= 1;
                s.push(Term(words[i]));
                trap_location!(TrapLocation::$location { $field: i });
            }
            term = Term(words[0]);
        }};
    }
    macro_rules! record_fields {
        ($record:expr, $i:expr) => {{
            let record: crate::RecordRef<'_> = $record;
            let mut i: usize = $i;
            while i > 1 {
                i -= 1;
                s.push(record.value(i).unwrap());
                trap_location!(TrapLocation::Record { i });
            }
            term = record.value(0).unwrap();
        }};
    }
    macro_rules! flatmap_pairs {
        ($map:expr, $i:expr) => {{
            // SAFETY: the owning heap remains live and unmoved during the walk.
            let map = unsafe { $map.flatmap_ref() }.expect("a flatmap");
            let (keys, values) = map.arrays();
            let mut i: usize = $i.unwrap_or(keys.len());
            while i > 0 {
                i -= 1;
                s.push(HASH_MAP_PAIR);
                s.push(Term(values[i]));
                s.push(Term(keys[i]));
                trap_location!(TrapLocation::Flatmap { i });
            }
        }};
    }
    macro_rules! map_children {
        ($node:expr, $i:expr) => {{
            let node: Term = $node;
            let mut i: usize = $i;
            for child in crate::ops::children(node).skip(i) {
                push_map_child(&mut s, child);
                i += 1;
                trap_location!(TrapLocation::Map { i });
            }
        }};
    }
    macro_rules! big_digits {
        ($big:expr, $i:expr) => {{
            let big: Term = $big;
            let header = big.header().unwrap();
            let constant = H.wrapping_mul(if header & 63 == NEG_BIG { 10 } else { 11 });
            let digits = (header >> 6) as usize;
            let mut i: usize = $i;
            while i < digits {
                // SAFETY: `i` is below the digit count of the live bignum's header.
                let digit = unsafe { *big.raw_ptr().add(i + 1) };
                i += 1;
                combine(&mut hash, digit as u32, (digit >> 32) as u32, constant);
                trap_location!(TrapLocation::Big { i });
            }
        }};
    }
    macro_rules! binary_step {
        ($step:expr) => {{
            match $step {
                BinaryStep::Done {
                    hash: value,
                    left: rest,
                } => {
                    hash = value;
                    left = rest;
                }
                BinaryStep::Trap(job) => {
                    return hash2_save_trap_state(
                        hash_xor_pairs,
                        hash,
                        term,
                        s,
                        TrapLocation::Binary(job),
                    );
                }
            }
        }};
    }
    // Each arm goes on behind the trap location it names, and leaves the next term in `term`.
    if let Some(context) = context {
        s.restore(&mut context.stack);
        hash = context.hash;
        hash_xor_pairs = context.hash_xor_pairs;
        term = context.term;
        let location = std::mem::replace(&mut context.trap_location, TrapLocation::Common);
        'resumed: {
            match location {
                TrapLocation::Common3 => break 'resumed,
                TrapLocation::Common => hash2_common!(),
                TrapLocation::List { ptr, sh, c } => {
                    list!(Cons::try_from(ptr).expect("ctx.ptr is a list"), sh, c);
                }
                TrapLocation::Record { i } => {
                    record_fields!(record_of(term), i);
                }
                TrapLocation::Arityval { i } => {
                    let tuple = tuple_of(term);
                    elements!(tuple.words(), i, Arityval::i);
                }
                TrapLocation::Fun { num_free } => {
                    let crate::FunRef::Local { free_vars, .. } = fun_of(term) else {
                        unreachable!("a fun_subtag trap holds a local fun")
                    };
                    elements!(free_vars, num_free, Fun::num_free);
                }
                TrapLocation::Flatmap { i } => {
                    flatmap_pairs!(term, Some(i));
                    hash2_common!();
                }
                TrapLocation::Map { i } => {
                    map_children!(term, i);
                    hash2_common!();
                }
                TrapLocation::Big { i } => {
                    big_digits!(term, i);
                    hash2_common!();
                }
                TrapLocation::Binary(job) => {
                    binary_step!(trapping_binary(hash, term, Some(job), left));
                    hash2_common!();
                }
            }
            trap_location!(TrapLocation::Common3);
        }
    }
    'walk: loop {
        'common: {
            let word = term.word();
            match word & 3 {
                1 => {
                    list!(Cons::try_from(term).expect("a list"), 0, 0);
                    trap_location!(TrapLocation::Common3);
                    continue 'walk;
                }
                2 => match term.header().unwrap() & 63 {
                    ARITY => {
                        let tuple = tuple_of(term);
                        combine(&mut hash, tuple.len() as u32, 0, H.wrapping_mul(9));
                        if tuple.is_empty() {
                            break 'common;
                        }
                        elements!(tuple.words(), tuple.len(), Arityval::i);
                    }
                    RECORD => {
                        let record = record_of(term);
                        combine(
                            &mut hash,
                            record.len() as u32,
                            record.definition_hash(),
                            H.wrapping_mul(23),
                        );
                        if record.is_empty() {
                            break 'common;
                        }
                        let fields = record.len();
                        record_fields!(record, fields);
                    }
                    FUN => match fun_of(term) {
                        crate::FunRef::Local { entry, free_vars } => {
                            combine(
                                &mut hash,
                                free_vars.len() as u32,
                                atom_hvalue(entry.module),
                                H,
                            );
                            combine(&mut hash, entry.index, entry.old_uniq, H);
                            if free_vars.is_empty() {
                                break 'common;
                            }
                            elements!(free_vars, free_vars.len(), Fun::num_free);
                        }
                        crate::FunRef::Export { entry } => {
                            combine(&mut hash, entry.arity(), atom_hvalue(entry.module()), H);
                            combine(
                                &mut hash,
                                atom_hvalue(entry.function()),
                                0,
                                H.wrapping_mul(14),
                            );
                            break 'common;
                        }
                    },
                    POS_BIG | NEG_BIG => {
                        big_digits!(term, 0);
                        break 'common;
                    }
                    FLOAT => {
                        let mut bits = crate::raw::float_value(term).unwrap().to_bits();
                        if f64::from_bits(bits) == 0.0 {
                            bits = 0;
                        }
                        combine(
                            &mut hash,
                            (bits >> 32) as u32,
                            bits as u32,
                            H.wrapping_mul(12),
                        );
                        break 'common;
                    }
                    REF | EXTERNAL_REF | EXTERNAL_PID | EXTERNAL_PORT => {
                        match term.identity().unwrap() {
                            crate::Identity::Pid { index, .. } => {
                                combine(&mut hash, index, 0, H.wrapping_mul(5))
                            }
                            crate::Identity::Port { id, .. } => {
                                combine(&mut hash, id as u32, (id >> 32) as u32, H.wrapping_mul(6))
                            }
                            crate::Identity::Ref { ids, .. } => {
                                combine(&mut hash, ids[0], 0, H.wrapping_mul(7))
                            }
                        }
                        break 'common;
                    }
                    MAP => {
                        let header = term.header().unwrap();
                        let subtag = (header >> 6) & 3;
                        // HAMT_SUBTAG_NODE_BITMAP has no size word.
                        if subtag != 1 {
                            let size = crate::hamt::len(term);
                            combine(&mut hash, size as u32, 0, H.wrapping_mul(16));
                            if size == 0 {
                                break 'common;
                            }
                            s.push(Term(u64::from(hash_xor_pairs)));
                            s.push(Term(u64::from(hash)));
                            s.push(HASH_MAP_TAIL);
                            hash = 0;
                            hash_xor_pairs = 0;
                        }
                        if subtag == 0 {
                            flatmap_pairs!(term, None);
                        } else {
                            map_children!(term, 0);
                        }
                        break 'common;
                    }
                    BIN_REF | HEAP_BITS | SUB_BITS => {
                        let view = bitstring_of(term);
                        let bit_len = view.bit_len();
                        let size = (bit_len / 8) & 0xFFFF_FFFF;
                        let bitsize = bit_len % 8;
                        let iters_for_bin = ((size / BLOCK_HASH_BYTES_PER_ITER) as i64).max(1);
                        let con = H.wrapping_mul(13).wrapping_add(hash);
                        if size == 0 && bitsize == 0 {
                            hash = con;
                        } else if view.start_bit().is_multiple_of(8)
                            && (!CAN_TRAP || left - iters_for_bin > 0)
                        {
                            if CAN_TRAP {
                                left -= iters_for_bin;
                            }
                            let data = aligned_binary(&view, size, bitsize);
                            hash = block_hash(&data[..size], con);
                            if bitsize > 0 {
                                hash = binary_tail_byte(hash, data[size], bitsize);
                            }
                        } else if !CAN_TRAP || left - iters_for_bin > 0 {
                            if CAN_TRAP {
                                left -= iters_for_bin;
                            }
                            hash = copied_binary_hash(&view, size, bitsize, con);
                        } else {
                            binary_step!(trapping_binary(hash, term, None, left));
                        }
                        break 'common;
                    }
                    _ => panic!("unsupported boxed tag in make_hash2"),
                },
                3 => {
                    match word & 15 {
                        3 => match term.identity().unwrap() {
                            crate::Identity::Pid { index, .. } => {
                                combine(&mut hash, index, 0, H.wrapping_mul(5))
                            }
                            _ => unreachable!(),
                        },
                        7 => match term.identity().unwrap() {
                            crate::Identity::Port { id, .. } => {
                                combine(&mut hash, id as u32, (id >> 32) as u32, H.wrapping_mul(6))
                            }
                            _ => unreachable!(),
                        },
                        11 => match word & 63 {
                            11 => {
                                let value = atom_hvalue(crate::Atom((word >> 6) as u32));
                                if hash == 0 {
                                    hash = value;
                                } else {
                                    combine(&mut hash, value, 0, H.wrapping_mul(3));
                                }
                            }
                            59 => {
                                if hash == 0 {
                                    hash = 3_468_870_702;
                                } else {
                                    combine(&mut hash, 2, 0, H.wrapping_mul(2));
                                }
                            }
                            _ => panic!("unsupported immediate2 tag in make_hash2"),
                        },
                        15 => small_hash_into(&mut hash, (word as i64) >> 4),
                        _ => panic!("unsupported immediate tag in make_hash2"),
                    }
                    break 'common;
                }
                _ => panic!("unsupported primary tag in make_hash2"),
            }
            // A compound case: its first part is the next term.
            trap_location!(TrapLocation::Common3);
            continue 'walk;
        }
        hash2_common!();
        trap_location!(TrapLocation::Common3);
    }
}

/// The bit-offset binary that needs no trap: copied whole, then hashed.
// Port of the third binary branch of make_hash2_helper (ERTS_ALC_T_TMP buffer),
// erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
fn copied_binary_hash(view: &crate::BinaryRef<'_>, size: usize, bitsize: usize, con: u32) -> u32 {
    let mut scratch = vec![0; size + usize::from(bitsize != 0)];
    copy_bit_range(
        view.bytes(),
        view.start_bit(),
        &mut scratch,
        size * 8 + bitsize,
    );
    let hash = block_hash(&scratch[..size], con);
    if bitsize > 0 {
        binary_tail_byte(hash, scratch[size], bitsize)
    } else {
        hash
    }
}

/// The binary branches that trap while hashing, from their start or from a trap.
// Port of the second and fourth binary branches of make_hash2_helper,
// erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
#[inline(never)]
fn trapping_binary(hash: u32, term: Term, resumed: Option<BinaryJob>, mut left: i64) -> BinaryStep {
    let view = bitstring_of(term);
    let bit_len = view.bit_len();
    let size = (bit_len / 8) & 0xFFFF_FFFF;
    let bitsize = bit_len % 8;
    let con = H.wrapping_mul(13).wrapping_add(hash);
    if view.start_bit().is_multiple_of(8) {
        let data = aligned_binary(&view, size, bitsize);
        let (mut processed, mut state) = match &resumed {
            Some(job) => (job.processed, job.state),
            None => (0, (H, H, con)),
        };
        // After a trap the C code goes on behind the trap location, at the loop condition.
        if resumed.is_none() || size - processed >= BLOCK_HASH_BYTES_PER_ITER {
            loop {
                let max_bytes = if left <= 0 {
                    BLOCK_HASH_BYTES_PER_ITER
                } else {
                    (left as usize).saturating_mul(BLOCK_HASH_BYTES_PER_ITER)
                };
                let bytes_left = size - processed;
                let even_left = bytes_left - bytes_left % BLOCK_HASH_BYTES_PER_ITER;
                let to_process = max_bytes.min(even_left);
                block_hash_buffer(&mut state, &data[processed..processed + to_process]);
                processed += to_process;
                left -= ((to_process / BLOCK_HASH_BYTES_PER_ITER) as i64).max(1);
                if left <= 0 {
                    return BinaryStep::Trap(BinaryJob {
                        processed,
                        state,
                        copy: None,
                    });
                }
                if size - processed < BLOCK_HASH_BYTES_PER_ITER {
                    break;
                }
            }
        }
        let mut hash = block_hash_final_bytes(state, &data[processed..size], size);
        if bitsize > 0 {
            hash = binary_tail_byte(hash, data[size], bitsize);
        }
        return BinaryStep::Done { hash, left };
    }

    let nr_bytes = size + usize::from(bitsize != 0);
    let nr_bits = size * 8 + bitsize;
    let (mut processed, mut state, mut buffer, mut done) = match resumed {
        Some(job) => {
            let (buffer, done) = job.copy.expect("a bit-offset binary keeps its copy buffer");
            (job.processed, job.state, buffer, done)
        }
        None => (
            0,
            (H, H, con),
            vec![0; nr_bytes.min(BINARY_BUFFER_SIZE)],
            false,
        ),
    };
    // The last window, which leaves the tail in `buffer`, is always copied: `while (!ctx.done)`.
    while !done {
        let bytes_left = size - processed;
        let even_left = bytes_left - bytes_left % BLOCK_HASH_BYTES_PER_ITER;
        let to_process = BINARY_BUFFER_SIZE.min(even_left);
        let bits_left = nr_bits - processed * 8;
        let bits_to_copy = bits_left.min(BINARY_BUFFER_SIZE * 8);
        done = bits_left == bits_to_copy;
        copy_bit_range(
            view.bytes(),
            view.start_bit() + processed * 8,
            &mut buffer,
            bits_to_copy,
        );
        block_hash_buffer(&mut state, &buffer[..to_process]);
        processed += to_process;
        left -= ((to_process / BLOCK_HASH_BYTES_PER_ITER) as i64).max(1);
        if left <= 0 {
            return BinaryStep::Trap(BinaryJob {
                processed,
                state,
                copy: Some((buffer, done)),
            });
        }
    }
    let last_buffer_start = ((nr_bytes - 1) / BINARY_BUFFER_SIZE) * BINARY_BUFFER_SIZE;
    let buffer_offset = processed - last_buffer_start;
    let remaining = size - processed;
    let mut hash = block_hash_final_bytes(
        state,
        &buffer[buffer_offset..buffer_offset + remaining],
        size,
    );
    if bitsize > 0 {
        hash = binary_tail_byte(hash, buffer[nr_bytes - last_buffer_start - 1], bitsize);
    }
    BinaryStep::Done { hash, left }
}

#[inline(always)]
fn binary_tail_byte(mut hash: u32, byte: u8, bitsize: usize) -> u32 {
    combine(
        &mut hash,
        bitsize as u32,
        u32::from(byte >> (8 - bitsize)),
        H.wrapping_mul(15),
    );
    hash
}

/// Start `make_hash2_helper` on a term, after `hash2_immediate` did not decide it.
#[inline(always)]
pub fn trapping_make_hash2(term: Term, max_iterations: i64) -> Hash2Progress {
    make_hash2_helper::<true>(term, None, max_iterations)
}

/// Go on with the state a trap saved.
#[inline(never)]
pub fn resume_make_hash2(context: &mut ErtsMakeHash2Context, max_iterations: i64) -> Hash2Progress {
    make_hash2_helper::<true>(Term::NON_VALUE, Some(context), max_iterations)
}

/// Compute OTP's `make_hash2` for supported term kinds.
/// Port of `erts/emulator/beam/erl_term_hashing.c:858` (`make_hash2_helper`), OTP-29.1.1.
pub fn make_hash2(term: Term) -> u32 {
    if let Some(hash) = simple_hash(term) {
        return hash;
    }
    match make_hash2_helper::<false>(term, None, 0) {
        Hash2Progress::Done { hash, .. } => hash,
        Hash2Progress::Yield(_) => unreachable!("make_hash2 cannot trap"),
    }
}
/// OTP `phash2/1`, using its fixed 27-bit range.
pub fn phash2(term: Term) -> u32 {
    make_hash2(term) & ((1 << 27) - 1)
}
/// OTP `phash2/2` range reduction (range must be nonzero).
pub fn phash2_range(term: Term, range: u64) -> Option<u32> {
    if range == 0 || range > (1_u64 << 32) {
        None
    } else if range == (1_u64 << 32) {
        Some(make_hash2(term))
    } else {
        Some(make_hash2(term) % range as u32)
    }
}

const F1: u32 = 268_440_163;
const F2: u32 = 268_439_161;
const F3: u32 = 268_435_459;
const F4: u32 = 268_436_141;
const F5: u32 = 268_438_633;
const F6: u32 = 268_437_017;
const F8: u32 = 268_437_511;
const F9: u32 = 268_439_627;
const F10: u32 = 268_440_479;
const F11: u32 = 268_440_577;
const F12: u32 = 268_440_581;
const F13: u32 = 268_440_593;
const F14: u32 = 268_440_611;
const F15: u32 = 268_440_629;

#[inline]
fn step(hash: &mut u32, value: u32, factor: u32) {
    for byte in value.to_le_bytes() {
        *hash = hash.wrapping_mul(factor).wrapping_add(byte as u32);
    }
}
enum HashJob {
    Visit(Term),
    TupleEnd(usize),
    RecordEnd(usize),
    ListTail(Term),
    ListEnd,
}

/// OTP's original portable 32-bit hash (`make_hash`).
/// Port of `erts/emulator/beam/erl_term_hashing.c:165` (`make_hash`), OTP-29.1.1.
pub fn make_hash(root: Term) -> u32 {
    let mut hash = 0_u32;
    let mut jobs = vec![HashJob::Visit(root)];
    while let Some(job) = jobs.pop() {
        match job {
            HashJob::TupleEnd(n) => hash = hash.wrapping_mul(F9).wrapping_add(n as u32),
            HashJob::RecordEnd(n) => hash = hash.wrapping_mul(F15).wrapping_add(n as u32),
            HashJob::ListEnd => hash = hash.wrapping_mul(F8),
            HashJob::ListTail(tail) => {
                if tail.classify() == TermKind::List {
                    jobs.push(HashJob::Visit(tail));
                } else {
                    jobs.push(HashJob::ListEnd);
                    jobs.push(HashJob::Visit(tail));
                }
            }
            HashJob::Visit(term) => match term.classify() {
                TermKind::Nil => hash = hash.wrapping_mul(F3).wrapping_add(1),
                TermKind::Atom => {
                    let text = global_atoms().text(term.as_atom().unwrap()).unwrap();
                    hash = hash.wrapping_mul(F1).wrapping_add(atom_hash(text));
                }
                TermKind::Number => {
                    if let Some(n) = term.as_small() {
                        let magnitude = n.unsigned_abs();
                        step(&mut hash, magnitude as u32, F2);
                        if magnitude >> 32 != 0 {
                            step(&mut hash, (magnitude >> 32) as u32, F2);
                        }
                        hash = hash.wrapping_mul(if n < 0 { F4 } else { F3 });
                    } else {
                        let header = term.header().unwrap();
                        // SAFETY: numeric header identifies initialized words.
                        let p = unsafe { term.raw_ptr() };
                        if header & 63 == FLOAT {
                            // SAFETY: float payload is one word.
                            let mut bits = unsafe { *p.add(1) };
                            if f64::from_bits(bits) == 0.0 {
                                bits = 0;
                            }
                            hash = hash
                                .wrapping_mul(F6)
                                .wrapping_add((bits as u32) ^ ((bits >> 32) as u32));
                        } else if header & 63 == POS_BIG || header & 63 == NEG_BIG {
                            let count = (header >> 6) as usize;
                            for i in 0..count {
                                // SAFETY: count is the bignum digit count.
                                let digit = unsafe { *p.add(i + 1) };
                                let bytes = digit.to_le_bytes();
                                let len = if i + 1 == count && digit >> 32 == 0 {
                                    4
                                } else {
                                    8
                                };
                                for byte in &bytes[..len] {
                                    hash = hash.wrapping_mul(F2).wrapping_add(*byte as u32);
                                }
                            }
                            hash = hash.wrapping_mul(if header & 63 == NEG_BIG { F4 } else { F3 });
                        }
                    }
                }
                TermKind::Pid | TermKind::Port | TermKind::Ref => match term.identity().unwrap() {
                    crate::Identity::Pid { index, .. } => {
                        step(&mut hash, index, F5);
                        hash = hash.wrapping_mul(F6);
                    }
                    crate::Identity::Port { id, .. } => {
                        if id >> 32 != 0 {
                            step(&mut hash, (id >> 32) as u32, F11);
                        }
                        step(&mut hash, id as u32, F9);
                        hash = hash.wrapping_mul(F10);
                    }
                    crate::Identity::Ref { ids, .. } => {
                        step(&mut hash, ids[0], F9);
                        hash = hash.wrapping_mul(F10);
                    }
                },
                TermKind::Bitstring => {
                    // SAFETY: backing memory remains live throughout hashing.
                    let view = unsafe { term.binary_ref().unwrap() };
                    let whole = view.bit_len() / 8;
                    for i in 0..whole {
                        let bit = view.start_bit() + i * 8;
                        let byte = if bit % 8 == 0 {
                            view.bytes()[bit / 8]
                        } else {
                            (view.bytes()[bit / 8] << (bit % 8))
                                | (view.bytes()[bit / 8 + 1] >> (8 - bit % 8))
                        };
                        hash = hash.wrapping_mul(F1).wrapping_add(byte as u32);
                    }
                    let tail = view.bit_len() % 8;
                    if tail > 0 {
                        let mut bits = 0_u32;
                        for i in 0..tail {
                            let bit = view.start_bit() + whole * 8 + i;
                            bits = (bits << 1)
                                | (((view.bytes()[bit / 8] >> (7 - bit % 8)) & 1) as u32);
                        }
                        hash = hash
                            .wrapping_mul(F1)
                            .wrapping_add(bits)
                            .wrapping_mul(F12)
                            .wrapping_add(tail as u32);
                    }
                    hash = hash.wrapping_mul(F4).wrapping_add(whole as u32);
                }
                TermKind::Tuple => {
                    // SAFETY: tuple remains live during hashing.
                    let tuple = unsafe { term.tuple_ref().unwrap() };
                    jobs.push(HashJob::TupleEnd(tuple.len()));
                    for i in (0..tuple.len()).rev() {
                        jobs.push(HashJob::Visit(tuple.get(i).unwrap()));
                    }
                }
                TermKind::Record => {
                    // SAFETY: record remains live during hashing.
                    let view = unsafe { term.record_ref().unwrap() };
                    jobs.push(HashJob::RecordEnd(view.len() + 1));
                    for i in (0..view.len()).rev() {
                        jobs.push(HashJob::Visit(view.value(i).unwrap()));
                    }
                    // SAFETY: native record word one is its definition term.
                    jobs.push(HashJob::Visit(Term(unsafe { *term.raw_ptr().add(1) })));
                }
                TermKind::List => {
                    let mut cursor = term;
                    loop {
                        // SAFETY: list cells remain live during hashing.
                        let (head, tail) = unsafe { cursor.cons_ref().unwrap() };
                        if let Some(byte) = head.as_small().filter(|n| (0..=255).contains(n)) {
                            hash = hash.wrapping_mul(F2).wrapping_add(byte as u32);
                            if tail.classify() != TermKind::List {
                                jobs.push(HashJob::ListEnd);
                                jobs.push(HashJob::Visit(tail));
                                break;
                            }
                            cursor = tail;
                        } else {
                            jobs.push(HashJob::ListTail(tail));
                            jobs.push(HashJob::Visit(head));
                            break;
                        }
                    }
                }
                TermKind::Map => {
                    hash = hash
                        .wrapping_mul(F13)
                        .wrapping_add(F14)
                        .wrapping_add(make_hash2(term))
                }
                TermKind::Fun => {
                    // SAFETY: the fun entry remains retained by its heap.
                    match unsafe { term.fun_ref().unwrap() } {
                        crate::FunRef::Local { entry, free_vars } => {
                            hash = hash.wrapping_mul(F10).wrapping_add(free_vars.len() as u32);
                            hash = hash.wrapping_mul(F1).wrapping_add(atom_hash(
                                global_atoms().text(entry.module).unwrap(),
                            ));
                            hash = hash.wrapping_mul(F2).wrapping_add(entry.index);
                            hash = hash.wrapping_mul(F2).wrapping_add(entry.old_uniq);
                            for value in free_vars.iter().rev() {
                                jobs.push(HashJob::Visit(Term(*value)));
                            }
                        }
                        crate::FunRef::Export { entry } => {
                            hash = hash.wrapping_mul(F11).wrapping_add(entry.arity());
                            hash = hash.wrapping_mul(F1).wrapping_add(atom_hash(
                                global_atoms().text(entry.module()).unwrap(),
                            ));
                            hash = hash.wrapping_mul(F1).wrapping_add(atom_hash(
                                global_atoms().text(entry.function()).unwrap(),
                            ));
                        }
                    }
                }
                other => panic!("unsupported term kind in make_hash: {other:?}"),
            },
        }
    }
    hash
}
/// OTP `erlang:phash/2` in its one-based range, including the 2^32 case.
pub fn phash(term: Term, range: u64) -> Option<u64> {
    if range == 0 || range > (1_u64 << 32) {
        None
    } else {
        Some(1 + (make_hash(term) as u64 % range))
    }
}

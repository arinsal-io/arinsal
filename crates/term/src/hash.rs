//! Portable term hashing for `phash` and `phash2`.
// Port of erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
use crate::erl_term::{TagValDef, tag_val_def};
use crate::raw::estack::{ErtsEStack, ErtsSavedEStack};
use crate::raw::{self, Cons, WStackDefault, WordStack};
use crate::{
    ARITY, BIN_REF, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FLOAT, FUN, HEAP_BITS, Header, MAP,
    MagicBin, NEG_BIG, POS_BIG, ProcessHeap, RECORD, REF, SUB_BITS, Term, TermBuilder,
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
#[inline(always)]
fn add_tail_bytes(a: &mut u32, b: &mut u32, c: &mut u32, tail: &[u8]) {
    // Port of `switch (len)` fallthrough in `block_hash_final_bytes`,
    // erts/emulator/beam/erl_term_hashing.c:483-498, OTP-29.1.1.
    match tail.len() {
        0 => {}
        1 => {
            *a = a.wrapping_add(u32::from(tail[0]));
        }
        2 => {
            *a = a.wrapping_add(u32::from(u16::from_le_bytes([tail[0], tail[1]])));
        }
        3 => {
            *a = a.wrapping_add(
                u32::from(u16::from_le_bytes([tail[0], tail[1]])) | (u32::from(tail[2]) << 16),
            );
        }
        4 => {
            *a = a.wrapping_add(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
        }
        5 => {
            *a = a.wrapping_add(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
            *b = b.wrapping_add(u32::from(tail[4]));
        }
        6 => {
            *a = a.wrapping_add(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
            *b = b.wrapping_add(u32::from(u16::from_le_bytes([tail[4], tail[5]])));
        }
        7 => {
            *a = a.wrapping_add(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
            *b = b.wrapping_add(
                u32::from(u16::from_le_bytes([tail[4], tail[5]])) | (u32::from(tail[6]) << 16),
            );
        }
        8 => {
            *a = a.wrapping_add(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
            *b = b.wrapping_add(u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]));
        }
        9 => {
            *a = a.wrapping_add(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
            *b = b.wrapping_add(u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]));
            *c = c.wrapping_add(u32::from(tail[8]) << 8);
        }
        10 => {
            *a = a.wrapping_add(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
            *b = b.wrapping_add(u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]));
            *c = c.wrapping_add(u32::from(u16::from_le_bytes([tail[8], tail[9]])) << 8);
        }
        11 => {
            *a = a.wrapping_add(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
            *b = b.wrapping_add(u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]));
            *c = c.wrapping_add(
                (u32::from(u16::from_le_bytes([tail[8], tail[9]])) << 8)
                    | (u32::from(tail[10]) << 24),
            );
        }
        _ => {}
    }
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
    // block_hash_final_bytes adds the byte count modulo 2^32 to the mixer.
    c = c.wrapping_add(bytes.len() as u32);
    add_tail_bytes(&mut a, &mut b, &mut c, remaining);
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
    /// `buf` and `done`, used only when the binary starts inside a byte (`EMPTY` when byte-aligned).
    buf: raw::Phash2TrapBuf,
    done: bool,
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

/// `sizeof(ErtsMakeHash2Context)` on a 64-bit build.
const ERTS_HASH2_CONTEXT_SIZE: usize = 136;

// Port of erts/emulator/beam/erl_term_hashing.c:807 (make_hash2_ctx_bin_dtor), OTP-29.1.1.
impl Drop for ErtsMakeHash2Context {
    fn drop(&mut self) {
        if let TrapLocation::Binary(job) = &mut self.trap_location {
            job.buf.free_if_allocated();
        }
    }
}

// Port of erts/emulator/beam/erl_term_hashing.c:817 (hash2_save_trap_state), OTP-29.1.1.
#[cold]
#[inline(never)]
fn hash2_save_trap_state(
    p: &mut ProcessHeap,
    state_mref: Term,
    s: ErtsEStack<'_, Term, 16>,
    trap_location: TrapLocation,
    term: Term,
    hash: u32,
    hash_xor_pairs: u32,
) -> Term {
    let state = ErtsMakeHash2Context {
        trap_location,
        term,
        hash,
        hash_xor_pairs,
        stack: ErtsSavedEStack::new(),
    };
    let mref = if state_mref == Term::NON_VALUE {
        let bin = MagicBin::with_erts_payload_size_and_refn(
            state,
            ERTS_HASH2_CONTEXT_SIZE,
            arinsal_erts_process::unique::next_ref_words(),
        );
        let mref = TermBuilder::new(p).magic_ref(bin);
        mref.with_magic_payload_mut::<ErtsMakeHash2Context, _>(|context| {
            s.save(&mut context.stack);
        })
        .expect("hash2 context was just allocated");
        mref
    } else {
        state_mref
            .with_magic_payload_mut::<ErtsMakeHash2Context, _>(|context| {
                *context = state;
                s.save(&mut context.stack);
            })
            .expect("existing hash2 context");
        state_mref
    };
    p.set_gc_enabled(false);
    p.abi.fcalls = 0;
    mref
}

/// `SINT32_HASH` or `NOT_SSMALL28_HASH` of a small integer.
// Port of erts/emulator/beam/erl_term_hashing.c (IS_SSMALL28, SINT32_HASH, NOT_SSMALL28_HASH),
// OTP-29.1.1.
#[inline(always)]
fn small_hash_into(hash: &mut u32, n: i64) {
    if ((n >> 27).wrapping_add(1) as u64) < 2 {
        // IS_SSMALL28 has already bounded n to the input width of SINT32_HASH.
        let signed = n as i32;
        if signed < 0 {
            combine(hash, signed.wrapping_neg() as u32, 0, H);
        }
        combine(hash, signed as u32, 0, H);
    } else {
        let mag = n.unsigned_abs();
        combine(
            hash,
            mag as u32, // NOT_SSMALL28_HASH mixes the low and high halves separately.
            (mag >> 32) as u32,
            H.wrapping_mul(if n < 0 { 10 } else { 11 }),
        );
    }
}

#[inline(always)]
fn small_hash(n: i64) -> u32 {
    let mut hash = 0;
    small_hash_into(&mut hash, n);
    hash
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
    // OTP adds Uint full_length to Uint32 c, retaining the low 32 bits.
    c = c.wrapping_add(full_length as u32);
    add_tail_bytes(&mut a, &mut b, &mut c, remaining);
    mix(a, b, c)
}

#[cold]
#[inline(never)]
fn invalid_tag_exit(kind: &str, word: u64) -> ! {
    panic!("unsupported {kind} tag in make_hash2(0x{word:X})")
}

/// `atom_tab(atom_val(term))->slot.bucket.hvalue` as a `Uint32`.
#[inline(always)]
fn atom_hvalue(atom: crate::Atom) -> u32 {
    crate::atom::global_atom_hvalue(atom)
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

/// Hash `term_param` or resume a trapped magic context. Write the continuation only on a trap.
// Port of erts/emulator/beam/erl_term_hashing.c:858 (make_hash2_helper), OTP-29.1.1. The simple
// cases before the estack handle atoms and small integers without initializing the ESTACK.
#[inline(always)]
fn make_hash2_helper<const CAN_TRAP: bool>(
    term_param: Term,
    mut p: Option<&mut ProcessHeap>,
    trap_state: Option<&mut Term>,
) -> (u32, bool) {
    // Port of erts/emulator/beam/erl_term_hashing.c:973-996 (simple cases before estack),
    // OTP-29.1.1.
    let param_word = term_param.word();
    if param_word & 3 == 3 {
        if param_word & 15 == 15 {
            return (small_hash((param_word as i64) >> 4), false);
        }
        if param_word & 63 == 11 {
            return (atom_hvalue(term_param.as_atom().unwrap()), false);
        }
    }

    let mut default = [const { std::mem::MaybeUninit::uninit() }; 16];
    let mut s = ErtsEStack::new(&mut default);
    // Port of erts/emulator/beam/erl_term_hashing.c:1004 (make_hash2_helper), OTP-29.1.1.
    s.change_allocator(ErtsAlcType::SAVED_ESTACK);
    let max_iterations = if CAN_TRAP {
        i64::from(p.as_deref().unwrap().abi.fcalls) * HASH2_ITERATIONS_PER_RED
    } else {
        0
    };
    let mut left = max_iterations;
    let mut state_mref = Term::NON_VALUE;
    let mut resumed = false;
    let mut term = term_param;
    let mut hash = 0;
    let mut hash_xor_pairs = 0;

    macro_rules! save_trap {
        ($location:expr) => {{
            *trap_state.unwrap() = hash2_save_trap_state(
                p.unwrap(),
                state_mref,
                s,
                $location,
                term,
                hash,
                hash_xor_pairs,
            );
            return (0, resumed);
        }};
    }
    macro_rules! trap_location {
        ($location:expr) => {{
            if CAN_TRAP {
                left -= 1;
                if left <= 0 {
                    save_trap!($location);
                }
            }
        }};
    }
    // hash2_common: combine the last hash with the stack's top and leave the next term in `term`.
    macro_rules! hash2_common {
        () => {{
            loop {
                if s.is_empty() {
                    drop(s);
                    if CAN_TRAP {
                        // BUMP_REDS applies the iteration quotient to the signed int FCALLS.
                        // The iteration budget came from FCALLS multiplied by ITERATIONS_PER_RED.
                        let reds = ((max_iterations - left) / HASH2_ITERATIONS_PER_RED) as i32;
                        let fcalls = &mut p.as_deref_mut().unwrap().abi.fcalls;
                        *fcalls = (*fcalls - reds).max(0);
                    }
                    return (hash, resumed);
                }
                term = s.pop();
                if term == HASH_MAP_TAIL {
                    // HASH_MAP_TAIL restores the Uint32 hashes that were pushed as Eterms.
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
            let mut head = cell.head();
            // Port of erts/emulator/beam/erl_term.h:274 (is_byte), OTP-29.1.1.
            while head.word() & (!0xff0) == 15 {
                // is_byte has already constrained unsigned_val(head) to one byte.
                let byte = (head.word() >> 4) as u32;
                sh = (sh << 8).wrapping_add(byte);
                if c == 3 {
                    combine(&mut hash, sh, 0, H.wrapping_mul(4));
                    c = 0;
                    sh = 0;
                } else {
                    c += 1;
                }
                term = cell.tail();
                let Some(next) = Cons::list_val(term) else {
                    break;
                };
                cell = next;
                trap_location!(TrapLocation::List { ptr: term, sh, c });
                head = cell.head();
            }
            if c > 0 {
                combine(&mut hash, sh, 0, H.wrapping_mul(4));
            }
            if Cons::list_val(term).is_some() {
                s.push(cell.tail());
                term = head;
            }
        }};
    }
    macro_rules! tuple_elements {
        ($term:expr, $i:expr) => {{
            let elems = raw::hash_boxed_array($term);
            let mut i: usize = $i;
            while i > 1 {
                i -= 1;
                s.push(raw::hash_array_term(elems + (i * size_of::<u64>()) as u64));
                trap_location!(TrapLocation::Arityval { i });
            }
            term = raw::hash_array_term(elems);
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
        ($term:expr, $i:expr) => {{
            let values = raw::hash_boxed_array($term) + size_of::<u64>() as u64;
            let mut i: usize = $i;
            while i > 1 {
                i -= 1;
                s.push(raw::hash_array_term(values + (i * size_of::<u64>()) as u64));
                trap_location!(TrapLocation::Record { i });
            }
            term = raw::hash_array_term(values);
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
            let digits = Header::from_bits(header).arityval();
            let mut i: usize = $i;
            while i < digits {
                // SAFETY: `i` is below the digit count of the live bignum's header.
                let digit = unsafe { *big.raw_ptr().add(i + 1) };
                i += 1;
                // OTP mixes each 64-bit digit as two 32-bit words, low half first.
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
                BinaryStep::Trap(job) => save_trap!(TrapLocation::Binary(job)),
            }
        }};
    }
    // Each arm goes on behind the trap location it names, and leaves the next term in `term`.
    let mut resume_location = TrapLocation::Common;
    if CAN_TRAP
        && term_param
            .with_magic_payload_mut::<ErtsMakeHash2Context, _>(|context| {
                state_mref = term_param;
                s.restore(&mut context.stack);
                hash = context.hash;
                hash_xor_pairs = context.hash_xor_pairs;
                term = context.term;
                resume_location =
                    std::mem::replace(&mut context.trap_location, TrapLocation::Common);
                p.as_deref_mut().unwrap().set_gc_enabled(true);
                resumed = true;
            })
            .is_some()
    {
        'resumed: {
            match resume_location {
                TrapLocation::Common3 => break 'resumed,
                TrapLocation::Common => hash2_common!(),
                TrapLocation::List { ptr, sh, c } => {
                    list!(Cons::try_from(ptr).expect("ctx.ptr is a list"), sh, c);
                }
                TrapLocation::Record { i } => {
                    record_fields!(term, i);
                }
                TrapLocation::Arityval { i } => {
                    tuple_elements!(term, i);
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
            let tag = word & 3;
            if tag == 2 {
                let header = term.header().unwrap();
                match header & 63 {
                    ARITY => {
                        let arity = Header::from_bits(header).arityval();
                        // UINT32_HASH consumes the tuple arity, bounded by MAX_ARITYVAL (24 bits).
                        combine(&mut hash, arity as u32, 0, H.wrapping_mul(9));
                        if arity == 0 {
                            break 'common;
                        }
                        tuple_elements!(term, arity);
                    }
                    RECORD => {
                        // RECORD_INST_FIELD_COUNT and RECORD_DEF_P in
                        // erts/emulator/beam/erl_record.h, OTP-29.1.1.
                        let fields = Header::from_bits(header).arityval() - 1;
                        let definition = raw::hash_array_term(raw::hash_boxed_array(term));
                        let def_hash = raw::hash_array_term(
                            raw::hash_boxed_array(definition) + size_of::<u64>() as u64,
                        )
                        .as_small()
                        .unwrap();
                        // erl_record.c stores make_hash2's Uint32 as a small on 64-bit builds.
                        combine(
                            &mut hash,
                            u32::try_from(fields).unwrap(),
                            u32::try_from(def_hash).unwrap(),
                            H.wrapping_mul(23),
                        );
                        if fields == 0 {
                            break 'common;
                        }
                        record_fields!(term, fields);
                    }
                    FUN => match fun_of(term) {
                        crate::FunRef::Local { entry, free_vars } => {
                            combine(
                                &mut hash,
                                u32::try_from(free_vars.len()).unwrap(),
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
                            bits as u32, // The second mixer word is the low half of the float.
                            H.wrapping_mul(12),
                        );
                        break 'common;
                    }
                    REF => {
                        combine(
                            &mut hash,
                            raw::internal_ref_number(term),
                            0,
                            H.wrapping_mul(7),
                        );
                        break 'common;
                    }
                    EXTERNAL_REF => {
                        let number = raw::external_ref_number(term);
                        combine(&mut hash, number, 0, H.wrapping_mul(7));
                        break 'common;
                    }
                    EXTERNAL_PID => {
                        let number = raw::external_pid_number(term);
                        combine(&mut hash, number, 0, H.wrapping_mul(5));
                        break 'common;
                    }
                    EXTERNAL_PORT => {
                        let number = raw::external_thing_data(term);
                        combine(
                            &mut hash,
                            number as u32, // OTP mixes the low half before the high half.
                            (number >> 32) as u32,
                            H.wrapping_mul(6),
                        );
                        break 'common;
                    }
                    MAP => {
                        let header = term.header().unwrap();
                        let subtag = (header >> 6) & 3;
                        // HAMT_SUBTAG_NODE_BITMAP has no size word.
                        if subtag != 1 {
                            let size = crate::hamt::len(term);
                            // UINT32_HASH mixes the map's Uint size modulo 2^32.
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
                        enum BitstringFast {
                            Done(u32, i64),
                            Trap,
                        }
                        let res =
                            raw::with_bitstring_hash_bytes(term, move |bytes, bitoffs, bit_len| {
                                // OTP truncates the byte length for compatibility with 32-bit hashes.
                                let size = (bit_len / 8) & 0xFFFF_FFFF;
                                let bitsize = bit_len % 8;
                                let iters_for_bin =
                                    ((size / BLOCK_HASH_BYTES_PER_ITER) as i64).max(1);
                                let con = H.wrapping_mul(13).wrapping_add(hash);
                                let mut next_left = left;
                                if size == 0 && bitsize == 0 {
                                    BitstringFast::Done(con, next_left)
                                } else if bitoffs == 0
                                    && (!CAN_TRAP || next_left - iters_for_bin > 0)
                                {
                                    if CAN_TRAP {
                                        next_left -= iters_for_bin;
                                    }
                                    let mut h = block_hash(&bytes[..size], con);
                                    if bitsize > 0 {
                                        h = binary_tail_byte(h, bytes[size], bitsize);
                                    }
                                    BitstringFast::Done(h, next_left)
                                } else if !CAN_TRAP || next_left - iters_for_bin > 0 {
                                    if CAN_TRAP {
                                        next_left -= iters_for_bin;
                                    }
                                    let h = copied_binary_hash(bytes, bitoffs, size, bitsize, con);
                                    BitstringFast::Done(h, next_left)
                                } else {
                                    BitstringFast::Trap
                                }
                            });
                        match res {
                            BitstringFast::Done(h, l) => {
                                hash = h;
                                left = l;
                            }
                            BitstringFast::Trap => match trapping_binary(hash, term, None, left) {
                                BinaryStep::Done { hash: h, left: l } => {
                                    hash = h;
                                    left = l;
                                }
                                BinaryStep::Trap(job) => {
                                    save_trap!(TrapLocation::Binary(job));
                                }
                            },
                        }
                        break 'common;
                    }
                    _ => invalid_tag_exit("boxed", header),
                }
            } else if tag == 3 {
                let imm2 = word & 63;
                if imm2 == 11 {
                    let value = atom_hvalue(term.as_atom().unwrap());
                    if hash == 0 {
                        hash = value;
                    } else {
                        combine(&mut hash, value, 0, H.wrapping_mul(3));
                    }
                } else if word & 15 == 15 {
                    small_hash_into(&mut hash, (word as i64) >> 4);
                } else if imm2 == 59 {
                    if hash == 0 {
                        hash = 3_468_870_702;
                    } else {
                        combine(&mut hash, 2, 0, H.wrapping_mul(2));
                    }
                } else if word & 15 == 3 {
                    combine(&mut hash, term.as_pid().unwrap().0, 0, H.wrapping_mul(5));
                } else if word & 15 == 7 {
                    let id = term.as_port().unwrap();
                    // OTP mixes the port ID as two words, low half first.
                    combine(&mut hash, id as u32, (id >> 32) as u32, H.wrapping_mul(6));
                } else {
                    invalid_tag_exit("immediate", word);
                }
                break 'common;
            } else if let Some(cell) = Cons::list_val(term) {
                if word & 1 == 0 {
                    std::hint::cold_path();
                    invalid_tag_exit("primary", word);
                }
                list!(cell, 0, 0);
                trap_location!(TrapLocation::Common3);
                continue 'walk;
            } else {
                unreachable!("word & 3 == 2 handled above");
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
#[cold]
#[inline(never)]
fn copied_binary_hash(bytes: &[u8], bitoffs: usize, size: usize, bitsize: usize, con: u32) -> u32 {
    let mut scratch = vec![0; size + usize::from(bitsize != 0)];
    copy_bit_range(bytes, bitoffs, &mut scratch, size * 8 + bitsize);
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
                    usize::try_from(left)
                        .unwrap()
                        .saturating_mul(BLOCK_HASH_BYTES_PER_ITER)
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
                        buf: raw::Phash2TrapBuf::EMPTY,
                        done: false,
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
    let buf_len = nr_bytes.min(BINARY_BUFFER_SIZE);
    let (mut processed, mut state, mut buf, mut done) = match resumed {
        Some(job) => (job.processed, job.state, job.buf, job.done),
        None => (0, (H, H, con), raw::Phash2TrapBuf::alloc(buf_len), false),
    };
    let buffer = buf.as_mut_slice();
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
            buffer,
            bits_to_copy,
        );
        block_hash_buffer(&mut state, &buffer[..to_process]);
        processed += to_process;
        left -= ((to_process / BLOCK_HASH_BYTES_PER_ITER) as i64).max(1);
        if left <= 0 {
            return BinaryStep::Trap(BinaryJob {
                processed,
                state,
                buf,
                done,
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
    buf.free_if_allocated();
    BinaryStep::Done { hash, left }
}

#[inline(always)]
fn binary_tail_byte(mut hash: u32, byte: u8, bitsize: usize) -> u32 {
    combine(
        &mut hash,
        u32::try_from(bitsize).unwrap(),
        u32::from(byte >> (8 - bitsize)),
        H.wrapping_mul(15),
    );
    hash
}

/// Port of erts/emulator/beam/erl_term_hashing.c:1604 (`trapping_make_hash2`), OTP-29.1.1.
/// Returns `(hash, resumed_from_magic_context)`.
#[inline(always)]
pub fn trapping_make_hash2(term: Term, p: &mut ProcessHeap, trap_state: &mut Term) -> (u32, bool) {
    make_hash2_helper::<true>(term, Some(p), Some(trap_state))
}

/// Compute OTP's `make_hash2` for supported term kinds.
/// Port of `erts/emulator/beam/erl_term_hashing.c:1598` (`make_hash2`), OTP-29.1.1.
pub fn make_hash2(term: Term) -> u32 {
    make_hash2_helper::<false>(term, None, None).0
}
/// OTP `phash2/1`, using its fixed 27-bit range.
pub fn phash2(term: Term) -> u32 {
    make_hash2(term) & ((1 << 27) - 1)
}
/// OTP `phash2/2` range reduction (range must be nonzero).
pub fn phash2_range(term: Term, range: u64) -> Option<u32> {
    match u32::try_from(range) {
        Ok(0) => None,
        Ok(range) => Some(make_hash2(term) % range),
        Err(_) if range == 1_u64 << 32 => Some(make_hash2(term)),
        Err(_) => None,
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
        *hash = hash.wrapping_mul(factor).wrapping_add(u32::from(byte));
    }
}
// Port of erts/emulator/beam/erl_term_hashing.c (hash_binary_bytes), OTP-29.1.1.
fn hash_binary_bytes(term: Term, mut hash: u32) -> u32 {
    let view = bitstring_of(term);
    let bytes = &view.bytes()[view.start_bit() / 8..];
    let bytesize = view.bit_len() / 8;
    let bitoffs = view.start_bit() % 8;
    let bitsize = view.bit_len() % 8;
    if bitoffs == 0 {
        for &byte in &bytes[..bytesize] {
            hash = hash.wrapping_mul(F1).wrapping_add(u32::from(byte));
        }
        if bitsize != 0 {
            let byte = bytes[bytesize] >> (8 - bitsize);
            hash = hash
                .wrapping_mul(F1)
                .wrapping_add(u32::from(byte))
                .wrapping_mul(F12)
                .wrapping_add(u32::try_from(bitsize).unwrap());
        }
    } else {
        let mut previous = bytes[0];
        let rshift = 8 - bitoffs;
        for &next in &bytes[1..=bytesize] {
            let byte = (previous << bitoffs) | (next >> rshift);
            previous = next;
            hash = hash.wrapping_mul(F1).wrapping_add(u32::from(byte));
        }
        if bitsize != 0 {
            let mut byte = previous << bitoffs;
            // The carry contributes only if the significant tail spans two bytes.
            if bitsize > rshift {
                byte |= bytes[bytesize + 1] >> rshift;
            }
            byte >>= 8 - bitsize;
            hash = hash
                .wrapping_mul(F1)
                .wrapping_add(u32::from(byte))
                .wrapping_mul(F12)
                .wrapping_add(u32::try_from(bitsize).unwrap());
        }
    }
    // hash_binary_bytes adds the byte size to a Uint32 accumulator, modulo 2^32.
    hash.wrapping_mul(F4).wrapping_add(bytesize as u32)
}

const MAKE_HASH_TUPLE_OP: u64 = 0x12; // FIRST_VACANT_TAG_DEF
const MAKE_HASH_TERM_ARRAY_OP: u64 = MAKE_HASH_TUPLE_OP + 1;
const MAKE_HASH_CDR_PRE_OP: u64 = MAKE_HASH_TUPLE_OP + 2;
const MAKE_HASH_CDR_POST_OP: u64 = MAKE_HASH_TUPLE_OP + 3;
const MAKE_HASH_RECORD_OP: u64 = MAKE_HASH_TUPLE_OP + 4;

/// OTP's original portable 32-bit hash (`make_hash`).
/// Port of `erts/emulator/beam/erl_term_hashing.c:165` (`make_hash`), OTP-29.1.1.
pub fn make_hash(mut term: Term) -> u32 {
    use TagValDef::*;

    let mut default: WStackDefault = WStackDefault::new();
    let mut stack = WordStack::declare(&mut default);
    let mut hash = 0_u32;

    // `goto tail_recur` of the C original is `op = tag_val_def(term); continue 'dispatch`: a single loop keeps
    // `term` loop-variant, so LLVM cannot hoist every arm's field extraction ahead of the dispatch.
    let mut op = Ok(tag_val_def(term));
    'dispatch: loop {
        match op {
            Ok(Nil) => hash = hash.wrapping_mul(F3).wrapping_add(1),
            Ok(Atom) => {
                hash = hash
                    .wrapping_mul(F1)
                    .wrapping_add(atom_hvalue(term.as_atom().unwrap()));
            }
            Ok(Small) => {
                let value = term.as_small().unwrap();
                let magnitude = value.unsigned_abs();
                step(&mut hash, magnitude as u32, F2); // UINT32_HASH_STEP uses the low word.
                if magnitude >> 32 != 0 {
                    step(&mut hash, (magnitude >> 32) as u32, F2);
                }
                hash = hash.wrapping_mul(if value < 0 { F4 } else { F3 });
            }
            Ok(Bitstring) => hash = hash_binary_bytes(term, hash),
            Ok(Fun) => match fun_of(term) {
                crate::FunRef::Local { entry, free_vars } => {
                    let num_free = free_vars.len();
                    hash = hash
                        .wrapping_mul(F10)
                        .wrapping_add(u32::try_from(num_free).unwrap());
                    hash = hash
                        .wrapping_mul(F1)
                        .wrapping_add(atom_hvalue(entry.module));
                    hash = hash.wrapping_mul(F2).wrapping_add(entry.index);
                    hash = hash.wrapping_mul(F2).wrapping_add(entry.old_uniq);
                    if let Some((&first, rest)) = free_vars.split_first() {
                        if !rest.is_empty() {
                            stack.push3(
                                rest.as_ptr() as u64,
                                rest.len() as u64,
                                MAKE_HASH_TERM_ARRAY_OP,
                            );
                        }
                        term = Term(first);
                        op = Ok(tag_val_def(term));
                        continue 'dispatch;
                    }
                }
                crate::FunRef::Export { entry } => {
                    hash = hash.wrapping_mul(F11).wrapping_add(entry.arity());
                    hash = hash
                        .wrapping_mul(F1)
                        .wrapping_add(atom_hvalue(entry.module()));
                    hash = hash
                        .wrapping_mul(F1)
                        .wrapping_add(atom_hvalue(entry.function()));
                }
            },
            Ok(Pid | ExternalPid) => {
                let number = if op == Ok(Pid) {
                    term.as_pid().unwrap().0
                } else {
                    raw::external_pid_number(term)
                };
                step(&mut hash, number, F5);
                hash = hash.wrapping_mul(F6);
            }
            Ok(Port | ExternalPort) => {
                let number = if op == Ok(Port) {
                    term.as_port().unwrap()
                } else {
                    raw::external_thing_data(term)
                };
                if number >> 32 != 0 {
                    step(&mut hash, (number >> 32) as u32, F11);
                }
                step(&mut hash, number as u32, F9); // OTP hashes the low half after the high half.
                hash = hash.wrapping_mul(F10);
            }
            Ok(Ref | ExternalRef) => {
                let number = if op == Ok(Ref) {
                    raw::internal_ref_number(term)
                } else {
                    raw::external_ref_number(term)
                };
                step(&mut hash, number, F9);
                hash = hash.wrapping_mul(F10);
            }
            Ok(Float) => {
                let value = raw::float_value(term).unwrap();
                let bits = if value == 0.0 { 0 } else { value.to_bits() };
                hash = hash
                    .wrapping_mul(F6)
                    // OTP XORs the two 32-bit words of the float representation.
                    .wrapping_add((bits as u32) ^ ((bits >> 32) as u32));
            }
            Err(MAKE_HASH_CDR_PRE_OP) | Ok(List) => {
                if op == Err(MAKE_HASH_CDR_PRE_OP) {
                    term = Term(stack.pop_word());
                }
                while let Some(list) = Cons::list_val(term) {
                    let head = list.head();
                    term = list.tail();
                    if !raw::is_byte(head) {
                        stack.push2(term.bits(), MAKE_HASH_CDR_PRE_OP);
                        term = head;
                        op = Ok(tag_val_def(term));
                        continue 'dispatch;
                    }
                    hash = hash
                        .wrapping_mul(F2)
                        .wrapping_add(u32::try_from(head.bits() >> 4).unwrap());
                }
                stack.push(MAKE_HASH_CDR_POST_OP);
                op = Ok(tag_val_def(term));
                continue 'dispatch;
            }
            Err(MAKE_HASH_CDR_POST_OP) => hash = hash.wrapping_mul(F8),
            Ok(Big) => {
                raw::with_bignum_digits(term, |digits, negative| {
                    let (&last, lower) = digits.split_last().unwrap();
                    // OTP hashes each bignum digit as low and high Uint32 words.
                    for &digit in lower {
                        step(&mut hash, digit as u32, F2);
                        step(&mut hash, (digit >> 32) as u32, F2);
                    }
                    step(&mut hash, last as u32, F2);
                    if last >> 32 != 0 {
                        step(&mut hash, (last >> 32) as u32, F2);
                    }
                    hash = hash.wrapping_mul(if negative { F4 } else { F3 });
                })
                .unwrap();
            }
            Ok(Map) => {
                hash = hash
                    .wrapping_mul(F13)
                    .wrapping_add(F14)
                    .wrapping_add(make_hash2(term));
            }
            Ok(Tuple | Record) => {
                let arity = term.header().unwrap() >> 6;
                stack.push3(arity, raw::hash_boxed_array(term), arity);
                op = Err(if op == Ok(Tuple) {
                    MAKE_HASH_TUPLE_OP
                } else {
                    MAKE_HASH_RECORD_OP
                });
                continue;
            }
            Err(array @ (MAKE_HASH_TUPLE_OP | MAKE_HASH_RECORD_OP | MAKE_HASH_TERM_ARRAY_OP)) => {
                let count = stack.pop_word();
                let cursor = stack.pop_word();
                if count != 0 {
                    term = raw::hash_array_term(cursor);
                    stack.push3(cursor + size_of::<u64>() as u64, count - 1, array);
                    op = Ok(tag_val_def(term));
                    continue 'dispatch;
                }
                if array == MAKE_HASH_TUPLE_OP {
                    let arity = u32::try_from(stack.pop_word()).unwrap();
                    hash = hash.wrapping_mul(F9).wrapping_add(arity);
                } else if array == MAKE_HASH_RECORD_OP {
                    let arity = u32::try_from(stack.pop_word()).unwrap();
                    hash = hash.wrapping_mul(F15).wrapping_add(arity);
                }
            }
            other => panic!("invalid tag in make_hash: {other:?}"),
        }
        let Some(next) = stack.pop() else {
            return hash;
        };
        op = Err(next);
    }
}

/// OTP `erlang:phash/2` in its one-based range, including the 2^32 case.
pub fn phash(term: Term, range: u64) -> Option<u64> {
    if range == 0 || range > (1_u64 << 32) {
        None
    } else {
        Some(1 + (make_hash(term) as u64 % range))
    }
}

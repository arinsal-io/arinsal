//! OTP's unsalted 64-bit HAMT hash. External node and export pointers are VM-local.
//! Port of erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
use crate::raw::estack::ErtsEStack;
use crate::raw::{self, BinRef, Cons, HashMapNode, MapRef, Tuple};
use crate::{
    ARITY, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FLOAT, FUN, HEAP_BITS, Header, MAP,
    MAP_HEADER_TAG_FLATMAP_HEAD, MAP_HEADER_TAG_HAMT_HEAD_ARRAY, NEG_BIG, POS_BIG, RECORD, REF,
    SUB_BITS, Term,
};
use std::mem::MaybeUninit;

const C1: u64 = 0x87c3_7b91_1142_53d5;
const C2: u64 = 0x4cf5_ad43_2745_937f;

// Port of erts/emulator/beam/erl_term_hashing.c:1750 (ihash_mix64), OTP-29.1.1.
#[inline(always)]
fn mix64(mut h: u64) -> u64 {
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^ (h >> 33)
}
// Port of IHASH_CAR_MARKER / IHASH_CDR_MARKER in
// erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1. These tagged header words are not terms.
const IHASH_CAR_MARKER: u64 = (1 << 6) | 0x10;
const IHASH_CDR_MARKER: u64 = (2 << 6) | 0x10;
/// OTP `erts_internal_hash` for terms on this VM's heap.
/// Port of `erts/emulator/beam/erl_term_hashing.c:2301` (`erts_internal_hash`), OTP-29.1.1.
#[inline(always)]
pub fn internal_hash(term: Term) -> u64 {
    if term.bits() & 3 == 3 {
        mix64(term.bits())
    } else {
        make_internal_hash(term, 0)
    }
}
/// `erts_internal_hash` of an immediate term given by its word, as the loader computes
/// for `i_get_map_element_hash` and the JIT's `emit_internal_hash_helper` does inline.
// Port of erts/emulator/beam/erl_term_hashing.c:2301-2306 (erts_internal_hash, immediate
// fast path), OTP-29.1.1.
pub fn immediate_internal_hash(word: u64) -> u64 {
    mix64(word)
}
/// OTP internal hash with an explicit salt. OTP's ordinary internal hash uses zero.
// Port of erts/emulator/beam/erl_term_hashing.c:2292 (erts_internal_salted_hash), OTP-29.1.1.
pub fn internal_salted_hash(term: Term, salt: u64) -> u64 {
    if term.bits() & 3 == 3 {
        mix64(term.bits().wrapping_add(salt))
    } else {
        make_internal_hash(term, salt)
    }
}

// IHASH_MIX_ALPHA and IHASH_MIX_BETA over the state in the caller's locals.
macro_rules! ihash_mix_alpha {
    ($alpha:ident, $beta:ident, $ticks:ident, $value:expr) => {{
        let value: u64 = $value;
        $alpha ^= value.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        $alpha = $alpha
            .rotate_left(27)
            .wrapping_add($beta)
            .wrapping_mul(5)
            .wrapping_add(0x52dc_e729);
        $ticks += 1;
    }};
}

macro_rules! ihash_mix_beta {
    ($alpha:ident, $beta:ident, $ticks:ident, $value:expr) => {{
        let value: u64 = $value;
        $beta ^= value.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        $beta = $beta
            .rotate_left(31)
            .wrapping_add($alpha)
            .wrapping_mul(5)
            .wrapping_add(0x3849_5ab5);
        $ticks += 1;
    }};
}

/// `IHASH_FINAL_MIX` of the state.
#[inline(always)]
fn finish(mut alpha: u64, mut beta: u64, ticks: u64) -> u64 {
    alpha ^= ticks;
    beta ^= ticks;
    alpha = alpha.wrapping_add(beta);
    beta = beta.wrapping_add(alpha);
    alpha = mix64(alpha);
    beta = mix64(beta);
    alpha = alpha.wrapping_add(beta);
    beta = beta.wrapping_add(alpha);
    alpha ^ beta
}

/// Up to eight bytes as a little-endian number, combined in registers as the `switch` over the
/// tail in erts does. A copy to a zeroed word would be read back before its bytes have left
/// the store buffer.
#[inline(always)]
fn tail_word(bytes: &[u8]) -> u64 {
    let len = bytes.len();
    if let (Some(first), Some(last)) = (bytes.first_chunk(), bytes.last_chunk()) {
        let high = u64::from(u32::from_le_bytes(*last));
        u64::from(u32::from_le_bytes(*first)) | high << (8 * (len - 4))
    } else if let [first, .., last] = *bytes {
        u64::from(first)
            | u64::from(bytes[len / 2]) << (8 * (len / 2))
            | u64::from(last) << (8 * (len - 1))
    } else {
        bytes.first().map_or(0, |&byte| u64::from(byte))
    }
}

/// The hash of a compound term. A tuple of immediates, the usual key of a table, is hashed
/// here in registers; the first compound element hands the state over to the walk with a stack.
// Port of erts/emulator/beam/erl_term_hashing.c:1770 (make_internal_hash), OTP-29.1.1.
fn make_internal_hash(term: Term, salt: u64) -> u64 {
    let (mut hash_alpha, mut hash_beta, mut hash_ticks) = (salt, salt, 0);
    if term.bits() & 3 != 2 {
        return walk(hash_alpha, hash_beta, hash_ticks, term, None);
    }
    let header = Header::from_bits(raw::boxed_word(term, 0));
    if header.thing_subtag() != ARITY {
        return walk(hash_alpha, hash_beta, hash_ticks, term, None);
    }
    let tuple = Tuple::from_header(term, header);
    ihash_mix_alpha!(hash_alpha, hash_beta, hash_ticks, 6);
    ihash_mix_beta!(hash_alpha, hash_beta, hash_ticks, tuple.arity() as u64);
    for i in 0..tuple.arity() {
        let element = tuple.element(i);
        if element.bits() & 3 != 3 {
            return walk(hash_alpha, hash_beta, hash_ticks, term, Some((tuple, i)));
        }
        ihash_mix_alpha!(hash_alpha, hash_beta, hash_ticks, 1);
        ihash_mix_beta!(hash_alpha, hash_beta, hash_ticks, element.bits());
    }
    finish(hash_alpha, hash_beta, hash_ticks)
}

/// The walk of `make_internal_hash` over `term`, or over the elements of a tuple from the
/// given one on, whose header and earlier elements are in the state.
// Port of erts/emulator/beam/erl_term_hashing.c:1770 (make_internal_hash), OTP-29.1.1.
fn walk(
    mut hash_alpha: u64,
    mut hash_beta: u64,
    mut hash_ticks: u64,
    mut term: Term,
    elements: Option<(Tuple<'_>, usize)>,
) -> u64 {
    let mut default = [MaybeUninit::uninit(); 16];
    let mut stack = ErtsEStack::new(&mut default);

    macro_rules! mix_alpha {
        ($value:expr) => {
            ihash_mix_alpha!(hash_alpha, hash_beta, hash_ticks, $value)
        };
    }
    macro_rules! mix_beta {
        ($value:expr) => {
            ihash_mix_beta!(hash_alpha, hash_beta, hash_ticks, $value)
        };
    }
    // IHASH_PUSH_TERM.
    macro_rules! push_term {
        ($value:expr) => {{
            let value: Term = $value;
            if value.bits() & 3 == 3 {
                mix_alpha!(1);
                mix_beta!(value.bits());
            } else {
                mix_alpha!(2);
                stack.push(value.bits());
            }
        }};
    }

    if let Some((tuple, first)) = elements {
        for i in first..tuple.arity() - 1 {
            push_term!(tuple.element(i));
        }
        term = tuple.element(tuple.arity() - 1);
    }

    loop {
        let primary_tag = term.bits() & 3;
        if primary_tag == 3 {
            mix_alpha!(1);
            mix_beta!(term.bits());
        } else if primary_tag == 1 {
            let mut cell = Cons::list_val(term).expect("list term");
            let mut value = 0_u64;
            let mut bytes = 0_u64;
            let non_byte = loop {
                let head = cell.head();
                if raw::is_byte(head) {
                    value = (value << 8) | (head.bits() >> 4);
                    bytes += 1;
                    if bytes == 4 {
                        mix_alpha!((value << 32) | (5 | (bytes << 8)));
                        value = 0;
                        bytes = 0;
                    }
                    term = cell.tail();
                    let Some(next) = Cons::list_val(term) else {
                        break None;
                    };
                    cell = next;
                } else {
                    break Some(head);
                }
            };
            if bytes > 0 {
                mix_alpha!((value << 32) | (5 | (bytes << 8)));
            }
            if let Some(head) = non_byte {
                let tail = cell.tail();
                if head.bits() & 3 == 3 {
                    mix_alpha!(1 | (3 << 32));
                    mix_beta!(head.bits());
                    if tail.bits() & 2 != 0 {
                        mix_alpha!(4);
                    }
                    term = tail;
                } else {
                    stack.push(tail.bits());
                    if tail.bits() & 2 != 0 {
                        stack.push(IHASH_CDR_MARKER);
                    }
                    mix_alpha!(3);
                    term = head;
                }
            }
            continue;
        } else if primary_tag == 2 {
            let header = Header::from_bits(raw::boxed_word(term, 0));
            match header.thing_subtag() {
                ARITY => {
                    let tuple = Tuple::from_header(term, header);
                    mix_alpha!(6);
                    mix_beta!(tuple.arity() as u64);
                    if tuple.arity() != 0 {
                        for i in 0..tuple.arity() - 1 {
                            push_term!(tuple.element(i));
                        }
                        term = tuple.element(tuple.arity() - 1);
                        continue;
                    }
                }
                RECORD => {
                    let record = crate::record::record_from_header(term, header.bits());
                    mix_alpha!(7);
                    mix_beta!((record.len() + 1) as u64);
                    push_term!(Term::small(record.definition_hash() as i64).unwrap());
                    if !record.is_empty() {
                        for i in 0..record.len() - 1 {
                            push_term!(record.value(i).unwrap());
                        }
                        term = record.value(record.len() - 1).unwrap();
                        continue;
                    }
                }
                MAP if header.map_kind() == MAP_HEADER_TAG_FLATMAP_HEAD => {
                    let map = MapRef::from_flatmap(term);
                    mix_alpha!(8);
                    mix_beta!(map.len() as u64);
                    if !map.is_empty() {
                        let mut entries = map.iter();
                        for _ in 0..map.len() - 1 {
                            let (key, value) = entries.next().unwrap();
                            push_term!(value);
                            push_term!(key);
                        }
                        let (key, value) = entries.next().unwrap();
                        push_term!(value);
                        term = key;
                        continue;
                    }
                }
                MAP => 'map: {
                    // Port of the map branch in make_internal_hash,
                    // erts/emulator/beam/erl_term_hashing.c:1899-1979, OTP-29.1.1.
                    let node = HashMapNode::from_header(term, header);
                    if let Some(size) = node.map_size() {
                        mix_alpha!(if header.map_kind() == MAP_HEADER_TAG_HAMT_HEAD_ARRAY {
                            9
                        } else {
                            10
                        });
                        mix_beta!(size as u64);
                        if size == 0 {
                            break 'map;
                        }
                    } else {
                        mix_alpha!(11);
                    }
                    for child in node.children() {
                        if let Some(leaf) = HashMapNode::leaf(child) {
                            let (key, value) = leaf.pair();
                            push_term!(value);
                            push_term!(key);
                        } else {
                            stack.push(child.bits());
                        }
                    }
                }
                FUN => match crate::fun::fun_from_header(term, header.bits()) {
                    crate::FunRef::Local { entry, free_vars } => {
                        mix_alpha!(13 | ((free_vars.len() as u64) << 32));
                        mix_beta!(entry.index as u64 | ((entry.old_uniq as u64) << 32));
                        mix_alpha!(1);
                        mix_beta!(Term::atom(entry.module).bits());
                        if !free_vars.is_empty() {
                            for value in &free_vars[..free_vars.len() - 1] {
                                push_term!(Term(*value));
                            }
                            term = Term(free_vars[free_vars.len() - 1]);
                            continue;
                        }
                    }
                    crate::FunRef::Export { entry } => {
                        mix_alpha!(14);
                        mix_beta!(std::ptr::from_ref(entry) as u64);
                    }
                },
                HEAP_BITS | SUB_BITS => {
                    let view = BinRef::from_header(term, header.bits());
                    mix_alpha!(12);
                    let bit_len = view.bit_len();
                    mix_beta!(bit_len as u64);
                    if bit_len > 0 {
                        let (bytes, bitoffs) = view.byte_window();
                        let aligned;
                        let bytes = if bitoffs == 0 {
                            bytes
                        } else {
                            aligned = raw::AlignedBinaryBytes::copy_from(bytes, bitoffs, bit_len);
                            aligned.as_slice()
                        };

                        let (pairs, rest) = bytes[..bit_len / 8].as_chunks::<16>();
                        for pair in pairs {
                            let (low, high) = pair.split_at(8);
                            mix_alpha!(u64::from_le_bytes(low.try_into().unwrap()));
                            mix_beta!(u64::from_le_bytes(high.try_into().unwrap()));
                        }
                        let low_size = rest.len().min(8);
                        let (low, high) = rest.split_at(low_size);
                        if !high.is_empty() {
                            hash_beta ^= tail_word(high)
                                .wrapping_mul(C2)
                                .rotate_left(33)
                                .wrapping_mul(C1);
                        }
                        if !low.is_empty() {
                            hash_alpha ^= tail_word(low)
                                .wrapping_mul(C1)
                                .rotate_left(31)
                                .wrapping_mul(C2);
                        }
                        let tail = bit_len % 8;
                        if tail > 0 {
                            mix_alpha!((bytes[bit_len / 8] >> (8 - tail)) as u64);
                        }
                    }
                }
                FLOAT => {
                    mix_alpha!(21);
                    mix_beta!(raw::boxed_word(term, 1));
                }
                POS_BIG | NEG_BIG => {
                    let big = raw::bignum_from_header(term, header);
                    let digits = big.digits();
                    mix_alpha!(
                        (if big.is_negative() { 15 } else { 16 }) | ((digits.len() as u64) << 32)
                    );
                    let chunks = digits.as_chunks::<2>();
                    for &[low, high] in chunks.0 {
                        mix_alpha!(low);
                        mix_beta!(high);
                    }
                    if let [digit] = chunks.1 {
                        mix_beta!(*digit);
                    }
                }
                REF => {
                    let [first, second, third] =
                        term.internal_ref_numbers_from_header(header.bits());
                    mix_alpha!(17 | (u64::from(first) << 32));
                    mix_beta!(u64::from(second) | (u64::from(third) << 32));
                    if header.bits() == crate::PID_REF_THING_HEADER {
                        mix_alpha!(raw::boxed_word(term, 3));
                    }
                }
                EXTERNAL_REF => {
                    let (node, ids, len) = raw::external_ref_from_header(term);
                    mix_alpha!(18 | ((len as u64) << 32));
                    for pair in ids[..len].chunks(2) {
                        mix_beta!(
                            u64::from(pair[0])
                                | (u64::from(pair.get(1).copied().unwrap_or(0)) << 32)
                        );
                    }
                    mix_alpha!(node as u64);
                }
                EXTERNAL_PID | EXTERNAL_PORT => {
                    mix_alpha!(if header.thing_subtag() == EXTERNAL_PID {
                        19
                    } else {
                        20
                    });
                    mix_beta!(raw::boxed_word(term, 1));
                    mix_alpha!(raw::external_thing_data(term));
                }
                other => panic!("unsupported term header in internal_hash: {other:#x}"),
            }
        } else {
            unreachable!("invalid primary tag in make_internal_hash");
        }

        // pop_next: only saved words can carry the CAR or CDR marker.
        if stack.is_empty() {
            drop(stack);
            return finish(hash_alpha, hash_beta, hash_ticks);
        }
        term = Term(match stack.pop() {
            IHASH_CAR_MARKER => {
                mix_beta!(3);
                stack.pop()
            }
            IHASH_CDR_MARKER => {
                mix_beta!(4);
                stack.pop()
            }
            word => word,
        });
    }
}

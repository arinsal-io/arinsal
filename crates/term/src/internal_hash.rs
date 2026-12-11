//! OTP's unsalted 64-bit HAMT hash. External node and export pointers are VM-local.
//! Port of erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
use crate::raw::{self, BinRef, Cons, HashMapNode, MapRef, Tuple};
use crate::stack::WStack;
use crate::{
    ARITY, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FLOAT, FUN, HEAP_BITS, Header, MAP,
    MAP_HEADER_TAG_FLATMAP_HEAD, MAP_HEADER_TAG_HAMT_HEAD_ARRAY, NEG_BIG, POS_BIG, RECORD, REF,
    SUB_BITS, Term,
};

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
struct State {
    alpha: u64,
    beta: u64,
    ticks: u64,
}
impl State {
    #[inline]
    fn alpha(&mut self, value: u64) {
        let x = value.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        self.alpha ^= x;
        self.alpha = self
            .alpha
            .rotate_left(27)
            .wrapping_add(self.beta)
            .wrapping_mul(5)
            .wrapping_add(0x52dc_e729);
        self.ticks += 1;
    }
    #[inline]
    fn beta(&mut self, value: u64) {
        let x = value.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        self.beta ^= x;
        self.beta = self
            .beta
            .rotate_left(31)
            .wrapping_add(self.alpha)
            .wrapping_mul(5)
            .wrapping_add(0x3849_5ab5);
        self.ticks += 1;
    }
    // Port of IHASH_PUSH_TERM in erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
    #[inline(always)]
    fn push_term(&mut self, term: Term, stack: &mut WStack<u64, 16>) {
        if term.bits() & 3 == 3 {
            self.alpha(1);
            self.beta(term.bits());
        } else {
            self.alpha(2);
            stack.push(term.bits());
        }
    }
    fn finish(mut self) -> u64 {
        self.alpha ^= self.ticks;
        self.beta ^= self.ticks;
        self.alpha = self.alpha.wrapping_add(self.beta);
        self.beta = self.beta.wrapping_add(self.alpha);
        self.alpha = mix64(self.alpha);
        self.beta = mix64(self.beta);
        self.alpha = self.alpha.wrapping_add(self.beta);
        self.beta = self.beta.wrapping_add(self.alpha);
        self.alpha ^ self.beta
    }
}
// Port of IHASH_CAR_MARKER / IHASH_CDR_MARKER in
// erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1. These tagged header words are not terms.
const IHASH_CAR_MARKER: u64 = (1 << 6) | 0x10;
const IHASH_CDR_MARKER: u64 = (2 << 6) | 0x10;
/// OTP `erts_internal_hash` for terms on this VM's heap.
/// Port of `erts/emulator/beam/erl_term_hashing.c:1770` (`make_internal_hash`), OTP-29.1.1.
#[inline(always)]
pub fn internal_hash(term: Term) -> u64 {
    if term.bits() & 3 == 3 {
        mix64(term.bits())
    } else {
        internal_salted_hash(term, 0)
    }
}
/// `erts_internal_hash` of an immediate term given by its word, as the loader computes
/// for `i_get_map_element_hash` and the JIT's `emit_internal_hash_helper` does inline.
// Port of erts/emulator/beam/erl_term_hashing.c:1770-1776 (make_internal_hash, immediate
// fast path), OTP-29.1.1.
pub fn immediate_internal_hash(word: u64) -> u64 {
    mix64(word)
}
/// OTP internal hash with an explicit salt. OTP's ordinary internal hash uses zero.
// Port of make_internal_hash and erts_internal_salted_hash in
// erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
pub fn internal_salted_hash(term: Term, salt: u64) -> u64 {
    if term.bits() & 3 == 3 {
        return mix64(term.bits().wrapping_add(salt));
    }
    let mut state = State {
        alpha: salt,
        beta: salt,
        ticks: 0,
    };
    let mut stack: WStack<u64, 16> = WStack::new();
    let mut term = term;

    // Port of make_internal_hash's DECLARE_ESTACK loop and pop_next label in
    // erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1. Each stack entry is one Eterm word.
    loop {
        match term.bits() {
            IHASH_CAR_MARKER => {
                state.beta(3);
                term = Term(stack.pop().expect("CAR marker has a pending term"));
                continue;
            }
            IHASH_CDR_MARKER => {
                state.beta(4);
                term = Term(stack.pop().expect("CDR marker has a pending term"));
                continue;
            }
            _ => {}
        }

        if term.bits() & 3 == 3 {
            state.alpha(1);
            state.beta(term.bits());
        } else if let Some(mut cell) = Cons::list_val(term) {
            let mut value = 0_u64;
            let mut bytes = 0_u64;
            let non_byte = loop {
                let head = cell.head();
                if raw::is_byte(head) {
                    value = (value << 8) | (head.bits() >> 4);
                    bytes += 1;
                    if bytes == 4 {
                        state.alpha((value << 32) | (5 | (bytes << 8)));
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
                state.alpha((value << 32) | (5 | (bytes << 8)));
            }
            if let Some(head) = non_byte {
                let tail = cell.tail();
                if head.bits() & 3 == 3 {
                    state.alpha(1 | (3 << 32));
                    state.beta(head.bits());
                    if tail.bits() & 2 != 0 {
                        state.alpha(4);
                    }
                    term = tail;
                } else {
                    stack.push(tail.bits());
                    if tail.bits() & 2 != 0 {
                        stack.push(IHASH_CDR_MARKER);
                    }
                    state.alpha(3);
                    term = head;
                }
            }
            continue;
        } else {
            let header = Header::from_bits(raw::boxed_header(term).expect("boxed term"));
            match header.thing_subtag() {
                ARITY => {
                    let tuple = Tuple::from_header(term, header);
                    state.alpha(6);
                    state.beta(tuple.arity() as u64);
                    if tuple.arity() != 0 {
                        for i in 0..tuple.arity() - 1 {
                            state.push_term(tuple.element(i), &mut stack);
                        }
                        term = tuple.element(tuple.arity() - 1);
                        continue;
                    }
                }
                RECORD => {
                    let record = crate::record::record_from_header(term, header.bits());
                    state.alpha(7);
                    state.beta((record.len() + 1) as u64);
                    state.push_term(
                        Term::small(record.definition_hash() as i64).unwrap(),
                        &mut stack,
                    );
                    if !record.is_empty() {
                        for i in 0..record.len() - 1 {
                            state.push_term(record.value(i).unwrap(), &mut stack);
                        }
                        term = record.value(record.len() - 1).unwrap();
                        continue;
                    }
                }
                MAP if header.map_kind() == MAP_HEADER_TAG_FLATMAP_HEAD => {
                    let map = MapRef::from_flatmap(term);
                    state.alpha(8);
                    state.beta(map.len() as u64);
                    if !map.is_empty() {
                        let mut entries = map.iter();
                        for _ in 0..map.len() - 1 {
                            let (key, value) = entries.next().unwrap();
                            state.push_term(value, &mut stack);
                            state.push_term(key, &mut stack);
                        }
                        let (key, value) = entries.next().unwrap();
                        state.push_term(value, &mut stack);
                        term = key;
                        continue;
                    }
                }
                MAP => 'map: {
                    // Port of the map branch in make_internal_hash,
                    // erts/emulator/beam/erl_term_hashing.c:1899-1979, OTP-29.1.1.
                    let node = HashMapNode::from_header(term, header);
                    if let Some(size) = node.map_size() {
                        state.alpha(if header.map_kind() == MAP_HEADER_TAG_HAMT_HEAD_ARRAY {
                            9
                        } else {
                            10
                        });
                        state.beta(size as u64);
                        if size == 0 {
                            break 'map;
                        }
                    } else {
                        state.alpha(11);
                    }
                    for child in node.children() {
                        if let Some(leaf) = HashMapNode::leaf(child) {
                            let (key, value) = leaf.pair();
                            state.push_term(value, &mut stack);
                            state.push_term(key, &mut stack);
                        } else {
                            stack.push(child.bits());
                        }
                    }
                }
                FUN => match crate::fun::fun_from_header(term, header.bits()) {
                    crate::FunRef::Local { entry, free_vars } => {
                        state.alpha(13 | ((free_vars.len() as u64) << 32));
                        state.beta(entry.index as u64 | ((entry.old_uniq as u64) << 32));
                        state.alpha(1);
                        state.beta(Term::atom(entry.module).bits());
                        if !free_vars.is_empty() {
                            for value in &free_vars[..free_vars.len() - 1] {
                                state.push_term(Term(*value), &mut stack);
                            }
                            term = Term(free_vars[free_vars.len() - 1]);
                            continue;
                        }
                    }
                    crate::FunRef::Export { entry } => {
                        state.alpha(14);
                        state.beta(std::ptr::from_ref(entry) as u64);
                    }
                },
                HEAP_BITS | SUB_BITS => {
                    let view = BinRef::from_header(term, header.bits());
                    state.alpha(12);
                    state.beta(view.bit_len() as u64);
                    if view.bit_len() > 0 {
                        let (bytes, bitoffs) = view.byte_window();
                        let mut mix = |bytes: &[u8]| {
                            let whole = view.bit_len() / 8;
                            let mut offset = 0;
                            while offset + 16 <= whole {
                                state.alpha(u64::from_le_bytes(
                                    bytes[offset..offset + 8].try_into().unwrap(),
                                ));
                                state.beta(u64::from_le_bytes(
                                    bytes[offset + 8..offset + 16].try_into().unwrap(),
                                ));
                                offset += 16;
                            }
                            let remaining = whole - offset;
                            if remaining > 8 {
                                let mut data = [0; 8];
                                data[..remaining - 8]
                                    .copy_from_slice(&bytes[offset + 8..offset + remaining]);
                                state.beta ^= u64::from_le_bytes(data)
                                    .wrapping_mul(C2)
                                    .rotate_left(33)
                                    .wrapping_mul(C1);
                            }
                            if remaining > 0 {
                                let mut data = [0; 8];
                                data[..remaining.min(8)]
                                    .copy_from_slice(&bytes[offset..offset + remaining.min(8)]);
                                state.alpha ^= u64::from_le_bytes(data)
                                    .wrapping_mul(C1)
                                    .rotate_left(31)
                                    .wrapping_mul(C2);
                            }
                            let tail = view.bit_len() % 8;
                            if tail > 0 {
                                state.alpha((bytes[whole] >> (8 - tail)) as u64);
                            }
                        };
                        if bitoffs == 0 {
                            mix(bytes);
                        } else {
                            raw::with_unaligned_binary_bytes(bytes, bitoffs, view.bit_len(), mix);
                        }
                    }
                }
                FLOAT => {
                    state.alpha(21);
                    state.beta(raw::boxed_word(term, 1));
                }
                POS_BIG | NEG_BIG => {
                    let big = raw::bignum_from_header(term, header);
                    let digits = big.digits();
                    state.alpha(
                        (if big.is_negative() { 15 } else { 16 }) | ((digits.len() as u64) << 32),
                    );
                    let chunks = digits.as_chunks::<2>();
                    for &[low, high] in chunks.0 {
                        state.alpha(low);
                        state.beta(high);
                    }
                    if let [digit] = chunks.1 {
                        state.beta(*digit);
                    }
                }
                REF => {
                    let [first, second, third] =
                        term.internal_ref_numbers_from_header(header.bits());
                    state.alpha(17 | (u64::from(first) << 32));
                    state.beta(u64::from(second) | (u64::from(third) << 32));
                    if header.bits() == crate::PID_REF_THING_HEADER {
                        state.alpha(raw::boxed_word(term, 3));
                    }
                }
                EXTERNAL_REF => {
                    let (node, ids, len) = raw::external_ref_from_header(term);
                    state.alpha(18 | ((len as u64) << 32));
                    for pair in ids[..len].chunks(2) {
                        state.beta(
                            u64::from(pair[0])
                                | (u64::from(pair.get(1).copied().unwrap_or(0)) << 32),
                        );
                    }
                    state.alpha(node as u64);
                }
                EXTERNAL_PID | EXTERNAL_PORT => {
                    state.alpha(if header.thing_subtag() == EXTERNAL_PID {
                        19
                    } else {
                        20
                    });
                    state.beta(raw::boxed_word(term, 1));
                    state.alpha(raw::external_thing_data(term));
                }
                other => panic!("unsupported term header in internal_hash: {other:#x}"),
            }
        }

        match stack.pop() {
            Some(word) => term = Term(word),
            None => return state.finish(),
        }
    }
}

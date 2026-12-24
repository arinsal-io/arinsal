//! OTP's unsalted 64-bit HAMT hash. External node and export pointers are VM-local.
//! Port of erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
use crate::raw::estack::ErtsEStack;
use crate::raw::{self, BinRef, Cons, HashMapNode, MapRef, Tuple};
use crate::{
    ARITY, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FLOAT, FUN, HEAP_BITS, Header, MAP,
    MAP_HEADER_TAG_FLATMAP_HEAD, MAP_HEADER_TAG_HAMT_HEAD_ARRAY, NEG_BIG, POS_BIG, RECORD, REF,
    SUB_BITS, Term,
};
use arrayvec::ArrayVec;
use std::mem::MaybeUninit;

const C1: u64 = 0x87c3_7b91_1142_53d5;
const C2: u64 = 0x4cf5_ad43_2745_937f;
/// `5 * FIFTH == 1`: a constant that IHASH_MIX_ALPHA and IHASH_MIX_BETA add after the
/// multiplication by five is added before it.
const FIFTH: u64 = 0xcccc_cccc_cccc_cccd;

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

/// The state of `make_internal_hash`: `IHASH_ALPHA_INIT`, `IHASH_BETA_INIT`, `IHASH_TICKS_INIT`.
#[derive(Clone, Copy)]
struct State {
    alpha: u64,
    beta: u64,
    ticks: u64,
}

impl State {
    /// `IHASH_MIX_ALPHA`.
    #[inline(always)]
    fn alpha(&mut self, value: u64) {
        self.alpha ^= value.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        const ADD: u64 = 0x52dc_e729_u64.wrapping_mul(FIFTH);
        self.alpha = raw::ihash_mix_end(self.alpha.rotate_left(27).wrapping_add(ADD), self.beta);
        self.ticks += 1;
    }

    /// `IHASH_MIX_BETA`.
    #[inline(always)]
    fn beta(&mut self, value: u64) {
        self.beta ^= value.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        const ADD: u64 = 0x3849_5ab5_u64.wrapping_mul(FIFTH);
        self.beta = raw::ihash_mix_end(self.beta.rotate_left(31).wrapping_add(ADD), self.alpha);
        self.ticks += 1;
    }

    /// `IHASH_FINAL_MIX`.
    #[inline(always)]
    fn finish(self) -> u64 {
        let alpha = self.alpha ^ self.ticks;
        let beta = self.beta ^ self.ticks;
        let alpha = alpha.wrapping_add(beta);
        let beta = beta.wrapping_add(alpha);
        let alpha = mix64(alpha);
        let beta = mix64(beta);
        let alpha = alpha.wrapping_add(beta);
        let beta = beta.wrapping_add(alpha);
        alpha ^ beta
    }

    /// `IHASH_PUSH_TERM` of an immediate, and an immediate at the head of the loop.
    #[inline(always)]
    fn immediate(&mut self, term: Term) {
        self.alpha(1);
        self.beta(term.bits());
    }

    /// The external reference branch of `make_internal_hash`.
    #[inline(always)]
    fn external_ref(&mut self, term: Term) {
        let (node, ids, len) = raw::external_ref_from_header(term);
        self.alpha(18 | ((len as u64) << 32));
        for pair in ids[..len].chunks(2) {
            self.beta(u64::from(pair[0]) | (u64::from(pair.get(1).copied().unwrap_or(0)) << 32));
        }
        self.alpha(node as u64);
    }

    /// The external pid and external port branches of `make_internal_hash`.
    #[inline(always)]
    fn external_pid_port(&mut self, term: Term, header: Header) {
        self.alpha(if header.thing_subtag() == EXTERNAL_PID {
            19
        } else {
            20
        });
        self.beta(raw::boxed_word(term, 1));
        self.alpha(raw::external_thing_data(term));
    }

    /// The bignum branch of `make_internal_hash`.
    #[inline(always)]
    fn big(&mut self, term: Term, header: Header) {
        let big = raw::bignum_from_header(term, header);
        let digits = big.digits();
        self.alpha((if big.is_negative() { 15 } else { 16 }) | ((digits.len() as u64) << 32));
        let chunks = digits.as_chunks::<2>();
        for &[low, high] in chunks.0 {
            self.alpha(low);
            self.beta(high);
        }
        if let [digit] = chunks.1 {
            self.beta(*digit);
        }
    }

    /// The internal reference branch of `make_internal_hash`.
    #[inline(always)]
    fn reference(&mut self, term: Term, header: u64) {
        let [first, second, third] = term.internal_ref_numbers_from_header(header);
        self.alpha(17 | (u64::from(first) << 32));
        self.beta(u64::from(second) | (u64::from(third) << 32));
        if header == crate::PID_REF_THING_HEADER {
            self.alpha(raw::boxed_word(term, 3));
        }
    }

    /// The bitstring branch of `make_internal_hash`.
    #[inline(always)]
    fn bits(&mut self, term: Term, header: u64) {
        let view = BinRef::from_header(term, header);
        let bit_len = view.bit_len();
        self.alpha(12);
        self.beta(bit_len as u64);
        if header & 63 == HEAP_BITS && bit_len.is_multiple_of(8) {
            // The bytes of a heap bitstring fill whole words, so the last one is cut to size.
            let word = |i: usize| raw::boxed_word(term, i + 2);
            let cut =
                |word: u64| word << (bit_len.wrapping_neg() & 63) >> (bit_len.wrapping_neg() & 63);
            let words = bit_len.div_ceil(64);
            let mut i = 0;
            while 128 * (i / 2 + 1) <= bit_len {
                self.alpha(word(i));
                self.beta(word(i + 1));
                i += 2;
            }
            if i + 1 < words {
                self.last_words(word(i), cut(word(i + 1)));
            } else if i < words {
                self.last_words(cut(word(i)), 0);
            }
        } else if bit_len > 0 {
            *self = self.byte_window(view);
        }
    }

    /// The bytes after the last block of 16.
    #[inline(always)]
    fn last_words(&mut self, low: u64, high: u64) {
        self.alpha ^= low.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        self.beta ^= high.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
    }

    /// The bytes and tail bits of any bitstring.
    #[inline(never)]
    fn byte_window(mut self, view: BinRef<'_>) -> Self {
        let bit_len = view.bit_len();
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
            self.alpha(u64::from_le_bytes(low.try_into().unwrap()));
            self.beta(u64::from_le_bytes(high.try_into().unwrap()));
        }
        let (low, high) = rest.split_at(rest.len().min(8));
        self.last_words(tail_word(low), tail_word(high));
        let tail = bit_len % 8;
        if tail > 0 {
            self.alpha((bytes[bit_len / 8] >> (8 - tail)) as u64);
        }
        self
    }
}

/// How many terms can wait in the array of [`compound`].
const WAITING: usize = 64;

/// The hash of a compound term.
// Port of erts/emulator/beam/erl_term_hashing.c:1770 (make_internal_hash), OTP-29.1.1.
#[inline(always)]
fn make_internal_hash(term: Term, salt: u64) -> u64 {
    match raw::boxed_header(term) {
        Some(header) if header & 63 == ARITY => tuple(term, header, salt),
        _ => compound(salt, salt, 0, term, 0),
    }
}

/// The hash of a tuple. One of immediates, the usual key of a table, has nothing that waits: it is
/// hashed here, and its first other element hands the state over to [`compound`].
// Port of erts/emulator/beam/erl_term_hashing.c:1770 (make_internal_hash), OTP-29.1.1.
#[inline(never)]
fn tuple(term: Term, header: u64, salt: u64) -> u64 {
    let arity = Header::from_bits(header).arityval();
    if arity > WAITING {
        return compound(salt, salt, 0, term, 0);
    }
    let mut state = State {
        alpha: salt,
        beta: salt,
        ticks: 0,
    };
    state.alpha(6);
    state.beta(arity as u64);
    let mut i = 0;
    while i < arity {
        i += 1;
        let element = Term(raw::boxed_word(term, i));
        if element.bits() & 3 != 3 {
            return compound(state.alpha, state.beta, state.ticks, term, i);
        }
        state.immediate(element);
    }
    state.finish()
}

/// The hash of `term`, or of the elements of the tuple `term` from `first` on, whose header and
/// earlier elements are in the state. The state stays in registers, and the terms that wait lie in
/// an array that does not grow, so that neither the state nor the end of the stack passes through
/// memory between two steps. The walk with an ESTACK takes over when the array is too short, and
/// at the kinds of terms that are rarely keys.
// Port of erts/emulator/beam/erl_term_hashing.c:1770 (make_internal_hash), OTP-29.1.1.
#[inline(never)]
fn compound(alpha: u64, beta: u64, ticks: u64, mut term: Term, first: usize) -> u64 {
    let mut state = State { alpha, beta, ticks };
    let mut waiting = ArrayVec::<u64, WAITING>::new();
    // IHASH_PUSH_TERM.
    macro_rules! push_term {
        ($word:expr) => {{
            let value = Term($word);
            if value.bits() & 3 == 3 {
                state.immediate(value);
            } else {
                state.alpha(2);
                waiting.push(value.bits());
            }
        }};
    }
    if first != 0 {
        let arity = Header::from_bits(raw::boxed_word(term, 0)).arityval();
        for i in first..arity {
            push_term!(raw::boxed_word(term, i));
        }
        term = Term(raw::boxed_word(term, arity));
    }
    loop {
        match term.bits() & 3 {
            3 => state.immediate(term),
            2 => {
                let header = raw::boxed_word(term, 0);
                if matches!(header & 63, HEAP_BITS | SUB_BITS) {
                    state.bits(term, header);
                } else if header & 63 == ARITY {
                    let arity = Header::from_bits(header).arityval();
                    if arity > waiting.remaining_capacity() {
                        return walk(state.alpha, state.beta, state.ticks, &waiting, term);
                    }
                    state.alpha(6);
                    state.beta(arity as u64);
                    if arity != 0 {
                        for i in 1..arity {
                            push_term!(raw::boxed_word(term, i));
                        }
                        term = Term(raw::boxed_word(term, arity));
                        continue;
                    }
                } else if header == crate::MAP_HEADER_FLATMAP {
                    let (keys, values) = MapRef::from_flatmap(term).arrays();
                    if 2 * keys.len() > waiting.remaining_capacity() {
                        return walk(state.alpha, state.beta, state.ticks, &waiting, term);
                    }
                    state.alpha(8);
                    state.beta(keys.len() as u64);
                    if let (Some((&last_key, keys)), Some((&last_value, values))) =
                        (keys.split_last(), values.split_last())
                    {
                        for (&key, &value) in keys.iter().zip(values) {
                            push_term!(value);
                            push_term!(key);
                        }
                        push_term!(last_value);
                        term = Term(last_key);
                        continue;
                    }
                } else if header & 63 == REF {
                    state.reference(term, header);
                } else if header & 63 == FLOAT {
                    state.alpha(21);
                    state.beta(raw::boxed_word(term, 1));
                } else if matches!(header & 63, POS_BIG | NEG_BIG) {
                    state.big(term, Header::from_bits(header));
                } else if matches!(header & 63, EXTERNAL_PID | EXTERNAL_PORT) {
                    state.external_pid_port(term, Header::from_bits(header));
                } else if header & 63 == FUN
                    && let crate::FunRef::Export { entry } =
                        crate::fun::fun_from_header(term, header)
                {
                    state.alpha(14);
                    state.beta(std::ptr::from_ref(entry) as u64);
                } else {
                    return walk(state.alpha, state.beta, state.ticks, &waiting, term);
                }
            }
            _ => {
                let mut cell = Cons::list_val(term).expect("list term");
                let mut value = 0_u64;
                let mut bytes = 0_u64;
                let head = loop {
                    let head = cell.head();
                    if !raw::is_byte(head) {
                        break Some(head);
                    }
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
                };
                if bytes > 0 {
                    state.alpha((value << 32) | (5 | (bytes << 8)));
                }
                if let Some(head) = head {
                    let tail = cell.tail();
                    if head.bits() & 3 == 3 {
                        state.alpha(1 | (3 << 32));
                        state.beta(head.bits());
                        if tail.bits() & 2 != 0 {
                            state.alpha(4);
                        }
                        term = tail;
                    } else {
                        if waiting.remaining_capacity() < 2 {
                            return walk(
                                state.alpha,
                                state.beta,
                                state.ticks,
                                &waiting,
                                cell.term(),
                            );
                        }
                        waiting.push(tail.bits());
                        if tail.bits() & 2 != 0 {
                            waiting.push(IHASH_CDR_MARKER);
                        }
                        state.alpha(3);
                        term = head;
                    }
                }
                continue;
            }
        }
        // pop_next
        let Some(mut word) = waiting.pop() else {
            return state.finish();
        };
        if word == IHASH_CDR_MARKER {
            state.beta(4);
            word = waiting.pop().expect("tail below its marker");
        }
        term = Term(word);
    }
}

/// The rest of `make_internal_hash` with its stack: `term`, then the terms that `waiting` ends
/// with.
// Port of erts/emulator/beam/erl_term_hashing.c:1770 (make_internal_hash), OTP-29.1.1.
#[inline(never)]
fn walk(alpha: u64, beta: u64, ticks: u64, waiting: &[u64], mut term: Term) -> u64 {
    let mut state = State { alpha, beta, ticks };
    let mut default = [MaybeUninit::uninit(); 16];
    let mut stack = ErtsEStack::new(&mut default);
    for &word in waiting {
        stack.push(word);
    }

    // IHASH_PUSH_TERM.
    macro_rules! push_term {
        ($value:expr) => {{
            let value: Term = $value;
            if value.bits() & 3 == 3 {
                state.alpha(1);
                state.beta(value.bits());
            } else {
                state.alpha(2);
                stack.push(value.bits());
            }
        }};
    }

    loop {
        let primary_tag = term.bits() & 3;
        if primary_tag == 3 {
            state.alpha(1);
            state.beta(term.bits());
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
        } else if primary_tag == 2 {
            let header = Header::from_bits(raw::boxed_word(term, 0));
            match header.thing_subtag() {
                ARITY => {
                    let tuple = Tuple::from_header(term, header);
                    state.alpha(6);
                    state.beta(tuple.arity() as u64);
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
                    state.alpha(7);
                    state.beta((record.len() + 1) as u64);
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
                    state.alpha(8);
                    state.beta(map.len() as u64);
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
                            push_term!(value);
                            push_term!(key);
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
                                push_term!(Term(*value));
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
                    state.bits(term, header.bits());
                }
                FLOAT => {
                    state.alpha(21);
                    state.beta(raw::boxed_word(term, 1));
                }
                POS_BIG | NEG_BIG => state.big(term, header),
                REF => state.reference(term, header.bits()),
                EXTERNAL_REF => state.external_ref(term),
                EXTERNAL_PID | EXTERNAL_PORT => state.external_pid_port(term, header),
                other => panic!("unsupported term header in internal_hash: {other:#x}"),
            }
        } else {
            unreachable!("invalid primary tag in make_internal_hash");
        }

        // pop_next: only saved words can carry the CAR or CDR marker.
        if stack.is_empty() {
            drop(stack);
            return state.finish();
        }
        term = Term(match stack.pop() {
            IHASH_CAR_MARKER => {
                state.beta(3);
                stack.pop()
            }
            IHASH_CDR_MARKER => {
                state.beta(4);
                stack.pop()
            }
            word => word,
        });
    }
}

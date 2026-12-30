//! OTP's unsalted 64-bit HAMT hash. External node and export pointers are VM-local.
//! Port of erts/emulator/beam/erl_term_hashing.c, OTP-29.1.1.
use crate::raw::estack::{DEF_ESTACK_SIZE, ErtsEStack};
use crate::raw::{self, BinRef, Cons, HashMapNode, MapRef};
use crate::{
    ARITY, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, FLOAT, FUN, FunRef, HEAP_BITS, Header, MAP,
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
/// Waits above a tail that is not a list. The word is a header, which no term is.
// Port of erts/emulator/beam/erl_term_hashing.c (IHASH_CDR_MARKER), OTP-29.1.1.
const CDR_MARKER: u64 = 2 << 6 | REF;

/// What a part of the hash stands for, so that terms of different types with the same words differ.
// Port of erts/emulator/beam/erl_term_hashing.c (IHASH_TYPE_IMMEDIATE and following), OTP-29.1.1.
#[derive(Clone, Copy)]
enum Kind {
    Immediate = 1,
    ArrayElement,
    Car,
    Cdr,
    String,
    Tuple,
    Record,
    Flatmap,
    HashmapHeadArray,
    HashmapHeadBitmap,
    HashmapNode,
    Binary,
    LocalFun,
    ExternalFun,
    NegBignum,
    PosBignum,
    LocalRef,
    ExternalRef,
    ExternalPid,
    ExternalPort,
    Float,
}

/// OTP `erts_internal_hash` for terms on this VM's heap.
/// Port of `erts/emulator/beam/erl_term_hashing.c:2301` (`erts_internal_hash`), OTP-29.1.1.
#[inline(always)]
pub fn internal_hash(term: Term) -> u64 {
    if term.is_immed() {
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
    if term.is_immed() {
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

    /// Mixes in the kind of what follows.
    #[inline(always)]
    fn kind(&mut self, kind: Kind) {
        self.alpha(kind as u64);
    }

    /// `IHASH_MIX_ALPHA_2F32` of a kind and a 32-bit value.
    #[inline(always)]
    fn kind_with(&mut self, kind: Kind, value: u64) {
        self.alpha(kind as u64 | value << 32);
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
        self.kind(Kind::Immediate);
        self.beta(term.bits());
    }

    /// The external reference branch of `make_internal_hash`.
    ///
    /// Unlike erts, zero numbers at the end do not count. `=:=` ignores them, but erl hashes them
    /// too, so that a table or a large map does not find the one reference by the other.
    #[inline(always)]
    fn external_ref(&mut self, term: Term) {
        let (node, mut numbers) = raw::external_ref_numbers(&term);
        while let [shorter @ .., 0] = numbers {
            numbers = shorter;
        }
        self.kind_with(Kind::ExternalRef, numbers.len() as u64);
        let (pairs, last) = numbers.as_chunks::<2>();
        for &[low, high] in pairs {
            self.beta(u64::from(low) | u64::from(high) << 32);
        }
        if let [number] = last {
            self.beta(u64::from(*number));
        }
        self.alpha(node as u64);
    }

    /// The external pid and external port branches of `make_internal_hash`.
    #[inline(always)]
    fn external_pid_port(&mut self, term: Term, header: Header) {
        self.kind(if header.thing_subtag() == EXTERNAL_PID {
            Kind::ExternalPid
        } else {
            Kind::ExternalPort
        });
        self.beta(raw::boxed_word(term, 1));
        self.alpha(raw::external_thing_data(term));
    }

    /// The bignum branch of `make_internal_hash`.
    #[inline(always)]
    fn big(&mut self, term: Term, header: Header) {
        let big = raw::bignum_from_header(term, header);
        let digits = big.digits();
        let kind = if big.is_negative() {
            Kind::NegBignum
        } else {
            Kind::PosBignum
        };
        self.kind_with(kind, digits.len() as u64);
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
        self.kind_with(Kind::LocalRef, u64::from(first));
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
        self.kind(Kind::Binary);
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

    /// Up to four bytes of a list, or characters of a string.
    #[inline(always)]
    fn string(&mut self, value: u64, bytes: u64) {
        self.alpha(Kind::String as u64 | bytes << 8 | value << 32);
    }
}

/// The terms that wait while another one is hashed, last in, first out.
trait Waiting {
    /// Whether there is always room. A stack without this is also spared the kinds of terms that
    /// are rarely keys: their code would push the state out of the registers.
    const GROWS: bool;
    /// Whether `words` more can wait.
    fn has_room(&self, words: usize) -> bool;
    fn push(&mut self, word: u64);
    fn pop(&mut self) -> Option<u64>;
}

/// How many words can wait in the array of [`compound`].
const WAITING: usize = 64;

impl Waiting for ArrayVec<u64, WAITING> {
    const GROWS: bool = false;
    #[inline(always)]
    fn has_room(&self, words: usize) -> bool {
        words <= self.remaining_capacity()
    }
    #[inline(always)]
    fn push(&mut self, word: u64) {
        self.push(word);
    }
    #[inline(always)]
    fn pop(&mut self) -> Option<u64> {
        self.pop()
    }
}

impl<const N: usize> Waiting for ErtsEStack<'_, u64, N> {
    const GROWS: bool = true;
    #[inline(always)]
    fn has_room(&self, _words: usize) -> bool {
        true
    }
    #[inline(always)]
    fn push(&mut self, word: u64) {
        self.push(word);
    }
    #[inline(always)]
    fn pop(&mut self) -> Option<u64> {
        (!self.is_empty()).then(|| self.pop())
    }
}

/// An immediate is hashed at once, another term has to wait.
// Port of erts/emulator/beam/erl_term_hashing.c (IHASH_PUSH_TERM), OTP-29.1.1.
#[inline(always)]
fn push_term(state: &mut State, waiting: &mut impl Waiting, term: Term) {
    if term.is_immed() {
        state.immediate(term);
    } else {
        state.kind(Kind::ArrayElement);
        waiting.push(term.bits());
    }
}

/// Pushes all `terms` but the last, which is the next one to hash.
#[inline(always)]
fn push_terms(state: &mut State, waiting: &mut impl Waiting, terms: &[u64]) -> Option<Term> {
    let (&last, terms) = terms.split_last()?;
    for &term in terms {
        push_term(state, waiting, Term(term));
    }
    Some(Term(last))
}

#[inline(always)]
fn pop_term(state: &mut State, waiting: &mut impl Waiting) -> Option<Term> {
    let mut word = waiting.pop()?;
    if word == CDR_MARKER {
        state.beta(Kind::Cdr as u64);
        word = waiting.pop().expect("a tail below its marker");
    }
    Some(Term(word))
}

/// How [`hash_terms`] ends.
enum End {
    Hash(u64),
    /// This term, which is not in the state yet, needs a stack that grows.
    Full(State, Term),
}

/// Hashes `term` and all that waits.
// Port of erts/emulator/beam/erl_term_hashing.c:1770 (make_internal_hash), OTP-29.1.1.
#[inline(always)]
fn hash_terms<W: Waiting>(mut state: State, waiting: &mut W, mut term: Term) -> End {
    loop {
        let next = if term.is_immed() {
            state.immediate(term);
            None
        } else if let Some(mut cell) = Cons::list_val(term) {
            // Bytes are hashed four at a time.
            let mut value = 0;
            let mut bytes = 0;
            let head = loop {
                let head = cell.head();
                if !raw::is_byte(head) {
                    break Some(head);
                }
                value = value << 8 | head.bits() >> 4;
                bytes += 1;
                if bytes == 4 {
                    state.string(value, bytes);
                    value = 0;
                    bytes = 0;
                }
                match Cons::list_val(cell.tail()) {
                    Some(next) => cell = next,
                    None => break None,
                }
            };
            if bytes > 0 {
                state.string(value, bytes);
            }
            let tail = cell.tail();
            match head {
                None => Some(tail),
                Some(head) if head.is_immed() => {
                    state.kind_with(Kind::Immediate, Kind::Car as u64);
                    state.beta(head.bits());
                    if Cons::list_val(tail).is_none() {
                        state.kind(Kind::Cdr);
                    }
                    Some(tail)
                }
                Some(_) if !waiting.has_room(2) => return End::Full(state, cell.term()),
                Some(head) => {
                    waiting.push(tail.bits());
                    if Cons::list_val(tail).is_none() {
                        waiting.push(CDR_MARKER);
                    }
                    state.kind(Kind::Car);
                    Some(head)
                }
            }
        } else if let header = Header::from_bits(raw::boxed_word(term, 0))
            && matches!(header.thing_subtag(), HEAP_BITS | SUB_BITS)
        {
            // The usual part of a key comes before the jump table of the others.
            state.bits(term, header.bits());
            None
        } else {
            let header = Header::from_bits(raw::boxed_word(term, 0));
            match header.thing_subtag() {
                ARITY => {
                    let arity = header.arityval();
                    if !waiting.has_room(arity) {
                        return End::Full(state, term);
                    }
                    state.kind(Kind::Tuple);
                    state.beta(arity as u64);
                    push_terms(&mut state, waiting, raw::boxed_words_at(term, 1, arity))
                }
                RECORD | EXTERNAL_REF if !W::GROWS => return End::Full(state, term),
                RECORD => {
                    let record = crate::record::record_from_header(term, header.bits());
                    state.kind(Kind::Record);
                    state.beta(record.len() as u64 + 1);
                    let definition = i64::from(record.definition_hash());
                    state.immediate(Term::small(definition).expect("a 32-bit hash is a small"));
                    push_terms(&mut state, waiting, record.values())
                }
                MAP if header.map_kind() == MAP_HEADER_TAG_FLATMAP_HEAD => {
                    let (keys, values) = MapRef::from_flatmap(term).arrays();
                    if !waiting.has_room(2 * keys.len()) {
                        return End::Full(state, term);
                    }
                    state.kind(Kind::Flatmap);
                    state.beta(keys.len() as u64);
                    keys.split_last().map(|(&last, keys)| {
                        for (&key, &value) in keys.iter().zip(values) {
                            push_term(&mut state, waiting, Term(value));
                            push_term(&mut state, waiting, Term(key));
                        }
                        push_term(&mut state, waiting, Term(values[keys.len()]));
                        Term(last)
                    })
                }
                MAP if !W::GROWS => return End::Full(state, term),
                MAP => {
                    let node = HashMapNode::from_header(term, header);
                    if let Some(size) = node.map_size() {
                        state.kind(if header.map_kind() == MAP_HEADER_TAG_HAMT_HEAD_ARRAY {
                            Kind::HashmapHeadArray
                        } else {
                            Kind::HashmapHeadBitmap
                        });
                        state.beta(size as u64);
                    } else {
                        state.kind(Kind::HashmapNode);
                    }
                    for child in node.children() {
                        if let Some(leaf) = HashMapNode::leaf(child) {
                            let (key, value) = leaf.pair();
                            push_term(&mut state, waiting, value);
                            push_term(&mut state, waiting, key);
                        } else {
                            waiting.push(child.bits());
                        }
                    }
                    None
                }
                FUN => match crate::fun::fun_from_header(term, header.bits()) {
                    FunRef::Local { .. } if !W::GROWS => return End::Full(state, term),
                    FunRef::Local { entry, free_vars } => {
                        state.kind_with(Kind::LocalFun, free_vars.len() as u64);
                        state.beta(entry.index as u64 | (entry.old_uniq as u64) << 32);
                        state.immediate(Term::atom(entry.module));
                        push_terms(&mut state, waiting, free_vars)
                    }
                    FunRef::Export { entry } => {
                        state.kind(Kind::ExternalFun);
                        state.beta(std::ptr::from_ref(entry) as u64);
                        None
                    }
                },
                FLOAT => {
                    state.kind(Kind::Float);
                    state.beta(raw::boxed_word(term, 1));
                    None
                }
                POS_BIG | NEG_BIG => {
                    state.big(term, header);
                    None
                }
                REF => {
                    state.reference(term, header.bits());
                    None
                }
                EXTERNAL_REF => {
                    state.external_ref(term);
                    None
                }
                EXTERNAL_PID | EXTERNAL_PORT => {
                    state.external_pid_port(term, header);
                    None
                }
                other => unreachable!("a term with the header subtag {other:#x}"),
            }
        };
        match next.or_else(|| pop_term(&mut state, waiting)) {
            Some(next) => term = next,
            None => return End::Hash(state.finish()),
        }
    }
}

/// The hash of a term that is not an immediate.
// Port of erts/emulator/beam/erl_term_hashing.c:1770 (make_internal_hash), OTP-29.1.1.
#[inline(always)]
fn make_internal_hash(term: Term, salt: u64) -> u64 {
    match raw::boxed_header(term).map(Header::from_bits) {
        Some(header) if header.thing_subtag() == ARITY => tuple(term, header.arityval(), salt),
        _ => compound(salt, salt, 0, term, 0),
    }
}

/// The hash of a tuple. One of immediates, the usual key of a table, has nothing that waits: it is
/// hashed here, and its first other element hands the state over to [`compound`].
#[inline(never)]
fn tuple(term: Term, arity: usize, salt: u64) -> u64 {
    if arity > WAITING {
        return compound(salt, salt, 0, term, 0);
    }
    let mut state = State {
        alpha: salt,
        beta: salt,
        ticks: 0,
    };
    state.kind(Kind::Tuple);
    state.beta(arity as u64);
    for i in 1..=arity {
        let element = Term(raw::boxed_word(term, i));
        if !element.is_immed() {
            return compound(state.alpha, state.beta, state.ticks, term, i);
        }
        state.immediate(element);
    }
    state.finish()
}

/// The hash of `term`; with `first` above 0, of the elements of the tuple `term` from `first` on,
/// after its header and the earlier elements, which are in the state.
///
/// What waits lies in an array that does not grow, so that the state stays in registers and the end
/// of the array does not pass through memory between two steps. The arguments are the fields of
/// [`State`], which would be passed in memory.
#[inline(never)]
fn compound(alpha: u64, beta: u64, ticks: u64, mut term: Term, first: usize) -> u64 {
    let mut state = State { alpha, beta, ticks };
    let mut waiting = ArrayVec::<u64, WAITING>::new();
    if first > 0 {
        let arity = Header::from_bits(raw::boxed_word(term, 0)).arityval();
        let elements = raw::boxed_words_at(term, first, arity - first + 1);
        term = push_terms(&mut state, &mut waiting, elements).expect("an element at `first`");
    }
    match hash_terms(state, &mut waiting, term) {
        End::Hash(hash) => hash,
        End::Full(state, term) => compound_deep(state, &waiting, term),
    }
}

/// What [`compound`] has no room for: goes on with `term` and then with what `waiting` ends with,
/// on a stack that grows.
#[inline(never)]
fn compound_deep(state: State, waiting: &[u64], term: Term) -> u64 {
    let mut default = [MaybeUninit::uninit(); DEF_ESTACK_SIZE];
    let mut stack = ErtsEStack::new(&mut default);
    for &word in waiting {
        stack.push(word);
    }
    match hash_terms(state, &mut stack, term) {
        End::Hash(hash) => hash,
        End::Full(..) => unreachable!("the stack grows"),
    }
}

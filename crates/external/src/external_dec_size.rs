//! `decoded_size` of `binary_to_term`: the size pass that validates every length.
//!
//! Port of erts/emulator/beam/external.c (`decoded_size`), OTP-29.1.1.

use arinsal_term::TermError;
use arinsal_term::erl_term::BIG_ARITY_MAX;

/// `ctx->u.sc`: the state of `decoded_size` between slices.
// Port of erts/emulator/beam/external.c (B2TContext.u.sc), OTP-29.1.1.
#[derive(Default)]
pub struct B2tSizeState {
    walk: Option<B2tSizeWalk>,
}

/// Fields saved by `decoded_size` only when the size pass yields.
struct B2tSizeWalk {
    /// `lext_state`: the block hash of a `LOCAL_EXT` term that yielded.
    lext_state: Option<crate::BlockHashWalk>,
    ep: usize,
    atom_extra_skip: usize,
    heap_size: usize,
    /// `lext_hash` as the hash value and the offset after it, and `lext_term_end`.
    lext_hash: Option<(u32, usize)>,
    lext_term_end: u32,
    terms: u32,
}

pub(super) use arinsal_term::dist_ext::B2tValidation;

/// Input whose lengths and encoded term structure completed the `decoded_size` pass.
// Port of erts/emulator/beam/external.c (`decoded_size` before `dec_term`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct ValidatedBytes<'a>(&'a [u8], bool);

impl<'a> ValidatedBytes<'a> {
    pub(super) fn as_slice(self) -> &'a [u8] {
        self.0
    }

    pub(super) fn ets(bytes: &'a [u8]) -> Self {
        Self(bytes, true)
    }

    pub(super) fn internal_tags(self) -> bool {
        self.1
    }
}

impl<'a> ValidatedBytes<'a> {
    /// The term bytes of an `ErtsDistExternal` whose `heap_size` the size pass set
    /// (`ErtsDistExternal::sized_term_bytes`).
    pub(crate) fn sized(bytes: &'a [u8]) -> Self {
        Self(bytes, false)
    }

    /// `bytes`, when the size pass accepted exactly them.
    pub fn of(validation: Option<B2tValidation>, bytes: &'a [u8]) -> Option<Self> {
        validation?.covers(bytes).then_some(Self(bytes, false))
    }
}

/// `decoded_size(ep, endp, 0, ctx)` of a body that follows the version byte: the heap size in
/// words once every term was walked, `None` when `reds` ran out first. Every length is
/// checked against `endp` here; `dec_term` relies on it. On success the proof that `dec_term`
/// may read `bytes` goes to `validation`, which belongs to the input (erts' `b2ts`), not to
/// `u.sc`: it is written once where it is read and never copied as a whole.
// Port of erts/emulator/beam/external.c (decoded_size), OTP-29.1.1.
#[inline]
pub fn decoded_size(
    bytes: &[u8],
    sc: &mut B2tSizeState,
    reds: &mut i64,
    validation: &mut Option<B2tValidation>,
) -> Result<Option<usize>, TermError> {
    let words = decoded_size_int::<false>(bytes, sc, reds)?;
    if words.is_some() {
        *validation = Some(B2tValidation::new(bytes));
    }
    Ok(words)
}

/// `erts_decode_ext_size(ext, size)`: the heap words `erts_decode_ext` needs for the external
/// term in `bytes` (the version byte first) and the body `decoded_size` validated, `None`
/// where erts returns `-1`.
// Port of erts/emulator/beam/external.c:1252 (erts_decode_ext_size), OTP-29.1.1.
pub fn erts_decode_ext_size(bytes: &[u8]) -> Option<(usize, ValidatedBytes<'_>)> {
    let body = bytes.strip_prefix(&[131])?;
    let mut state = B2tSizeState::default();
    let mut reds = i64::MAX;
    let mut validation = None;
    let words = decoded_size(body, &mut state, &mut reds, &mut validation).ok()??;
    Some((words, ValidatedBytes::of(validation, body)?))
}

/// Count the words needed to decode the first stored ETS field.
// Port of erts/emulator/beam/external.c (erts_decode_ext_size_ets), OTP-29.1.1.
#[inline(never)]
pub fn erts_decode_ext_size_ets(bytes: &[u8]) -> Result<usize, TermError> {
    decoded_size_int::<true>(bytes, &mut B2tSizeState::default(), &mut 0)?.ok_or(TermError::BadArg)
}

/// `INTERNAL_TAGS` is `int internal_tags` of erts, chosen by the caller at compile time: the pass
/// asks it for tags of external terms too, and the external format has the loop to itself. The one
/// call with it, for a field of a table row, has no `ctx` in erts: it counts no reductions and
/// leaves `sc` and `reds` alone. `erts_encode_ext_ets` writes no `LOCAL_EXT` either, so the loop
/// keeps no state for its hash. The profile of a packaged build puts the loop of the external format
/// into `binary_to_term/1`, where a call costs a small term more than the walk over its tags; the
/// other callers, and a build without a profile, call it.
// Port of erts/emulator/beam/external.c (decoded_size), OTP-29.1.1.
#[inline]
fn decoded_size_int<const INTERNAL_TAGS: bool>(
    bytes: &[u8],
    sc: &mut B2tSizeState,
    reds: &mut i64,
) -> Result<Option<usize>, TermError> {
    const SMALL_MAP_LIMIT: usize = 32;
    const ERL_ONHEAP_BIN_LIMIT: usize = 64;
    const EXTERNAL_THING_HEAD_SIZE: usize = 3;
    // DOUBLE_DATA_WORDS + one header word on the 64-bit targets.
    const FLOAT_SIZE_OBJECT: usize = 2;
    let B2tSizeWalk {
        mut lext_state,
        ep,
        mut atom_extra_skip,
        mut heap_size,
        mut lext_hash,
        mut lext_term_end,
        mut terms,
    } = if INTERNAL_TAGS { None } else { sc.walk.take() }.unwrap_or(B2tSizeWalk {
        lext_state: None,
        ep: 0,
        atom_extra_skip: 0,
        heap_size: 0,
        lext_hash: None,
        lext_term_end: u32::MAX,
        terms: 1,
    });
    // `ep`..`endp` as one slice: a length check and the read behind it are one test, as the
    // `CHKSIZE` + read of erts compile to.
    let mut rest: &[u8] = bytes.get(ep..).ok_or(TermError::BadArg)?;
    let error = || TermError::BadArg;
    let binary_words = |n: usize| {
        if n <= ERL_ONHEAP_BIN_LIMIT {
            2 + n.div_ceil(8)
        } else {
            8
        }
    };
    macro_rules! ep {
        () => {
            bytes.len() - rest.len()
        };
    }
    macro_rules! skip {
        ($sz:expr) => {{
            let sz: usize = $sz;
            rest = rest.get(sz..).ok_or_else(error)?;
        }};
    }
    macro_rules! skip2 {
        ($sz1:expr, $sz2:expr) => {{
            let sz = usize::checked_add($sz1, $sz2).ok_or_else(error)?;
            skip!(sz);
        }};
    }
    macro_rules! rd8 {
        () => {{
            let (&b, r) = rest.split_first().ok_or_else(error)?;
            rest = r;
            b
        }};
    }
    macro_rules! rd16 {
        () => {{
            let (b, r) = rest.split_first_chunk::<2>().ok_or_else(error)?;
            rest = r;
            u16::from_be_bytes(*b)
        }};
    }
    macro_rules! peek16 {
        () => {{ u16::from_be_bytes(*rest.first_chunk::<2>().ok_or_else(error)?) }};
    }
    macro_rules! peek32 {
        () => {{ u32::from_be_bytes(*rest.first_chunk::<4>().ok_or_else(error)?) }};
    }
    macro_rules! rd32 {
        () => {{
            let (b, r) = rest.split_first_chunk::<4>().ok_or_else(error)?;
            rest = r;
            u32::from_be_bytes(*b)
        }};
    }
    macro_rules! addterms {
        ($n:expr) => {{
            let n = u32::try_from($n).map_err(|_| error())?;
            terms = terms.checked_add(n).ok_or_else(error)?;
        }};
    }
    macro_rules! words {
        ($n:expr) => {{
            heap_size = heap_size.checked_add($n).ok_or_else(error)?;
        }};
    }
    let mut remaining_reds = *reds;
    // The way out of the walk says whether it is at its end. erts asks `terms != 0` after it, which
    // is not enough: the hash of a `LOCAL_EXT` that ends the input is checked at `terms == 0`, and
    // when this check runs out of counts, erts takes the term with its hash unchecked.
    let done = 'walk: loop {
        // `continue_check_lext`: reached at the end of LOCAL_EXT or when its hash resumes.
        if !INTERNAL_TAGS && terms == lext_term_end {
            let (expected, start) = lext_hash.ok_or_else(error)?;
            let ep = ep!();
            if ep <= start {
                return Err(error());
            }
            let walk = lext_state.get_or_insert_with(|| crate::BlockHashWalk::local(ep - start));
            let (hashed_all, hashed) = walk.step(&bytes[start..ep], remaining_reds.max(0) as usize);
            if !hashed_all {
                break false;
            }
            remaining_reds -= hashed as i64;
            if walk.hash() != Some(expected) {
                return Err(error());
            }
            lext_state = None;
            lext_hash = None;
            lext_term_end = u32::MAX;
            remaining_reds -= 1;
            if terms == 0 {
                break true;
            }
            if remaining_reds <= 0 {
                break false;
            }
        }
        loop {
            let tag = rd8!();
            match tag {
                97 => skip!(1),
                98 => skip!(4),
                110 => {
                    let n = rd8!() as usize;
                    skip2!(n, 1);
                    words!(1 + n.div_ceil(8));
                }
                111 => {
                    let n = rd32!() as usize;
                    if n > BIG_ARITY_MAX * size_of::<u64>() {
                        return Err(error());
                    }
                    skip2!(n, 1);
                    words!(2 + n.div_ceil(8));
                }
                100 => {
                    let n = peek16!() as usize;
                    if n > 255 {
                        return Err(error());
                    }
                    skip!(n + 2 + atom_extra_skip);
                    atom_extra_skip = 0;
                }
                118 => {
                    let n = rd16!() as usize;
                    if n > 1020 {
                        return Err(error());
                    }
                    skip!(n + atom_extra_skip);
                    atom_extra_skip = 0;
                }
                115 => {
                    let n = *rest.first().ok_or_else(error)? as usize;
                    skip!(n + 1 + atom_extra_skip);
                    atom_extra_skip = 0;
                }
                119 => {
                    let n = rd8!() as usize;
                    skip!(n + atom_extra_skip);
                    atom_extra_skip = 0;
                }
                82 => {
                    skip2!(1, atom_extra_skip);
                    atom_extra_skip = 0;
                }
                crate::ATOM_INTERNAL_REF2 => {
                    skip2!(2, atom_extra_skip);
                    atom_extra_skip = 0;
                }
                crate::ATOM_INTERNAL_REF3 => {
                    skip2!(3, atom_extra_skip);
                    atom_extra_skip = 0;
                }
                103 | 88 | 102 | 89 | 120 => {
                    atom_extra_skip = match tag {
                        103 => 9,
                        88 => 12,
                        102 => 5,
                        89 => 8,
                        _ => 12,
                    };
                    addterms!(1usize);
                    words!(4);
                }
                101 | 114 | 90 => {
                    let (id_words, extra) = if tag == 101 {
                        (1usize, 5usize)
                    } else {
                        let n = rd16!() as usize;
                        // `dec_term` reads the first id word of any reference. erts counts `n`
                        // of them here, so with `n` = 0 it reads four bytes that nothing checked.
                        if n == 0 || n > 5 {
                            return Err(error());
                        }
                        (n, if tag == 114 { 1 + n * 4 } else { 4 + n * 4 })
                    };
                    atom_extra_skip = extra;
                    words!(EXTERNAL_THING_HEAD_SIZE + id_words / 2 + 1);
                    addterms!(1usize);
                }
                106 => {
                    if atom_extra_skip != 0 {
                        if !INTERNAL_TAGS && lext_hash.is_none() {
                            return Err(error());
                        }
                        skip!(atom_extra_skip);
                        atom_extra_skip = 0;
                    }
                }
                108 => {
                    let n = rd32!() as usize;
                    if n > rest.len() {
                        return Err(error());
                    }
                    addterms!(n);
                    addterms!(1usize);
                    words!(2 * n);
                }
                104 => {
                    let n = rd8!() as usize;
                    addterms!(n);
                    if n > 0 {
                        words!(n + 1);
                    }
                }
                105 => {
                    let n = rd32!() as usize;
                    if n > (1 << 24) - 1 || n > rest.len() {
                        return Err(error());
                    }
                    addterms!(n);
                    if n > 0 {
                        words!(n + 1);
                    }
                }
                116 => {
                    let n = rd32!() as usize;
                    if n > SMALL_MAP_LIMIT {
                        if n >> 31 != 0 || 2 * n > rest.len() {
                            return Err(error());
                        }
                        // HASHMAP_ESTIMATED_HEAP_SIZE, erl_map.h, OTP-29.1.1.
                        words!(3 * n + 8 * n / 10);
                    } else if n != 0 {
                        words!(4 + 2 * n);
                    }
                    addterms!(n);
                    addterms!(n);
                }
                107 => {
                    let n = peek16!() as usize;
                    skip!(n + 2);
                    words!(2 * n);
                }
                99 => {
                    skip!(31);
                    words!(FLOAT_SIZE_OBJECT);
                }
                70 => {
                    skip!(8);
                    words!(FLOAT_SIZE_OBJECT);
                }
                109 => {
                    let n = peek32!() as usize;
                    skip!(n + 4);
                    words!(binary_words(n));
                }
                77 => {
                    let n = peek32!() as usize;
                    skip!(n + 5);
                    words!(binary_words(n));
                }
                crate::BINARY_INTERNAL_REF | crate::BITSTRING_INTERNAL_REF if INTERNAL_TAGS => {
                    if tag == crate::BITSTRING_INTERNAL_REF {
                        skip!(crate::SUB_BITS_BYTES);
                    }
                    skip!(crate::BIN_REF_BYTES);
                    words!((crate::SUB_BITS_BYTES + crate::BIN_REF_BYTES) / size_of::<u64>());
                }
                crate::MAGIC_REF_INTERNAL_REF if INTERNAL_TAGS => {
                    skip!(crate::MAGIC_REF_BYTES);
                    words!(crate::MAGIC_REF_BYTES / size_of::<u64>());
                }
                crate::EMPTY_MAP_INTERNAL_REF if INTERNAL_TAGS => {
                    skip!(4);
                    words!(3);
                }
                113 => {
                    addterms!(3usize);
                    if INTERNAL_TAGS {
                        // ERL_FUN_SIZE.
                        words!(2);
                    }
                }
                112 => {
                    // The Size field is ignored by dec_term; it has historical OTP bugs.
                    let (hdr, r) = rest
                        .split_first_chunk::<{ 4 + 1 + 16 + 4 + 4 }>()
                        .ok_or_else(error)?;
                    let free = u32::from_be_bytes([hdr[25], hdr[26], hdr[27], hdr[28]]) as usize;
                    rest = r;
                    if free > 255 {
                        return Err(error());
                    }
                    addterms!(4 + free);
                    words!(2 + free);
                }
                crate::ext_format::LOCAL_EXT if !INTERNAL_TAGS => {
                    let hash = rd32!();
                    if lext_hash.is_some() {
                        return Err(error());
                    }
                    lext_hash = Some((hash, ep!()));
                    lext_term_end = terms.checked_sub(1).ok_or_else(error)?;
                    addterms!(1usize);
                }
                67 => {
                    let n = rd32!() as usize;
                    let record_words = n
                        .checked_mul(2)
                        .and_then(|fields| fields.checked_add(8))
                        .ok_or_else(error)?;
                    skip!(1);
                    words!(record_words);
                    if n > 0 {
                        words!(n + 1);
                    }
                    addterms!(2usize);
                    addterms!(n);
                    addterms!(n);
                }
                _ => return Err(error()),
            }
            terms -= 1;
            if !INTERNAL_TAGS {
                if terms == lext_term_end {
                    continue 'walk;
                }
                remaining_reds -= 1;
            }
            if terms == 0 {
                break 'walk true;
            }
            // `ctx && --reds <= 0`
            if !INTERNAL_TAGS && remaining_reds <= 0 {
                break 'walk false;
            }
        }
    };
    if !done {
        sc.walk = Some(B2tSizeWalk {
            lext_state,
            ep: ep!(),
            atom_extra_skip,
            heap_size,
            lext_hash,
            lext_term_end,
            terms,
        });
        *reds = 0;
        return Ok(None);
    }
    if !INTERNAL_TAGS {
        *reds = remaining_reds;
    }
    Ok(Some(heap_size))
}

#[cfg(test)]
mod local_hash_tests {
    use super::{B2tSizeState, decoded_size};
    use crate::local_term_hash;

    /// The size pass over `bytes` with `reds` in each of its slices: whether it accepts them.
    fn accepted(bytes: &[u8], reds: i64) -> bool {
        let mut sc = B2tSizeState::default();
        let mut validation = None;
        loop {
            let mut left = reds;
            match decoded_size(bytes, &mut sc, &mut left, &mut validation) {
                Ok(Some(_)) => return true,
                Ok(None) => assert!(validation.is_none()),
                Err(_) => return false,
            }
        }
    }

    /// `LOCAL_EXT` around a binary of `len` bytes, with `behind` after it in a tuple.
    fn local_binary(len: usize, behind: bool) -> Vec<u8> {
        let mut term = vec![109];
        term.extend_from_slice(&(len as u32).to_be_bytes());
        term.extend((0..len).map(|ix| ix as u8));
        let mut bytes = if behind { vec![104, 2, 121] } else { vec![121] };
        bytes.extend_from_slice(&local_term_hash(&term).to_be_bytes());
        bytes.extend_from_slice(&term);
        if behind {
            bytes.extend_from_slice(&[97, 1]);
        }
        bytes
    }

    #[test]
    fn a_changed_byte_is_refused_wherever_the_slices_end() {
        for behind in [false, true] {
            for len in [1, 6, 7, 8, 40, 100] {
                let bytes = local_binary(len, behind);
                let hash = if behind { 3 } else { 1 };
                let last = bytes.len() - 1 - if behind { 2 } else { 0 };
                for reds in 1..=bytes.len() as i64 + 5 {
                    assert!(accepted(&bytes, reds), "{len} bytes by {reds}");
                    for at in [hash, hash + 3, last - len / 2, last] {
                        let mut changed = bytes.clone();
                        changed[at] ^= 1;
                        assert!(
                            !accepted(&changed, reds),
                            "{len} bytes by {reds}, byte {at}"
                        );
                    }
                }
            }
        }
    }
}

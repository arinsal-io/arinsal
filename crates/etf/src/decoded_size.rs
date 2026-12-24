//! Incremental heap-size and structure pass over an external term body.
//!
//! Port of erts/emulator/beam/external.c (`decoded_size`, `erts_decode_dist_ext_size`), OTP-29.1.1.

use crate::bigint::BIG_ARITY_MAX;
use crate::error::{DecodeError, invalid};

// Port of CHKSIZE/SKIP cursor state in erts/emulator/beam/external.c (decoded_size), OTP-29.1.1.
struct SizeReader<'a> {
    bytes: &'a [u8],
    at: usize,
    end: usize,
}

impl<'a> SizeReader<'a> {
    #[inline(always)]
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if n > self.end - self.at {
            return Err(DecodeError::Eof(self.at));
        }
        let start = self.at;
        self.at += n;
        Ok(&self.bytes[start..self.at])
    }

    #[inline(always)]
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    #[inline(always)]
    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }

    #[inline(always)]
    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
}

/// Incremental heap-size and structure pass for one uncompressed ETF term body.
///
/// The input excludes the ETF version byte. A completed walk returns the heap
/// words erts reserves before `dec_term` and the number of body bytes consumed.
#[derive(Debug, Clone, Copy)]
pub struct DecodedSizeWalk {
    at: usize,
    terms: u32,
    heap_words: usize,
    atom_extra_skip: usize,
    local_hash: Option<(u32, usize)>,
    local_term_end: u32,
    done: bool,
    checked_input: Option<(usize, usize, usize)>,
}

/// A body whose structure and byte bounds were checked by [`DecodedSizeWalk`].
#[derive(Debug, Clone, Copy)]
pub struct ValidatedEtfBody<'a> {
    bytes: &'a [u8],
}

impl<'a> ValidatedEtfBody<'a> {
    /// The complete term body, excluding bytes following the decoded term.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }
}

impl DecodedSizeWalk {
    /// Start sizing one external term body.
    pub fn new() -> Self {
        Self {
            at: 0,
            terms: 1,
            heap_words: 0,
            atom_extra_skip: 0,
            local_hash: None,
            local_term_end: u32::MAX,
            done: false,
            checked_input: None,
        }
    }

    /// Return a token for this exact input after the complete sizing pass succeeds.
    pub fn validated_body<'a>(&self, bytes: &'a [u8]) -> Option<ValidatedEtfBody<'a>> {
        let (source, length, end) = self.checked_input?;
        if !self.done || source != bytes.as_ptr() as usize || length != bytes.len() {
            return None;
        }
        Some(ValidatedEtfBody {
            bytes: bytes.get(..end)?,
        })
    }

    /// Move a completed sizing proof from `sized` to `copy` when both hold the same bytes.
    pub fn rebind_input(&mut self, sized: &[u8], copy: &[u8]) -> bool {
        let Some((source, length, end)) = self.checked_input else {
            return false;
        };
        if source != sized.as_ptr() as usize || length != sized.len() || sized != copy {
            return false;
        }
        self.checked_input = Some((copy.as_ptr() as usize, length, end));
        true
    }

    /// Scan at most `work_budget` tags, allowing a tag to consume its complete payload.
    /// `input_complete` distinguishes
    /// an invalid short term from a compressed term whose next bytes are not inflated yet.
    ///
    /// `local_hash` is erts' per-node `LOCAL_EXT` hash over the wrapped encoded term.
    // Port of erts/emulator/beam/external.c:6041-6490 (`decoded_size`), OTP-29.1.1.
    pub fn step(
        &mut self,
        bytes: &[u8],
        work_budget: usize,
        input_complete: bool,
        local_hash: impl Fn(&[u8]) -> u32,
    ) -> Result<(Option<(usize, usize)>, usize), DecodeError> {
        if self.done {
            return Ok((Some((self.heap_words, self.at)), 0));
        }
        let budget = work_budget.max(1);
        let input_len = bytes.len();
        if input_complete && budget >= bytes.len() {
            return self.step_complete(bytes, local_hash);
        }
        let mut work = 0;
        while self.terms != 0 && self.at < input_len && work < budget {
            // Complete input has no refill boundary to roll back across. Avoid copying
            // the scanner state in the synchronous binary_to_term path.
            let checkpoint = if input_complete { None } else { Some(*self) };
            let mut r = SizeReader {
                bytes,
                at: self.at,
                end: input_len,
            };
            let tag = bytes[r.at];
            r.at += 1;
            let scanned = scan_decoded_size_tag(
                &mut self.terms,
                &mut self.heap_words,
                &mut self.atom_extra_skip,
                &mut self.local_hash,
                &mut self.local_term_end,
                &mut r,
                tag,
            );
            if let Err(error) = scanned {
                return self.incomplete(checkpoint, error, input_complete, work);
            }
            self.at = r.at;
            self.terms = self
                .terms
                .checked_sub(1)
                .ok_or_else(|| invalid(self.at, "term counter underflow"))?;
            if self.terms == self.local_term_end {
                let (expected, term_start) = self
                    .local_hash
                    .take()
                    .ok_or_else(|| invalid(self.at, "missing LOCAL_EXT hash"))?;
                if self.at <= term_start || local_hash(&bytes[term_start..self.at]) != expected {
                    return Err(invalid(term_start, "invalid LOCAL_EXT hash"));
                }
                self.local_term_end = u32::MAX;
            }
            work += 1;
        }
        if self.terms == 0 {
            self.done = true;
            self.checked_input = Some((bytes.as_ptr() as usize, bytes.len(), self.at));
            Ok((Some((self.heap_words, self.at)), work))
        } else if input_complete && self.at == input_len {
            Err(DecodeError::Eof(self.at))
        } else {
            Ok((None, work))
        }
    }

    // Port of erts/emulator/beam/external.c:6041-6490 (`decoded_size`), OTP-29.1.1.
    fn step_complete(
        &mut self,
        bytes: &[u8],
        local_hash: impl Fn(&[u8]) -> u32,
    ) -> Result<(Option<(usize, usize)>, usize), DecodeError> {
        let mut at = self.at;
        let mut terms = self.terms;
        let mut heap_words = self.heap_words;
        let mut atom_extra_skip = self.atom_extra_skip;
        let mut local_hash_state = self.local_hash;
        let mut local_term_end = self.local_term_end;
        let mut work = 0;
        let input_len = bytes.len();
        while terms != 0 && at < input_len {
            let mut r = SizeReader {
                bytes,
                at,
                end: input_len,
            };
            let tag = bytes[r.at];
            r.at += 1;
            scan_decoded_size_tag(
                &mut terms,
                &mut heap_words,
                &mut atom_extra_skip,
                &mut local_hash_state,
                &mut local_term_end,
                &mut r,
                tag,
            )?;
            at = r.at;
            terms -= 1;
            if terms == local_term_end {
                let (expected, term_start) = local_hash_state
                    .take()
                    .ok_or_else(|| invalid(at, "missing LOCAL_EXT hash"))?;
                if at <= term_start || local_hash(&bytes[term_start..at]) != expected {
                    return Err(invalid(term_start, "invalid LOCAL_EXT hash"));
                }
                local_term_end = u32::MAX;
            }
            work += 1;
        }
        self.at = at;
        self.terms = terms;
        self.heap_words = heap_words;
        self.atom_extra_skip = atom_extra_skip;
        self.local_hash = local_hash_state;
        self.local_term_end = local_term_end;
        if terms == 0 {
            self.done = true;
            self.checked_input = Some((bytes.as_ptr() as usize, bytes.len(), at));
            Ok((Some((heap_words, at)), work))
        } else {
            Err(DecodeError::Eof(at))
        }
    }

    fn incomplete(
        &mut self,
        checkpoint: Option<Self>,
        error: DecodeError,
        input_complete: bool,
        work: usize,
    ) -> Result<(Option<(usize, usize)>, usize), DecodeError> {
        if matches!(error, DecodeError::Eof(_)) && !input_complete {
            let checkpoint = checkpoint.expect("incomplete input has a scanner checkpoint");
            *self = checkpoint;
            Ok((None, work))
        } else {
            Err(error)
        }
    }
}

impl Default for DecodedSizeWalk {
    fn default() -> Self {
        Self::new()
    }
}

// Port of erts/emulator/beam/external.c:6169-6461 (`decoded_size` tag cases), OTP-29.1.1.
struct SizeTotals<'a> {
    terms: &'a mut u32,
    heap_words: &'a mut usize,
    at: usize,
}

impl SizeTotals<'_> {
    #[inline(always)]
    fn words(&mut self, words: usize) -> Result<(), DecodeError> {
        *self.heap_words = self
            .heap_words
            .checked_add(words)
            .ok_or_else(|| invalid(self.at, "heap size overflow"))?;
        Ok(())
    }

    #[inline(always)]
    fn terms(&mut self, count: usize) -> Result<(), DecodeError> {
        let count = u32::try_from(count).map_err(|_| invalid(self.at, "too many subterms"))?;
        *self.terms = self
            .terms
            .checked_add(count)
            .ok_or_else(|| invalid(self.at, "too many subterms"))?;
        Ok(())
    }
}

#[inline(always)]
fn scan_decoded_size_tag(
    terms: &mut u32,
    heap_words: &mut usize,
    atom_extra_skip: &mut usize,
    local_hash: &mut Option<(u32, usize)>,
    local_term_end: &mut u32,
    r: &mut SizeReader<'_>,
    tag: u8,
) -> Result<(), DecodeError> {
    const SMALL_MAP_LIMIT: usize = 32;
    const ON_HEAP_BINARY_LIMIT: usize = 64;
    const EXTERNAL_THING_HEAD_SIZE: usize = 3;
    let at = r.at - 1;
    let mut totals = SizeTotals {
        terms,
        heap_words,
        at,
    };
    match tag {
        97 => {
            r.take(1)?;
        }
        98 => {
            r.take(4)?;
        }
        110 => {
            let n = r.u8()? as usize;
            r.take(
                n.checked_add(1)
                    .ok_or_else(|| invalid(at, "bignum too large"))?,
            )?;
            totals.words(1 + n.div_ceil(8))?;
        }
        111 => {
            let n = r.u32()? as usize;
            if n > BIG_ARITY_MAX * size_of::<u64>() {
                return Err(invalid(at, "bignum too large"));
            }
            r.take(
                n.checked_add(1)
                    .ok_or_else(|| invalid(at, "bignum too large"))?,
            )?;
            totals.words(2 + n.div_ceil(8))?;
        }
        100 | 115 | 118 | 119 => {
            let (n, utf8) = match tag {
                100 | 118 => (r.u16()? as usize, tag == 118),
                _ => (r.u8()? as usize, tag == 119),
            };
            if (utf8 && n > 1020) || (!utf8 && n > 255) {
                return Err(invalid(at, "atom too long"));
            }
            let extra = *atom_extra_skip;
            *atom_extra_skip = 0;
            r.take(
                n.checked_add(extra)
                    .ok_or_else(|| invalid(at, "atom too long"))?,
            )?;
        }
        82 => {
            r.take(
                1usize
                    .checked_add(*atom_extra_skip)
                    .ok_or_else(|| invalid(at, "atom too long"))?,
            )?;
            *atom_extra_skip = 0;
        }
        73 | 75 => {
            // Port of external.c (decoded_size, ATOM_INTERNAL_REF2 / ATOM_INTERNAL_REF3),
            // OTP-29.1.1.
            r.take(
                (if tag == 73 { 2usize } else { 3usize })
                    .checked_add(*atom_extra_skip)
                    .ok_or_else(|| invalid(at, "atom too long"))?,
            )?;
            *atom_extra_skip = 0;
        }
        103 | 88 => {
            *atom_extra_skip = if tag == 103 { 9 } else { 12 };
            totals.terms(1)?;
            totals.words(4)?;
        }
        102 | 89 | 120 => {
            *atom_extra_skip = match tag {
                102 => 5,
                89 => 8,
                _ => 12,
            };
            totals.terms(1)?;
            totals.words(4)?;
        }
        101 | 114 | 90 => {
            let (id_words, extra) = if tag == 101 {
                (1, 5usize)
            } else {
                let words = r.u16()? as usize;
                if words > 5 {
                    return Err(invalid(at, "reference has too many words"));
                }
                if tag == 114 {
                    (
                        words,
                        1usize
                            .checked_add(words * 4)
                            .ok_or_else(|| invalid(at, "reference too large"))?,
                    )
                } else {
                    (
                        words,
                        4usize
                            .checked_add(words * 4)
                            .ok_or_else(|| invalid(at, "reference too large"))?,
                    )
                }
            };
            *atom_extra_skip = extra;
            totals.words(EXTERNAL_THING_HEAD_SIZE + id_words / 2 + 1)?;
            totals.terms(1)?;
        }
        106 => {
            if *atom_extra_skip != 0 {
                if local_hash.is_none() {
                    return Err(invalid(at, "reference node is not an atom"));
                }
                r.take(*atom_extra_skip)?;
                *atom_extra_skip = 0;
            }
        }
        108 => {
            let n = r.u32()? as usize;
            if n.checked_add(1).is_none_or(|count| count > r.end - r.at) {
                return Err(DecodeError::Eof(r.at));
            }
            totals.terms(n)?;
            totals.terms(1)?;
            totals.words(
                n.checked_mul(2)
                    .ok_or_else(|| invalid(at, "list too large"))?,
            )?;
        }
        104 | 105 => {
            let n = if tag == 104 {
                r.u8()? as usize
            } else {
                r.u32()? as usize
            };
            if n > (1 << 24) - 1 {
                return Err(invalid(at, "tuple too large"));
            }
            if n > r.end - r.at {
                return Err(DecodeError::Eof(r.at));
            }
            totals.terms(n)?;
            if n > 0 {
                totals.words(n + 1)?;
            }
        }
        116 => {
            let n = r.u32()? as usize;
            if n > (1 << 31) - 1 {
                return Err(invalid(at, "map too large"));
            }
            let children = n
                .checked_mul(2)
                .ok_or_else(|| invalid(at, "map too large"))?;
            if children > r.end - r.at {
                return Err(DecodeError::Eof(r.at));
            }
            if n <= SMALL_MAP_LIMIT {
                totals.words(3 + n + usize::from(n > 0) * (1 + n))?;
            } else {
                let words = n
                    .checked_mul(3)
                    .and_then(|base| base.checked_add(n.saturating_mul(8) / 10))
                    .ok_or_else(|| invalid(at, "map too large"))?;
                totals.words(words)?;
            }
            totals.terms(children)?;
        }
        107 => {
            let n = r.u16()? as usize;
            r.take(n)?;
            totals.words(
                n.checked_mul(2)
                    .ok_or_else(|| invalid(at, "string too large"))?,
            )?;
        }
        99 => {
            r.take(31)?;
            totals.words(3)?;
        }
        70 => {
            r.take(8)?;
            totals.words(3)?;
        }
        109 => {
            let n = r.u32()? as usize;
            r.take(n)?;
            totals.words(if n <= ON_HEAP_BINARY_LIMIT {
                2 + n.div_ceil(8)
            } else {
                8
            })?;
        }
        77 => {
            let header = r.take(5)?;
            let n = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
            let bits = header[4];
            if !(1..=8).contains(&bits) || n == 0 {
                return Err(invalid(at, "invalid final bit count"));
            }
            r.take(n)?;
            totals.words(if n <= ON_HEAP_BINARY_LIMIT {
                2 + n.div_ceil(8)
            } else {
                8
            })?;
        }
        113 => totals.terms(3)?,
        112 => {
            // The Size field is ignored by dec_term; it has historical OTP bugs.
            let header = r.take(4 + 1 + 16 + 4 + 4)?;
            let free = u32::from_be_bytes(header[25..29].try_into().unwrap()) as usize;
            if free > 255 {
                return Err(invalid(at, "fun environment too large"));
            }
            totals.terms(
                4usize
                    .checked_add(free)
                    .ok_or_else(|| invalid(at, "fun too large"))?,
            )?;
            totals.words(
                2usize
                    .checked_add(free)
                    .ok_or_else(|| invalid(at, "fun too large"))?,
            )?;
        }
        117 => return Err(DecodeError::UnknownTag { tag, offset: at }),
        121 => {
            let hash = r.u32()?;
            let term_start = r.at;
            if local_hash.is_some() {
                return Err(invalid(at, "nested LOCAL_EXT"));
            }
            *local_hash = Some((hash, term_start));
            *local_term_end = (*totals.terms)
                .checked_sub(1)
                .ok_or_else(|| invalid(at, "term counter underflow"))?;
            totals.terms(1)?;
        }
        67 => {
            let n = r.u32()? as usize;
            let words = 2usize
                .checked_mul(n)
                .and_then(|fields| fields.checked_add(8))
                .ok_or_else(|| invalid(at, "record too large"))?;
            r.take(1)?;
            totals.words(words)?;
            if n > 0 {
                totals.words(n + 1)?;
            }
            totals.terms(2)?;
            totals.terms(n)?;
            totals.terms(n)?;
        }
        _ => return Err(DecodeError::UnknownTag { tag, offset: at }),
    }
    Ok(())
}

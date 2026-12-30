//! The hash of a `LOCAL_EXT` block: the node hash that tells this runtime's bytes from others,
//! `LocalHash`, and the incremental walks over a flat buffer and over an I/O vector.
//!
//! Port of erts/emulator/beam/erl_term_hashing.c (erts_block_hash, erts_iov_block_hash) and
//! erts/emulator/beam/external.c (erts_late_init_external), OTP-29.1.1.

use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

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
#[inline]
fn local_node_hash() -> u32 {
    LOCAL_NODE_HASH.load(AtomicOrdering::Relaxed)
}

/// The state of the hash of a `LOCAL_EXT` block. Beyond erts (docs/runtime/local-external-hash.md):
/// the hash tells whether this runtime made the bytes, so no other runtime computes it, and one
/// multiplication takes the 12 bytes that `erts_block_hash` mixes in 36 dependent operations.
#[derive(Clone, Copy)]
struct LocalHash(u64);

impl LocalHash {
    /// Bytes of one step, as in `erts_block_hash`, whose callers count work in it.
    const BLOCK: usize = 12;
    const BLOCK_KEY: u64 = 0xa076_1d64_78bd_642f;
    const FINAL_KEY: u64 = 0xe703_7ed1_a0b4_28db;

    fn new(initial: u32) -> Self {
        Self(Self::FINAL_KEY ^ u64::from(initial))
    }

    /// Both halves of the product of the state with the first word and the key with the second,
    /// which leaves the high half of the key nonzero.
    #[inline(always)]
    fn mix(self, block: &[u8; Self::BLOCK], key: u64) -> Self {
        let (words, last) = block.split_at(8);
        let words = u64::from_le_bytes(words.try_into().expect("eight bytes"));
        let last = u32::from_le_bytes(last.try_into().expect("four bytes"));
        let product = u128::from(self.0 ^ words) * u128::from(key ^ u64::from(last));
        Self(product as u64 ^ (product >> 64) as u64)
    }

    #[inline(always)]
    fn block(&mut self, block: &[u8; Self::BLOCK]) {
        *self = self.mix(block, Self::BLOCK_KEY);
    }

    /// The hash of a block of `length` bytes whose last ones, fewer than 12, are `rest`.
    #[inline(always)]
    fn finish(self, rest: &[u8], length: usize) -> u32 {
        let mut block = [0u8; Self::BLOCK];
        block[..rest.len()].copy_from_slice(rest);
        let key = Self::FINAL_KEY ^ ((length as u64) << 32);
        let Self(hash) = self.mix(&block, key);
        (hash ^ (hash >> 32)) as u32
    }
}

/// Incremental block hash used by `LOCAL_EXT`.
// Port of erts_block_hash_init/erts_block_hash in
// erts/emulator/beam/erl_term_hashing.c:450-577, OTP-29.1.1.
pub struct BlockHashWalk {
    state: LocalHash,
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
            state: LocalHash::new(initial),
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
            self.state.block(chunk);
        }
        self.cursor = end;
        if yields {
            return (false, full);
        }

        let remaining_bytes = &bytes[self.cursor..];
        self.cursor = self.length;
        self.hash = Some(self.state.finish(remaining_bytes, self.length));
        (true, full + remaining_bytes.len())
    }
}

/// `ErtsIovBlockHashState`: the block hash of an I/O vector, equal to [`BlockHashWalk`] over
/// the flattened bytes.
// Port of erts/emulator/beam/erl_term_hashing.c (erts_iov_block_hash_init,
// erts_iov_block_hash), OTP-29.1.1.
pub(super) struct IovBlockHashWalk {
    state: LocalHash,
    /// `state->iov`: the first element hashed.
    first: usize,
    tot_len: usize,
    vix: usize,
    ix: usize,
}

impl IovBlockHashWalk {
    /// `erts_iov_block_hash_init(&state, &iov[first], vlen - first, local_node_hash)`.
    pub(super) fn local(first: usize) -> Self {
        Self {
            state: LocalHash::new(local_node_hash()),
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
            self.state.block(chunk);
        }
    }

    /// `erts_iov_block_hash` with `*sizep = size` over `iov[first..vlen]` of the encoder's
    /// I/O vector, whose element `ix` has the bytes `iov(ix)`: the hash when done, and the bytes
    /// hashed.
    pub(super) fn step<'a>(
        &mut self,
        iov: impl Fn(usize) -> &'a [u8],
        vlen: usize,
        size: usize,
    ) -> (Option<u32>, usize) {
        const N: usize = 12;
        let first = self.first;
        let iov = |vix: usize| iov(first + vix);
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
                            // All bytes collected. erts has `no_final_bytes = bsz`, those of
                            // the last element only: when several elements hold the last bytes,
                            // the hash is not the one of the flat bytes, and the node refuses
                            // the term that it wrote.
                            final_len = bix;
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
        let hash = self.state.finish(&buf[..final_len], self.tot_len);
        (Some(hash), cix)
    }
}

#[inline]
fn block_hash(bytes: &[u8], initial: u32) -> u32 {
    let mut state = LocalHash::new(initial);
    let (chunks, rest) = bytes.as_chunks::<{ LocalHash::BLOCK }>();
    for chunk in chunks {
        state.block(chunk);
    }
    state.finish(rest, bytes.len())
}

// Port of erts/emulator/beam/external.c:4046-4105, OTP-29.1.1.
#[inline]
pub fn local_term_hash(bytes: &[u8]) -> u32 {
    block_hash(bytes, local_node_hash())
}

#[cfg(test)]
mod block_hash_tests {
    use super::{BlockHashWalk, IovBlockHashWalk, LocalHash, block_hash};

    fn bytes(len: usize) -> Vec<u8> {
        (0..len).map(|ix| (ix * 37 + 11) as u8).collect()
    }

    #[test]
    fn walk_with_any_budget_gives_the_hash_of_the_block() {
        for len in 0..90 {
            let block = bytes(len);
            for budget in 1..40 {
                let mut walk = BlockHashWalk::new(len, 7);
                while !walk.step(&block, budget).0 {}
                assert_eq!(
                    walk.hash(),
                    Some(block_hash(&block, 7)),
                    "{len} by {budget}"
                );
            }
        }
    }

    #[test]
    fn every_bit_the_length_and_the_seed_change_the_hash() {
        for len in 0..40 {
            let block = bytes(len);
            let mut seen = std::collections::HashSet::from([block_hash(&block, 7)]);
            for bit in 0..len * 8 {
                let mut other = block.clone();
                other[bit / 8] ^= 1 << (bit % 8);
                assert!(seen.insert(block_hash(&other, 7)), "{len} bytes, bit {bit}");
            }
            let mut longer = block.clone();
            longer.push(0);
            assert!(seen.insert(block_hash(&longer, 7)));
            for seed in [0, 6, 8, 0x8000_0007] {
                assert_ne!(block_hash(&block, seed), block_hash(&block, 7));
            }
        }
    }
    /// The hash of `iov[first..]`, `size` bytes in a step, after a check of the steps.
    fn iov_hash(iov: &[&[u8]], first: usize, size: usize) -> u32 {
        let total: usize = iov[first..].iter().map(|bytes| bytes.len()).sum();
        let mut walk = IovBlockHashWalk {
            state: LocalHash::new(7),
            first,
            tot_len: 0,
            vix: 0,
            ix: 0,
        };
        let mut hashed = 0;
        loop {
            let (hash, step) = walk.step(|ix| iov[ix], iov.len(), size);
            hashed += step;
            if let Some(hash) = hash {
                assert_eq!(hashed, total);
                return hash;
            }
            assert_eq!(step, size - size % LocalHash::BLOCK + LocalHash::BLOCK);
        }
    }

    /// Every length up to 40 cut at every two places: elements of no byte, the last bytes in one,
    /// two or three elements, and a step that ends at each of them.
    #[test]
    fn an_io_vector_has_the_hash_of_its_flat_bytes_for_every_cut() {
        for len in 0..=40 {
            let block = bytes(len);
            let flat = block_hash(&block, 7);
            for a in 0..=len {
                for b in a..=len {
                    let iov = [&[1, 2, 3][..], &block[..a], &block[a..b], &block[b..]];
                    for size in [0, 11, 12, 13, 24, 1000] {
                        assert_eq!(iov_hash(&iov, 1, size), flat, "{len} at {a}, {b} by {size}");
                    }
                }
            }
        }
    }

    /// The last bytes in up to 11 elements, with elements of no byte between them.
    #[test]
    fn an_io_vector_of_short_elements_has_the_hash_of_its_flat_bytes() {
        for len in 1..=60 {
            let block = bytes(len);
            let flat = block_hash(&block, 7);
            for piece in 1..=13 {
                for empty in [false, true] {
                    let mut iov: Vec<&[u8]> = Vec::new();
                    for bytes in block.chunks(piece) {
                        iov.push(bytes);
                        if empty {
                            iov.push(&[]);
                        }
                    }
                    for size in [0, 12, 30, 1000] {
                        assert_eq!(iov_hash(&iov, 0, size), flat, "{len} in {piece} by {size}");
                    }
                }
            }
        }
    }
}

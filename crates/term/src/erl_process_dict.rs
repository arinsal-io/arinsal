//! The process dictionary hash table `p->dictionary` points at: its block, hashing and
//! lookup. The BIFs that change it are in the VM.
//!
//! Port of erts/emulator/beam/erl_process_dict.c and erl_process_dict.h, OTP-29.1.1.

use crate::{Term, exact_eq};

#[allow(unsafe_code)]
pub mod raw;
pub use raw::ProcDict;
use raw::{cons, pair};

/// `ProcDict *`'s fixed part; see [`raw::ProcDictHeader`].
pub use raw::ProcDictHeader;

/// `is_list`: a bucket that is a collision list.
// Port of erl_term.h (is_list, is_boxed), OTP-29.1.1. Boxed buckets are always pairs.
#[inline]
pub fn is_list(term: Term) -> bool {
    term.tagged_word() & 3 == 1
}

/// `is_boxed`: a bucket that is one key-value pair.
#[inline]
pub fn is_boxed(term: Term) -> bool {
    term.tagged_word() & 3 == 2
}

/// `MAKE_HASH`: the hash of a dictionary key.
// Port of erl_process_dict.c (MAKE_HASH), OTP-29.1.1.
#[inline]
pub fn make_hash(key: Term) -> u64 {
    let word = key.tagged_word();
    if word & 15 == 15 {
        word >> 4
    } else if let Some(atom) = key.as_atom() {
        u64::from(atom.0)
    } else {
        crate::internal_hash(key)
    }
}

impl ProcDict {
    /// `pd_hash_value_to_ix`: the bucket of `hash` under linear hashing.
    // Port of erl_process_dict.c (pd_hash_value_to_ix), OTP-29.1.1.
    #[inline]
    pub fn bucket_index_for_hash(&self, hash: u64) -> usize {
        let header = self.header();
        let mask = u64::from(header.size_mask);
        let high = hash & mask;
        let index = if high >= u64::from(header.used_slots) {
            hash & (mask >> 1)
        } else {
            high
        };
        u32::try_from(index).expect("index is masked by sizeMask") as usize
    }

    /// Look up the dictionary key for a local BIF, native instruction or process inspection.
    // Port of erl_process_dict.c (erts_pd_hash_get), OTP-29.1.1.
    #[inline]
    pub fn get(&self, key: Term) -> Option<Term> {
        self.get_with_hash(key, make_hash(key))
    }

    /// `pd_hash_get_with_hval`: the value of `key`, whose hash is `hash`.
    // Port of erl_process_dict.c (pd_hash_get_with_hval), OTP-29.1.1.
    #[inline]
    pub fn get_with_hash(&self, key: Term, hash: u64) -> Option<Term> {
        let bucket = self.buckets()[self.bucket_index_for_hash(hash)];
        if is_boxed(bucket) {
            let (stored_key, value) = pair(bucket);
            return exact_eq(stored_key, key).then_some(value);
        }
        let mut cell = bucket;
        while cell != Term::NIL {
            let (tuple, next) = cons(cell);
            let (stored_key, value) = pair(tuple);
            if exact_eq(stored_key, key) {
                return Some(value);
            }
            cell = next;
        }
        None
    }

    /// The number of live key-value tuples.
    pub fn num_elements(&self) -> usize {
        self.header().num_elements
    }

    /// The key-value tuples in `pd_hash_get_all` order.
    // Port of the ascending bucket and head-to-tail list traversal in pd_hash_get_all.
    pub fn tuples(&self) -> impl Iterator<Item = Term> + '_ {
        self.buckets().iter().copied().flat_map(|mut bucket| {
            std::iter::from_fn(move || {
                if is_list(bucket) {
                    let (tuple, next) = cons(bucket);
                    bucket = next;
                    Some(tuple)
                } else if bucket != Term::NIL {
                    Some(std::mem::replace(&mut bucket, Term::NIL))
                } else {
                    None
                }
            })
        })
    }
}

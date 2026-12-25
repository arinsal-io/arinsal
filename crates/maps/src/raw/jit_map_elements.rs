//! `beam_jit_get_map_elements`: the JIT's `get_map_elements` instruction helper over flatmaps and HAMTs.
//!
//! Port of erts/emulator/beam/jit/beam_jit_common.cpp (`beam_jit_get_map_elements`), OTP-29.1.1.

use super::{hashmap_get_ptr, read_get_ptr, read_word};
use crate::FLATMAP_HEADER_WORDS;
use arinsal_term::raw::term_from_bits;
use arinsal_term::{Term, exact_eq, internal_hash};

/// Gets map elements from loader triplets and writes them into the compiled destinations.
/// BeamAsm supplies a live map and at least one loader triplet, with destinations in `reg`
/// and `stack`.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:706-767 (beam_jit_get_map_elements), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_get_map_elements(
    map: Term,
    reg: *mut Term,
    stack: *mut Term,
    mut n: u64,
    mut fs: *mut u64,
) -> u64 {
    if map.is_flatmap() {
        // SAFETY: the flatmap is live and no collection takes place in this operation.
        let mp = unsafe { map.raw_ptr() };
        let mut size = read_word(mp, 1);
        if size == 0 {
            return 0;
        }
        // SAFETY: the validated map's key tuple stays live with it.
        let mut keys = unsafe { term_from_bits(read_word(mp, 2)).raw_ptr() }.wrapping_add(1);
        let mut values = mp.wrapping_add(FLATMAP_HEADER_WORDS);
        while size != 0 {
            if exact_eq(
                term_from_bits(read_word(fs, 0)),
                term_from_bits(read_word(keys, 0)),
            ) {
                put_term_reg(
                    term_from_bits(read_word(values, 0)),
                    read_word(fs, 1),
                    reg,
                    stack,
                );
                n -= 1;
                fs = fs.wrapping_add(3);
                if n == 0 {
                    return 1;
                }
            }
            keys = keys.wrapping_add(1);
            values = values.wrapping_add(1);
            size -= 1;
        }
        return 0;
    }

    debug_assert!(map.is_hashmap_head());
    while n != 0 {
        let hash = read_word(fs, 2);
        let key = term_from_bits(read_word(fs, 0));
        debug_assert_eq!(hash, internal_hash(key));
        let Some(value) = hashmap_get_ptr(map, key, hash) else {
            return 0;
        };
        put_term_reg(read_get_ptr(value), read_word(fs, 1), reg, stack);
        fs = fs.wrapping_add(3);
        n -= 1;
    }
    1
}

// Port of erts/emulator/beam/beam_common.h:135-149 (PUT_TERM_REG), OTP-29.1.1.
#[inline(always)]
fn put_term_reg(value: Term, descriptor: u64, reg: *mut Term, stack: *mut Term) {
    const LOADER_X_REG: u64 = 0x3;
    const LOADER_Y_REG: u64 = 0x7;
    let index = usize::try_from(descriptor >> 4).unwrap();
    match descriptor & 0xf {
        LOADER_X_REG => {
            // SAFETY: the loader encodes an in-bounds X register in reg.
            unsafe { reg.wrapping_add(index).write(value) };
        }
        LOADER_Y_REG => {
            // SAFETY: the loader encodes an in-bounds Y register on the stack.
            unsafe { stack.wrapping_add(index).write(value) };
        }
        _ => debug_assert!(false, "invalid map element destination"),
    }
}

//! `heap_dump` and its helpers: one line per heap object, Binaries collected for `=binary`.
// Port of erts/emulator/beam/erl_process_dump.c (heap_dump, dump_sub_bitstring, dump_bin_ref,
// dump_binaries, dump_heap_bitstring, dump_externally), OTP-29.1.1.

use super::erl_bits::*;
use super::erl_term::*;
use super::{DeepDump, dump_element, dump_port, raw};

impl DeepDump {
    /// `heap_dump(to, to_arg, x)`: every object `x` reaches that this dump has not visited,
    /// one line each. A visited object is marked with `OUR_NIL`, and the way back is threaded
    /// through the objects' own words (no stack).
    // Port of erts/emulator/beam/erl_process_dump.c (heap_dump), OTP-29.1.1.
    pub(super) fn heap_dump(&mut self, to: &mut impl std::io::Write, mut x: u64) {
        if is_immed(x) || arinsal_term::is_cp(x) {
            return;
        }
        let mut last = OUR_NIL;
        let mut next = raw::addr_of(&mut last);

        while x != OUR_NIL {
            if arinsal_term::is_cp(x) {
                next = x as usize;
            } else if is_list(x) {
                let ptr = (x - 1) as usize;
                if raw::term(x).is_literal() {
                    self.mark_literal(ptr);
                } else if raw::word(ptr) != OUR_NIL {
                    let _ = write!(to, "{ptr:X}:l");
                    dump_element(to, raw::word(ptr));
                    let _ = to.write_all(b"|");
                    dump_element(to, raw::word(ptr + W));
                    let _ = to.write_all(b"\n");
                    if is_immed(raw::word(ptr + W)) {
                        raw::set_word(ptr + W, SMALL_ZERO);
                    }
                    x = raw::word(ptr);
                    raw::set_word(ptr, next as u64);
                    next = ptr + W;
                    continue;
                }
            } else if is_boxed(x) {
                let ptr = (x - 2) as usize;
                let hdr = raw::word(ptr);
                if raw::term(x).is_literal() {
                    self.mark_literal(ptr);
                } else if hdr != OUR_NIL {
                    let _ = write!(to, "{ptr:X}:");
                    if hdr & TAG_HEADER_MASK == 0 {
                        // is_arity_value(hdr)
                        let arity = (hdr >> HEADER_ARITY_OFFS) as usize;
                        let _ = write!(to, "t{arity:X}:");
                        for i in 1..=arity {
                            let elem = ptr + i * W;
                            dump_element(to, raw::word(elem));
                            if is_immed(raw::word(elem)) {
                                raw::set_word(elem, SMALL_ZERO);
                            }
                            if i < arity {
                                let _ = to.write_all(b",");
                            }
                        }
                        let _ = to.write_all(b"\n");
                        if arity == 0 {
                            raw::set_word(ptr, OUR_NIL);
                        } else {
                            x = raw::word(ptr + arity * W);
                            raw::set_word(ptr, next as u64);
                            next = ptr + (arity - 1) * W;
                            continue;
                        }
                    } else if hdr == HEADER_FLONUM {
                        dump_float(to, raw::word(ptr + W));
                        raw::set_word(ptr, OUR_NIL);
                    } else if hdr & (TAG_HEADER_MASK - BIG_SIGN_BIT) == TAG_HEADER_POS_BIG {
                        let _ = to.write_all(b"B");
                        let _ = to.write_all(&crate::natives::sys::printf_t(raw::term(x), -1));
                        let _ = to.write_all(b"\n");
                        raw::set_word(ptr, OUR_NIL);
                    } else if hdr & BITSTRING_TAG_MASK == TAG_HEADER_HEAP_BITS {
                        let bits = erts_get_bitstring_ref(x);
                        match bits.br {
                            Some(br) => {
                                if raw::term(bits.br_flags | br as u64).is_literal() {
                                    self.mark_literal(br);
                                }
                                self.dump_sub_bitstring(to, &bits, br);
                            }
                            None => dump_heap_bitstring(to, &bits),
                        }
                        raw::set_word(ptr, OUR_NIL);
                    } else if hdr == HEADER_BIN_REF {
                        self.dump_bin_ref(to, ptr);
                        raw::set_word(ptr, OUR_NIL);
                    } else if hdr & TAG_HEADER_MASK == TAG_HEADER_EXTERNAL_PID {
                        let _ = to.write_all(b"P");
                        let _ = to.write_all(&crate::natives::sys::printf_t(raw::term(x), -1));
                        let _ = to.write_all(b"\n");
                        raw::set_word(ptr, OUR_NIL);
                    } else if hdr & TAG_HEADER_MASK == TAG_HEADER_EXTERNAL_PORT {
                        dump_port(to, x);
                        let _ = to.write_all(b"\n");
                        raw::set_word(ptr, OUR_NIL);
                    } else if hdr & TAG_HEADER_MASK == MAP_SUBTAG {
                        if is_flatmap_header(hdr) {
                            // flatmap_t: `thing_word`, `size`, `keys`, then the values.
                            let map_size = raw::word(ptr + W) as usize;
                            let keys = ptr + 2 * W;
                            let values = ptr + 3 * W;
                            let _ = write!(to, "Mf{map_size:X}:");
                            dump_element(to, raw::word(keys));
                            let _ = to.write_all(b":");
                            for i in 0..map_size {
                                let value = values + i * W;
                                dump_element(to, raw::word(value));
                                if is_immed(raw::word(value)) {
                                    raw::set_word(value, SMALL_ZERO);
                                }
                                if i + 1 < map_size {
                                    let _ = to.write_all(b",");
                                }
                            }
                            let _ = to.write_all(b"\n");
                            raw::set_word(ptr, OUR_NIL);
                            x = raw::word(keys);
                            if map_size != 0 {
                                raw::set_word(keys, next as u64);
                                next = values + (map_size - 1) * W;
                            }
                            continue;
                        }
                        let (nodes, sz) = hashmap_print_head(to, ptr, hdr);
                        raw::set_word(ptr, OUR_NIL);
                        for i in 0..sz {
                            let node = nodes + i * W;
                            dump_element(to, raw::word(node));
                            if is_immed(raw::word(node)) {
                                raw::set_word(node, SMALL_ZERO);
                            }
                            if i + 1 < sz {
                                let _ = to.write_all(b",");
                            }
                        }
                        let _ = to.write_all(b"\n");
                        x = raw::word(nodes);
                        raw::set_word(nodes, next as u64);
                        next = nodes + sz.wrapping_sub(1).wrapping_mul(W);
                        continue;
                    } else {
                        // "All other we dump in the external term format."
                        dump_externally(to, x);
                        let _ = to.write_all(b"\n");
                        raw::set_word(ptr, OUR_NIL);
                    }
                }
            }
            x = raw::word(next);
            raw::set_word(next, OUR_NIL);
            next -= W;
        }
    }

    /// `dump_sub_bitstring(to, to_arg, br_flags, br, base, offset, size)`: a bitstring over
    /// a BinRef, in the old sub-binary format (byte offset and byte size).
    // Port of erts/emulator/beam/erl_process_dump.c (dump_sub_bitstring), OTP-29.1.1.
    pub(super) fn dump_sub_bitstring(
        &mut self,
        to: &mut impl std::io::Write,
        bits: &BitstringRef,
        br: usize,
    ) {
        let binary = raw::word(br + W) as usize;
        self.note_binary(binary);
        let (offset, size) = (bits.offset >> 3, bits.size >> 3);
        if raw::word(br) == HEADER_BIN_REF {
            let _ = writeln!(to, "Yc{binary:X}:{offset:X}:{size:X}");
        } else {
            let br_term = br as u64 | bits.br_flags;
            let _ = writeln!(to, "Ys{br_term:X}:{offset:X}:{size:X}");
        }
    }

    /// `dump_bin_ref(to, to_arg, br)`: the Binary of a BinRef as it is.
    // Port of erts/emulator/beam/erl_process_dump.c (dump_bin_ref), OTP-29.1.1.
    pub(super) fn dump_bin_ref(&mut self, to: &mut impl std::io::Write, br: usize) {
        let binary = raw::word(br + W) as usize;
        self.note_binary(binary);
        let orig_bytes = binary + BINARY_ORIG_BYTES;
        let orig_size = raw::word(binary + BINARY_ORIG_SIZE);
        let _ = writeln!(to, "Yc{binary:X}:{orig_bytes:X}:{orig_size:X}");
    }

    /// The first visit of a Binary takes its count (`refc` set to 0) and links it into
    /// `all_binaries` through `intern.flags`.
    // Port of erts/emulator/beam/erl_process_dump.c (dump_sub_bitstring, dump_bin_ref),
    // OTP-29.1.1.
    pub(super) fn note_binary(&mut self, binary: usize) {
        if raw::binary_refc_xchg_zero(binary) > 0 {
            raw::set_word(binary, self.all_binaries as u64);
            self.all_binaries = binary;
        }
    }

    /// `dump_binaries(to, to_arg, all_binaries)`: one `=binary` section per Binary met.
    // Port of erts/emulator/beam/erl_process_dump.c (dump_binaries), OTP-29.1.1.
    pub(super) fn dump_binaries(&self, to: &mut impl std::io::Write) {
        let mut current = self.all_binaries;
        while current != 0 {
            let size = raw::word(current + BINARY_ORIG_SIZE) as i64;
            let _ = writeln!(to, "=binary:{current:X}");
            let _ = write!(to, "{size:X}:");
            crate::r#break::erts_print_base64(
                to,
                raw::bytes(current + BINARY_ORIG_BYTES, size as usize),
            );
            let _ = to.write_all(b"\n");
            current = raw::word(current) as usize;
        }
    }
}

/// The hashmap header line of `heap_dump` and `dump_module_literals`: `Mh` with the map size
/// and the node count of a head, `Mn` with the node count of an inner node. Returns the
/// address of the first node word and the node count.
// Port of erts/emulator/beam/erl_process_dump.c (heap_dump, dump_module_literals: the
// MAP_HEADER_TYPE switch), OTP-29.1.1.
pub(super) fn hashmap_print_head(
    to: &mut impl std::io::Write,
    ptr: usize,
    hdr: u64,
) -> (usize, usize) {
    let nodes = ptr + W;
    match map_header_type(hdr) {
        MAP_HEADER_TAG_HAMT_HEAD_ARRAY => {
            let _ = write!(to, "Mh{:X}:{:X}:", raw::word(ptr + W), 16);
            (nodes + W, 16)
        }
        MAP_HEADER_TAG_HAMT_HEAD_BITMAP => {
            let sz = map_header_bitcount(hdr);
            let _ = write!(to, "Mh{:X}:{sz:X}:", raw::word(ptr + W));
            (nodes + W, sz)
        }
        MAP_HEADER_TAG_HAMT_NODE_BITMAP => {
            let sz = map_header_bitcount(hdr);
            let _ = write!(to, "Mn{sz:X}:");
            (nodes, sz)
        }
        _ => (nodes, 0),
    }
}

/// The `F` line of a float: `sys_double_to_chars` (`%.20e`) and its length.
// Port of erts/emulator/beam/erl_process_dump.c (heap_dump: HEADER_FLONUM), OTP-29.1.1.
pub(super) fn dump_float(to: &mut impl std::io::Write, bits: u64) {
    let mut buffer = arinsal_float::FloatBuffer::uninit();
    // sys_double_to_chars(f, sbuf, 31): SYS_DEFAULT_FLOAT_DECIMALS.
    let text = arinsal_float::sys_double_to_chars_ext(f64::from_bits(bits), &mut buffer, 20)
        .unwrap_or_default();
    let _ = write!(to, "F{:X}:", text.len());
    let _ = to.write_all(text);
    let _ = to.write_all(b"\n");
}

/// `dump_heap_bitstring(to, to_arg, base, offset, size)`: the whole bytes, base64.
// Port of erts/emulator/beam/erl_process_dump.c (dump_heap_bitstring), OTP-29.1.1.
pub(super) fn dump_heap_bitstring(to: &mut impl std::io::Write, bits: &BitstringRef) {
    let size = (bits.size >> 3) as usize;
    let _ = write!(to, "Yh{size:X}:");
    crate::r#break::erts_print_base64(
        to,
        raw::bytes(bits.base + (bits.offset >> 3) as usize, size),
    );
    let _ = to.write_all(b"\n");
}

/// `dump_externally(to, to_arg, term)`: `E`, the size and the base64 of the external format.
/// A fun's environment is set to NIL first: it may hold objects already dumped.
// Port of erts/emulator/beam/erl_process_dump.c (dump_externally), OTP-29.1.1.
pub(super) fn dump_externally(to: &mut impl std::io::Write, term: u64) {
    let ptr = (term - 2) as usize;
    let hdr = raw::word(ptr);
    if hdr & HEADER_SUBTAG_MASK == FUN_SUBTAG {
        // ErlFunThing: `thing_word`, `entry`, `env[]`.
        let env_size = ((hdr >> FUN_HEADER_ENV_SIZE_OFFS) & 0xff) as usize;
        for i in 0..env_size {
            raw::set_word(ptr + (2 + i) * W, arinsal_term::Term::NIL.word());
        }
    }
    // erts_encode_ext(term, &p) with the default flags of term_to_binary/1.
    let ext = arinsal_external::encode_term_to_binary(raw::term(term)).unwrap_or_default();
    let _ = write!(to, "E{:X}:", ext.len());
    crate::r#break::erts_print_base64(to, &ext);
}

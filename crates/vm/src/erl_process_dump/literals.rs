//! The literal areas and persistent terms of a crash dump: `=persistent_terms` and `=literals`.
// Port of erts/emulator/beam/erl_process_dump.c (init_literal_areas, mark_literal, dump_literals,
// dump_persistent_terms, dump_module_literals), OTP-29.1.1.

use super::erl_bits::erts_get_bitstring_ref;
use super::erl_term::*;
use super::heap_dump::{dump_externally, dump_float, dump_heap_bitstring, hashmap_print_head};
use super::{DeepDump, dump_element, dump_element_nl, raw};
use crate::erl_printf::{erts_print, erts_printf_buf};

impl DeepDump {
    /// `init_literal_areas()`: the literal areas of the current and old code of every
    /// module, their `off_heap` cleared, sorted by address.
    // Port of erts/emulator/beam/erl_process_dump.c (init_literal_areas), OTP-29.1.1.
    pub(super) fn init_literal_areas(&mut self) {
        let code_ix = crate::code_ix::erts_active_code_ix();
        let areas = crate::code_ix::raw::RANGES.dump_lit_areas();
        let mut num_lit_areas = 0;
        for i in 0..crate::module::module_code_size(code_ix) {
            let Some(modp) = crate::module::module_code(i, code_ix) else {
                continue;
            };
            for inst in [modp.curr(), modp.old()].into_iter().flatten() {
                if inst.code_length() > 0 {
                    let area = crate::code_ix::raw::code_header_literal_area(inst.code_hdr());
                    if area != 0 {
                        areas[num_lit_areas] = area;
                        num_lit_areas += 1;
                    }
                }
            }
        }
        self.lit_areas = &mut areas[..num_lit_areas];
        for &area in self.lit_areas.iter() {
            // `lit_areas[i]->off_heap = 0`.
            raw::set_word(area, 0);
        }
        self.lit_areas.sort_unstable();
    }

    /// `mark_literal(ptr)`: flag the module or persistent literal area holding `ptr` for
    /// `dump_literals`.
    // Port of erts/emulator/beam/erl_process_dump.c (mark_literal, search_areas), OTP-29.1.1.
    pub(super) fn mark_literal(&self, ptr: usize) {
        let search = |areas: &[usize]| {
            areas
                .binary_search_by(|&area| {
                    // ErtsLiteralArea: `off_heap`, `end`, then `start[]`.
                    let start = area + 2 * W;
                    let end = raw::word(area + W) as usize;
                    if ptr < start {
                        std::cmp::Ordering::Greater
                    } else if end <= ptr {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .ok()
                .map(|ix| areas[ix])
        };
        // "If the literal was created by native code, this search will not find it".
        if let Some(area) = search(self.lit_areas).or_else(|| search(self.persistent_areas)) {
            raw::set_word(area, 1);
        }
    }

    /// `dump_literals(to, to_arg)`: the global literal areas, the module literal areas a
    /// dumped term reached, and every persistent term area.
    // Port of erts/emulator/beam/erl_process_dump.c (dump_literals), OTP-29.1.1.
    pub(super) fn dump_literals(&mut self, to: &mut impl std::io::Write) {
        erts_printf_buf(to, b"=literals\n");
        let mut area = arinsal_term::global_literal_iterate_area(None);
        while let Some((start, end)) = area {
            self.dump_module_literals(to, start, end);
            area = arinsal_term::global_literal_iterate_area(Some(start));
        }
        for i in 0..self.lit_areas.len() {
            let area = self.lit_areas[i];
            if raw::word(area) != 0 {
                self.dump_module_literals(to, area + 2 * W, raw::word(area + W) as usize);
            }
        }
        for i in 0..self.persistent_areas.len() {
            let area = self.persistent_areas[i];
            self.dump_module_literals(to, area + 2 * W, raw::word(area + W) as usize);
        }
    }

    /// `dump_persistent_terms(to, to_arg)`: `Key|Value` of every persistent term.
    // Port of erts/emulator/beam/erl_process_dump.c (dump_persistent_terms), OTP-29.1.1.
    pub(super) fn dump_persistent_terms(&self, to: &mut impl std::io::Write) {
        erts_printf_buf(to, b"=persistent_terms\n");
        for &area in self.persistent_areas.iter() {
            // `make_tuple(ap->start)`: the `{Key, Value}` tuple heads the area.
            let tuple = area + 2 * W;
            dump_element(to, raw::word(tuple + W));
            erts_printf_buf(to, b"|");
            dump_element_nl(to, raw::word(tuple + 2 * W));
        }
    }

    /// `dump_module_literals(to, to_arg, lit_area)`: every object of a literal area, in
    /// address order, without marking.
    // Port of erts/emulator/beam/erl_process_dump.c (dump_module_literals), OTP-29.1.1.
    pub(super) fn dump_module_literals(
        &mut self,
        to: &mut impl std::io::Write,
        start: usize,
        end: usize,
    ) {
        let mut htop = start;
        while htop < end {
            let w = raw::word(htop);
            let size = if w & 3 == 0 {
                // TAG_PRIMARY_HEADER
                let term = htop as u64 | 2;
                erts_print!(to, "{htop:X}:");
                if w & TAG_HEADER_MASK == 0 {
                    let arity = (w >> HEADER_ARITY_OFFS) as usize;
                    erts_print!(to, "t{arity:X}:");
                    for i in 1..=arity {
                        dump_element(to, raw::word(htop + i * W));
                        if i < arity {
                            erts_printf_buf(to, b",");
                        }
                    }
                    erts_printf_buf(to, b"\n");
                } else if w == HEADER_FLONUM {
                    dump_float(to, raw::word(htop + W));
                } else if w & (TAG_HEADER_MASK - BIG_SIGN_BIT) == TAG_HEADER_POS_BIG {
                    erts_printf_buf(to, b"B");
                    erts_printf_buf(to, &crate::erl_printf::printf_t(raw::term(term), -1));
                    erts_printf_buf(to, b"\n");
                } else if w & BITSTRING_TAG_MASK == TAG_HEADER_HEAP_BITS {
                    let bits = erts_get_bitstring_ref(term);
                    match bits.br {
                        Some(br) => self.dump_sub_bitstring(to, &bits, br),
                        None => dump_heap_bitstring(to, &bits),
                    }
                } else if w == HEADER_BIN_REF {
                    self.dump_bin_ref(to, htop);
                } else if w & TAG_HEADER_MASK == MAP_SUBTAG {
                    if is_flatmap_header(w) {
                        let map_size = raw::word(htop + W) as usize;
                        let values = htop + 3 * W;
                        erts_print!(to, "Mf{map_size:X}:");
                        dump_element(to, raw::word(htop + 2 * W));
                        erts_printf_buf(to, b":");
                        for i in 0..map_size {
                            dump_element(to, raw::word(values + i * W));
                            if i + 1 < map_size {
                                erts_printf_buf(to, b",");
                            }
                        }
                        erts_printf_buf(to, b"\n");
                    } else {
                        let (nodes, sz) = hashmap_print_head(to, htop, w);
                        for i in 0..sz {
                            dump_element(to, raw::word(nodes + i * W));
                            if i + 1 < sz {
                                erts_printf_buf(to, b",");
                            }
                        }
                        erts_printf_buf(to, b"\n");
                    }
                } else {
                    // "Dump everything else in the external format".
                    dump_externally(to, term);
                    erts_printf_buf(to, b"\n");
                }

                let mut sz = 1 + header_arity(w);
                match w & HEADER_SUBTAG_MASK {
                    FUN_SUBTAG => sz += ((w >> FUN_HEADER_ENV_SIZE_OFFS) & 0xff) as usize,
                    MAP_SUBTAG => {
                        if is_flatmap_header(w) {
                            sz += 1 + raw::word(htop + W) as usize;
                        } else {
                            sz += map_header_bitcount(w);
                        }
                    }
                    _ => {}
                }
                sz
            } else {
                erts_print!(to, "{htop:X}:l");
                dump_element(to, raw::word(htop));
                erts_printf_buf(to, b"|");
                dump_element(to, raw::word(htop + W));
                erts_printf_buf(to, b"\n");
                2
            };
            htop += size * W;
        }
    }
}

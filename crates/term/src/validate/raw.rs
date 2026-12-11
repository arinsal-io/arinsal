//! Raw heap diagnostics corresponding to erts/emulator/beam/erl_gc.c
//! (erts_dbg_check_heap_terms and erts_check_off_heap2), OTP-29.1.1.
use super::{active, area_of, describe, stable_contains, used_areas};
use crate::ProcessHeap;
use crate::raw::{OffHeapHeader, boxed_words};

/// Check the writable-binary structure of the used heap areas and the writable list.
pub fn check_heap_bits_if_active(heap: &ProcessHeap, context: &str) {
    if !active() {
        return;
    }
    let mut areas = used_areas(heap);
    heap.for_each_saved_message_fragment(|words| {
        let start = words.as_ptr() as usize;
        areas.push((
            start,
            start + std::mem::size_of_val(words),
            "message fragment",
        ));
        false
    });
    let literals = crate::literal::literal_area();
    let valid_target = |address: usize| -> Result<&'static str, String> {
        let area = if let Some(area) = area_of(&areas, address) {
            area
        } else if address >= literals.0 && address < literals.1 || stable_contains(address) {
            "literal"
        } else {
            return Err(format!("{address:#x} outside every used heap area"));
        };
        // SAFETY: the address belongs to a live heap or literal area checked above.
        let header = unsafe { (address as *const u64).read() };
        if header & 3 != 0 || !matches!(header & 63, crate::BIN_REF | crate::HEAP_BITS) {
            return Err(format!(
                "{address:#x} ({area}) has header {header:#x}, not BinRef/heap bits"
            ));
        }
        Ok(area)
    };
    for &(start, end, name) in &areas {
        let mut at = start;
        while at < end {
            let object = at as *const u64;
            // SAFETY: this cursor is inside the process's used heap range.
            let word = unsafe { object.read() };
            if word & 3 != 0 {
                at += 8;
                continue;
            }
            let words = if word & 63 == crate::ARITY || word & 63 == crate::RECORD {
                1 + (word >> 6) as usize
            } else {
                boxed_words(crate::Header::from_bits(word), at)
            };
            if word & 63 == crate::SUB_BITS {
                // SAFETY: the live ErlSubBits has an orig word at index four.
                let orig_slot = unsafe { object.add(4) };
                // SAFETY: the object's orig word is initialized.
                let orig = unsafe { orig_slot.read() };
                let result = if orig & 3 != 2 {
                    Err(format!("orig {orig:#x} is not boxed"))
                } else {
                    valid_target(usize::try_from(orig & !7).unwrap())
                };
                match result {
                    Ok(target) if name == "old" && matches!(target, "young" | "fragment") => {
                        panic!(
                            "heap bits validation failed ({context}): old SUB_BITS at {at:#x} \
                             has orig {orig:#x} in {target}\n  {}",
                            describe(heap)
                        );
                    }
                    Ok(_) => {}
                    Err(error) => {
                        // SAFETY: the base flags occupy word one of the live ErlSubBits.
                        let base_slot = unsafe { object.add(1) };
                        // SAFETY: this live object's base word is initialized.
                        let flags = unsafe { base_slot.read() } & 3;
                        panic!(
                            "heap bits validation failed ({context}): SUB_BITS at {at:#x} ({name}) \
                             flags {flags:#x}: {error}\n  {}",
                            describe(heap)
                        );
                    }
                }
            }
            at += words.max(1) * 8;
        }
    }
    if !heap.old_generation_is_closed() {
        panic!(
            "heap bits validation failed ({context}): the old generation points into the \
             young generation\n  {}",
            describe(heap)
        );
    }
    let mut node = heap.abi.wrt_bins;
    let mut count = 0usize;
    while node != 0 {
        let entry = OffHeapHeader::at(node);
        let header = if area_of(&areas, node).is_some() {
            entry.thing_word()
        } else {
            0
        };
        if header & 3 != 0 || header & 63 != crate::BIN_REF {
            panic!(
                "heap bits validation failed ({context}): wrt_bins node {node:#x} #{count} \
                 (area {:?}) has header {header:#x}\n  {}",
                area_of(&areas, node),
                describe(heap)
            );
        }
        node = entry.next();
        count += 1;
    }
}

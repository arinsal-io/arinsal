//! Beyond erts: a region's PC-to-baseline map.
//!
//! erts keeps the invariant that every address that can appear in `c_p->i`, on the Erlang
//! stack, or in `handle_error` lies in `beam_ranges`, so `erts_lookup_function_info`,
//! `erts_find_function_from_pc`, `erts_build_stacktrace`, `process_info`, `erts_debug`, and
//! crash dumps resolve it. [`RegionPcSpan`] extends that invariant to tier-2 region code: it maps
//! any region PC to the baseline instruction it stands for in the owning module instance, so
//! every lookup resolves through the module's own range and line table. The VM publishes each
//! span in the region ranges of a code index (`beam_ranges`), and the span lives in the
//! [`crate::RegionMemory`] it describes, so it is freed with the code.
// Anchors: erts/emulator/beam/beam_ranges.c (find_range, erts_lookup_function_info,
// erts_find_function_from_pc), OTP-29.1.1.

/// One entry in a region's PC map: region offsets `[region_offset, next.region_offset)` map to
/// the baseline instruction at `code_hdr + baseline_offset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcMapEntry {
    /// Byte offset from the start of the region's executable span (`RegionMemory::rx_addr()`).
    pub region_offset: u32,
    /// Byte offset from the owning module instance's `BeamCodeHeader` (`code_hdr`).
    pub baseline_offset: u32,
}

/// A point where a process scheduled out of a region resumes in it: an 8-byte aligned word `jmp
/// rel32` at `region_offset` that stands for the baseline instruction at `code_hdr +
/// baseline_offset`. The state a process leaves there is erts' state at that instruction, so an
/// unlink patches the word into a jump there and moves every `c_p->i` at the point to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionResumePoint {
    /// Byte offset of the word from the start of the region's executable span.
    pub region_offset: u32,
    /// Byte offset of the baseline instruction from the owning `BeamCodeHeader`.
    pub baseline_offset: u32,
}

/// PC-to-baseline mapping for one published tier-2 region `[start, end)`.
#[derive(Clone, Debug)]
pub struct RegionPcSpan {
    /// Executable start address of the region (`RegionMemory::rx_addr()`).
    pub start: usize,
    /// Executable end address of the region (`start + code_size`).
    pub end: usize,
    /// Owning module instance's `BeamCodeHeader` address.
    pub code_hdr: usize,
    /// Fallback baseline PC (`L_entry`) for offsets before the first entry.
    pub baseline_entry: usize,
    /// Entries sorted by `region_offset` ascending.
    pub entries: Box<[PcMapEntry]>,
    /// Where processes scheduled out of the region resume in it.
    pub resume_points: Box<[RegionResumePoint]>,
}

impl RegionPcSpan {
    /// The baseline PC that `pc` stands for when it is one of the region's resume points: the
    /// address `dispatch_return` popped into `c_p->i` there is the baseline continuation, as
    /// erts has it in `c_p->i`. Any other region PC is the region's own code position.
    #[inline]
    pub fn resume_target(&self, pc: usize) -> Option<usize> {
        let off = u32::try_from(pc.checked_sub(self.start)?).ok()?;
        self.resume_points
            .iter()
            .find(|point| point.region_offset == off)
            .map(|point| self.code_hdr + point.baseline_offset as usize)
    }

    /// The baseline instruction for an executing region PC. Use `resume_target` for the
    /// continuation of a process scheduled out at a resume point.
    #[inline]
    pub fn lookup(&self, pc: usize) -> usize {
        debug_assert!(pc >= self.start && pc < self.end);
        let off = (pc - self.start) as u32;
        let idx = self.entries.partition_point(|e| e.region_offset <= off);
        if idx == 0 {
            self.baseline_entry
        } else {
            self.code_hdr + self.entries[idx - 1].baseline_offset as usize
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_pc_span_maps_offsets_to_baseline_instructions() {
        let span = RegionPcSpan {
            start: 0x5000,
            end: 0x5080,
            code_hdr: 0x1000,
            baseline_entry: 0x1040,
            entries: vec![
                PcMapEntry {
                    region_offset: 0x10,
                    baseline_offset: 0x50,
                },
                PcMapEntry {
                    region_offset: 0x30,
                    baseline_offset: 0x80,
                },
            ]
            .into_boxed_slice(),
            resume_points: vec![RegionResumePoint {
                region_offset: 0x30,
                baseline_offset: 0x88,
            }]
            .into_boxed_slice(),
        };
        // Only a resume point stands for its baseline continuation.
        assert_eq!(span.resume_target(0x5030), Some(0x1088));
        assert_eq!(span.resume_target(0x5031), None);
        assert_eq!(span.resume_target(0x4000), None);
        // Offset before first entry falls back to baseline_entry.
        assert_eq!(span.lookup(0x5000), 0x1040);
        assert_eq!(span.lookup(0x500f), 0x1040);
        // Inside first entry range [0x10, 0x30).
        assert_eq!(span.lookup(0x5010), 0x1050);
        assert_eq!(span.lookup(0x502f), 0x1050);
        // Inside second entry range [0x30, 0x80).
        assert_eq!(span.lookup(0x5030), 0x1080);
        assert_eq!(span.lookup(0x507f), 0x1080);
    }
}

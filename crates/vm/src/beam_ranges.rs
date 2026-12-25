//! The code ranges of the loaded modules and the function lookup over them.
//!
//! Port of erts/emulator/beam/beam_ranges.c (`Range`, `erts_update_ranges`,
//! `erts_remove_from_ranges`, `find_range`, `erts_lookup_function_info`, `lookup_loc`,
//! `erts_find_function_from_pc`, `erts_find_next_code_for_line`), OTP-29.1.1. A `Range` spans
//! one module image and starts at its `BeamCodeHeader`; the function table and the line table
//! are read from the header, as erts does. The per-code-index `r[ix]` arrays live in
//! `code_ix` (`start/end_staging_ranges`).

use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering};

use arinsal_term::{ErtsCodeMfa, Term};

use crate::code_ix::raw as hdr;

/// `LINE_INVALID_LOCATION`.
// Port of erts/emulator/beam/beam_code.h:27, OTP-29.1.1.
pub(crate) const LINE_INVALID_LOCATION: u32 = 0;

/// `LOC_FILE(Loc)` / `LOC_LINE(Loc)`.
// Port of erts/emulator/beam/beam_code.h:36-37, OTP-29.1.1.
pub(crate) const fn loc_file(loc: u32) -> usize {
    (loc >> 24) as usize
}
pub(crate) const fn loc_line(loc: u32) -> u32 {
    loc & ((1 << 24) - 1)
}

/// One module's code: `start` is its `BeamCodeHeader`, `end` one past its last byte.
// Port of erts/emulator/beam/beam_ranges.c:33-36 (`Range`), OTP-29.1.1.
#[repr(C)]
pub(crate) struct Range {
    start: usize,
    /// Atomic: a purge sets `end = start` in the active code index (`erts_remove_from_ranges`).
    end: AtomicUsize,
}

impl Range {
    /// Initializes a code range for the staging array.
    // Port of erts/emulator/beam/beam_ranges.c:156-158,215-218, OTP-29.1.1.
    pub(crate) const fn new(start: usize, end: usize) -> Self {
        Self {
            start,
            end: AtomicUsize::new(end),
        }
    }

    /// `RANGE_END(R)`.
    pub(crate) fn end(&self) -> usize {
        self.end.load(Ordering::Relaxed)
    }

    /// The address of the module's `BeamCodeHeader`.
    pub(crate) fn start(&self) -> usize {
        self.start
    }
}

/// `FunctionInfo`: what `erts_lookup_function_info` found for a PC.
// Port of erts/emulator/beam/global.h:964-973, OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct FunctionInfo {
    /// `&ErtsCodeInfo.mfa` of the function, or null.
    pub(crate) mfa: *const ErtsCodeMfa,
    pub(crate) needed: usize,
    /// `MAKE_LOCATION(file, line)`, or `LINE_INVALID_LOCATION`.
    loc: u32,
    /// The module's filename terms (`BeamCodeLineTab.fname_ptr`).
    fname_ptr: MaybeUninit<*const u64>,
}

impl FunctionInfo {
    /// Whether a function was found.
    pub(crate) fn present(&self) -> bool {
        !self.mfa.is_null()
    }

    /// The `ErtsCodeMfa` of a found function.
    pub(crate) fn mfa(&self) -> &'static ErtsCodeMfa {
        crate::natives::raw::code_mfa(self.mfa)
    }

    /// The encoded source location or `LINE_INVALID_LOCATION`.
    pub(crate) fn loc(&self) -> u32 {
        self.loc
    }

    /// The filename term of the location (`fi->fname_ptr[LOC_FILE(fi->loc)]`).
    pub(crate) fn file(&self) -> Term {
        if self.loc == LINE_INVALID_LOCATION {
            return Term::NIL;
        }
        hdr::fname_term(self.fname_ptr, loc_file(self.loc))
    }
}

/// `erts_init_ranges()`: allocates the crash dump's literal area array; `init_load` calls it
/// after `beam_catches_init`.
// Port of erts/emulator/beam/beam_ranges.c:98-114 (erts_init_ranges), OTP-29.1.1.
pub(crate) fn erts_init_ranges() {
    hdr::RANGES.init();
}

/// `erts_update_ranges(code, size)`: adds the module image at `code_hdr` to the staging index.
// Port of erts/emulator/beam/beam_ranges.c:194-219, OTP-29.1.1.
pub(crate) fn erts_update_ranges(staging: &crate::code_ix::Staging, code_hdr: usize, size: usize) {
    staging.add_code_range(Range::new(code_hdr, code_hdr + size));
}

/// `erts_remove_from_ranges(code)`: ends the range of a purged module at its start.
// Port of erts/emulator/beam/beam_ranges.c:221-227, OTP-29.1.1.
pub(crate) fn erts_remove_from_ranges(code_hdr: usize) {
    hdr::RANGES
        .active()
        .find_range(code_hdr)
        .expect("range of purged code")
        .0
        .retire();
}

/// Bytes reserved by the range arrays across all code indexes.
// Port of erts/emulator/beam/beam_ranges.c:231-234 (erts_ranges_sz), OTP-29.1.1.
pub(crate) fn erts_ranges_sz() -> usize {
    hdr::RANGES.size()
}

impl Range {
    /// Marks a purged range dead before its executable span can be reused.
    pub(crate) fn retire(&self) {
        self.end.store(self.start, Ordering::Relaxed);
    }
}

/// Beyond erts: an open staging of the tier-2 region ranges ([`hdr::RegionRanges`]). The caller
/// holds the code modification permission until the commit; dropping it without
/// [`RegionStaging::end`] leaves the published ranges as they are.
pub(crate) struct RegionStaging {
    /// The open stage can only be written by the thread that started it.
    _owner: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// A region staging after [`RegionStaging::end`], published by [`EndedRegionStaging::commit`]
/// after a code barrier (or with thread progress blocked).
#[must_use = "an ended region staging is published by `commit`"]
pub(crate) struct EndedRegionStaging(());

/// Beyond erts: starts staging the tier-2 region ranges, as `erts_start_staging_ranges` the
/// module ranges.
// Shaped as erts/emulator/beam/beam_ranges.c:118-134 (erts_start_staging_ranges), OTP-29.1.1.
pub(crate) fn erts_tier2_start_staging_ranges() -> RegionStaging {
    hdr::RANGES.regions.start_staging();
    RegionStaging {
        _owner: std::marker::PhantomData,
    }
}

impl RegionStaging {
    /// Publishes a tier-2 region's PC map with this staging, so its range becomes visible at
    /// the commit, as a loaded module's does with `erts_update_ranges`.
    pub(crate) fn add_region_range(&self, span: &arinsal_tier2_rt::RegionPcSpan) {
        hdr::RANGES
            .regions
            .push_staging(hdr::RegionRange::new(span));
    }

    /// Adds the live ranges of the published array and orders the staged one.
    // Shaped as erts/emulator/beam/beam_ranges.c:137-180 (erts_end_staging_ranges), OTP-29.1.1.
    pub(crate) fn end(self) -> EndedRegionStaging {
        hdr::RANGES.regions.end_staging();
        EndedRegionStaging(())
    }
}

impl EndedRegionStaging {
    /// Makes the staged ranges the published ones.
    // Shaped as erts/emulator/beam/code_ix.c (erts_commit_staging_code_ix), OTP-29.1.1.
    pub(crate) fn commit(self) {
        hdr::RANGES.regions.commit();
    }
}

/// Beyond erts: maps a tier-2 region PC to the baseline PC it stands for in the owning module
/// instance, or `None` when `pc` is in no published region. Lock-free, as `find_range`.
#[inline]
pub(crate) fn erts_tier2_resolve_pc(pc: usize) -> Option<usize> {
    hdr::RANGES
        .regions
        .active()
        .find_region(pc)
        .map(|range| range.span().lookup(pc))
}

/// Beyond erts: the PC map of the published tier-2 region that contains `pc`. The caller holds
/// the code modification permission, which keeps the region published.
pub(crate) fn erts_tier2_region_span(pc: usize) -> Option<&'static arinsal_tier2_rt::RegionPcSpan> {
    hdr::RANGES
        .regions
        .active()
        .find_region(pc)
        .map(|range| range.span())
}

/// `c_p->i` as erts has it, always module code: a process scheduled out at a region's resume
/// point has there the baseline continuation the point stands for (erts' `dispatch_return`
/// pops it into `c_p->i`), and a region position stored by a fragment the region calls (the
/// garbage collection's return address) stands for the baseline instruction it was emitted
/// for. Every other address is itself. The readers of `c_p->i` go through this, so no region
/// PC reaches `erts_lookup_function_info`, as none reaches the saved stack traces (a region
/// raises at the baseline PC of the instruction).
#[inline]
pub(crate) fn erts_tier2_code_pc(pc: usize) -> usize {
    hdr::RANGES
        .regions
        .active()
        .find_region(pc)
        .map_or(pc, |range| {
            let span = range.span();
            span.resume_target(pc).unwrap_or_else(|| span.lookup(pc))
        })
}

/// Beyond erts: unpublishes the tier-2 region starting at `start`, as `erts_remove_from_ranges`
/// a purged module. The caller holds the code modification permission and frees the region's
/// memory only after a thread-progress round.
pub(crate) fn erts_tier2_remove_from_ranges(start: usize) {
    hdr::RANGES.regions.active().retire_region(start);
}

/// `erts_lookup_function_info(fi, pc, full_info)`: the function containing `pc` in the active
/// code index, with its source location when `full_info`.
// Port of erts/emulator/beam/beam_ranges.c:245-289, OTP-29.1.1.
#[inline]
pub(crate) fn erts_lookup_function_info(
    fi: &mut MaybeUninit<FunctionInfo>,
    pc: usize,
    full_info: bool,
) -> &mut FunctionInfo {
    let fi = erts_set_current_function(fi, std::ptr::null());
    let Some((rp, _)) = hdr::RANGES.active().find_range(pc) else {
        return fi;
    };
    let code_hdr = rp.start;
    if let Some((mfa, index)) = hdr::lookup_function(code_hdr, pc) {
        fi.mfa = mfa;
        if full_info {
            lookup_loc(fi, pc, code_hdr, index);
        }
    }
    fi
}

/// `lookup_loc(fi, pc, code_hdr, idx)`: the location of `pc` in function `idx`.
// Port of erts/emulator/beam/beam_ranges.c:331-363, OTP-29.1.1.
fn lookup_loc(fi: &mut FunctionInfo, pc: usize, code_hdr: usize, idx: usize) {
    let lt = hdr::code_header_line_table(code_hdr);
    if lt == 0 {
        return;
    }
    fi.fname_ptr.write(hdr::line_tab_fname_ptr(lt));
    let (items, first) = hdr::line_tab_function_items(lt, idx);
    let (mut low, mut high) = (0usize, items.len() - 1);
    while high > low {
        let mid = low + (high - low) / 2;
        if pc < items[mid] {
            high = mid;
        } else if pc < items[mid + 1] {
            fi.loc = hdr::line_tab_loc(lt, first + mid);
            if fi.loc == LINE_INVALID_LOCATION {
                return;
            }
            fi.needed += 3 + 2 + 3 + 2;
            return;
        } else {
            low = mid + 1;
        }
    }
}

/// `erts_set_current_function(fi, mfa)`: no source location.
// Port of erts/emulator/beam/beam_ranges.c:288-296, OTP-29.1.1.
pub(crate) fn erts_set_current_function(
    fi: &mut MaybeUninit<FunctionInfo>,
    mfa: *const ErtsCodeMfa,
) -> &mut FunctionInfo {
    fi.write(FunctionInfo {
        mfa,
        needed: 5,
        loc: LINE_INVALID_LOCATION,
        fname_ptr: MaybeUninit::uninit(),
    })
}

/// Beyond erts: the code header and function index of the function containing `pc` in the
/// active code index, as `erts_lookup_function_info` finds them, for the optimizing tier's
/// samples. The caller keeps the code alive (old-code lock of the active index).
pub(crate) fn erts_lookup_code_index(pc: usize) -> Option<(usize, usize)> {
    let (rp, _) = hdr::RANGES.active().find_range(pc)?;
    let code_hdr = rp.start;
    let (_, index) = hdr::lookup_function(code_hdr, pc)?;
    Some((code_hdr, index))
}

/// `erts_find_function_from_pc(pc)`: `{module, function, arity}` of the function containing
/// `pc`, or `None`.
// Port of erts/emulator/beam/beam_ranges.c:301-308, OTP-29.1.1.
#[inline(never)]
pub(crate) fn erts_find_function_from_pc(pc: usize) -> Option<&'static ErtsCodeMfa> {
    let mut fi = MaybeUninit::uninit();
    let fi = erts_lookup_function_info(&mut fi, pc, false);
    fi.present().then(|| fi.mfa())
}

/// Beyond erts (docs/runtime/maps-in-place-update.md): the Y slot of the fun of the threading
/// site whose return address is `ra`, from the site table of the module `ra` lies in.
/// The range end locates its site table pointer after the module's code and data.
#[inline]
pub(crate) fn erts_linear_site(ra: usize) -> Option<u16> {
    let (_, end) = hdr::RANGES.active().find_range(ra)?;
    hdr::code_range_linear_site(end, ra)
}

/// `erts_find_next_code_for_line(code_hdr, line, &start_from)`: the first code address at or
/// after location item `start_from` whose line is `line`.
// Port of erts/emulator/beam/beam_ranges.c:395-452, OTP-29.1.1.
pub(crate) fn erts_find_next_code_for_line(
    code_hdr: usize,
    line: u32,
    start_from: &mut usize,
) -> Option<usize> {
    let lt = hdr::code_header_line_table(code_hdr);
    if lt == 0 {
        return None;
    }
    let num_functions = hdr::code_header_functions(code_hdr).len() - 1;
    let num_lines = hdr::line_tab_item(lt, num_functions, 0).1;
    for i in *start_from..num_lines {
        if loc_line(hdr::line_tab_loc(lt, i)) == line {
            *start_from = i + 1;
            return Some(hdr::line_tab_item(lt, num_functions, i).0);
        }
    }
    *start_from = 0;
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_ix::{erts_code_ix_init, erts_start_staging_code_ix};

    #[test]
    fn native_range_becomes_visible_when_its_code_index_commits() {
        crate::boot::test_init_atoms();
        erts_code_ix_init();
        crate::erl_fun::erts_init_fun_table();
        crate::export::init_export_table();
        arinsal_term::erts_record_init_table();
        crate::module::init_module_table();
        crate::beam_catches::beam_catches_init();
        erts_init_ranges();
        // erl_init.c (erts_init_trace -> init_tracer_nif): a commit clears the tracer cache.
        crate::trace::init_tracer_nif();
        let start = 0x2000;

        // The initial code-index pair is equal during single-threaded startup.
        erts_start_staging_code_ix(0).end().commit();
        let staging = erts_start_staging_code_ix(2);
        staging.add_code_range(Range::new(start + 32, start + 48));
        staging.add_code_range(Range::new(start, start + 16));
        assert!(hdr::RANGES.active().find_range(start).is_none());

        let ended = staging.end();
        assert!(hdr::RANGES.active().find_range(start).is_none());
        ended.commit();
        let ranges = hdr::RANGES.active();
        similar_asserts::assert_eq!(
            ranges
                .find_range(start)
                .map(|(range, end)| (range.start(), end)),
            Some((start, start + 16))
        );
        similar_asserts::assert_eq!(
            ranges
                .find_range(start + 47)
                .map(|(range, end)| (range.start(), end)),
            Some((start + 32, start + 48))
        );
        assert!(ranges.find_range(start + 16).is_none());

        let discarded = start + 64;
        let staging = erts_start_staging_code_ix(1);
        staging.add_code_range(Range::new(discarded, discarded + 16));
        staging.abort();

        let staged = start + 24;
        let staging = erts_start_staging_code_ix(1);
        staging.add_code_range(Range::new(staged, staged + 4));
        staging.end().commit();
        let ranges = hdr::RANGES.active();
        ranges.with(|entries| {
            similar_asserts::assert_eq!(
                entries.iter().map(Range::start).collect::<Vec<_>>(),
                vec![start, staged, start + 32]
            );
        });
        assert!(ranges.find_range(discarded).is_none());
    }

    // A new code image can occupy the span of a retired range. End-staging copies only the
    // live ranges, keeping just the new image at that address.
    #[test]
    fn purge_reload_omits_retired_ranges_at_end_staging() {
        crate::boot::test_init_atoms();
        erts_code_ix_init();
        crate::erl_fun::erts_init_fun_table();
        crate::export::init_export_table();
        arinsal_term::erts_record_init_table();
        crate::module::init_module_table();
        crate::beam_catches::beam_catches_init();
        erts_init_ranges();
        // erl_init.c (erts_init_trace -> init_tracer_nif): a commit clears the tracer cache.
        crate::trace::init_tracer_nif();
        let (start, end) = (0x1000, 0x1100);
        let initial = erts_start_staging_code_ix(1);
        initial.add_code_range(Range::new(start, end));
        initial.end().commit();

        for _ in 0..32 {
            // Starting a code load prepares staging; end-staging copies live active ranges.
            let staging = erts_start_staging_code_ix(1);
            similar_asserts::assert_eq!(
                hdr::RANGES
                    .active()
                    .find_range(start)
                    .map(|(range, _)| range.start()),
                Some(start)
            );
            // Purge removes it before executable memory can be returned to the allocator.
            erts_remove_from_ranges(start);
            assert!(hdr::RANGES.active().find_range(start).is_none());
            // The allocator reuses that span for a reload before this staging commit.
            staging.add_code_range(Range::new(start, end));
            staging.end().commit();

            hdr::RANGES.active().with(|entries| {
                similar_asserts::assert_eq!(entries.len(), 1);
                similar_asserts::assert_eq!((entries[0].start(), entries[0].end()), (start, end));
            });
        }
    }

    /// A module image head with its line table right behind the code header: the
    /// `BeamCodeHeader` and its `functions[]`, then the `BeamCodeLineTab` with its `func_tab[]`,
    /// the location items, the filename terms and `loc_tab`.
    struct CodeHeaderLayout {
        num_functions: usize,
        num_lines: usize,
        num_names: usize,
    }

    impl CodeHeaderLayout {
        fn line_tab(&self) -> usize {
            std::mem::size_of::<arinsal_beamasm::common::beam_code::BeamCodeHeader>()
                + 8 * self.num_functions
        }

        fn func_tab(&self) -> usize {
            self.line_tab() + arinsal_beamasm::common::beam_code::BEAM_CODE_LINE_TAB_HEADER_BYTES
        }

        fn items(&self) -> usize {
            self.func_tab() + (self.num_functions + 1) * 8
        }

        fn fnames(&self) -> usize {
            self.items() + (self.num_lines + 1) * 8
        }

        fn locs(&self) -> usize {
            self.fnames() + self.num_names * 8
        }

        fn total(&self) -> usize {
            (self.locs() + (self.num_lines + 1) * 4).next_multiple_of(64)
        }
    }

    /// A module image head: two functions, three location items.
    fn image() -> (Vec<u64>, usize) {
        use arinsal_beamasm::common::beam_code::BeamCodeHeader;
        let layout = CodeHeaderLayout {
            num_functions: 2,
            num_lines: 3,
            num_names: 1,
        };
        let mut words = vec![0u64; layout.total() / 8];
        let base = words.as_ptr() as usize;
        let word = |words: &mut Vec<u64>, at: usize, value: u64| words[at / 8] = value;
        let head = BeamCodeHeader {
            num_functions: 2,
            line_table: base + layout.line_tab(),
            ..Default::default()
        };
        for (index, value) in head.head_words().into_iter().enumerate() {
            word(&mut words, index * 8, value);
        }
        let functions = std::mem::offset_of!(BeamCodeHeader, functions);
        for (index, address) in [0x1000u64, 0x1100, 0x1200].into_iter().enumerate() {
            word(&mut words, functions + index * 8, address);
        }
        let lt = layout.line_tab();
        word(&mut words, lt, (base + layout.fnames()) as u64);
        words[(lt + 8) / 8] = 4; // loc_size
        word(&mut words, lt + 16, (base + layout.locs()) as u64);
        let items = base + layout.items();
        for (index, first) in [0usize, 2, 3].into_iter().enumerate() {
            word(
                &mut words,
                layout.func_tab() + index * 8,
                (items + first * 8) as u64,
            );
        }
        for (index, address) in [0x1050u64, 0x1080, 0x1150, 0x1200].into_iter().enumerate() {
            word(&mut words, layout.items() + index * 8, address);
        }
        for (index, location) in [10u32, 11, 20].into_iter().enumerate() {
            let at = layout.locs() + index * 4;
            let (hi, lo) = (at / 8, (at % 8) * 8);
            words[hi] |= u64::from(location) << lo;
        }
        (words, base)
    }

    #[test]
    fn lookup_loc_finds_the_location_of_a_pc_in_its_function() {
        let (_image, base) = image();
        let at = |pc: usize, idx: usize| {
            let mut fi = MaybeUninit::uninit();
            let fi = erts_set_current_function(&mut fi, std::ptr::null());
            lookup_loc(fi, pc, base, idx);
            *fi
        };
        let fi = at(0x1060, 0);
        similar_asserts::assert_eq!((loc_line(fi.loc), fi.needed), (10, 5 + 3 + 2 + 3 + 2));
        similar_asserts::assert_eq!(loc_line(at(0x1090, 0).loc), 11);
        similar_asserts::assert_eq!(loc_line(at(0x1160, 1).loc), 20);
        // Below the first item of the function: no location, as erts leaves `fi->loc` alone.
        similar_asserts::assert_eq!(at(0x1010, 0).loc, LINE_INVALID_LOCATION);
    }

    #[test]
    fn find_next_code_for_line_scans_from_start_from() {
        let (_image, base) = image();
        let mut start = 0;
        similar_asserts::assert_eq!(
            erts_find_next_code_for_line(base, 11, &mut start),
            Some(0x1080)
        );
        similar_asserts::assert_eq!(start, 2);
        similar_asserts::assert_eq!(erts_find_next_code_for_line(base, 11, &mut start), None);
        similar_asserts::assert_eq!(start, 0);
        similar_asserts::assert_eq!(
            erts_find_next_code_for_line(base, 20, &mut start),
            Some(0x1150)
        );
    }

    #[test]
    fn tier2_region_pc_resolves_through_beam_ranges_and_retires() {
        crate::boot::test_init_atoms();
        erts_code_ix_init();
        crate::erl_fun::erts_init_fun_table();
        crate::export::init_export_table();
        arinsal_term::erts_record_init_table();
        crate::module::init_module_table();
        crate::beam_catches::beam_catches_init();
        erts_init_ranges();
        crate::trace::init_tracer_nif();

        // Build a synthetic module image whose function and line addresses lie inside
        // `[base, base + 0x2000)` so `RANGES.active().find_range(baseline_pc)` finds it.
        use arinsal_beamasm::common::beam_code::BeamCodeHeader;
        let layout = CodeHeaderLayout {
            num_functions: 2,
            num_lines: 3,
            num_names: 1,
        };
        let mut words = vec![0u64; layout.total() / 8];
        let base = words.as_ptr() as usize;
        let head = BeamCodeHeader {
            num_functions: 2,
            line_table: base + layout.line_tab(),
            ..Default::default()
        };
        for (i, v) in head.head_words().into_iter().enumerate() {
            words[i] = v;
        }
        let f_off = std::mem::offset_of!(BeamCodeHeader, functions);
        for (i, rel) in [0x1000usize, 0x1100, 0x1200].into_iter().enumerate() {
            words[(f_off + i * 8) / 8] = (base + rel) as u64;
        }
        let lt = layout.line_tab();
        words[lt / 8] = (base + layout.fnames()) as u64;
        words[(lt + 8) / 8] = 4;
        words[(lt + 16) / 8] = (base + layout.locs()) as u64;
        let items = base + layout.items();
        for (i, first) in [0usize, 2, 3].into_iter().enumerate() {
            words[(layout.func_tab() + i * 8) / 8] = (items + first * 8) as u64;
        }
        for (i, rel) in [0x1050usize, 0x1080, 0x1150, 0x1200]
            .into_iter()
            .enumerate()
        {
            words[(layout.items() + i * 8) / 8] = (base + rel) as u64;
        }
        for (i, loc) in [10u32, 11, 20].into_iter().enumerate() {
            let at = layout.locs() + i * 4;
            let (hi, lo) = (at / 8, (at % 8) * 8);
            words[hi] |= u64::from(loc) << lo;
        }

        erts_start_staging_code_ix(0).end().commit();
        let region_start = 0x7000_0000usize;
        let span = arinsal_tier2_rt::RegionPcSpan {
            start: region_start,
            end: region_start + 0x80,
            code_hdr: base,
            baseline_entry: base + 0x1050,
            entries: vec![
                arinsal_tier2_rt::PcMapEntry {
                    region_offset: 0x10,
                    baseline_offset: 0x1060,
                },
                arinsal_tier2_rt::PcMapEntry {
                    region_offset: 0x30,
                    baseline_offset: 0x1090,
                },
                arinsal_tier2_rt::PcMapEntry {
                    region_offset: 0x50,
                    baseline_offset: 0x1160,
                },
            ]
            .into_boxed_slice(),
            resume_points: Box::new([]),
        };
        let staging = erts_start_staging_code_ix(1);
        staging.add_code_range(Range::new(base, base + 0x1200));
        staging.end().commit();
        let modules = hdr::RANGES.size();
        let regions = erts_tier2_start_staging_ranges();
        regions.add_region_range(&span);
        // Staged, not yet committed: no reader sees the region.
        assert!(erts_tier2_resolve_pc(region_start + 0x14).is_none());
        regions.end().commit();
        // The region publication leaves the module range arrays as they were.
        similar_asserts::assert_eq!(hdr::RANGES.size(), modules);

        // A region PC is mapped to the baseline instruction it stands for before any lookup:
        // the lookup itself, as erts', finds module code only.
        let mfa_off = std::mem::offset_of!(arinsal_term::ErtsCodeInfo, mfa);
        let lookup = |pc: usize| {
            let mut fi = MaybeUninit::uninit();
            let res = erts_lookup_function_info(&mut fi, pc, true);
            res.present()
                .then(|| (res.mfa as usize - mfa_off - base, loc_line(res.loc())))
        };
        similar_asserts::assert_eq!(lookup(region_start + 0x14), None);
        similar_asserts::assert_eq!(
            erts_tier2_resolve_pc(region_start + 0x14),
            Some(base + 0x1060)
        );
        similar_asserts::assert_eq!(
            lookup(erts_tier2_code_pc(region_start + 0x14)),
            Some((0x1000, 10))
        );
        similar_asserts::assert_eq!(
            lookup(erts_tier2_code_pc(region_start + 0x38)),
            Some((0x1000, 11))
        );
        similar_asserts::assert_eq!(
            lookup(erts_tier2_code_pc(region_start + 0x58)),
            Some((0x1100, 20))
        );
        similar_asserts::assert_eq!(erts_tier2_code_pc(base + 0x1060), base + 0x1060);

        // Once unpublished, readers never see the range; the next region staging drops it.
        erts_tier2_remove_from_ranges(region_start);
        assert!(erts_tier2_resolve_pc(region_start + 0x14).is_none());
        similar_asserts::assert_eq!(erts_tier2_code_pc(region_start + 0x14), region_start + 0x14);
        erts_tier2_start_staging_ranges().end().commit();
        hdr::RANGES
            .regions
            .active()
            .with_regions(|regions| assert!(regions.is_empty()));
        drop(span);
        drop(words);
    }
}

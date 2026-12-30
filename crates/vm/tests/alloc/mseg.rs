//! Tests of `arinsal_alloc::mseg` (erl_mseg.h segment allocator).

use crate::bytes_in_use;
use arinsal_alloc::mseg::*;
use arinsal_alloc::raw::{ERTS_MMAP_SUPERALIGNED_SIZE, page_size};
use arinsal_test_child::CommandExt;
use arinsal_vm::nif_test_support::run_on_scheduler;
use proptest::prelude::*;

#[test]
fn defaults_match_header() {
    assert_eq!(
        CacheConfig::default(),
        CacheConfig {
            absolute_bad_fit: 4_194_304,
            relative_bad_fit: 20,
            max_cache_size: 10
        }
    );
}
#[test]
fn runtime_defaults_match_erl() {
    let output = std::process::Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~p\", [erlang:system_info({allocator,mseg_alloc})]), halt().",
        ])
        .output_polled()
        .expect("erl must be installed per task environment");
    let output = String::from_utf8_lossy(&output.stdout);
    assert!(output.contains("{amcbf,4194304}"), "{output}");
    assert!(output.contains("{rmcbf,20}"), "{output}");
    assert!(output.contains("{mcs,10}"), "{output}");
}
/// `ErtsMsegOpt_t` selecting the calling scheduler's instance.
const SS: ErtsMsegOpt = ErtsMsegOpt {
    sched_spec: true,
    ..ERTS_MSEG_DEFAULT_OPT
};
const SS_NO_CACHE: ErtsMsegOpt = ErtsMsegOpt { cache: false, ..SS };

/// `f` on scheduler 1 with its mseg instance (1) and instance 0 emptied of cached segments.
fn on_instance_1(f: impl FnOnce() + Send + 'static) {
    run_on_scheduler(1, move || {
        erts_mseg_clear_cache();
        f();
    });
}

fn alloc(size: usize, flags: u32, opt: &ErtsMsegOpt) -> (usize, usize) {
    let mut size = size;
    let seg = erts_mseg_alloc_opt(&mut size, flags, opt);
    assert_ne!(seg, 0);
    (seg, size)
}

#[test]
fn info_options_match_erl_defaults() {
    run_on_scheduler(1, || {
        assert_eq!(erts_mseg_info_options(0), CacheConfig::default());
        assert_eq!(erts_mseg_info(1, false).config, CacheConfig::default());
    });
}

#[test]
fn mseg_cache_hit_counts() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS);
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(
            erts_mseg_info(1, false).status.cache_hits,
            base.status.cache_hits + 1
        );
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
    });
}

/// A segment can be freed in parts, but the instance counts segments: `parts` one-page segments
/// that stay, one for each part that is freed on its own.
fn count_parts(parts: usize) {
    for _ in 0..parts {
        alloc(page_size(), ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
    }
}

/// `n` segments of the given pages that cannot merge: the pages between them stay in use. Returns
/// the segments and the ones between them.
fn apart(pages: &[usize]) -> (Segments, Segments) {
    let page = page_size();
    count_parts(pages.len());
    pages
        .iter()
        .map(|&pages| {
            let (seg, size) = alloc((pages + 1) * page, ERTS_MSEG_FLG_NONE, &SS);
            ((seg, size - page), (seg + size - page, page))
        })
        .unzip()
}

type Segments = Vec<(usize, usize)>;

fn dealloc_all(segments: impl IntoIterator<Item = (usize, usize)>, opt: &ErtsMsegOpt) {
    for (seg, size) in segments {
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, opt);
    }
}

fn cached() -> usize {
    erts_mseg_info(1, false).status.cached_segments
}

/// More than `mcs` ranges: the smallest is destroyed, whether it is new or not.
#[test]
fn mseg_cache_capacity_obeys_mcs() {
    on_instance_1(|| {
        let mcs = erts_mseg_info_options(0).max_cache_size;
        let sizes: Vec<_> = (2..mcs + 4).collect();
        let (segments, between) = apart(&sizes);
        let mut largest: Vec<_> = segments.iter().map(|&(seg, _)| seg as *mut u8).collect();
        dealloc_all(segments, &SS);
        assert_eq!(cached(), mcs);
        for smallest in largest.drain(..2) {
            assert!(!mapped(smallest));
        }
        assert!(largest.iter().all(|&seg| mapped(seg)));
        let (one_page, rest) = apart(&[1]);
        dealloc_all(one_page.iter().copied(), &SS);
        assert!(!mapped(one_page[0].0 as *mut u8));
        assert_eq!(cached(), mcs);
        erts_mseg_clear_cache();
        assert_eq!(cached(), 0);
        assert!(largest.iter().all(|&seg| !mapped(seg)));
        dealloc_all(between.into_iter().chain(rest), &SS_NO_CACHE);
    });
}

/// A segment that is cut, as after a garbage collection, and freed later serves the next request
/// for a whole one, in whatever order its parts came back.
#[test]
fn a_cut_segment_becomes_whole_again() {
    on_instance_1(|| {
        let page = page_size();
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(140 * page, ERTS_MSEG_FLG_NONE, &SS);
        let mut cut = 30 * page;
        assert_eq!(
            erts_mseg_realloc_opt(seg, size, &mut cut, ERTS_MSEG_FLG_NONE, &SS),
            seg
        );
        assert_eq!((cut, cached()), (30 * page, 1));
        assert!(mapped((seg + size - page) as *mut u8));
        // Three parts, the one in the middle last.
        let mut end = 10 * page;
        erts_mseg_realloc_opt(seg, cut, &mut end, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
        assert!(!mapped((seg + end) as *mut u8));
        assert_eq!(erts_mseg_info(1, false).calls.create, {
            let mut create = base.calls.create;
            create.count += 1;
            create
        });
        erts_mseg_clear_cache();
        erts_mseg_dealloc_opt(seg, end, ERTS_MSEG_FLG_NONE, &SS);

        erts_mseg_clear_cache();
        let (seg, size) = alloc(140 * page, ERTS_MSEG_FLG_NONE, &SS);
        let third = 40 * page;
        count_parts(2);
        for (from, to) in [(0, third), (2 * third, size), (third, 2 * third)] {
            erts_mseg_dealloc_opt(seg + from, to - from, ERTS_MSEG_FLG_NONE, &SS);
        }
        assert_eq!(cached(), 1);
        assert_eq!(alloc(size, ERTS_MSEG_FLG_NONE, &SS), (seg, size));
        assert_eq!(cached(), 0);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
    });
}

/// `+MMrmcbf` (20 %): a rest below it goes with the segment, a larger one stays in the cache. A
/// power of two is never exceeded.
#[test]
fn the_rest_of_a_cached_segment() {
    on_instance_1(|| {
        let page = page_size();
        for (request, size, left) in [(100, 100, 0), (90, 100, 0), (80, 80, 1), (10, 10, 1)] {
            let (seg, whole) = alloc(100 * page, ERTS_MSEG_FLG_NONE, &SS);
            erts_mseg_dealloc_opt(seg, whole, ERTS_MSEG_FLG_NONE, &SS);
            assert_eq!(
                alloc(request * page, ERTS_MSEG_FLG_NONE, &SS),
                (seg, size * page)
            );
            assert_eq!(cached(), left);
            erts_mseg_dealloc_opt(seg, size * page, ERTS_MSEG_FLG_NONE, &SS);
            assert_eq!(cached(), 1);
            erts_mseg_clear_cache();
        }
        let unit = erts_mseg_unit_size();
        let (seg, size) = alloc(8 * unit, ERTS_MSEG_FLG_2POW, &SS);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_2POW, &SS);
        assert_eq!(alloc(2 * unit, ERTS_MSEG_FLG_2POW, &SS), (seg, 2 * unit));
        assert_eq!(cached(), 1);
        assert_eq!(
            alloc(4 * unit, ERTS_MSEG_FLG_2POW, &SS),
            (seg + 2 * unit, 4 * unit)
        );
        // The kinds do not mix: this one is not served from the units left.
        let (other, one) = alloc(page, ERTS_MSEG_FLG_NONE, &SS);
        assert!(!(seg..seg + size).contains(&other));
        erts_mseg_dealloc_opt(other, one, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
        erts_mseg_dealloc_opt(seg, 2 * unit, ERTS_MSEG_FLG_2POW, &SS);
        erts_mseg_dealloc_opt(seg + 2 * unit, 4 * unit, ERTS_MSEG_FLG_2POW, &SS);
        assert_eq!(cached(), 1);
        assert_eq!(alloc(size, ERTS_MSEG_FLG_2POW, &SS), (seg, size));
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_2POW, &SS_NO_CACHE);
    });
}

/// The system calls of a request, counted with their bytes: none if a free segment of its kind is
/// large enough, one if none is, and nothing is unmapped for it while the instance holds no more
/// than twice what it used at its peak.
#[cfg(target_os = "linux")]
#[test]
fn a_request_makes_one_system_call_at_most() {
    on_instance_1(|| {
        let unit = erts_mseg_unit_size();
        let calls = |f: &mut dyn FnMut()| {
            let before = crate::os_faults::calls_here();
            f();
            let after = crate::os_faults::calls_here();
            [0, 1, 2].map(|call| {
                (
                    after[call].0 - before[call].0,
                    after[call].1 - before[call].1,
                )
            })
        };
        let none = [(0, 0); 3];
        for flags in [ERTS_MSEG_FLG_2POW, ERTS_MSEG_FLG_NONE] {
            let (whole, size) = alloc(64 * unit, flags, &SS);
            assert_eq!(
                calls(&mut || erts_mseg_dealloc_opt(whole, size, flags, &SS)),
                none
            );
            let mut part = (0, 0);
            assert_eq!(calls(&mut || part = alloc(32 * unit, flags, &SS)), none);
            assert_eq!(part.0, whole);
            assert_eq!(
                calls(&mut || erts_mseg_dealloc_opt(part.0, part.1, flags, &SS)),
                none
            );
            let mut new = (0, 0);
            let mapped = calls(&mut || new = alloc(65 * unit, flags, &SS));
            // An aligned segment is cut out of a larger mapping if the system does not happen to
            // place it at such an address (`os_mmap_aligned` in erl_mmap.c).
            if flags == ERTS_MSEG_FLG_NONE {
                assert_eq!(mapped, [(1, 65 * unit), (0, 0), (0, 0)]);
            }
            assert!(self::mapped(whole as *mut u8), "still cached");
            assert_eq!(cached(), 1);
            erts_mseg_dealloc_opt(new.0, new.1, flags, &SS_NO_CACHE);
            erts_mseg_clear_cache();
        }
    });
}

/// A segment grows into the free pages behind it, where it lies. If they are too few it moves.
#[test]
fn a_segment_grows_into_the_free_one_behind_it() {
    on_instance_1(|| {
        let page = page_size();
        let (seg, size) = alloc(100 * page, ERTS_MSEG_FLG_NONE, &SS);
        let mut now = 10 * page;
        let resize = |old: usize, new: usize| {
            let mut size = new;
            let at = erts_mseg_realloc_opt(seg, old, &mut size, ERTS_MSEG_FLG_NONE, &SS);
            assert_eq!(size, new);
            at
        };
        assert_eq!(resize(size, now), seg);
        let base = erts_mseg_info(1, false);
        for pages in [11, 40, 99] {
            assert_eq!(resize(now, pages * page), seg);
            now = pages * page;
            assert_eq!(cached(), 1);
        }
        bytes_in_use(seg, now).fill(7);
        assert_eq!(resize(now, size), seg);
        assert_eq!(cached(), 0);
        let info = erts_mseg_info(1, false);
        assert_eq!(info.calls.recreate, base.calls.recreate);
        assert_eq!(info.status.cache_hits, base.status.cache_hits + 4);
        assert_eq!(
            info.status.size_current,
            base.status.size_current + 90 * page
        );

        assert_eq!(resize(size, 90 * page), seg);
        let grown = resize(90 * page, 101 * page);
        assert_eq!(
            erts_mseg_info(1, false).calls.recreate.count,
            base.calls.recreate.count + 1
        );
        assert!(bytes_in_use(grown, 90 * page).iter().all(|&byte| byte == 7));
        erts_mseg_dealloc_opt(grown, 101 * page, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
    });
}

/// Bytes mapped by `erts_dflt_mmapper` (`size.os.used`).
fn os_used() -> usize {
    let mut info = arinsal_alloc::mmap::ErtsMmapInfoStruct::default();
    arinsal_alloc::mmap::erts_mmap_info(&arinsal_alloc::mmap::ERTS_DFLT_MMAPPER, &mut info);
    info.os_used
}

/// Free segments that fit no request do not add up: an instance holds at most twice what it used
/// at its peak.
#[test]
fn the_cache_stays_within_the_peak_use() {
    on_instance_1(|| {
        let page = page_size();
        let (keep, _) = alloc(page, ERTS_MSEG_FLG_NONE, &SS);
        let others = os_used() - erts_mseg_info(1, false).status.size_current;
        let mut peak = 0;
        // Each request is larger than what is free.
        for pages in (100..400).step_by(20) {
            let (seg, size) = alloc(pages * page, ERTS_MSEG_FLG_NONE, &SS);
            // The page behind stays in use: the free segments do not merge.
            let (last, _) = alloc(page, ERTS_MSEG_FLG_NONE, &SS);
            let status = erts_mseg_info(1, false).status;
            peak = peak.max(status.size_current);
            let held = os_used() - others;
            assert!(held <= 2 * peak + page, "{pages}: {held} held, peak {peak}");
            assert_ne!(last, seg);
            erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS);
        }
        assert!(cached() >= 1);
        erts_mseg_clear_cache();
        erts_mseg_dealloc_opt(keep, page, ERTS_MSEG_FLG_NONE, &SS);
    });
}

/// `erts_mseg_cache_check` destroys what no request needed since the check before.
#[test]
fn mseg_check_cache_gives_back_what_was_not_needed() {
    on_instance_1(|| {
        let page = page_size();
        let (seg, size) = alloc(100 * page, ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_cache_check();
        assert_eq!(cached(), 1, "freed in this period");
        for _ in 0..3 {
            let (again, half) = alloc(60 * page, ERTS_MSEG_FLG_NONE, &SS);
            assert_eq!((again, half), (seg, 60 * page));
            erts_mseg_dealloc_opt(again, half, ERTS_MSEG_FLG_NONE, &SS);
            erts_mseg_cache_check();
            assert!(mapped((seg + 59 * page) as *mut u8), "in use");
            assert!(!mapped((seg + 60 * page) as *mut u8), "never needed");
        }
        erts_mseg_cache_check();
        assert_eq!(cached(), 0);
        assert!(!mapped(seg as *mut u8));

        // The smallest first, and of both kinds.
        let (segments, between) = apart(&[4, 2, 3]);
        let addresses: Vec<_> = segments.iter().map(|&(seg, _)| seg as *mut u8).collect();
        dealloc_all(segments, &SS);
        let unit = erts_mseg_unit_size();
        let (powered, size) = alloc(unit, ERTS_MSEG_FLG_2POW, &SS);
        erts_mseg_dealloc_opt(powered, size, ERTS_MSEG_FLG_2POW, &SS);
        erts_mseg_cache_check();
        assert_eq!(cached(), 4);
        let four = alloc(4 * page, ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_cache_check();
        assert_eq!(cached(), 0);
        assert!(!mapped(powered as *mut u8));
        assert_eq!(
            addresses.iter().map(|&seg| mapped(seg)).collect::<Vec<_>>(),
            [true, false, false]
        );
        dealloc_all(between.into_iter().chain([four]), &SS_NO_CACHE);
    });
}

/// A check destroys a lot of memory in steps, and leaves what is needed again meanwhile.
#[test]
fn a_check_gives_memory_back_in_steps() {
    const MIB: usize = 1 << 20;
    on_instance_1(|| {
        let base = os_used();
        let powered = alloc(2 * MIB, ERTS_MSEG_FLG_2POW, &SS);
        let (seg, size) = alloc(6 * MIB + page_size(), ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_dealloc_opt(powered.0, powered.1, ERTS_MSEG_FLG_2POW, &SS);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS);
        let held = || os_used() - base;
        let all = powered.1 + size;
        assert!(!erts_mseg_cache_check(), "freed in this period");
        assert_eq!(held(), all);
        for step in 1..=4 {
            let more = if step == 1 {
                erts_mseg_cache_check()
            } else {
                erts_mseg_cache_check_step()
            };
            assert!(more);
            assert_eq!(held(), all - step * MIB);
        }
        assert!(!mapped(powered.0 as *mut u8));
        // 4 MiB and a page are left, all of it due.
        assert!(
            !erts_mseg_cache_check(),
            "the steps go on for the next check"
        );
        assert_eq!(held(), all - 4 * MIB);
        let again = alloc(3 * MIB, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(again, (seg, 3 * MIB));
        assert!(erts_mseg_cache_check_step());
        erts_mseg_dealloc_opt(again.0, again.1, ERTS_MSEG_FLG_NONE, &SS);
        assert!(!erts_mseg_cache_check_step());
        assert_eq!(held(), 3 * MIB, "needed since the check");
        assert_eq!(cached(), 1);
        assert!(!erts_mseg_cache_check_step());
        erts_mseg_clear_cache();
        assert_eq!(held(), 0);
    });
}

/// A request that maps memory destroys in proportion to its size, whatever is cached.
#[test]
fn a_new_segment_replaces_no_more_than_its_size() {
    const MIB: usize = 1 << 20;
    on_instance_1(|| {
        let base = os_used();
        let (seg, size) = alloc(16 * MIB, ERTS_MSEG_FLG_2POW, &SS);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_2POW, &SS);
        // The peak is forgotten after two checks; the memory of it was needed until the last.
        for _ in 0..2 {
            let whole = alloc(16 * MIB, ERTS_MSEG_FLG_2POW, &SS);
            assert_eq!(whole, (seg, size));
            erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_2POW, &SS);
            erts_mseg_cache_check();
        }
        erts_mseg_cache_check();
        assert_eq!(os_used() - base, 15 * MIB, "one step of the check");
        let new = alloc(MIB, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(os_used() - base, 15 * MIB, "1 MiB for 1 MiB");
        erts_mseg_dealloc_opt(new.0, new.1, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
        erts_mseg_clear_cache();
        assert_eq!(os_used(), base);
    });
}

/// Two mappings side by side are one segment to the cache. The kernel does not resize two: the
/// segment moves.
#[test]
fn a_segment_of_two_mappings_grows() {
    on_instance_1(|| {
        let page = page_size();
        let half = 8 * page;
        let (seg, size) = alloc(2 * half, ERTS_MSEG_FLG_NONE, &SS);
        // A mapping with other flags does not join its neighbour.
        let second = (seg + half) as *mut libc::c_void;
        // SAFETY: the segment is owned by this test; its second half is mapped anew.
        let mapped_anew = unsafe {
            libc::mmap(
                second,
                half,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert_eq!(mapped_anew, second);
        bytes_in_use(seg, half).fill(1);
        bytes_in_use(seg + half, half).fill(2);
        count_parts(1);
        erts_mseg_dealloc_opt(seg, half, ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_dealloc_opt(seg + half, half, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(alloc(size, ERTS_MSEG_FLG_NONE, &SS), (seg, size));
        let mut grown_size = 2 * size;
        let grown = erts_mseg_realloc_opt(seg, size, &mut grown_size, ERTS_MSEG_FLG_NONE, &SS);
        assert_ne!(grown, 0);
        assert_eq!(grown_size, 2 * size);
        let bytes = bytes_in_use(grown, grown_size);
        assert!(bytes[..half].iter().all(|&byte| byte == 1));
        assert!(bytes[half..size].iter().all(|&byte| byte == 2));
        bytes[size..].fill(3);
        assert!(grown == seg || !mapped(seg as *mut u8));
        erts_mseg_dealloc_opt(grown, grown_size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
    });
}

#[test]
fn mseg_instance_counters_are_separate() {
    on_instance_1(|| {
        let one = erts_mseg_info(1, false);
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(
            erts_mseg_info(1, false).calls.alloc.count,
            one.calls.alloc.count + 1
        );
        assert_eq!(
            erts_mseg_info(1, false).status.segments_current,
            one.status.segments_current + 1
        );
        assert_eq!(erts_mseg_no(&SS), one.status.segments_current + 1);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
    });
}

#[test]
fn mseg_sizes_track_realloc() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false).status.size_current;
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        let mut new_size = 8192;
        let seg = erts_mseg_realloc_opt(seg, size, &mut new_size, ERTS_MSEG_FLG_NONE, &SS);
        assert_ne!(seg, 0);
        assert_eq!(
            erts_mseg_info(1, false).status.size_current,
            base + new_size
        );
        erts_mseg_dealloc_opt(seg, new_size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
        assert_eq!(erts_mseg_info(1, false).status.size_current, base);
    });
}

#[test]
fn mseg_calls_and_watermark_report() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(1, ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS);
        let i = erts_mseg_info(1, false);
        assert_eq!(i.calls.alloc.count, base.calls.alloc.count + 1);
        assert_eq!(i.calls.dealloc.count, base.calls.dealloc.count + 1);
        assert!(i.status.segments_watermark > 0);
    });
}

#[test]
fn mseg_zero_realloc_frees() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        let mut new_size = 0;
        assert_eq!(
            erts_mseg_realloc_opt(seg, size, &mut new_size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE),
            0
        );
        let i = erts_mseg_info(1, false);
        assert_eq!(i.status.segments_current, base.status.segments_current);
        // mseg_realloc undoes the dealloc count of its mseg_dealloc (DEC_CC).
        assert_eq!(i.calls.dealloc.count, base.calls.dealloc.count);
    });
}

#[test]
fn powered_cache_reuses_aligned_segment() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(1, ERTS_MSEG_FLG_2POW, &SS);
        assert_eq!(seg % erts_mseg_unit_size(), 0);
        assert_eq!(size, erts_mseg_unit_size());
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_2POW, &SS);
        let (again, size) = alloc(1, ERTS_MSEG_FLG_2POW, &SS);
        assert_eq!(again, seg);
        assert_eq!(
            erts_mseg_info(1, false).status.cache_hits,
            base.status.cache_hits + 1
        );
        erts_mseg_dealloc_opt(again, size, ERTS_MSEG_FLG_2POW, &SS_NO_CACHE);
    });
}

#[test]
fn realloc_respects_preserve_and_shrink_thresholds() {
    on_instance_1(|| {
        let page = page_size();
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(4 * page, ERTS_MSEG_FLG_NONE, &SS);
        let shrink_opt = ErtsMsegOpt {
            abs_shrink_th: 4 * page,
            rel_shrink_th: 100,
            ..SS
        };
        let mut new_size = 2 * page;
        let seg = erts_mseg_realloc_opt(seg, size, &mut new_size, ERTS_MSEG_FLG_NONE, &shrink_opt);
        assert_ne!(seg, 0);
        assert_eq!(new_size, 4 * page);
        let no_preserv = ErtsMsegOpt {
            preserv: false,
            cache: false,
            ..SS
        };
        let old_size = new_size;
        new_size = 8 * page;
        let seg = erts_mseg_realloc_opt(
            seg,
            old_size,
            &mut new_size,
            ERTS_MSEG_FLG_NONE,
            &no_preserv,
        );
        assert_ne!(seg, 0);
        assert_eq!(new_size, 8 * page);
        let info = erts_mseg_info(1, false);
        // The !preserv grow runs mseg_dealloc + mseg_alloc, both counted (erl_mseg.c).
        assert_eq!(info.calls.alloc.count, base.calls.alloc.count + 2);
        assert_eq!(info.calls.dealloc.count, base.calls.dealloc.count + 1);
        assert_eq!(info.calls.realloc.count, base.calls.realloc.count + 2);
        erts_mseg_dealloc_opt(seg, new_size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
    });
}

struct Live {
    seg: usize,
    size: usize,
    flags: u32,
    fill: u8,
}

impl Live {
    fn bytes(&self) -> &'static mut [u8] {
        bytes_in_use(self.seg, self.size)
    }

    fn is_intact(&self) -> bool {
        self.bytes()
            .iter()
            .step_by(512)
            .all(|&byte| byte == self.fill)
    }
}

/// Bytes that `erts_dflt_mmapper` counts as mapped by the system and as used in its super carrier.
fn mapper_use() -> (usize, usize) {
    let mut info = arinsal_alloc::mmap::ErtsMmapInfoStruct::default();
    arinsal_alloc::mmap::erts_mmap_info(&arinsal_alloc::mmap::ERTS_DFLT_MMAPPER, &mut info);
    (info.os_used, info.sizes[3])
}

/// Random requests of both kinds, each segment filled with a value of its own: no segment is
/// handed out twice, resizing keeps the contents, the counters follow, the cache empties, and the
/// mapper has all its memory back. With `refusals` the mapper may refuse a request: the segments
/// stay as they are.
fn random_requests(cases: u32, refusals: bool) {
    on_instance_1(move || {
        let mcs = erts_mseg_info_options(0).max_cache_size;
        let mut runner = proptest::test_runner::TestRunner::new(
            proptest::test_runner::Config::with_cases(cases),
        );
        let op = (0u8..18, 1usize..200, any::<prop::sample::Index>());
        let refused = std::cell::Cell::new(0);
        runner
            .run(&prop::collection::vec(op, 1..150), |ops| {
                let page = page_size();
                let base = erts_mseg_info(1, false).status;
                let mapped_before = mapper_use();
                let mut live: Vec<Live> = Vec::new();
                for (i, (op, pages, which)) in ops.into_iter().enumerate() {
                    let at = (!live.is_empty()).then(|| which.index(live.len()));
                    match (op, at) {
                        (0..6, _) | (_, None) => {
                            let flags = if op % 3 == 0 {
                                ERTS_MSEG_FLG_2POW
                            } else {
                                ERTS_MSEG_FLG_NONE
                            };
                            let mut size = pages * page;
                            let seg = erts_mseg_alloc_opt(&mut size, flags, &SS);
                            if seg == 0 {
                                prop_assert!(refusals);
                                prop_assert_eq!(size, 0);
                                refused.set(refused.get() + 1);
                            } else {
                                prop_assert!(size >= pages * page);
                                let new = Live {
                                    seg,
                                    size,
                                    flags,
                                    fill: i as u8,
                                };
                                new.bytes().fill(new.fill);
                                live.push(new);
                            }
                        }
                        (6..11, Some(at)) => {
                            let old = live.swap_remove(at);
                            prop_assert!(old.is_intact());
                            erts_mseg_dealloc_opt(old.seg, old.size, old.flags, &SS);
                        }
                        (11..15, Some(at)) => {
                            let segment = &mut live[at];
                            let mut size = pages * page;
                            let seg = erts_mseg_realloc_opt(
                                segment.seg,
                                segment.size,
                                &mut size,
                                segment.flags,
                                &SS,
                            );
                            if seg == 0 {
                                prop_assert!(refusals);
                                prop_assert_eq!(size, segment.size);
                                prop_assert!(segment.is_intact());
                                refused.set(refused.get() + 1);
                            } else {
                                let kept = size.min(segment.size);
                                (segment.seg, segment.size) = (seg, size);
                                prop_assert!(
                                    segment.bytes()[..kept]
                                        .iter()
                                        .step_by(512)
                                        .all(|&byte| byte == segment.fill)
                                );
                                segment.bytes().fill(segment.fill);
                            }
                        }
                        (15, _) => {
                            erts_mseg_cache_check();
                        }
                        _ => {
                            erts_mseg_cache_check_step();
                        }
                    }
                    let now = erts_mseg_info(1, false).status;
                    prop_assert!(now.cached_segments <= mcs);
                    prop_assert_eq!(now.segments_current, base.segments_current + live.len());
                    prop_assert_eq!(
                        now.size_current,
                        base.size_current + live.iter().map(|segment| segment.size).sum::<usize>()
                    );
                }
                prop_assert!(live.iter().all(Live::is_intact));
                for Live {
                    seg, size, flags, ..
                } in live
                {
                    erts_mseg_dealloc_opt(seg, size, flags, &SS);
                }
                erts_mseg_cache_check();
                erts_mseg_cache_check();
                while erts_mseg_cache_check_step() {}
                prop_assert_eq!(cached(), 0);
                prop_assert_eq!(mapper_use(), mapped_before);
                Ok(())
            })
            .unwrap();
        let refused = refused.get();
        assert_eq!(refused != 0, refusals, "{refused} requests were refused");
    });
}

/// The test runtime with these emulator flags; called before the first use of a scheduler.
fn with_flags(flags: &[&str]) {
    arinsal_vm::nif_test_support::start_test_schedulers_with(1, flags);
}

#[test]
fn random_requests_keep_segments_apart() {
    random_requests(200, false);
}

/// A super carrier of 4 MB (2 MB without the room for 1,024 descriptors of free segments) is
/// full at once: segments of its two areas and segments mapped by the system lie in one cache.
#[test]
fn random_requests_with_a_super_carrier() {
    with_flags(&["-MMscs", "4", "-MMscrfsd", "1024", "-MMsco", "false"]);
    assert!(arinsal_alloc::mmap::erts_mmap_supercarrier(
        &arinsal_alloc::mmap::ERTS_DFLT_MMAPPER
    ));
    random_requests(200, false);
}

/// `+MMscrpm false`: the pages of the super carrier are reserved when a segment gets them and
/// given up when it is destroyed, also for a part of a cached segment.
#[test]
fn random_requests_with_a_super_carrier_reserved_on_demand() {
    with_flags(&[
        "-MMscs",
        "4",
        "-MMscrfsd",
        "1024",
        "-MMsco",
        "false",
        "-MMscrpm",
        "false",
    ]);
    random_requests(200, false);
}

/// `+MMsco true`, the default with a super carrier: nothing but its 16 MB, so requests are
/// refused when it is full.
#[test]
fn random_requests_with_a_super_carrier_only() {
    with_flags(&["-MMscs", "16", "-MMscrfsd", "1024"]);
    assert!(arinsal_alloc::mmap::erts_mmap_no_os_mmap(
        &arinsal_alloc::mmap::ERTS_DFLT_MMAPPER
    ));
    random_requests(200, true);
}

/// The super carrier with nothing free in it, and at the top of its lower area two superaligned
/// segments that lie side by side. Returns what was mapped to fill it, and the lower of the two.
fn fill_super_carrier(mm: &'static arinsal_alloc::mmap::ErtsMemMapper) -> (Segments, usize) {
    use arinsal_alloc::mmap::*;
    let unit = ERTS_MMAP_SUPERALIGNED_SIZE;
    let only = ERTS_MMAPFLG_SUPERCARRIER_ONLY;
    let lower_area = || {
        let mut info = ErtsMmapInfoStruct::default();
        erts_mmap_info(mm, &mut info);
        info.sizes[1]
    };
    let mut fill = Segments::new();
    // Superaligned segments go into what is free in the lower area first; the two that made
    // the area grow one after the other are at its top.
    let mut at_top = 0;
    while at_top < 2 {
        let below = lower_area();
        let mut size = unit;
        let seg = erts_mmap(mm, only | ERTS_MMAPFLG_SUPERALIGNED, &mut size);
        assert!(seg != 0, "the super carrier is too small for this test");
        fill.push((seg, size));
        at_top = if lower_area() == below + unit {
            at_top + 1
        } else {
            0
        };
    }
    let lower = fill[fill.len() - 2].0;
    assert_eq!(fill[fill.len() - 1].0, lower + unit);
    // Then all that is left: in the upper area, and between the two.
    for request in [unit, page_size()] {
        loop {
            let mut size = request;
            let seg = erts_mmap(mm, only, &mut size);
            if seg == 0 {
                break;
            }
            fill.push((seg, size));
        }
    }
    (fill, lower)
}

/// A segment at the top of the lower area of the super carrier and one at the bottom of the upper
/// area lie side by side. Each is given back to its own area: free, they stay two segments, and
/// the lower one does not grow into the other.
#[test]
fn segments_of_two_areas_stay_two() {
    use arinsal_alloc::mmap::*;
    with_flags(&["-MMscs", "4", "-MMscrfsd", "1024", "-MMsco", "false"]);
    on_instance_1(|| {
        let mm = &ERTS_DFLT_MMAPPER;
        let unit = ERTS_MMAP_SUPERALIGNED_SIZE;
        let base = mapper_use();
        let (fill, lower) = fill_super_carrier(mm);
        // A segment that is not superaligned finds room only where `lower` was, in the lower
        // area. What is above it goes, and the upper area gets that room.
        erts_munmap(mm, ERTS_MMAPFLG_SUPERALIGNED, lower, unit);
        let (low, _) = alloc(unit, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(low, lower);
        erts_munmap(mm, ERTS_MMAPFLG_SUPERALIGNED, lower + unit, unit);
        let (high, _) = alloc(unit, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(high, low + unit);
        assert!(!erts_mmap_same_area(mm, low, high));

        erts_mseg_dealloc_opt(low, unit, ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_dealloc_opt(high, unit, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(cached(), 2);
        let again = [(); 2].map(|()| alloc(unit, ERTS_MSEG_FLG_NONE, &SS));
        assert_eq!(again, [(low, unit), (high, unit)]);

        erts_mseg_dealloc_opt(high, unit, ERTS_MSEG_FLG_NONE, &SS);
        bytes_in_use(low, unit).fill(7);
        let hits = erts_mseg_info(1, false).status.cache_hits;
        let mut size = 2 * unit;
        let grown = erts_mseg_realloc_opt(low, unit, &mut size, ERTS_MSEG_FLG_NONE, &SS);
        assert!(grown != 0 && grown != low && size == 2 * unit);
        assert_eq!(erts_mseg_info(1, false).status.cache_hits, hits);
        assert_eq!(cached(), 1);
        assert!(bytes_in_use(grown, unit).iter().all(|&byte| byte == 7));

        erts_mseg_dealloc_opt(grown, size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
        erts_mseg_clear_cache();
        for (seg, size) in fill {
            if seg != lower && seg != lower + unit {
                erts_munmap(mm, 0, seg, size);
            }
        }
        assert_eq!(mapper_use(), base);
    });
}

/// A full super carrier with room for one unit in its lower area and for two units in its upper
/// area, each a free segment of its area. A request of two units fits only the upper room; one of
/// a unit takes the upper room first.
struct Rooms {
    mm: &'static arinsal_alloc::mmap::ErtsMemMapper,
    /// What fills the rest of the super carrier.
    fill: Segments,
    lower: usize,
    upper: usize,
    /// The state of the mapper before the super carrier was filled.
    base: MapperState,
}

/// Bytes mapped by the system, the sizes of the super carrier (total, both areas, used, used in
/// both areas) and the free segments of both areas.
type MapperState = (usize, [usize; 6], [usize; 2]);

fn mapper_state(mm: &'static arinsal_alloc::mmap::ErtsMemMapper) -> MapperState {
    let mut info = arinsal_alloc::mmap::ErtsMmapInfoStruct::default();
    arinsal_alloc::mmap::erts_mmap_info(mm, &mut info);
    (info.os_used, info.sizes, [info.segs[4], info.segs[5]])
}

impl Rooms {
    const UNIT: usize = ERTS_MMAP_SUPERALIGNED_SIZE;

    fn new() -> Self {
        use arinsal_alloc::mmap::*;
        let mm = &ERTS_DFLT_MMAPPER;
        let unit = Self::UNIT;
        let base = mapper_state(mm);
        let (mut fill, lower) = fill_super_carrier(mm);
        // Two units side by side that are not at the bottom of the upper area, so that they
        // become a free segment of it and not room between the areas.
        let mut units: Vec<usize> = fill
            .iter()
            .filter(|&&(seg, size)| size == unit && !erts_mmap_same_area(mm, lower, seg))
            .map(|&(seg, _)| seg)
            .collect();
        units.sort_unstable();
        let upper = units[1..]
            .windows(2)
            .rfind(|pair| pair[1] == pair[0] + unit)
            .expect("two segments side by side in the upper area")[0];
        erts_munmap(mm, ERTS_MMAPFLG_SUPERALIGNED, lower, unit);
        erts_munmap(mm, 0, upper, unit);
        erts_munmap(mm, 0, upper + unit, unit);
        fill.retain(|&(seg, _)| ![lower, upper, upper + unit].contains(&seg));
        Self {
            mm,
            fill,
            lower,
            upper,
            base,
        }
    }

    /// A segment of `size` bytes of whole pages from the super carrier, or 0.
    fn map(&self, size: usize) -> usize {
        let mut mapped = size;
        let seg = arinsal_alloc::mmap::erts_mmap(
            self.mm,
            arinsal_alloc::mmap::ERTS_MMAPFLG_SUPERCARRIER_ONLY,
            &mut mapped,
        );
        assert!(seg == 0 || mapped == size);
        seg
    }

    fn unmap(&self, seg: usize, size: usize) {
        arinsal_alloc::mmap::erts_munmap(self.mm, 0, seg, size);
    }

    /// The upper room as one segment, or 0 while a part of it is in use.
    fn take_upper(&self) -> usize {
        let seg = self.map(2 * Self::UNIT);
        assert!(seg == 0 || seg == self.upper);
        seg
    }

    /// The unit of the lower area as a segment of whole pages, which is in the wrong area there.
    /// Only the caller maps single units: it gets what is free of the upper room first.
    fn take_lower(&self) -> usize {
        let mut above = Vec::new();
        let seg = loop {
            let seg = self.map(Self::UNIT);
            assert!(
                seg != 0 && above.len() <= 2,
                "the room of the lower area is lost"
            );
            if seg == self.lower {
                break seg;
            }
            above.push(seg);
        };
        for seg in above {
            self.unmap(seg, Self::UNIT);
        }
        seg
    }

    /// Resizes the segment at `lower` from a unit to `size` bytes, checks the result and its
    /// first bytes, and returns where it is now.
    fn resize_lower(&self, size: usize) -> Result<usize, (usize, usize)> {
        bytes_in_use(self.lower, 4096).fill(7);
        let mut new_size = size;
        let at =
            arinsal_alloc::mmap::erts_mremap(self.mm, 0, self.lower, Self::UNIT, &mut new_size);
        if at == 0 || new_size != size || bytes_in_use(at, 4096) != [7; 4096] {
            return Err((at, new_size));
        }
        Ok(at)
    }

    /// Unmaps what filled the super carrier: the mapper is as it was before.
    fn end(self) {
        for &(seg, size) in &self.fill {
            self.unmap(seg, size);
        }
        assert_eq!(mapper_state(self.mm), self.base);
    }
}

/// A segment of whole pages lies in the lower area of a full super carrier, the wrong one, and is
/// resized. With room in the upper area it moves there, without it is resized where it lies. Then
/// another thread takes that room while the segment is resized: `erts_mremap` sees the room,
/// unlocks, and finds it taken when it maps there. The segment is then resized where it lies;
/// OTP 29.1.1 fails the request (`erts_mremap` in `erl_mmap.c`: "remap_move() will succeed").
#[test]
fn a_segment_in_the_wrong_area_is_resized_while_its_room_is_taken() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    /// So many times the other thread got the room during a call of `erts_mremap`. It got it
    /// before the call looked for room or between the look and the move; of 30, none between
    /// would be a rare run.
    const TAKEN: usize = 30;
    with_flags(&["-MMscs", "4", "-MMscrfsd", "1024", "-MMsco", "false"]);
    on_instance_1(|| {
        let rooms = Rooms::new();
        let unit = Rooms::UNIT;
        // Half a unit where that is whole pages.
        let kept = (unit / 2).next_multiple_of(page_size());

        // Alone: no room in the upper area, then room.
        assert_eq!(rooms.take_upper(), rooms.upper);
        assert_eq!(rooms.take_lower(), rooms.lower);
        assert_eq!(rooms.resize_lower(kept), Ok(rooms.lower));
        rooms.unmap(rooms.lower, kept);
        rooms.unmap(rooms.upper, 2 * unit);
        assert_eq!(rooms.take_lower(), rooms.lower);
        assert_eq!(rooms.resize_lower(kept), Ok(rooms.upper));
        rooms.unmap(rooms.upper, kept);

        // The number of the call of `erts_mremap` that is running (odd), or of the last (even).
        let call = AtomicUsize::new(0);
        let taken = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let (mut stayed, mut moved, mut failed) = (0, 0, None);
        /// Stops the other thread also when this one fails: the scope waits for it.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, SeqCst);
            }
        }
        std::thread::scope(|scope| {
            let _stop = Stop(&stop);
            // Takes the room once in each call, and holds it until the call has returned.
            let taker = scope.spawn(|| {
                let mut last = 0;
                while !stop.load(SeqCst) {
                    let now = call.load(SeqCst);
                    if now.is_multiple_of(2) || now == last {
                        std::thread::yield_now();
                        continue;
                    }
                    last = now;
                    let seg = rooms.take_upper();
                    if seg != 0 && call.load(SeqCst) == now {
                        taken.fetch_add(1, SeqCst);
                    }
                    while call.load(SeqCst) == now && !stop.load(SeqCst) {
                        std::thread::yield_now();
                    }
                    if seg != 0 {
                        rooms.unmap(seg, 2 * unit);
                    }
                }
            });
            while taken.load(SeqCst) < TAKEN && !taker.is_finished() {
                rooms.take_lower();
                call.fetch_add(1, SeqCst);
                let resized = rooms.resize_lower(kept);
                call.fetch_add(1, SeqCst);
                match resized {
                    Ok(at) if at == rooms.lower => stayed += 1,
                    Ok(at) if at == rooms.upper => moved += 1,
                    Ok(at) | Err((at, _)) => {
                        failed = Some((at, resized.is_ok()));
                        break;
                    }
                }
                rooms.unmap(resized.unwrap(), kept);
            }
        });
        let taken = taken.into_inner();
        assert_eq!(
            failed, None,
            "after {stayed} in place, {moved} moved and {taken} calls with the room taken"
        );
        // The room was taken in a call: the segment stayed.
        assert!(stayed >= taken && taken >= TAKEN);
        rooms.end();
    });
}

/// The move of a segment to its own area fails for the other reason: with `+MMscrpm false` the
/// system refuses the pages of the room there. The segment shrinks and grows where it lies, and
/// when it cannot grow there it is moved like a segment that has no room in its own area.
/// OTP 29.1.1 fails all three requests.
#[cfg(target_os = "linux")]
#[test]
fn a_segment_in_the_wrong_area_is_resized_when_the_system_refuses_its_room() {
    use crate::os_faults::{refusals_left, refuse_next};
    let flags = ["-MMscs", "4", "-MMscrfsd", "1024", "-MMsco", "false"];
    with_flags(&[&flags[..], &["-MMscrpm", "false"]].concat());
    on_instance_1(|| {
        let rooms = Rooms::new();
        let unit = Rooms::UNIT;
        let kept = (unit / 2).next_multiple_of(page_size());
        // Used in the super carrier, in its lower and in its upper area.
        let used = || {
            let (_, sizes, _) = mapper_state(rooms.mm);
            [sizes[3], sizes[4], sizes[5]]
        };
        assert_eq!(rooms.take_lower(), rooms.lower);
        // The last request needs more than the unit that is free where the segment lies.
        for (old_size, new_size, to) in [
            (unit, kept, rooms.lower),
            (kept, unit, rooms.lower),
            (unit, 2 * unit, rooms.upper),
        ] {
            let [all, lower, upper] = used();
            bytes_in_use(rooms.lower, old_size).fill(7);
            let mut size = new_size;
            refuse_next([1, 0, 0]);
            let at =
                arinsal_alloc::mmap::erts_mremap(rooms.mm, 0, rooms.lower, old_size, &mut size);
            assert_eq!(refusals_left(), [0; 3], "the move was not tried");
            assert_eq!((at, size), (to, new_size));
            let bytes = bytes_in_use(at, old_size.min(new_size));
            assert!(bytes.iter().all(|&byte| byte == 7));
            // It is counted where it lies now.
            let now = if to == rooms.lower {
                [lower - old_size + new_size, upper]
            } else {
                [lower - old_size, upper + new_size]
            };
            assert_eq!(used(), [all - old_size + new_size, now[0], now[1]]);
        }
        rooms.unmap(rooms.upper, 2 * unit);
        rooms.end();
    });
}

#[test]
fn random_requests_without_a_cache() {
    with_flags(&["-MMmcs", "0"]);
    random_requests(100, false);
}

#[test]
fn random_requests_with_a_cache_of_one_segment() {
    with_flags(&["-MMmcs", "1"]);
    random_requests(100, false);
}

#[test]
fn random_requests_with_the_largest_cache() {
    with_flags(&["-MMmcs", "30"]);
    random_requests(100, false);
}

/// The system refuses to map, to move and (without debug assertions, which stop at it as a debug
/// build of erts does) to unmap at random: a request fails or takes its other way, and no segment
/// in use is lost or changed.
#[cfg(target_os = "linux")]
#[test]
fn random_requests_when_the_system_refuses() {
    let munmap = if cfg!(debug_assertions) { 0 } else { 20 };
    crate::os_faults::refuse([40, 128, munmap], || random_requests(100, true));
}

/// `erts_mseg_test` ops 0x400-0x406 on instance 0, as alloc_SUITE's `allocator_test.h` uses them.
#[test]
fn mseg_test_ops_follow_erl_mseg_c() {
    run_on_scheduler(1, || {
        assert_eq!(erts_mseg_test(0x400, 0, 0, 0), 1);
        let mut size: u64 = 1;
        let seg = erts_mseg_test(0x401, &raw mut size as usize, 0, 0);
        assert_ne!(seg, 0);
        assert_eq!(size as usize, page_size());
        let mut new_size: u64 = 3 * page_size() as u64;
        let seg = erts_mseg_test(0x403, seg, size as usize, &raw mut new_size as usize);
        assert_ne!(seg, 0);
        assert_eq!(new_size as usize, 3 * page_size());
        erts_mseg_test(0x402, seg, new_size as usize, 0);
        assert!(erts_mseg_test(0x406, 0, 0, 0) >= 1);
        erts_mseg_test(0x404, 0, 0, 0);
        assert_eq!(erts_mseg_test(0x406, 0, 0, 0), 0);
    });
}

/// Whether `address` lies in a live mapping: `msync` fails with `ENOMEM` on an unmapped page, on
/// Linux and on macOS (whose `mincore` succeeds there).
fn mapped(address: *mut u8) -> bool {
    // SAFETY: `MS_ASYNC` on one page only schedules a write-back; an unmapped page is reported
    // as an error, not touched.
    let result = unsafe { libc::msync(address.cast(), page_size(), libc::MS_ASYNC) };
    result == 0
}

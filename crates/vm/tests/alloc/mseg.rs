//! Tests of `arinsal_alloc::mseg` (erl_mseg.h segment allocator).

use arinsal_alloc::mseg::*;
use arinsal_alloc::raw::page_size;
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
        .output()
        .expect("erl must be installed per task environment");
    let output = String::from_utf8_lossy(&output.stdout);
    assert!(output.contains("{amcbf,4194304}"), "{output}");
    assert!(output.contains("{rmcbf,20}"), "{output}");
    assert!(output.contains("{mcs,10}"), "{output}");
}
#[test]
fn mseg_cache_hit_counts() {
    let mut a = MsegAllocator::new(0, CacheConfig::default());
    let s = a.alloc(4096, SegmentFlags::PageAligned).unwrap();
    a.dealloc(s, MsegOptions::default());
    let s = a.alloc(4096, SegmentFlags::PageAligned).unwrap();
    assert_eq!(a.info().status.cache_hits, 1);
    a.dealloc(s, MsegOptions::default());
    a.clear_cache();
}
#[test]
fn mseg_cache_capacity_obeys_mcs() {
    let mut a = MsegAllocator::new(
        0,
        CacheConfig {
            max_cache_size: 2,
            ..Default::default()
        },
    );
    let mut segments = Vec::new();
    for _ in 0..4 {
        segments.push(a.alloc(4096, SegmentFlags::PageAligned).unwrap());
    }
    for s in segments {
        a.dealloc(s, MsegOptions::default());
    }
    assert_eq!(a.info().status.cached_segments, 2);
    a.clear_cache();
}
#[test]
fn mseg_check_cache_drops_one() {
    let mut a = MsegAllocator::new(0, CacheConfig::default());
    let s = a.alloc(4096, SegmentFlags::PageAligned).unwrap();
    a.dealloc(s, MsegOptions::default());
    assert!(a.check_cache());
    assert_eq!(a.info().status.cached_segments, 0);
}

#[test]
fn mseg_instance_counters_are_separate() {
    let mut all = instances(2, CacheConfig::default());
    let _ = all[1].alloc(4096, SegmentFlags::PageAligned).unwrap();
    assert_eq!(all[0].info().calls.alloc.count, 0);
    assert_eq!(all[1].info().calls.alloc.count, 1);
}
#[test]
fn mseg_sizes_track_realloc() {
    let mut a = MsegAllocator::new(0, CacheConfig::default());
    let s = a.alloc(4096, SegmentFlags::PageAligned).unwrap();
    let s = a
        .realloc(
            Some(s),
            8192,
            SegmentFlags::PageAligned,
            MsegOptions::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(a.info().status.size_current, s.len());
    a.dealloc(
        s,
        MsegOptions {
            cache: false,
            ..Default::default()
        },
    );
}
#[test]
fn mseg_calls_and_watermark_report() {
    let mut a = MsegAllocator::new(0, CacheConfig::default());
    let s = a.alloc(1, SegmentFlags::PageAligned).unwrap();
    a.dealloc(s, MsegOptions::default());
    let i = a.info();
    assert_eq!(i.calls.alloc.count, 1);
    assert_eq!(i.calls.dealloc.count, 1);
    assert!(i.status.segments_watermark > 0);
    a.clear_cache();
}
#[test]
fn mseg_zero_realloc_frees() {
    let mut a = MsegAllocator::new(0, CacheConfig::default());
    let s = a.alloc(4096, SegmentFlags::PageAligned).unwrap();
    assert!(
        a.realloc(
            Some(s),
            0,
            SegmentFlags::PageAligned,
            MsegOptions {
                cache: false,
                ..Default::default()
            }
        )
        .unwrap()
        .is_none()
    );
    assert_eq!(a.info().status.segments_current, 0);
}
#[test]
fn powered_cache_reuses_aligned_segment() {
    let mut a = MsegAllocator::new(0, CacheConfig::default());
    let s = a.alloc(1, SegmentFlags::PowerOfTwo).unwrap();
    assert_eq!((s.as_ptr() as usize) % superaligned_size(), 0);
    a.dealloc(s, MsegOptions::default());
    let s = a.alloc(1, SegmentFlags::PowerOfTwo).unwrap();
    assert_eq!(a.info().status.cache_hits, 1);
    a.dealloc(
        s,
        MsegOptions {
            cache: false,
            ..Default::default()
        },
    );
}
#[test]
fn realloc_respects_preserve_and_shrink_thresholds() {
    let mut a = MsegAllocator::new(0, CacheConfig::default());
    let page = page_size();
    let s = a.alloc(4 * page, SegmentFlags::PageAligned).unwrap();
    let s = a
        .realloc(
            Some(s),
            2 * page,
            SegmentFlags::PageAligned,
            MsegOptions {
                absolute_shrink_threshold: 4 * page,
                relative_shrink_threshold: 100,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(s.len(), 4 * page);
    let s = a
        .realloc(
            Some(s),
            8 * page,
            SegmentFlags::PageAligned,
            MsegOptions {
                preserve: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(s.len(), 8 * page);
    let info = a.info();
    assert_eq!(info.calls.alloc.count, 1);
    assert_eq!(info.calls.dealloc.count, 0);
    assert_eq!(info.calls.realloc.count, 2);
    a.dealloc(
        s,
        MsegOptions {
            cache: false,
            ..Default::default()
        },
    );
}
proptest! {
    #[test] fn cache_policy_matches_fifo_model(sizes in prop::collection::vec(1u16..32, 1..80)) {
        let mut a = MsegAllocator::new(0, CacheConfig { max_cache_size: 4, ..Default::default() });
        let segments = sizes.iter().map(|size| a.alloc(*size as usize * page_size(), SegmentFlags::PageAligned).unwrap()).collect::<Vec<_>>();
        let mut model_count = 0usize;
        for segment in segments {
            a.dealloc(segment, MsegOptions::default());
            model_count = (model_count + 1).min(4);
            prop_assert_eq!(a.info().status.cached_segments, model_count);
        }
        a.clear_cache();
    }
}

/// Whether `address` lies in a live mapping: `mincore` fails with `ENOMEM` on an unmapped page.
fn mapped(address: *mut u8) -> bool {
    let mut residency = [0u8; 1];
    // SAFETY: `mincore` only writes the residency byte of the one page it is asked about, and
    // reports an unmapped page as an error instead of touching it.
    let result =
        unsafe { libc::mincore(address.cast(), page_size(), residency.as_mut_ptr().cast()) };
    result == 0
}

/// `erts_mseg_cache_check` on a scheduler's instance destroys the oldest cached segment of the
/// smallest powered cache class first, then of the unpowered class (erl_mseg.c
/// `mseg_check_cache`).
#[test]
fn mseg_check_cache_evicts_oldest_in_smallest_powered_class_first() {
    arinsal_vm::nif_test_support::run_on_scheduler(1, || {
        let opts = MsegOptions {
            scheduler_specific: true,
            ..MsegOptions::default()
        };
        erts_mseg_clear_cache();
        let base = erts_mseg_info(1);
        assert_eq!(base.status.cached_segments, 0);
        let small = superaligned_size();
        let segments = [
            erts_mseg_alloc_opt(small * 2, SegmentFlags::PowerOfTwo, opts).unwrap(),
            erts_mseg_alloc_opt(small, SegmentFlags::PowerOfTwo, opts).unwrap(),
            erts_mseg_alloc_opt(small, SegmentFlags::PowerOfTwo, opts).unwrap(),
            erts_mseg_alloc_opt(small, SegmentFlags::PageAligned, opts).unwrap(),
        ];
        let addresses = segments.each_ref().map(Segment::as_ptr);
        for segment in segments {
            erts_mseg_dealloc_opt(segment, opts);
        }
        assert_eq!(erts_mseg_info(1).status.cached_segments, 4);
        let mut evicted = Vec::new();
        for victim in [addresses[1], addresses[2], addresses[0], addresses[3]] {
            erts_mseg_cache_check();
            evicted.push(victim);
            for address in addresses {
                assert_eq!(mapped(address), !evicted.contains(&address));
            }
        }
        let info = erts_mseg_info(1);
        assert_eq!(info.calls.destroy.count, base.calls.destroy.count + 4);
        assert_eq!(info.status.cached_segments, 0);
    });
}

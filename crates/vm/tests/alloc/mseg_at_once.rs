//! `arinsal_alloc::mseg` with threads on every kind of instance at the same time: schedulers, two
//! threads that share instance 0, and with `+Mdai` threads that share the instances of dirty
//! schedulers. Each thread knows what it holds, each instance what its users hold together.

use crate::bytes_in_use;
use arinsal_alloc::mseg::*;
use arinsal_alloc::raw::page_size;
use arinsal_alloc::{ErtsThrAllocData, ThreadKind, erts_alloc_register_scheduler, thread_alloc_ix};
use arinsal_vm::nif_test_support::{run_on_scheduler, start_test_schedulers_with};
use std::sync::{Arc, Barrier, Mutex};

const SCHEDULERS: usize = 4;
const BLOCKS: usize = 40;
const REQUESTS: usize = 500;
/// The values a thread fills its segments with; no two threads share one.
const VALUES: usize = 25;

struct Segment {
    seg: usize,
    size: usize,
    flags: u32,
    fill: u8,
}

impl Segment {
    fn bytes(&self) -> &'static mut [u8] {
        bytes_in_use(self.seg, self.size)
    }

    fn is_intact(&self) -> bool {
        let mut bytes = self.bytes().iter().step_by(512);
        bytes.all(|&byte| byte == self.fill)
    }
}

/// What the users of an instance hold and have asked for.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Counts {
    segments: usize,
    bytes: usize,
    allocs: u32,
    deallocs: u32,
    reallocs: u32,
}

impl Counts {
    fn of(info: &InstanceInfo) -> Self {
        Self {
            segments: info.status.segments_current,
            bytes: info.status.size_current,
            allocs: info.calls.alloc.count,
            deallocs: info.calls.dealloc.count,
            reallocs: info.calls.realloc.count,
        }
    }
}

/// The users of one instance. In every other block of requests they take turns, and the counters
/// of the instance are compared after each request; in the blocks between they do not wait for
/// each other. A scheduler is the only user of its instance, so its counters are always compared.
struct Users {
    counts: Mutex<Counts>,
    block: Barrier,
}

/// The requests of one thread to instance `ix`, a value of its own (`id`) in every segment.
/// Returns how many the system refused.
fn requests(id: usize, ix: usize, users: &Users, refused: [u8; 3]) -> usize {
    let opt = ErtsMsegOpt {
        sched_spec: ix != 0,
        ..ERTS_MSEG_DEFAULT_OPT
    };
    assert_eq!(if ix == 0 { 0 } else { thread_alloc_ix() }, ix);
    let mcs = erts_mseg_info_options(ix).max_cache_size;
    let refuses = refused != [0; 3];
    let alone = (1..=SCHEDULERS).contains(&ix);
    assert!((id + 1) * VALUES <= 256);
    let page = page_size();
    let mut random = 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(id as u64 + 1);
    let mut next = |below: usize| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        (random >> 20) as usize % below
    };
    let mut live: Vec<Segment> = Vec::new();
    let mut failed = 0;
    #[cfg(target_os = "linux")]
    crate::os_faults::refuse_here(refused);
    for block in 0..BLOCKS {
        users.block.wait();
        let in_turn = alone || block % 2 == 1;
        // Each thread uses much for a while and then little.
        let most = if (block + id).is_multiple_of(3) {
            24
        } else {
            6
        };
        for i in 0..REQUESTS {
            let mut turn = in_turn.then(|| users.counts.lock().unwrap());
            let fill = (id * VALUES + i % VALUES) as u8;
            let mut now = Counts::default();
            let mut gone = 0;
            match next(4) {
                0 if !live.is_empty() => {
                    let at = next(live.len());
                    let old = &mut live[at];
                    assert!(old.is_intact());
                    let mut size = (1 + next(60)) * page;
                    let seg = erts_mseg_realloc_opt(old.seg, old.size, &mut size, old.flags, &opt);
                    now.reallocs = 1;
                    if seg == 0 {
                        assert!(refuses, "a segment could not be resized");
                        assert_eq!(size, old.size);
                        assert!(old.is_intact());
                        failed += 1;
                    } else {
                        (gone, now.bytes) = (old.size, size);
                        old.seg = seg;
                        old.size = size.min(old.size);
                        assert!(old.is_intact());
                        old.size = size;
                        old.fill = fill;
                        old.bytes().fill(fill);
                    }
                }
                _ if live.len() >= most => {
                    let old = live.swap_remove(next(live.len()));
                    assert!(old.is_intact());
                    erts_mseg_dealloc_opt(old.seg, old.size, old.flags, &opt);
                    now.deallocs = 1;
                    gone = old.size;
                }
                kind => {
                    let flags = if kind == 1 {
                        ERTS_MSEG_FLG_2POW
                    } else {
                        ERTS_MSEG_FLG_NONE
                    };
                    let asked = (1 + next(60)) * page;
                    let mut size = asked;
                    let seg = erts_mseg_alloc_opt(&mut size, flags, &opt);
                    now.allocs = 1;
                    if seg == 0 {
                        assert!(refuses, "no segment");
                        assert_eq!(size, 0);
                        failed += 1;
                    } else {
                        assert!(size >= asked);
                        if flags == ERTS_MSEG_FLG_2POW {
                            assert!(seg.is_multiple_of(erts_mseg_unit_size()));
                        }
                        now.bytes = size;
                        now.segments = 1;
                        let new = Segment {
                            seg,
                            size,
                            flags,
                            fill,
                        };
                        new.bytes().fill(fill);
                        live.push(new);
                    }
                }
            }
            let mut later = None;
            let counts = turn
                .as_deref_mut()
                .unwrap_or_else(|| &mut **later.insert(users.counts.lock().unwrap()));
            counts.segments = counts.segments + now.segments - now.deallocs as usize;
            counts.bytes = counts.bytes + now.bytes - gone;
            counts.allocs += now.allocs;
            counts.deallocs += now.deallocs;
            counts.reallocs += now.reallocs;
            if in_turn {
                let info = erts_mseg_info(ix, false);
                assert_eq!(Counts::of(&info), *counts, "instance {ix}");
                assert!(info.status.cached_segments <= mcs);
            }
            drop(later);
            drop(turn);
            // A segment that lies unused for a while is still its owner's.
            if i % 100 == 99 {
                assert!(live.iter().all(Segment::is_intact));
            }
        }
        // The caches of dirty instances are looked at by the threads of instance 0.
        if ix <= SCHEDULERS {
            erts_mseg_cache_check();
            erts_mseg_cache_check_step();
        }
    }
    #[cfg(target_os = "linux")]
    crate::os_faults::refuse_here([0; 3]);
    // The other user compares until its last request.
    users.block.wait();
    for old in live {
        assert!(old.is_intact());
        erts_mseg_dealloc_opt(old.seg, old.size, old.flags, &opt);
    }
    failed
}

/// All threads at once in a runtime with `flags` and `dirty` instances of dirty schedulers. With
/// `refused` the system refuses these calls out of 256 of `mmap`, `mremap` and `munmap`: a request
/// fails then and leaves the segments as they are. Returns the information of every instance.
fn at_once(flags: &[&str], dirty: usize, refused: [u8; 3]) -> Vec<InstanceInfo> {
    start_test_schedulers_with(SCHEDULERS, flags);
    // The others would wait for a thread that failed.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        std::process::abort();
    }));
    let instances = 1 + SCHEDULERS + dirty;
    let infos = || -> Vec<_> { (0..instances).map(|ix| erts_mseg_info(ix, false)).collect() };
    let clear = || {
        for ix in 1..=SCHEDULERS {
            run_on_scheduler(ix, erts_mseg_clear_cache);
        }
    };
    clear();
    let mapped = mapper_use();
    let before = infos();
    let users: Arc<Vec<Users>> = Arc::new(
        before
            .iter()
            .map(|info| Users {
                counts: Mutex::new(Counts::of(info)),
                block: Barrier::new(if (1..=SCHEDULERS).contains(&info.instance) {
                    1
                } else {
                    2
                }),
            })
            .collect(),
    );
    let shared = [0].into_iter().chain(1 + SCHEDULERS..instances);
    let failed: usize = std::thread::scope(|scope| {
        let mut threads = Vec::new();
        for ix in 1..=SCHEDULERS {
            let users = users.clone();
            threads.push(scope.spawn(move || {
                run_on_scheduler(ix, move || requests(ix, ix, &users[ix], refused))
            }));
        }
        for (id, ix) in shared.flat_map(|ix| [ix, ix]).enumerate() {
            let users = users.clone();
            threads.push(scope.spawn(move || {
                if ix != 0 {
                    // Dirty CPU schedulers share the instances in turn (erl_alloc.c).
                    let no = ix - SCHEDULERS + id % 2 * dirty;
                    let data = Box::leak(Box::new(ErtsThrAllocData::new()));
                    erts_alloc_register_scheduler(ThreadKind::DirtyCpu(no), data);
                }
                // Schedulers have the numbers 1 to `SCHEDULERS`.
                let thread = if id == 0 { 0 } else { SCHEDULERS + id };
                let failed = requests(thread, ix, &users[ix], refused);
                erts_mseg_clear_cache();
                failed
            }));
        }
        let failures = threads
            .into_iter()
            .map(|thread| thread.join().expect("a thread"));
        failures.sum()
    });
    assert_eq!(failed != 0, refused != [0; 3], "{failed} requests failed");
    let after = infos();
    for (info, (users, before)) in after.iter().zip(users.iter().zip(&before)) {
        let counts = users.counts.lock().unwrap();
        let now = Counts::of(info);
        assert_eq!((now.allocs, now.reallocs), (counts.allocs, counts.reallocs));
        assert_eq!(info.status.segments_current, before.status.segments_current);
        assert_eq!(info.status.size_current, before.status.size_current);
    }
    clear();
    assert!(infos().iter().all(|info| info.status.cached_segments == 0));
    // The mapper does not count memory that the system refused to unmap.
    if refused[2] == 0 {
        assert_eq!(mapper_use(), mapped);
    }
    after
}

/// Bytes that `erts_dflt_mmapper` counts as mapped by the system and as used in its super carrier.
fn mapper_use() -> (usize, usize) {
    use arinsal_alloc::mmap::{ERTS_DFLT_MMAPPER, ErtsMmapInfoStruct, erts_mmap_info};
    let mut info = ErtsMmapInfoStruct::default();
    erts_mmap_info(&ERTS_DFLT_MMAPPER, &mut info);
    (info.os_used, info.sizes[3])
}

fn cache_hits(infos: &[InstanceInfo]) -> Vec<bool> {
    infos
        .iter()
        .map(|info| info.status.cache_hits != 0)
        .collect()
}

/// `+MMmcs 10`: a full cache destroys its smallest segment for a larger one.
#[test]
fn segments_at_once_with_the_default_cache() {
    assert_eq!(cache_hits(&at_once(&[], 0, [0; 3])), [true; 5]);
}

#[test]
fn segments_at_once_with_the_largest_cache() {
    assert_eq!(
        cache_hits(&at_once(&["-MMmcs", "30"], 0, [0; 3])),
        [true; 5]
    );
}

/// `+MMmcs 1`: every segment freed and every rest of one competes for the only place.
#[test]
fn segments_at_once_with_a_cache_of_one_segment() {
    assert_eq!(cache_hits(&at_once(&["-MMmcs", "1"], 0, [0; 3])), [true; 5]);
}

#[test]
fn segments_at_once_without_a_cache() {
    let infos = at_once(&["-MMmcs", "0"], 0, [0; 3]);
    assert_eq!(cache_hits(&infos), [false; 5]);
}

/// `+Mdai 2`: two threads on each instance of dirty schedulers.
#[test]
fn segments_at_once_with_dirty_instances() {
    assert_eq!(cache_hits(&at_once(&["-Mdai", "2"], 2, [0; 3])), [true; 7]);
}

#[test]
fn segments_at_once_with_dirty_instances_and_a_cache_of_one_segment() {
    let flags = ["-Mdai", "2", "-MMmcs", "1"];
    assert_eq!(cache_hits(&at_once(&flags, 2, [0; 3])), [true; 7]);
}

/// A super carrier that is full at once: segments of its two areas and segments mapped by the
/// system lie in the caches.
#[test]
fn segments_at_once_with_a_super_carrier() {
    let flags = [
        "-MMscs",
        "8",
        "-MMscrfsd",
        "4096",
        "-MMsco",
        "false",
        "-Mdai",
        "2",
    ];
    at_once(&flags, 2, [0; 3]);
}

/// The system refuses to map, to move and (without debug assertions, which stop at it as a debug
/// build of erts does) to unmap at random, for every thread.
#[cfg(target_os = "linux")]
#[test]
fn segments_at_once_when_the_system_refuses() {
    let munmap = if cfg!(debug_assertions) { 0 } else { 20 };
    at_once(&["-MMmcs", "30", "-Mdai", "2"], 2, [40, 128, munmap]);
}

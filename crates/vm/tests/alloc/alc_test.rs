//! `erts_alc_test` through its exported C symbol, as alloc_SUITE's C drivers
//! (`alloc_SUITE_data/allocator_test.h`) reach it: `START_ALC`/`STOP_ALC` allocators, their
//! blocks and carriers, the test carrier pool and the ethread ops.
//! Port of erts/emulator/test/alloc_SUITE_data (basic.c, cpool.c, threads.c), OTP-29.1.1.

use arinsal_vm::nif_test_support::start_test_schedulers;
use std::ffi::{CString, c_char, c_void};

type ErtsAlcTestFn = extern "C" fn(usize, usize, usize, usize) -> usize;

/// `erts_alc_test`, resolved by name from the running image as a NIF library resolves it.
fn alc_test() -> ErtsAlcTestFn {
    start_test_schedulers(1);
    erts_alc_test_symbol()
}

/// The `erts_alc_test` symbol of the running image.
fn erts_alc_test_symbol() -> ErtsAlcTestFn {
    let name = CString::new("erts_alc_test").unwrap();
    // SAFETY: dlsym on the global namespace with a NUL-terminated name.
    let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    assert!(!sym.is_null(), "erts_alc_test is not exported");
    // SAFETY: the symbol is `extern "C" fn(usize, usize, usize, usize) -> usize`.
    unsafe { std::mem::transmute::<*mut c_void, ErtsAlcTestFn>(sym) }
}

const START_ALC: usize = 0xf03;
const STOP_ALC: usize = 0xf04;
const ALLOC: usize = 0xf00;
const REALLOC: usize = 0xf01;
const FREE: usize = 0xf02;

fn start_alc(t: ErtsAlcTestFn, name: &CString, argv: &[&str]) -> usize {
    let args: Vec<CString> = argv.iter().map(|a| CString::new(*a).unwrap()).collect();
    let mut ptrs: Vec<*const c_char> = args.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let argv = if argv.is_empty() {
        0
    } else {
        ptrs.as_ptr() as usize
    };
    t(START_ALC, name.as_ptr() as usize, 0, argv)
}

/// basic.c: a goodfit `START_ALC` allocator serves, resizes and frees blocks in its main
/// carrier, and stops.
#[test]
fn start_alc_allocates_in_its_main_carrier() {
    let t = alc_test();
    let name = CString::new("basic_").unwrap();
    let a = start_alc(t, &name, &[]);
    assert_ne!(a, 0);
    assert_eq!(t(0xf06, a, 0, 0), 1, "IS_THREAD_SAFE");
    let p = t(ALLOC, a, 100, 0);
    assert_ne!(p, 0);
    let blk = t(0x005, p, 0, 0);
    assert!(t(0x001, blk, 0, 0) >= 100, "UMEM_SZ");
    let crr = t(0x010, a, 0, 0);
    assert_eq!(t(0x01c, blk, 0, 0), crr, "BLK_TO_MBC is FIRST_MBC");
    let q = t(REALLOC, a, p, 1000);
    assert_ne!(q, 0);
    assert!(t(0x001, t(0x005, q, 0, 0), 0, 0) >= 1000);
    t(FREE, a, q, 0);
    t(STOP_ALC, a, 0, 0);
}

/// `-tas aoffcaobf`: the switches of `handle_au_arg` select the strategy and threshold.
#[test]
fn start_alc_takes_t_switches() {
    let t = alc_test();
    let name = CString::new("rbtree_aoffcaobf_").unwrap();
    let a = start_alc(t, &name, &["-tas", "aoffcaobf"]);
    assert_ne!(a, 0);
    assert_eq!(t(0x500, a, 0, 0), 1, "IS_AOBF");
    t(STOP_ALC, a, 0, 0);
    assert_eq!(
        start_alc(t, &name, &["as", "bf"]),
        0,
        "an argument that is not -t..."
    );
}

/// cpool.c: zero carriers of a `START_ALC` allocator go in and out of the test pool, which
/// the allocator has whether or not its pool is enabled, and the pool ends empty.
#[test]
fn start_alc_uses_the_test_carrier_pool() {
    const THREADS: usize = 10;
    const CARRIERS: usize = 10_000;
    const OFFSET: usize = 5;
    let t = alc_test();
    let name = CString::new("Zero carrier allocator").unwrap();
    let a = start_alc(t, &name, &[]);
    let zcrr_sz = t(0x01f, 0, 0, 0);
    let block = t(ALLOC, a, zcrr_sz * THREADS * CARRIERS, 0);
    assert_ne!(block, 0);
    let crr = move |th: usize, c: usize| block + (th * CARRIERS + c) * zcrr_sz;
    for th in 0..THREADS {
        for c in 0..CARRIERS {
            assert_eq!(t(0x020, a, crr(th, c), 0), crr(th, c), "ZERO_CRR_INIT");
        }
    }
    let handles: Vec<_> = (0..THREADS)
        .map(|th| {
            std::thread::spawn(move || {
                for i in 0..CARRIERS + OFFSET {
                    if i < CARRIERS {
                        t(0x021, a, crr(th, i), 0);
                        if i & 0x7 == 0 {
                            assert_eq!(t(0x024, a, crr(th, i), 0), 1);
                        }
                    }
                    if let Some(d) = i.checked_sub(OFFSET) {
                        t(0x022, a, crr(th, d), 0);
                        if d & 0x7 == 0 {
                            assert_eq!(t(0x024, a, crr(th, d), 0), 0);
                        }
                    }
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(t(0x023, a, 0, 0), 1, "CPOOL_IS_EMPTY");
    t(FREE, a, block, 0);
    t(STOP_ALC, a, 0, 0);
}

struct Shared {
    mtx: usize,
    cnd: usize,
    count: usize,
    t: ErtsAlcTestFn,
}

extern "C" fn thread_func(arg: *mut c_void) -> *mut c_void {
    // SAFETY: `arg` is the `Shared` of the test, which joins this thread before it is dropped.
    let shared = unsafe { &mut *arg.cast::<Shared>() };
    let t = shared.t;
    t(0xf0a, shared.mtx, 0, 0);
    shared.count += 1;
    t(0xf0e, shared.cnd, 0, 0);
    t(0xf0b, shared.mtx, 0, 0);
    std::ptr::null_mut()
}

/// threads.c: the ethread ops create and join threads that meet under a test mutex and
/// condition, all in `ERTS_ALC_T_TEST` blocks.
#[test]
fn ethread_ops_create_join_and_wait() {
    let t = alc_test();
    let mut shared = Shared {
        mtx: t(0xf08, 0, 0, 0),
        cnd: t(0xf0c, 0, 0, 0),
        count: 0,
        t,
    };
    let arg = &raw mut shared as usize;
    let tids: Vec<usize> = (0..4)
        .map(|_| t(0xf10, thread_func as *const () as usize, arg, 0))
        .collect();
    t(0xf0a, shared.mtx, 0, 0);
    // SAFETY: `count` is only touched under the test mutex.
    while unsafe { std::ptr::read_volatile(&raw const shared.count) } < 4 {
        t(0xf0f, shared.cnd, shared.mtx, 0);
    }
    t(0xf0b, shared.mtx, 0, 0);
    for tid in tids {
        t(0xf11, tid, 0, 0);
    }
    t(0xf0d, shared.cnd, 0, 0);
    t(0xf09, shared.mtx, 0, 0);
    let p = t(0xf14, 64, 0, 0);
    let p = t(0xf16, p, 4096, 0);
    assert_ne!(p, 0);
    t(0xf15, p, 0, 0);
}

/// `GET_TEST_MBC_SIZE` (op 0xf18) is `largest_mbc_size` of test_alloc's instance 0:
/// `MAX(lmbcs, smbcs)` as erts_alcu_start sets it.
#[test]
fn get_test_mbc_size_is_the_largest_mbc_size() {
    early_init_alloc(
        1,
        0,
        &mut [
            "beam", "-MZe", "true", "-MZlmbcs", "512", "-MZsmbcs", "1024",
        ]
        .map(String::from)
        .to_vec(),
    )
    .unwrap();
    let t = erts_alc_test_symbol();
    assert_eq!(t(0xf18, 0, 0, 0), 1024 * 1024);
}

/// bucket_index.c: walking block sizes upwards from `MIN_BLK_SZ`, goodfit's `BKT_IX` (0x100)
/// steps one bucket at a time, each change lands on that bucket's `BKT_MIN_SZ` (0x101), and
/// all `NO_OF_BKTS` (0x102) buckets are met, for the default and three `sbct` values.
#[test]
fn gfalc_bucket_index_steps_through_every_bucket() {
    let t = alc_test();
    let name = CString::new("bkt_ix_").unwrap();
    let no_of_bkts = t(0x102, 0, 0, 0);
    assert_eq!(no_of_bkts, 256);
    for sbct in [1usize, 0, 1024, 10240] {
        let sbct_arg = sbct.to_string();
        let argv: &[&str] = if sbct == 0 {
            &["-tas", "gf"]
        } else {
            &["-tas", "gf", "-tsbct", &sbct_arg]
        };
        let a = start_alc(t, &name, argv);
        assert_ne!(a, 0);
        let max_cont_test_sz = (2 * sbct * 1024).max(1_000_000);
        let mut sz = t(0x017, a, 0, 0);
        let mut prev_bi = usize::MAX;
        let mut no_changes = 0;
        while sz < (1 << 31) - 1 {
            let bi = t(0x100, a, sz, 0);
            if prev_bi != bi {
                assert_eq!(prev_bi.wrapping_add(1), bi, "sbct {sbct}, size {sz}");
                assert_eq!(t(0x101, a, bi, 0), sz, "BKT_MIN_SZ, sbct {sbct}");
                no_changes += 1;
            }
            prev_bi = bi;
            sz += if sz < max_cont_test_sz {
                1
            } else {
                100_000_000
            };
        }
        assert_eq!(no_changes, no_of_bkts, "sbct {sbct}");
        t(STOP_ALC, a, 0, 0);
    }
}

/// bucket_mask.c: freeing the one block of a bucket sets that bucket's bit, so `FIND_BKT`
/// (0x103) from it finds it; allocating it again clears the bit; an empty mask is `-1`.
// Port of erts/emulator/test/alloc_SUITE_data/bucket_mask.c (testcase_run), OTP-29.1.1.
#[test]
fn gfalc_find_bucket_follows_the_bucket_mask() {
    const SBCT: usize = 512 * 1024;
    let t = alc_test();
    let find_bkt = |a, i| t(0x103, a, i, 0) as i32;
    let sbct = (SBCT / 1024) * 1024;
    let ablk_hdr_sz = t(0x016, 0, 0, 0);
    let no_bkts = t(0x102, 0, 0, 0);
    let sbct_arg = format!("-tsbct{}", sbct / 1024);

    let name = CString::new("bkt_mask_1_").unwrap();
    let a = start_alc(t, &name, &["-tasgf", "-tmmbcs0", &sbct_arg]);
    assert_ne!(a, 0);
    let min_blk_sz = t(0x017, a, 0, 0);
    let mut smbcs = (no_bkts * size_of::<usize>() + min_blk_sz) + min_blk_sz;
    let mut bi_tests = no_bkts;
    for i in 0..no_bkts {
        let sz = t(0x101, a, i, 0);
        if sz >= sbct {
            bi_tests = i;
            break;
        }
        smbcs += sz + min_blk_sz;
    }
    t(STOP_ALC, a, 0, 0);
    smbcs /= 1024;
    smbcs += 1;
    let smbcs_arg = format!("-tsmbcs{smbcs}");

    let name = CString::new("bkt_mask_2_").unwrap();
    let a = start_alc(t, &name, &["-tasgf", "-tmmbcs0", &sbct_arg, &smbcs_arg]);
    assert_ne!(a, 0);
    let blk_array = t(ALLOC, a, no_bkts * size_of::<usize>(), 0);
    assert_ne!(blk_array, 0);
    let mut blk = Vec::new();
    let mut fences = Vec::new();
    for i in 0..bi_tests {
        let sz = t(0x101, a, i, 0);
        blk.push(t(ALLOC, a, sz - ablk_hdr_sz, 0));
        fences.push(t(ALLOC, a, size_of::<usize>(), 0));
        assert!(blk[i] != 0 && fences[i] != 0);
    }
    let mut link = *fences.last().unwrap();
    let mut pads = Vec::new();
    loop {
        // The last allocated block is followed by the carrier's last, free, block.
        let tmp = t(0x018, t(0x005, link, 0, 0), 0, 0);
        assert_ne!(t(0x004, tmp, 0, 0), 0, "IS_LAST_BLK");
        let mut sz = t(0x000, tmp, 0, 0);
        let residue = if sz >= sbct {
            let residue = sz - (sbct - min_blk_sz);
            sz = sbct - min_blk_sz;
            residue
        } else {
            0
        };
        link = t(ALLOC, a, sz - ablk_hdr_sz, 0);
        assert_ne!(link, 0);
        pads.push(link);
        if residue == 0 {
            break;
        }
    }
    assert!(find_bkt(a, 0) < 0, "FIND_BKT on an empty mask");
    for (i, b) in blk.iter_mut().enumerate() {
        let sz = t(0x101, a, i, 0);
        t(FREE, a, *b, 0);
        assert_eq!(
            find_bkt(a, i),
            i as i32,
            "bucket {i} after its block is freed"
        );
        *b = t(ALLOC, a, sz - ablk_hdr_sz, 0);
        assert_ne!(
            find_bkt(a, i),
            i as i32,
            "bucket {i} after its block is taken again"
        );
    }
    for p in blk.into_iter().chain(fences) {
        t(FREE, a, p, 0);
    }
    t(FREE, a, blk_array, 0);
    assert_eq!(
        find_bkt(a, 0),
        no_bkts as i32 - 1,
        "the freed carrier space"
    );
    for p in pads.into_iter().rev() {
        t(FREE, a, p, 0);
    }
    assert!(find_bkt(a, 0) < 0, "FIND_BKT after the pads are freed");
    t(STOP_ALC, a, 0, 0);
}

/// rbtree.c: the free-block tree of a bestfit / aobf `START_ALC` allocator, walked through
/// `erts_bfalc_test` (0x2xx): a black root, consistent parent links, no red node with a red
/// child, and bestfit's same-size lists hanging off tree nodes with their back links.
#[test]
fn bfalc_tree_is_a_red_black_tree() {
    let t = alc_test();
    for (strategy, aobf) in [("bf", 0), ("aobf", 1)] {
        let name = CString::new(format!("rbtree_{strategy}_")).unwrap();
        let a = start_alc(t, &name, &["-tas", strategy, "-tmmbcs", "1024"]);
        assert_ne!(a, 0);
        assert_eq!(t(0x200, a, 0, 0), aobf, "IS_AOBF");
        assert_eq!(t(0x20a, a, 0, 0), 1 - aobf, "IS_BF");
        assert_eq!(t(0x208, a, 0, 0), 1, "IS_BF_ALGO");
        let blocks: Vec<usize> = (0..400)
            .map(|i| t(ALLOC, a, 16 + (i % 7) * 40, 0))
            .collect();
        for b in blocks.iter().step_by(2) {
            t(FREE, a, *b, 0);
        }
        let root = t(0x201, a, 0, 0);
        assert_ne!(root, 0);
        assert_eq!(t(0x202, root, 0, 0), 0, "root parent");
        assert_eq!(t(0x206, root, 0, 0), 1, "IS_BLACK root");
        let mut stack = vec![root];
        let mut nodes = 0;
        while let Some(node) = stack.pop() {
            nodes += 1;
            // Only `bf_link_free_block` sets `TREE_NODE_FLG`.
            assert_eq!(t(0x207, node, 0, 0), 1 - aobf, "IS_TREE_NODE");
            for child in [t(0x203, node, 0, 0), t(0x204, node, 0, 0)] {
                if child != 0 {
                    assert_eq!(t(0x202, child, 0, 0), node, "child's parent");
                    assert!(t(0x206, node, 0, 0) == 1 || t(0x206, child, 0, 0) == 1);
                    stack.push(child);
                }
            }
            if aobf == 0 {
                let mut prev = node;
                let mut elem = t(0x205, node, 0, 0);
                while elem != 0 {
                    assert_eq!(t(0x207, elem, 0, 0), 0, "a list element is no tree node");
                    assert_eq!(t(0x20b, elem, 0, 0), prev, "BF_LIST_PREV");
                    prev = elem;
                    elem = t(0x205, elem, 0, 0);
                }
            }
        }
        assert!(nodes > 0);
        for b in blocks.iter().skip(1).step_by(2) {
            t(FREE, a, *b, 0);
        }
        t(STOP_ALC, a, 0, 0);
    }
}

/// mseg_clear_cache.c: segments from `MSEG_ALLOC` (0x401) count in `MSEG_NO` (0x405); the freed
/// half goes to the cache (`MSEG_CACHE_SIZE`, 0x406), which `MSEG_CLEAR_CACHE` (0x404) empties.
#[test]
fn mseg_clear_cache_empties_the_segment_cache() {
    const MAX_SEGS: usize = 10;
    let t = alc_test();
    assert_eq!(t(0x400, 0, 0, 0), 1, "HAVE_MSEG");
    let mut seg = [(0usize, 0usize); MAX_SEGS];
    for s in &mut seg {
        s.1 = 1 << 18;
        s.0 = t(0x401, std::ptr::from_mut(&mut s.1) as usize, 0, 0);
        assert_ne!(s.0, 0);
        assert!(s.1 >= 1 << 18);
    }
    assert!(t(0x405, 0, 0, 0) >= MAX_SEGS, "MSEG_NO");
    for s in seg[MAX_SEGS / 2..].iter_mut().rev() {
        t(0x402, s.0, s.1, 0);
        *s = (0, 0);
    }
    assert!(t(0x405, 0, 0, 0) >= MAX_SEGS / 2, "MSEG_NO");
    assert!(t(0x406, 0, 0, 0) > 0, "MSEG_CACHE_SIZE");
    t(0x404, 0, 0, 0);
    assert_eq!(
        t(0x406, 0, 0, 0),
        0,
        "MSEG_CACHE_SIZE after MSEG_CLEAR_CACHE"
    );
    for s in &seg[..MAX_SEGS / 2] {
        t(0x402, s.0, s.1, 0);
    }
}

type MbcHook = extern "C" fn(usize, usize);

static CREATED: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
static ORIG_CREATING_MBC: std::sync::Mutex<Option<MbcHook>> = std::sync::Mutex::new(None);

/// migration.c `my_creating_mbc`: the original callback, then the test's own bookkeeping.
extern "C" fn my_creating_mbc(allctr: usize, crr: usize) {
    if let Some(orig) = *ORIG_CREATING_MBC.lock().unwrap() {
        orig(allctr, crr);
    }
    CREATED.lock().unwrap().push(crr);
}

extern "C" fn my_destroying_mbc(_allctr: usize, _crr: usize) {}

/// migration.c: `SET_TEST_MBC_USER_HEADER` (0xf17) on test_alloc swaps in the test's carrier
/// callbacks, hands back aoff's own (`aoff_creating_mbc`, no `destroying_mbc` outside DEBUG)
/// and returns the old header size: a new carrier's first block starts past the user header.
/// Once a carrier exists the op refuses with `-1`.
#[test]
fn set_test_mbc_user_header_hooks_test_alloc_carriers() {
    early_init_alloc(
        1,
        0,
        &mut ["beam", "-MZe", "true"].map(String::from).to_vec(),
    )
    .unwrap();
    let t = erts_alc_test_symbol();
    const USER_HDR: usize = 20;
    let mut creating: Option<MbcHook> = Some(my_creating_mbc);
    let mut destroying: Option<MbcHook> = Some(my_destroying_mbc);
    let offset = t(
        0xf17,
        USER_HDR,
        std::ptr::from_mut(&mut creating) as usize,
        std::ptr::from_mut(&mut destroying) as usize,
    );
    assert_ne!(offset, usize::MAX);
    assert!(creating.is_some(), "aoff_creating_mbc handed back");
    assert!(
        destroying.is_none(),
        "aoff has no destroying_mbc outside DEBUG"
    );
    *ORIG_CREATING_MBC.lock().unwrap() = creating;
    let p = t(0xf14, 100, 0, 0);
    assert_ne!(p, 0);
    let blk = t(0x025, p, 0, 0);
    let crr = t(0x01c, blk, 0, 0);
    assert_eq!(CREATED.lock().unwrap().as_slice(), &[crr]);
    assert_eq!(
        blk,
        crr + offset + USER_HDR.next_multiple_of(8),
        "MBC_TO_FIRST_BLK"
    );
    let mut again: Option<MbcHook> = None;
    let mut again_d: Option<MbcHook> = None;
    assert_eq!(
        t(
            0xf17,
            0,
            std::ptr::from_mut(&mut again) as usize,
            std::ptr::from_mut(&mut again_d) as usize,
        ),
        usize::MAX,
        "a carrier exists"
    );
    t(0xf15, p, 0, 0);
}

/// `+MZramv` selects `erts_alcu_realloc_mv_*` (erl_alloc.c set_au_allocator, handle_au_arg):
/// a shrinking realloc that fits in place moves the block only with `ramv`.
fn ramv_realloc_moves(ramv: &str) -> bool {
    early_init_alloc(
        1,
        0,
        &mut ["beam", "-MZe", "true", "-MZramv", ramv]
            .map(String::from)
            .to_vec(),
    )
    .unwrap();
    let t = erts_alc_test_symbol();
    let p = t(0xf14, 256, 0, 0);
    assert_ne!(p, 0);
    let q = t(0xf16, p, 128, 0);
    assert_ne!(q, 0);
    t(0xf15, q, 0, 0);
    q != p
}

#[test]
fn ramv_true_realloc_always_moves() {
    assert!(ramv_realloc_moves("true"));
}

#[test]
fn ramv_false_realloc_shrinks_in_place() {
    assert!(!ramv_realloc_moves("false"));
}

/// The `early_init` steps up to `erts_alloc_init`: the thread
/// progress pre-init and the aux-work timeout storage of `erts_early_init_scheduling`, then
/// `erts_alloc_init` with `argv`.
// Port of erts/emulator/beam/erl_init.c (early_init), OTP-29.1.1.
fn early_init_alloc(
    schedulers: usize,
    dirty_cpu_schedulers: usize,
    argv: &mut Vec<String>,
) -> Result<(), arinsal_alloc::typed::AlreadyConfigured> {
    arinsal_thr_progress::erts_thr_progress_pre_init();
    arinsal_erts_process::aux_work_tmo::aux_work_timeout_early_init(
        schedulers + 1 + dirty_cpu_schedulers,
    );
    arinsal_alloc::typed::erts_alloc_init(schedulers, dirty_cpu_schedulers, argv)
}

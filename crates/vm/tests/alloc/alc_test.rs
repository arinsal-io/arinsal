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

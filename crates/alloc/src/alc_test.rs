//! `erts_alc_test`: the C entry of the invasive allocator tests. alloc_SUITE's C test drivers
//! (`allocator_test.h`) resolve the symbol from the emulator and pass raw `Allctr_t *`,
//! block, carrier, mutex, condition and thread addresses through it.
//!
//! Port of erts/emulator/beam/erl_alloc.c (erts_alc_test), OTP-29.1.1.

mod raw;

use crate::alloc_util::{
    AllocUtil, AllocUtilOptions, Allocation, Strategy, erts_alcu_test, erts_aoffalc_test,
    erts_bfalc_test, erts_gfalc_test,
};
use crate::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};

/// `ERTS_ALC_A_TEST` as an index of [`crate::typed::ALLOCATOR_NAMES`].
const TEST_ALLOC_IX: usize = crate::typed::ALLOCATOR_NAMES.len() - 1;

/// `ERTS_ALC_TEST_ABORT`: `erts_exit(ERTS_ABORT_EXIT, "%s:%d: Internal error\n")`.
fn alc_test_abort() -> ! {
    eprintln!("{}:{}: Internal error", file!(), line!());
    std::process::abort()
}

/// `erts_alloc(ERTS_ALC_T_TEST, size)`.
fn test_alloc(size: usize) -> usize {
    erts_alloc_fnf(ErtsAlcType::TEST, size)
        .unwrap_or_else(|_| crate::typed::erts_alloc_enomem(ErtsAlcType::TEST, size))
        .as_ptr()
        .expose_provenance()
}

/// `erts_free(ERTS_ALC_T_TEST, ptr)`.
fn test_free(ptr: usize) {
    if let Some(block) = std::ptr::NonNull::new(std::ptr::with_exposed_provenance_mut(ptr)) {
        erts_free(ErtsAlcType::TEST, block);
    }
}

/// `erts_alcu_alloc_ts` / `erts_alcu_alloc` of op `0xf00`: the payload, or NULL.
fn alcu_alloc(allctr: usize, size: usize) -> usize {
    crate::raw::with_allctr_ts(allctr, |state| {
        state.alloc(size).map_or(0, Allocation::payload_address)
    })
}

/// `erts_alcu_realloc_ts` / `erts_alcu_realloc` of op `0xf01`: a NULL `ptr` allocates.
fn alcu_realloc(allctr: usize, ptr: usize, size: usize) -> usize {
    if ptr == 0 {
        return alcu_alloc(allctr, size);
    }
    crate::raw::with_allctr_ts(allctr, |state| {
        let old = Allocation::from_payload(std::ptr::with_exposed_provenance_mut(ptr), 0);
        state
            .realloc(old, size, &mut None)
            .map_or(0, Allocation::payload_address)
    })
}

/// `erts_alcu_free_ts` / `erts_alcu_free` of op `0xf02`: a NULL `ptr` is ignored.
fn alcu_free(allctr: usize, ptr: usize) {
    if ptr == 0 {
        return;
    }
    crate::raw::with_allctr_ts(allctr, |state| {
        let block = Allocation::from_payload(std::ptr::with_exposed_provenance_mut(ptr), 0);
        state.free(block).unwrap_or_else(|_| alc_test_abort());
    });
}

/// Op `0xf03` (`START_ALC`): a thread-safe allocator numbered `ERTS_ALC_A_TEST`, goodfit with
/// the default options (`SET_DEFAULT_ALLOC_OPTS`) unless `argv` (NULL-terminated `-t<switch>
/// <value>` pairs, `handle_au_arg`) says otherwise; NULL when an argument is not `-t...`.
fn start_alc(argv: &[&str]) -> usize {
    let mut spec = crate::allocator::initial_specs()[crate::typed::ALLOCATOR_NAMES.len() - 1];
    spec.strategy = Strategy::GoodFit;
    spec.options = AllocUtilOptions::default();
    let mut i = 0;
    while i < argv.len() {
        if !argv[i].starts_with("-t") {
            return 0;
        }
        crate::handle_args::handle_au_arg(&mut spec, 2, argv, &mut i, false);
        i += 1;
    }
    let storage = test_alloc(std::mem::size_of::<crate::raw::Allctr>());
    let mut allocator = AllocUtil::new_for_instance(
        &mut spec.strategy,
        spec.options,
        "test_alloc",
        0,
        true,
        None,
        storage,
    );
    allocator
        .initialize_main_carrier()
        .unwrap_or_else(|_| alc_test_abort());
    allocator.into_raw()
}

/// Op `0xf04` (`STOP_ALC`): `erts_alcu_stop`, then `erts_free(ERTS_ALC_T_TEST, allctr)`.
fn stop_alc(allctr: usize) {
    AllocUtil::from_raw(allctr).stop();
    crate::raw::allctr_drop_at(allctr);
    test_free(allctr);
}

/// The callback as the `void *` erts compares.
fn hook_addr(hook: Option<crate::alloc_util::MbcHook>) -> usize {
    hook.map_or(0, |hook| hook as usize)
}

/// Op `0xf17` (`SET_TEST_MBC_USER_HEADER`): every instance of `test_alloc` gets `UNIT_CEILING(a1)`
/// more carrier header and the callbacks at `*a2` / `*a3`, which take back the previous ones;
/// the result is the previous `mbc_header_size`, the offset of the user header. `-1` when the
/// instances differ or one has a carrier already.
fn set_test_mbc_user_header(a1: usize, a2: usize, a3: usize) -> usize {
    let extra_hdr_sz = a1.next_multiple_of(crate::alloc_util::UNIT_SZ);
    let ts = crate::raw::allocator_entry(TEST_ALLOC_IX)
        .expect("erts_alc_test 0xf17: test_alloc is enabled (+Mte true)");
    let allctr0 = crate::raw::allctr_state(ts.allctr(0));
    let (offset, orig_creating_mbc, orig_destroying_mbc) = (
        allctr0.mbc_header_size,
        allctr0.creating_mbc,
        allctr0.destroying_mbc,
    );
    let new_creating_mbc = raw::read_mbc_hook(a2);
    let new_destroying_mbc = raw::read_mbc_hook(a3);
    for i in 0..ts.instance_count() {
        let ap = crate::raw::allctr_state(ts.allctr(i));
        if ap.mbc_header_size != offset
            || hook_addr(ap.creating_mbc) != hook_addr(orig_creating_mbc)
            || hook_addr(ap.destroying_mbc) != hook_addr(orig_destroying_mbc)
            || ap.mbc_list.first != 0
        {
            return usize::MAX;
        }
    }
    for i in 0..ts.instance_count() {
        crate::raw::with_allctr_state(ts.allctr(i), |ap| {
            ap.mbc_header_size += extra_hdr_sz;
            ap.creating_mbc = new_creating_mbc;
            ap.destroying_mbc = new_destroying_mbc;
        });
    }
    raw::write_mbc_hook(a2, orig_creating_mbc);
    raw::write_mbc_hook(a3, orig_destroying_mbc);
    offset
}

/// `erts_alc_test(op, a1, a2, a3)`: the test operations of erl_alloc.c and, by `op >> 8`, of
/// the allocator files.
/// The C drivers reach it through the exported symbol `erts_alc_test` (`raw`).
// Port of erts/emulator/beam/erl_alloc.c (erts_alc_test), OTP-29.1.1.
pub fn erts_alc_test(op: usize, a1: usize, a2: usize, a3: usize) -> usize {
    match op >> 8 {
        0x0 => erts_alcu_test(op, a1, a2),
        0x1 => erts_gfalc_test(op, a1, a2),
        0x2 => erts_bfalc_test(op, a1, a2),
        0x4 => crate::mseg::erts_mseg_test(op, a1, a2, a3),
        0x5 => erts_aoffalc_test(op, a1, a2),
        0xf => match op {
            0xf00 => alcu_alloc(a1, a2),
            0xf01 => alcu_realloc(a1, a2, a3),
            0xf02 => {
                alcu_free(a1, a2);
                0
            }
            0xf03 => {
                let argv = raw::c_argv(a3);
                let argv: Vec<&str> = argv.iter().map(|arg| arg.to_str().unwrap_or("")).collect();
                start_alc(&argv)
            }
            0xf04 => {
                stop_alc(a1);
                0
            }
            0xf05 => 1,
            0xf06 | 0xf07 => usize::from(crate::raw::allctr_thread_safe(a1)),
            0xf08 => {
                let mtx = test_alloc(std::mem::size_of::<crate::ethread::EthrMutex>());
                raw::mutex_init(mtx);
                mtx
            }
            0xf09 => {
                if raw::mutex_destroy(a1) != 0 {
                    alc_test_abort();
                }
                test_free(a1);
                0
            }
            0xf0a => {
                raw::mutex_lock(a1);
                0
            }
            0xf0b => {
                raw::mutex_unlock(a1);
                0
            }
            0xf0c => {
                let cnd = test_alloc(std::mem::size_of::<crate::ethread::EthrCond>());
                raw::cond_init(cnd);
                cnd
            }
            0xf0d => {
                if raw::cond_destroy(a1) != 0 {
                    alc_test_abort();
                }
                test_free(a1);
                0
            }
            0xf0e => {
                raw::cond_broadcast(a1);
                0
            }
            0xf0f => {
                while raw::cond_wait(a1, a2) == libc::EINTR {}
                0
            }
            0xf10 => {
                let tid = test_alloc(std::mem::size_of::<libc::pthread_t>());
                if raw::thr_create(tid, a1, a2) != 0 {
                    alc_test_abort();
                }
                tid
            }
            0xf11 => {
                if raw::thr_join(a1) != 0 {
                    alc_test_abort();
                }
                test_free(a1);
                0
            }
            0xf12 => raw::thr_exit(a1),
            0xf13 => 1,
            0xf14 => test_alloc(a1),
            0xf15 => {
                test_free(a1);
                0
            }
            0xf16 => crate::typed::erts_realloc_fnf(
                ErtsAlcType::TEST,
                std::ptr::with_exposed_provenance_mut(a1),
                a2,
            )
            .expose_provenance(),
            0xf17 => set_test_mbc_user_header(a1, a2, a3),
            // `GET_TEST_MBC_SIZE`: `erts_allctr_thr_spec[ERTS_ALC_A_TEST].allctr[0]`.
            0xf18 => crate::raw::allocator_entry(TEST_ALLOC_IX)
                .expect("erts_alc_test 0xf18: test_alloc is enabled (+Mte true)")
                .largest_mbc_size(0),
            _ => 0,
        },
        _ => panic!("erts_alc_test: op {op:#x} is not supported"),
    }
}

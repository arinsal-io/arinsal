//! The BIFs of erl_bif_binary.c: the `binary:compile_pattern/1`, `match/2,3`, `matches/2,3` and
//! `split/2,3` search engine, and `first`/`last`/`at`/`part`/`copy`/`longest_common_*`/
//! `referenced_byte_size`/`*_unsigned`.
//!
//! Port of erts/emulator/beam/erl_bif_binary.c, OTP-29.1.1. Each BIF is `bif_table[].f` with
//! `(c_p, reg, I)`. A search keeps its `BinaryFindContext` on the stack (`c_buff`); one that
//! runs out of reductions is exported into a magic binary (`bf_context_export`), disables GC
//! and `BIF_TRAP3`s to the hidden `erlang:binary_find_trap/3` export.

use crate::natives::bif::{bif_badarg, bif_system_limit, bif_trap_export, bump_reds};
use crate::natives::erl_bif_lists::bif_reds_left;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{
    ErtsCodePtr, HeapAlloc, HeapFactory, MagicBin, Term, TermBuilder, atoms, tuple2_at,
};

mod raw;
use raw::{AhoCorasick, BoyerMoore, NodePtr};

static BINARY_FIND_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();
static BINARY_LONGEST_PREFIX_TRAP_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();
static BINARY_LONGEST_SUFFIX_TRAP_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();
static BINARY_COPY_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();

/// Initialize the hidden exports used by the binary BIF continuations.
// Port of erts/emulator/beam/erl_bif_binary.c (erts_init_bif_binary), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &BINARY_FIND_TRAP_EXPORT,
        "erlang",
        "binary_find_trap",
        3,
        crate::bif_table::bif!(binary_find_trap),
    );
    crate::natives::bif::erts_init_trap_export(
        &BINARY_LONGEST_PREFIX_TRAP_EXPORT,
        "erlang",
        "binary_longest_prefix_trap",
        4,
        crate::bif_table::bif!(binary_longest_prefix_trap),
    );
    crate::natives::bif::erts_init_trap_export(
        &BINARY_LONGEST_SUFFIX_TRAP_EXPORT,
        "erlang",
        "binary_longest_suffix_trap",
        4,
        crate::bif_table::bif!(binary_longest_suffix_trap),
    );
    crate::natives::bif::erts_init_trap_export(
        &BINARY_COPY_TRAP_EXPORT,
        "erlang",
        "binary_copy_trap",
        3,
        crate::bif_table::bif!(binary_copy_trap),
    );
}

fn binary_find_trap_export() -> &'static arinsal_term::ExportEntry {
    BINARY_FIND_TRAP_EXPORT.get()
}

fn binary_longest_prefix_trap_export() -> &'static arinsal_term::ExportEntry {
    BINARY_LONGEST_PREFIX_TRAP_EXPORT.get()
}

fn binary_longest_suffix_trap_export() -> &'static arinsal_term::ExportEntry {
    BINARY_LONGEST_SUFFIX_TRAP_EXPORT.get()
}

fn binary_copy_trap_export() -> &'static arinsal_term::ExportEntry {
    BINARY_COPY_TRAP_EXPORT.get()
}

// ---- The search functionality ------------------------------------------------------------

/// `ALPHABET_SIZE`.
const ALPHABET_SIZE: usize = 256;

/// `FindallData`.
#[derive(Clone, Copy)]
struct FindallData {
    pos: usize,
    len: usize,
    epos: Term,
    elen: Term,
}

/// An unused `FindallData` slot of `erts_alloc`/`erts_realloc`.
const FINDALL_DATA_UNUSED: FindallData = FindallData {
    pos: 0,
    len: 0,
    epos: Term::NIL,
    elen: Term::NIL,
};

/// `ACFindAllState`.
struct ACFindAllState {
    q: NodePtr,
    pos: usize,
    len: usize,
    m: usize,
    allocated: usize,
    /// `out`: `allocated` slots, freed by `ac_clean_find_all`.
    out: Vec<FindallData>,
}

/// `ACFindFirstState`.
struct ACFindFirstState {
    q: NodePtr,
    pos: usize,
    len: usize,
    candidate: Option<NodePtr>,
    candidate_start: usize,
}

/// `BMFindAllState`.
struct BMFindAllState {
    pos: isize,
    len: isize,
    m: usize,
    allocated: usize,
    /// `out`: `allocated` slots, freed by `bm_clean_find_all`.
    out: Vec<FindallData>,
}

/// `BMFindFirstState`.
struct BMFindFirstState {
    pos: isize,
    len: isize,
}

/// `BFReturn`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BFReturn {
    Restart,
    NotFound,
    Badarg,
    Ok,
}

/// `BinaryFindAllContext`; the `d` union is the `ac` and `bm` fields, of which the search
/// in `ctx->search` uses one. `fa->data` is the `out` of that state (`fa_data`).
struct BinaryFindAllContext {
    /// `factory`, set by `erts_factory_proc_prealloc_init` when the result phase starts.
    factory: Option<HeapFactory>,
    term: Term,
    head: isize,
    tail: isize,
    end_pos: usize,
    size: usize,
    ac: ACFindAllState,
    bm: BMFindAllState,
}

/// `BinaryFindFirstContext`; the `d` union as in [`BinaryFindAllContext`].
struct BinaryFindFirstContext {
    pos: usize,
    len: usize,
    ac: ACFindFirstState,
    bm: BMFindFirstState,
}

/// `BinaryFindSearch`.
struct BinaryFindSearch {
    init: fn(&mut BinaryFindContext),
    find: fn(&mut BinaryFindContext, &[u8]) -> BFReturn,
    done: Option<fn(&mut BinaryFindContext)>,
}

/// `BinaryFindResult`: `*ctxp` moves into the magic binary when the result exports it.
type BinaryFindResult = fn(&mut crate::CP<'_>, Term, &mut &mut BinaryFindContext) -> Term;

/// `BinaryFindState`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BinaryFindState {
    /// `BFSearch`.
    Search,
    /// `BFResult`.
    Result,
    /// `BFDone`.
    Done,
}

/// `struct _binary_find_context`; the `u` union is the `fa` and `ff` fields, of which
/// `BF_FLAG_GLOBAL` selects one.
pub(super) struct BinaryFindContext {
    pat_type: Term,
    pat_term: Term,
    /// `Binary *pat_bin` as its address, 0 for `NULL`.
    pat_bin: usize,
    flags: u32,
    hsstart: usize,
    hsend: usize,
    loop_factor: usize,
    exported: bool,
    reds: usize,
    state: BinaryFindState,
    trap_term: Term,
    search: &'static BinaryFindSearch,
    not_found: BinaryFindResult,
    found: BinaryFindResult,
    fa: BinaryFindAllContext,
    ff: BinaryFindFirstContext,
}

/// `sizeof(BinaryFindContext)` on a 64-bit build: the context magic binary's `orig_size`.
const ERTS_BINARY_FIND_CONTEXT_SIZE: usize = 312;

/// `bf_context_destructor`.
// Port of erts/emulator/beam/erl_bif_binary.c (bf_context_destructor), OTP-29.1.1.
fn bf_context_finalize(_: &arinsal_term::MagicRef, ctx: &mut BinaryFindContext) -> bool {
    if ctx.state != BinaryFindState::Done {
        if let Some(done) = ctx.search.done {
            done(ctx);
        }
        ctx.state = BinaryFindState::Done;
    }
    true
}

arinsal_term::magic_payload!(BinaryFindContext => bf_context_destructor, bf_context_finalize);
arinsal_term::exclusive_magic_payload!(BinaryFindContext);

impl BinaryFindContext {
    /// The `BinaryFindContext c_buff` of `binary_match`/`binary_split` before its fields are
    /// set, and what `sys_memcpy` leaves of the source in `bf_context_export`.
    fn c_buff() -> Self {
        Self {
            pat_type: Term::NON_VALUE,
            pat_term: Term::NON_VALUE,
            pat_bin: 0,
            flags: 0,
            hsstart: 0,
            hsend: 0,
            loop_factor: 1,
            exported: false,
            reds: 0,
            state: BinaryFindState::Done,
            trap_term: Term::NON_VALUE,
            search: &BF_SEARCH_BM_SINGLE,
            not_found: do_match_not_found_result,
            found: do_match_not_found_result,
            fa: BinaryFindAllContext {
                factory: None,
                term: Term::NIL,
                head: 0,
                tail: 0,
                end_pos: 0,
                size: 0,
                ac: ACFindAllState {
                    q: NodePtr::NULL,
                    pos: 0,
                    len: 0,
                    m: 0,
                    allocated: 0,
                    out: Vec::new(),
                },
                bm: BMFindAllState {
                    pos: 0,
                    len: 0,
                    m: 0,
                    allocated: 0,
                    out: Vec::new(),
                },
            },
            ff: BinaryFindFirstContext {
                pos: 0,
                len: 0,
                ac: ACFindFirstState {
                    q: NodePtr::NULL,
                    pos: 0,
                    len: 0,
                    candidate: None,
                    candidate_start: 0,
                },
                bm: BMFindFirstState { pos: 0, len: 0 },
            },
        }
    }
}

/// `MYALIGN`-free `erts_alloc`/`erts_realloc` growth of a find-all `out` array: 10 slots, then
/// doubling.
#[inline]
fn grow_findall_data(out: &mut Vec<FindallData>, allocated: &mut usize) {
    if *allocated == 0 {
        *allocated = 10;
    } else {
        *allocated *= 2;
    }
    out.resize(*allocated, FINDALL_DATA_UNUSED);
}

// ---- Boyer-Moore tables ------------------------------------------------------------------

/// `compute_badshifts`.
// Port of erts/emulator/beam/erl_bif_binary.c (compute_badshifts), OTP-29.1.1.
fn compute_badshifts(x: &[u8], badshift: &mut [isize]) {
    let m = x.len() as isize;
    for shift in badshift.iter_mut() {
        *shift = m;
    }
    for i in 0..(m - 1) as usize {
        badshift[x[i] as usize] = m - i as isize - 1;
    }
}

/// `compute_suffixes`.
// Port of erts/emulator/beam/erl_bif_binary.c (compute_suffixes), OTP-29.1.1.
fn compute_suffixes(x: &[u8], m: isize, suffixes: &mut [isize]) {
    suffixes[(m - 1) as usize] = m;
    let mut f = 0;
    let mut g = m - 1;
    let mut i = m - 2;
    while i >= 0 {
        if i > g && suffixes[(i + m - 1 - f) as usize] < i - g {
            suffixes[i as usize] = suffixes[(i + m - 1 - f) as usize];
        } else {
            if i < g {
                g = i;
            }
            f = i;
            while g >= 0 && x[g as usize] == x[(g + m - 1 - f) as usize] {
                g -= 1;
            }
            suffixes[i as usize] = f - g;
        }
        i -= 1;
    }
}

/// `compute_goodshifts`.
// Port of erts/emulator/beam/erl_bif_binary.c (compute_goodshifts), OTP-29.1.1.
fn compute_goodshifts(x: &[u8], goodshift: &mut [isize]) {
    let m = x.len() as isize;
    let mut suffixes = vec![0; x.len()];
    compute_suffixes(x, m, &mut suffixes);
    for shift in goodshift.iter_mut() {
        *shift = m;
    }
    let mut j = 0;
    let mut i = m - 1;
    while i >= -1 {
        if i == -1 || suffixes[i as usize] == i + 1 {
            while j < m - 1 - i {
                if goodshift[j as usize] == m {
                    goodshift[j as usize] = m - 1 - i;
                }
                j += 1;
            }
        }
        i -= 1;
    }
    for i in 0..m - 1 {
        goodshift[(m - 1 - suffixes[i as usize]) as usize] = m - 1 - i;
    }
}

// ---- Aho-Corasick search -----------------------------------------------------------------

/// `AC_LOOP_FACTOR`.
const AC_LOOP_FACTOR: usize = 10;

/// The `ACTrie` of `ctx->pat_bin`.
#[inline(always)]
fn ac_data<'a>(pat_bin: usize) -> &'a AhoCorasick {
    raw::pat_bin_data::<AhoCorasick>(pat_bin).expect("pat_type == am_ac")
}

/// The `BMData` of `ctx->pat_bin`.
#[inline(always)]
fn bm_data<'a>(pat_bin: usize) -> &'a BoyerMoore {
    raw::pat_bin_data::<BoyerMoore>(pat_bin).expect("pat_type == am_bm")
}

/// `ac_init_find_first_match`.
// Port of erts/emulator/beam/erl_bif_binary.c (ac_init_find_first_match), OTP-29.1.1.
fn ac_init_find_first_match(ctx: &mut BinaryFindContext) {
    let act = ac_data(ctx.pat_bin);
    let state = &mut ctx.ff.ac;
    state.q = act.root();
    state.pos = ctx.hsstart;
    state.len = ctx.hsend;
    state.candidate = None;
    state.candidate_start = 0;
}

/// `ac_find_first_match`: the match that starts first, and of those the one that ends last.
// Port of erts/emulator/beam/erl_bif_binary.c (ac_find_first_match), OTP-29.1.1.
fn ac_find_first_match(ctx: &mut BinaryFindContext, haystack: &[u8]) -> BFReturn {
    let state = &mut ctx.ff.ac;
    let mut q = state.q;
    let mut i = state.pos;
    let mut candidate = state.candidate;
    let len = state.len;
    let mut candidate_start = state.candidate_start;
    let mut reds = ctx.reds;

    while i < len {
        if reds == 0 {
            state.q = q;
            state.pos = i;
            state.len = len;
            state.candidate = candidate;
            state.candidate_start = candidate_start;
            return BFReturn::Restart;
        }
        reds -= 1;
        let c = haystack[i];
        while q.edge(c).is_none() && q.failure() != q {
            q = q.failure();
        }
        if let Some(g) = q.edge(c) {
            q = g;
        }
        i += 1;
        if candidate.is_some() && (i - q.depth()) > candidate_start {
            break;
        }
        if q.final_pattern() != 0 {
            let mut r = q;
            while r.final_pattern() < 0 {
                r = r.failure();
            }
            let rstart = i - r.depth();
            if candidate.is_none_or(|candidate| {
                rstart < candidate_start
                    || (rstart == candidate_start && candidate.depth() < q.depth())
            }) {
                candidate_start = rstart;
                candidate = Some(r);
            }
        }
    }
    ctx.reds = reds;
    let Some(candidate) = candidate else {
        return BFReturn::NotFound;
    };
    ctx.ff.pos = candidate_start;
    ctx.ff.len = candidate.depth();
    BFReturn::Ok
}

/// `ac_init_find_all`.
// Port of erts/emulator/beam/erl_bif_binary.c (ac_init_find_all), OTP-29.1.1.
fn ac_init_find_all(ctx: &mut BinaryFindContext) {
    let act = ac_data(ctx.pat_bin);
    let state = &mut ctx.fa.ac;
    state.q = act.root();
    state.pos = ctx.hsstart;
    state.len = ctx.hsend;
    state.m = 0;
    state.allocated = 0;
    state.out = Vec::new();
}

/// `ac_clean_find_all`.
// Port of erts/emulator/beam/erl_bif_binary.c (ac_clean_find_all), OTP-29.1.1.
fn ac_clean_find_all(ctx: &mut BinaryFindContext) {
    ctx.fa.ac.out = Vec::new();
}

/// `ac_find_all_non_overlapping`: like `ac_find_first_match`, but every match is kept in the
/// state.
// Port of erts/emulator/beam/erl_bif_binary.c (ac_find_all_non_overlapping), OTP-29.1.1.
fn ac_find_all_non_overlapping(ctx: &mut BinaryFindContext, haystack: &[u8]) -> BFReturn {
    let state = &mut ctx.fa.ac;
    let mut q = state.q;
    let mut i = state.pos;
    let len = state.len;
    let mut m = state.m;
    let mut allocated = state.allocated;
    let mut out = std::mem::take(&mut state.out);
    let mut reds = ctx.reds;

    while i < len {
        reds = reds.wrapping_sub(1);
        if reds == 0 {
            state.q = q;
            state.pos = i;
            state.len = len;
            state.m = m;
            state.allocated = allocated;
            state.out = out;
            return BFReturn::Restart;
        }
        let c = haystack[i];
        while q.edge(c).is_none() && q.failure() != q {
            q = q.failure();
        }
        if let Some(g) = q.edge(c) {
            q = g;
        }
        i += 1;
        if q.final_pattern() != 0 {
            let mut r = q;
            while r.final_pattern() != 0 {
                while r.final_pattern() < 0 {
                    r = r.failure();
                }
                let rstart = i - r.depth();
                let save_m = m;
                while m > 0
                    && (out[m - 1].pos > rstart
                        || (out[m - 1].pos == rstart && out[m - 1].len < r.depth()))
                {
                    m -= 1;
                }
                if m == 0 || out[m - 1].pos + out[m - 1].len <= rstart {
                    if m >= allocated {
                        grow_findall_data(&mut out, &mut allocated);
                    }
                    out[m].pos = rstart;
                    out[m].len = r.depth();
                    m += 1;
                } else {
                    m = save_m;
                }
                r = r.failure();
            }
        }
    }
    ctx.reds = reds;
    state.m = m;
    state.allocated = allocated;
    state.out = out;
    if m == 0 {
        BFReturn::NotFound
    } else {
        BFReturn::Ok
    }
}

// ---- Boyer-Moore search ------------------------------------------------------------------

/// `BM_LOOP_FACTOR`.
const BM_LOOP_FACTOR: usize = 10;
/// `MC_LOOP_FACTOR`: the bytes `memchr` scans per reduction.
const MC_LOOP_FACTOR: usize = 8;

/// `memchr(&haystack[from], c, mem_read)` as an offset from `from`.
#[inline(always)]
fn memchr_from(haystack: &[u8], from: usize, c: u8, mem_read: usize) -> Option<usize> {
    memchr::memchr(c, &haystack[from..from + mem_read])
}

/// `bm_init_find_first_match`.
// Port of erts/emulator/beam/erl_bif_binary.c (bm_init_find_first_match), OTP-29.1.1.
fn bm_init_find_first_match(ctx: &mut BinaryFindContext) {
    let state = &mut ctx.ff.bm;
    state.pos = ctx.hsstart as isize;
    state.len = ctx.hsend as isize;
}

/// `bm_find_first_match`.
// Port of erts/emulator/beam/erl_bif_binary.c (bm_find_first_match), OTP-29.1.1.
fn bm_find_first_match(ctx: &mut BinaryFindContext, haystack: &[u8]) -> BFReturn {
    let bmd = bm_data(ctx.pat_bin);
    let state = &mut ctx.ff.bm;
    let blen = bmd.len as isize;
    let len = state.len;
    let (needle, gs, bs) = bmd.tables();
    let mut j = state.pos;
    let mut reds = ctx.reds;
    let needle_last = blen - 1;
    let mut mem_read = len - needle_last - j;

    if mem_read <= 0 {
        return BFReturn::NotFound;
    }
    // Save at least one reduction for the loop below.
    let mem_read_limit = 1usize.wrapping_add(reds.wrapping_sub(1).wrapping_mul(MC_LOOP_FACTOR));
    mem_read = (mem_read as usize).min(mem_read_limit) as isize;

    match memchr_from(
        haystack,
        (j + needle_last) as usize,
        needle[needle_last as usize],
        mem_read as usize,
    ) {
        None => {
            reds = reds.wrapping_sub(mem_read as usize / MC_LOOP_FACTOR);
            j += mem_read;
        }
        Some(found) => {
            // `pos_pointer - &haystack[j]`.
            reds = reds.wrapping_sub((needle_last as usize + found) / MC_LOOP_FACTOR);
            j += found as isize;
        }
    }

    loop {
        if j > len - blen {
            ctx.reds = reds;
            return BFReturn::NotFound;
        }
        reds = reds.wrapping_sub(1);
        if reds == 0 {
            state.pos = j;
            return BFReturn::Restart;
        }
        let mut i = needle_last;
        while i >= 0 && needle[i as usize] == haystack[(i + j) as usize] {
            i -= 1;
        }
        if i < 0 {
            // found
            ctx.reds = reds;
            ctx.ff.pos = j as usize;
            ctx.ff.len = blen as usize;
            return BFReturn::Ok;
        }
        j += gs[i as usize].max(bs[haystack[(i + j) as usize] as usize] - blen + 1 + i);
    }
}

/// `bm_init_find_all`.
// Port of erts/emulator/beam/erl_bif_binary.c (bm_init_find_all), OTP-29.1.1.
fn bm_init_find_all(ctx: &mut BinaryFindContext) {
    let state = &mut ctx.fa.bm;
    state.pos = ctx.hsstart as isize;
    state.len = ctx.hsend as isize;
    state.m = 0;
    state.allocated = 0;
    state.out = Vec::new();
}

/// `bm_clean_find_all`.
// Port of erts/emulator/beam/erl_bif_binary.c (bm_clean_find_all), OTP-29.1.1.
fn bm_clean_find_all(ctx: &mut BinaryFindContext) {
    ctx.fa.bm.out = Vec::new();
}

/// `bm_find_all_non_overlapping`: like `bm_find_first_match`, but every match is kept in the
/// state.
// Port of erts/emulator/beam/erl_bif_binary.c (bm_find_all_non_overlapping), OTP-29.1.1.
fn bm_find_all_non_overlapping(ctx: &mut BinaryFindContext, haystack: &[u8]) -> BFReturn {
    let bmd = bm_data(ctx.pat_bin);
    let state = &mut ctx.fa.bm;
    let blen = bmd.len as isize;
    let len = state.len;
    let (needle, gs, bs) = bmd.tables();
    // Use memchr on start and on every match.
    let mut i: isize = -1;
    let mut j = state.pos;
    let mut m = state.m;
    let mut allocated = state.allocated;
    let mut out = std::mem::take(&mut state.out);
    let mut reds = ctx.reds;
    let needle_last = blen - 1;

    loop {
        if i < 0 {
            let mut mem_read = len - needle_last - j;
            if mem_read <= 0 {
                break;
            }
            // Save at least one reduction for the loop below.
            let mem_read_limit =
                1usize.wrapping_add(reds.wrapping_sub(1).wrapping_mul(MC_LOOP_FACTOR));
            mem_read = (mem_read as usize).min(mem_read_limit) as isize;
            match memchr_from(
                haystack,
                (j + needle_last) as usize,
                needle[needle_last as usize],
                mem_read as usize,
            ) {
                None => {
                    reds = reds.wrapping_sub(mem_read as usize / MC_LOOP_FACTOR);
                    j += mem_read;
                }
                Some(found) => {
                    reds = reds.wrapping_sub((needle_last as usize + found) / MC_LOOP_FACTOR);
                    j += found as isize;
                }
            }
        }
        if j > len - blen {
            break;
        }
        reds = reds.wrapping_sub(1);
        if reds == 0 {
            state.pos = j;
            state.m = m;
            state.allocated = allocated;
            state.out = out;
            return BFReturn::Restart;
        }
        i = needle_last;
        while i >= 0 && needle[i as usize] == haystack[(i + j) as usize] {
            i -= 1;
        }
        if i < 0 {
            // found
            if m >= allocated {
                grow_findall_data(&mut out, &mut allocated);
            }
            out[m].pos = j as usize;
            out[m].len = blen as usize;
            m += 1;
            j += blen;
        } else {
            j += gs[i as usize].max(bs[haystack[(i + j) as usize] as usize] - blen + 1 + i);
        }
    }
    // done:
    state.m = m;
    state.allocated = allocated;
    state.out = out;
    ctx.reds = reds;
    if m == 0 {
        BFReturn::NotFound
    } else {
        BFReturn::Ok
    }
}

// ---- Search functionality interfaces -----------------------------------------------------

/// `do_binary_match_compile`: the `am_bm`/`am_ac` tag and the new pattern binary, or `None`
/// for badarg.
// Port of erts/emulator/beam/erl_bif_binary.c (do_binary_match_compile), OTP-29.1.1.
fn do_binary_match_compile(argument: Term) -> Option<(Term, MagicBin)> {
    let mut characters = 0usize;
    let mut words = 0usize;
    let mut comp_term = Term::NIL;

    if let Ok(cell) = Cons::try_from(argument) {
        let mut t = argument;
        while let Ok(cell) = Cons::try_from(t) {
            let (b, tail) = cell.pair();
            t = tail;
            let (_, _, size) = arinsal_term::raw::erts_get_bitstring(b)?;
            if size == 0 || size % 8 != 0 {
                return None;
            }
            words += 1;
            characters += size / 8;
        }
        if t != Term::NIL {
            return None;
        }
        comp_term = if words > 1 { argument } else { cell.pair().0 };
    } else if let Some((_, _, size)) = arinsal_term::raw::erts_get_bitstring(argument) {
        if size == 0 || size % 8 != 0 {
            return None;
        }
        words = 1;
        comp_term = argument;
        characters = size / 8;
    }

    if characters == 0 {
        return None;
    }
    debug_assert!(words > 0);

    if words == 1 {
        let bin = arinsal_term::erl_bits::with_aligned_bytes(comp_term, BoyerMoore::create)
            .expect("ASSERT(bytes && characters == dummy)");
        Some((Term::atom(atoms::BM), bin))
    } else {
        Some((
            Term::atom(atoms::AC),
            AhoCorasick::create(characters, comp_term),
        ))
    }
}

/// `binary:compile_pattern/1`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_compile_pattern_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_compile_pattern_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    let Some((tag, bin)) = do_binary_match_compile(arg) else {
        return bif_badarg(c_p);
    };
    let ret = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).magic_ref(bin);
    let hp = p.heap_mut().alloc_halloc(3);
    crate::native_hooks::from_raw(crate::native_hooks::raw(tuple2_at(hp, tag, ret)))
}

/// `BF_FLAG_GLOBAL`.
const BF_FLAG_GLOBAL: u32 = 0x01;
/// `BF_FLAG_SPLIT_TRIM`.
const BF_FLAG_SPLIT_TRIM: u32 = 0x02;
/// `BF_FLAG_SPLIT_TRIM_ALL`.
const BF_FLAG_SPLIT_TRIM_ALL: u32 = 0x04;

/// `bf_search_ac_global`.
static BF_SEARCH_AC_GLOBAL: BinaryFindSearch = BinaryFindSearch {
    init: ac_init_find_all,
    find: ac_find_all_non_overlapping,
    done: Some(ac_clean_find_all),
};

/// `bf_search_ac_single`.
static BF_SEARCH_AC_SINGLE: BinaryFindSearch = BinaryFindSearch {
    init: ac_init_find_first_match,
    find: ac_find_first_match,
    done: None,
};

/// `bf_search_bm_global`.
static BF_SEARCH_BM_GLOBAL: BinaryFindSearch = BinaryFindSearch {
    init: bm_init_find_all,
    find: bm_find_all_non_overlapping,
    done: Some(bm_clean_find_all),
};

/// `bf_search_bm_single`.
static BF_SEARCH_BM_SINGLE: BinaryFindSearch = BinaryFindSearch {
    init: bm_init_find_first_match,
    find: bm_find_first_match,
    done: None,
};

/// `bf_context_init`.
// Port of erts/emulator/beam/erl_bif_binary.c (bf_context_init), OTP-29.1.1.
fn bf_context_init(
    ctx: &mut BinaryFindContext,
    not_found: BinaryFindResult,
    single: BinaryFindResult,
    global: BinaryFindResult,
    pat_bin: usize,
) {
    ctx.exported = false;
    ctx.state = BinaryFindState::Search;
    ctx.not_found = not_found;
    if ctx.flags & BF_FLAG_GLOBAL != 0 {
        ctx.found = global;
        if ctx.pat_type == Term::atom(atoms::BM) {
            ctx.search = &BF_SEARCH_BM_GLOBAL;
            ctx.loop_factor = BM_LOOP_FACTOR;
        } else if ctx.pat_type == Term::atom(atoms::AC) {
            ctx.search = &BF_SEARCH_AC_GLOBAL;
            ctx.loop_factor = AC_LOOP_FACTOR;
        }
    } else {
        ctx.found = single;
        if ctx.pat_type == Term::atom(atoms::BM) {
            ctx.search = &BF_SEARCH_BM_SINGLE;
            ctx.loop_factor = BM_LOOP_FACTOR;
        } else if ctx.pat_type == Term::atom(atoms::AC) {
            ctx.search = &BF_SEARCH_AC_SINGLE;
            ctx.loop_factor = AC_LOOP_FACTOR;
        }
    }
    ctx.trap_term = Term::NON_VALUE;
    ctx.pat_bin = pat_bin;
    (ctx.search.init)(ctx);
}

/// `bf_context_export`: move the context into a new magic binary, with references to it and,
/// for a pattern compiled by this call, to the pattern binary.
// Port of erts/emulator/beam/erl_bif_binary.c (bf_context_export), OTP-29.1.1.
fn bf_context_export<'a>(
    p: &mut crate::CP<'_>,
    src: &mut BinaryFindContext,
) -> &'a mut BinaryFindContext {
    debug_assert!(!src.exported);
    let ctx = std::mem::replace(src, BinaryFindContext::c_buff());
    let pat_bin = ctx.pat_bin;
    let make_pat_term = pat_bin != 0 && ctx.pat_term == Term::NON_VALUE;
    let ctx_bin = MagicBin::with_erts_payload_size_and_refn(
        ctx,
        ERTS_BINARY_FIND_CONTEXT_SIZE,
        crate::unique::next_ref_words(),
    );
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let mut builder = TermBuilder::new(&mut heap);
    let pat_term = make_pat_term.then(|| builder.magic_ref(raw::pat_bin_take(pat_bin)));
    let trap_term = builder.magic_ref(ctx_bin);
    let ctx = raw::bf_context_data(trap_term);
    if let Some(pat_term) = pat_term {
        ctx.pat_term = pat_term;
    }
    ctx.trap_term = trap_term;
    ctx.exported = true;
    ctx
}

/// `maybe_binary_match_compile`: `*pat_bin` is the binary of a `{bm|ac, Ref}` argument (with
/// `ctx->pat_term = Ref`) or a new one compiled from `arg` (`ctx->pat_term` stays
/// `THE_NON_VALUE`).
// Port of erts/emulator/beam/erl_bif_binary.c (maybe_binary_match_compile), OTP-29.1.1.
fn maybe_binary_match_compile(
    ctx: &mut BinaryFindContext,
    arg: Term,
    pat_bin: &mut usize,
) -> BFReturn {
    ctx.pat_term = Term::NON_VALUE;
    if let Ok(tp) = Tuple::try_from(arg) {
        if tp.arity() != 2 {
            return BFReturn::Badarg;
        }
        let (tag, mref) = (tp.get(0).expect("arity 2"), tp.get(1).expect("arity 2"));
        if tag.as_atom().is_none() {
            return BFReturn::Badarg;
        }
        let Some(bin) = raw::magic_ref(mref) else {
            return BFReturn::Badarg;
        };
        if (tag != Term::atom(atoms::BM)) && (tag != Term::atom(atoms::AC)) {
            return BFReturn::Badarg;
        }
        if (tag == Term::atom(atoms::BM) && bin.downcast_ref::<BoyerMoore>().is_none())
            || (tag == Term::atom(atoms::AC) && bin.downcast_ref::<AhoCorasick>().is_none())
        {
            *pat_bin = 0;
            return BFReturn::Badarg;
        }
        *pat_bin = std::ptr::from_ref(bin) as usize;
        ctx.pat_type = tag;
        ctx.pat_term = mref;
    } else {
        let Some((tag, bin)) = do_binary_match_compile(arg) else {
            return BFReturn::Badarg;
        };
        ctx.pat_type = tag;
        *pat_bin = raw::pat_bin_give(bin);
    }
    BFReturn::Ok
}

/// `term_to_Sint`.
// Port of erts/emulator/beam/big.c (term_to_Sint), OTP-29.1.1.
#[inline(always)]
fn term_to_sint(term: Term) -> Option<isize> {
    arinsal_arith::big::to_i64(term).map(|n| n as isize)
}

/// The `{scope, {Start, Length}}` element `t` of a match or split option list: `*posp` and
/// `*endp`, or `None` for badarg (the shared body of both option parsers).
// Port of erts/emulator/beam/erl_bif_binary.c (parse_match_opts_list,
// parse_split_opts_list), OTP-29.1.1.
fn parse_scope_opt(t: Term, bin_size: usize) -> Option<(usize, usize)> {
    let tp = Tuple::try_from(t).ok()?;
    if tp.arity() != 2 {
        return None;
    }
    let scope = tp.get(1).expect("arity 2");
    if tp.get(0) != Some(Term::atom(atoms::SCOPE)) {
        return None;
    }
    let tp = Tuple::try_from(scope).ok()?;
    if tp.arity() != 2 {
        return None;
    }
    let mut pos = term_to_uint(tp.get(0).expect("arity 2"))?;
    let mut len = term_to_sint(tp.get(1).expect("arity 2"))?;
    if len < 0 {
        let lentmp = (len as usize).wrapping_neg();
        // overflow
        if (lentmp as isize) < 0 {
            return None;
        }
        len = lentmp as isize;
        pos = pos.wrapping_sub(len as usize);
    }
    let len = len as usize;
    // overflow
    if pos.wrapping_add(len) < pos || (len > 0 && pos.wrapping_add(len) == pos) {
        return None;
    }
    let end = len.wrapping_add(pos);
    if bin_size < pos || bin_size < end {
        return None;
    }
    Some((pos, end))
}

/// `parse_match_opts_list`: `true` for badarg.
// Port of erts/emulator/beam/erl_bif_binary.c (parse_match_opts_list), OTP-29.1.1.
fn parse_match_opts_list(l: Term, bin: Term, posp: &mut usize, endp: &mut usize) -> bool {
    let (_, _, bin_size) =
        arinsal_term::raw::erts_get_bitstring(bin).expect("ASSERT(is_bitstring(bin))");
    let badarg = |posp: &mut usize, endp: &mut usize| {
        // Ensure initialization.
        *posp = 0;
        *endp = 0;
        true
    };
    if bin_size % 8 != 0 {
        return badarg(posp, endp);
    }
    let bin_size = bin_size / 8;

    if l == Term::NON_VALUE || l == Term::NIL {
        // Invalid term or NIL: called from binary_match(es)_2 or no options.
        *posp = 0;
        *endp = bin_size;
        false
    } else if Cons::try_from(l).is_ok() {
        let mut l = l;
        while let Ok(cell) = Cons::try_from(l) {
            let (t, tail) = cell.pair();
            let Some((pos, end)) = parse_scope_opt(t, bin_size) else {
                return badarg(posp, endp);
            };
            *posp = pos;
            *endp = end;
            l = tail;
        }
        false
    } else {
        badarg(posp, endp)
    }
}

/// `parse_split_opts_list`: `true` for badarg.
// Port of erts/emulator/beam/erl_bif_binary.c (parse_split_opts_list), OTP-29.1.1.
fn parse_split_opts_list(
    l: Term,
    bin: Term,
    posp: &mut usize,
    endp: &mut usize,
    optp: &mut u32,
) -> bool {
    let (_, _, bin_size) =
        arinsal_term::raw::erts_get_bitstring(bin).expect("ASSERT(is_bitstring(bin))");
    if bin_size % 8 != 0 {
        return true;
    }
    let bin_size = bin_size / 8;

    *optp = 0;
    *posp = 0;
    *endp = bin_size;

    if l == Term::NON_VALUE || l == Term::NIL {
        false
    } else if Cons::try_from(l).is_ok() {
        let mut l = l;
        while let Ok(cell) = Cons::try_from(l) {
            let (t, tail) = cell.pair();
            l = tail;
            if t == Term::atom(atoms::GLOBAL) {
                *optp |= BF_FLAG_GLOBAL;
                continue;
            }
            if t == Term::atom(atoms::TRIM) {
                *optp |= BF_FLAG_SPLIT_TRIM;
                continue;
            }
            if t == Term::atom(atoms::TRIM_ALL) {
                *optp |= BF_FLAG_SPLIT_TRIM_ALL;
                continue;
            }
            let Some((pos, end)) = parse_scope_opt(t, bin_size) else {
                return true;
            };
            *posp = pos;
            *endp = end;
        }
        false
    } else {
        true
    }
}

/// `do_binary_find`. `ctx_bin` is the trap's context reference, whose
/// `ERTS_MAGIC_BIN_DATA` the caller already passed as `*ctxp` (a Rust reference cannot be the
/// `NULL` that `binary_find_trap` starts from).
// Port of erts/emulator/beam/erl_bif_binary.c (do_binary_find), OTP-29.1.1.
fn do_binary_find(
    p: &mut crate::CP<'_>,
    subject: Term,
    ctxp: &mut &mut BinaryFindContext,
    pat_bin: usize,
    ctx_bin: Option<Term>,
    res_term: &mut Term,
) -> BFReturn {
    let is_first_call = ctx_bin.is_none();
    if !is_first_call {
        ctxp.pat_bin = pat_bin;
    }

    let initial_reds = get_reds(p, ctxp.loop_factor);
    ctxp.reds = initial_reds;

    match ctxp.state {
        BinaryFindState::Search => {
            let ctx = &mut **ctxp;
            let Some(runres) = arinsal_term::erl_bits::with_aligned_bytes(subject, |bytes| {
                (ctx.search.find)(ctx, bytes)
            }) else {
                return do_binary_find_badarg(p, ctxp, is_first_call);
            };
            if runres == BFReturn::NotFound {
                *res_term = (ctxp.not_found)(p, subject, ctxp);
            } else if runres == BFReturn::Restart {
                if is_first_call {
                    *ctxp = bf_context_export(p, ctxp);
                    p.set_gc_enabled(false);
                }
                *res_term = Term::NON_VALUE;
                return BFReturn::Restart;
            } else {
                *res_term = (ctxp.found)(p, subject, ctxp);
            }
        }
        BinaryFindState::Result => {
            *res_term = (ctxp.found)(p, subject, ctxp);
        }
        BinaryFindState::Done => {
            debug_assert!(false, "Unknown state in do_binary_find");
            return do_binary_find_badarg(p, ctxp, is_first_call);
        }
    }
    if *res_term == Term::NON_VALUE {
        if is_first_call {
            p.set_gc_enabled(false);
        }
        return BFReturn::Restart;
    }
    if let Some(done) = ctxp.search.done {
        done(ctxp);
    }
    ctxp.state = BinaryFindState::Done;
    if !is_first_call {
        p.set_gc_enabled(true);
    }
    bump_reds(
        p,
        (initial_reds.wrapping_sub(ctxp.reds) / ctxp.loop_factor) as i32,
    );
    BFReturn::Ok
}

/// The `badarg:` exit of `do_binary_find`.
fn do_binary_find_badarg(
    p: &mut crate::CP<'_>,
    ctx: &mut BinaryFindContext,
    is_first_call: bool,
) -> BFReturn {
    if !is_first_call {
        if let Some(done) = ctx.search.done {
            done(ctx);
        }
        ctx.state = BinaryFindState::Done;
        p.set_gc_enabled(true);
    }
    BFReturn::Badarg
}

/// The tail of `binary_match`/`binary_split` after `parse_*_opts_list`: compile, search, and
/// return, trap or fail.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_match, binary_split), OTP-29.1.1.
fn binary_find_start(
    c_p: *mut ProcessHeader,
    p: &mut crate::CP<'_>,
    ctx: &mut BinaryFindContext,
    arg1: Term,
    arg2: Term,
    results: [BinaryFindResult; 3],
) -> u64 {
    let mut pat_bin = 0;
    if maybe_binary_match_compile(ctx, arg2, &mut pat_bin) != BFReturn::Ok {
        return bif_badarg(c_p).tagged_word();
    }
    let [not_found, single, global] = results;
    bf_context_init(ctx, not_found, single, global, pat_bin);
    let mut ctx = ctx;
    let mut result = Term::NON_VALUE;
    let runres = do_binary_find(p, arg1, &mut ctx, pat_bin, None, &mut result);
    if runres == BFReturn::Ok && ctx.pat_term == Term::NON_VALUE {
        drop(raw::pat_bin_take(pat_bin));
    }
    match runres {
        BFReturn::Ok => crate::native_hooks::raw(result),
        BFReturn::Restart => {
            crate::natives::bif::bump_all_reds(p);
            debug_assert!(
                result == Term::NON_VALUE && ctx.trap_term != result && ctx.pat_term != result
            );
            let args = [arg1, ctx.trap_term, ctx.pat_term];
            bif_trap_export(p, binary_find_trap_export(), &args).tagged_word()
        }
        _ => bif_badarg(c_p).tagged_word(),
    }
}

/// `binary_match`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_match), OTP-29.1.1.
fn binary_match(c_p: *mut ProcessHeader, arg1: Term, arg2: Term, arg3: Term, flags: u32) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    if arinsal_term::raw::erts_get_bitstring(arg1).is_none() {
        return bif_badarg(c_p).tagged_word();
    }
    let mut c_buff = BinaryFindContext::c_buff();
    let ctx = &mut c_buff;
    ctx.flags = flags;
    if parse_match_opts_list(arg3, arg1, &mut ctx.hsstart, &mut ctx.hsend) {
        return bif_badarg(c_p).tagged_word();
    }
    binary_find_start(
        c_p,
        p,
        ctx,
        arg1,
        arg2,
        [
            do_match_not_found_result,
            do_match_single_result,
            do_match_global_result,
        ],
    )
}

/// `binary:match/2`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_match_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_match_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [arg1, arg2] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(binary_match(c_p, arg1, arg2, Term::NON_VALUE, 0))
}

/// `binary:match/3`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_match_3), OTP-29.1.1.
pub(crate) extern "C" fn binary_match_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [arg1, arg2, arg3] = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(binary_match(c_p, arg1, arg2, arg3, 0))
}

/// `binary:matches/2`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_matches_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_matches_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [arg1, arg2] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(binary_match(
        c_p,
        arg1,
        arg2,
        Term::NON_VALUE,
        BF_FLAG_GLOBAL,
    ))
}

/// `binary:matches/3`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_matches_3), OTP-29.1.1.
pub(crate) extern "C" fn binary_matches_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [arg1, arg2, arg3] = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(binary_match(c_p, arg1, arg2, arg3, BF_FLAG_GLOBAL))
}

/// `binary_split`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_split), OTP-29.1.1.
fn binary_split(c_p: *mut ProcessHeader, arg1: Term, arg2: Term, arg3: Term) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    if arinsal_term::raw::erts_get_bitstring(arg1).is_none() {
        return bif_badarg(c_p).tagged_word();
    }
    let mut c_buff = BinaryFindContext::c_buff();
    let ctx = &mut c_buff;
    if parse_split_opts_list(arg3, arg1, &mut ctx.hsstart, &mut ctx.hsend, &mut ctx.flags) {
        return bif_badarg(c_p).tagged_word();
    }
    binary_find_start(
        c_p,
        p,
        ctx,
        arg1,
        arg2,
        [
            do_split_not_found_result,
            do_split_single_result,
            do_split_global_result,
        ],
    )
}

/// `binary:split/2`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_split_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_split_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [arg1, arg2] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(binary_split(c_p, arg1, arg2, Term::NON_VALUE))
}

/// `binary:split/3`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_split_3), OTP-29.1.1.
pub(crate) extern "C" fn binary_split_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [arg1, arg2, arg3] = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(binary_split(c_p, arg1, arg2, arg3))
}

/// `do_match_not_found_result`.
// Port of erts/emulator/beam/erl_bif_binary.c (do_match_not_found_result), OTP-29.1.1.
fn do_match_not_found_result(
    _p: &mut crate::CP<'_>,
    _subject: Term,
    ctxp: &mut &mut BinaryFindContext,
) -> Term {
    if ctxp.flags & BF_FLAG_GLOBAL != 0 {
        Term::NIL
    } else {
        Term::atom(atoms::NOMATCH)
    }
}

/// `do_match_single_result`.
// Port of erts/emulator/beam/erl_bif_binary.c (do_match_single_result), OTP-29.1.1.
fn do_match_single_result(
    p: &mut crate::CP<'_>,
    _subject: Term,
    ctxp: &mut &mut BinaryFindContext,
) -> Term {
    let ff = &ctxp.ff;
    let erlen = erts_make_integer(ff.len, p);
    let ret = erts_make_integer(ff.pos, p);
    let hp = p.heap_mut().alloc_halloc(3);
    tuple2_at(hp, ret, erlen)
}

/// The `fa->data = fa->d.{ac,bm}.out` and `fa->size = fa->d.{ac,bm}.m` of a result phase.
#[inline(always)]
fn fa_data(ctx: &mut BinaryFindContext) -> (&mut [FindallData], usize) {
    if ctx.pat_type == Term::atom(atoms::AC) {
        (&mut ctx.fa.ac.out, ctx.fa.ac.m)
    } else {
        (&mut ctx.fa.bm.out, ctx.fa.bm.m)
    }
}

/// `do_match_global_result`: the `[{Pos, Len}]` list, built over as many calls as the
/// reductions need.
// Port of erts/emulator/beam/erl_bif_binary.c (do_match_global_result), OTP-29.1.1.
fn do_match_global_result(
    p: &mut crate::CP<'_>,
    _subject: Term,
    ctxp: &mut &mut BinaryFindContext,
) -> Term {
    let mut reds = ctxp.reds;

    if ctxp.state == BinaryFindState::Search {
        let (_, size) = fa_data(ctxp);
        let fa = &mut ctxp.fa;
        fa.size = size;
        fa.tail = fa.size as isize - 1;
        fa.head = 0;
        fa.end_pos = 0;
        fa.term = Term::NIL;
        if !ctxp.exported && (ctxp.fa.size * 2) >= reds {
            *ctxp = bf_context_export(p, ctxp);
        }
        ctxp.fa.factory = Some(HeapFactory::proc_prealloc_init(
            p.heap_mut(),
            ctxp.fa.size * (3 + 2),
        ));
        ctxp.state = BinaryFindState::Result;
    }

    let ctx = &mut **ctxp;
    if ctx.fa.end_pos == 0 {
        let size = ctx.fa.size;
        let mut i = ctx.fa.head as usize;
        while i < size {
            reds = reds.wrapping_sub(1);
            if reds == 0 {
                debug_assert!(ctx.exported);
                ctx.fa.head = i as isize;
                ctx.reds = reds;
                return Term::NON_VALUE;
            }
            let (pos, len) = {
                let fad = &fa_data(ctx).0[i];
                (fad.pos, fad.len)
            };
            let epos = erts_make_integer(pos, p);
            let elen = erts_make_integer(len, p);
            let fad = &mut fa_data(ctx).0[i];
            fad.epos = epos;
            fad.elen = elen;
            i += 1;
        }
        ctx.fa.end_pos = 1;
        ctx.fa.head = ctx.fa.tail;
    }

    let mut factory = ctx
        .fa
        .factory
        .take()
        .expect("erts_factory_proc_prealloc_init");
    let mut block = factory.open(p.heap_mut());
    let mut term = ctx.fa.term;
    let mut i = ctx.fa.head;
    let (fad, _) = fa_data(ctx);
    while i >= 0 {
        reds = reds.wrapping_sub(1);
        if reds == 0 {
            break;
        }
        let hp = block.cursor();
        let FindallData { epos, elen, .. } = fad[i as usize];
        let tpl = tuple2_at(hp, epos, elen);
        term = arinsal_term::raw::cons_at(hp.wrapping_add(3), tpl, term);
        block.set_cursor(hp.wrapping_add(5));
        i -= 1;
    }
    factory.park(block);
    ctx.fa.term = term;
    ctx.reds = reds;
    if i >= 0 {
        debug_assert!(ctx.exported);
        ctx.fa.head = i;
        ctx.fa.factory = Some(factory);
        return Term::NON_VALUE;
    }
    factory.close(p.heap_mut());
    term
}

/// `do_split_not_found_result`.
// Port of erts/emulator/beam/erl_bif_binary.c (do_split_not_found_result), OTP-29.1.1.
fn do_split_not_found_result(
    p: &mut crate::CP<'_>,
    subject: Term,
    ctxp: &mut &mut BinaryFindContext,
) -> Term {
    if ctxp.flags & (BF_FLAG_SPLIT_TRIM | BF_FLAG_SPLIT_TRIM_ALL) != 0
        && arinsal_term::raw::erts_get_bitstring(subject).map(|(_, _, size)| size) == Some(0)
    {
        return Term::NIL;
    }
    let hp = p.heap_mut().alloc_halloc(2);
    arinsal_term::raw::cons_at(hp, subject, Term::NIL)
}

/// `NBITS(x)`.
#[inline(always)]
const fn nbits(x: usize) -> usize {
    x * 8
}

/// `do_split_single_result`.
// Port of erts/emulator/beam/erl_bif_binary.c (do_split_single_result), OTP-29.1.1.
fn do_split_single_result(
    p: &mut crate::CP<'_>,
    subject: Term,
    ctxp: &mut &mut BinaryFindContext,
) -> Term {
    let ctx = &**ctxp;
    let pos = ctx.ff.pos;
    let len = ctx.ff.len;
    let b = arinsal_term::raw::erts_get_bitstring_ref(subject).expect("is_bitstring(subject)");

    if ctx.flags & (BF_FLAG_SPLIT_TRIM | BF_FLAG_SPLIT_TRIM_ALL) != 0 && b.size == nbits(pos + len)
    {
        if pos > 0 {
            let mut hp = p
                .heap_mut()
                .alloc_halloc(arinsal_term::erts_extracted_bitstring_size(nbits(pos)) + 2);
            let extracted =
                arinsal_term::raw::term_from_bits(crate::raw::erl_bits::erts_build_sub_bitstring(
                    &raw mut hp,
                    b.br_flags,
                    b.br,
                    b.base,
                    b.offset as u64,
                    nbits(pos) as u64,
                ));
            arinsal_term::raw::cons_at(hp, extracted, Term::NIL)
        } else {
            Term::NIL
        }
    } else {
        let hp_need = (BUILD_SUB_BITSTRING_HEAP_NEED + 2) * 2;
        let mut hp = p.heap_mut().alloc_halloc(hp_need);
        let hp_end = hp.wrapping_add(hp_need);

        let first = if ctx.flags & BF_FLAG_SPLIT_TRIM_ALL != 0 && pos == 0 {
            Term::NIL
        } else {
            arinsal_term::raw::term_from_bits(crate::raw::erl_bits::erts_build_sub_bitstring(
                &raw mut hp,
                b.br_flags,
                b.br,
                b.base,
                b.offset as u64,
                nbits(pos) as u64,
            ))
        };
        let rest =
            arinsal_term::raw::term_from_bits(crate::raw::erl_bits::erts_build_sub_bitstring(
                &raw mut hp,
                b.br_flags,
                b.br,
                b.base,
                (b.offset + nbits(pos + len)) as u64,
                (b.size - nbits(pos + len)) as u64,
            ));
        let mut ret = arinsal_term::raw::cons_at(hp, rest, Term::NIL);
        hp = hp.wrapping_add(2);
        if first != Term::NIL {
            ret = arinsal_term::raw::cons_at(hp, first, ret);
            hp = hp.wrapping_add(2);
        }
        p.heap_mut().hrelease(hp_end, hp);
        ret
    }
}

/// `do_split_global_result`: the pieces from the last match backwards, built over as many
/// calls as the reductions need.
// Port of erts/emulator/beam/erl_bif_binary.c (do_split_global_result), OTP-29.1.1.
fn do_split_global_result(
    p: &mut crate::CP<'_>,
    subject: Term,
    ctxp: &mut &mut BinaryFindContext,
) -> Term {
    let mut reds = ctxp.reds;

    if ctxp.state == BinaryFindState::Search {
        let (_, size) = fa_data(ctxp);
        let fa = &mut ctxp.fa;
        fa.size = size;
        fa.tail = fa.size as isize - 1;
        fa.head = fa.tail;
        let (_, _, subject_size) =
            arinsal_term::raw::erts_get_bitstring(subject).expect("is_bitstring(subject)");
        fa.end_pos = subject_size / 8;
        fa.term = Term::NIL;
        if !ctxp.exported && (ctxp.fa.head + 1) as usize >= reds {
            *ctxp = bf_context_export(p, ctxp);
        }
        ctxp.fa.factory = Some(HeapFactory::proc_prealloc_init(
            p.heap_mut(),
            (ctxp.fa.size + 1) * (BUILD_SUB_BITSTRING_HEAP_NEED + 2),
        ));
        ctxp.state = BinaryFindState::Result;
    }

    let b = arinsal_term::raw::erts_get_bitstring_ref(subject).expect("is_bitstring(subject)");
    debug_assert!(b.size.is_multiple_of(8));

    let ctx = &mut **ctxp;
    let mut do_trim = ctx.flags & (BF_FLAG_SPLIT_TRIM | BF_FLAG_SPLIT_TRIM_ALL);
    let mut factory = ctx
        .fa
        .factory
        .take()
        .expect("erts_factory_proc_prealloc_init");
    let mut block = factory.open(p.heap_mut());
    let mut hp = block.cursor();
    let mut term = ctx.fa.term;
    let mut end_pos = ctx.fa.end_pos;
    let mut i = ctx.fa.head;
    let mut flags = ctx.flags;
    let (fad, _) = fa_data(ctx);
    let mut trapped = false;

    while i >= 0 {
        reds = reds.wrapping_sub(1);
        if reds == 0 {
            if do_trim == 0 && (flags & BF_FLAG_SPLIT_TRIM) != 0 {
                flags &= !BF_FLAG_SPLIT_TRIM;
            }
            trapped = true;
            break;
        }
        let FindallData { pos, len, .. } = fad[i as usize];
        let extracted_offset = nbits(pos + len) + b.offset;
        let extracted_size = nbits(end_pos - (pos + len));

        if !(extracted_size == 0 && do_trim != 0) {
            let extracted =
                arinsal_term::raw::term_from_bits(crate::raw::erl_bits::erts_build_sub_bitstring(
                    &raw mut hp,
                    b.br_flags,
                    b.br,
                    b.base,
                    extracted_offset as u64,
                    extracted_size as u64,
                ));
            term = arinsal_term::raw::cons_at(hp, extracted, term);
            hp = hp.wrapping_add(2);
            do_trim &= !BF_FLAG_SPLIT_TRIM;
        }
        end_pos = pos;
        i -= 1;
    }

    if !trapped {
        let extracted_size = nbits(fad[0].pos);
        if !(extracted_size == 0 && do_trim != 0) {
            let extracted =
                arinsal_term::raw::term_from_bits(crate::raw::erl_bits::erts_build_sub_bitstring(
                    &raw mut hp,
                    b.br_flags,
                    b.br,
                    b.base,
                    b.offset as u64,
                    extracted_size as u64,
                ));
            term = arinsal_term::raw::cons_at(hp, extracted, term);
            hp = hp.wrapping_add(2);
        }
    }

    block.set_cursor(hp);
    factory.park(block);
    ctx.fa.head = i;
    ctx.fa.term = term;
    ctx.fa.end_pos = end_pos;
    ctx.flags = flags;
    ctx.reds = reds;
    if trapped {
        debug_assert!(ctx.exported);
        ctx.fa.factory = Some(factory);
        return Term::NON_VALUE;
    }
    factory.close(p.heap_mut());
    term
}

/// `erlang:binary_find_trap/3`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_find_trap), OTP-29.1.1.
pub(crate) extern "C" fn binary_find_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg1, arg2, arg3] = crate::bif_table::bif_args::<3>(reg);
    let mut result = Term::NON_VALUE;
    let pat_bin =
        std::ptr::from_ref(raw::magic_ref(arg3).expect("erts_magic_ref2bin(BIF_ARG_3)")) as usize;
    let mut ctx = raw::bf_context_data(arg2);
    let runres = do_binary_find(p, arg1, &mut ctx, pat_bin, Some(arg2), &mut result);
    crate::native_hooks::from_raw(if runres == BFReturn::Ok {
        debug_assert!(result != Term::NON_VALUE);
        crate::native_hooks::raw(result)
    } else {
        debug_assert!(result == Term::NON_VALUE);
        bif_trap_export(p, binary_find_trap_export(), &[arg1, arg2, arg3]).tagged_word()
    })
}

/// `BUILD_SUB_BITSTRING_HEAP_NEED`: `MAX(ERL_SUB_BITS_SIZE, heap_bits_size(ERL_ONHEAP_BITS_LIMIT))`.
const BUILD_SUB_BITSTRING_HEAP_NEED: usize = 10;

// ---- first / last / at / referenced_byte_size / longest_common_* / copy / *_unsigned --------

/// `get_reds(p, loop_factor)`: the loop iterations this call may run.
// Port of erts/emulator/beam/erl_bif_binary.c (get_reds), OTP-29.1.1.
fn get_reds(p: &crate::CP<'_>, loop_factor: usize) -> usize {
    let reds = bif_reds_left(p) * loop_factor;
    let tmp = crate::natives::erts_debug::binary_loop_limit() as usize;
    if tmp != 0 && tmp < reds {
        return tmp;
    }
    if reds == 0 {
        return 1;
    }
    reds
}

/// `copy_binary_to_buffer(dst, dst_offs, base, offset, n)` with `base` and `offset` from
/// `ERTS_GET_BITSTRING` of a bitstring this BIF holds.
// Port of erts/emulator/beam/erl_bits.h (copy_binary_to_buffer), OTP-29.1.1.
#[inline(always)]
fn copy_binary_to_buffer(
    dst: &mut [u8],
    dst_offs: usize,
    base: *const u8,
    offset: usize,
    n: usize,
) {
    let source = raw::bitstring_bytes(base, (offset + n).div_ceil(8));
    crate::natives::erl_iolist_generic::copy_bits(dst, dst_offs, source, offset, n);
}

/// `term_to_Uint`.
// Port of erts/emulator/beam/big.c (term_to_Uint), OTP-29.1.1.
#[inline(always)]
pub(super) fn term_to_uint(term: Term) -> Option<usize> {
    arinsal_arith::big::term_to_uint(term).map(|n| n as usize)
}

/// `erts_make_integer(x, p)`.
// Port of erts/emulator/beam/utils.c (erts_make_integer), OTP-29.1.1.
#[inline(always)]
fn erts_make_integer(x: usize, p: &mut crate::CP<'_>) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(x as u64)
}

/// `binary:first/1`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_first_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_first_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [bin] = crate::bif_table::bif_args::<1>(reg);
    if let Some((base, offset, size)) = arinsal_term::raw::erts_get_bitstring(bin)
        && size % 8 == 0
        && size >= 8
    {
        let mut first_byte = [0u8];
        copy_binary_to_buffer(&mut first_byte, 0, base, offset, 8);
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::make_small(
            i64::from(first_byte[0]),
        )));
    }
    bif_badarg(c_p)
}

/// `binary:last/1`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_last_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_last_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [bin] = crate::bif_table::bif_args::<1>(reg);
    if let Some((base, offset, size)) = arinsal_term::raw::erts_get_bitstring(bin)
        && size % 8 == 0
        && size >= 8
    {
        let mut last_byte = [0u8];
        copy_binary_to_buffer(&mut last_byte, 0, base, offset + size - 8, 8);
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::make_small(
            i64::from(last_byte[0]),
        )));
    }
    bif_badarg(c_p)
}

/// `binary:at/2`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_at_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_at_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [bin, index] = crate::bif_table::bif_args::<2>(reg);
    if let Some((base, offset, size)) = arinsal_term::raw::erts_get_bitstring(bin)
        && let Some(index) = term_to_uint(index)
        && index < usize::MAX / 8
    {
        let index = index * 8;
        if size % 8 == 0 && index < size && (size - index) >= 8 {
            let mut indexed_byte = [0u8];
            copy_binary_to_buffer(&mut indexed_byte, 0, base, offset + index, 8);
            return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::make_small(
                i64::from(indexed_byte[0]),
            )));
        }
    }
    bif_badarg(c_p)
}

/// `binary:referenced_byte_size/1`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_referenced_byte_size_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_referenced_byte_size_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [bin] = crate::bif_table::bif_args::<1>(reg);
    let Some(b) = arinsal_term::raw::erts_get_bitstring_ref(bin) else {
        return bif_badarg(c_p);
    };
    let size = if !b.br.is_null() {
        arinsal_term::raw::erts_bin_ref_orig_size(b.br)
    } else {
        b.size / 8
    };
    crate::native_hooks::from_raw(crate::native_hooks::raw(erts_make_integer(size, p)))
}

/// `COMMON_LOOP_FACTOR`.
const COMMON_LOOP_FACTOR: usize = 10;
/// `ERTS_CACHE_LINE_SIZE`: the size of each `__scratchpad`.
const ERTS_CACHE_LINE_SIZE: usize = 64;

/// `longest_common_copy_bits`: the `stride` bits of `binary` at `position` from its start
/// (prefix) or its end (suffix), in place when byte aligned, else copied into `scratchpad`.
// Port of erts/emulator/beam/erl_bif_binary.c (longest_common_copy_bits), OTP-29.1.1.
#[inline(always)]
fn longest_common_copy_bits(
    suffix: bool,
    binary: Term,
    scratchpad: &mut [u8; ERTS_CACHE_LINE_SIZE],
    position: usize,
    stride: usize,
) -> &[u8] {
    let (base, mut offset, size) =
        arinsal_term::raw::erts_get_bitstring(binary).expect("a binary of the trap tuple");
    // When searching backwards, the position is from the back of the binary.
    if suffix {
        debug_assert!(size >= position + stride);
        offset += size - position - stride;
    } else {
        offset += position;
    }
    if offset % 8 != 0 {
        copy_binary_to_buffer(scratchpad, 0, base, offset, stride);
        return &scratchpad[..];
    }
    raw::bitstring_bytes(base.wrapping_add(offset / 8), stride.div_ceil(8))
}

/// `continue_longest_common`: compare the binaries of the tuple `binaries` stride by stride from
/// `binary_index` at `position` (both counted from the front, or the back for a suffix).
// Port of erts/emulator/beam/erl_bif_binary.c (continue_longest_common), OTP-29.1.1.
fn continue_longest_common(
    p: &mut crate::CP<'_>,
    suffix: bool,
    binaries: Term,
    mut binary_index: usize,
    mut smallest_size: usize,
    mut position: usize,
) -> u64 {
    let binary_array = arinsal_term::raw::Tuple::try_from(binaries).expect("the trap tuple");
    let binary_count = binary_array.arity();
    debug_assert!(binary_index >= 1 && binary_index < binary_count && binary_count >= 2);
    let save_reds = get_reds(p, COMMON_LOOP_FACTOR) as isize;
    let mut reds = save_reds;
    loop {
        let mut scratchpad_0 = [0u8; ERTS_CACHE_LINE_SIZE];
        let mut scratchpad_1 = [0u8; ERTS_CACHE_LINE_SIZE];
        if reds < 0 {
            crate::natives::bif::bump_all_reds(p);
            let export = if suffix {
                binary_longest_suffix_trap_export()
            } else {
                binary_longest_prefix_trap_export()
            };
            let smallest = erts_make_integer(smallest_size, p);
            let pos = erts_make_integer(position, p);
            let index = Term::make_small(binary_index as i64);
            return bif_trap_export(p, export, &[binaries, index, smallest, pos]).tagged_word();
        }
        debug_assert!(position < smallest_size);
        let mut stride = (smallest_size - position).min(ERTS_CACHE_LINE_SIZE * 8);
        let mut ref_bytes = longest_common_copy_bits(
            suffix,
            binary_array.get(0).expect("arity >= 2"),
            &mut scratchpad_0,
            position,
            stride,
        );
        // Handle all other binaries at this position, advancing it iff all binaries agree on a
        // common prefix or suffix.
        while reds >= 0 && position < smallest_size {
            let cmp_bytes = longest_common_copy_bits(
                suffix,
                binary_array.get(binary_index).expect("index < arity"),
                &mut scratchpad_1,
                position,
                stride,
            );
            let mut offset = 0;
            while offset < stride {
                let i = (if suffix { stride - offset - 8 } else { offset }) / 8;
                if ref_bytes[i] != cmp_bytes[i] {
                    smallest_size = position + offset;
                    stride = offset;
                    if suffix {
                        // The next binary is compared with a smaller stride, which places its
                        // tail at another offset: shunt the reference to match.
                        ref_bytes = &ref_bytes[i + 1..];
                    }
                    break;
                }
                offset += 8;
            }
            binary_index += 1;
            reds -= stride as isize;
            if binary_index == binary_count {
                position += stride;
                binary_index = 1;
                break;
            }
        }
        if position >= smallest_size {
            break;
        }
    }
    debug_assert_eq!(position, smallest_size);
    bump_reds(p, ((save_reds - reds) / COMMON_LOOP_FACTOR as isize) as i32);
    crate::native_hooks::raw(erts_make_integer(position / 8, p))
}

/// `start_longest_common`.
// Port of erts/emulator/beam/erl_bif_binary.c (start_longest_common), OTP-29.1.1.
fn start_longest_common(c_p: *mut ProcessHeader, list: Term, suffix: bool) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let mut smallest_size = usize::MAX;
    let mut binary_count = 0;
    // First just count the number of binaries.
    let mut l = list;
    while let Ok(cell) = Cons::try_from(l) {
        let (binary, tail) = cell.pair();
        l = tail;
        let Some((_, _, size)) = arinsal_term::raw::erts_get_bitstring(binary) else {
            return bif_badarg(c_p).tagged_word();
        };
        if size % 8 != 0 {
            return bif_badarg(c_p).tagged_word();
        }
        smallest_size = smallest_size.min(size);
        binary_count += 1;
    }
    if binary_count >= arinsal_term::MAX_ARITYVAL {
        return bif_system_limit(c_p).tagged_word();
    } else if l != Term::NIL || binary_count == 0 {
        return bif_badarg(c_p).tagged_word();
    }
    // Weed out trivial cases as they complicate the main loop.
    if smallest_size == 0 || binary_count == 1 {
        return crate::native_hooks::raw(erts_make_integer(smallest_size / 8, p));
    }
    let mut l = list;
    let binaries =
        TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).tuple_from_fn(binary_count, |_| {
            let (binary, tail) = Cons::try_from(l).expect("counted cell").pair();
            l = tail;
            binary
        });
    continue_longest_common(p, suffix, binaries, 1, smallest_size, 0)
}

/// `binary_longest_common_trap`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_longest_common_trap), OTP-29.1.1.
fn binary_longest_common_trap(c_p: *mut ProcessHeader, suffix: bool, reg: *mut Term) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [binaries, index, size, position] = crate::bif_table::bif_args::<4>(reg);
    let binary_index = index.as_small().expect("small binary index") as usize;
    let smallest_size = term_to_uint(size).expect("trap smallest size");
    let position = term_to_uint(position).expect("trap position");
    continue_longest_common(p, suffix, binaries, binary_index, smallest_size, position)
}

/// `erlang:binary_longest_prefix_trap/4`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_longest_prefix_trap), OTP-29.1.1.
pub(crate) extern "C" fn binary_longest_prefix_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(binary_longest_common_trap(c_p, false, reg))
}

/// `erlang:binary_longest_suffix_trap/4`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_longest_suffix_trap), OTP-29.1.1.
pub(crate) extern "C" fn binary_longest_suffix_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(binary_longest_common_trap(c_p, true, reg))
}

/// `binary:longest_common_prefix/1`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_longest_common_prefix_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_longest_common_prefix_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [list] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(start_longest_common(c_p, list, false))
}

/// `binary:longest_common_suffix/1`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_longest_common_suffix_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_longest_common_suffix_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [list] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(start_longest_common(c_p, list, true))
}

/// `get_need`: the bytes `u` needs, at least one.
// Port of erts/emulator/beam/erl_bif_binary.c (get_need), OTP-29.1.1.
#[inline(always)]
fn get_need(u: u64) -> usize {
    (u64::BITS - u.leading_zeros()).div_ceil(8).max(1) as usize
}

/// `is_atom(endianess) && (endianess == am_big || endianess == am_little)`.
#[inline(always)]
fn is_endianess(endianess: Term) -> bool {
    endianess == Term::atom(arinsal_term::atoms::BIG)
        || endianess == Term::atom(arinsal_term::atoms::LITTLE)
}

/// `erts_new_binary(p, n, &b)`: the binary and its payload.
// Port of erts/emulator/beam/erl_bits.c (erts_new_binary), OTP-29.1.1.
#[inline(always)]
fn erts_new_binary(p: &mut crate::CP<'_>, n: usize) -> (Term, &'static mut [u8]) {
    let (res, b) =
        TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).bitstring_with_address(n * 8);
    (res, raw::bitstring_bytes_mut(b, n))
}

/// `do_encode_unsigned`.
// Port of erts/emulator/beam/erl_bif_binary.c (do_encode_unsigned), OTP-29.1.1.
fn do_encode_unsigned(c_p: *mut ProcessHeader, uns: Term, endianess: Term) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    if !is_endianess(endianess) {
        return bif_badarg(c_p).tagged_word();
    }
    let big = endianess == Term::atom(arinsal_term::atoms::BIG);
    if let Some(x) = uns.as_small() {
        if x < 0 {
            return bif_badarg(c_p).tagged_word();
        }
        let mut u = x as u64;
        let n = get_need(u);
        let (res, b) = erts_new_binary(p, n);
        if big {
            for byte in b.iter_mut().rev() {
                *byte = u as u8;
                u >>= 8;
            }
        } else {
            for byte in b.iter_mut() {
                *byte = u as u8;
                u >>= 8;
            }
        }
        return crate::native_hooks::raw(res);
    }
    // Big.
    let res = arinsal_term::raw::with_bignum_digits(uns, |digits, sign| {
        if sign {
            return None;
        }
        let num_parts = digits.len();
        let n = (num_parts - 1) * size_of::<u64>() + get_need(digits[num_parts - 1]);
        let (res, b) = erts_new_binary(p, n);
        let mut d = 0u64;
        let mut j = 0usize;
        let mut put = |byte: &mut u8| {
            if j.is_multiple_of(size_of::<u64>()) {
                d = digits[j / size_of::<u64>()];
            }
            j += 1;
            *byte = d as u8;
            d >>= 8;
        };
        if big {
            b.iter_mut().rev().for_each(&mut put);
        } else {
            b.iter_mut().for_each(&mut put);
        }
        Some(res)
    });
    match res {
        Some(Some(res)) => crate::native_hooks::raw(res),
        _ => bif_badarg(c_p).tagged_word(),
    }
}

/// `do_decode_unsigned`.
// Port of erts/emulator/beam/erl_bif_binary.c (do_decode_unsigned), OTP-29.1.1.
fn do_decode_unsigned(c_p: *mut ProcessHeader, uns: Term, endianess: Term) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let Some((base, offset, size)) = arinsal_term::raw::erts_get_bitstring(uns) else {
        return bif_badarg(c_p).tagged_word();
    };
    if !is_endianess(endianess) || size % 8 != 0 {
        return bif_badarg(c_p).tagged_word();
    }
    let big = endianess == Term::atom(arinsal_term::atoms::BIG);
    let bitoffs = offset % 8;
    let mut size = size / 8;
    // With a bit offset, byte `i` is rolled from `bytes[i]` and `bytes[i + 1]`.
    let mut bytes = raw::bitstring_bytes(
        base.wrapping_add(offset / 8),
        size + usize::from(bitoffs != 0),
    );
    let byte_at = |bytes: &[u8], i: usize| -> u64 {
        if bitoffs != 0 {
            ((u64::from(bytes[i]) << bitoffs) | (u64::from(bytes[i + 1]) >> (8 - bitoffs))) & 0xFF
        } else {
            u64::from(bytes[i])
        }
    };
    // Align while rolling.
    if big {
        while size != 0 && byte_at(bytes, 0) == 0 {
            bytes = &bytes[1..];
            size -= 1;
        }
    } else {
        while size != 0 && byte_at(bytes, size - 1) == 0 {
            size -= 1;
        }
    }
    if size == 0 {
        return crate::native_hooks::raw(Term::make_small(0));
    }
    if size <= size_of::<u64>() {
        let mut u = 0u64;
        if big {
            for i in 0..size {
                u = (u << 8) | byte_at(bytes, i);
            }
        } else {
            for i in (0..size).rev() {
                u = (u << 8) | byte_at(bytes, i);
            }
        }
        return crate::native_hooks::raw(erts_make_integer(u as usize, p));
    }
    // Assume big, as we stripped away all zeroes from the MSB part of the binary.
    let num_parts = size.div_ceil(size_of::<u64>());
    let bigp = p.heap_mut().halloc(1 + num_parts);
    let res = bigp.make_pos_bignum_at(num_parts, |digits| {
        let mut j = size;
        let mut d = num_parts - 1;
        let mut roll = |i: usize| {
            digits[d] = (digits[d] << 8) | byte_at(bytes, i);
            j -= 1;
            if j.is_multiple_of(size_of::<u64>()) && j != 0 {
                d -= 1;
            }
        };
        if big {
            (0..size).for_each(&mut roll);
        } else {
            (0..size).rev().for_each(&mut roll);
        }
    });
    crate::native_hooks::raw(res)
}

/// `binary:encode_unsigned/1`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_encode_unsigned_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_encode_unsigned_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [uns] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(do_encode_unsigned(
        c_p,
        uns,
        Term::atom(arinsal_term::atoms::BIG),
    ))
}

/// `binary:encode_unsigned/2`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_encode_unsigned_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_encode_unsigned_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [uns, endianess] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(do_encode_unsigned(c_p, uns, endianess))
}

/// `binary:decode_unsigned/1`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_decode_unsigned_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_decode_unsigned_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [uns] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(do_decode_unsigned(
        c_p,
        uns,
        Term::atom(arinsal_term::atoms::BIG),
    ))
}

/// `binary:decode_unsigned/2`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_decode_unsigned_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_decode_unsigned_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [uns, endianess] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(do_decode_unsigned(c_p, uns, endianess))
}

/// `CopyBinState`.
// Port of erts/emulator/beam/erl_bif_binary.c (CopyBinState), OTP-29.1.1.
struct CopyBinState {
    source_bytes: *const u8,
    source_offset: usize,
    source_size: usize,
    target_bytes: usize,
    target_size: usize,
    copied_bits: usize,
}

/// Number of bits to copy per reduction.
const BITSTRING_COPY_LOOP_FACTOR: usize = ERTS_CACHE_LINE_SIZE * 8;

/// `binary_copy_loop`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_copy_loop), OTP-29.1.1.
#[inline(always)]
fn binary_copy_loop(cbs: &mut CopyBinState, trap_offset: usize) {
    let source = raw::bitstring_bytes(
        cbs.source_bytes,
        (cbs.source_offset + cbs.source_size).div_ceil(8),
    );
    let target = raw::bitstring_bytes_mut(cbs.target_bytes, cbs.target_size.div_ceil(8));
    while cbs.copied_bits < trap_offset {
        let copy_offset = cbs.copied_bits % cbs.source_size;
        let copy_stride = (trap_offset - cbs.copied_bits).min(cbs.source_size - copy_offset);
        crate::natives::erl_iolist_generic::copy_bits(
            target,
            cbs.copied_bits,
            source,
            cbs.source_offset + copy_offset,
            copy_stride,
        );
        cbs.copied_bits += copy_stride;
    }
    debug_assert_eq!(cbs.copied_bits, trap_offset);
}

/// `do_binary_copy`.
// Port of erts/emulator/beam/erl_bif_binary.c (do_binary_copy), OTP-29.1.1.
fn do_binary_copy(c_p: *mut ProcessHeader, bin: Term, en: Term) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let (Some((source_bytes, source_offset, source_size)), Some(duplicate_count)) =
        (arinsal_term::raw::erts_get_bitstring(bin), term_to_uint(en))
    else {
        return bif_badarg(c_p).tagged_word();
    };
    if source_size % 8 != 0 {
        return bif_badarg(c_p).tagged_word();
    }
    if duplicate_count == 0 || source_size == 0 {
        let empty = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).binary(&[]);
        return crate::native_hooks::raw(empty);
    }
    if duplicate_count >= usize::MAX / source_size {
        return bif_system_limit(c_p).tagged_word();
    }
    let max_copy_bits = get_reds(p, BITSTRING_COPY_LOOP_FACTOR);
    let target_size = source_size * duplicate_count;
    let (result, target_bytes) =
        TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).bitstring_with_address(target_size);
    let mut cbs = CopyBinState {
        source_bytes,
        source_offset,
        source_size,
        target_bytes,
        target_size,
        copied_bits: 0,
    };
    binary_copy_loop(&mut cbs, max_copy_bits.min(target_size));
    if cbs.copied_bits < cbs.target_size {
        // ERTS_BIF_YIELD3: ERTS_VBUMP_ALL_REDS, then BIF_TRAP3.
        crate::bif_traps::vbump_all_reds(p);
        let copied = erts_make_integer(cbs.copied_bits, p);
        return bif_trap_export(p, binary_copy_trap_export(), &[bin, result, copied]).tagged_word();
    }
    bump_reds(p, (cbs.target_size / BITSTRING_COPY_LOOP_FACTOR) as i32);
    crate::native_hooks::raw(result)
}

/// `binary:copy/1`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_copy_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_copy_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [bin] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(do_binary_copy(c_p, bin, Term::make_small(1)))
}

/// `binary:copy/2`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_copy_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_copy_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [bin, en] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(do_binary_copy(c_p, bin, en))
}

/// `erlang:binary_copy_trap/3`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_copy_trap), OTP-29.1.1.
pub(crate) extern "C" fn binary_copy_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [bin, result, copied] = crate::bif_table::bif_args::<3>(reg);
    let (source_bytes, source_offset, source_size) =
        arinsal_term::raw::erts_get_bitstring(bin).expect("binary_copy_trap source");
    // This function cannot be traced, so it's safe to update the contents.
    let (target_bytes, target_offset, target_size) =
        arinsal_term::raw::erts_get_bitstring(result).expect("binary_copy_trap target");
    debug_assert_eq!(target_offset, 0);
    let mut cbs = CopyBinState {
        source_bytes,
        source_offset,
        source_size,
        target_bytes: target_bytes as usize,
        target_size,
        copied_bits: term_to_uint(copied).expect("binary_copy_trap copied bits"),
    };
    let max_copy_bits = get_reds(p, BITSTRING_COPY_LOOP_FACTOR);
    let initial_target_offset = cbs.copied_bits;
    let mut trap_offset = cbs.target_size;
    if (usize::MAX - max_copy_bits) < initial_target_offset
        && initial_target_offset.wrapping_add(max_copy_bits) < trap_offset
    {
        trap_offset = initial_target_offset + max_copy_bits;
    }
    binary_copy_loop(&mut cbs, trap_offset);
    debug_assert!(cbs.copied_bits <= cbs.target_size);
    if cbs.copied_bits == cbs.target_size {
        let bits_copied = cbs.copied_bits - initial_target_offset;
        bump_reds(p, (bits_copied / BITSTRING_COPY_LOOP_FACTOR) as i32);
        return crate::native_hooks::from_raw(crate::native_hooks::raw(result));
    }
    crate::bif_traps::vbump_all_reds(p);
    let copied = erts_make_integer(cbs.copied_bits, p);
    bif_trap_export(p, binary_copy_trap_export(), &[bin, result, copied])
}

/// `erts_binary_part`.
// Port of erts/emulator/beam/erl_bif_binary.c (erts_binary_part), OTP-29.1.1.
pub(crate) fn erts_binary_part(
    c_p: *mut ProcessHeader,
    binary: Term,
    epos: Term,
    elen: Term,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let (Some(b), Some(mut pos), Some(mut len)) = (
        arinsal_term::raw::erts_get_bitstring_ref(binary),
        term_to_uint(epos),
        arinsal_arith::big::to_i64(elen),
    ) else {
        return bif_badarg(c_p).tagged_word();
    };
    if len < 0 {
        let lentmp = (len as u64).wrapping_neg();
        // overflow
        if (lentmp as i64) < 0 {
            return bif_badarg(c_p).tagged_word();
        }
        len = lentmp as i64;
        if len as usize > pos {
            return bif_badarg(c_p).tagged_word();
        }
        pos -= len as usize;
    }
    let len = len as usize;
    // overflow
    if pos.wrapping_add(len) < pos || (len > 0 && pos.wrapping_add(len) == pos) {
        return bif_badarg(c_p).tagged_word();
    }
    if b.size % 8 != 0 || b.size / 8 < pos + len {
        return bif_badarg(c_p).tagged_word();
    }
    let mut hp = HeapAlloc::alloc_fragment_only(p.heap_mut(), BUILD_SUB_BITSTRING_HEAP_NEED)
        .expect("HeapFragOnlyAlloc");
    let hp_end = hp.wrapping_add(BUILD_SUB_BITSTRING_HEAP_NEED);
    let result = crate::raw::erl_bits::erts_build_sub_bitstring(
        &raw mut hp,
        b.br_flags,
        b.br,
        b.base,
        (b.offset + pos * 8) as u64,
        (len * 8) as u64,
    );
    p.heap_mut().hrelease(hp_end, hp);
    result
}

/// `binary:part/3`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_binary_part_3), OTP-29.1.1.
pub(crate) extern "C" fn binary_part_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [bin, pos, len] = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(erts_binary_part(c_p, bin, pos, len))
}

/// `binary:part/2`.
// Port of erts/emulator/beam/erl_bif_binary.c (binary_binary_part_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_part_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [bin, range] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(match arinsal_term::erl_term::tuple_pair(range) {
        Some((pos, len)) => erts_binary_part(c_p, bin, pos, len),
        None => bif_badarg(c_p).tagged_word(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    fn no_result(_: &mut crate::CP<'_>, _: Term, _: &mut &mut BinaryFindContext) -> Term {
        Term::NIL
    }

    /// The Boyer-Moore searches of `bf_context_init`, restarted with 10 reductions per call.
    fn search(
        bytes: &[u8],
        needle: &[u8],
        scope: (usize, usize),
        flags: u32,
    ) -> Vec<(usize, usize)> {
        let _ = crate::boot::test_scheduler_unstarted(1);
        let pat_bin = raw::pat_bin_give(BoyerMoore::create(needle));
        let mut ctx = BinaryFindContext::c_buff();
        ctx.flags = flags;
        (ctx.hsstart, ctx.hsend) = scope;
        ctx.pat_type = Term::atom(atoms::BM);
        bf_context_init(&mut ctx, no_result, no_result, no_result, pat_bin);
        let mut calls = 0;
        let runres = loop {
            ctx.reds = 10;
            let runres = (ctx.search.find)(&mut ctx, bytes);
            if runres != BFReturn::Restart {
                break runres;
            }
            calls += 1;
            assert!(calls < bytes.len() + 2, "search made no progress");
        };
        let found = match (runres, flags & BF_FLAG_GLOBAL != 0) {
            (BFReturn::NotFound, _) => vec![],
            (_, false) => vec![(ctx.ff.pos, ctx.ff.len)],
            (_, true) => ctx.fa.bm.out[..ctx.fa.bm.m]
                .iter()
                .map(|fad| (fad.pos, fad.len))
                .collect(),
        };
        drop(raw::pat_bin_take(pat_bin));
        found
    }

    #[test]
    fn one_byte_pattern_minimum_search_window_matches_a_full_scan() {
        let bytes = b"zzzzzzzzzzza-z-a";
        for (needle, scope, flags, expected) in [
            (&b"a"[..], (0, bytes.len()), 0, vec![(11, 1)]),
            (&b"z"[..], (0, bytes.len()), 0, vec![(0, 1)]),
            (&b"q"[..], (0, bytes.len()), 0, vec![]),
            (
                &b"a"[..],
                (0, bytes.len()),
                BF_FLAG_GLOBAL,
                vec![(11, 1), (15, 1)],
            ),
            (
                &b"-"[..],
                (0, bytes.len()),
                BF_FLAG_GLOBAL,
                vec![(12, 1), (14, 1)],
            ),
            (&b"a"[..], (1, 3), 0, vec![]),
            (&b"a"[..], (11, 16), BF_FLAG_GLOBAL, vec![(11, 1), (15, 1)]),
            (&b"a-z"[..], (0, bytes.len()), 0, vec![(11, 3)]),
            (&b"z-a"[..], (0, bytes.len()), BF_FLAG_GLOBAL, vec![(13, 3)]),
        ] {
            assert_eq!(
                search(bytes, needle, scope, flags),
                expected,
                "needle={needle:?} scope={scope:?} flags={flags}"
            );
        }
    }
}

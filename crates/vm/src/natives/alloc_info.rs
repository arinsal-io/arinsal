//! The reply protocol used by `erlang:alloc_info/1` and `erlang:memory/0,1`.
//!
//! Port of erts/emulator/beam/erl_bif_info.c:2499,
//! erts/emulator/beam/erl_alloc.c (erts_request_alloc_info, reply_alloc_info),
//! erts/emulator/beam/erl_alloc_util.c (erts_alcu_info, erts_alcu_sz_info, info_carriers,
//! info_cpool, info_calls, sz_info_fix, add_fix_types),
//! erts/emulator/sys/common/erl_mseg.c (erts_mseg_info), and
//! erts/emulator/sys/common/erl_mmap.c (erts_mmap_info), OTP-29.1.1.

use super::{bld_char_list, sint_words, uint_words};
use crate::ProcRef;
use crate::natives::bif::{erts_bif_prep_error, erts_bif_prep_trap_ret};
use arinsal_alloc::ALLOCATOR_NAMES;
use arinsal_alloc::alloc_util::{
    AllocatorCallCounts, AllocatorClassInfo, AllocatorInfo, CarrierPoolStats, erts_alc_cc_giga_val,
    erts_alc_cc_val,
};
use arinsal_term::erl_term::{TagValDef, tag_val_def, tuple_arity, tuple_element};
use arinsal_term::{HeapAlloc, MagicBin, Term, TermBuilder, atoms, global_atoms};
use std::io::Write;
use std::sync::atomic::AtomicUsize;

#[path = "alloc_info/raw.rs"]
mod raw;

static ALLOC_SIZES_EXPORT: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
static ALLOC_INFO_EXPORT: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();

/// Initialize the allocator-info result continuations.
// Port of erts/emulator/beam/erl_bif_info.c (erts_bif_info_init), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_export_ref(&ALLOC_SIZES_EXPORT, "erlang", "alloc_sizes", 1);
    crate::bif_traps::init_export_ref(&ALLOC_INFO_EXPORT, "erlang", "alloc_info", 1);
}

fn alloc_sizes_export() -> &'static arinsal_term::ExportEntry {
    ALLOC_SIZES_EXPORT
        .get()
        .copied()
        .expect("alloc_sizes export initialized by erl_init")
}

/// Handle allocator and internal memory requests made by preloaded `erlang.erl`.
// Port of erts/emulator/beam/erl_bif_info.c (info_1_tuple), OTP-29.1.1.
pub(crate) fn system_info(p: &mut crate::CP<'_>, selector: Term) -> Option<Term> {
    let operation = global_atoms().text(tuple_element(selector, 0)?.as_atom()?)?;
    let arity = tuple_arity(selector)?;
    Some(match (operation, arity) {
        ("allocator" | "allocator_sizes", 2) => {
            let export = if operation == "allocator" {
                ALLOC_INFO_EXPORT
                    .get()
                    .expect("alloc_info export initialized by erl_init")
            } else {
                alloc_sizes_export()
            };
            erts_bif_prep_trap_ret(
                p,
                export,
                &[tuple_element(selector, 1).expect("two-element allocator selector")],
            )
        }
        ("memory_internal" | "allocator" | "allocator_sizes", 3) => erts_request_alloc_info(
            p,
            tuple_element(selector, 1).expect("allocator request reference"),
            tuple_element(selector, 2).expect("allocator request list"),
            operation != "allocator",
            operation == "memory_internal",
        ),
        ("memory_internal" | "allocator" | "allocator_sizes", _) => {
            erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG)
        }
        _ => return None,
    })
}

/// Thread-safe storage for an internal reference copied into each reply.
// Port of erts/emulator/beam/erl_bif_unique.h:346-451 (ErtsIRefStorage, erts_iref_storage_*),
// OTP-29.1.1.
pub(crate) enum ErtsIRefStorage {
    Ordinary([u32; 3]),
    PidRef([u32; 3], u64),
    Magic(MagicBin),
}

impl ErtsIRefStorage {
    pub(crate) fn save(reference: Term) -> Option<Self> {
        if !reference.is_internal_ref() {
            return None;
        }
        if let Some(owner) = reference.magic_owner() {
            return Some(Self::Magic(owner));
        }
        let ids = reference.local_ref_numbers()?;
        match reference.local_pid_ref_pid_word()? {
            Some(pid_word) => Some(Self::PidRef(ids, pid_word)),
            None => Some(Self::Ordinary(ids)),
        }
    }

    pub(crate) fn heap_size(&self) -> usize {
        match self {
            Self::Ordinary(_) | Self::Magic(_) => 3,
            Self::PidRef(_, _) => 4,
        }
    }

    pub(crate) fn make_ref<H: HeapAlloc + ?Sized>(&self, builder: &mut TermBuilder<'_, H>) -> Term {
        match self {
            Self::Ordinary(ids) => builder.local_ref(*ids),
            Self::PidRef(ids, pid_word) => builder
                .local_pid_ref_from_words(*ids, *pid_word as u32, (*pid_word >> 32) as u32)
                .expect("saved PID ref has a valid local PID"),
            Self::Magic(owner) => builder.magic_ref(owner.clone()),
        }
    }
}

// Port of erts/emulator/beam/erl_alloc.c (ErtsAllocInfoReq), OTP-29.1.1.
struct ErtsAllocInfoReq {
    refc: AtomicUsize,
    proc: ProcRef,
    iref: ErtsIRefStorage,
    allocators: Vec<&'static str>,
    requester: usize,
    only_sizes: bool,
    internal: bool,
}

// Port of erts/emulator/beam/erl_alloc.c:3362 (erts_request_alloc_info), OTP-29.1.1.
fn erts_request_alloc_info(
    p: &mut crate::CP<'_>,
    reference: Term,
    allocators: Term,
    only_sizes: bool,
    internal: bool,
) -> Term {
    let Some((iref, names)) = validate_request(reference, allocators) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    // Port of erl_alloc.c:3102 (reply_alloc_info) atom initialization. Done on
    // the caller before aux workers build replies, so the intern order matches
    // the aux-thread-then-requester order and does not race.
    super::alloc_atoms::note_memory_internal(&names, only_sizes);
    let allocators = names;
    let (proc, requester) =
        crate::erts_get_scheduler_data(|esdp| (crate::erts_current_proc_ref(esdp), esdp.no()))
            .expect("allocator info BIF runs on a normal scheduler");
    let aux_threads = arinsal_erts_process::ssi::erts_no_aux_work_threads() as usize;
    let request = ErtsAllocInfoReq {
        refc: AtomicUsize::new(aux_threads - 1),
        proc,
        iref,
        allocators,
        requester,
        only_sizes,
        internal,
    };
    raw::request_replies(aux_threads - 1, request);
    Term::atom(atoms::TRUE)
}

// The requester and the queued workers both report the allocator index of the executing thread.
// Port of erts/emulator/beam/erl_alloc.c:3102 (reply_alloc_info), OTP-29.1.1.
fn send_alloc_info_reply(request: &ErtsAllocInfoReq) {
    let ix = arinsal_alloc::thread_alloc_ix();
    let entries = gather_allocator_entries(
        &request.allocators,
        ix,
        request.requester,
        request.only_sizes,
        request.internal,
    );
    // Pass 1: exact message heap size, as reply_alloc_info does with szp.
    let hsz = 4 // outer {Ref, Ix, AiList}
        + request.iref.heap_size()
        + uint_words(ix as u64)
        + reply_entries_words(&entries);
    // Pass 2: single message heap via erts_alloc_message_heap and direct build.
    let current = (ix == request.requester).then(|| request.proc.ptr().as_non_null().as_ptr());
    super::Message::alloc_message_heap(
        &request.proc,
        current,
        Term::atom(atoms::SYSTEM),
        hsz,
        |hp| {
            let mut builder = TermBuilder::new(hp);
            let reference = request.iref.make_ref(&mut builder);
            let ai_list = bld_allocator_entries(&mut builder, &entries);
            let ix_term = builder.int_from_u64(ix as u64);
            builder.tuple3(reference, ix_term, ai_list)
        },
        |node, locks| {
            let _ =
                crate::erl_process::erts_scheduler().erts_queue_message(&request.proc, locks, node);
        },
    );
}

// Port of erts/emulator/beam/erl_alloc.c:3381-3426 (erts_request_alloc_info), OTP-29.1.1.
fn validate_request(
    reference: Term,
    allocators: Term,
) -> Option<(ErtsIRefStorage, Vec<&'static str>)> {
    let iref = ErtsIRefStorage::save(reference)?;
    if tag_val_def(allocators) != TagValDef::List {
        return None;
    }
    let mut names = Vec::new();
    arinsal_term::erl_term::for_each_list_term(allocators, |item| {
        let name = item.as_atom().and_then(|atom| global_atoms().text(atom));
        let name = arinsal_alloc::typed::allocator_names()
            .iter()
            .copied()
            .chain([
                "sys_alloc",
                "test_alloc",
                "alloc_util",
                "mseg_alloc",
                "erts_mmap",
            ])
            .find(|known| Some(*known) == name)
            .ok_or(())?;
        if names.contains(&name) {
            return Err(());
        }
        names.push(name);
        Ok(())
    })
    .ok()?;
    Some((iref, names))
}

struct FixTypesSnapshot {
    pooled: bool,
    entries: [(&'static str, usize, usize); arinsal_alloc::instances::FIX_TYPES],
}

enum AllocEntry {
    Disabled(&'static str),
    SysAlloc(Option<arinsal_alloc::SysAllocStat>),
    AllocUtil(Option<arinsal_alloc::alloc_util::AlcUInit>),
    ErtsMmap {
        name: &'static str,
        info: Option<(
            &'static arinsal_alloc::mmap::ErtsMemMapper,
            arinsal_alloc::mmap::ErtsMmapInfoStruct,
        )>,
    },
    Mseg {
        index: usize,
        info: arinsal_alloc::mseg::InstanceInfo,
        only_sizes: bool,
    },
    InstanceInfo {
        allocator: &'static str,
        instance: usize,
        info: AllocatorInfo,
        fix_types: Option<FixTypesSnapshot>,
    },
    InstanceSizes {
        allocator: &'static str,
        instance: usize,
        info: AllocatorInfo,
        fix_types: Option<FixTypesSnapshot>,
    },
}

/// Snapshot the replying thread's instances once before Pass 1 sizing and Pass 2 building.
// Port of erts/emulator/beam/erl_alloc.c:3146-3333 (reply_alloc_info), OTP-29.1.1.
fn gather_allocator_entries(
    allocators: &[&'static str],
    ix: usize,
    requester: usize,
    only_sizes: bool,
    internal: bool,
) -> Vec<AllocEntry> {
    let mut entries = Vec::new();
    let global_instances = ix == requester;
    for &name in allocators {
        match name {
            "mseg_alloc" => {
                entries.push(AllocEntry::Mseg {
                    index: ix,
                    info: arinsal_alloc::mseg::erts_mseg_info(ix, true),
                    only_sizes,
                });
                if global_instances {
                    entries.push(AllocEntry::Mseg {
                        index: 0,
                        info: arinsal_alloc::mseg::erts_mseg_info(0, true),
                        only_sizes,
                    });
                }
            }
            "erts_mmap" => {
                if global_instances {
                    use arinsal_alloc::mmap::{
                        ERTS_DFLT_MMAPPER, ERTS_LITERAL_MMAPPER, ErtsMemMapper, ErtsMmapInfoStruct,
                        erts_mmap_info,
                    };
                    let info = |mm: &'static ErtsMemMapper| {
                        let mut emis = ErtsMmapInfoStruct::default();
                        erts_mmap_info(mm, &mut emis);
                        (mm, emis)
                    };
                    entries.push(AllocEntry::ErtsMmap {
                        name: "literal_mmap",
                        info: (!only_sizes).then(|| info(&ERTS_LITERAL_MMAPPER)),
                    });
                    entries.push(AllocEntry::ErtsMmap {
                        name: "default_mmap",
                        info: (!only_sizes).then(|| info(&ERTS_DFLT_MMAPPER)),
                    });
                }
            }
            "sys_alloc" => {
                if global_instances {
                    entries.push(AllocEntry::SysAlloc(
                        (!only_sizes).then(arinsal_alloc::sys_alloc_stat),
                    ));
                }
            }
            "alloc_util" => {
                if global_instances {
                    let opts =
                        (!only_sizes).then(arinsal_alloc::alloc_util::erts_alcu_au_info_options);
                    entries.push(AllocEntry::AllocUtil(opts));
                }
            }
            _ => {
                // erts_allctrs_info[ai]: a disabled allocator replies `{A, false}`.
                let Some(ai) = arinsal_alloc::typed::allocator_info_entry(name)
                    .filter(|ai| ai.enabled && ai.alloc_util)
                else {
                    if global_instances {
                        entries.push(AllocEntry::Disabled(name));
                    }
                    continue;
                };
                // erts conses the local instance in front of the global instance.
                let local = (ai.thr_spec != 0 && ix != 0).then_some(ix);
                let global = global_instances.then_some(0);
                for instance in local.into_iter().chain(global) {
                    let info = arinsal_alloc::typed::allocator_info(name, instance, true)
                        .expect("allocator instance for replying thread");
                    if only_sizes {
                        let fix_types = (name == "fix_alloc"
                            && (internal || info.mbcs_pool.is_none()))
                        .then(|| snapshot_fix_types(info.instance, info.mbcs_pool.is_some()));
                        entries.push(AllocEntry::InstanceSizes {
                            allocator: name,
                            instance,
                            info,
                            fix_types,
                        });
                    } else {
                        let fix_types = (name == "fix_alloc" && info.mbcs_pool.is_none())
                            .then(|| snapshot_fix_types(info.instance, false));
                        entries.push(AllocEntry::InstanceInfo {
                            allocator: name,
                            instance,
                            info,
                            fix_types,
                        });
                    }
                }
            }
        }
    }
    entries
}

fn snapshot_fix_types(instance: usize, pooled: bool) -> FixTypesSnapshot {
    // sz_info_fix: every `allctr->fix[ix]`, named by `alloc_type_atoms[ERTS_ALC_T2N(fix->type)]`.
    let entries = std::array::from_fn(|ix| {
        let allocation_type = arinsal_alloc::typed::ErtsAlcType::from_fix_type_ix(ix);
        let (allocated, used) =
            arinsal_alloc::typed::fix_bytes(allocation_type, instance).expect("fixed-size type");
        (allocation_type.description(), allocated, used)
    });
    FixTypesSnapshot { pooled, entries }
}

/// `Uint **hpp, Uint *szp` of the erl_alloc_util.c, erl_mseg.c and erl_mmap.c info functions:
/// one pass sums the heap words of the term (`szp`), the other builds it into them (`hpp`).
/// The print form passes neither.
pub(crate) enum Bld<'a, 'b, H: HeapAlloc + ?Sized> {
    Sz(&'a mut usize),
    Hp(&'a mut TermBuilder<'b, H>),
}

impl<H: HeapAlloc + ?Sized> Bld<'_, '_, H> {
    /// `bld_uint` / `bld_unstable_uint` / `erts_bld_uword` (utils.c).
    fn uint(&mut self, value: u64) -> Term {
        match self {
            Self::Sz(szp) => {
                **szp += uint_words(value);
                Term::NIL
            }
            Self::Hp(b) => b.int_from_u64(value),
        }
    }

    /// `erts_bld_sint` (utils.c).
    fn sint(&mut self, value: i64) -> Term {
        match self {
            Self::Sz(szp) => {
                **szp += sint_words(value);
                Term::NIL
            }
            Self::Hp(b) => b.int_from_i64(value),
        }
    }

    /// `erts_bld_tuple` (utils.c).
    fn tuple(&mut self, elems: &[Term]) -> Term {
        match self {
            Self::Sz(szp) => {
                **szp += 1 + elems.len();
                Term::NIL
            }
            Self::Hp(b) => super::bld_tuple(b, elems),
        }
    }

    /// `erts_bld_cons` (utils.c).
    fn cons(&mut self, car: Term, cdr: Term) -> Term {
        match self {
            Self::Sz(szp) => {
                **szp += 2;
                Term::NIL
            }
            Self::Hp(b) => b.cons(car, cdr),
        }
    }

    /// `erts_bld_string` (utils.c).
    fn string(&mut self, text: &str) -> Term {
        match self {
            Self::Sz(szp) => {
                **szp += 2 * text.chars().count();
                Term::NIL
            }
            Self::Hp(b) => bld_char_list(b, text),
        }
    }

    /// `add_2tup(hpp, szp, lp, el1, el2)`.
    fn add_2tup(&mut self, lp: &mut Term, el1: Term, el2: Term) {
        let t = self.tuple(&[el1, el2]);
        *lp = self.cons(t, *lp);
    }

    /// `add_3tup(hpp, szp, lp, el1, el2, el3)`.
    fn add_3tup(&mut self, lp: &mut Term, el1: Term, el2: Term, el3: Term) {
        let t = self.tuple(&[el1, el2, el3]);
        *lp = self.cons(t, *lp);
    }

    /// `add_4tup(hpp, szp, lp, el1, el2, el3, el4)`.
    fn add_4tup(&mut self, lp: &mut Term, el1: Term, el2: Term, el3: Term, el4: Term) {
        let t = self.tuple(&[el1, el2, el3, el4]);
        *lp = self.cons(t, *lp);
    }

    /// `erts_bld_2tup_list(hpp, szp, n, tags, values)`.
    fn tup2_list(&mut self, tags: &[Term], values: &[Term]) -> Term {
        let mut res = Term::NIL;
        for (&tag, &value) in tags.iter().zip(values).rev() {
            self.add_2tup(&mut res, tag, value);
        }
        res
    }
}

/// The print-only form of the info functions: no term is sized or built.
type PrintOnly<'a, 'b> = Bld<'a, 'b, dyn HeapAlloc + 'b>;

fn am(name: &str) -> Term {
    crate::atom_cache::put(name)
}

fn bool_am(value: bool) -> Term {
    Term::atom(if value { atoms::TRUE } else { atoms::FALSE })
}

/// The raw `CallCounter_t` that `%b64u` prints.
fn cc_raw(cc: arinsal_alloc::alloc_util::CallCounter) -> u64 {
    erts_alc_cc_giga_val(cc) * 1_000_000_000 + erts_alc_cc_val(cc)
}

/// `erts_alc_a2ad[alloc_no]` for `ERTS_ALC_A_MIN..=ERTS_ALC_A_MAX` paired with its statistics
/// slot `alloc_no - ERTS_ALC_A_MIN` (`ERTS_ALCU_FOREACH_...`: `sys_alloc` first).
fn alloc_nos() -> impl Iterator<Item = (usize, &'static str)> {
    std::iter::once("sys_alloc")
        .chain(ALLOCATOR_NAMES.iter().copied())
        .enumerate()
}

fn reply_entries_words(entries: &[AllocEntry]) -> usize {
    let mut sz = 0;
    let mut b = Bld::<dyn HeapAlloc>::Sz(&mut sz);
    for entry in entries.iter().rev() {
        alloc_entry(&mut b, entry, Term::NIL);
    }
    sz
}

fn bld_allocator_entries<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    entries: &[AllocEntry],
) -> Term {
    let mut b = Bld::Hp(builder);
    let mut list = Term::NIL;
    for entry in entries.iter().rev() {
        list = alloc_entry(&mut b, entry, list);
    }
    list
}

/// One `{A, N, Info}` (or `{A, false}`) of `reply_alloc_info`, consed onto `tail`.
// Port of erts/emulator/beam/erl_alloc.c (reply_alloc_info), OTP-29.1.1.
fn alloc_entry<H: HeapAlloc + ?Sized>(
    b: &mut Bld<'_, '_, H>,
    entry: &AllocEntry,
    tail: Term,
) -> Term {
    let item = match entry {
        AllocEntry::Disabled(name) => b.tuple(&[am(name), bool_am(false)]),
        AllocEntry::SysAlloc(stat) => {
            let info = match stat {
                Some(stat) => {
                    let opts = sys_alloc_info_options(b, stat);
                    let mut l = Term::NIL;
                    b.add_2tup(&mut l, am("options"), opts);
                    l
                }
                None => Term::NIL,
            };
            b.tuple(&[am("sys_alloc"), Term::make_small(0), info])
        }
        AllocEntry::AllocUtil(opts) => {
            let info = match opts {
                Some(alcu) => erts_alcu_au_info_options(alcu, None, Some(b)),
                None => Term::NIL,
            };
            b.tuple(&[am("alloc_util"), Term::make_small(0), info])
        }
        AllocEntry::ErtsMmap { name, info } => {
            let details = match info {
                Some((mm, emis)) => erts_mmap_info(mm, None, Some(b), emis),
                None => Term::NIL,
            };
            b.tuple(&[am("erts_mmap"), am(name), details])
        }
        AllocEntry::Mseg {
            index,
            info,
            only_sizes,
        } => {
            let details = erts_mseg_info(info, None, *only_sizes, Some(b));
            let idx = b.uint(*index as u64);
            b.tuple(&[am("mseg_alloc"), idx, details])
        }
        AllocEntry::InstanceInfo {
            allocator,
            instance,
            info,
            fix_types,
        } => {
            let details = erts_alcu_info(info, allocator, fix_types.as_ref(), None, Some(b));
            let inst = b.uint(*instance as u64);
            b.tuple(&[am(allocator), inst, details])
        }
        AllocEntry::InstanceSizes {
            allocator,
            instance,
            info,
            fix_types,
        } => {
            let details = erts_alcu_sz_info(info, fix_types.as_ref(), None, Some(b));
            let inst = b.uint(*instance as u64);
            b.tuple(&[am(allocator), inst, details])
        }
    };
    b.cons(item, tail)
}

/// The `sys_alloc` options of `reply_alloc_info` / `erts_allocator_options`.
// Port of erts/emulator/beam/erl_alloc.c (reply_alloc_info, ERTS_ALC_A_SYSTEM), OTP-29.1.1.
pub(super) fn sys_alloc_info_options<H: HeapAlloc + ?Sized>(
    b: &mut Bld<'_, '_, H>,
    stat: &arinsal_alloc::SysAllocStat,
) -> Term {
    let mut res = Term::NIL;
    if stat.top_pad >= 0 {
        let v = b.sint(i64::from(stat.top_pad));
        b.add_2tup(&mut res, am("tp"), v);
    }
    if stat.trim_threshold >= 0 {
        let v = b.sint(i64::from(stat.trim_threshold));
        b.add_2tup(&mut res, am("tt"), v);
    }
    b.add_2tup(&mut res, am("m"), am("libc"));
    b.add_2tup(&mut res, am("e"), bool_am(true));
    res
}

/// `erts_alcu_au_info_options(print_to_p, print_to_arg, hpp, szp)`.
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_au_info_options), OTP-29.1.1.
pub(super) fn erts_alcu_au_info_options<H: HeapAlloc + ?Sized>(
    alcu: &arinsal_alloc::alloc_util::AlcUInit,
    print_to: Option<&mut (dyn Write + '_)>,
    b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    if let Some(to) = print_to {
        let _ = write!(
            to,
            "option mmc: {}\noption ycs: {}\noption sac: {}\n",
            alcu.mmc, alcu.ycs, alcu.sac
        );
    }
    let Some(b) = b else { return Term::NIL };
    let mut res = Term::NIL;
    b.add_2tup(&mut res, am("sac"), bool_am(alcu.sac));
    let ycs = b.uint(alcu.ycs as u64);
    b.add_2tup(&mut res, am("ycs"), ycs);
    let mmc = b.uint(alcu.mmc as u64);
    b.add_2tup(&mut res, am("mmc"), mmc);
    res
}

/// `erts_mmap_info_options(mm, prefix, print_to_p, print_to_arg, hpp, szp)`.
// Port of erts/emulator/sys/common/erl_mmap.c (erts_mmap_info_options), OTP-29.1.1.
pub(super) fn erts_mmap_info_options<H: HeapAlloc + ?Sized>(
    options: &arinsal_alloc::mmap::ErtsMmapInfoOptions,
    prefix: &str,
    print_to: Option<&mut (dyn Write + '_)>,
    b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    if let Some(to) = print_to {
        let _ = writeln!(to, "{prefix}scs: {}", options.scs);
        if options.supercarrier {
            let _ = writeln!(to, "{prefix}sco: {}", options.sco);
            let _ = writeln!(to, "{prefix}scrpm: {}", options.scrpm);
            let _ = writeln!(to, "{prefix}scrfsd: {}", options.scrfsd);
        }
    }
    let Some(b) = b else { return Term::NIL };
    let mut res = Term::NIL;
    if options.supercarrier {
        let v = b.uint(options.scrfsd as u64);
        b.add_2tup(&mut res, am("scrfsd"), v);
        b.add_2tup(&mut res, am("scrpm"), bool_am(options.scrpm));
        b.add_2tup(&mut res, am("sco"), bool_am(options.sco));
    }
    let v = b.uint(options.scs as u64);
    b.add_2tup(&mut res, am("scs"), v);
    res
}

/// `erts_mmap_info(mm, print_to_p, print_to_arg, hpp, szp, emis)`; `emis` is read under
/// `mm->mtx` by the caller (`erts_mmap_info` with `hpp == NULL`).
// Port of erts/emulator/sys/common/erl_mmap.c (erts_mmap_info), OTP-29.1.1.
fn erts_mmap_info<H: HeapAlloc + ?Sized>(
    mm: &'static arinsal_alloc::mmap::ErtsMemMapper,
    mut print_to: Option<&mut (dyn Write + '_)>,
    mut b: Option<&mut Bld<'_, '_, H>>,
    emis: &arinsal_alloc::mmap::ErtsMmapInfoStruct,
) -> Term {
    const SIZE_TAGS: [&str; 6] = [
        "total",
        "total_sa",
        "total_sua",
        "used",
        "used_sa",
        "used_sua",
    ];
    const SEG_TAGS: [&str; 6] = [
        "used",
        "max",
        "allocated",
        "reserved",
        "used_sa",
        "used_sua",
    ];
    let supercarrier = arinsal_alloc::mmap::erts_mmap_supercarrier(mm);
    let no_os_mmap = arinsal_alloc::mmap::erts_mmap_no_os_mmap(mm);
    let mut list = [Term::NIL; 3];
    let mut list_tags = [Term::NIL; 3];
    let mut lix = 0;
    list[lix] = erts_mmap_info_options(
        &arinsal_alloc::mmap::erts_mmap_info_options(mm),
        "option ",
        print_to.as_deref_mut(),
        b.as_deref_mut(),
    );
    lix += 1;

    if let Some(to) = print_to {
        if supercarrier {
            let prefix = "supercarrier ";
            let s = &emis.sizes;
            let g = &emis.segs;
            let _ = writeln!(to, "{prefix}total size: {}", s[0]);
            let _ = writeln!(to, "{prefix}total sa size: {}", s[1]);
            let _ = writeln!(to, "{prefix}total sua size: {}", s[2]);
            let _ = writeln!(to, "{prefix}used size: {}", s[3]);
            let _ = writeln!(to, "{prefix}used sa size: {}", s[4]);
            let _ = writeln!(to, "{prefix}used sua size: {}", s[5]);
            let _ = writeln!(to, "{prefix}used free segs: {}", g[0]);
            let _ = writeln!(to, "{prefix}max free segs: {}", g[1]);
            let _ = writeln!(to, "{prefix}allocated free segs: {}", g[2]);
            let _ = writeln!(to, "{prefix}reserved free segs: {}", g[3]);
            let _ = writeln!(to, "{prefix}sa free segs: {}", g[4]);
            let _ = writeln!(to, "{prefix}sua free segs: {}", g[5]);
        }
        if !no_os_mmap {
            let _ = writeln!(to, "os mmap size used: {}", emis.os_used);
        }
    }

    // `if (hpp || szp) { init_atoms(); ... }`: the print form never puts an atom, so a crash dump
    // taken with the atom table write lock held does not wait for that lock.
    let Some(b) = b else { return Term::NIL };
    list_tags[0] = am("options");
    let group_tags = [am("sizes"), am("free_segs")];
    if supercarrier {
        let mut group = [Term::NIL; 2];
        let mut values = [Term::NIL; 6];
        for (v, &x) in values.iter_mut().zip(&emis.sizes) {
            *v = b.uint(x as u64);
        }
        group[0] = b.tup2_list(&SIZE_TAGS.map(am), &values);
        for (v, &x) in values.iter_mut().zip(&emis.segs) {
            *v = b.uint(x as u64);
        }
        group[1] = b.tup2_list(&SEG_TAGS.map(am), &values);
        list[lix] = b.tup2_list(&group_tags, &group);
        list_tags[lix] = am("supercarrier");
        lix += 1;
    }
    if !no_os_mmap {
        let used = b.uint(emis.os_used as u64);
        let group0 = b.tup2_list(&[am("used")], &[used]);
        list[lix] = b.tup2_list(&group_tags[..1], &[group0]);
        list_tags[lix] = am("os");
        lix += 1;
    }
    b.tup2_list(&list_tags[..lix], &list[..lix])
}

/// `erts_mseg_info_options(ix, ...)` / erl_mseg.c `info_options(ma, prefix, ...)`.
// Port of erts/emulator/sys/common/erl_mseg.c (info_options), OTP-29.1.1.
pub(super) fn erts_mseg_info_options<H: HeapAlloc + ?Sized>(
    config: &arinsal_alloc::mseg::CacheConfig,
    prefix: &str,
    print_to: Option<&mut (dyn Write + '_)>,
    b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    if let Some(to) = print_to {
        let _ = writeln!(to, "{prefix}amcbf: {}", config.absolute_bad_fit);
        let _ = writeln!(to, "{prefix}rmcbf: {}", config.relative_bad_fit);
        let _ = writeln!(to, "{prefix}mcs: {}", config.max_cache_size);
    }
    let Some(b) = b else { return Term::NIL };
    let mut res = Term::NIL;
    let v = b.uint(config.max_cache_size as u64);
    b.add_2tup(&mut res, am("mcs"), v);
    let v = b.uint(config.relative_bad_fit as u64);
    b.add_2tup(&mut res, am("rmcbf"), v);
    let v = b.uint(config.absolute_bad_fit as u64);
    b.add_2tup(&mut res, am("amcbf"), v);
    res
}

/// `erts_mseg_info(ix, print_to_p, print_to_arg, begin_max_per, only_sz, hpp, szp)` over the
/// instance read under `ERTS_MSEG_LOCK` (`info`): `info_version`, `info_options`, then
/// `info_memkind` (`info_status`, `info_calls`).
// Port of erts/emulator/sys/common/erl_mseg.c (erts_mseg_info, info_version, info_memkind,
// info_status, info_calls), OTP-29.1.1.
fn erts_mseg_info<H: HeapAlloc + ?Sized>(
    info: &arinsal_alloc::mseg::InstanceInfo,
    mut print_to: Option<&mut (dyn Write + '_)>,
    only_sz: bool,
    mut b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    let mut values = [Term::NIL; 3];
    if !only_sz {
        // info_version
        if let Some(to) = print_to.as_deref_mut() {
            let _ = writeln!(to, "version: {}", info.version);
        }
        if let Some(b) = b.as_deref_mut() {
            values[0] = b.string(info.version);
        }
        values[1] = erts_mseg_info_options(
            &info.config,
            "option ",
            print_to.as_deref_mut(),
            b.as_deref_mut(),
        );
    }

    // info_memkind
    let mut mk_values = [Term::NIL; 3];
    if !only_sz {
        if let Some(to) = print_to.as_deref_mut() {
            let _ = writeln!(to, "memory kind: all memory");
        }
        if let Some(b) = b.as_deref_mut() {
            mk_values[0] = b.string("all memory");
        }
    }
    // info_status
    let st = &info.status;
    if let Some(to) = print_to.as_deref_mut() {
        if !only_sz {
            let _ = writeln!(to, "cached_segments: {}", st.cached_segments);
            let _ = writeln!(to, "cache_hits: {}", st.cache_hits);
            let _ = writeln!(
                to,
                "segments: {} {} {}",
                st.segments_current, st.segments_max, st.segments_max_ever
            );
            let _ = writeln!(to, "segments_watermark: {}", st.segments_watermark);
        }
        let _ = writeln!(
            to,
            "segments_size: {} {} {}",
            st.size_current, st.size_max, st.size_max_ever
        );
    }
    let mut status = Term::NIL;
    if let Some(b) = b.as_deref_mut() {
        let (c, m, e) = (
            b.uint(st.size_current as u64),
            b.uint(st.size_max as u64),
            b.uint(st.size_max_ever as u64),
        );
        b.add_4tup(&mut status, am("segments_size"), c, m, e);
        if !only_sz {
            let v = b.uint(st.segments_watermark as u64);
            b.add_2tup(&mut status, am("segments_watermark"), v);
            let (c, m, e) = (
                b.uint(st.segments_current as u64),
                b.uint(st.segments_max as u64),
                b.uint(st.segments_max_ever as u64),
            );
            b.add_4tup(&mut status, am("segments"), c, m, e);
            let v = b.uint(st.cache_hits);
            b.add_2tup(&mut status, am("cache_hits"), v);
            let v = b.uint(st.cached_segments as u64);
            b.add_2tup(&mut status, am("cached_segments"), v);
        }
    }
    if only_sz {
        return status;
    }
    // info_calls
    let calls = &info.calls;
    let entries = [
        ("alloc", calls.alloc),
        ("dealloc", calls.dealloc),
        ("realloc", calls.realloc),
        ("create", calls.create),
        ("create_resize", calls.create_resize),
        ("destroy", calls.destroy),
        ("recreate", calls.recreate),
        ("clear_cache", calls.clear_cache),
        ("check_cache", calls.check_cache),
    ];
    if let Some(to) = print_to {
        for (name, cc) in entries {
            if cc.giga == 0 {
                let _ = writeln!(to, "mseg_{name} calls: {}", cc.count);
            } else {
                let _ = writeln!(to, "mseg_{name} calls: {}{:09}", cc.giga, cc.count);
            }
        }
    }
    let Some(b) = b else { return Term::NIL };
    // erts conses check_cache first: the list reads alloc, dealloc, realloc,
    // create_resize, create, destroy, recreate, clear_cache, check_cache.
    let mut calls_term = Term::NIL;
    for name in [
        "check_cache",
        "clear_cache",
        "recreate",
        "destroy",
        "create",
        "create_resize",
        "realloc",
        "dealloc",
        "alloc",
    ] {
        let cc = entries
            .iter()
            .find(|(n, _)| *n == name)
            .expect("mseg call")
            .1;
        let (g, n) = (b.uint(u64::from(cc.giga)), b.uint(u64::from(cc.count)));
        b.add_3tup(&mut calls_term, am(&format!("mseg_{name}")), g, n);
    }
    mk_values[1] = status;
    mk_values[2] = calls_term;
    values[2] = b.tup2_list(&[am("name"), am("status"), am("calls")], &mk_values);
    b.tup2_list(&[am("version"), am("options"), am("memkind")], &values)
}

/// `info_options(allctr, print_to_p, print_to_arg, hpp, szp)` (`None` is `allctr == NULL`)
/// with the strategy's
/// `allctr->info_options` (`as`, and goodfit's `mbsd`).
// Port of erts/emulator/beam/erl_alloc_util.c (info_options), erl_goodfit_alloc.c,
// erl_bestfit_alloc.c, erl_afit_alloc.c and erl_ao_firstfit_alloc.c (info_options),
// OTP-29.1.1.
pub(super) fn info_options<H: HeapAlloc + ?Sized>(
    opts: Option<&arinsal_alloc::alloc_util::AlcuInfoOptions>,
    print_to: Option<&mut (dyn Write + '_)>,
    b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    let Some(opts) = opts else {
        // `!allctr`.
        if let Some(to) = print_to {
            let _ = writeln!(to, "option e: false");
        }
        let Some(b) = b else { return Term::NIL };
        let mut res = Term::NIL;
        b.add_2tup(&mut res, am("e"), bool_am(false));
        return res;
    };
    let mut cp_buf = [0u8; 4];
    let cp_str: &str = match opts.cp {
        Some(cp) => cp.encode_utf8(&mut cp_buf),
        None => "undefined",
    };
    if let Some(to) = print_to {
        let topt = if opts.t != 0 {
            opts.t.to_string()
        } else {
            "false".to_owned()
        };
        let _ = write!(
            to,
            "option e: true\noption t: {topt}\noption ramv: {}\noption atags: {}\n\
             option sbct: {}\noption asbcst: {}\noption rsbcst: {}\noption rsbcmt: {}\n\
             option rmbcmt: {}\noption mmbcs: {}\noption mmsbc: {}\noption mmmbc: {}\n\
             option lmbcs: {}\noption smbcs: {}\noption mbcgs: {}\noption acul: {}\n\
             option acful: {}\noption acnl: {}\noption acfml: {}\noption cp: {cp_str}\n",
            opts.ramv,
            opts.atags,
            opts.sbct,
            opts.asbcst,
            opts.rsbcst,
            opts.rsbcmt,
            opts.rmbcmt,
            opts.mmbcs,
            opts.mmsbc,
            opts.mmmbc,
            opts.lmbcs,
            opts.smbcs,
            opts.mbcgs,
            opts.acul,
            opts.acful,
            opts.acnl,
            opts.acfml,
        );
        // (*allctr->info_options)(allctr, "option ", ...).
        if let Some(mbsd) = opts.mbsd {
            let _ = writeln!(to, "option mbsd: {mbsd}");
        }
        let _ = writeln!(to, "option as: {}", opts.strategy.as_name());
    }
    let Some(b) = b else { return Term::NIL };
    let mut res = Term::NIL;
    b.add_2tup(&mut res, am("as"), am(opts.strategy.as_name()));
    if let Some(mbsd) = opts.mbsd {
        let v = b.uint(mbsd as u64);
        b.add_2tup(&mut res, am("mbsd"), v);
    }
    let cp_atom = if opts.cp.is_some() {
        am(cp_str)
    } else {
        Term::atom(atoms::UNDEFINED)
    };
    b.add_2tup(&mut res, am("cp"), cp_atom);
    for (key, value) in [
        ("acfml", opts.acfml),
        ("acnl", opts.acnl),
        ("acul", opts.acul),
        ("acful", opts.acful),
        ("mbcgs", opts.mbcgs),
        ("smbcs", opts.smbcs),
        ("lmbcs", opts.lmbcs),
        ("mmsbc", opts.mmsbc),
        ("mmmbc", opts.mmmbc),
        ("mmbcs", opts.mmbcs),
        ("rmbcmt", opts.rmbcmt),
        ("rsbcmt", opts.rsbcmt),
        ("rsbcst", opts.rsbcst),
        ("asbcst", opts.asbcst),
        ("sbct", opts.sbct),
    ] {
        let v = b.uint(value as u64);
        b.add_2tup(&mut res, am(key), v);
    }
    b.add_2tup(&mut res, am("ramv"), bool_am(opts.ramv));
    b.add_2tup(&mut res, am("atags"), bool_am(opts.atags));
    b.add_2tup(&mut res, am("t"), bool_am(opts.t != 0));
    b.add_2tup(&mut res, am("e"), bool_am(true));
    res
}

/// `erts_alcu_info(allctr, internal, begin_max_period, print_to_p, print_to_arg, hpp, szp)`
/// over the instance read under `allctr->mutex` (`info`).
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_info), OTP-29.1.1.
fn erts_alcu_info<H: HeapAlloc + ?Sized>(
    info: &AllocatorInfo,
    allocator: &str,
    fix_types: Option<&FixTypesSnapshot>,
    mut print_to: Option<&mut (dyn Write + '_)>,
    mut b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    let (strategy_version, util_version) = info.version;
    if let Some(to) = print_to.as_deref_mut() {
        let _ = writeln!(to, "versions: {strategy_version} {util_version}");
    }
    let sett = info_options(
        Some(&info.options),
        print_to.as_deref_mut(),
        b.as_deref_mut(),
    );
    let fix = fix_types.map(|fix| sz_info_fix(fix, print_to.as_deref_mut(), b.as_deref_mut()));
    let mbcs = info_carriers(
        &info.mbcs,
        "mbcs ",
        print_to.as_deref_mut(),
        b.as_deref_mut(),
    );
    let mbcs_pool = info.mbcs_pool.as_ref().map(|pool| {
        info_cpool(
            pool,
            false,
            "mbcs_pool ",
            print_to.as_deref_mut(),
            b.as_deref_mut(),
        )
    });
    let sbcs = info_carriers(
        &info.sbcs,
        "sbcs ",
        print_to.as_deref_mut(),
        b.as_deref_mut(),
    );
    let calls = info_calls(allocator, &info.calls, print_to, b.as_deref_mut());
    let Some(b) = b else { return Term::NIL };
    let mut res = Term::NIL;
    b.add_2tup(&mut res, am("calls"), calls);
    b.add_2tup(&mut res, am("sbcs"), sbcs);
    if let Some(pool) = mbcs_pool {
        b.add_2tup(&mut res, am("mbcs_pool"), pool);
    }
    b.add_2tup(&mut res, am("mbcs"), mbcs);
    if let (Some(fix), Some(snapshot)) = (fix, fix_types) {
        add_fix_types(b, snapshot, &mut res, fix);
    }
    b.add_2tup(&mut res, am("options"), sett);
    let (s1, s2) = (b.string(strategy_version), b.string(util_version));
    b.add_3tup(&mut res, am("versions"), s1, s2);
    res
}

/// `erts_alcu_sz_info(allctr, internal, begin_max_period, print_to_p, print_to_arg, hpp,
/// szp)` over the instance read under `allctr->mutex` (`info`).
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_sz_info), OTP-29.1.1.
fn erts_alcu_sz_info<H: HeapAlloc + ?Sized>(
    info: &AllocatorInfo,
    fix_types: Option<&FixTypesSnapshot>,
    mut print_to: Option<&mut (dyn Write + '_)>,
    mut b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    let fix = fix_types.map(|fix| sz_info_fix(fix, print_to.as_deref_mut(), b.as_deref_mut()));
    let mbcs = sz_info_carriers(
        &info.mbcs,
        "mbcs ",
        print_to.as_deref_mut(),
        b.as_deref_mut(),
    );
    let mbcs_pool = info.mbcs_pool.as_ref().map(|pool| {
        info_cpool(
            pool,
            true,
            "mbcs_pool ",
            print_to.as_deref_mut(),
            b.as_deref_mut(),
        )
    });
    let sbcs = sz_info_carriers(&info.sbcs, "sbcs ", print_to, b.as_deref_mut());
    let Some(b) = b else { return Term::NIL };
    let mut res = Term::NIL;
    b.add_2tup(&mut res, am("sbcs"), sbcs);
    if let Some(pool) = mbcs_pool {
        b.add_2tup(&mut res, am("mbcs_pool"), pool);
    }
    b.add_2tup(&mut res, am("mbcs"), mbcs);
    if let (Some(fix), Some(snapshot)) = (fix, fix_types) {
        add_fix_types(b, snapshot, &mut res, fix);
    }
    res
}

/// `add_fix_types(allctr, internal, hpp, szp, lp, fix)`.
// Port of erts/emulator/beam/erl_alloc_util.c (add_fix_types), OTP-29.1.1.
fn add_fix_types<H: HeapAlloc + ?Sized>(
    b: &mut Bld<'_, '_, H>,
    fix: &FixTypesSnapshot,
    lp: &mut Term,
    types: Term,
) {
    if fix.pooled {
        let mask = b.uint(u64::MAX);
        b.add_3tup(lp, am("fix_types"), mask, types);
    } else {
        b.add_2tup(lp, am("fix_types"), types);
    }
}

/// `sz_info_fix(allctr, internal, print_to_p, print_to_arg, hpp, szp)`.
// Port of erts/emulator/beam/erl_alloc_util.c (sz_info_fix), OTP-29.1.1.
fn sz_info_fix<H: HeapAlloc + ?Sized>(
    fix: &FixTypesSnapshot,
    mut print_to: Option<&mut (dyn Write + '_)>,
    mut b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    let label = if fix.pooled {
        "fix type internal"
    } else {
        "fix type"
    };
    let mut res = Term::NIL;
    for &(name, alloced, used) in fix.entries.iter().rev() {
        if let Some(to) = print_to.as_deref_mut() {
            let _ = writeln!(to, "{label}: {name} {alloced} {used}");
        }
        if let Some(b) = b.as_deref_mut() {
            let (a, u) = (b.uint(alloced as u64), b.uint(used as u64));
            b.add_3tup(&mut res, am(name), a, u);
        }
    }
    res
}

/// `info_carriers(allctr, cs, prefix, print_to_p, print_to_arg, hpp, szp)`.
// Port of erts/emulator/beam/erl_alloc_util.c (info_carriers), OTP-29.1.1.
fn info_carriers<H: HeapAlloc + ?Sized>(
    cs: &AllocatorClassInfo,
    prefix: &str,
    print_to: Option<&mut (dyn Write + '_)>,
    b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    if let Some(to) = print_to {
        for (ix, name) in alloc_nos() {
            let bs = &cs.blocks[ix];
            let _ = writeln!(
                to,
                "{prefix}blocks[{name}] count: {} {} {}",
                bs.curr.no, bs.max.no, bs.max_ever.no
            );
            let _ = writeln!(
                to,
                "{prefix}blocks[{name}] size: {} {} {}",
                bs.curr.size, bs.max.size, bs.max_ever.size
            );
        }
        let _ = writeln!(
            to,
            "{prefix}carriers: {} {} {}",
            cs.carriers, cs.carriers_max, cs.carriers_max_ever
        );
        let _ = writeln!(to, "{prefix}mseg carriers: {}", cs.mseg_alloc_carriers);
        let _ = writeln!(to, "{prefix}sys_alloc carriers: {}", cs.sys_alloc_carriers);
        let _ = writeln!(
            to,
            "{prefix}carriers size: {} {} {}",
            cs.carriers_size, cs.carriers_size_max, cs.carriers_size_max_ever
        );
        let _ = writeln!(
            to,
            "{prefix}mseg carriers size: {}",
            cs.mseg_alloc_carriers_size
        );
        let _ = writeln!(
            to,
            "{prefix}sys_alloc carriers size: {}",
            cs.sys_alloc_carriers_size
        );
    }
    let Some(b) = b else { return Term::NIL };
    let mut res = Term::NIL;
    let v = b.uint(cs.sys_alloc_carriers_size as u64);
    b.add_2tup(&mut res, am("sys_alloc_carriers_size"), v);
    let v = b.uint(cs.mseg_alloc_carriers_size as u64);
    b.add_2tup(&mut res, am("mseg_alloc_carriers_size"), v);
    let (c, m, e) = (
        b.uint(cs.carriers_size as u64),
        b.uint(cs.carriers_size_max as u64),
        b.uint(cs.carriers_size_max_ever as u64),
    );
    b.add_4tup(&mut res, am("carriers_size"), c, m, e);
    let v = b.uint(cs.sys_alloc_carriers as u64);
    b.add_2tup(&mut res, am("sys_alloc_carriers"), v);
    let v = b.uint(cs.mseg_alloc_carriers as u64);
    b.add_2tup(&mut res, am("mseg_alloc_carriers"), v);
    let (c, m, e) = (
        b.uint(cs.carriers as u64),
        b.uint(cs.carriers_max as u64),
        b.uint(cs.carriers_max_ever as u64),
    );
    b.add_4tup(&mut res, am("carriers"), c, m, e);
    let mut blocks = Term::NIL;
    for (ix, name) in alloc_nos() {
        let bs = &cs.blocks[ix];
        if bs.max_ever.no == 0 {
            continue;
        }
        let mut info = Term::NIL;
        let (c, m, e) = (
            b.uint(bs.curr.size as u64),
            b.uint(bs.max.size as u64),
            b.uint(bs.max_ever.size as u64),
        );
        b.add_4tup(&mut info, am("size"), c, m, e);
        let (c, m, e) = (
            b.uint(bs.curr.no as u64),
            b.uint(bs.max.no as u64),
            b.uint(bs.max_ever.no as u64),
        );
        b.add_4tup(&mut info, am("count"), c, m, e);
        b.add_2tup(&mut blocks, am(name), info);
    }
    b.add_2tup(&mut res, am("blocks"), blocks);
    res
}

/// `sz_info_carriers(allctr, cs, prefix, print_to_p, print_to_arg, hpp, szp)`.
// Port of erts/emulator/beam/erl_alloc_util.c (sz_info_carriers), OTP-29.1.1.
fn sz_info_carriers<H: HeapAlloc + ?Sized>(
    cs: &AllocatorClassInfo,
    prefix: &str,
    print_to: Option<&mut (dyn Write + '_)>,
    b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    if let Some(to) = print_to {
        for (ix, name) in alloc_nos() {
            let bs = &cs.blocks[ix];
            let _ = writeln!(
                to,
                "{prefix}blocks[{name}] size: {} {} {}",
                bs.curr.size, bs.max.size, bs.max_ever.size
            );
        }
        let _ = writeln!(
            to,
            "{prefix}carriers size: {} {} {}",
            cs.carriers_size, cs.carriers_size_max, cs.carriers_size_max_ever
        );
    }
    let Some(b) = b else { return Term::NIL };
    let mut res = Term::NIL;
    let (c, m, e) = (
        b.uint(cs.carriers_size as u64),
        b.uint(cs.carriers_size_max as u64),
        b.uint(cs.carriers_size_max_ever as u64),
    );
    b.add_4tup(&mut res, am("carriers_size"), c, m, e);
    let mut blocks = Term::NIL;
    for (ix, name) in alloc_nos() {
        let bs = &cs.blocks[ix];
        if bs.curr.size == 0 && bs.max.size == 0 && bs.max_ever.size == 0 {
            continue;
        }
        let mut info = Term::NIL;
        let (c, m, e) = (
            b.uint(bs.curr.size as u64),
            b.uint(bs.max.size as u64),
            b.uint(bs.max_ever.size as u64),
        );
        b.add_4tup(&mut info, am("size"), c, m, e);
        b.add_2tup(&mut blocks, am(name), info);
    }
    b.add_2tup(&mut res, am("blocks"), blocks);
    res
}

/// `info_calls(allctr, print_to_p, print_to_arg, hpp, szp)`.
// Port of erts/emulator/beam/erl_alloc_util.c (info_calls), OTP-29.1.1.
fn info_calls<H: HeapAlloc + ?Sized>(
    allocator: &str,
    calls: &AllocatorCallCounts,
    print_to: Option<&mut (dyn Write + '_)>,
    b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    // allctr->name_prefix: the allocator name without its `alloc` suffix.
    let prefix = allocator
        .strip_suffix("alloc")
        .expect("alloc_util allocator name ends in alloc");
    if let Some(to) = print_to {
        let _ = writeln!(to, "{prefix}alloc calls: {}", cc_raw(calls.alloc));
        let _ = writeln!(to, "{prefix}free calls: {}", cc_raw(calls.free));
        let _ = writeln!(to, "{prefix}realloc calls: {}", cc_raw(calls.realloc));
        let _ = writeln!(to, "mseg_alloc calls: {}", cc_raw(calls.mseg_alloc));
        let _ = writeln!(to, "mseg_dealloc calls: {}", cc_raw(calls.mseg_dealloc));
        let _ = writeln!(to, "mseg_realloc calls: {}", cc_raw(calls.mseg_realloc));
        let _ = writeln!(to, "sys_alloc calls: {}", cc_raw(calls.sys_alloc));
        let _ = writeln!(to, "sys_free calls: {}", cc_raw(calls.sys_free));
        let _ = writeln!(to, "sys_realloc calls: {}", cc_raw(calls.sys_realloc));
    }
    let Some(b) = b else { return Term::NIL };
    let mut res = Term::NIL;
    for (name, cc) in [
        ("sys_realloc".to_owned(), calls.sys_realloc),
        ("sys_free".to_owned(), calls.sys_free),
        ("sys_alloc".to_owned(), calls.sys_alloc),
        ("mseg_realloc".to_owned(), calls.mseg_realloc),
        ("mseg_dealloc".to_owned(), calls.mseg_dealloc),
        ("mseg_alloc".to_owned(), calls.mseg_alloc),
        (format!("{prefix}realloc"), calls.realloc),
        (format!("{prefix}free"), calls.free),
        (format!("{prefix}alloc"), calls.alloc),
    ] {
        let (g, n) = (
            b.uint(erts_alc_cc_giga_val(cc)),
            b.uint(erts_alc_cc_val(cc)),
        );
        b.add_3tup(&mut res, am(&name), g, n);
    }
    res
}

/// `info_cpool(allctr, sz_only, prefix, print_to_p, print_to_arg, hpp, szp)`.
// Port of erts/emulator/beam/erl_alloc_util.c (info_cpool), OTP-29.1.1.
fn info_cpool<H: HeapAlloc + ?Sized>(
    pool: &CarrierPoolStats,
    sz_only: bool,
    prefix: &str,
    print_to: Option<&mut (dyn Write + '_)>,
    b: Option<&mut Bld<'_, '_, H>>,
) -> Term {
    if let Some(to) = print_to {
        for (ix, name) in alloc_nos() {
            if !sz_only {
                let _ = writeln!(to, "{prefix}blocks[{name}] count: {}", pool.blocks[ix]);
            }
            let _ = writeln!(to, "{prefix}blocks[{name}] size: {}", pool.blocks_size[ix]);
        }
        if !sz_only {
            let _ = writeln!(to, "{prefix}carriers: {}", pool.carriers);
        }
        let _ = writeln!(to, "{prefix}carriers size: {}", pool.carriers_size);
    }
    let Some(b) = b else { return Term::NIL };
    let mut res = Term::NIL;
    if !sz_only {
        for (name, cc) in [
            ("fail_pooled", pool.fail_pooled),
            ("fail_shared", pool.fail_shared),
            ("fail_pend_dealloc", pool.fail_pend_dealloc),
            ("fail", pool.fail),
            ("fetch", pool.fetch),
            ("skip_size", pool.skip_size),
            ("skip_busy", pool.skip_busy),
            ("skip_not_pooled", pool.skip_not_pooled),
            ("skip_homecoming", pool.skip_homecoming),
            ("skip_race", pool.skip_race),
            ("entrance_removed", pool.entrance_removed),
        ] {
            let (g, n) = (
                b.uint(erts_alc_cc_giga_val(cc)),
                b.uint(erts_alc_cc_val(cc)),
            );
            b.add_3tup(&mut res, am(name), g, n);
        }
    }
    let v = b.uint(pool.carriers_size as u64);
    b.add_2tup(&mut res, am("carriers_size"), v);
    if !sz_only {
        let v = b.uint(pool.carriers as u64);
        b.add_2tup(&mut res, am("carriers"), v);
    }
    let mut blocks = Term::NIL;
    for (ix, name) in alloc_nos() {
        let (nob, bsz) = (pool.blocks[ix], pool.blocks_size[ix]);
        if bsz == 0 && (nob == 0 || sz_only) {
            continue;
        }
        let mut info = Term::NIL;
        let v = b.uint(bsz as u64);
        b.add_2tup(&mut info, am("size"), v);
        if !sz_only {
            let v = b.uint(nob as u64);
            b.add_2tup(&mut info, am("count"), v);
        }
        b.add_2tup(&mut blocks, am(name), info);
    }
    b.add_2tup(&mut res, am("blocks"), blocks);
    res
}

/// `erts_allocator_info(to, arg)`: the `=allocator:*` blocks of the crash dump, every
/// alloc_util instance through `erts_alcu_info`'s print form, then the `mseg_alloc` instances,
/// the memory mappers, `alloc_util` and `instr`.
// Port of erts/emulator/beam/erl_alloc.c (erts_allocator_info), OTP-29.1.1.
pub(crate) fn erts_allocator_info(to: &mut dyn Write) {
    debug_assert!(
        arinsal_thr_progress::erts_thr_progress_is_blocking()
            || crate::erl_crash_dump::erts_is_crash_dumping()
    );
    let mut no_b: Option<&mut PrintOnly<'_, '_>> = None;
    for name in std::iter::once("sys_alloc").chain(ALLOCATOR_NAMES) {
        let ai = arinsal_alloc::typed::allocator_info_entry(name).expect("allocator number");
        if ai.thr_spec == 0 {
            let _ = writeln!(to, "=allocator:{name}");
            let info = (ai.enabled && ai.alloc_util)
                .then(|| arinsal_alloc::typed::allocator_info(name, 0, false))
                .flatten();
            print_allocator(to, name, &ai, info);
            continue;
        }
        for ix in 0..ai.thr_spec {
            // `if (!erts_allctr_thr_spec[a].allctr[ai]) continue;`
            let Some(info) = arinsal_alloc::typed::allocator_info(name, ix, false) else {
                continue;
            };
            let _ = writeln!(to, "=allocator:{name}[{ix}]");
            print_allocator(to, name, &ai, Some(info));
        }
    }

    // HAVE_ERTS_MSEG
    for i in 0..=crate::erl_process::erts_no_schedulers() {
        let _ = writeln!(to, "=allocator:mseg_alloc[{i}]");
        let info = arinsal_alloc::mseg::erts_mseg_info(i, false);
        erts_mseg_info(&info, Some(&mut *to), false, no_b.as_deref_mut());
    }
    for (name, mm) in [
        ("default_mmap", &arinsal_alloc::mmap::ERTS_DFLT_MMAPPER),
        ("literal_mmap", &arinsal_alloc::mmap::ERTS_LITERAL_MMAPPER),
    ] {
        let _ = writeln!(to, "=allocator:erts_mmap.{name}");
        let mut emis = arinsal_alloc::mmap::ErtsMmapInfoStruct::default();
        arinsal_alloc::mmap::erts_mmap_info(mm, &mut emis);
        erts_mmap_info(mm, Some(&mut *to), no_b.as_deref_mut(), &emis);
    }

    let _ = writeln!(to, "=allocator:alloc_util");
    erts_alcu_au_info_options(
        &arinsal_alloc::alloc_util::erts_alcu_au_info_options(),
        Some(&mut *to),
        no_b,
    );
    let _ = writeln!(to, "=allocator:instr");
}

/// The body of one `=allocator:` block of `erts_allocator_info`.
// Port of erts/emulator/beam/erl_alloc.c (erts_allocator_info), OTP-29.1.1.
fn print_allocator(
    to: &mut dyn Write,
    name: &str,
    ai: &arinsal_alloc::raw::ErtsAllocatorInfo,
    info: Option<AllocatorInfo>,
) {
    if !ai.enabled {
        let _ = writeln!(to, "option e: false");
        return;
    }
    match info {
        Some(info) => {
            // erts_alcu_info(as, 0, 0, &to, arg, NULL, NULL): `internal` is 0, so a pooled
            // fix_alloc prints no fix types.
            let fix_types = (name == "fix_alloc" && info.mbcs_pool.is_none())
                .then(|| snapshot_fix_types(info.instance, false));
            erts_alcu_info::<dyn HeapAlloc>(&info, name, fix_types.as_ref(), Some(to), None);
        }
        None => {
            // ERTS_ALC_A_SYSTEM.
            let sas = arinsal_alloc::sys_alloc_stat();
            let _ = writeln!(to, "option e: true");
            let _ = writeln!(to, "option m: libc");
            if sas.trim_threshold >= 0 {
                let _ = writeln!(to, "option tt: {}", sas.trim_threshold);
            }
            if sas.top_pad >= 0 {
                let _ = writeln!(to, "option tp: {}", sas.top_pad);
            }
        }
    }
}

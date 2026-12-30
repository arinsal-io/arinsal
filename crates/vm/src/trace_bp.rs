//! Function call trace breakpoints and call counters.
//!
//! Port of per-function breakpoint and debugger state from erts/emulator/beam/beam_bp.c,
//! beam_debug.c, and erl_debugger.c, OTP-29.1.1.

use crate::Pid;
use crate::code_ix::{CodeChange, erts_change_running_code};
use crate::db::match_spec::MatchProgram;
use crate::trace::ErtsTraceSession;
use crate::trace::raw::SessionPointer;
use arinsal_beamasm::common::beam_asm_h::ERTS_ASM_BP_FLAG_BP;
use arinsal_term::{Atom, ErtsCodeMfa, Term};
use arinsal_thr_progress::erts_cache_aligned;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicUsize, Ordering};

mod raw;
pub(crate) use raw::GenericBp;
use raw::{BpTimemTrace, TimemHash, TimemTrace, bp_calltrace_alloc, bp_calltrace_unref};

// Port of erts/emulator/beam/beam_bp.c:55-66 (ERTS_BPF_*), OTP-29.1.1.
pub(crate) const BPF_LOCAL_TRACE: u32 = 0x01;
pub(crate) const BPF_META_TRACE: u32 = 0x02;
const BPF_COUNT: u32 = 0x04;
pub(crate) const BPF_COUNT_ACTIVE: u32 = 0x08;
pub(crate) const BPF_DEBUG: u32 = 0x10;
pub(crate) const BPF_TIME_TRACE: u32 = 0x20;
pub(crate) const BPF_TIME_TRACE_ACTIVE: u32 = 0x40;
pub(crate) const BPF_GLOBAL_TRACE: u32 = 0x80;
pub(crate) const BPF_MEM_TRACE: u32 = 0x100;
pub(crate) const BPF_MEM_TRACE_ACTIVE: u32 = 0x200;
const BPF_ALL: u32 = 0x3FF;

/// Port of erts/emulator/beam/beam_bp.h:104-109 (enum erts_break_op), OTP-29.1.1.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BreakOp {
    Nop,
    Set,
    Restart,
    Pause,
}

/// Port of erts/emulator/beam/erl_bif_trace.c (struct trace_pattern_flags), OTP-29.1.1.
#[derive(Clone, Copy, Default)]
pub(crate) struct TracePatternFlags {
    /// Any of the flags below: a code breakpoint rather than export (global) tracing.
    pub(crate) breakpoint: bool,
    pub(crate) local: bool,
    pub(crate) meta: bool,
    pub(crate) call_count: bool,
    pub(crate) call_time: bool,
    pub(crate) call_memory: bool,
}

impl TracePatternFlags {
    /// `erts_trace_pattern_flags_off`.
    pub(crate) const fn off() -> Self {
        Self {
            breakpoint: false,
            local: false,
            meta: false,
            call_count: false,
            call_time: false,
            call_memory: false,
        }
    }
}

/// A function matched by a trace pattern (erts BpFunction).
#[derive(Clone)]
pub(crate) struct BpFunction {
    /// Function code info or the info in its export entry.
    code_info: usize,
    /// Current module entry. A native export can have no module entry.
    module: Option<&'static crate::module::Module>,
}

impl BpFunction {
    /// `&fs[i].mod->curr` of a matched local function.
    // Port of erts/emulator/beam/beam_bp.c:2087 (set_break), OTP-29.1.1.
    fn local_instance(&self) -> &'static crate::module::ModuleInstance {
        self.module
            .expect("matched local function has a module")
            .curr_instance()
    }
}

/// `prev_mi` of the per-module loops of beam_bp.c: the one module whose code is unsealed,
/// sealed before the next module is unsealed and once the loop is done.
#[derive(Default)]
struct PrevMi(Option<&'static crate::module::ModuleInstance>);

impl PrevMi {
    /// `if (prev_mi != mi) { if (prev_mi) erts_seal_module(prev_mi); erts_unseal_module(mi); }`.
    fn unseal(&mut self, mi: &'static crate::module::ModuleInstance) {
        if self.0.is_some_and(|prev| std::ptr::eq(prev, mi)) {
            return;
        }
        if let Some(prev) = self.0 {
            prev.erts_seal_module();
        }
        mi.erts_unseal_module();
        self.0 = Some(mi);
    }

    /// `if (prev_mi != NULL) erts_seal_module(prev_mi)`.
    fn seal(self) {
        if let Some(prev) = self.0 {
            prev.erts_seal_module();
        }
    }
}

fn mfa_matches(template: &ErtsCodeMfa, specified: usize, mfa: &ErtsCodeMfa) -> bool {
    (specified < 1 || template.module == mfa.module)
        && (specified < 2 || template.function == mfa.function)
        && (specified < 3 || template.arity == mfa.arity)
}

/// Parse a breakpoint MFA whose wildcard components form a suffix.
// Port of erts/emulator/beam/erl_bif_trace.c:476-490 (trace_pattern), OTP-29.1.1.
pub(crate) fn get_bp_mfa(spec: Term) -> Option<(ErtsCodeMfa, usize)> {
    let (3, fields @ [module, function, arity]) = crate::natives::raw::tuple_prefix::<3>(spec)?
    else {
        return None;
    };
    let wildcard = Term::atom(arinsal_term::atoms::UNDERSCORE);
    module.as_atom()?;
    function.as_atom()?;
    let specified = fields.iter().take_while(|&&term| term != wildcard).count();
    if fields[specified..].iter().any(|&term| term != wildcard) {
        return None;
    }
    let arity = if specified == 3 {
        arity.as_small()? as usize
    } else {
        0
    };
    Some((
        ErtsCodeMfa {
            module,
            function,
            arity,
        },
        specified,
    ))
}

/// Match current functions by MFA in the module code headers.
// Port of erts/emulator/beam/beam_bp.c:183 (erts_bp_match_functions), OTP-29.1.1.
pub(crate) fn erts_bp_match_functions(
    mfa: &ErtsCodeMfa,
    specified: usize,
    ignore_bifs: bool,
) -> Vec<BpFunction> {
    let ix = crate::code_ix::erts_active_code_ix();
    let modules = crate::module::modules(ix)
        .filter_map(|module| Some((module, code_infos(module.curr()?))))
        .collect::<Vec<_>>();
    let mut matching = Vec::with_capacity(modules.iter().map(|(_, infos)| infos.len()).sum());
    for (module, infos) in modules {
        if specified > 0 && Term::atom(module.module) != mfa.module {
            continue;
        }
        for &code_info in infos {
            let current = &crate::natives::raw::code_info(code_info).mfa;
            if !mfa_matches(mfa, specified, current)
                || (ignore_bifs
                    && crate::export::find_export_entry(current, ix)
                        .is_some_and(|export| export.bif_number() >= 0))
            {
                continue;
            }
            matching.push(BpFunction {
                code_info,
                module: Some(module),
            });
        }
    }
    matching
}

/// Match callable entries by MFA in the active export table.
// Port of erts/emulator/beam/beam_bp.c:262 (erts_bp_match_export), OTP-29.1.1.
pub(crate) fn erts_bp_match_export(mfa: &ErtsCodeMfa, specified: usize) -> Vec<BpFunction> {
    let ix = crate::code_ix::erts_active_code_ix();
    let exports = crate::export::table().objects(ix);
    let mut matching = Vec::with_capacity(exports.size_hint().0);
    for export in exports {
        if !mfa_matches(mfa, specified, &export.info.mfa) {
            continue;
        }
        if crate::export::is_export_trampoline_active(export, ix)
            && !crate::export::has_export_breakpoint(export)
        {
            continue;
        }
        matching.push(BpFunction {
            code_info: std::ptr::from_ref(&export.info) as usize,
            module: crate::module::erts_get_module(&export.module(), ix),
        });
    }
    matching
}

fn code_infos(instance: &crate::module::ModuleInstance) -> &[usize] {
    let functions = crate::code_ix::raw::code_header_functions(instance.code_hdr());
    &functions[..functions.len() - 1]
}

/// Find the local code info of an exact MFA in the current module.
// Port of erts/emulator/beam/beam_bp.c:1885 (erts_find_local_func), OTP-29.1.1.
pub(crate) fn erts_find_local_func(mfa: &ErtsCodeMfa) -> Option<usize> {
    let module = mfa.module.as_atom()?;
    let module = crate::module::erts_get_module(&module, crate::code_ix::erts_active_code_ix())?;
    code_infos(module.curr()?).iter().copied().find(|&ci| {
        let current = &crate::natives::raw::code_info(ci).mfa;
        current.function == mfa.function && current.arity == mfa.arity
    })
}

/// The mutable tracer held by one function's meta breakpoint data.
// Port of erts/emulator/beam/beam_bp.h (BpMetaTracer), OTP-29.1.1.
#[repr(C)]
pub(crate) struct BpMetaTracer {
    tracer: crate::trace::AtomicErtsTracer,
    refc: AtomicIsize,
}

impl BpMetaTracer {
    /// The tracer word, valid until this thread's next thread progress.
    pub(crate) fn tracer(&self) -> arinsal_term::Term {
        self.tracer.load()
    }

    /// The tracer module asked to remove the tracer `old` (`am_remove`), or it is gone.
    pub(crate) fn clear(&self, old: arinsal_term::Term) {
        self.tracer.clear(old);
    }
}

// Port of erts/emulator/beam/beam_bp.h (BpCount), OTP-29.1.1.
#[repr(C)]
struct BpCount {
    acount: AtomicUsize,
    refc: AtomicIsize,
}

/// `bp_pid_timem_bucket_t`; `pid` is the pid term, `NIL` in an empty bucket.
// Port of erts/emulator/beam/beam_bp.h (bp_pid_timem_bucket_t), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(C)]
struct TimemBucket {
    pid: Term,
    count: i64,
    accumulator: i64,
}

// Port of erts/emulator/beam/beam_bp.c (bp_hash_alloc), OTP-29.1.1.
fn bp_hash_alloc(n: usize) -> TimemHash {
    let empty = TimemBucket {
        pid: Term::NIL,
        count: 0,
        accumulator: 0,
    };
    TimemHash::new(n, empty)
}

impl TimemHash {
    /// `(pid >> _TAG_IMMED1_SIZE) % n`.
    #[inline(always)]
    fn hval(pid: Term, n: usize) -> usize {
        (pid.word() >> 4) as usize % n
    }

    // Port of erts/emulator/beam/beam_bp.c (bp_hash_rehash), OTP-29.1.1.
    #[cold]
    fn bp_hash_rehash(&mut self, n: usize) {
        let mut dst = bp_hash_alloc(n);
        let buckets = dst.buckets_mut();
        for bucket in self.buckets() {
            if bucket.pid != Term::NIL {
                let mut hval = Self::hval(bucket.pid, n);
                while buckets[hval].pid != Term::NIL {
                    hval = (hval + 1) % n;
                }
                buckets[hval] = *bucket;
            }
        }
        dst.set_used(self.used());
        *self = dst;
    }

    // Port of erts/emulator/beam/beam_bp.c (bp_hash_get), OTP-29.1.1.
    #[inline(always)]
    fn bp_hash_get(&mut self, pid: Term) -> Option<&mut TimemBucket> {
        let buckets = self.buckets_mut();
        let n = buckets.len();
        let mut hval = Self::hval(pid, n);
        while buckets[hval].pid != pid {
            if buckets[hval].pid == Term::NIL {
                return None;
            }
            hval = (hval + 1) % n;
        }
        Some(&mut buckets[hval])
    }

    // Port of erts/emulator/beam/beam_bp.c (bp_hash_put), OTP-29.1.1.
    fn bp_hash_put(&mut self, sitem: TimemBucket) {
        // Rehash a saturated hash.
        if self.used() as f32 / self.buckets().len() as f32 > 0.7_f32 {
            self.bp_hash_rehash(self.buckets().len() * 2);
        }
        let buckets = self.buckets_mut();
        let n = buckets.len();
        let mut hval = Self::hval(sitem.pid, n);
        while buckets[hval].pid != Term::NIL {
            hval = (hval + 1) % n;
        }
        buckets[hval] = sitem;
        self.set_used(self.used() + 1);
    }
}

// Port of erts/emulator/beam/beam_bp.c (bp_hash_accum), OTP-29.1.1.
fn bp_hash_accum(hash: &mut Option<TimemHash>, sitem: TimemBucket) {
    let hash = hash.get_or_insert_with(|| bp_hash_alloc(32));
    match hash.bp_hash_get(sitem.pid) {
        Some(item) => {
            item.count += sitem.count;
            item.accumulator += sitem.accumulator;
        }
        None => hash.bp_hash_put(sitem),
    }
}

/// The `(pid, count, accumulator)` items of a total hash, in bucket order.
// Port of erts/emulator/beam/beam_bp.c (erts_build_timem_info: the bucket walk), OTP-29.1.1.
fn timem_items(tot: Option<TimemHash>) -> TimemSnapshot {
    tot.iter()
        .flat_map(TimemHash::buckets)
        .filter(|item| item.pid != Term::NIL)
        .map(|item| {
            let pid = Pid::from_internal(item.pid);
            (pid, item.count, item.accumulator)
        })
        .collect()
}

impl TimemTrace<'_> {
    /// `bp_hash_accum(&bdt->threads[six], &sitem)`: the hash of the scheduler that holds `six`.
    #[inline(always)]
    fn accum(&self, six: &raw::BpSchedIx<'_>, sitem: TimemBucket) {
        self.with_hash(six, |hash| bp_hash_accum(hash, sitem));
    }

    /// The per-scheduler hashes collected into one. The caller is behind the thread progress
    /// barrier that ends every scheduler's accumulation, or the counters are paused.
    // Port of erts/emulator/beam/beam_bp.c (collect_timem_info and its callers), OTP-29.1.1.
    fn snapshot(&self) -> TimemSnapshot {
        let mut tot = None;
        self.for_each_item(|item| bp_hash_accum(&mut tot, item));
        timem_items(tot)
    }
}

/// Port of erts/emulator/beam/beam_bp.h:75-83 (GenericBpData), OTP-29.1.1.
#[derive(Default)]
#[repr(C)]
pub(crate) struct GenericBpData {
    pub(crate) flags: u32,
    pub(crate) local_ms: Option<MatchProgram>,
    pub(crate) meta_ms: Option<MatchProgram>,
    meta_tracer: Option<NonNull<BpMetaTracer>>,
    count: Option<NonNull<BpCount>>,
    time: Option<NonNull<BpTimemTrace>>,
    memory: Option<NonNull<BpTimemTrace>>,
}

// Port of erts/emulator/beam/beam_bp.c (erts_bp_init, erts_commit_staged_bp), OTP-29.1.1.
// Beyond erts (docs/runtime/inet-send.md): the index is bit 0, the bits above it count the
// `GenericBp`s that hang off a function or an export, so that one load answers
// `any_breakpoint`. Written with code modification permission.
erts_cache_aligned! {
    static ERTS_ACTIVE_BP_INDEX: AtomicU32 = AtomicU32::new(0);
}
const ONE_BREAKPOINT: u32 = 2;

/// Breakpoint data readers use this slot until the next code barrier.
pub(crate) fn erts_active_bp_ix() -> usize {
    (ERTS_ACTIVE_BP_INDEX.load(Ordering::Acquire) % ONE_BREAKPOINT) as usize
}

/// Whether any function or export has a breakpoint of any kind. It is set before the
/// breakpoint takes effect: trace_pattern/3 returns after a code barrier, which every
/// scheduler passes in between.
#[inline(always)]
pub(crate) fn any_breakpoint() -> bool {
    ERTS_ACTIVE_BP_INDEX.load(Ordering::Relaxed) >= ONE_BREAKPOINT
}

/// The code modification holder writes to the other slot.
pub(crate) fn erts_staging_bp_ix() -> usize {
    erts_active_bp_ix() ^ 1
}

/// The `ErtsCodeInfo` of every function in `code_hdr->functions`.
fn local_code_infos(instance: &crate::module::ModuleInstance) -> Vec<usize> {
    let version = instance;
    (0..).map_while(|index| version.function(index)).collect()
}

/// Breakpoints belong to a code instance: breakpoints set before a module was loaded,
/// upgraded or deleted never apply to the module's later code. Runs with thread progress
/// blocked, for a module whose current code has breakpoints ([`crate::module::Module::has_breakpoints`]).
// Port of erts/emulator/beam/beam_bif_load.c:470-480 and 714-720 (erts_clear_module_break of
// finish_loading and delete_module) and 2418-2426 / beam_load.c:283-296 (erts_clear_all_export_break
// of each traced export), OTP-29.1.1.
pub(crate) fn module_code_changed(modp: &'static crate::module::Module) {
    if modp.curr_instance().num_breakpoints() > 0 {
        erts_clear_module_break(modp);
        debug_assert_eq!(modp.curr_instance().num_breakpoints(), 0);
    }
    let ix = crate::code_ix::erts_active_code_ix();
    for export in crate::export::exports_of(modp.module, ix) {
        let ci = std::ptr::from_ref(&export.info) as usize;
        if raw::head(ci).is_some() {
            erts_clear_all_export_break(modp, ci);
        }
    }
}

/// Clears every breakpoint of the module's current code.
// Port of erts/emulator/beam/beam_bp.c:854-896 (erts_clear_module_break), OTP-29.1.1.
fn erts_clear_module_break(modp: &'static crate::module::Module) -> usize {
    let mi = modp.curr_instance();
    if mi.code_hdr() == 0 {
        return 0;
    }
    let functions = local_code_infos(mi);
    for &ci in &functions {
        clear_all_sessions_function_break(ci);
    }
    erts_commit_staged_bp();
    erts_change_running_code(|change| {
        mi.erts_unseal_module();
        for &ci in &functions {
            if breakpoint_unused(mi, ci) {
                mi.erts_asm_bp_unset_flag(change, ci, ERTS_ASM_BP_FLAG_BP);
            }
            raw::consolidate(ci, Some(mi), true);
            debug_assert!(raw::head(ci).is_none());
        }
        mi.erts_seal_module();
    });
    erts_free_breakpoints();
    functions.len()
}

/// Clears every breakpoint of the export whose `Export.info` is `ci`.
// Port of erts/emulator/beam/beam_bp.c:898-921 (erts_clear_all_export_break), OTP-29.1.1.
fn erts_clear_all_export_break(modp: &'static crate::module::Module, ci: usize) {
    for g in raw::chain(ci) {
        clear_function_break_session(g, BPF_ALL);
    }
    erts_commit_staged_bp();
    raw::consolidate(ci, Some(modp.curr_instance()), false);
    erts_free_breakpoints();
    debug_assert!(raw::head(ci).is_none());
}

/// The condition of `uninstall_breakpoint(ci_rw, ci_exec)`: the function calls the breakpoint and
/// no session breaks on it any more.
// Port of erts/emulator/beam/beam_bp.c:725-733 (uninstall_breakpoint), OTP-29.1.1.
fn breakpoint_unused(mi: &crate::module::ModuleInstance, ci: usize) -> bool {
    mi.erts_asm_bp_get_flags(ci) & ERTS_ASM_BP_FLAG_BP != 0 && sum_all_session_flags(ci) == 0
}

/// Port of erts/emulator/beam/beam_bp.c:2300-2308 (clear_all_sessions_function_break),
/// OTP-29.1.1.
fn clear_all_sessions_function_break(ci: usize) {
    for g in raw::chain(ci) {
        clear_function_break_session(g, BPF_ALL);
    }
}

/// Port of erts/emulator/beam/beam_bp.c:2145-2295 (set_function_break), OTP-29.1.1, for the
/// staging copy of one session's breakpoint of one function.
fn set_function_break(
    ci: usize,
    instance: Option<&crate::module::ModuleInstance>,
    session: &ErtsTraceSession,
    match_spec: Option<&MatchProgram>,
    break_flags: u32,
    count_op: BreakOp,
    tracer: Option<&crate::trace::ErtsTracer>,
) {
    let ix = erts_staging_bp_ix();
    let session = SessionPointer::from_ref(session);
    let g = match raw::staging_session(ci, session) {
        Some(g) => g,
        None => {
            if matches!(count_op, BreakOp::Restart | BreakOp::Pause) {
                // Do not insert a new breakpoint.
                return;
            }
            raw::insert_session(ci, instance, session)
        }
    };
    g.with_data_mut(ix, |bp| {
        let common = break_flags & bp.flags;
        // Only one kind of breakpoint is set per call, so the chain mirrors erts' else-if.
        if common & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE) != 0 {
            bp.local_ms = None;
        } else if common & BPF_META_TRACE != 0 {
            bp.meta_ms = None;
            raw::bp_meta_unref(bp.meta_tracer.take().unwrap());
        } else if common & BPF_COUNT != 0 {
            if count_op == BreakOp::Pause {
                bp.flags &= !BPF_COUNT_ACTIVE;
            } else {
                bp.flags |= BPF_COUNT_ACTIVE;
                bp.count().store(0, Ordering::Relaxed);
            }
            return;
        } else if common & BPF_TIME_TRACE != 0 {
            if count_op == BreakOp::Pause {
                bp.flags &= !BPF_TIME_TRACE_ACTIVE;
            } else {
                bp.flags |= BPF_TIME_TRACE_ACTIVE;
                bp_hash_reset(&mut bp.time);
            }
            return;
        } else if common & BPF_MEM_TRACE != 0 {
            if count_op == BreakOp::Pause {
                bp.flags &= !BPF_MEM_TRACE_ACTIVE;
            } else {
                bp.flags |= BPF_MEM_TRACE_ACTIVE;
                bp_hash_reset(&mut bp.memory);
            }
            return;
        }
        if break_flags & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE) != 0 {
            bp.local_ms = match_spec.cloned();
        } else if break_flags & BPF_META_TRACE != 0 {
            bp.meta_ms = match_spec.cloned();
            bp.meta_tracer = Some(raw::bp_meta_alloc(tracer));
        } else if break_flags & BPF_COUNT != 0 {
            bp.count = Some(raw::bp_count_alloc());
        } else if break_flags & BPF_TIME_TRACE != 0 {
            bp.time = Some(bp_calltrace_alloc());
        } else if break_flags & BPF_MEM_TRACE != 0 {
            bp.memory = Some(bp_calltrace_alloc());
        }
        bp.flags |= break_flags;
    });
}

/// Port of erts/emulator/beam/beam_bp.c:2310-2332 (clear_function_break), OTP-29.1.1.
fn clear_function_break(ci: usize, session: &ErtsTraceSession, break_flags: u32) {
    if let Some(g) = raw::staging_session(ci, SessionPointer::from_ref(session)) {
        clear_function_break_session(g, break_flags);
    }
}

/// Port of erts/emulator/beam/beam_bp.c:2332-2362 (clear_function_break_session), OTP-29.1.1.
fn clear_function_break_session(g: &raw::GenericBp, break_flags: u32) {
    g.with_data_mut(erts_staging_bp_ix(), |bp| {
        let common = bp.flags & break_flags;
        if common == 0 {
            return;
        }
        bp.flags &= !break_flags;
        if common & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE) != 0 {
            bp.local_ms = None;
        }
        if common & BPF_META_TRACE != 0 {
            bp.meta_ms = None;
            raw::bp_meta_unref(bp.meta_tracer.take().unwrap());
        }
        if common & BPF_COUNT != 0 {
            raw::bp_count_unref(bp.count.take().unwrap());
        }
        if common & BPF_TIME_TRACE != 0 {
            bp_calltrace_unref(bp.time.take().unwrap());
        }
        if common & BPF_MEM_TRACE != 0 {
            bp_calltrace_unref(bp.memory.take().unwrap());
        }
    });
}

// Port of erts/emulator/beam/beam_bp.c (bp_hash_reset), OTP-29.1.1.
fn bp_hash_reset(trace: &mut Option<NonNull<BpTimemTrace>>) {
    bp_calltrace_unref(trace.take().unwrap());
    *trace = Some(bp_calltrace_alloc());
}

// Port of erts/emulator/beam/beam_bp.c (consolidate_bp_data_session), OTP-29.1.1.
fn consolidate_bp_data_session(src: &GenericBpData, dst: &mut GenericBpData) {
    let flags = dst.flags;
    if flags & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE) != 0 {
        dst.local_ms = None;
    }
    if flags & BPF_META_TRACE != 0 {
        raw::bp_meta_unref(dst.meta_tracer.take().unwrap());
        dst.meta_ms = None;
    }
    if flags & BPF_COUNT != 0 {
        raw::bp_count_unref(dst.count.take().unwrap());
    }
    if flags & BPF_TIME_TRACE != 0 {
        bp_calltrace_unref(dst.time.take().unwrap());
    }
    if flags & BPF_MEM_TRACE != 0 {
        bp_calltrace_unref(dst.memory.take().unwrap());
    }

    let flags = src.flags;
    dst.flags = flags;
    if flags == 0 {
        return;
    }
    if flags & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE) != 0 {
        dst.local_ms = src.local_ms.clone();
    }
    if flags & BPF_META_TRACE != 0 {
        dst.meta_tracer = src.meta_tracer;
        raw::erts_refc_inc(&dst.meta_tracer().refc, 1);
        dst.meta_ms = src.meta_ms.clone();
    }
    if flags & BPF_COUNT != 0 {
        dst.count = src.count;
        raw::erts_refc_inc(&dst.bp_count().refc, 1);
    }
    if flags & BPF_TIME_TRACE != 0 {
        dst.time = src.time;
        raw::erts_refc_inc(dst.time().refc(), 1);
    }
    if flags & BPF_MEM_TRACE != 0 {
        dst.memory = src.memory;
        raw::erts_refc_inc(dst.memory().refc(), 1);
    }
}

/// Make the staged breakpoint data active by advancing the node's breakpoint index.
// Port of erts/emulator/beam/beam_bp.c (erts_commit_staged_bp), OTP-29.1.1.
pub(crate) fn erts_commit_staged_bp() {
    ERTS_ACTIVE_BP_INDEX.fetch_xor(1, Ordering::Release);
}

/// Copy the active data to the staging slot, unlinking disabled breakpoints.
// Port of erts/emulator/beam/beam_bp.c (erts_consolidate_all_bp_data), OTP-29.1.1.
pub(crate) fn erts_consolidate_all_bp_data(functions: &[BpFunction], exports: &[BpFunction]) {
    for ci in exports.iter().map(|m| m.code_info) {
        crate::export::clean_export_entry(crate::natives::raw::export_of_info(ci));
    }
    // erts_consolidate_local_bp_data.
    let mut prev_mi = PrevMi::default();
    for function in functions {
        let mi = function.local_instance();
        prev_mi.unseal(mi);
        raw::consolidate(function.code_info, Some(mi), true);
    }
    prev_mi.seal();
    // consolidate_export_bp_data.
    for function in exports {
        let ci = function.code_info;
        raw::consolidate(
            ci,
            function.module.map(crate::module::Module::curr_instance),
            false,
        );
        let export = crate::natives::raw::export_of_info(ci);
        export.set_bif_traced(erts_export_is_bif_traced(export));
    }
}

pub(crate) use raw::erts_free_breakpoints;

/// Clear the staging slots of the session's matched exports and local functions.
// Port of erts/emulator/beam/erl_bif_trace.c:2740 (prepare_clear_all_trace_pattern), OTP-29.1.1.
pub(crate) fn stage_clear_session(
    session: &ErtsTraceSession,
    exports: &[BpFunction],
    functions: &[BpFunction],
) {
    for ci in exports.iter().map(|m| m.code_info) {
        clear_function_break(ci, session, BPF_GLOBAL_TRACE);
    }
    for ci in functions.iter().map(|m| m.code_info) {
        clear_function_break(ci, session, BPF_ALL);
    }
}

// Port of erts/emulator/beam/beam_bp.c:321-330 (erts_export_is_bif_traced), OTP-29.1.1.
fn erts_export_is_bif_traced(export: &arinsal_term::ExportEntry) -> bool {
    if export.bif_number() < 0 {
        return false;
    }
    let ci = std::ptr::from_ref(&export.info) as usize;
    if raw::head(ci).is_some() {
        return true;
    }
    erts_find_local_func(&export.info.mfa)
        .and_then(raw::head)
        .is_some()
}

/// Changes the code of those of `functions` whose breakpoint instruction `needs_change`, with
/// their modules unsealed one after another. When there are none, no scheduler is stopped.
fn change_breakpoints(
    functions: &[BpFunction],
    needs_change: impl Fn(&crate::module::ModuleInstance, usize) -> bool,
    change_one: impl Fn(&CodeChange, &'static crate::module::ModuleInstance, usize),
) {
    let mut changed = functions
        .iter()
        .map(|function| (function.local_instance(), function.code_info))
        .filter(|&(mi, ci)| needs_change(mi, ci))
        .peekable();
    if changed.peek().is_none() {
        return;
    }
    erts_change_running_code(|change| {
        let mut prev_mi = PrevMi::default();
        for (mi, ci) in changed {
            prev_mi.unseal(mi);
            change_one(change, mi, ci);
        }
        prev_mi.seal();
    });
}

/// Install the breakpoint instruction and link the staged session for each local function.
// Port of erts/emulator/beam/beam_bp.c (erts_install_breakpoints), OTP-29.1.1.
pub(crate) fn erts_install_breakpoints(functions: &[BpFunction]) {
    change_breakpoints(
        functions,
        |mi, ci| raw::head(ci).is_some() && mi.erts_asm_bp_get_flags(ci) & ERTS_ASM_BP_FLAG_BP == 0,
        |change, mi, ci| {
            // A tier-2 region leaves the prologue first (the erts word and no flag), so the
            // trampoline dispatches on the breakpoint flag alone.
            crate::beamasm_integration::tier2::erts_tier2_unlink_unsealed(
                change,
                mi,
                ci,
                arinsal_tier2_rt::UnlinkCause::Breakpoint,
            );
            // The breakpoint is disabled in the active data and enabled in the staging data:
            // it becomes enabled when the breakpoint index is switched.
            mi.erts_asm_bp_set_flag(change, ci, ERTS_ASM_BP_FLAG_BP);
            mi.add_num_breakpoints(1);
        },
    );
    let mut prev_mi = PrevMi::default();
    for function in functions {
        if raw::head(function.code_info).is_some() {
            let mi = function.local_instance();
            prev_mi.unseal(mi);
            raw::install_additional_session(function.code_info, Some(mi));
        }
    }
    prev_mi.seal();
}

/// Remove the breakpoint instruction wherever every active session has disabled it.
// Port of erts/emulator/beam/beam_bp.c (erts_uninstall_breakpoints), OTP-29.1.1.
pub(crate) fn erts_uninstall_breakpoints(functions: &[BpFunction]) {
    change_breakpoints(functions, breakpoint_unused, |change, mi, ci| {
        mi.erts_asm_bp_unset_flag(change, ci, ERTS_ASM_BP_FLAG_BP);
    });
}

/// Activate each export trampoline and link its staged breakpoint session.
// Port of erts/emulator/beam/erl_bif_trace.c:2942 (install_exp_breakpoints), OTP-29.1.1.
pub(crate) fn install_exp_breakpoints(exports: &[BpFunction]) {
    for function in exports {
        // Beyond erts: a tier-2 region calls through the export as the baseline does, so a
        // global breakpoint unlinks no region.
        let export = crate::natives::raw::export_of_info(function.code_info);
        crate::export::install_exp_breakpoint(export);
        raw::install_additional_session(function.code_info, None);
    }
}

/// Restore the dispatch address wherever every active session disabled export tracing.
// Port of erts/emulator/beam/erl_bif_trace.c:2961 (uninstall_exp_breakpoints), OTP-29.1.1.
pub(crate) fn uninstall_exp_breakpoints(exports: &[BpFunction]) {
    for function in exports {
        crate::export::uninstall_exp_breakpoint(
            crate::natives::raw::export_of_info(function.code_info),
            sum_all_session_flags(function.code_info) != 0,
        );
    }
}

/// Stage the breakpoints of one session in the matched functions; nothing is active until
/// `commit_staged`.
#[allow(clippy::too_many_arguments)] // The arguments of erts_set_trace_pattern.
pub(crate) fn stage_trace_pattern(
    session: &ErtsTraceSession,
    functions: &[BpFunction],
    exports: &[BpFunction],
    match_spec: Option<&MatchProgram>,
    meta_match_spec: Option<&MatchProgram>,
    on: BreakOp,
    flags: TracePatternFlags,
    meta_tracer: &crate::trace::ErtsTracer,
) {
    // First the code breakpoints ("local" tracing), each in the staging slot of the matched
    // function's own chain, written through the module's unsealed code (set_break).
    let mut prev_mi = PrevMi::default();
    for function in functions {
        prev_mi.unseal(function.local_instance());
        let ci = function.code_info;
        let set = |break_flags, match_spec, count_op, tracer| {
            set_function_break(
                ci,
                Some(function.local_instance()),
                session,
                match_spec,
                break_flags,
                count_op,
                tracer,
            );
        };
        let clear = |break_flags| clear_function_break(ci, session, break_flags);
        if on != BreakOp::Nop {
            if !flags.breakpoint {
                clear(BPF_ALL);
            } else {
                if flags.local {
                    set(BPF_LOCAL_TRACE, match_spec, BreakOp::Nop, None);
                }
                if flags.meta {
                    set(
                        BPF_META_TRACE,
                        meta_match_spec,
                        BreakOp::Nop,
                        Some(meta_tracer),
                    );
                }
                if flags.call_count {
                    set(BPF_COUNT | BPF_COUNT_ACTIVE, None, on, None);
                }
                if flags.call_time {
                    set(BPF_TIME_TRACE | BPF_TIME_TRACE_ACTIVE, None, on, None);
                }
                if flags.call_memory {
                    set(BPF_MEM_TRACE | BPF_MEM_TRACE_ACTIVE, None, on, None);
                }
            }
        } else {
            if flags.local {
                clear(BPF_LOCAL_TRACE);
            }
            if flags.meta {
                clear(BPF_META_TRACE);
            }
            if flags.call_count {
                clear(BPF_COUNT | BPF_COUNT_ACTIVE);
            }
            if flags.call_time {
                clear(BPF_TIME_TRACE | BPF_TIME_TRACE_ACTIVE);
            }
            if flags.call_memory {
                clear(BPF_MEM_TRACE | BPF_MEM_TRACE_ACTIVE);
            }
        }
    }
    prev_mi.seal();
    // Then the export entries, once the code breakpoints are set and `Export.is_bif_traced`
    // can be updated.
    for function in exports {
        let ci = function.code_info;
        let export = crate::natives::raw::export_of_info(ci);
        if on != BreakOp::Nop && !flags.breakpoint {
            // Turn on global call tracing.
            if crate::export::set_export_trace_breakpoint(export)
                && let Some(module) = function.module
            {
                module.curr_instance().add_num_traced_exports(1);
            }
            set_function_break(
                ci,
                None,
                session,
                match_spec,
                BPF_GLOBAL_TRACE,
                BreakOp::Nop,
                None,
            );
        } else if on == BreakOp::Nop && flags.breakpoint {
            // Turning off breakpoint tracing leaves global tracing alone.
        } else {
            // Turn off global tracing, explicitly or before turning on breakpoint tracing.
            clear_function_break(ci, session, BPF_GLOBAL_TRACE);
        }
        export.set_bif_traced(erts_export_is_bif_traced(export));
    }
}

/// Add or remove `ERTS_BPF_DEBUG` in each matched function's staging breakpoint data.
// Port of erts/emulator/beam/beam_bp.c:780-781, 824-827 (erts_set_debug_break / clear_break),
// OTP-29.1.1.
pub(crate) fn stage_debug_breakpoints(functions: &[BpFunction], enabled: bool) {
    let session = crate::natives::erl_bif_trace::erts_trace_session_0();
    let mut prev_mi = PrevMi::default();
    for function in functions {
        prev_mi.unseal(function.local_instance());
        if enabled {
            set_function_break(
                function.code_info,
                Some(function.local_instance()),
                session,
                None,
                BPF_DEBUG,
                BreakOp::Nop,
                None,
            );
        } else {
            clear_function_break(function.code_info, session, BPF_DEBUG);
        }
    }
    prev_mi.seal();
}

/// `BeamInstr erts_generic_breakpoint(Process *c_p, ErtsCodeInfo *info, Eterm *reg)`, called
/// by the breakpoint fragments of both targets with the code info of the traced function or
/// of its export entry: `op_i_debug_breakpoint` when a debug breakpoint takes the call, else
/// `gen_bp->orig_instr` (for an export entry the code the global breakpoint continues to,
/// `trampoline.breakpoint.address`).
// Port of erts/emulator/beam/beam_bp.c:994-1014 (erts_generic_breakpoint), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_generic_breakpoint(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    info: *mut arinsal_term::ErtsCodeInfo,
    reg: *mut u64,
) -> usize {
    let ci = info as usize;
    let p = &mut crate::CP::bif_p(c_p);
    // Beyond erts (map token): a breakpoint hands the arguments to code no linearity proof
    // covers: a trace match program (`{set_seq_token, label, '$1'}` keeps one in the
    // process), a tracer module, the debugger.
    p.heap_mut().abi.clear_map_callers();
    // Sensitive processes skip all session and debugger breakpoints.
    if crate::trace::c_p_trace_flags(p.process()) & crate::trace::F_SENSITIVE == 0 {
        let mfa = &crate::natives::raw::code_info(ci).mfa;
        let registers = crate::proc_create::raw::registers_at(reg);
        let arity = mfa.arity.min(registers.x_reg_array.len());
        let reg = &mut registers.x_reg_array[..arity];
        let mut bp_flags = 0;
        for g in raw::chain(ci) {
            bp_flags |= crate::trace::do_session_breakpoint(p, ci, mfa, reg, g);
        }
        if bp_flags & BPF_DEBUG != 0 {
            return arinsal_term::OP_I_DEBUG_BREAKPOINT;
        }
    }
    raw::head(ci)
        .expect("a breakpoint fragment is entered only for a function with a GenericBp")
        .orig_instr()
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGenericBreakpointFn =
    erts_generic_breakpoint;

/// What `trace_info` reports about one function of one session.
#[derive(Default)]
pub(crate) struct FunctionInfo {
    /// Breakpoint flags of the session restricted to the ones the key asks for.
    pub(crate) got: u32,
    /// `ms` and `ms_meta` of `function_is_traced`: the match programs, whose `source` the
    /// reply copies.
    pub(crate) local_ms: Option<MatchProgram>,
    pub(crate) meta_ms: Option<MatchProgram>,
    pub(crate) meta: crate::trace::ErtsTracer,
    pub(crate) count: u64,
    /// `(pid, count, nanoseconds)` per process, when call_time is set.
    pub(crate) time: Option<Vec<(Pid, i64, i64)>>,
    /// `(pid, count, words)` per process, when call_memory is set.
    pub(crate) memory: Option<Vec<(Pid, i64, i64)>>,
    /// An active call_time or call_memory counter was asked for: erts traps the caller until
    /// the schedulers have stopped touching the counters.
    pub(crate) counters_active: bool,
}

/// `want` bits of `function_info`.
pub(crate) const WANT_TRACE: u32 = BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE;
pub(crate) const WANT_META: u32 = BPF_META_TRACE;
pub(crate) const WANT_COUNT: u32 = BPF_COUNT;
pub(crate) const WANT_TIME: u32 = BPF_TIME_TRACE;
pub(crate) const WANT_MEMORY: u32 = BPF_MEM_TRACE;
pub(crate) const GOT_GLOBAL: u32 = BPF_GLOBAL_TRACE;
pub(crate) const GOT_LOCAL: u32 = BPF_LOCAL_TRACE;
pub(crate) const GOT_META: u32 = BPF_META_TRACE;
pub(crate) const GOT_COUNT: u32 = BPF_COUNT;
pub(crate) const GOT_TIME: u32 = BPF_TIME_TRACE;
pub(crate) const GOT_MEMORY: u32 = BPF_MEM_TRACE;

pub(crate) type TimemSnapshot = Vec<(Pid, i64, i64)>;
type TimemInfoSnapshot = (Option<TimemSnapshot>, Option<TimemSnapshot>);

/// Install empty staging hashes before the first active-counter trace-info barrier.
// Port of erts/emulator/beam/beam_bp.c (erts_prepare_timem_trace_info), OTP-29.1.1.
pub(crate) fn prepare_timem_info(session: &ErtsTraceSession, ci: usize, want: u32) {
    let Some(g) = raw::staging_session(ci, SessionPointer::from_ref(session)) else {
        return;
    };
    g.with_data_mut(erts_staging_bp_ix(), |data| {
        if want & WANT_TIME != 0 && data.flags & BPF_TIME_TRACE_ACTIVE != 0 {
            bp_hash_reset(&mut data.time);
        }
        if want & WANT_MEMORY != 0 && data.flags & BPF_MEM_TRACE_ACTIVE != 0 {
            bp_hash_reset(&mut data.memory);
        }
    });
}

/// Collect the breakpoint's old counters after the active-slot barrier.
// Port of erts/emulator/beam/beam_bp.c (erts_timem_info_collect), OTP-29.1.1.
pub(crate) fn collect_timem_info(
    session: &ErtsTraceSession,
    ci: usize,
    want: u32,
) -> TimemInfoSnapshot {
    let staging = erts_staging_bp_ix();
    let Some(g) = raw::staging_session(ci, SessionPointer::from_ref(session)) else {
        return (None, None);
    };
    let data = g.data(staging);
    let time = (want & WANT_TIME != 0 && data.flags & BPF_TIME_TRACE_ACTIVE != 0)
        .then(|| data.time().snapshot());
    let memory = (want & WANT_MEMORY != 0 && data.flags & BPF_MEM_TRACE_ACTIVE != 0)
        .then(|| data.memory().snapshot());
    (time, memory)
}

/// Move the counts of the temporary hashes into the active dirty hash and make both halves of
/// the breakpoint use the active hashes again. The `trace:info` result does not include them.
// Port of erts/emulator/beam/beam_bp.c (erts_timem_info_consolidate), OTP-29.1.1.
pub(crate) fn consolidate_timem_info(session: &ErtsTraceSession, ci: usize, want: u32) {
    let (active, staging) = (erts_active_bp_ix(), erts_staging_bp_ix());
    let Some(g) = raw::staging_session(ci, SessionPointer::from_ref(session)) else {
        return;
    };
    let active_data = g.data(active);
    let dirty = raw::acquire_dirty_bp_ix();
    g.with_data_mut(staging, |data| {
        if want & WANT_TIME != 0 && data.flags & BPF_TIME_TRACE_ACTIVE != 0 {
            data.time()
                .for_each_item(|item| active_data.time().accum(&dirty, item));
            bp_calltrace_unref(data.time.take().unwrap());
            data.time = active_data.time;
            raw::erts_refc_inc(data.time().refc(), 2);
        }
        if want & WANT_MEMORY != 0 && data.flags & BPF_MEM_TRACE_ACTIVE != 0 {
            data.memory()
                .for_each_item(|item| active_data.memory().accum(&dirty, item));
            bp_calltrace_unref(data.memory.take().unwrap());
            data.memory = active_data.memory;
            raw::erts_refc_inc(data.memory().refc(), 2);
        }
    });
}

// Port of erts/emulator/beam/erl_bif_trace.c:1793-1850 (function_is_traced) and
// erts/emulator/beam/beam_bp.c:1418-1486 (erts_is_trace_break, erts_is_mtrace_break,
// erts_is_count_break, erts_is_time_break, erts_is_memory_break), OTP-29.1.1.
pub(crate) fn function_info(
    session: &ErtsTraceSession,
    local_ci: Option<usize>,
    export_ci: Option<usize>,
    want: u32,
) -> FunctionInfo {
    let ix = erts_active_bp_ix();
    let session = SessionPointer::from_ref(session);
    let data_of = |ci: Option<usize>| {
        ci.and_then(|ci| {
            raw::chain(ci)
                .find(|g| g.session == session)
                .map(|g| g.data(ix))
        })
    };
    if want & BPF_GLOBAL_TRACE != 0
        && let Some(global) = data_of(export_ci).filter(|data| data.flags & BPF_GLOBAL_TRACE != 0)
    {
        return FunctionInfo {
            got: BPF_GLOBAL_TRACE,
            local_ms: global.local_ms.clone(),
            ..Default::default()
        };
    }
    let Some(bp) = data_of(local_ci) else {
        return FunctionInfo::default();
    };
    let flags = bp.flags;
    let got = flags & want;
    let time = (got & BPF_TIME_TRACE != 0 && flags & BPF_TIME_TRACE_ACTIVE == 0)
        .then(|| bp.time().snapshot());
    let memory = (got & BPF_MEM_TRACE != 0 && flags & BPF_MEM_TRACE_ACTIVE == 0)
        .then(|| bp.memory().snapshot());
    FunctionInfo {
        got,
        counters_active: flags
            & ((BPF_TIME_TRACE_ACTIVE | BPF_MEM_TRACE_ACTIVE)
                & ((want & BPF_TIME_TRACE) << 1 | (want & BPF_MEM_TRACE) << 1))
            != 0,
        local_ms: (got & BPF_LOCAL_TRACE != 0)
            .then(|| bp.local_ms.clone())
            .flatten(),
        meta_ms: (got & BPF_META_TRACE != 0)
            .then(|| bp.meta_ms.clone())
            .flatten(),
        meta: if got & BPF_META_TRACE != 0 {
            crate::trace::ErtsTracer::new(bp.meta_tracer().tracer())
        } else {
            crate::trace::ErtsTracer::nil()
        },
        count: if got & BPF_COUNT != 0 {
            bp.count().load(Ordering::Relaxed) as u64
        } else {
            0
        },
        time,
        memory,
    }
}

/// Hand the weak ref of each live session on the breakpoint chain of `ci` to `cons`.
// Port of erts/emulator/beam/beam_bp.c (erts_make_bp_session_list), OTP-29.1.1.
pub(crate) fn erts_make_bp_session_list(ci: usize, mut cons: impl FnMut((Atom, i64))) {
    for g in raw::chain(ci).filter(|g| g.session.is_alive()) {
        cons((g.session.name_atom(), g.session.weak_id()));
    }
}

// Port of erts/emulator/beam/beam_bp.c (erts_sum_all_session_flags), OTP-29.1.1.
fn sum_all_session_flags(code_info: usize) -> u32 {
    let ix = erts_active_bp_ix();
    raw::chain(code_info).fold(0, |flags, bp| flags | bp.data(ix).flags)
}

/// Session state of `trace_pattern(on_load, ...)`: the pattern applied to every module when it
/// is loaded.
// Port of erts/emulator/beam/erl_bif_trace.c:2523-2603 (change_on_load_trace_pattern) and
// erts/emulator/beam/erl_trace.h (ErtsTraceSession on_load_* fields), OTP-29.1.1.
pub(crate) struct OnLoadPattern {
    pub is_on: bool,
    pub flags: TracePatternFlags,
    pub match_spec: Option<MatchProgram>,
    pub meta_match_spec: Option<MatchProgram>,
    pub meta_tracer: crate::trace::ErtsTracer,
}

impl OnLoadPattern {
    /// The fields of a session without an `on_load` pattern.
    pub(crate) const fn off() -> Self {
        Self {
            is_on: false,
            flags: TracePatternFlags::off(),
            match_spec: None,
            meta_match_spec: None,
            meta_tracer: crate::trace::ErtsTracer::nil(),
        }
    }
}

/// Apply `trace_pattern(on_load, ...)` to a session.
pub(crate) fn change_on_load(
    session: &crate::trace::raw::SessionRef,
    on: BreakOp,
    mut flags: TracePatternFlags,
    match_spec: Option<MatchProgram>,
    meta_tracer: &crate::trace::ErtsTracer,
) {
    session.get().on_load.with_mut(|s| {
        if flags.local || !flags.breakpoint {
            s.match_spec = match_spec.clone();
        }
        if flags.meta {
            s.meta_match_spec = match_spec;
            s.meta_tracer = meta_tracer.clone();
        } else if !flags.breakpoint {
            s.meta_match_spec = None;
            s.meta_tracer = crate::trace::ErtsTracer::nil();
        }
        let on_set = on == BreakOp::Set;
        let on_any = on != BreakOp::Nop;
        if s.flags.breakpoint && flags.breakpoint {
            // Breakpoint trace -> breakpoint trace.
            if on_any {
                s.flags.local |= flags.local;
                s.flags.meta |= flags.meta;
                s.flags.call_count |= on_set && flags.call_count;
                s.flags.call_time |= on_set && flags.call_time;
                s.flags.call_memory |= on_set && flags.call_memory;
            } else {
                s.flags.local &= !flags.local;
                s.flags.meta &= !flags.meta;
                s.flags.call_count &= !flags.call_count;
                s.flags.call_time &= !flags.call_time;
                s.flags.call_memory &= !flags.call_memory;
                s.flags.breakpoint = s.flags.local
                    | s.flags.meta
                    | s.flags.call_count
                    | s.flags.call_time
                    | s.flags.call_memory;
                if !s.flags.breakpoint {
                    s.is_on = on_any;
                }
            }
        } else if !s.flags.breakpoint && !flags.breakpoint {
            // Global call trace -> global call trace.
            s.is_on = on_any;
        } else if s.flags.breakpoint && !flags.breakpoint {
            // Breakpoint trace -> global call trace.
            if on_any {
                s.flags = flags;
                s.is_on = on_any;
            }
        } else if on_any {
            // Global call trace -> breakpoint trace.
            if !on_set {
                flags.call_count = false;
                flags.call_time = false;
                flags.call_memory = false;
            }
            flags.breakpoint =
                flags.local | flags.meta | flags.call_count | flags.call_time | flags.call_memory;
            s.flags = flags;
            s.is_on = flags.breakpoint;
        }
    });
}

static DEBUGGER_SUPPORT: AtomicBool = AtomicBool::new(false);
static LINE_BREAKPOINT_INSTRUMENTATION: AtomicBool = AtomicBool::new(true);

/// Apply the emulator's initial `+D` and `+Dibpl` flags before loading OTP code.
pub(crate) fn configure_debugger(supported: bool, line_breakpoints: bool) {
    DEBUGGER_SUPPORT.store(supported, Ordering::Release);
    LINE_BREAKPOINT_INSTRUMENTATION.store(line_breakpoints, Ordering::Release);
}

pub(crate) fn debugger_supported() -> bool {
    DEBUGGER_SUPPORT.load(Ordering::Acquire)
}

/// Enable debugger BIFs after the emulator's internal debugger flag is set.
///
/// Port of erts/emulator/beam/erl_bif_info.c:5470-5475, OTP-29.1.1.
pub(crate) fn enable_debugger_support() {
    DEBUGGER_SUPPORT.store(true, Ordering::Release);
}

pub(crate) fn line_breakpoints_instrumented() -> bool {
    debugger_supported() && LINE_BREAKPOINT_INSTRUMENTATION.load(Ordering::Acquire)
}

pub(crate) fn set_line_breakpoint_instrumentation(enabled: bool) {
    LINE_BREAKPOINT_INSTRUMENTATION.store(enabled, Ordering::Release);
}

/// Per-process call time or call memory state of one session; the nodes of a process hang off
/// `ERTS_PSD_CALL_TIME_BP` and `ERTS_PSD_CALL_MEMORY_BP`.
// Port of erts/emulator/beam/beam_bp.h (process_breakpoint_trace_t), OTP-29.1.1. `ci` is the
// `ErtsCodeInfo` of the function that currently accumulates.
pub(crate) struct ProcessBreakpointTrace {
    next: Option<Box<ProcessBreakpointTrace>>,
    session: SessionPointer,
    ci: Option<usize>,
    accumulator: i64,
    /// Adjustment for GC and messages on the heap (call_memory only).
    allocated: i64,
}

type Psd = std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>;

/// `for (pbt = ERTS_PROC_GET_CALL_*(p); pbt; pbt = pbt->next)
///      if (pbt->session == session) break;`
#[inline(always)]
fn find_pbt(
    psd: &mut Psd,
    psd_ix: usize,
    session: SessionPointer,
) -> Option<&mut ProcessBreakpointTrace> {
    let mut pbt = crate::proc_create::raw::erts_psd_get_mut::<ProcessBreakpointTrace>(psd, psd_ix)?;
    loop {
        if pbt.session == session {
            return Some(pbt);
        }
        pbt = pbt.next.as_deref_mut()?;
    }
}

// Port of erts/emulator/beam/beam_bp.c (get_mtime), OTP-29.1.1.
#[inline(always)]
pub(crate) fn get_mtime() -> i64 {
    crate::erl_time_sup::erts_get_monotonic_time_opt(None)
}

// Port of erts/emulator/beam/beam_bp.c (get_time_break, get_memory_break, check_break),
// OTP-29.1.1.
fn get_timem_break(
    session: SessionPointer,
    ci: usize,
    psd_ix: usize,
) -> Option<TimemTrace<'static>> {
    let g = raw::chain(ci).find(|g| g.session == session)?;
    let bp = g.data(erts_active_bp_ix());
    if psd_ix == crate::proc_create::raw::ERTS_PSD_CALL_TIME_BP {
        (bp.flags & BPF_TIME_TRACE != 0).then(|| bp.time())
    } else {
        (bp.flags & BPF_MEM_TRACE != 0).then(|| bp.memory())
    }
}

/// Account a call of `info` and the time or memory used since the previous call; returns the
/// function the process was accounted to before. `accum` is given `pbt->allocated`, or `None`
/// on the first call of the process for the session.
// Port of erts/emulator/beam/beam_bp.c (erts_trace_call_acc and, for the `pbt` it takes, its
// call sites in do_session_breakpoint), OTP-29.1.1.
pub(crate) fn erts_trace_call_acc(
    p: &mut crate::CP<'_>,
    session: SessionPointer,
    info: usize,
    accum: impl FnOnce(Option<i64>) -> i64,
    psd_ix: usize,
    bdt: TimemTrace<'_>,
) -> Option<usize> {
    let pid = p.process().id();
    let six = raw::acquire_bp_sched_ix();
    let count = TimemBucket {
        pid,
        count: 1,
        accumulator: 0,
    };
    if let Some(pbt) = find_pbt(p.psd_mut(), psd_ix, session) {
        let accum = accum(Some(pbt.allocated));
        if let Some(prev) = pbt.ci {
            // Add time/allocation to the previous code; none if its breakpoint was removed.
            if let Some(pbdt) = get_timem_break(session, prev, psd_ix) {
                pbdt.accum(
                    &six,
                    TimemBucket {
                        pid,
                        count: 0,
                        accumulator: accum - pbt.accumulator,
                    },
                );
            }
        }
        bdt.accum(&six, count);
        let prev_info = pbt.ci.replace(info);
        pbt.accumulator = accum;
        prev_info
    } else {
        // First call of the process to an instrumented function.
        let accum = accum(None);
        let next = crate::proc_create::raw::erts_psd_set::<ProcessBreakpointTrace>(
            p.psd_mut(),
            psd_ix,
            None,
        );
        let pbt = Box::new(ProcessBreakpointTrace {
            next,
            session,
            ci: Some(info),
            accumulator: accum,
            allocated: 0,
        });
        crate::proc_create::raw::erts_psd_set(p.psd_mut(), psd_ix, Some(pbt));
        bdt.accum(&six, count);
        None
    }
}

/// `call_trace_add` and the update of `pbt` in `erts_call_trace_return`.
// Port of erts/emulator/beam/beam_bp.c (call_trace_add, erts_call_trace_return), OTP-29.1.1.
#[inline(always)]
fn call_trace_add(
    pid: Term,
    pbt: &mut ProcessBreakpointTrace,
    six: &raw::BpSchedIx<'_>,
    accum: i64,
    prev_info: Option<usize>,
    psd_ix: usize,
) {
    // The trace_pattern might have been removed.
    if let Some(pbdt) = pbt
        .ci
        .and_then(|ci| get_timem_break(pbt.session, ci, psd_ix))
    {
        pbdt.accum(
            six,
            TimemBucket {
                pid,
                count: 0,
                accumulator: accum - pbt.accumulator,
            },
        );
    }
    pbt.ci = prev_info;
    pbt.accumulator = accum;
}

/// The frame of a traced call returns: account the time or memory to the function entered
/// from. `session` is the one of the tracee's ref for the frame's weak id.
// Port of erts/emulator/beam/beam_bp.c (erts_call_trace_return, after the ref lookup),
// OTP-29.1.1.
pub(crate) fn call_trace_return(
    p: &mut crate::CP<'_>,
    session: SessionPointer,
    bp_flags: u32,
    prev_info: Option<usize>,
) {
    use crate::proc_create::raw::{ERTS_PSD_CALL_MEMORY_BP, ERTS_PSD_CALL_TIME_BP};
    let pid = p.process().id();
    let six = raw::acquire_bp_sched_ix();
    if bp_flags & BPF_TIME_TRACE_ACTIVE != 0
        && let Some(pbt) = find_pbt(p.psd_mut(), ERTS_PSD_CALL_TIME_BP, session)
    {
        let time = get_mtime();
        call_trace_add(pid, pbt, &six, time, prev_info, ERTS_PSD_CALL_TIME_BP);
    }
    if bp_flags & BPF_MEM_TRACE_ACTIVE != 0 {
        let words = p.process().allocated_words(0);
        if let Some(pbt) = find_pbt(p.psd_mut(), ERTS_PSD_CALL_MEMORY_BP, session) {
            let allocated = words + pbt.allocated;
            call_trace_add(
                pid,
                pbt,
                &six,
                allocated,
                prev_info,
                ERTS_PSD_CALL_MEMORY_BP,
            );
        }
    }
}

/// `ERTS_BP_CALL_TIME_SCHEDULE_*` (beam_bp.h): what happens to the process.
pub(crate) const ERTS_BP_CALL_TIME_SCHEDULE_IN: u32 = 0;
pub(crate) const ERTS_BP_CALL_TIME_SCHEDULE_OUT: u32 = 1;
pub(crate) const ERTS_BP_CALL_TIME_SCHEDULE_EXITING: u32 = 2;

/// A process is scheduled in or out: restart or close the running time slice of its call_time
/// accounting. An exiting process needs no accounting.
// Port of erts/emulator/beam/beam_bp.c (erts_schedule_time_break), OTP-29.1.1.
pub(crate) fn schedule_time_break(psd: &mut Psd, pid: Pid, schedule: u32) {
    let psd_ix = crate::proc_create::raw::ERTS_PSD_CALL_TIME_BP;
    let six = raw::acquire_bp_sched_ix();
    match schedule {
        ERTS_BP_CALL_TIME_SCHEDULE_EXITING => {}
        ERTS_BP_CALL_TIME_SCHEDULE_OUT => {
            // When a process is scheduled out, add its delta to the previous breakpoint.
            let pid = Term::from(pid);
            let mut pbt =
                crate::proc_create::raw::erts_psd_get_mut::<ProcessBreakpointTrace>(psd, psd_ix);
            while let Some(entry) = pbt {
                if let Some(ci) = entry.ci
                    && let Some(pbdt) = get_timem_break(entry.session, ci, psd_ix)
                {
                    pbdt.accum(
                        &six,
                        TimemBucket {
                            pid,
                            count: 0,
                            accumulator: get_mtime() - entry.accumulator,
                        },
                    );
                }
                pbt = entry.next.as_deref_mut();
            }
        }
        ERTS_BP_CALL_TIME_SCHEDULE_IN => {
            // When a process is scheduled in, remove the previous timestamp.
            let mut time = None;
            let mut pbt =
                crate::proc_create::raw::erts_psd_get_mut::<ProcessBreakpointTrace>(psd, psd_ix);
            while let Some(entry) = pbt {
                entry.accumulator = *time.get_or_insert_with(get_mtime);
                pbt = entry.next.as_deref_mut();
            }
        }
        _ => unreachable!("ERTS_BP_CALL_TIME_SCHEDULE_*"),
    }
}

/// `erts_adjust_message_break(p, message)`: a received message whose term is on the heap
/// already counts its size toward each call_memory session of the process.
// Port of erts/emulator/beam/beam_bp.h (erts_adjust_message_break), OTP-29.1.1.
#[inline]
pub(crate) fn erts_adjust_message_break(p: &mut crate::CP<'_>, message: arinsal_term::Term) {
    if crate::proc_create::raw::erts_psd_get::<ProcessBreakpointTrace>(
        p.process().psd(),
        crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
    )
    .is_some()
    {
        adjust_memory_break(p.psd_mut(), arinsal_term::size_object(message) as i64);
    }
}

/// Adjust the memory accounting of a process (heap words freed by GC or received).
// Port of erts/emulator/beam/beam_bp.h (erts_adjust_memory_break), OTP-29.1.1.
pub(crate) fn adjust_memory_break(psd: &mut Psd, adjustment: i64) {
    let mut pbt = crate::proc_create::raw::erts_psd_get_mut::<ProcessBreakpointTrace>(
        psd,
        crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
    );
    while let Some(entry) = pbt {
        entry.allocated += adjustment;
        pbt = entry.next.as_deref_mut();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn trace_export_breakpoint_keeps_dispatch_address_at_staging() {
        crate::nif_test_support::erl_init_test_runtime();
        let atoms = arinsal_term::global_atoms();
        let module = atoms.intern("trace_export_breakpoint_test").unwrap();
        let function = atoms.intern("exported").unwrap();
        let export = crate::export::erts_export_get_or_make_stub(module, function, 0);
        let code = crate::beam_jit_main::beam_normal_exit().as_ptr().addr();
        export.set_address(crate::code_ix::erts_active_code_ix(), code);
        assert!(crate::export::set_export_trace_breakpoint(export));

        let ci = std::ptr::from_ref(&export.info).addr();
        set_function_break(
            ci,
            None,
            crate::natives::erl_bif_trace::erts_trace_session_0(),
            None,
            BPF_GLOBAL_TRACE,
            BreakOp::Set,
            None,
        );
        assert_eq!(raw::head(ci).unwrap().orig_instr(), code);

        // No scheduler is running, so the disabled active slot can be reclaimed now.
        raw::consolidate(ci, None, false);
        raw::erts_free_breakpoints();
    }
}

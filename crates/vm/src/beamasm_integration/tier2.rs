//! Beyond erts: the VM side of the optimizing tier's tier-up. The scheduler samples `c_p->current`
//! into its ring at schedule-out ([`erts_tier2_sample`]); its aux work counts the samples of module
//! code ([`handle_tier2_aux_work`]); a function that becomes hot becomes a compile request with
//! what the compiler thread needs copied out of the module instance; the compiler thread replays
//! the module's function image, builds the function's region and installs it when the install
//! rule admits it ([`arinsal_tier2::install_rule`]: the
//! region removes baseline instructions on a hot path and costs more on none).
// Anchors: erts/emulator/beam/erl_process.c (erts_schedule: schedule-out; handle_aux_work),
// erts/emulator/beam/jit/x86/instr_common.cpp (emit_i_test_yield_shared stores
// `c_p->current`), erts/emulator/beam/erl_trace.c (init_sys_msg_dispatcher: a detached
// service thread created at boot), OTP-29.1.1.

use crate::code_ix::erts_active_code_ix;
use crate::code_ix::raw as hdr;
use crate::module::{ModuleInstance, erts_get_module, erts_rlock_old_code};
use arinsal_beamops::CoverageMode;
use arinsal_term::Atom;
use arinsal_tier2_rt::CompileRequest;
use arinsal_tier2_rt::SkipReason;
use std::sync::atomic::Ordering;

mod state;
pub(crate) use state::{erts_tier2, erts_tier2_init};

/// `functions[i] - code_hdr` of `instance`'s header for every function, then the end of the
/// code. The caller keeps the code alive (old-code lock or code modification permission).
fn installed_offsets(instance: &ModuleInstance) -> Box<[u32]> {
    let code_hdr = instance.code_hdr();
    hdr::code_header_functions(code_hdr)
        .iter()
        .map(|&at| (at - code_hdr) as u32)
        .collect()
}

fn line_breakpoints(code_hdr: usize) -> bool {
    hdr::code_header_debugger_flags(code_hdr) & arinsal_beamops::ERTS_DEBUGGER_LINE_BREAKPOINTS != 0
}

/// The request for `function` of `instance`.
fn compile_request(module: Atom, instance: &ModuleInstance, function: u32) -> CompileRequest {
    let code_hdr = instance.code_hdr();
    CompileRequest {
        source: instance.tier2_source(),
        code_hdr,
        module,
        checksum: *hdr::code_header_chunks(code_hdr).md5,
        line_breakpoints: line_breakpoints(code_hdr),
        coverage_mode: hdr::code_header_coverage_mode(code_hdr),
        functions: installed_offsets(instance),
        functions_to_compile: vec![function],
        lowered: Vec::new(),
    }
}

/// The schedule-out sample: `c_p->current` of a process that left its slice runnable, when it
/// left at a function (`NULL` after `return`, and when a message woke it from `receive`). Asks
/// for aux work once the ring has filled.
#[inline(always)]
pub(crate) fn erts_tier2_sample(
    esdp: &crate::erl_process::ErtsSchedulerData,
    ring: &arinsal_tier2_rt::SampleRing,
    current: usize,
) {
    if current != 0 && ring.push(current) {
        // erl_process.c:set_aux_work_flags, OTP-29.1.1. The scheduler itself owns the ring
        // and will handle the flag in this pass.
        esdp.ssi.aux_work.fetch_or(
            crate::erl_process::ERTS_SSI_AUX_WORK_TIER2,
            Ordering::Relaxed,
        );
    }
}

/// The aux work of a filled sample ring: each sample in module code is counted for its
/// function; a function that becomes hot is queued for the compiler thread. Runs under the
/// old-code read lock of the active index, so no instance it reads is purged meanwhile.
pub(crate) fn handle_tier2_aux_work(esdp: &crate::erl_process::ErtsSchedulerData) {
    let tier2 = erts_tier2();
    let code_ix = erts_active_code_ix();
    let _old_code = erts_rlock_old_code(code_ix);
    let ring = esdp
        .tier2_samples
        .as_deref()
        .expect("normal scheduler's sample ring");
    let sampled = ring.drain(|current, samples| {
        // Samples of BIF and trap exports (`c_p->current` in an export entry) are not code.
        let Some((code_hdr, index)) = crate::beam_ranges::erts_lookup_code_index(current) else {
            return;
        };
        let code_info = hdr::code_header_functions(code_hdr)[index];
        if code_info + std::mem::offset_of!(arinsal_term::ErtsCodeInfo, mfa) != current {
            return;
        }
        // The function's tier state is kept with its instance, found as erts finds one.
        let mfa = hdr::code_header_function_mfa(code_hdr, index);
        let Some(module) = mfa
            .module
            .as_atom()
            .and_then(|atom| erts_get_module(&atom, code_ix))
        else {
            return;
        };
        let Some(instance) = [module.curr(), module.old()]
            .into_iter()
            .flatten()
            .find(|instance| instance.code_hdr() == code_hdr)
        else {
            return;
        };
        let function = tier2_function_at(instance, index);
        // A sample of a function with a region decides its trap window.
        if tier2.region_table.check_traps(&function, code_info) {
            crate::code_ix::raw::schedule_code_mod_aux(1, tier2_storm_aux, tier2_aux_arg());
        }
        if !function.count(samples) {
            return;
        }
        tier2.hot.fetch_add(1, Ordering::Relaxed);
        request_compile(module.module, instance, &function);
    });
    tier2
        .sampled
        .fetch_add(u64::from(sampled), Ordering::Relaxed);
}

/// Queues the compile of function `index` of `instance`, a function that became hot. A
/// function with an installed region needs none: its samples come from the region's exits to
/// the baseline `i_test_yield`. The caller keeps the instance alive (old-code lock).
fn request_compile(module: Atom, instance: &ModuleInstance, function: &Tier2FunctionRef) -> bool {
    if erts_tier2().region_table.contains(function) {
        return false;
    }
    let request = compile_request(module, instance, function.index as u32);
    erts_tier2().compile_queue.enqueue(request);
    true
}

/// The index of `function/arity` in the function table of `instance`.
fn function_index(instance: &ModuleInstance, function: Atom, arity: usize) -> Option<usize> {
    let code_hdr = instance.code_hdr();
    let num_funcs = hdr::code_header_functions(code_hdr).len() - 1;
    let function = arinsal_term::Term::atom(function);
    (0..num_funcs).find(|&i| {
        let mfa = hdr::code_header_function_mfa(code_hdr, i);
        mfa.function == function && mfa.arity == arity
    })
}

/// `erts_debug:get_internal_state({tier2_install, M, F, A})`: `M:F/A` of the current
/// instance becomes hot now, as when its samples reach `HOT_THRESHOLD`: its compile is queued
/// for the compiler thread, which builds, admits and installs its region as for any hot
/// function, and samples do not request it again. `false` when the function does not exist
/// or already has a region.
pub(crate) fn erts_tier2_request_mfa(module: Atom, function: Atom, arity: usize) -> bool {
    let code_ix = erts_active_code_ix();
    let _old_code = erts_rlock_old_code(code_ix);
    let Some(instance) = erts_get_module(&module, code_ix).and_then(|entry| entry.curr()) else {
        return false;
    };
    let Some(index) = function_index(instance, function, arity) else {
        return false;
    };
    let function = tier2_function_at(instance, index);
    function.requested();
    request_compile(module, instance, &function)
}

/// `erts_debug:get_internal_state(tier2_idle)`: suspends `c_p` until the compiler thread has
/// served every request queued so far, installs included, as `set_internal_state(wait, _)`
/// suspends its caller until the event (erl_bif_info.c, `erts_debug_wait_completed`). Returns
/// false when the queue is idle already.
pub(crate) fn erts_tier2_wait_idle(c_p: &mut crate::CP<'_>) -> bool {
    let tier2 = erts_tier2();
    let mut waiters = tier2.idle_waiters.lock().expect("tier2 idle waiters");
    if tier2.compile_queue.pending() == 0 {
        return false;
    }
    crate::suspend::suspend_self(c_p);
    waiters.push(c_p.proc_ptr().erts_proc_inc_refc());
    true
}

/// The compiler thread served its last request: the waiters are resumed on a scheduler. A
/// waiter checks the queue under the waiters' lock, after the thread's `complete`, so none
/// waits for a served queue.
fn tier2_compiler_served() {
    let tier2 = erts_tier2();
    let waiters = tier2.idle_waiters.lock().expect("tier2 idle waiters");
    if !waiters.is_empty() && tier2.compile_queue.pending() == 0 {
        crate::code_ix::raw::schedule_code_mod_aux(
            1,
            tier2_resume_idle_waiters_aux,
            tier2_aux_arg(),
        );
    }
}

/// Misc-aux job: resumes the idle waiters, unless a request was queued meanwhile (its serving
/// resumes them).
fn tier2_resume_idle_waiters_aux(_: *mut std::ffi::c_void) {
    let tier2 = erts_tier2();
    let waiters = {
        let mut waiters = tier2.idle_waiters.lock().expect("tier2 idle waiters");
        if tier2.compile_queue.pending() != 0 {
            return;
        }
        std::mem::take(&mut *waiters)
    };
    waiters
        .into_iter()
        .for_each(crate::suspend::erts_resume_kept);
}

/// Starts the optimizing-tier worker with the other detached system threads at boot.
// Port of erts/emulator/beam/erl_trace.c:2902-2916 (init_sys_msg_dispatcher), OTP-29.1.1.
pub(crate) fn erts_start_tier2_compiler() {
    let thr_opts = arinsal_alloc::ethread::EthrThrOpts {
        detached: true,
        name: Some(c"erts_tier2_comp"),
        ..Default::default()
    };
    let mut tid: arinsal_alloc::ethread::ErtsTid = 0;
    arinsal_alloc::ethread::erts_thr_create(
        &mut tid,
        tier2_compiler_func,
        std::ptr::null_mut(),
        Some(&thr_opts),
    );
}

extern "C" fn tier2_compiler_func(_: *mut std::ffi::c_void) -> *mut std::ffi::c_void {
    let tier2 = erts_tier2();
    loop {
        let (request, n) = tier2.compile_queue.dequeue();
        compile(&request);
        drop(request);
        tier2.compile_queue.complete(n);
        tier2_compiler_served();
    }
}

/// `bga`: the global assembler the node's loads emit against.
fn jit() -> &'static arinsal_beamjit::BeamJit {
    crate::beam_jit_main::erts_bga()
}

/// Keeps the installed literal area alive across replay and region emission.
struct ReplayPin(u32);

impl Drop for ReplayPin {
    fn drop(&mut self) {
        crate::natives::code::erts_unblock_release_literal_area(self.0);
    }
}

impl ReplayPin {
    /// Pins the literal area of the instance `request` was made for; `None` when the instance is
    /// gone. The compiler thread looks the instance up itself: the thread progress delay keeps
    /// the active code index readable, and makes the block count visible to the collector's
    /// switch as a scheduler's is; the old-code lock keeps the validated instance and its area
    /// alive until the block is taken.
    // Port of erts/emulator/beam/beam_bif_load.c (erts_block_release_literal_area) for an
    // unmanaged thread, which counts as scheduler 1 as in erts_unblock_release_literal_area;
    // erl_thr_progress.c (erts_thr_progress_unmanaged_delay), OTP-29.1.1.
    fn take(request: &CompileRequest) -> Option<Self> {
        let _delay = crate::erts_thr_progress_unmanaged_delay();
        let code_ix = erts_active_code_ix();
        let _old_code = erts_rlock_old_code(code_ix);
        find_instance_by_code_hdr(request.module, request.code_hdr, code_ix)
            .filter(|instance| instance.has_tier2_source(&request.source))
            .map(|_| Self(arinsal_pterm::global_store().block_release(0)))
    }
}

#[inline(never)]
fn replay(request: &CompileRequest) -> arinsal_tier2::image::ReplayedModule {
    let emitted = arinsal_tier2::image::Emitted {
        installed: &request.functions,
        functions: &request.functions_to_compile,
    };
    arinsal_tier2::image::ReplayedModule::new(
        jit(),
        &request.source.replay,
        request.checksum,
        request.line_breakpoints,
        CoverageMode::from_word(request.coverage_mode),
        Some(emitted),
    )
}

/// Replays the requested module, compiles its hot functions and installs admitted regions.
fn compile(request: &CompileRequest) {
    let tier2 = erts_tier2();
    let n = request.functions_to_compile.len();
    tier2.images.fetch_add(n as u64, Ordering::Relaxed);

    // Modules loaded for the debugger (+D line breakpoints) or coverage instrumentation are never
    // tiered.
    if request.line_breakpoints || request.coverage_mode != 0 {
        tier2.excluded.fetch_add(n as u64, Ordering::Relaxed);
        return;
    }
    let Some(pin) = ReplayPin::take(request) else {
        tier2.excluded.fetch_add(n as u64, Ordering::Relaxed);
        return;
    };
    let batch = compile_regions(request, replay(request));
    drop(pin);
    if let Some(batch) = batch {
        let _ = tier2.region_table.call_install(batch, || {
            crate::code_ix::raw::schedule_code_mod_aux(1, tier2_install_aux, tier2_aux_arg());
        });
    }
}

/// What the emitter needs of the installed instance to emit regions of `candidates`.
fn snapshot_request(
    request: &CompileRequest,
    replayed: &arinsal_tier2::image::ReplayedModule,
    candidates: &[arinsal_tier2::codegen::RegionCandidate],
) -> arinsal_tier2_rt::SnapshotRequest {
    let beam = &replayed.stp.beam;
    let layout = &replayed.layout;
    let tables = arinsal_tier2_rt::TablesRequest {
        literals: replayed.literals.clone(),
        string_site: layout.string_site,
        imports_mfa: beam
            .imports
            .entries()
            .iter()
            .map(|e| (e.module.word(), e.function.word(), e.arity as u32))
            .collect(),
        lambdas_key: beam
            .lambdas
            .entries()
            .iter()
            .enumerate()
            .map(|(index, lambda)| {
                (
                    (lambda.arity - lambda.num_free) as u8,
                    lambda.index as u32,
                    beam.checksum,
                    lambda.old_uniq as u32,
                    index as u32,
                )
            })
            .collect(),
        expected_catches: layout.catch_count,
    };
    arinsal_tier2_rt::SnapshotRequest {
        source: request.source.clone(),
        code_hdr: request.code_hdr,
        module_atom: arinsal_term::Term::atom(beam.module_atom()).word(),
        tables,
        requested_functions: candidates.iter().map(|c| c.func_index as u32).collect(),
        func_code_infos: replayed
            .image
            .functions
            .iter()
            .map(|f| f.code_info)
            .collect(),
    }
}

/// The installed instance as the emitter refers to it.
fn installed_module(
    code_hdr: usize,
    layout: &arinsal_tier2::image::ModulePatchLayout,
    tables: arinsal_tier2_rt::InstanceTables,
) -> arinsal_tier2::emit::InstalledModule {
    arinsal_tier2::emit::InstalledModule {
        code_hdr,
        code_length: tables.code_length,
        labels: layout
            .labels
            .iter()
            .map(|(&l, &off)| (l, code_hdr + off as usize))
            .collect(),
        lambda_trampolines: layout
            .lambda_trampolines
            .iter()
            .map(|opt| opt.map(|off| code_hdr + off as usize))
            .collect(),
        literals: tables.literals.into_iter().collect(),
        imports: tables.imports,
        lambdas: tables.lambdas,
        string_table: tables.string_table,
        catches: tables.catches,
    }
}

/// Builds the regions of the replayed module's requested functions that the install rule admits.
/// The caller keeps the module's literal area alive meanwhile. Up to an admitted region the
/// compile runs on the compiler thread alone: the rule rejects most functions that become hot,
/// and those cost the schedulers nothing.
#[inline(never)]
fn compile_regions(
    request: &CompileRequest,
    mut replayed: arinsal_tier2::image::ReplayedModule,
) -> Option<arinsal_tier2_rt::InstallBatch> {
    let tier2 = erts_tier2();
    let index = arinsal_tier2::build::ModuleIndex::new(&replayed.image);
    replayed.bind_literals(request.source.replay.literal_area.0);
    let mut candidates = Vec::new();
    for &function in &request.functions_to_compile {
        match arinsal_tier2::codegen::region_candidate(
            &replayed,
            function as usize,
            &index,
            request.speculation(function),
        ) {
            Ok(candidate) => candidates.push(candidate),
            Err(err) => tier2.record_skip(err.skip_reason()),
        }
    }
    if candidates.is_empty() {
        return None;
    }

    let Some(snapshot) = build_module_snapshot(snapshot_request(request, &replayed, &candidates))
    else {
        tier2
            .excluded
            .fetch_add(candidates.len() as u64, Ordering::Relaxed);
        return None;
    };
    tier2.excluded.fetch_add(
        (candidates.len() - snapshot.eligible_functions.len()) as u64,
        Ordering::Relaxed,
    );
    if snapshot.eligible_functions.is_empty() {
        return None;
    }
    let tables = snapshot
        .tables
        .expect("snapshot of eligible functions has tables");
    let installed = installed_module(request.code_hdr, &replayed.layout, tables);

    candidates.retain(|c| snapshot.eligible_functions.contains(&c.func_index));
    let area = &tier2.regions;
    let mut pending = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let func_index = candidate.func_index;
        let code_info = request.code_hdr + replayed.image.functions[func_index].code_info as usize;
        match arinsal_tier2::codegen::emit_candidate(
            jit(),
            &replayed,
            &installed,
            Some(area),
            candidate,
        ) {
            Ok(compiled) => {
                tier2.compiled.fetch_add(1, Ordering::Relaxed);
                pending.push(arinsal_tier2_rt::PendingInstall {
                    code_info,
                    region_entry: compiled.entry_addr,
                    baseline_entry: compiled.baseline_entry,
                    code_size: compiled.code_size,
                    pc_entries: compiled.pc_entries,
                    memory: compiled.region,
                    resume_points: compiled.resume_points,
                    trap: compiled.trap,
                    speculation: compiled.speculation,
                });
            }
            Err(err) => {
                tier2.record_skip(err.skip_reason());
            }
        }
    }
    (!pending.is_empty()).then(|| arinsal_tier2_rt::InstallBatch {
        source: request.source.clone(),
        code_hdr: request.code_hdr,
        module_atom: arinsal_term::Term::atom(replayed.stp.beam.module_atom()).word(),
        regions: pending,
    })
}

/// Locates the live `ModuleInstance` with `code_hdr` in `code_ix` (`curr`, `old`, or `on_load`).
fn find_instance_by_code_hdr(
    module: Atom,
    code_hdr: usize,
    code_ix: usize,
) -> Option<&'static ModuleInstance> {
    let entry = erts_get_module(&module, code_ix)?;
    [entry.curr(), entry.old(), entry.on_load()]
        .into_iter()
        .flatten()
        .find(|inst| inst.code_hdr() == code_hdr)
}

/// The tier's state of one function, kept with its module instance in the instance's source
/// ([`arinsal_tier2_rt::ImageSource::functions`]), which this pins.
struct Tier2FunctionRef {
    source: std::sync::Arc<arinsal_tier2_rt::ImageSource>,
    index: usize,
}

impl std::ops::Deref for Tier2FunctionRef {
    type Target = arinsal_tier2_rt::Tier2Function;

    fn deref(&self) -> &Self::Target {
        &self.source.functions[self.index]
    }
}

/// The tier's state of the function of `instance` at `index` of its code header's `functions[]`.
fn tier2_function_at(instance: &ModuleInstance, index: usize) -> Tier2FunctionRef {
    Tier2FunctionRef {
        source: instance.tier2_source(),
        index,
    }
}

/// [`tier2_function_at`] of the function whose `ErtsCodeInfo` is at `ci` (`functions[]` is
/// sorted by address).
fn tier2_function(instance: &ModuleInstance, ci: usize) -> Tier2FunctionRef {
    let functions = hdr::code_header_functions(instance.code_hdr());
    let index = functions[..functions.len() - 1]
        .binary_search(&ci)
        .expect("a function of the instance");
    tier2_function_at(instance, index)
}

/// Whether the function of `instance` at `ci` has an installed region.
fn tier2_installed(instance: &ModuleInstance, ci: usize) -> bool {
    erts_tier2()
        .region_table
        .contains(&tier2_function(instance, ci))
}

fn instance_nif_set(instance: &ModuleInstance) -> std::collections::HashSet<(String, u32)> {
    crate::natives::erl_nif::instance_nif_functions(instance)
        .into_iter()
        .flatten()
        .collect()
}

fn is_nif_function(code_info: usize, nif_funcs: &std::collections::HashSet<(String, u32)>) -> bool {
    if nif_funcs.is_empty() {
        return false;
    }
    let mfa = crate::natives::raw::code_info(code_info).mfa;
    let Some(func_atom) = mfa.function.as_atom() else {
        return false;
    };
    let name = arinsal_term::global_atoms().text(func_atom);
    nif_funcs.contains(&(name.to_owned(), mfa.arity as u32))
}

/// The tables of the requested instance that the compiler thread reads, and its functions
/// still eligible for a region. `None` when the instance is gone: purged since the request, or
/// its `code_hdr` now belongs to a later load (the source pin differs). The compiler thread reads
/// them itself, as [`ReplayPin::take`] finds the instance: the thread progress delay keeps the
/// tables of the active code index, the old-code lock the instance. A request names an instance
/// its samples found in the active index, so its load has committed; what changes after this
/// (a breakpoint, a NIF, a purge) [`tier2_install_aux`] checks under the code modification
/// permission.
// Anchor: erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_unmanaged_delay),
// OTP-29.1.1.
#[inline(never)]
fn build_module_snapshot(
    req: arinsal_tier2_rt::SnapshotRequest,
) -> Option<arinsal_tier2_rt::ModuleSnapshot> {
    let _delay = crate::erts_thr_progress_unmanaged_delay();
    let code_ix = erts_active_code_ix();
    let _old_code = erts_rlock_old_code(code_ix);
    let atom = |word: u64| {
        arinsal_term::Term::from_immed_word(word)
            .and_then(|term| term.as_atom())
            .expect("an atom of the loaded module")
    };
    let module = atom(req.module_atom);
    let instance = find_instance_by_code_hdr(module, req.code_hdr, code_ix)?;
    if !instance.has_tier2_source(&req.source) {
        return None;
    }
    let code_hdr = instance.code_hdr();
    let nif_funcs = instance_nif_set(instance);

    let mut eligible_functions = Vec::new();
    for func_index in req.requested_functions.into_iter().map(|i| i as usize) {
        let ci = code_hdr + req.func_code_infos[func_index] as usize;
        if instance.erts_asm_bp_get_flags(ci) == 0
            && !is_nif_function(ci, &nif_funcs)
            && !tier2_installed(instance, ci)
        {
            eligible_functions.push(func_index);
        }
    }
    if eligible_functions.is_empty() {
        return Some(arinsal_tier2_rt::ModuleSnapshot {
            tables: None,
            eligible_functions,
        });
    }
    let req = req.tables;

    let literals = module_literals(&req.literals, code_hdr);
    let string_table = req.string_site.map_or(0, |site| {
        arinsal_beamasm::tier2_region::tier2_string_table(code_hdr, site, super::raw::read_code)
    });

    let mut imports = Vec::with_capacity(req.imports_mfa.len());
    // The load put an export entry for each import in every code index (`erts_export_put`),
    // and a function table entry for each lambda (`erts_put_fun_entry2`); purges remove neither
    // while the instance is loaded.
    for (m_word, f_word, arity) in req.imports_mfa {
        let mfa = crate::export::export_template((atom(m_word), atom(f_word), arity));
        let export = crate::export::find_export_entry(&mfa, code_ix)
            .expect("the export entry of an import of a loaded instance");
        imports.push(std::ptr::from_ref(export) as usize);
    }

    let mut lambdas = Vec::with_capacity(req.lambdas_key.len());
    for (arity, index, uniq, old_uniq, old_index) in req.lambdas_key {
        let template = arinsal_term::FunEntry {
            dispatch_target: Default::default(),
            pend_purge_address: Default::default(),
            module,
            arity,
            index,
            uniq,
            old_uniq,
            old_index,
        };
        let entry = crate::erl_fun::table()
            .get(&template, code_ix)
            .expect("the fun entry of a lambda of a loaded instance");
        lambdas.push(std::ptr::from_ref(entry) as usize);
    }

    // The replay of the instance's own chunks emits the catches its load emitted (the replay
    // is checked against the installed code of every OTP and Elixir module, `tier2_image`).
    let catches = crate::beam_catches::module_catches(instance.catches(), code_ix);
    assert_eq!(
        catches.len(),
        req.expected_catches,
        "the replay's catches of the loaded instance"
    );

    Some(arinsal_tier2_rt::ModuleSnapshot {
        tables: Some(arinsal_tier2_rt::InstanceTables {
            code_length: instance.code_length(),
            literals,
            string_table,
            imports,
            lambdas,
            catches,
        }),
        eligible_functions,
    })
}

/// One install waiting for its code barrier: the instance and the `ErtsCodeInfo`s whose region
/// table entries were written; the compiler thread waits on the install rendezvous. The code
/// modification permission is held from the table writes until [`tier2_install_finisher`] has
/// set the flags, so nothing else unlinks, purges or flags these functions in between.
// Port of erts/emulator/beam/erl_bif_trace.c (finish_bp: the staged state a code barrier hands
// to smp_bp_finisher while the permission stays seized), OTP-29.1.1.
struct Tier2Publication {
    instance: ModuleInstance,
    code_infos: Vec<usize>,
    /// The staged PC ranges of the regions, committed after the barrier.
    ranges: crate::beam_ranges::EndedRegionStaging,
}

/// Writes the region table entry of one compiled region of an instance whose code the caller
/// keeps under the code modification permission, and adds the region's PC range to `staging`. Hands
/// `pending` back when it is excluded (breakpoint or NIF flag, a loaded NIF, or a region already
/// in the table). The entry, with the function's erts prologue word, is data no core executes;
/// [`tier2_install_finisher`] commits the region staging, which publishes the range, and then
/// links the prologue to it.
#[inline(never)]
fn tier2_stage_region(
    instance: &ModuleInstance,
    pending: arinsal_tier2_rt::PendingInstall,
    nif_funcs: &std::collections::HashSet<(String, u32)>,
    staging: &crate::beam_ranges::RegionStaging,
) -> Option<arinsal_tier2_rt::PendingInstall> {
    let tier2 = erts_tier2();
    let ci = pending.code_info;
    if instance.erts_asm_bp_get_flags(ci) != 0
        || is_nif_function(ci, nif_funcs)
        || tier2_installed(instance, ci)
    {
        return Some(pending);
    }
    let mut memory = pending.memory;
    let region_start = memory.rx_addr();
    staging.add_region_range(memory.set_pc_span(arinsal_tier2_rt::RegionPcSpan {
        start: region_start,
        end: region_start + pending.code_size,
        code_hdr: instance.code_hdr(),
        baseline_entry: pending.baseline_entry,
        entries: pending.pc_entries,
        resume_points: pending.resume_points.clone(),
    }));
    tier2.region_table.insert(
        &tier2_function(instance, ci),
        arinsal_tier2_rt::InstalledRegion {
            code_hdr: instance.code_hdr(),
            code_info: ci,
            region_entry: pending.region_entry,
            prologue: instance.erts_asm_bp_prologue(ci),
            memory,
            resume_points: pending.resume_points,
            trap: pending.trap,
            window: arinsal_tier2_rt::TrapWindow::default(),
            speculation: pending.speculation,
        },
    );
    None
}

/// Hands staged table entries and region ranges to a code barrier. The caller holds the code
/// modification permission; [`tier2_install_finisher`] releases it. The region bytes were
/// written (by the compiler thread, possibly into memory that held a freed region) before this
/// point, so the barrier's instruction barrier on every scheduler orders them before the flag
/// that publishes them, as `commit_code_ix` runs after the loader's code barrier.
// Port of erts/emulator/beam/code_ix.c (erts_schedule_code_barrier) as erl_bif_trace.c
// (erts_set_trace_pattern -> smp_bp_finisher) uses it, OTP-29.1.1.
fn tier2_schedule_publication(publication: Tier2Publication) {
    let publish = &erts_tier2().publication;
    let previous = publish
        .pending
        .lock()
        .expect("tier2 publication")
        .replace(publication);
    debug_assert!(previous.is_none());
    crate::code_ix::erts_schedule_code_barrier(
        &publish.barrier,
        tier2_install_finisher,
        std::ptr::null_mut(),
    );
}

/// After the barrier: commits the region staging, which publishes the regions' PC ranges, then
/// links each staged region with `erts_asm_bp_link_region`, i.e. the flag byte at `ci + 7`
/// (data) and the prologue word, whose short jump now reaches a `jmp region` where erts' reaches
/// `call i_breakpoint_trampoline`. All regions of the batch are linked in one stop of the
/// schedulers. Then releases the permission and wakes the compiler thread.
// Port of erts/emulator/beam/beam_bif_load.c (commit_code_ix), erl_bif_trace.c
// (smp_bp_finisher) and erl_nif.c (patch_call_nif_early: one store per function),
// OTP-29.1.1.
fn tier2_install_finisher(_: *mut ()) {
    let tier2 = erts_tier2();
    let publication = tier2
        .publication
        .pending
        .lock()
        .expect("tier2 publication")
        .take()
        .expect("staged tier2 publication");
    publication.ranges.commit();
    let instance = publication.instance;
    let links: Vec<_> = publication
        .code_infos
        .iter()
        .map(|&ci| {
            let (region_entry, _) = tier2
                .region_table
                .get(&tier2_function(&instance, ci))
                .expect("staged region");
            crate::beam_jit_metadata::tier2_register_metadata(ci, region_entry);
            (ci, region_entry)
        })
        .collect();
    crate::code_ix::erts_change_running_code(|change| {
        instance.erts_unseal_module();
        for &(ci, region_entry) in &links {
            instance.erts_asm_bp_link_region(change, ci, region_entry);
        }
        instance.erts_seal_module();
    });
    let installed = links.len();
    tier2
        .installed
        .fetch_add(installed as u64, Ordering::Relaxed);
    crate::code_ix::release_code_mod_permission();
    tier2.region_table.reply_install(installed);
}

/// Scheduler misc-aux job: seizes the code modification permission,
/// checks that the batch was compiled for the load that still owns its `code_hdr`, stages the
/// table entries and PC ranges of the regions that are still eligible, and hands them to a code
/// barrier that commits and links them. Regions that are not staged are dropped; with nothing
/// staged the region staging is dropped and the permission released at once. The code index
/// stays as it is: erts rotates it only to load, delete and purge modules.
// Anchors: erts/emulator/beam/erl_nif.c (load_nif_2nd_finisher: patch a module-instance copy
// under modification permission) and beam_bif_load.c (finish_loading: end staging before the
// barrier that commits), OTP-29.1.1.
fn tier2_install_aux(_: *mut std::ffi::c_void) {
    if !crate::code_ix::try_seize_code_mod_permission_aux(tier2_install_aux, tier2_aux_arg()) {
        return;
    }
    let tier2 = erts_tier2();
    let mut staged = None;
    let mut rejected = Vec::new();
    let staging = crate::beam_ranges::erts_tier2_start_staging_ranges();
    if let Some(batch) = tier2.region_table.take_install_batch() {
        let code_ix = erts_active_code_ix();
        // `prepare_on_load` can move the instance's slot before the barrier. Mod permission
        // keeps the code alive, and the old-code lock keeps the slot stable until it is copied.
        let _old_code = erts_rlock_old_code(code_ix);
        let instance = arinsal_term::Term::from_immed_word(batch.module_atom)
            .and_then(|t| t.as_atom())
            .and_then(|atom| find_instance_by_code_hdr(atom, batch.code_hdr, code_ix))
            .filter(|instance| instance.has_tier2_source(&batch.source));
        if let Some(instance) = instance {
            let nif_funcs = instance_nif_set(instance);
            let mut code_infos = Vec::with_capacity(batch.regions.len());
            for pending in batch.regions {
                let ci = pending.code_info;
                match tier2_stage_region(instance, pending, &nif_funcs, &staging) {
                    None => code_infos.push(ci),
                    Some(p) => rejected.push(p),
                }
            }
            if !code_infos.is_empty() {
                staged = Some((instance.copy(), code_infos));
            }
        } else {
            rejected = batch.regions;
        }
    }
    match staged {
        Some((instance, code_infos)) => tier2_schedule_publication(Tier2Publication {
            instance,
            code_infos,
            ranges: staging.end(),
        }),
        // The unended staging is not published: the next one starts over.
        None => {
            crate::code_ix::release_code_mod_permission();
            tier2.region_table.reply_install(0);
        }
    }
    drop(rejected);
}

/// The argument of tier-2's aux jobs: the address of the tier-2 state that holds their queues,
/// as erts passes a job its object (`load_nif_2nd_finisher` its library). It is never null:
/// `try_seize_code_permission` knows a job it handed the permission by function and argument.
fn tier2_aux_arg() -> usize {
    std::ptr::from_ref(erts_tier2()).expose_provenance()
}

/// Schedules `retired` (an unlinked region's code and trap counters) to be freed after a full
/// thread-progress round via `erts_schedule_thr_prgr_later_op` (forwarding to normal scheduler
/// 1 if called off a normal scheduler, as `erl_port_task.c` `schedule_release_port` does).
// Anchor: erts/emulator/beam/erl_process.c:2351 (erts_schedule_thr_prgr_later_op), OTP-29.1.1.
fn retire_region_memory(retired: arinsal_tier2_rt::Retired) {
    let tier2 = erts_tier2();
    if !tier2.region_table.retire(retired) {
        return;
    }
    let on_normal_sched = crate::erl_process::sched_data_key::erts_get_scheduler_data_ref()
        .is_some_and(|esdp| !esdp.sched_type.is_dirty());
    if on_normal_sched {
        crate::erts_schedule_thr_prgr_later_op(
            free_retired_regions_later,
            std::ptr::null_mut(),
            tier2.region_table.later_op_node(),
        );
    } else {
        crate::code_ix::raw::schedule_code_mod_aux(
            1,
            schedule_free_retired_regions_aux,
            tier2_aux_arg(),
        );
    }
}

fn schedule_free_retired_regions_aux(_: *mut std::ffi::c_void) {
    crate::erts_schedule_thr_prgr_later_op(
        free_retired_regions_later,
        std::ptr::null_mut(),
        erts_tier2().region_table.later_op_node(),
    );
}

/// Moves `c_p`, scheduled out in one of the unlinked regions `spans` (`[start, end)`), to the
/// baseline instruction its resume point stands for. The caller runs a system task of `c_p`,
/// so it holds the MAIN lock, as erts' `check_process_code` reads `rp->i` from the process's
/// own `ERTS_PSTT_CPC` task. The unlink already patched the points into jumps there, so the
/// state the process left is the baseline's. No process enters an unlinked
/// region after the unlink's thread progress except at its patched resume points, so a
/// process found outside stays outside.
// Anchor: erts/emulator/beam/beam_bif_load.c (erts_check_process_code: `rp->i`), OTP-29.1.1.
fn tier2_redirect_resumed(c_p: &mut crate::CP<'_>, spans: &[(usize, usize)]) {
    let pc = c_p.heap().abi.i.addr();
    if spans.iter().any(|&(start, end)| (start..end).contains(&pc)) {
        // The point's own target, the one its unlink patch jumps to.
        let baseline = crate::beam_ranges::erts_tier2_code_pc(pc);
        assert_ne!(baseline, pc, "a published region's resume point resolves");
        c_p.heap_mut().abi.i = arinsal_term::ErtsCodePtr::from_addr(baseline);
    }
}

/// The unlinked regions whose thread-progress round has passed: a region without resume
/// points has its PC range unpublished and is freed, one with resume points goes to the resume
/// scan first.
fn free_retired_regions_later(_: *mut ()) {
    let tier2 = erts_tier2();
    let (to_drop, reschedule) = tier2.region_table.complete_retire_round();
    let mut published = Vec::with_capacity(to_drop.len());
    let mut scan = false;
    for retired in to_drop {
        match retired {
            // No process runs the region's code any more: its trap counters go now, and its
            // PC range leaves the published region ranges under the permission before its memory.
            arinsal_tier2_rt::Retired::Region { memory, .. } => published.push(memory),
            arinsal_tier2_rt::Retired::Resumable { memory, trap } => {
                scan |= tier2.region_table.queue_resume_scan(memory, trap);
            }
            // The round after the range left the published ranges has passed: no lookup reads
            // the PC map any more.
            arinsal_tier2_rt::Retired::Unpublished { memory } => drop(memory),
        }
    }
    if scan {
        let esdp = crate::erl_process::sched_data_key::erts_get_scheduler_data_ref()
            .expect("a later op runs on a scheduler");
        schedule_tier2_resume_scan(esdp);
    }
    tier2_queue_unpublish(published);
    if reschedule {
        crate::erts_schedule_thr_prgr_later_op(
            free_retired_regions_later,
            std::ptr::null_mut(),
            tier2.region_table.later_op_node(),
        );
    }
}

/// Unpublishes and frees `memories` in the unpublish job.
fn tier2_queue_unpublish(memories: Vec<arinsal_tier2_rt::RegionMemory>) {
    if erts_tier2().region_table.queue_unpublish(memories) {
        tier2_unpublish_aux(std::ptr::with_exposed_provenance_mut(tier2_aux_arg()));
    }
}

/// Queues the resume scan as a system task of the code purger: the process whose work in erts
/// is to make code unreachable before it is freed (`erts_code_purger` lists the processes and
/// has each check its own code before the purge frees it), and which always exists.
// Port of erts/emulator/beam/erl_process.c:11634 (schedule_generic_sys_task), OTP-29.1.1.
fn schedule_tier2_resume_scan(esdp: &crate::ErtsSchedulerData) {
    let purger = crate::natives::code::ERTS_CODE_PURGER
        .get()
        .expect("the system purger");
    let queued = schedule_tier2_task(
        esdp,
        purger.pid(),
        crate::signals::ErtsProcSysTaskType::Tier2ResumeScan,
    );
    debug_assert!(queued, "the code purger never exits");
}

/// `schedule_generic_sys_task(pid, type, -1, NIL, NIL)`: the task at the process's own
/// priority, refused when the process is exiting.
// Port of erts/emulator/beam/erl_process.c:11634 (schedule_generic_sys_task), OTP-29.1.1.
fn schedule_tier2_task(
    esdp: &crate::ErtsSchedulerData,
    pid: crate::Pid,
    ty: crate::signals::ErtsProcSysTaskType,
) -> bool {
    crate::schedule_generic_sys_task(esdp, pid, None, || {
        crate::SysTask::new_generic(ty, [arinsal_term::Term::NIL; 2])
    })
}

/// The resume scan finished: its regions are unpublished and freed, and the next scan starts
/// for regions queued meanwhile.
fn tier2_resume_scan_done(esdp: &crate::ErtsSchedulerData, done: arinsal_tier2_rt::ScanDone) {
    if done.next {
        schedule_tier2_resume_scan(esdp);
    }
    tier2_queue_unpublish(done.memories);
}

/// `ERTS_PSTT_TIER2_RESUME_SCAN` on the code purger: walks the process table from where the
/// last step stopped, one process per reduction up to `in_reds`, as `erts_ptab_list` walks it
/// for `processes/0` in chunks charged to the caller. The purger moves its own `c_p->i`; every
/// other process gets `ERTS_PSTT_TIER2_RESUME_CHECK` to move its own, as the purger has each
/// process check its own code (`ERTS_PSTT_CPC`). A process that exits before the task runs
/// is done with it. Returns the reductions used and whether the walk is over; if not, the
/// caller queues the task again.
// Port of erts/emulator/beam/erl_ptab.c (ptab_list_bif_engine: INSPECTING_TABLE, the table
// walked a chunk at a time between yields) and beam_bif_load.c (erts_check_process_code,
// requested per process by the purger), OTP-29.1.1.
pub(crate) fn tier2_resume_scan(
    c_p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    in_reds: i32,
) -> (i32, bool) {
    let tier2 = erts_tier2();
    let Some(step) = tier2.region_table.resume_scan_step() else {
        return (1, true);
    };
    let me = c_p.proc_ptr().process() as *const crate::Process;
    let max = in_reds.max(1) as usize;
    let mut visited = 0;
    let mut own = false;
    let end = crate::erl_process::erts_proc().erts_ptab_max();
    let next = crate::erl_process::proc_tab_with_slot_range_limit(step.slot, end, max, |rp| {
        visited += 1;
        if std::ptr::eq(&**rp, me) {
            own = true;
            return;
        }
        tier2.region_table.resume_scan_ask();
        let asked = schedule_tier2_task(
            esdp,
            rp.pid(),
            crate::signals::ErtsProcSysTaskType::Tier2ResumeCheck,
        );
        if !asked {
            // An exiting process runs no module code any more.
            let done = tier2.region_table.resume_scan_checked();
            debug_assert!(done.is_none(), "the walk goes on");
        }
    });
    if own {
        tier2_redirect_resumed(c_p, &step.spans);
    }
    let walked = (next < end).then_some(next);
    let done = tier2.region_table.resume_scan_walked(walked);
    let over = walked.is_none();
    if let Some(done) = done {
        tier2_resume_scan_done(esdp, done);
    }
    (visited.max(1), over)
}

/// `ERTS_PSTT_TIER2_RESUME_CHECK`: the process moves its own `c_p->i` out of the regions of
/// the resume scan, from its own system task as `ERTS_PSTT_CPC` checks its own code.
// Port of erts/emulator/beam/erl_process.c (execute_sys_tasks: ERTS_PSTT_CPC), OTP-29.1.1.
pub(crate) fn tier2_resume_check(c_p: &mut crate::CP<'_>, esdp: &crate::ErtsSchedulerData) {
    let tier2 = erts_tier2();
    tier2_redirect_resumed(c_p, &tier2.region_table.resume_scan_spans());
    tier2_resume_checked(esdp);
}

/// A process the resume scan asked has checked itself, or exited with the task queued
/// (`cleanup_sys_tasks`): an exiting process runs no module code any more.
pub(crate) fn tier2_resume_checked(esdp: &crate::ErtsSchedulerData) {
    if let Some(done) = erts_tier2().region_table.resume_scan_checked() {
        tier2_resume_scan_done(esdp, done);
    }
}

/// Misc-aux job: seizes `CODE_MOD_PERMISSION`, which keeps any region staging from copying the
/// active ranges meanwhile, ends the PC range of each queued region, and frees the memory with
/// its map after a thread-progress round. No process holds a PC in the region after the round
/// and the resume scan that queued it, as none holds one in purged code after
/// `check_process_code` and the purge barrier; a lookup that found the range before its end was
/// stored (`find_region` reads the ranges without a lock) has finished after the next round.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_purge_module_2, complete:
// erts_remove_from_ranges, then the code freed, under the code modification permission),
// OTP-29.1.1.
fn tier2_unpublish_aux(_: *mut std::ffi::c_void) {
    if !crate::code_ix::try_seize_code_mod_permission_aux(tier2_unpublish_aux, tier2_aux_arg()) {
        return;
    }
    let tier2 = erts_tier2();
    let memories = tier2.region_table.take_unpublish();
    for memory in &memories {
        let span = memory.pc_span().expect("an installed region's map");
        crate::beam_ranges::erts_tier2_remove_from_ranges(span.start);
    }
    crate::code_ix::release_code_mod_permission();
    for memory in memories {
        retire_region_memory(arinsal_tier2_rt::Retired::Unpublished { memory });
    }
    if tier2.region_table.unpublish_done() {
        crate::code_ix::raw::schedule_code_mod_aux(1, tier2_unpublish_aux, tier2_aux_arg());
    }
}

/// The purge of a module instance: its regions leave the
/// published region ranges, as the purge's `erts_remove_from_ranges` ends the module's, and
/// their memory is freed after a thread-progress round, when no lookup that found a range
/// before its end was stored still reads its PC map. The caller holds `CODE_MOD_PERMISSION` and
/// the old-code write lock, after `check_process_code` and the purge barrier.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_purge_module_2, complete:
// erts_remove_from_ranges, beamasm_purge_module), OTP-29.1.1.
pub(crate) fn erts_tier2_purge(instance: &ModuleInstance) {
    let tier2 = erts_tier2();
    let source = instance.tier2_source();
    let purged = tier2.region_table.remove_module(&source.functions);
    if !purged.is_empty() {
        tier2.unlinks[arinsal_tier2_rt::UnlinkCause::Purge as usize]
            .fetch_add(purged.len() as u64, Ordering::Relaxed);
    }
    for region in purged {
        let memory = region.memory;
        if let Some(span) = memory.pc_span() {
            crate::beam_ranges::erts_tier2_remove_from_ranges(span.start);
        }
        retire_region_memory(arinsal_tier2_rt::Retired::Unpublished { memory });
    }
}

/// Unlinks any tier-2 region installed for the function whose `ErtsCodeInfo` is at `code_info`
/// when the caller already holds `CODE_MOD_PERMISSION` and has unsealed `instance`: the table
/// entry goes, `erts_asm_bp_unlink_region` stores the erts prologue word back and clears the
/// flag byte, and the region memory is freed after thread progress. The caller sets its own flag
/// after this, so the trampoline dispatches on that flag alone, as in erts.
// Port of erts/emulator/beam/jit/beam_asm.h (erts_asm_bp_unset_flag) as erl_nif.c
// (load_nif_2nd_finisher) uses it, OTP-29.1.1.
pub(crate) fn erts_tier2_unlink_unsealed(
    change: &crate::code_ix::CodeChange,
    instance: &ModuleInstance,
    code_info: usize,
    cause: arinsal_tier2_rt::UnlinkCause,
) -> bool {
    let tier2 = erts_tier2();
    if tier2.region_table.is_empty() {
        return false;
    }
    let Some(entry) = tier2
        .region_table
        .remove(&tier2_function(instance, code_info))
    else {
        return false;
    };
    instance.erts_asm_bp_unlink_region(change, code_info, entry.prologue);
    tier2.unlinks[cause as usize].fetch_add(1, Ordering::Relaxed);
    let mut memory = entry.memory;
    if entry.resume_points.is_empty() {
        retire_region_memory(arinsal_tier2_rt::Retired::Region {
            memory,
            trap: entry.trap,
        });
    } else {
        // A process scheduled out at a resume point continues in the baseline from now on: each
        // point becomes a jump to the instruction it stands for. The stores are made in the
        // caller's unseal of `instance`, which is the access of this thread to all code memory
        // where that is one switch per thread: the caller still stores its own flag into the
        // module after this, and seals then.
        for point in &entry.resume_points {
            let at = memory.rx_addr() + point.region_offset as usize;
            let word = arinsal_beamasm::tier2_exit::tier2_resume_patch(
                at,
                entry.code_hdr + point.baseline_offset as usize,
            )
            .expect("region placed in its module's window");
            super::raw::store_region_word(change, &mut memory, point.region_offset as usize, word);
        }
        memory.flush_icache();
        retire_region_memory(arinsal_tier2_rt::Retired::Resumable {
            memory,
            trap: entry.trap,
        });
    }
    true
}

/// Scheduler misc-aux job of an exit storm: seizes `CODE_MOD_PERMISSION`, unlinks each queued
/// region that is still the one installed (the unlink path of a breakpoint: flag cleared, entry
/// removed, memory and counters retired after thread progress), and queues the recompiles.
// Anchors: HotSpot `share/runtime/deoptimization.cpp` (uncommon_trap_inner: make_not_entrant,
// then reprofile and recompile without the failing speculation, or none past the limit);
// erts/emulator/beam/erl_nif.c (load_nif_2nd_finisher: seize the permission from aux work,
// re-check, modify code), OTP-29.1.1.
fn tier2_storm_aux(_: *mut std::ffi::c_void) {
    if !crate::code_ix::try_seize_code_mod_permission_aux(tier2_storm_aux, tier2_aux_arg()) {
        return;
    }
    let tier2 = erts_tier2();
    let storms = tier2.region_table.take_storms();
    let recompiles = if storms.is_empty() {
        Vec::new()
    } else {
        crate::code_ix::erts_change_running_code(|change| tier2_unlink_storms(change, storms))
    };
    crate::code_ix::release_code_mod_permission();
    for request in recompiles {
        tier2.compile_queue.enqueue(request);
    }
    if tier2.region_table.storms_done() {
        crate::code_ix::raw::schedule_code_mod_aux(1, tier2_storm_aux, tier2_aux_arg());
    }
}

/// Unlinks the regions of `storms`, given as `(code_info, region_entry)`, and returns the compiles
/// that replace them: a function is recompiled with less speculation, or left baseline.
fn tier2_unlink_storms(
    change: &crate::code_ix::CodeChange,
    storms: Vec<(usize, usize)>,
) -> Vec<CompileRequest> {
    let tier2 = erts_tier2();
    let code_ix = erts_active_code_ix();
    // `prepare_on_load` can move an instance into the old slot before it needs mod permission.
    // Port of erts/emulator/beam/beam_bif_load.c (erts_internal_purge_module_2), OTP-29.1.1.
    let _old_code = erts_rlock_old_code(code_ix);
    let mut recompiles = Vec::new();
    for (ci, region_entry) in storms {
        // Removing the region cancels the queued work before purge can free its code info.
        let mfa = crate::natives::raw::code_info(ci).mfa;
        let Some((module, instance)) = mfa.module.as_atom().and_then(|module| {
            let code_hdr = crate::beam_ranges::erts_lookup_code_index(ci)?.0;
            Some((
                module,
                find_instance_by_code_hdr(module, code_hdr, code_ix)?,
            ))
        }) else {
            continue;
        };
        let function = tier2_function(instance, ci);
        let Some(speculation) = tier2
            .region_table
            .installed_speculation(&function, region_entry)
        else {
            continue;
        };
        instance.erts_unseal_module();
        erts_tier2_unlink_unsealed(
            change,
            instance,
            ci,
            arinsal_tier2_rt::UnlinkCause::ExitStorm,
        );
        instance.erts_seal_module();
        // Its samples must not request a speculating compile again.
        let index = function.index as u32;
        function.requested();
        if let Some(level) = speculation.after_storm() {
            let mut request = compile_request(module, instance, index);
            request.lowered.push((index, level));
            recompiles.push(request);
        } else {
            tier2.record_skip(SkipReason::ExitStorm);
        }
    }
    recompiles
}

/// `erts_debug:get_internal_state({tier2_image, Module})`: replays the current instance of
/// `module` and compares the replayed functions and code end with the installed ones. In a module
/// that may load NIFs it also checks that no Erlang body begins inside the bytes `load_nif` writes
/// (docs/runtime/code-changes.md).
/// `Ok((functions, instructions, replay nanoseconds))`; `Err(None)` when the module has no
/// current instance, `Err(Some(text))` on a difference.
pub(crate) fn erts_tier2_check_image(module: Atom) -> Result<(usize, usize, u64), Option<String>> {
    let code_ix = erts_active_code_ix();
    let _old_code = erts_rlock_old_code(code_ix);
    let instance = erts_get_module(&module, code_ix)
        .and_then(|module| module.curr())
        .ok_or(None)?;
    let source = instance.tier2_source();
    let code_hdr = instance.code_hdr();
    let offsets = installed_offsets(instance);
    let start = std::time::Instant::now();
    let coverage = CoverageMode::from_word(hdr::code_header_coverage_mode(code_hdr));
    let replayed = arinsal_tier2::image::ReplayedModule::new(
        jit(),
        &source.replay,
        *hdr::code_header_chunks(code_hdr).md5,
        line_breakpoints(code_hdr),
        coverage,
        None,
    );
    let may_load_nif = replayed.stp.may_load_nif();
    let image = replayed.image;
    let nanos = start.elapsed().as_nanos() as u64;
    let replayed = image
        .functions
        .iter()
        .map(|function| function.code_info)
        .chain([image.code_end]);
    if !replayed.clone().eq(offsets.iter().copied()) {
        return Err(Some(format!(
            "replayed {:?}, installed {:?}",
            replayed.collect::<Vec<_>>(),
            offsets
        )));
    }
    // The replay reproduces the installed code, so its layout is the installed one.
    let function_coverage = matches!(
        coverage,
        CoverageMode::Function | CoverageMode::FunctionCounters
    );
    if may_load_nif && let Some(fault) = image.body_under_call_nif(function_coverage) {
        return Err(Some(fault));
    }
    Ok((image.functions.len(), image.ops.len(), nanos))
}

/// The installed terms of every literal of the instance at `code_hdr`, taken from its literal
/// area (`code_hdr->literal_area`), which owns them until purge.
// Port of erts/emulator/beam/global.h (ErtsLiteralArea) and beam_code.h
// (BeamCodeHeader.literal_area), OTP-29.1.1.
fn module_literals(
    literals: &[(i64, arinsal_tier2_rt::ModuleLiteral)],
    code_hdr: usize,
) -> Vec<(i64, u64)> {
    let (start, _) = crate::code_ix::raw::code_header_literal_area_range(code_hdr);
    literals
        .iter()
        .map(|&(index, literal)| (index, literal.term(start)))
        .collect()
}

/// Returns whether `{module, function, arity}` currently has a tier-2 region in the
/// region state that its `ErtsCodeInfo` publishes (`ERTS_ASM_BP_FLAG_TIER2`).
pub(crate) fn erts_tier2_is_installed_mfa(
    module: Atom,
    function: Atom,
    arity: usize,
) -> Option<bool> {
    let code_ix = erts_active_code_ix();
    let _old_code = erts_rlock_old_code(code_ix);
    let instance = erts_get_module(&module, code_ix).and_then(|entry| entry.curr())?;
    let ci =
        hdr::code_header_functions(instance.code_hdr())[function_index(instance, function, arity)?];
    Some(
        tier2_installed(instance, ci)
            && instance.erts_asm_bp_get_flags(ci)
                == arinsal_beamasm::common::beam_asm_h::ERTS_ASM_BP_FLAG_TIER2,
    )
}

/// Live region memory, table, and IR-skip statistics
/// `(allocations, bytes, table_len, retired_len, skip_counts)`.
pub(crate) fn erts_tier2_region_stats() -> (
    u64,
    u64,
    usize,
    usize,
    [u64; arinsal_tier2_rt::SKIP_REASONS.len()],
) {
    let tier2 = erts_tier2();
    (
        tier2.regions.allocations(),
        tier2.regions.bytes(),
        tier2.region_table.len(),
        tier2.region_table.retired_len(),
        tier2.skip_counts(),
    )
}

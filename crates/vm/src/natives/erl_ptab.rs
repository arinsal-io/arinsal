//! `erlang:processes/0`, `erlang:ports/0`, and their hidden continuation export.
//!
//! Port of erts/emulator/beam/erl_ptab.c (erts_ptab_list, ptab_list_bif_engine,
//! ptab_list_continue), OTP-29.1.1. Each invocation keeps its table walk in a magic binary and
//! resumes through the ordinary `erlang:ptab_list_continue/2` bif_table export.

use crate::bif_table::{bif_args, set_bif_arg};
use crate::bif_traps::TrapContext;
use crate::erl_process::raw::PtabListArray;
use crate::natives::bif::{bif_badarg, bif_system_limit, bif_trap_export};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{MagicBin, Term, TermBuilder, TermError};

static PTAB_LIST_CONTINUE_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();

/// Initialize the ptab module's hidden continuation export.
// Port of erts/emulator/beam/erl_ptab.c:1319 (`erts_init_ptab`), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_hidden_export(
        &PTAB_LIST_CONTINUE_EXPORT,
        "erlang",
        "ptab_list_continue",
        2,
        crate::bif_table::bif!(ptab_list_continue_2),
    );
}

fn ptab_list_continue_export() -> &'static arinsal_term::ExportEntry {
    PTAB_LIST_CONTINUE_EXPORT
        .get()
        .expect("ptab_list_continue_export initialized by erl_init")
}
const ERTS_PTAB_LIST_STATE_SIZE: usize = 64;
/// `ERTS_PTAB_LIST_BIF_TAB_CHUNK_SIZE`.
pub(crate) const CHUNK_SIZE: u32 = 1000;
const INDICES_PER_RED: u32 = 25;
const MIN_START_REDS: u32 = CHUNK_SIZE / INDICES_PER_RED;
const CONSES_PER_RED: usize = 75;
const MAX_DELETED_REDS: u32 = CHUNK_SIZE / INDICES_PER_RED;
/// `ERTS_PTAB_LIST_BIF_TAB_FREE_DELETED_REDS`.
const TAB_FREE_DELETED_REDS: u32 = 1;
/// `ERTS_PTAB_LIST_BIF_INSPECT_DELETED_PER_RED`.
const INSPECT_DELETED_PER_RED: u32 = 10;
/// `ERTS_PTAB_LIST_BIF_DEBUGLEVEL`.
const DEBUGLEVEL: u32 = 0;

/// `ptab->list.data.chunks`: the table chunks a list BIF inspects, fixed by the table size.
// Port of erts/emulator/beam/erl_ptab.c:468 (erts_ptab_init_table), OTP-29.1.1.
fn list_chunks(max: u32) -> u32 {
    (max - 1) / CHUNK_SIZE + 1
}

/// `erts_debug:get_internal_state(processes_bif_info)` on `erts_proc`.
// Port of erts/emulator/beam/erl_ptab.c:1577 (erts_debug_ptab_list_bif_info), OTP-29.1.1.
pub(crate) fn erts_debug_ptab_list_bif_info(p: &mut crate::CP<'_>) -> Term {
    let chunks = list_chunks(arinsal_term::ptab::process_table_layout().max());
    let elements = [
        crate::atom_cache::put("ptab_list_bif_info"),
        Term::make_small(i64::from(MIN_START_REDS)),
        Term::make_small(i64::from(chunks)),
        Term::make_small(i64::from(CHUNK_SIZE)),
        Term::make_small(i64::from(INDICES_PER_RED)),
        Term::make_small(i64::from(TAB_FREE_DELETED_REDS)),
        Term::make_small(i64::from(INSPECT_DELETED_PER_RED)),
        Term::make_small(i64::from(MAX_DELETED_REDS)),
        Term::make_small(CONSES_PER_RED as i64),
        Term::make_small(i64::from(DEBUGLEVEL)),
    ];
    let mut hp = arinsal_term::HeapReservation::new(p.heap_mut(), elements.len() + 1);
    let res = TermBuilder::new(&mut hp)
        .tuple(&elements)
        .expect("10-tuple arity fits");
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PtabListBifState {
    Initializing,
    InspectingTable,
    InspectingDeleted,
    BuildingResult,
    ReturnResult,
}

enum PtabListTable {
    Processes,
    Ports,
}

enum PtabListSnapshot {
    Processes(crate::PtabListSnapshot),
    Ports(crate::port::PortPtabListSnapshot),
}

/// Per-call `ErtsPTabListBifData` stored in the trapping magic binary.
struct PtabListBifData {
    ptab: Option<PtabListTable>,
    state: PtabListBifState,
    snapshot: Option<PtabListSnapshot>,
    /// `ptlbdp->chunk` (`ERTS_ALC_T_PTAB_LIST_CNKI`), allocated in `INITIALIZING`.
    chunk: Option<PtabListArray<u64>>,
    tix: u32,
    /// `ptlbdp->pid` (`ERTS_ALC_T_PTAB_LIST_PIDS`) of `pid_sz` entries; its length is `pid_ix`.
    pid: Option<PtabListArray<Term>>,
}

impl PtabListBifData {
    fn new(ptab: PtabListTable) -> Self {
        Self {
            ptab: Some(ptab),
            state: PtabListBifState::Initializing,
            snapshot: None,
            chunk: None,
            tix: 0,
            pid: None,
        }
    }

    fn table_max(&self) -> u32 {
        match self.ptab.as_ref().expect("active ptab list owns its table") {
            PtabListTable::Processes => arinsal_term::ptab::process_table_layout().max(),
            PtabListTable::Ports => crate::port::erts_port().table_size(),
        }
    }

    /// Initialize the table state and inspect chunk zero without releasing its list lock.
    // Port of erts/emulator/beam/erl_ptab.c (ptab_list_bif_engine, INITIALIZING), OTP-29.1.1.
    fn initialize(&mut self) -> u32 {
        let table_max = self.table_max();
        let end = table_max.min(CHUNK_SIZE);
        let chunk_count = list_chunks(table_max) as usize;
        let mut chunk = PtabListArray::filled(ErtsAlcType::PTAB_LIST_CNKI, chunk_count, 0);
        let track_deletions = chunk_count > 1;
        let pid = std::cell::RefCell::new(None::<PtabListArray<Term>>);
        let alloc_pids = |count: usize| {
            *pid.borrow_mut() = Some(PtabListArray::new(ErtsAlcType::PTAB_LIST_PIDS, count));
        };
        let push = |term: Term| {
            pid.borrow_mut()
                .as_mut()
                .expect("pid array allocated before the scan")
                .push(term);
        };

        let (snapshot, invocation_interval) =
            match self.ptab.as_ref().expect("active ptab list owns its table") {
                PtabListTable::Processes => {
                    let (snapshot, interval) = crate::erl_process::erts_proc()
                        .begin_ptab_list_chunk(end, track_deletions, alloc_pids, |process_id| {
                            if let Some(term) = process_id.to_term() {
                                push(term);
                            }
                        });
                    (PtabListSnapshot::Processes(snapshot), interval)
                }
                PtabListTable::Ports => {
                    let (snapshot, interval) = crate::port::erts_port().begin_ptab_list_chunk(
                        end,
                        track_deletions,
                        alloc_pids,
                        push,
                    );
                    (PtabListSnapshot::Ports(snapshot), interval)
                }
            };

        chunk.as_mut_slice()[0] = invocation_interval;
        self.chunk = Some(chunk);
        self.pid = pid.into_inner();
        self.tix = end;
        self.snapshot = Some(snapshot);
        self.state = if chunk_count == 1 {
            PtabListBifState::BuildingResult
        } else {
            PtabListBifState::InspectingTable
        };
        end / INDICES_PER_RED
    }

    /// Inspect the next full table chunk under the table's list lock.
    // Port of erts/emulator/beam/erl_ptab.c (ptab_list_bif_engine, INSPECTING_TABLE), OTP-29.1.1.
    fn inspect_table_chunk(&mut self, end: u32) -> u32 {
        let first = self.tix;
        let chunk_index = (first / CHUNK_SIZE) as usize;
        let pid = self
            .pid
            .as_mut()
            .expect("pid array allocated in INITIALIZING");
        let interval = match (
            self.ptab.as_ref().expect("active ptab list owns its table"),
            self.snapshot.as_ref().unwrap(),
        ) {
            (PtabListTable::Processes, PtabListSnapshot::Processes(snapshot)) => snapshot
                .scan_chunk_with(first, end, |process_id| {
                    if let Some(term) = process_id.to_term() {
                        pid.push(term);
                    }
                }),
            (PtabListTable::Ports, PtabListSnapshot::Ports(snapshot)) => {
                snapshot.scan_chunk_with(first, end, |id| pid.push(id))
            }
            _ => unreachable!("ptab list table and snapshot kinds match"),
        };
        self.chunk
            .as_mut()
            .expect("chunk array allocated in INITIALIZING")
            .as_mut_slice()[chunk_index] = interval;
        self.tix = end;
        let table_max = self.table_max();
        if end == table_max {
            self.state = PtabListBifState::InspectingDeleted;
        }
        (end - first) / INDICES_PER_RED
    }

    /// Reconcile elements deleted between their table chunk's interval and the scan.
    // Port of erts/emulator/beam/erl_ptab.c (ptab_list_bif_engine, INSPECTING_DELETED), OTP-29.1.1.
    fn inspect_deleted(&mut self, max_reds: u32) -> (u32, bool) {
        let chunks = self
            .chunk
            .as_ref()
            .expect("chunk array allocated in INITIALIZING")
            .as_slice();
        let pid = self
            .pid
            .as_mut()
            .expect("pid array allocated in INITIALIZING");
        let (spent, done) = match self.snapshot.as_mut().unwrap() {
            PtabListSnapshot::Processes(snapshot) => {
                snapshot.inspect_deleted_with(chunks, max_reds, |process_id| {
                    if let Some(term) = process_id.to_term() {
                        pid.push(term);
                    }
                })
            }
            PtabListSnapshot::Ports(snapshot) => {
                snapshot.inspect_deleted_with(chunks, max_reds, |id| pid.push(id))
            }
        };
        if done {
            self.state = PtabListBifState::BuildingResult;
        }
        (spent, done)
    }
}

arinsal_term::magic_payload!(TrapContext<PtabListBifData> => cleanup_ptab_list_bif_data);

/// `processes/0`.
// Port of erts/emulator/beam/bif.c (processes_0), OTP-29.1.1.
pub(crate) extern "C" fn processes_0(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    ptab_list(c_p, reg, i, true)
}

/// `ports/0`.
// Port of erts/emulator/beam/bif.c (ports_0), OTP-29.1.1.
pub(crate) extern "C" fn ports_0(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    ptab_list(c_p, reg, i, false)
}

/// `erlang:ptab_list_continue/2`.
// Port of erts/emulator/beam/erl_ptab.c (ptab_list_continue), OTP-29.1.1.
pub(crate) extern "C" fn ptab_list_continue_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [mut accumulator, mut magic_ref] = bif_args::<2>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    let reds_left = p.heap().abi.fcalls.max(0) as u32;
    let result = magic_ref.with_magic_payload_mut::<TrapContext<PtabListBifData>, _>(|state| {
        let state = &mut state.0;
        ptab_list_bif_engine(p, state, &mut accumulator, Some(&mut magic_ref), reds_left)
    });
    let Some(result) = result else {
        return fail(c_p, TermError::BadArg);
    };
    set_bif_arg(reg, 0, accumulator);
    set_bif_arg(reg, 1, magic_ref);
    let done = match result {
        Ok(done) => done,
        Err(error) => {
            return fail(c_p, error);
        }
    };
    if done {
        return crate::native_hooks::raw(accumulator);
    }

    crate::bif_traps::vbump_all_reds(p);
    bif_trap_export(p, ptab_list_continue_export(), &[accumulator, magic_ref])
}

fn ptab_list(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64, processes: bool) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let reds_left = p.heap().abi.fcalls.max(0) as u32;

    let ptab = if processes {
        PtabListTable::Processes
    } else {
        PtabListTable::Ports
    };
    let state = MagicBin::with_erts_payload_size_and_refn(
        TrapContext::new(PtabListBifData::new(ptab)),
        ERTS_PTAB_LIST_STATE_SIZE,
        crate::unique::next_ref_words(),
    );
    let mut accumulator = Term::NIL;
    let done = if reds_left < MIN_START_REDS {
        false
    } else {
        match run_state(p, &state, &mut accumulator, reds_left) {
            Ok(done) => done,
            Err(error) => return fail(c_p, error),
        }
    };
    if done {
        return crate::native_hooks::raw(accumulator);
    }

    let magic_ref =
        TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).magic_ref(MagicBin::clone(&state));
    crate::bif_traps::vbump_all_reds(p);
    set_bif_arg(reg, 0, accumulator);
    bif_trap_export(p, ptab_list_continue_export(), &[accumulator, magic_ref])
}

fn run_state(
    p: &mut crate::CP<'_>,
    state: &MagicBin,
    accumulator: &mut Term,
    reds_left: u32,
) -> Result<bool, TermError> {
    state
        .with_payload_mut::<TrapContext<PtabListBifData>, _>(|state| {
            ptab_list_bif_engine(p, &mut state.0, accumulator, None, reds_left)
        })
        .ok_or(TermError::BadArg)?
}

// Port of erts/emulator/beam/erl_ptab.c (ptab_list_bif_engine), OTP-29.1.1.
fn ptab_list_bif_engine(
    p: &mut crate::CP<'_>,
    state: &mut PtabListBifData,
    accumulator: &mut Term,
    magic_ref: Option<&mut Term>,
    reds_left: u32,
) -> Result<bool, TermError> {
    let mut magic_ref = magic_ref;
    let mut have_reds = reds_left;
    let mut charged_reds = 0_u32;
    let mut first_iteration = true;

    loop {
        if !first_iteration && have_reds == 0 && state.state != PtabListBifState::ReturnResult {
            break;
        }
        first_iteration = false;

        let reds = match state.state {
            PtabListBifState::Initializing => state.initialize(),
            PtabListBifState::InspectingTable => {
                let first = state.tix;
                let end = first.saturating_add(CHUNK_SIZE).min(state.table_max());
                let chunk_reds = (end - first) / INDICES_PER_RED;
                if charged_reds != 0 && chunk_reds > have_reds {
                    break;
                }
                state.inspect_table_chunk(end)
            }
            PtabListBifState::InspectingDeleted => {
                let (reds, done) = state.inspect_deleted(have_reds.min(MAX_DELETED_REDS));
                if done {
                    state.state = PtabListBifState::BuildingResult;
                }
                reds
            }
            PtabListBifState::BuildingResult => {
                let (done, reds) = build_ptab_result(
                    p,
                    state
                        .pid
                        .as_mut()
                        .expect("pid array allocated in INITIALIZING"),
                    accumulator,
                    magic_ref.as_deref_mut(),
                    have_reds,
                )?;
                if done {
                    state.state = PtabListBifState::ReturnResult;
                }
                reds
            }
            PtabListBifState::ReturnResult => {
                state.snapshot.take();
                state.pid = None;
                state.chunk = None;
                state.tix = 0;
                state.ptab.take();
                crate::natives::bif::bump_reds(p, charged_reds.min(i32::MAX as u32) as i32);
                return Ok(true);
            }
        };

        have_reds = have_reds.saturating_sub(reds);
        charged_reds = charged_reds.saturating_add(reds);
        if state.state == PtabListBifState::InspectingTable {
            let next_len = (state.table_max() - state.tix).min(CHUNK_SIZE);
            let next_reds = next_len / INDICES_PER_RED;
            if next_reds > have_reds {
                have_reds = 0;
            }
        }
    }
    crate::natives::bif::bump_reds(p, charged_reds.min(i32::MAX as u32) as i32);
    Ok(false)
}

/// Builds result cons cells from highest table indexes to lowest, as `ptab_list_bif_engine` does.
// Port of erts/emulator/beam/erl_ptab.c (BUILDING_RESULT), OTP-29.1.1.
fn build_ptab_result(
    p: &mut crate::CP<'_>,
    terms: &mut PtabListArray<Term>,
    accumulator: &mut Term,
    magic_ref: Option<&mut Term>,
    reds_left: u32,
) -> Result<(bool, u32), TermError> {
    let conses = terms
        .len()
        .min((reds_left as usize).saturating_mul(CONSES_PER_RED));
    if conses == 0 {
        return Ok((terms.len() == 0, 0));
    }
    let mut objv = [
        *accumulator,
        magic_ref.as_deref().copied().unwrap_or(Term::NIL),
    ];
    let live = if magic_ref.is_some() { 2 } else { 1 };
    p.ensure_objv(conses.saturating_mul(2), &mut objv[..live]);
    *accumulator = objv[0];
    if let Some(magic_ref) = magic_ref {
        *magic_ref = objv[1];
    }
    let start = terms.len() - conses;
    let built = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
        .reserve_cons_list(conses)
        .prepend_exact_with_tail(
            terms.as_slice()[start..].iter().rev().copied(),
            *accumulator,
        );
    // `pid_ix = min_ix`; unless done, `pid_sz = min_ix` and the array is reallocated.
    if start != 0 {
        terms.shrink(start);
    }
    *accumulator = built;
    Ok((start == 0, (conses / CONSES_PER_RED) as u32))
}

#[cold]
#[inline(never)]
fn fail(c_p: *mut ProcessHeader, error: TermError) -> u64 {
    match error {
        TermError::SystemLimit => bif_system_limit(c_p),
        _ => bif_badarg(c_p),
    }
}

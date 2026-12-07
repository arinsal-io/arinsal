//! Typed ERTS allocations with pointer-stable ownership.
// Port of erts/emulator/beam/erl_alloc.c and erl_alloc.h, OTP-29.1.1.

use crate::alloc_util::{AllocError, CarrierPool, Strategy};
use crate::instances::{InstanceAllocation, NOT_FIX, ThreadSpecificAllocators};
use crate::raw::WordView;
use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

/// `BIN_FLAG_MAGIC` (`erl_binary.h`).
pub const BIN_FLAG_MAGIC: u64 = 1 << 0;

/// `BIN_FLAG_DRV` (`erl_binary.h`).
pub const BIN_FLAG_DRV: u64 = 1 << 1;

/// The packed allocator, class and type number generated from `erl_alloc.types`.
// Port of erts/emulator/utils/make_alloc_types (ErtsAlcType_t), OTP-29.1.1.
#[repr(transparent)]
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct ErtsAlcType(u32);

impl std::fmt::Debug for ErtsAlcType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ErtsAlcType").field(&self.name()).finish()
    }
}

// Port of erts/emulator/utils/make_alloc_types (ERTS_ALC_T2A, ERTS_ALC_T2N and erts_alc_n2t),
// OTP-29.1.1 with BeamAsm enabled.
const ALC_A_MASK: u32 = 0xf;
const ALC_N_SHIFT: u32 = 7;
const ALC_N_MASK: u32 = 0xff;
const ALC_TYPES_BY_NUMBER: [Option<&crate::types::AllocationType>; ALC_N_MASK as usize + 1] = {
    let mut by_number = [None; ALC_N_MASK as usize + 1];
    let mut i = 0;
    while i < crate::types::ALLOCATION_TYPES.len() {
        let entry = &crate::types::ALLOCATION_TYPES[i];
        by_number[ErtsAlcType(entry.value).type_index()] = Some(entry);
        i += 1;
    }
    by_number
};

// Port of erts/emulator/beam/erl_alloc.h (ERTS_ALC_NO_FIXED_SIZES), OTP-29.1.1.
const ALC_N_MIN_A_FIXED_SIZE: usize = ErtsAlcType::PROC.type_index();
const ALC_N_MAX_A_FIXED_SIZE: usize = ErtsAlcType::named("NIF_SEL_D_STATE").type_index();
/// Number of entries in an allocator's fixed-size list table.
pub(crate) const ALC_NO_FIXED_SIZES: usize = ALC_N_MAX_A_FIXED_SIZE - ALC_N_MIN_A_FIXED_SIZE + 1;

const fn same_type_name(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Fixed allocation size of an `ErtsMagicBinary` with an `ErtsMagicIndirectionWord`.
// Port of erts/emulator/beam/erl_alloc.c (erts_alloc_init), OTP-29.1.1.
pub const MAGIC_INDIRECTION_SIZE: usize = 8 * std::mem::size_of::<usize>();

/// Fixed allocation size of `ErtsMonitorDataHeap` on the 64-bit emulator.
// Port of erts/emulator/beam/erl_alloc.c (erts_alloc_init), OTP-29.1.1.
pub const MONITOR_SIZE: usize = 144;

impl ErtsAlcType {
    /// `ERTS_ALC_T_UNDEF` for direct use of a standalone alloc_util instance.
    pub(crate) const UNDEF: Self = Self::named("UNDEF");
    /// Process young heap (`ERTS_ALC_T_HEAP`).
    pub const HEAP: Self = Self::named("HEAP");
    /// Saved X registers beyond a process's inline array (`ERTS_ALC_T_ARG_REG`).
    pub const ARG_REG: Self = Self::named("ARG_REG");
    /// Process old heap (`ERTS_ALC_T_OLD_HEAP`).
    pub const OLD_HEAP: Self = Self::named("OLD_HEAP");
    /// Process dictionary (`ERTS_ALC_T_PROC_DICT`).
    pub const PROC_DICT: Self = Self::named("PROC_DICT");
    /// Registered process or port entry (`ERTS_ALC_T_REG_PROC`).
    pub const REG_PROC: Self = Self::named("REG_PROC");
    /// Registered-name hash bucket array (`ERTS_ALC_T_REG_TABLE`).
    pub const REG_TABLE: Self = Self::named("REG_TABLE");
    /// Short-lived emulator debugging data (`ERTS_ALC_T_DEBUG`).
    pub const DEBUG: Self = Self::named("DEBUG");
    /// Standard ethread allocations (`ERTS_ALC_T_ETHR_STD`).
    pub(crate) const ETHR_STD: Self = Self::named("ETHR_STD");
    /// Short-lived ethread allocations (`ERTS_ALC_T_ETHR_SL`).
    pub(crate) const ETHR_SL: Self = Self::named("ETHR_SL");
    /// Long-lived ethread allocations (`ERTS_ALC_T_ETHR_LL`).
    pub(crate) const ETHR_LL: Self = Self::named("ETHR_LL");
    /// Run queue balance and comparison arrays (`ERTS_ALC_T_RUNQ_BLNS`).
    pub const RUNQ_BLNS: Self = Self::named("RUNQ_BLNS");
    /// Permanent normal and dirty run queues (`ERTS_ALC_T_RUNQS`).
    pub const RUNQS: Self = Self::named("RUNQS");
    /// Permanent scheduler migration-path pool (`ERTS_ALC_T_LL_MPATHS`).
    pub const LL_MPATHS: Self = Self::named("LL_MPATHS");
    /// Scheduler migration paths allocated when the pool is empty (`ERTS_ALC_T_SL_MPATHS`).
    pub const SL_MPATHS: Self = Self::named("SL_MPATHS");
    /// Short-lived waiters for a code permission (`ERTS_ALC_T_CODE_IX_LOCK_Q`).
    pub const CODE_IX_LOCK_Q: Self = Self::named("CODE_IX_LOCK_Q");
    /// Prepared module code and loader tables (`ERTS_ALC_T_PREPARED_CODE`, erl_alloc.types),
    /// served by sl_alloc.
    pub const PREPARED_CODE: Self = Self::named("PREPARED_CODE");
    /// The loader's generic operation blocks (`ERTS_ALC_T_LOADER_TMP`, erl_alloc.types),
    /// served by temp_alloc.
    pub const LOADER_TMP: Self = Self::named("LOADER_TMP");
    /// The coverage tables of a module's code header (`ERTS_ALC_T_CODE_COVERAGE`,
    /// erl_alloc.types), served by std_alloc.
    pub const CODE_COVERAGE: Self = Self::named("CODE_COVERAGE");
    /// Heap fragments (`ERTS_ALC_T_HEAP_FRAG`).
    pub const HEAP_FRAG: Self = Self::named("HEAP_FRAG");
    /// Reference counted binaries (`ERTS_ALC_T_BINARY`).
    pub const BINARY: Self = Self::named("BINARY");
    /// ETS table descriptors (`ERTS_ALC_T_DB_TABLE`).
    pub const DB_TABLE: Self = Self::named("DB_TABLE");
    /// ETS stored terms (`ERTS_ALC_T_DB_TERM`).
    pub const DB_TERM: Self = Self::named("DB_TERM");
    /// Boxed ETS heir data (`ERTS_ALC_T_DB_HEIR_DATA`).
    pub const DB_HEIR_DATA: Self = Self::named("DB_HEIR_DATA");
    /// ETS segments (`ERTS_ALC_T_DB_SEG`).
    pub const DB_SEG: Self = Self::named("DB_SEG");
    /// ETS table fixations (`ERTS_ALC_T_DB_FIXATION`).
    pub const DB_FIXATION: Self = Self::named("DB_FIXATION");
    /// ETS hash fixed-deletion records (`ERTS_ALC_T_DB_FIX_DEL`).
    pub const DB_FIX_DEL: Self = Self::named("DB_FIX_DEL");
    /// ETS stacks (`ERTS_ALC_T_DB_STK`).
    pub const DB_STK: Self = Self::named("DB_STK");
    /// ETS decentralized counter arrays (`ERTS_ALC_T_ETS_CTRS`).
    pub const ETS_CTRS: Self = Self::named("ETS_CTRS");
    /// Message queue references (`ERTS_ALC_T_MSG_REF`).
    pub const MSG_REF: Self = Self::named("MSG_REF");
    /// Message payloads (`ERTS_ALC_T_MSG`).
    pub const MSG: Self = Self::named("MSG");
    /// Port records (`ERTS_ALC_T_PORT`).
    pub const PORT: Self = Self::named("PORT");
    /// Driver-owned allocations (`ERTS_ALC_T_DRV`).
    pub const DRV: Self = Self::named("DRV");
    /// Port I/O queue arrays (`ERTS_ALC_T_IOQ`).
    pub const IOQ: Self = Self::named("IOQ");
    /// NIF-owned allocations, `enif_alloc` and NIF I/O queues (`ERTS_ALC_T_NIF`).
    pub const NIF: Self = Self::named("NIF");
    /// Port tasks (`ERTS_ALC_T_PORT_TASK`).
    pub const PORT_TASK: Self = Self::named("PORT_TASK");
    /// Nosuspend port task handles (`ERTS_ALC_T_PT_HNDL_LIST`).
    pub const PT_HNDL_LIST: Self = Self::named("PT_HNDL_LIST");
    /// Busy caller tables of port task busy queues (`ERTS_ALC_T_BUSY_CALLER_TAB`).
    pub const BUSY_CALLER_TAB: Self = Self::named("BUSY_CALLER_TAB");
    /// Busy caller entries of port task busy queues (`ERTS_ALC_T_BUSY_CALLER`).
    pub const BUSY_CALLER: Self = Self::named("BUSY_CALLER");
    /// Driver instances (`ERTS_ALC_T_DRIVER`).
    pub const DRIVER: Self = Self::named("DRIVER");
    /// Extra ports locked by a driver callback (`ERTS_ALC_T_XPORTS_LIST`).
    pub const XPORTS_LIST: Self = Self::named("XPORTS_LIST");
    /// Driver binary payloads (`ERTS_ALC_T_DRV_BINARY`).
    pub const DRV_BINARY: Self = Self::named("DRV_BINARY");
    /// Driver command buffers (`ERTS_ALC_T_DRV_CMD_DATA`).
    pub const DRV_CMD_DATA: Self = Self::named("DRV_CMD_DATA");
    /// `ErlDrvThreadOpts` (`ERTS_ALC_T_DRV_THR_OPTS`).
    pub const DRV_THR_OPTS: Self = Self::named("DRV_THR_OPTS");
    /// `struct ErlDrvTid_` (`ERTS_ALC_T_DRV_TID`).
    pub const DRV_TID: Self = Self::named("DRV_TID");
    /// `ErlDrvMutex` (`ERTS_ALC_T_DRV_MTX`).
    pub const DRV_MTX: Self = Self::named("DRV_MTX");
    /// `ErlDrvCond` (`ERTS_ALC_T_DRV_CND`).
    pub const DRV_CND: Self = Self::named("DRV_CND");
    /// `ErlDrvRWLock` (`ERTS_ALC_T_DRV_RWLCK`).
    pub const DRV_RWLCK: Self = Self::named("DRV_RWLCK");
    /// Driver thread specific data (`ERTS_ALC_T_DRV_TSD`).
    pub const DRV_TSD: Self = Self::named("DRV_TSD");
    /// Port data locks (`ERTS_ALC_T_PORT_DATA_LOCK`).
    pub const PORT_DATA_LOCK: Self = Self::named("PORT_DATA_LOCK");
    /// Loaded module entries (`ERTS_ALC_T_MODULE`).
    pub const MODULE: Self = Self::named("MODULE");
    /// Module table indexes and hash buckets (`ERTS_ALC_T_MODULE_TABLE`).
    pub const MODULE_TABLE: Self = Self::named("MODULE_TABLE");
    /// Export and local-fun blobs (`ERTS_ALC_T_EXPORT`).
    pub const EXPORT: Self = Self::named("EXPORT");
    /// Index tables for exports and local funs (`ERTS_ALC_T_EXPORT_TABLE`).
    pub const EXPORT_TABLE: Self = Self::named("EXPORT_TABLE");
    /// Native record entry blobs (`ERTS_ALC_T_RECORD`).
    pub const RECORD: Self = Self::named("RECORD");
    /// Native record indexes (`ERTS_ALC_T_RECORD_TABLE`).
    pub const RECORD_TABLE: Self = Self::named("RECORD_TABLE");
    /// Per-index module address ranges (`ERTS_ALC_T_MODULE_REFS`).
    pub const MODULE_REFS: Self = Self::named("MODULE_REFS");
    /// Atom entries (`ERTS_ALC_T_ATOM`).
    pub const ATOM: Self = Self::named("ATOM");
    /// Atom text (`ERTS_ALC_T_ATOM_TXT`).
    pub const ATOM_TXT: Self = Self::named("ATOM_TXT");
    /// External term data (`ERTS_ALC_T_EXT_TERM_DATA`).
    pub const EXT_TERM_DATA: Self = Self::named("EXT_TERM_DATA");
    /// Function entries (`ERTS_ALC_T_FUN_ENTRY`).
    pub const FUN_ENTRY: Self = Self::named("FUN_ENTRY");
    /// Distribution control message heaps (`ERTS_ALC_T_DCTRL_BUF`).
    pub const DCTRL_BUF: Self = Self::named("DCTRL_BUF");
    /// Short-lived scratch (`ERTS_ALC_T_TMP`), the temporary allocator.
    pub const TMP: Self = Self::named("TMP");
    /// Map BIF work arrays and continuation state (`ERTS_ALC_T_MAP_TRAP`).
    pub const MAP_TRAP: Self = Self::named("MAP_TRAP");
    /// `phash2` trapping unaligned binary scratch buffers (`ERTS_ALC_T_PHASH2_TRAP`).
    // Port of erts/emulator/beam/erl_alloc.types, OTP-29.1.1.
    pub const PHASH2_TRAP: Self = Self::named("PHASH2_TRAP");
    /// List BIF trap work arrays (`ERTS_ALC_T_LIST_TRAP`), served by sl_alloc.
    // Port of erts/emulator/beam/erl_alloc.types:289, OTP-29.1.1.
    pub const LIST_TRAP: Self = Self::named("LIST_TRAP");
    /// Process structures (`ERTS_ALC_T_PROC`), a fixed-size type of fix_alloc.
    pub const PROC: Self = Self::named("PROC");
    /// Process table (`ERTS_ALC_T_PROC_TABLE`), served by ll_alloc.
    pub const PROC_TABLE: Self = Self::named("PROC_TABLE");
    /// Port table (`ERTS_ALC_T_PORT_TABLE`), served by ll_alloc.
    pub const PORT_TABLE: Self = Self::named("PORT_TABLE");
    /// Permanent preallocation data (`ERTS_ALC_T_PRE_ALLOC_DATA`).
    pub const PRE_ALLOC_DATA: Self = Self::named("PRE_ALLOC_DATA");
    /// Process monitor data (`ERTS_ALC_T_MONITOR`), a fixed-size type of fix_alloc.
    pub const MONITOR: Self = Self::named("MONITOR");
    /// BIF timer data (`ERTS_ALC_T_BIF_TIMER`), a fixed-size type of fix_alloc.
    pub const BIF_TIMER: Self = Self::named("BIF_TIMER");
    /// Process links (`ERTS_ALC_T_LINK`), a fixed-size type of fix_alloc.
    pub const LINK: Self = Self::named("LINK");
    /// Short-lived process signal data (`ERTS_ALC_T_SIG_DATA`).
    pub const SIG_DATA: Self = Self::named("SIG_DATA");
    /// A tracer module's callbacks in `tracer_hash` (`ERTS_ALC_T_TRACER_NIF`).
    pub const TRACER_NIF: Self = Self::named("TRACER_NIF");
    /// A process system task with its heap (`ERTS_ALC_T_PROC_SYS_TSK`).
    pub const PROC_SYS_TSK: Self = Self::named("PROC_SYS_TSK");
    /// A process's system task queue set (`ERTS_ALC_T_PROC_SYS_TSK_QS`).
    pub const PROC_SYS_TSK_QS: Self = Self::named("PROC_SYS_TSK_QS");
    /// Port data heap headers and copied terms (`ERTS_ALC_T_PORT_DATA_HEAP`).
    pub const PORT_DATA_HEAP: Self = Self::named("PORT_DATA_HEAP");
    /// Atom hash buckets and index segments (`ERTS_ALC_T_ATOM_TABLE`).
    pub const ATOM_TABLE: Self = Self::named("ATOM_TABLE");
    /// Node table bucket array (`ERTS_ALC_T_NODE_TABLE`).
    pub const NODE_TABLE: Self = Self::named("NODE_TABLE");
    /// Node table entry, an `ErlNode` (`ERTS_ALC_T_NODE_ENTRY`).
    pub const NODE_ENTRY: Self = Self::named("NODE_ENTRY");
    /// Per-thread microstate accounting records (`ERTS_ALC_T_MSACC`).
    pub const MSACC: Self = Self::named("MSACC");
    /// Paused BIF timers and their list header (`ERTS_ALC_T_PAUSED_TIMER`).
    pub const PAUSED_TIMER: Self = Self::named("PAUSED_TIMER");
    /// The ETS match pseudo process (`ERTS_ALC_T_DB_MS_PSDO_PROC`).
    pub const DB_MS_PSDO_PROC: Self = Self::named("DB_MS_PSDO_PROC");
    /// A match program's run heap larger than the pseudo process's default one
    /// (`ERTS_ALC_T_DB_MS_RUN_HEAP`).
    pub const DB_MS_RUN_HEAP: Self = Self::named("DB_MS_RUN_HEAP");
    /// BIF timer tree yield continuations (`ERTS_ALC_T_BTM_YIELD_STATE`).
    pub const BTM_YIELD_STATE: Self = Self::named("BTM_YIELD_STATE");
    /// Distribution table buckets (`ERTS_ALC_T_DIST_TABLE`).
    pub const DIST_TABLE: Self = Self::named("DIST_TABLE");
    /// Distribution entries (`ERTS_ALC_T_DIST_ENTRY`).
    pub const DIST_ENTRY: Self = Self::named("DIST_ENTRY");
    /// Connection monitor, link and sequence cleanup (`ERTS_ALC_T_CML_CLEANUP`).
    pub const CML_CLEANUP: Self = Self::named("CML_CLEANUP");
    /// Suspended monitor/link tree destruction (`ERTS_ALC_T_ML_YIELD_STATE`).
    pub const ML_YIELD_STATE: Self = Self::named("ML_YIELD_STATE");
    /// Suspended distribution sequence destruction (`ERTS_ALC_T_SEQ_YIELD_STATE`).
    pub const SEQ_YIELD_STATE: Self = Self::named("SEQ_YIELD_STATE");
    /// Saved stack arrays which can outlive the scheduler slice (`ERTS_ALC_T_SAVED_ESTACK`).
    pub const SAVED_ESTACK: Self = Self::named("SAVED_ESTACK");
    /// Named ETS table bucket array (`ERTS_ALC_T_DB_TABLES`).
    pub const DB_TABLES: Self = Self::named("DB_TABLES");
    /// Overflow vectors of named ETS tables (`ERTS_ALC_T_DB_NTAB_ENT`).
    pub const DB_NTAB_ENT: Self = Self::named("DB_NTAB_ENT");
    /// Word-sized magic indirections (`ERTS_ALC_T_MINDIRECTION`), served by fix_alloc.
    pub const MINDIRECTION: Self = Self::named("MINDIRECTION");
    /// Scheduler-preferred short-lived thread-queue elements (`ERTS_ALC_T_THR_Q_EL_SL`).
    pub const THR_Q_EL_SL: Self = Self::named("THR_Q_EL_SL");
    /// The two-pointer work record published to a misc auxiliary queue.
    pub const MISC_AUX_WORK: Self = Self::named("MISC_AUX_WORK");
    /// The permanent array of misc auxiliary thread queues.
    pub const MISC_AUX_WORK_Q: Self = Self::named("MISC_AUX_WORK_Q");
    /// Receive, port and callback wheel timers (`ERTS_ALC_T_LL_PTIMER`), served by fix_alloc.
    pub const LL_PTIMER: Self = Self::named("LL_PTIMER");
    /// The same too far ahead for the wheel (`ERTS_ALC_T_HL_PTIMER`), served by fix_alloc.
    pub const HL_PTIMER: Self = Self::named("HL_PTIMER");
    /// External link pairs (`ERTS_ALC_T_LINK_EXT`, erl_alloc.types).
    pub const LINK_EXT: Self = Self::named("LINK_EXT");
    /// Scheduler-local work stacks (`ERTS_ALC_T_ESTACK`), served by temp_alloc.
    pub const ESTACK: Self = Self::named("ESTACK");
    /// Catch handler arrays (`ERTS_ALC_T_CATCHES`, erl_alloc.types), served by ll_alloc.
    pub const CATCHES: Self = Self::named("CATCHES");
    /// Deferred trace messages (`ERTS_ALC_T_TRACE_MSG_QUEUE`), served by sl_alloc.
    pub const TRACE_MSG_QUEUE: Self = Self::named("TRACE_MSG_QUEUE");
    /// System message dispatcher entries (`ERTS_ALC_T_SYS_MSG_Q`), served by sl_alloc.
    pub const SYS_MSG_Q: Self = Self::named("SYS_MSG_Q");
    /// Yield markers of an adjust-message-queue signal (`ERTS_ALC_T_SIG_YIELD_DATA`).
    pub const SIG_YIELD_DATA: Self = Self::named("SIG_YIELD_DATA");
    /// `ErtsDrvSelectDataState` of a driver selection (`ERTS_ALC_T_DRV_SEL_D_STATE`), served by
    /// fix_alloc.
    pub const DRV_SEL_D_STATE: Self = Self::named("DRV_SEL_D_STATE");
    /// `ErtsNifSelectDataState` of an `enif_select` selection (`ERTS_ALC_T_NIF_SEL_D_STATE`),
    /// served by fix_alloc.
    pub const NIF_SEL_D_STATE: Self = Self::named("NIF_SEL_D_STATE");
    /// Magic reference table entry of a scheduler (`ERTS_ALC_T_MREF_NSCHED_ENT`), served by fix_alloc.
    pub const MREF_NSCHED_ENT: Self = Self::named("MREF_NSCHED_ENT");
    /// Magic reference table 0 entry (`ERTS_ALC_T_MREF_ENT`).
    pub const MREF_ENT: Self = Self::named("MREF_ENT");
    /// The permanent array of magic reference tables (`ERTS_ALC_T_MREF_TAB`).
    pub const MREF_TAB: Self = Self::named("MREF_TAB");
    /// Magic reference table bucket arrays (`ERTS_ALC_T_MREF_TAB_BKTS`).
    pub const MREF_TAB_BKTS: Self = Self::named("MREF_TAB_BKTS");
    /// Receive marker block (`ERTS_ALC_T_RECV_MARK_BLK`), served by fix_alloc.
    pub const RECV_MARK_BLK: Self = Self::named("RECV_MARK_BLK");
    /// Message queue mode change (`ERTS_ALC_T_MSGQ_CHNG`), served by sl_alloc.
    pub const MSGQ_CHNG: Self = Self::named("MSGQ_CHNG");
    /// Literal areas (`ERTS_ALC_T_LITERAL`), served by literal_alloc.
    pub const LITERAL: Self = Self::named("LITERAL");
    /// Literal collector queue links (`ERTS_ALC_T_LITERAL_REF`).
    pub const LITERAL_REF: Self = Self::named("LITERAL_REF");
    /// Persistent-term hash tables (`ERTS_ALC_T_PERSISTENT_TERM`).
    pub const PERSISTENT_TERM: Self = Self::named("PERSISTENT_TERM");
    /// Erase's temporary hash table (`ERTS_ALC_T_PERSISTENT_TERM_TMP`).
    pub const PERSISTENT_TERM_TMP: Self = Self::named("PERSISTENT_TERM_TMP");
    /// A process suspended while it waits for update permission.
    pub const PERSISTENT_LOCK_Q: Self = Self::named("PERSISTENT_LOCK_Q");
    /// A replaced persistent literal pending its thread-progress deletion.
    pub const RELEASE_LAREA: Self = Self::named("RELEASE_LAREA");
    /// Process signal queue buffers (`ERTS_ALC_T_SIGQ_BUFFERS`), served by fix_alloc.
    pub const SIGQ_BUFFERS: Self = Self::named("SIGQ_BUFFERS");
    /// Local monitors with a DOWN tag (`ERTS_ALC_T_MONITOR_TAG`), served by std_alloc.
    pub const MONITOR_TAG: Self = Self::named("MONITOR_TAG");
    /// Extended monitor data (`ERTS_ALC_T_MONITOR_EXT`), served by std_alloc.
    pub const MONITOR_EXT: Self = Self::named("MONITOR_EXT");
    /// Suspend monitor data (`ERTS_ALC_T_MONITOR_SUSPEND`), served by std_alloc.
    pub const MONITOR_SUSPEND: Self = Self::named("MONITOR_SUSPEND");
    /// Standalone alias data (`ERTS_ALC_T_ALIAS`), served by std_alloc.
    pub const ALIAS: Self = Self::named("ALIAS");
    /// Process exit continuation (`ERTS_ALC_T_CONT_EXIT_TRAP`), served by sl_alloc.
    // Port of erts/emulator/beam/erl_alloc.types:290, OTP-29.1.1.
    pub const CONT_EXIT_TRAP: Self = Self::named("CONT_EXIT_TRAP");
    /// Port `{line, N}` overflow buffer (`ERTS_ALC_T_LINEBUF`), served by std_alloc.
    // Port of erts/emulator/beam/erl_alloc.types:228, OTP-29.1.1.
    pub const LINEBUF: Self = Self::named("LINEBUF");

    const fn named(name: &str) -> Self {
        let mut i = 0;
        while i < crate::types::ALLOCATION_TYPES.len() {
            let entry = &crate::types::ALLOCATION_TYPES[i];
            if same_type_name(entry.name.as_bytes(), name.as_bytes()) {
                return Self(entry.value);
            }
            i += 1;
        }
        panic!("missing OTP allocation type")
    }

    pub(crate) const fn type_index(self) -> usize {
        ((self.0 >> ALC_N_SHIFT) & ALC_N_MASK) as usize
    }

    /// Human-readable type string for `ERTS_ALC_T2N(type)` (`ERTS_ALC_N2TD`).
    // Port of erts/emulator/beam/erl_alloc_util.c:4794 (`ERTS_ALC_N2TD`), OTP-29.1.1.
    pub fn description_by_number(type_num: usize) -> Option<&'static str> {
        ALC_TYPES_BY_NUMBER
            .get(type_num)
            .and_then(|entry| *entry)
            .map(|entry| entry.description)
    }

    const fn spec(self) -> &'static crate::types::AllocationType {
        ALC_TYPES_BY_NUMBER[self.type_index()].expect("valid allocation type")
    }

    /// Name generated from `erl_alloc.types`.
    pub const fn name(self) -> &'static str {
        self.spec().name
    }

    /// Allocator advertisement string (`ERTS_ALC_A2AD`).
    pub const fn allocator_name(self) -> &'static str {
        match self.allocator() {
            1 => "sys_alloc",
            id => ALLOCATOR_NAMES[id - crate::allocator::ERTS_ALC_A_TEMPORARY],
        }
    }

    /// The type number a block records, as `ErtsMagicBinary.alloc_type` does.
    pub const fn number(self) -> u32 {
        self.0
    }

    /// The type a recorded number names.
    pub const fn from_number(number: u32) -> Option<Self> {
        let ty = Self(number);
        match ALC_TYPES_BY_NUMBER[ty.type_index()] {
            Some(entry) if entry.value == number => Some(ty),
            _ => None,
        }
    }

    /// Human-readable type string (`ERTS_ALC_N2TD` / `type_no_str`).
    pub fn description(self) -> &'static str {
        self.spec().description
    }

    /// Index of this type among the fixed-size types (`ERTS_ALC_FIX_TYPE_IX`), `None` for a type
    /// of another class.
    fn fix_index(self) -> Option<usize> {
        let index = self.fix_type_ix();
        (index != NOT_FIX).then_some(index)
    }

    /// The index of a fixed-size type in `allctr->fix`.
    // Port of erts/emulator/beam/erl_alloc.h (ERTS_ALC_IS_FIX_TYPE, ERTS_ALC_FIX_TYPE_IX),
    // OTP-29.1.1.
    #[inline]
    pub(crate) const fn fix_type_ix(self) -> usize {
        let index = self.type_index().wrapping_sub(ALC_N_MIN_A_FIXED_SIZE);
        if index < ALC_NO_FIXED_SIZES {
            index
        } else {
            NOT_FIX
        }
    }

    pub(crate) const fn from_fix_type_ix(ix: usize) -> Self {
        let entry =
            ALC_TYPES_BY_NUMBER[ALC_N_MIN_A_FIXED_SIZE + ix].expect("fixed allocation type");
        Self(entry.value)
    }

    /// Allocator number (`ERTS_ALC_T2A`).
    const fn allocator(self) -> usize {
        (self.0 & ALC_A_MASK) as usize
    }

    /// Zero-based index into `ALLOCATOR_NAMES` (`ERTS_ALC_T2A(type) - ERTS_ALC_A_TEMPORARY`), or
    /// `None` for `UNDEF` and `SYSTEM`.
    #[inline(always)]
    pub(crate) const fn allocator_index(self) -> Option<usize> {
        let alloc_no = self.allocator();
        if alloc_no >= crate::allocator::ERTS_ALC_A_TEMPORARY {
            Some(alloc_no - crate::allocator::ERTS_ALC_A_TEMPORARY)
        } else {
            None
        }
    }
}

/// Dispatch target for one allocator family (`erts_allctrs[i]`).
/// Port of erts/emulator/beam/erl_alloc.c:885-942 (`set_au_allocator`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) enum AllocatorDispatch {
    AllocUtil(&'static ThreadSpecificAllocators),
    SysAlloc,
}

/// One stable allocator payload, released through its owning typed instance.
pub struct AllocBlock {
    memory: WordView,
    allocation_type: ErtsAlcType,
    // None for zero-word blocks: erts never allocates an absent old heap or empty fragment.
    handle: Option<InstanceAllocation>,
    allocators: AllocatorDispatch,
}

/// One erts `Binary` allocation: the header (`flags`, `apparent_size`, `refc`, `orig_size`) at
/// the allocator payload address, the bytes after it, as `erts_bin_nrml_alloc_fnf` and
/// `erts_bin_drv_alloc_fnf` lay them out. The allocator instance is recovered from the block's
/// carrier when it is freed, so the block has no header of its own. Cloning adjusts the binary
/// header's reference count; no Rust control block is allocated.
pub struct BinaryBlock {
    memory: WordView,
    allocators: AllocatorDispatch,
    owned: bool,
}

/// One ERTS message reference node from the scheduler-specific preallocator or MSG_REF fix_alloc.
pub struct MessageRefBlock(std::ptr::NonNull<u8>);

/// A fixed-size allocator object with a shared reference count stored in its payload.
///
/// The payload's reference count is the `refc` field used by erts objects whose lifetime crosses
/// process and signal ownership, such as `ErtsMonitorData`.
pub struct FixAllocArc<T: FixAllocRefCount> {
    pointer: std::ptr::NonNull<T>,
}

/// A type-erased [`FixAllocArc`] that keeps the same allocation and reference count.
pub struct ErasedFixAllocArc {
    pointer: std::ptr::NonNull<()>,
    vtable: unsafe fn(std::ptr::NonNull<()>, FixAllocArcOp) -> *const (),
}

/// A uniquely owned value allocated through a fixed-size ERTS allocation type.
pub struct FixAllocBox<T, const TYPE: u32 = { ErtsAlcType::PROC.number() }> {
    pointer: std::ptr::NonNull<T>,
}

// SAFETY: the box uniquely owns T; sending it transfers that ownership, and allocator freeing
// follows the stored block handle when the destination thread drops it.
#[allow(unsafe_code)]
unsafe impl<T: Send, const TYPE: u32> Send for FixAllocBox<T, TYPE> {}

enum FixAllocArcOp {
    Clone,
    Drop,
    Is(std::any::TypeId),
}

#[allow(unsafe_code)]
unsafe fn erase_vtable<T: FixAllocRefCount + Send + Sync + 'static>(
    pointer: std::ptr::NonNull<()>,
    operation: FixAllocArcOp,
) -> *const () {
    match operation {
        FixAllocArcOp::Clone => {
            // SAFETY: this function pointer is monomorphized for T and the owner keeps it live.
            unsafe { pointer.cast::<T>().as_ref() }
                .reference_count()
                .fetch_add(1, Ordering::Relaxed);
            std::ptr::null()
        }
        FixAllocArcOp::Drop => {
            // SAFETY: the erased owner carries one live reference allocated for T.
            drop(unsafe { FixAllocArc::<T>::from_raw(pointer.cast()) });
            std::ptr::null()
        }
        FixAllocArcOp::Is(type_id) => {
            if type_id == std::any::TypeId::of::<T>() {
                pointer.as_ptr()
            } else {
                std::ptr::null()
            }
        }
    }
}

// SAFETY: this handle owns one reference to T; its atomic count governs access and freeing.
#[allow(unsafe_code)]
unsafe impl<T: FixAllocRefCount + Send + Sync> Send for FixAllocArc<T> {}
// SAFETY: this handle owns one reference to T; T's shared state is accessed through atomics.
#[allow(unsafe_code)]
unsafe impl<T: FixAllocRefCount + Send + Sync> Sync for FixAllocArc<T> {}
// SAFETY: erased owners are constructed only from `Send + Sync` fixed owners; their vtables
// preserve that type's atomic reference count and allocator route.
#[allow(unsafe_code)]
unsafe impl Send for ErasedFixAllocArc {}
// SAFETY: as above; erased access uses only the vtable operations for the original `Send + Sync` T.
#[allow(unsafe_code)]
unsafe impl Sync for ErasedFixAllocArc {}

/// Reference count access for an object owned by [`FixAllocArc`].
pub trait FixAllocRefCount {
    /// The fix_alloc allocator type that owns the object.
    const ALLOCATION_TYPE: ErtsAlcType;

    /// The in-payload reference count used by this owner.
    fn reference_count(&self) -> &std::sync::atomic::AtomicU32;
}

#[allow(unsafe_code)]
impl<T: FixAllocRefCount> FixAllocArc<T> {
    /// Allocates one fixed-size object with one owning reference: the block is allocated first
    /// and `init` builds the object straight into it.
    #[inline(always)]
    pub fn new_with(init: impl FnOnce() -> T) -> Result<Self, AllocError> {
        Self::allocate_with_at(crate::instances::thread_alloc_ix(), 1, init)
    }

    /// Port of the allocation half of erts/emulator/beam/erl_monitor_link.c
    /// (erts_monitor_create, erts_link_internal_create), OTP-29.1.1: `erts_alloc` of the fixed
    /// size type, then the fields are initialized in the block and `refc` is set to the number
    /// of owners.
    #[allow(unsafe_code)]
    #[inline(always)]
    fn allocate_with_at(
        ix: usize,
        references: u32,
        init: impl FnOnce() -> T,
    ) -> Result<Self, AllocError> {
        let size = std::mem::size_of::<T>();
        if std::mem::align_of::<T>() > std::mem::align_of::<u64>() {
            return Err(AllocError::OutOfBounds);
        }
        let payload = fix_alloc_payload_at(ix, T::ALLOCATION_TYPE, size)?;
        let pointer =
            std::ptr::NonNull::new(payload.cast::<T>()).ok_or(AllocError::InvalidAllocation)?;
        // SAFETY: fix_alloc returned a live payload of `size_of::<T>()` bytes, aligned to a word;
        // the alignment check above makes it valid storage for `T`. `init` cannot observe the
        // block, so a panic in it leaks the block and nothing else.
        unsafe { pointer.as_ptr().write(init()) };
        // SAFETY: `pointer` still names the live allocation above, now initialized.
        unsafe { pointer.as_ref() }
            .reference_count()
            .store(references, Ordering::Relaxed);
        Ok(Self { pointer })
    }

    /// Allocates one fixed-size object with two owners, as `erts_monitor_create` does; `init`
    /// builds it in the block.
    #[inline(never)] // The thread lookup stays off the path of callers that hold the index.
    pub fn new_pair_with(init: impl FnOnce() -> T) -> Result<(Self, Self), AllocError> {
        Self::new_pair_with_at(crate::instances::thread_alloc_ix(), init)
    }

    /// [`Self::new_pair_with`] on allocator index `ix`, the calling thread's index as its
    /// scheduler knows it (`esdp->no`).
    #[inline(always)]
    pub fn new_pair_with_at(
        ix: usize,
        init: impl FnOnce() -> T,
    ) -> Result<(Self, Self), AllocError> {
        let first = Self::allocate_with_at(ix, 2, init)?;
        let second = Self {
            pointer: first.pointer,
        };
        Ok((first, second))
    }

    /// Releases two owners of the same payload with one refcount operation.
    // Port of erts/emulator/beam/erl_monitor_link.h (erts_monitor_release_both), OTP-29.1.1.
    #[allow(unsafe_code)]
    pub fn release_pair(first: Self, second: Self) {
        assert_eq!(first.pointer, second.pointer);
        let first = std::mem::ManuallyDrop::new(first);
        let _second = std::mem::ManuallyDrop::new(second);
        // SAFETY: both consumed handles own a reference to this live payload.
        let old = unsafe { first.pointer.as_ref() }
            .reference_count()
            .fetch_sub(2, Ordering::AcqRel);
        debug_assert!(old >= 2);
        if old == 2 {
            // SAFETY: these are the last two owners, so no reference to T remains.
            unsafe { std::ptr::drop_in_place(first.pointer.as_ptr()) };
            let _ = fix_free_payload_at(T::ALLOCATION_TYPE, first.pointer.as_ptr().cast());
        }
    }

    /// Pointer to the allocated object, for embedded intrusive nodes.
    pub fn as_ptr(&self) -> *const T {
        self.pointer.as_ptr()
    }

    /// Consumes this reference into its raw pointer for an intrusive owner that stores the
    /// reference in the pointed-to object's own lifetime.
    pub fn into_raw(self) -> std::ptr::NonNull<T> {
        let pointer = self.pointer;
        std::mem::forget(self);
        pointer
    }

    /// Reclaims one reference previously transferred by [`FixAllocArc::into_raw`].
    ///
    /// # Safety
    /// `pointer` must be a live payload allocated for `T`, and the caller must own one transferred
    /// reference that has not already been reclaimed.
    #[allow(unsafe_code)]
    pub unsafe fn from_raw(pointer: std::ptr::NonNull<T>) -> Self {
        Self { pointer }
    }

    /// Transfers this owner into a type-erased owner without allocating.
    pub fn erase(self) -> ErasedFixAllocArc
    where
        T: Send + Sync + 'static,
    {
        let erased = ErasedFixAllocArc {
            pointer: self.pointer.cast(),
            vtable: erase_vtable::<T>,
        };
        std::mem::forget(self);
        erased
    }
}

impl<T, const TYPE: u32> FixAllocBox<T, TYPE> {
    /// Allocates `value` through ERTS's process allocator.
    // Inlined so a large `value` is built in the block, not moved into it.
    #[allow(unsafe_code)]
    #[inline(always)]
    pub fn new(value: T) -> Result<Self, AllocError> {
        if std::mem::align_of::<T>() > std::mem::align_of::<u64>() {
            return Err(AllocError::OutOfBounds);
        }
        let owner_ix = crate::instances::thread_alloc_ix();
        let bytes = std::mem::size_of::<T>();
        let payload = fix_alloc_payload_at(owner_ix, ErtsAlcType(TYPE), bytes)?;
        let pointer =
            std::ptr::NonNull::new(payload.cast::<T>()).ok_or(AllocError::InvalidAllocation)?;
        // SAFETY: fix_alloc returned a live word-aligned block large enough for T.
        unsafe { pointer.as_ptr().write(value) };
        Ok(Self { pointer })
    }

    /// [`Self::new`] for a large value: the block is allocated first and `init` builds the value
    /// straight into it, as erts initializes the fields of a freshly `erts_alloc`ed struct.
    /// `new` receives its value already built on the caller's stack and copies it.
    #[allow(unsafe_code)]
    #[inline(always)]
    pub fn new_with(init: impl FnOnce() -> T) -> Result<Self, AllocError> {
        Self::new_with_at(crate::instances::thread_alloc_ix(), init)
    }

    /// [`Self::new_with`] on allocator index `owner_ix`, the calling thread's index as its
    /// scheduler knows it (`esdp->no`).
    #[allow(unsafe_code)]
    #[inline(always)]
    pub fn new_with_at(owner_ix: usize, init: impl FnOnce() -> T) -> Result<Self, AllocError> {
        if std::mem::align_of::<T>() > std::mem::align_of::<u64>() {
            return Err(AllocError::OutOfBounds);
        }
        let bytes = std::mem::size_of::<T>();
        let payload = fix_alloc_payload_at(owner_ix, ErtsAlcType(TYPE), bytes)?;
        let pointer =
            std::ptr::NonNull::new(payload.cast::<T>()).ok_or(AllocError::InvalidAllocation)?;
        // SAFETY: fix_alloc returned a live word-aligned block large enough for T. `init` cannot
        // observe the block, so a panic in it leaks the block and nothing else.
        unsafe { pointer.as_ptr().write(init()) };
        Ok(Self { pointer })
    }

    /// Moves the value out and releases its fixed-size allocation.
    #[allow(unsafe_code)]
    pub fn into_inner(self) -> T {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: `this` suppresses Drop; read moves out the initialized value exactly once.
        let value = unsafe { this.pointer.as_ptr().read() };
        let _ = fix_free_payload_at(ErtsAlcType(TYPE), this.pointer.as_ptr().cast());
        value
    }
}

#[allow(unsafe_code)]
impl<T, const TYPE: u32> std::ops::Deref for FixAllocBox<T, TYPE> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: this unique owner keeps T initialized until Drop.
        unsafe { self.pointer.as_ref() }
    }
}

#[allow(unsafe_code)]
impl<T, const TYPE: u32> std::ops::DerefMut for FixAllocBox<T, TYPE> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the box is uniquely borrowed and no other reference to T exists.
        unsafe { self.pointer.as_mut() }
    }
}

#[allow(unsafe_code)]
impl<T, const TYPE: u32> Drop for FixAllocBox<T, TYPE> {
    fn drop(&mut self) {
        // SAFETY: the unique box owns the initialized value and no references survive its drop.
        unsafe { std::ptr::drop_in_place(self.pointer.as_ptr()) };
        let _ = fix_free_payload_at(ErtsAlcType(TYPE), self.pointer.as_ptr().cast());
    }
}

/// A uniquely owned value that is either an ordinary `Box` or a block of the fixed-size type
/// `TYPE`, in one word: the low pointer bit says which (blocks are word aligned). The owning
/// instance of a fixed-size block is read from its carrier when it is freed, as `FixAllocArc`
/// does, so the handle needs no field for it.
pub struct FixOrBox<T, const TYPE: u32> {
    /// Bit 0 set: a fixed-size block.
    tagged: std::ptr::NonNull<T>,
}

// SAFETY: the handle uniquely owns T like a `Box` or `FixAllocBox`.
#[allow(unsafe_code)]
unsafe impl<T: Send, const TYPE: u32> Send for FixOrBox<T, TYPE> {}

#[allow(unsafe_code)]
impl<T, const TYPE: u32> FixOrBox<T, TYPE> {
    /// An ordinary heap box.
    #[inline(always)]
    pub fn boxed(value: T) -> Self {
        let pointer = Box::into_raw(Box::new(value));
        debug_assert_eq!(pointer as usize & 1, 0);
        Self {
            // SAFETY: `Box::into_raw` never returns null.
            tagged: unsafe { std::ptr::NonNull::new_unchecked(pointer) },
        }
    }

    /// A block of the fixed-size type `TYPE`.
    #[inline(always)]
    pub fn fixed(value: T) -> Result<Self, AllocError> {
        Self::fixed_at(crate::instances::thread_alloc_ix(), value)
    }

    /// [`Self::fixed`] on allocator index `owner_ix`, which the caller got from its scheduler
    /// (`esdp->no`) instead of a thread lookup. It must be the calling thread's index.
    #[inline(always)]
    pub fn fixed_at(owner_ix: usize, value: T) -> Result<Self, AllocError> {
        if std::mem::align_of::<T>() > std::mem::align_of::<u64>() {
            return Err(AllocError::OutOfBounds);
        }
        let payload = fix_alloc_payload_at(owner_ix, ErtsAlcType(TYPE), std::mem::size_of::<T>())?;
        let pointer =
            std::ptr::NonNull::new(payload.cast::<T>()).ok_or(AllocError::InvalidAllocation)?;
        // SAFETY: fix_alloc returned a live word-aligned block large enough for T.
        unsafe { pointer.as_ptr().write(value) };
        Ok(Self {
            // SAFETY: the pointer is non-null and the tag bit is free (word alignment).
            tagged: unsafe {
                std::ptr::NonNull::new_unchecked((pointer.as_ptr() as usize | 1) as *mut T)
            },
        })
    }

    #[inline(always)]
    fn pointer(&self) -> *mut T {
        (self.tagged.as_ptr() as usize & !1) as *mut T
    }

    /// Give up ownership as the tagged word (bit 0: fixed-size block); bit 1 is always clear.
    #[inline(always)]
    pub fn into_raw(self) -> std::ptr::NonNull<T> {
        let tagged = self.tagged;
        std::mem::forget(self);
        tagged
    }

    /// Take back ownership of a word from [`Self::into_raw`].
    ///
    /// # Safety
    ///
    /// `tagged` came from [`Self::into_raw`] of this type and has no other owner.
    #[inline(always)]
    pub unsafe fn from_raw(tagged: std::ptr::NonNull<T>) -> Self {
        Self { tagged }
    }

    /// Borrow the value of a word from [`Self::into_raw`] that is still owned elsewhere.
    ///
    /// # Safety
    ///
    /// `tagged` came from [`Self::into_raw`] of this type and stays owned while the borrow lives.
    #[inline(always)]
    pub unsafe fn raw_value<'a>(tagged: std::ptr::NonNull<T>) -> &'a mut T {
        // SAFETY: per the contract the value is live and owned by the caller's handle.
        unsafe { &mut *((tagged.as_ptr() as usize & !1) as *mut T) }
    }
}

#[allow(unsafe_code)]
impl<T, const TYPE: u32> std::ops::Deref for FixOrBox<T, TYPE> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        // SAFETY: this unique owner keeps T initialized until Drop.
        unsafe { &*self.pointer() }
    }
}

#[allow(unsafe_code)]
impl<T, const TYPE: u32> std::ops::DerefMut for FixOrBox<T, TYPE> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the handle is uniquely borrowed.
        unsafe { &mut *self.pointer() }
    }
}

#[allow(unsafe_code)]
impl<T, const TYPE: u32> Drop for FixOrBox<T, TYPE> {
    #[inline(always)]
    fn drop(&mut self) {
        let pointer = self.pointer();
        if self.tagged.as_ptr() as usize & 1 == 0 {
            // SAFETY: an untagged pointer came from `Box::into_raw` in `boxed`.
            drop(unsafe { Box::from_raw(pointer) });
            return;
        }
        // SAFETY: the unique owner holds an initialized value in a live fixed-size block.
        unsafe { std::ptr::drop_in_place(pointer) };
        let _ = fix_free_payload_at(ErtsAlcType(TYPE), pointer.cast());
    }
}

#[allow(unsafe_code)]
impl ErasedFixAllocArc {
    /// Borrows the payload as `Any` while this owner is live.
    pub fn downcast_ref<T: std::any::Any>(&self) -> Option<&T> {
        // SAFETY: the vtable returns the payload pointer only when its concrete type id matches T.
        let pointer =
            unsafe { (self.vtable)(self.pointer, FixAllocArcOp::Is(std::any::TypeId::of::<T>())) };
        if pointer.is_null() {
            None
        } else {
            // SAFETY: the vtable returned this pointer only after confirming the concrete type.
            Some(unsafe { &*pointer.cast::<T>() })
        }
    }

    /// Reclaims the typed owner if its payload has type `T`.
    pub fn downcast<T: FixAllocRefCount + Send + Sync + 'static>(
        self,
    ) -> Result<FixAllocArc<T>, Self> {
        // SAFETY: this operation checks the type id and returns the pointer only on a match.
        let pointer =
            unsafe { (self.vtable)(self.pointer, FixAllocArcOp::Is(std::any::TypeId::of::<T>())) };
        if pointer.is_null() {
            return Err(self);
        }
        let pointer = self.pointer.cast::<T>();
        std::mem::forget(self);
        // SAFETY: the vtable type id matched T and this erased owner holds one live reference.
        Ok(FixAllocArc { pointer })
    }
}

#[allow(unsafe_code)]
impl Clone for ErasedFixAllocArc {
    fn clone(&self) -> Self {
        // SAFETY: the vtable matches the live allocation and this owner keeps it alive.
        unsafe { (self.vtable)(self.pointer, FixAllocArcOp::Clone) };
        Self {
            pointer: self.pointer,
            vtable: self.vtable,
        }
    }
}

#[allow(unsafe_code)]
impl Drop for ErasedFixAllocArc {
    fn drop(&mut self) {
        // SAFETY: this owner represents one live reference to the vtable's allocation type.
        unsafe { (self.vtable)(self.pointer, FixAllocArcOp::Drop) };
    }
}

impl<T: FixAllocRefCount> Clone for FixAllocArc<T> {
    fn clone(&self) -> Self {
        let old = self
            .as_ref()
            .reference_count()
            .fetch_add(1, Ordering::Relaxed);
        debug_assert!(old > 0);
        Self {
            pointer: self.pointer,
        }
    }
}

#[allow(unsafe_code)]
impl<T: FixAllocRefCount> AsRef<T> for FixAllocArc<T> {
    fn as_ref(&self) -> &T {
        // SAFETY: each owner keeps the allocation live; shared mutation uses `T`'s interior
        // mutability and the caller holds this owner for the returned borrow.
        unsafe { self.pointer.as_ref() }
    }
}

impl<T: FixAllocRefCount> std::ops::Deref for FixAllocArc<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.as_ref()
    }
}

impl<T: FixAllocRefCount + std::fmt::Debug> std::fmt::Debug for FixAllocArc<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_ref().fmt(f)
    }
}

impl<T: FixAllocRefCount + PartialEq> PartialEq for FixAllocArc<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl<T: FixAllocRefCount + Eq> Eq for FixAllocArc<T> {}

impl std::fmt::Debug for ErasedFixAllocArc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ErasedFixAllocArc")
    }
}

impl PartialEq for ErasedFixAllocArc {
    fn eq(&self, other: &Self) -> bool {
        self.pointer == other.pointer
    }
}

impl Eq for ErasedFixAllocArc {}

#[allow(unsafe_code)]
impl<T: FixAllocRefCount> Drop for FixAllocArc<T> {
    fn drop(&mut self) {
        if self
            .as_ref()
            .reference_count()
            .fetch_sub(1, Ordering::AcqRel)
            != 1
        {
            return;
        }
        let pointer = self.pointer.as_ptr();
        // SAFETY: this was the final counted owner, so no references to `T` remain.
        unsafe { std::ptr::drop_in_place(pointer) };
        let _ = fix_free_payload_at(T::ALLOCATION_TYPE, pointer.cast());
    }
}

impl MessageRefBlock {
    /// Wrap a live zero-fragment message node so its allocator route can be recovered on free.
    ///
    /// # Safety
    ///
    /// `pointer` must be the live payload returned by [`msg_ref_alloc`].
    #[allow(unsafe_code)]
    pub unsafe fn from_node(pointer: std::ptr::NonNull<u8>) -> Self {
        Self(pointer)
    }

    /// Address of the message node.
    pub fn as_non_null(&self) -> std::ptr::NonNull<u8> {
        self.0
    }
}

/// `IS_BINARY_SIZE_OK`: a binary's size in bits must fit in a word.
// Port of erts/emulator/beam/erl_binary.h:234 (`IS_BINARY_SIZE_OK`), OTP-29.1.1.
pub const fn is_binary_size_ok(byte_size: usize) -> bool {
    byte_size <= usize::MAX / 8
}

fn binary_alc_type(flags: u64) -> ErtsAlcType {
    if flags & BIN_FLAG_DRV != 0 {
        ErtsAlcType::DRV_BINARY
    } else {
        ErtsAlcType::BINARY
    }
}

fn chicken_pad(flags: u64) -> usize {
    if flags & BIN_FLAG_DRV == 0 {
        return 0;
    }
    // Port of erts/emulator/beam/erl_binary.h:246 (`CHICKEN_PAD`), OTP-29.1.1.
    if cfg!(debug_assertions) {
        0
    } else {
        std::mem::size_of::<*const ()>().saturating_sub(1)
    }
}

impl BinaryBlock {
    /// Words of `struct binary_internals` plus `orig_size`, in front of `orig_bytes`.
    const HEADER_WORDS: usize = 4;

    fn words_for(size: usize, flags: u64) -> Result<usize, AllocError> {
        if !is_binary_size_ok(size) {
            return Err(AllocError::OutOfBounds);
        }
        let payload_bytes = size
            .checked_add(chicken_pad(flags))
            .ok_or(AllocError::OutOfBounds)?;
        let payload_words = payload_bytes.div_ceil(std::mem::size_of::<u64>());
        Self::HEADER_WORDS
            .checked_add(payload_words)
            .ok_or(AllocError::OutOfBounds)
    }

    /// Allocate one binary header and byte payload (`erts_bin_nrml_alloc_fnf` /
    /// `erts_bin_drv_alloc_fnf` when `BIN_FLAG_DRV` is set).
    // Port of erts/emulator/beam/erl_binary.h:252 and :287 (`erts_bin_drv_alloc_fnf`,
    // `erts_bin_nrml_alloc_fnf`), OTP-29.1.1.
    pub fn new_fnf(size: usize, flags: u64, apparent_size: usize) -> Result<Self, AllocError> {
        let words = Self::words_for(size, flags)?;
        let mut allocation = AllocBlock::new(binary_alc_type(flags), words)?;
        let memory = &mut allocation.memory;
        for (index, value) in [flags, apparent_size as u64, 1, size as u64]
            .into_iter()
            .enumerate()
        {
            memory.write_word(index, value);
        }
        let allocators = allocation.allocators;
        let memory = WordView::new(allocation.memory.as_mut_ptr(), allocation.memory.len());
        allocation.handle = None;
        Ok(Self {
            memory,
            allocators,
            owned: true,
        })
    }

    /// Allocate one binary header and byte payload (`erts_bin_nrml_alloc` /
    /// `erts_bin_drv_alloc`). Out of memory ends the node.
    // Port of erts/emulator/beam/erl_binary.h:274 and :309 (`erts_bin_drv_alloc`,
    // `erts_bin_nrml_alloc`), OTP-29.1.1.
    pub fn new(size: usize, flags: u64, apparent_size: usize) -> Self {
        Self::new_fnf(size, flags, apparent_size)
            .unwrap_or_else(|_| erts_alloc_enomem(binary_alc_type(flags), size))
    }

    /// `erts_bin_drv_alloc_fnf`.
    pub fn drv_alloc_fnf(size: usize) -> Result<Self, AllocError> {
        Self::new_fnf(size, BIN_FLAG_DRV, size)
    }

    /// `erts_bin_drv_alloc`. Out of memory ends the node.
    pub fn drv_alloc(size: usize) -> Self {
        Self::new(size, BIN_FLAG_DRV, size)
    }

    /// Create one owning handle for a live binary view.
    pub fn clone_from_view(view: crate::raw::BinaryView<'_>) -> Result<Self, AllocError> {
        let allocators = allocator_dispatch(ErtsAlcType::BINARY)?;
        let previous = view
            .fetch_add(2, 1, Ordering::Relaxed)
            .ok_or(AllocError::Corrupt)?;
        if previous == 0 || previous == u64::MAX {
            view.fetch_sub(2, 1, Ordering::Relaxed);
            return Err(AllocError::Corrupt);
        }
        // The source view is bounded by a live Binary allocation.
        let memory = WordView::new(view.header_ptr().cast_mut(), view.allocation_words());
        Ok(Self {
            memory,
            allocators,
            owned: true,
        })
    }

    /// Borrow a live binary through its header without changing the erts refcount.
    pub fn borrow_from_view(view: crate::raw::BinaryView<'_>) -> Result<Self, AllocError> {
        let allocators = allocator_dispatch(ErtsAlcType::BINARY)?;
        Ok(Self {
            memory: WordView::new(view.header_ptr().cast_mut(), view.allocation_words()),
            allocators,
            owned: false,
        })
    }

    /// Release one Binary reference after its BinRef is swept.
    // Port of erts/emulator/beam/erl_binary.h (erts_bin_release), OTP-29.1.1: ordinary,
    // driver and magic Binaries release through the same count and `erts_bin_free`.
    pub fn release_view(view: crate::raw::BinaryView<'_>) -> Result<(), AllocError> {
        view.release_count();
        Ok(())
    }

    /// Transfer this reference to a heap BinRef without decrementing its refcount.
    pub fn into_raw(mut self) -> *const u64 {
        self.owned = false;
        self.header_ptr()
    }

    /// Relinquish this handle to the owning BinRef and return its Binary header.
    pub fn disarm(&mut self) -> *const u64 {
        self.owned = false;
        self.header_ptr()
    }

    /// A shared view of the binary payload.
    pub fn bytes(&self) -> &[u8] {
        let size = self.memory.atomic_load(3, Ordering::Relaxed).unwrap() as usize;
        let begin = (Self::HEADER_WORDS) * std::mem::size_of::<u64>();
        &self.memory.bytes()[begin..begin + size]
    }

    /// Address of the four-word binary header.
    pub fn as_ptr(&self) -> *const u64 {
        self.header_ptr()
    }

    /// Mutable address of the four-word binary header.
    pub fn as_mut_ptr(&mut self) -> *mut u64 {
        self.memory.as_mut_ptr()
    }

    /// Header words followed by the payload capacity.
    pub fn as_slice(&self) -> &[u64] {
        self.memory.as_slice()
    }

    /// Mutably borrow header words and payload capacity.
    pub fn as_mut_slice(&mut self) -> &mut [u64] {
        self.memory.as_mut_slice()
    }

    /// Borrow the erts header and payload view.
    pub fn view(&self) -> crate::raw::BinaryView<'_> {
        self.memory
            .binary_view_at(0)
            .expect("binary allocation includes its header")
    }

    /// Transfer this Binary reference from the allocator handle to its BinRef.
    pub fn into_reference(mut self) -> crate::raw::OwnedBinaryRef {
        let owner = crate::raw::OwnedBinaryRef::from_owned_view(self.view());
        self.owned = false;
        owner
    }

    /// A shared view of the reserved payload capacity.
    pub fn capacity_bytes(&self) -> &[u8] {
        let size = self.memory.atomic_load(3, Ordering::Relaxed).unwrap() as usize;
        let begin = (Self::HEADER_WORDS) * std::mem::size_of::<u64>();
        &self.memory.bytes()[begin..begin + size]
    }

    /// Exclusive payload view when this is the sole owning reference.
    pub fn bytes_mut_unique(&mut self) -> Option<&mut [u8]> {
        if self.reference_count() != 1 {
            return None;
        }
        let size = self.memory.atomic_load(3, Ordering::Relaxed)? as usize;
        let begin = (Self::HEADER_WORDS) * std::mem::size_of::<u64>();
        Some(&mut self.memory.bytes_mut()[begin..begin + size])
    }

    /// Current payload size recorded in the binary header.
    pub fn size(&self) -> usize {
        self.memory.atomic_load(3, Ordering::Relaxed).unwrap() as usize
    }

    /// ERTS apparent size recorded in the binary header.
    pub fn apparent_size(&self) -> usize {
        self.memory.atomic_load(1, Ordering::Relaxed).unwrap() as usize
    }

    /// Set the ERTS apparent size in bytes.
    pub fn set_apparent_size(&self, size: usize) {
        self.memory.atomic_store(1, size as u64, Ordering::Relaxed);
    }

    /// Binary flag word.
    pub fn flags(&self) -> u64 {
        self.memory.atomic_load(0, Ordering::Relaxed).unwrap()
    }

    /// Replace the binary flag word.
    pub fn set_flags(&self, flags: u64) {
        self.memory.atomic_store(0, flags, Ordering::Relaxed);
    }

    /// Atomically set binary flags.
    pub fn set_flag_bits(&self, flags: u64) {
        self.memory.atomic_fetch_or(0, flags, Ordering::Relaxed);
    }

    /// Atomically clear binary flags.
    pub fn clear_flag_bits(&self, flags: u64) {
        self.memory.atomic_fetch_and(0, !flags, Ordering::Relaxed);
    }

    /// Refcount stored in the binary header.
    pub fn reference_count(&self) -> u64 {
        self.memory.atomic_load(2, Ordering::Relaxed).unwrap()
    }

    /// Address of the erts `Binary` header.
    pub fn header_ptr(&self) -> *const u64 {
        self.memory.as_ptr()
    }

    /// Resize the single allocation while this is its unique owner (`erts_bin_realloc_fnf`).
    // Port of erts/emulator/beam/erl_binary.h:321 (`erts_bin_realloc_fnf`), OTP-29.1.1.
    pub fn realloc_fnf(&mut self, size: usize) -> Result<(), AllocError> {
        if self.reference_count() != 1 {
            return Err(AllocError::Corrupt);
        }
        let words = Self::words_for(size, self.flags())?;
        let bytes = words
            .checked_mul(std::mem::size_of::<u64>())
            .ok_or(AllocError::OutOfBounds)?;
        let old_bytes = self.memory.len() * std::mem::size_of::<u64>();
        let ptr = match self.allocators {
            AllocatorDispatch::AllocUtil(allocators) => allocators.realloc_payload(
                binary_alc_type(self.flags()),
                self.memory.as_mut_ptr(),
                old_bytes,
                bytes,
            )?,
            AllocatorDispatch::SysAlloc => {
                let ptr = crate::raw::erts_sys_realloc(self.memory.as_mut_ptr().cast(), bytes);
                if ptr.is_null() {
                    return Err(AllocError::NoSpace);
                }
                ptr.cast::<u64>()
            }
        };
        self.memory.reset(ptr, words);
        self.memory.atomic_store(3, size as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Resize the single allocation while this is its unique owner (`erts_bin_realloc`).
    // Port of erts/emulator/beam/erl_binary.h:350 (`erts_bin_realloc`), OTP-29.1.1.
    pub fn realloc(&mut self, size: usize) {
        match self.realloc_fnf(size) {
            Ok(()) => {}
            Err(AllocError::Corrupt) => {
                panic!("erts_bin_realloc: binary is not uniquely owned")
            }
            Err(_) => erts_realloc_enomem(binary_alc_type(self.flags()), size),
        }
    }
}

impl Clone for BinaryBlock {
    fn clone(&self) -> Self {
        let old = self
            .memory
            .atomic_fetch_add(2, 1, Ordering::Relaxed)
            .expect("live binary refcount header");
        assert!(old > 0 && old < u64::MAX, "binary refcount overflow");
        Self {
            memory: WordView::new(self.memory.as_ptr().cast_mut(), self.memory.len()),
            allocators: self.allocators,
            owned: true,
        }
    }
}

impl Drop for BinaryBlock {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        // `erts_refc_dectest` is a full barrier: the last release sees every earlier write.
        let Some(previous) = self.memory.atomic_fetch_sub(2, 1, Ordering::AcqRel) else {
            return;
        };
        if previous != 1 {
            return;
        }
        match self.allocators {
            AllocatorDispatch::AllocUtil(allocators) => {
                let _ = allocators
                    .free_payload(binary_alc_type(self.flags()), self.memory.as_mut_ptr());
            }
            AllocatorDispatch::SysAlloc => {
                crate::raw::erts_sys_free(self.memory.as_mut_ptr().cast());
            }
        }
    }
}

impl AllocBlock {
    /// Allocates `words` from the allocator assigned to `allocation_type`.
    pub fn new(allocation_type: ErtsAlcType, words: usize) -> Result<Self, AllocError> {
        Self::new_at(crate::instances::thread_alloc_ix(), allocation_type, words)
    }

    /// [`AllocBlock::new`] for a scheduler that knows its allocator index
    /// ([`crate::instances::thread_alloc_ix`]) and hands it down instead of reading it from
    /// thread-local storage; `ix` must belong to the calling thread.
    pub fn new_at(
        ix: usize,
        allocation_type: ErtsAlcType,
        words: usize,
    ) -> Result<Self, AllocError> {
        let allocators = allocator_dispatch(allocation_type)?;
        let bytes = words
            .checked_mul(std::mem::size_of::<u64>())
            .ok_or(AllocError::OutOfBounds)?;
        let (handle, ptr) = if words == 0 {
            (None, std::ptr::NonNull::<u64>::dangling().as_ptr())
        } else {
            match allocators {
                AllocatorDispatch::AllocUtil(allocators) => {
                    let (handle, ptr) =
                        allocators.alloc_with_ptr_at_for(allocation_type, ix, bytes)?;
                    (Some(handle), ptr)
                }
                AllocatorDispatch::SysAlloc => {
                    let raw = crate::raw::erts_sys_alloc(bytes);
                    if raw.is_null() {
                        return Err(AllocError::NoSpace);
                    }
                    let ptr = raw.cast::<u64>();
                    (
                        Some(InstanceAllocation::from_parts(0, raw as u64, bytes)),
                        ptr,
                    )
                }
            }
        };
        Ok(Self {
            memory: WordView::new(ptr, words),
            allocation_type,
            handle,
            allocators,
        })
    }

    /// Transfer the allocation block to a raw node that will reconstruct this owner when freed.
    pub fn into_raw(mut self) -> std::ptr::NonNull<u8> {
        let pointer = std::ptr::NonNull::new(self.memory.as_mut_ptr().cast::<u8>())
            .expect("live allocation block has a pointer");
        std::mem::forget(self);
        pointer
    }

    /// Reconstruct an allocation owner transferred by [`AllocBlock::into_raw`].
    ///
    /// # Safety
    ///
    /// `pointer`, `allocation_type`, and `words` must describe one live block previously
    /// transferred by `into_raw`; no other owner may release or access it concurrently.
    #[allow(unsafe_code)]
    pub unsafe fn from_raw(
        pointer: std::ptr::NonNull<u8>,
        allocation_type: ErtsAlcType,
        words: usize,
    ) -> Self {
        assert!(words > 0, "raw allocation blocks must be nonempty");
        let bytes = words
            .checked_mul(std::mem::size_of::<u64>())
            .expect("raw allocation size fits");
        let allocators =
            allocator_dispatch(allocation_type).expect("raw allocation type is configured");
        let handle = match allocators {
            AllocatorDispatch::AllocUtil(_) => {
                // SAFETY: required by this function's contract; the payload header belongs to this
                // live allocation and records its allocator instance and allocation id.
                let (instance, id, size) =
                    crate::alloc_util::used_block_from_payload(pointer.as_ptr() as usize);
                assert!(
                    size >= bytes,
                    "raw allocation must cover its requested payload"
                );
                InstanceAllocation::from_parts(instance, id, size)
            }
            AllocatorDispatch::SysAlloc => {
                InstanceAllocation::from_parts(0, pointer.as_ptr() as u64, bytes)
            }
        };
        Self {
            memory: WordView::new(pointer.as_ptr().cast(), words),
            allocation_type,
            handle: Some(handle),
            allocators,
        }
    }

    /// Frees the block through the allocator index `ix` of the calling thread, without reading it
    /// from thread-local storage.
    pub fn release_at(mut self, ix: usize) {
        self.release_in_place_at(ix);
    }

    /// [`AllocBlock::release_at`] for a block that stays in its container: the payload is gone
    /// afterwards and the later drop frees nothing.
    #[inline]
    pub fn release_in_place_at(&mut self, ix: usize) {
        if let Some(handle) = self.handle.take() {
            match self.allocators {
                AllocatorDispatch::AllocUtil(allocators) => {
                    let _ = allocators.free_at_for(ix, self.allocation_type, handle);
                }
                AllocatorDispatch::SysAlloc => {
                    crate::raw::erts_sys_free(handle.allocation_id() as *mut u8);
                }
            }
        }
    }

    /// Resizes the payload while preserving its prefix.
    pub fn realloc(&mut self, words: usize) -> Result<(), AllocError> {
        let bytes = words
            .checked_mul(std::mem::size_of::<u64>())
            .ok_or(AllocError::OutOfBounds)?;
        match (self.handle, words) {
            (Some(handle), 0) => {
                match self.allocators {
                    AllocatorDispatch::AllocUtil(allocators) => {
                        allocators.free_at_for(
                            crate::instances::thread_alloc_ix(),
                            self.allocation_type,
                            handle,
                        )?;
                    }
                    AllocatorDispatch::SysAlloc => {
                        crate::raw::erts_sys_free(handle.allocation_id() as *mut u8);
                    }
                }
                self.handle = None;
                self.memory
                    .reset(std::ptr::NonNull::<u64>::dangling().as_ptr(), 0);
            }
            (Some(handle), _) => {
                let (handle, ptr) = match self.allocators {
                    AllocatorDispatch::AllocUtil(allocators) => {
                        allocators.realloc_with_ptr_for(self.allocation_type, handle, bytes)?
                    }
                    AllocatorDispatch::SysAlloc => {
                        let raw =
                            crate::raw::erts_sys_realloc(handle.allocation_id() as *mut u8, bytes);
                        if raw.is_null() {
                            return Err(AllocError::NoSpace);
                        }
                        (
                            InstanceAllocation::from_parts(0, raw as u64, bytes),
                            raw.cast::<u64>(),
                        )
                    }
                };
                self.handle = Some(handle);
                self.memory.reset(ptr, words);
            }
            (None, 0) => {}
            (None, _) => {
                let (handle, ptr) = match self.allocators {
                    AllocatorDispatch::AllocUtil(allocators) => allocators.alloc_with_ptr_at_for(
                        self.allocation_type,
                        crate::instances::thread_alloc_ix(),
                        bytes,
                    )?,
                    AllocatorDispatch::SysAlloc => {
                        let raw = crate::raw::erts_sys_alloc(bytes);
                        if raw.is_null() {
                            return Err(AllocError::NoSpace);
                        }
                        (
                            InstanceAllocation::from_parts(0, raw as u64, bytes),
                            raw.cast::<u64>(),
                        )
                    }
                };
                self.handle = Some(handle);
                self.memory.reset(ptr, words);
            }
        }
        Ok(())
    }

    /// Number of addressable words in this block.
    pub fn len(&self) -> usize {
        self.memory.len()
    }

    /// Whether the block has no addressable words.
    pub fn is_empty(&self) -> bool {
        self.memory.len() == 0
    }

    /// ERTS allocation type associated with this block.
    pub const fn allocation_type(&self) -> ErtsAlcType {
        self.allocation_type
    }

    /// Original allocator instance assigned when the block was created.
    pub fn instance(&self) -> usize {
        self.handle.map_or(0, InstanceAllocation::instance)
    }

    /// Returns a shared view of the allocated words.
    pub fn as_slice(&self) -> &[u64] {
        self.memory.as_slice()
    }

    /// Returns an exclusive view of the allocated words.
    pub fn as_mut_slice(&mut self) -> &mut [u64] {
        self.memory.as_mut_slice()
    }

    /// Returns the block address for existing pointer-based heap code.
    pub fn as_mut_ptr(&mut self) -> *mut u64 {
        self.memory.as_mut_ptr()
    }

    /// Returns the block address without granting mutable access to the owner.
    pub fn as_ptr(&self) -> *const u64 {
        self.memory.as_ptr()
    }

    /// Allocates `user_words` and returns the user pointer.
    ///
    /// The handle lives in a prefix of the same allocation, so the caller stores one
    /// pointer the way `ERTS_HEAP_ALLOC` stores `Eterm *heap` — no side descriptor.
    /// Port of erts/emulator/beam/erl_process.h:88 (`ERTS_HEAP_ALLOC`), OTP-29.1.1.
    pub fn detach_heap(
        allocation_type: ErtsAlcType,
        user_words: usize,
    ) -> Result<*mut u64, AllocError> {
        // erts_alloc of size 0 is never reached for an empty heap: no thread lookup either.
        if user_words == 0 {
            return Ok(std::ptr::null_mut());
        }
        Self::detach_heap_at(
            crate::instances::thread_alloc_ix(),
            allocation_type,
            user_words,
        )
    }

    /// [`AllocBlock::detach_heap`] on the allocator index `ix` of the calling thread.
    pub fn detach_heap_at(
        ix: usize,
        allocation_type: ErtsAlcType,
        user_words: usize,
    ) -> Result<*mut u64, AllocError> {
        if user_words == 0 {
            return Ok(std::ptr::null_mut());
        }
        let total = user_words
            .checked_add(HEAP_PREFIX_WORDS)
            .ok_or(AllocError::OutOfBounds)?;
        let mut block = Self::new_at(ix, allocation_type, total)?;
        let handle = block
            .handle
            .expect("a non-empty heap block has an allocator handle");
        let tag = heap_type_tag(allocation_type);
        {
            let slice = block.as_mut_slice();
            slice[0] = handle.instance() as u64;
            slice[1] = handle.allocation_id();
            slice[2] = user_words as u64;
            slice[3] = tag;
        }
        let user = block.as_ptr().wrapping_add(HEAP_PREFIX_WORDS) as *mut u64;
        // The prefix now owns the handle; dropping `block` would free the heap.
        std::mem::forget(block);
        Ok(user)
    }

    /// Frees a block produced by [`AllocBlock::detach_heap`].
    pub fn free_detached_heap(user: *mut u64) {
        // An absent heap (erts leaves OLD_HEAP null) frees nothing and needs no thread index.
        if user.is_null() {
            return;
        }
        Self::free_detached_heap_at(crate::instances::thread_alloc_ix(), user);
    }

    /// [`AllocBlock::free_detached_heap`] on the allocator index `ix` of the calling thread.
    pub fn free_detached_heap_at(ix: usize, user: *mut u64) {
        if user.is_null() {
            return;
        }
        let Some(prefix) = heap_prefix(user) else {
            return;
        };
        let allocation_type = heap_type_from_tag(prefix.tag);
        let Ok(allocators) = allocator_dispatch(allocation_type) else {
            return;
        };
        match allocators {
            AllocatorDispatch::AllocUtil(allocators) => {
                let handle =
                    InstanceAllocation::from_parts(prefix.instance, prefix.id, prefix.bytes);
                let _ = allocators.free_at_for(ix, allocation_type, handle);
            }
            AllocatorDispatch::SysAlloc => {
                crate::raw::erts_sys_free(prefix.id as *mut u8);
            }
        }
    }

    /// `ERTS_HEAP_REALLOC`: resize, preserving the user prefix, and return the user pointer.
    /// Port of erts/emulator/beam/erl_process.h:91 (`ERTS_HEAP_REALLOC`), OTP-29.1.1.
    pub fn realloc_detached_heap(
        user: *mut u64,
        new_user_words: usize,
    ) -> Result<*mut u64, AllocError> {
        if user.is_null() {
            return Self::detach_heap(ErtsAlcType::HEAP, new_user_words);
        }
        if new_user_words == 0 {
            Self::free_detached_heap(user);
            return Ok(std::ptr::null_mut());
        }
        let prefix = heap_prefix(user).ok_or(AllocError::Corrupt)?;
        let allocation_type = heap_type_from_tag(prefix.tag);
        let allocators = allocator_dispatch(allocation_type)?;
        let handle = InstanceAllocation::from_parts(prefix.instance, prefix.id, prefix.bytes);
        let new_bytes = new_user_words
            .checked_add(HEAP_PREFIX_WORDS)
            .and_then(|words| words.checked_mul(std::mem::size_of::<u64>()))
            .ok_or(AllocError::OutOfBounds)?;
        let (handle, base) = match allocators {
            AllocatorDispatch::AllocUtil(allocators) => {
                allocators.realloc_with_ptr_for(allocation_type, handle, new_bytes)?
            }
            AllocatorDispatch::SysAlloc => {
                let raw = crate::raw::erts_sys_realloc(prefix.id as *mut u8, new_bytes);
                if raw.is_null() {
                    return Err(AllocError::NoSpace);
                }
                (
                    InstanceAllocation::from_parts(0, raw as u64, new_bytes),
                    raw.cast::<u64>(),
                )
            }
        };
        let mut view = crate::raw::WordView::new(base, HEAP_PREFIX_WORDS);
        let slice = view.as_mut_slice();
        slice[0] = handle.instance() as u64;
        slice[1] = handle.allocation_id();
        slice[2] = new_user_words as u64;
        slice[3] = prefix.tag;
        Ok(base.wrapping_add(HEAP_PREFIX_WORDS))
    }

    /// Rebuilds an owned block for a detached user pointer. `as_ptr` is the user words;
    /// dropping the block frees the whole allocation, prefix included.
    pub fn reattach_heap(user: *mut u64) -> Result<Self, AllocError> {
        if user.is_null() {
            return Self::new(ErtsAlcType::OLD_HEAP, 0);
        }
        let prefix = heap_prefix(user).ok_or(AllocError::Corrupt)?;
        let allocation_type = heap_type_from_tag(prefix.tag);
        let allocators = allocator_dispatch(allocation_type)?;
        Ok(Self {
            memory: crate::raw::WordView::new(user, prefix.user_words),
            allocation_type,
            handle: Some(InstanceAllocation::from_parts(
                prefix.instance,
                prefix.id,
                prefix.bytes,
            )),
            allocators,
        })
    }

    /// User words of a detached heap block. A null pointer is an empty block.
    pub fn heap_user_slice<'a>(user: *const u64) -> &'a [u64] {
        match heap_prefix(user) {
            Some(prefix) => crate::raw::words_at(user, prefix.user_words),
            None => &[],
        }
    }

    /// Exclusive user words of a detached heap block. A null pointer is an empty block.
    pub fn heap_user_slice_mut<'a>(user: *mut u64) -> &'a mut [u64] {
        match heap_prefix(user) {
            Some(prefix) => crate::raw::words_at_mut(user, prefix.user_words),
            None => &mut [],
        }
    }

    /// User-word count of a detached heap block.
    pub fn heap_user_len(user: *const u64) -> usize {
        heap_prefix(user).map_or(0, |prefix| prefix.user_words)
    }
}

/// Words stored ahead of the user payload so a heap block is one pointer.
const HEAP_PREFIX_WORDS: usize = 4;

struct HeapPrefix {
    instance: usize,
    id: u64,
    user_words: usize,
    tag: u64,
    bytes: usize,
}

fn heap_prefix(user: *const u64) -> Option<HeapPrefix> {
    if user.is_null() {
        return None;
    }
    let base = user.wrapping_sub(HEAP_PREFIX_WORDS);
    let words = crate::raw::words_at(base, HEAP_PREFIX_WORDS);
    let user_words = words[2] as usize;
    let bytes = user_words
        .checked_add(HEAP_PREFIX_WORDS)?
        .checked_mul(std::mem::size_of::<u64>())?;
    Some(HeapPrefix {
        instance: words[0] as usize,
        id: words[1],
        user_words,
        tag: words[3],
        bytes,
    })
}

fn heap_type_tag(allocation_type: ErtsAlcType) -> u64 {
    if allocation_type == ErtsAlcType::HEAP {
        1
    } else if allocation_type == ErtsAlcType::OLD_HEAP {
        2
    } else if allocation_type == ErtsAlcType::HEAP_FRAG {
        3
    } else if allocation_type == ErtsAlcType::DB_TERM {
        4
    } else {
        0
    }
}

fn heap_type_from_tag(tag: u64) -> ErtsAlcType {
    match tag {
        2 => ErtsAlcType::OLD_HEAP,
        3 => ErtsAlcType::HEAP_FRAG,
        4 => ErtsAlcType::DB_TERM,
        _ => ErtsAlcType::HEAP,
    }
}

impl Drop for AllocBlock {
    fn drop(&mut self) {
        if self.handle.is_some() {
            self.release_in_place_at(crate::instances::thread_alloc_ix());
        }
    }
}

/// Allocators in ERTS order, starting at `ERTS_ALC_A_TEMPORARY`.
pub const ALLOCATOR_NAMES: [&str; 11] = [
    "temp_alloc",
    "sl_alloc",
    "std_alloc",
    "ll_alloc",
    "eheap_alloc",
    "ets_alloc",
    "fix_alloc",
    "literal_alloc",
    "binary_alloc",
    "driver_alloc",
    "test_alloc",
];

/// `ERTS_ALC_O_ALLOC` / `ERTS_ALC_O_REALLOC`.
#[derive(Clone, Copy)]
enum AlcOp {
    Alloc,
    Realloc,
}

/// Slogan of `erts_alc_fatal_error(ERTS_ALC_E_NOMEM, ...)`.
// Port of erts/emulator/beam/erl_alloc.c:2048-2052,2074 (`ERTS_ALC_E_NOMEM`), OTP-29.1.1.
pub fn nomem_slogan(allocation_type: ErtsAlcType, size: usize, realloc: bool) -> String {
    let op = if realloc { "reallocate" } else { "allocate" };
    let alloc_no = allocation_type.allocator();
    let allctr_name =
        if crate::raw::sys_alloc_enabled() && !crate::raw::allocator_info_entry(alloc_no).enabled {
            "sys_alloc"
        } else {
            allocation_type.allocator_name()
        };
    format!(
        "{allctr_name}: Cannot {op} {size} bytes of memory (of type \"{}\").",
        allocation_type.description()
    )
}

fn erts_alc_fatal_error(op: AlcOp, allocation_type: ErtsAlcType, size: usize) -> ! {
    // Port of erts/emulator/beam/erl_alloc.c:2033 (`erts_alc_fatal_error`) and
    // erl_init.c:2708 (`erts_exit_vv` with `ERTS_DUMP_EXIT`), OTP-29.1.1.
    // erts_exit(ERTS_DUMP_EXIT, slogan) prints the slogan (`erl_error`), then
    // erl_crash_dump.c:509/697: "\nCrash dump is being written to: %s..." / "done\n".
    let slogan = nomem_slogan(allocation_type, size, matches!(op, AlcOp::Realloc));
    let mut stderr = std::io::stderr().lock();
    let _ = write!(
        stderr,
        "{slogan}\n\nCrash dump is being written to: erl_crash.dump...done\n"
    );
    let _ = stderr.flush();
    std::process::exit(1)
}

/// `erts_alloc_enomem`: print the allocator OOM slogan and `erts_exit(ERTS_DUMP_EXIT)`.
// Port of erts/emulator/beam/erl_alloc.c:2099 (`erts_alloc_enomem`), OTP-29.1.1.
pub fn erts_alloc_enomem(allocation_type: ErtsAlcType, size: usize) -> ! {
    erts_alc_fatal_error(AlcOp::Alloc, allocation_type, size)
}

/// `erts_realloc_enomem`: print the allocator OOM slogan and `erts_exit(ERTS_DUMP_EXIT)`.
// Port of erts/emulator/beam/erl_alloc.c:2111 (`erts_realloc_enomem`), OTP-29.1.1.
pub fn erts_realloc_enomem(allocation_type: ErtsAlcType, size: usize) -> ! {
    erts_alc_fatal_error(AlcOp::Realloc, allocation_type, size)
}

/// The configured scheduler and dirty allocator instance counts.
#[derive(Clone, Copy)]
struct InstanceConfig {
    schedulers: usize,
    dirty_instances: usize,
}

static CONFIG: OnceLock<InstanceConfig> = OnceLock::new();

/// The emulator allocators have already been configured.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AlreadyConfigured;

/// Starts the emulator allocators with default allocator options.
///
/// `schedulers` is the configured `+S` total and `dirty_instances` the `+Mdai` count.
pub fn configure(schedulers: usize, dirty_instances: usize) -> Result<(), AlreadyConfigured> {
    erts_alloc_init(schedulers, dirty_instances, dirty_instances, &[])
}

/// Run the allocator portion of `erl_init.c::early_init` for a standalone test process.
pub fn start_test_allocators() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        configure(1, 0).expect("start emulator allocators");
    });
}

/// Initializes alloc_util instances with startup allocator switches.
///
/// Port of `erts_alloc_init` in `erl_alloc.c`, OTP-29.1.1: `+M` values are applied to each
/// allocator's init options before its instances are started by `erts_alcu_start`.
pub fn erts_alloc_init(
    schedulers: usize,
    dirty_cpu_schedulers: usize,
    dirty_instances: usize,
    flags: &[(&str, Option<&str>)],
) -> Result<(), AlreadyConfigured> {
    let config = InstanceConfig {
        schedulers: schedulers.max(1),
        dirty_instances,
    };
    CONFIG.set(config).map_err(|_| AlreadyConfigured)?;
    // Port of erts/emulator/beam/erl_init.c (early_init), OTP-29.1.1.
    arinsal_thr_progress::erts_thr_progress_pre_init();
    arinsal_erts_process::aux_work_tmo::erts_early_init_scheduling(
        config.schedulers + 1 + dirty_cpu_schedulers,
    );
    // erts_alloc_init has installed `erts_no_schedulers` and
    // `erts_no_dirty_alloc_instances` before `set_au_allocator` starts instances.
    // Publish both counts first so each allocator marks only normal scheduler instances as
    // owner-only; dirty instances use their configured thread-safe allocation path.
    start_allocators(config, flags);
    Ok(())
}

/// Scheduler and dirty instance counts published at allocator startup.
pub(crate) fn configured() -> Option<(usize, usize)> {
    CONFIG
        .get()
        .map(|config| (config.schedulers, config.dirty_instances))
}

/// `erts_no_dirty_alloc_instances` after `erts_alloc_init` (`+Mdai`, default 0).
// Port of erts/emulator/beam/erl_alloc.c (`erts_no_dirty_alloc_instances`), OTP-29.1.1.
pub fn dirty_alloc_instances() -> usize {
    CONFIG
        .get()
        .map(|config| config.dirty_instances)
        .unwrap_or(0)
}

struct ParsedAllocArgs {
    specs: [crate::allocator::AllocatorSpec; ALLOCATOR_NAMES.len()],
    lock_all_physical_memory: bool,
    trim_threshold: i32,
    top_pad: i32,
}

// Port of erts/emulator/beam/erl_alloc.c:1556-1858 (`handle_args`), OTP-29.1.1.
fn parse_alloc_args(schedulers: usize, flags: &[(&str, Option<&str>)]) -> ParsedAllocArgs {
    let mut specs = crate::allocator::initial_specs();
    let abandon_defaults = specs.map(|spec| spec.options.acul);
    let mut lock_all_physical_memory = false;
    let mut trim_threshold = crate::raw::ERTS_DEFAULT_TRIM_THRESHOLD;
    let mut top_pad = crate::raw::ERTS_DEFAULT_TOP_PAD;

    for &(name, value) in flags {
        let (Some(value), Some(rest)) = (value, name.strip_prefix("+M")) else {
            continue;
        };
        if rest == "ea" {
            match value {
                "min" => {
                    for (index, spec) in specs.iter_mut().enumerate() {
                        if !matches!(ALLOCATOR_CHARS[index], 'T' | 'I' | 'Z') {
                            spec.enabled = false;
                        }
                    }
                }
                "max" => {
                    for (index, spec) in specs.iter_mut().enumerate() {
                        if !matches!(ALLOCATOR_CHARS[index], 'T' | 'I' | 'Z') {
                            spec.enabled = true;
                        }
                    }
                }
                "r9c" | "r10b" | "r11b" => {
                    let defaults = crate::allocator::initial_specs();
                    for (index, spec) in specs.iter_mut().enumerate() {
                        let ch = ALLOCATOR_CHARS[index];
                        if !matches!(ch, 'I' | 'Z') {
                            *spec = defaults[index];
                        }
                        if ch == 'R' || (value == "r9c" && matches!(ch, 'S' | 'D' | 'B' | 'E')) {
                            spec.enabled = false;
                        }
                        if !matches!(ch, 'T' | 'I' | 'Z') {
                            spec.thread_specific = false;
                            spec.options.acul = 0;
                            spec.options.acful = 0;
                            spec.options.lmbcs = 5 * 1024 * 1024;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if rest == "lpm" {
            lock_all_physical_memory = value == "all";
            continue;
        }
        if rest == "Ytt" {
            if let Some(kb) = parse_signed_i32_kb(value) {
                trim_threshold = kb;
            }
            continue;
        }
        if rest == "Ytp" {
            if let Some(kb) = parse_signed_i32_kb(value) {
                top_pad = kb;
            }
            continue;
        }
        let Some((prefix, switch)) = rest.split_at_checked(1) else {
            continue;
        };
        for (index, spec) in specs.iter_mut().enumerate() {
            let alloc_char = ALLOCATOR_CHARS[index];
            if prefix.starts_with(alloc_char)
                || (prefix == "u" && !matches!(alloc_char, 'T' | 'I' | 'Z'))
            {
                apply_allocator_start_option(
                    spec,
                    switch,
                    value,
                    alloc_char,
                    abandon_defaults[index],
                );
            }
        }
    }
    for spec in &mut specs {
        spec.adjust(schedulers);
    }
    ParsedAllocArgs {
        specs,
        lock_all_physical_memory,
        trim_threshold,
        top_pad,
    }
}

fn parse_signed_i32_kb(value: &str) -> Option<i32> {
    let digits = value
        .trim_start()
        .trim_start_matches('+')
        .split(|c: char| !c.is_ascii_digit())
        .next()?;
    let kb: i32 = digits.parse().ok()?;
    if !(0..=i32::MAX / 1024).contains(&kb) {
        return None;
    }
    Some(kb * 1024)
}

const ALLOCATOR_CHARS: [char; ALLOCATOR_NAMES.len()] =
    ['T', 'S', 'D', 'L', 'H', 'E', 'F', 'I', 'B', 'R', 'Z'];

// Port of erl_alloc.c (handle_au_arg), OTP-29.1.1.
fn apply_allocator_start_option(
    spec: &mut crate::allocator::AllocatorSpec,
    switch: &str,
    value: &str,
    alloc_char: char,
    default_acul: usize,
) {
    let util = &mut spec.options;
    let amount = || {
        value
            .trim_start()
            .trim_start_matches('+')
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    };
    match switch {
        "sbct" => {
            if let Some(sbct) = parse_sbct_kilobytes(value) {
                util.sbct = sbct;
            }
        }
        "atags" => {
            let mode = match value {
                "false" => 0,
                "code" => {
                    crate::alloc_util::set_code_atags_enabled();
                    2
                }
                _ => 1,
            };
            spec.atags = mode;
            util.atags = mode;
        }
        "e" if !matches!(alloc_char, 'T' | 'I') => spec.enabled = value == "true",
        "t" if alloc_char != 'I' => {
            spec.thread_specific = value == "true";
            if !spec.thread_specific {
                util.acul = 0;
                util.acful = 0;
            }
        }
        "acul" if util.cpool.is_some() => {
            util.acul = if value == "de" {
                default_acul
            } else {
                amount().unwrap_or(util.acul)
            };
        }
        "acful" if util.cpool.is_some() => {
            util.acful = if value == "de" {
                default_acul - 20
            } else {
                amount().unwrap_or(util.acful)
            };
        }
        "acnl" if util.cpool.is_some() => util.acnl = amount().unwrap_or(util.acnl),
        "acfml" if util.cpool.is_some() => util.acfml = amount().unwrap_or(util.acfml),
        "as" if util.cpool.is_some() => {
            let strategy = match value {
                "bf" => Strategy::BestFit,
                "aobf" => Strategy::AddressOrderBestFit,
                "gf" | "af" => Strategy::GoodFit,
                "aoff" => Strategy::Aoff,
                "aoffcbf" => Strategy::AoffCbf,
                "aoffcaobf" => Strategy::AoffCaobf,
                _ => return,
            };
            spec.strategy = strategy;
            if !matches!(
                strategy,
                Strategy::Aoff | Strategy::AoffCbf | Strategy::AoffCaobf
            ) {
                util.acul = 0;
                util.acful = 0;
            }
        }
        _ => {}
    }
}

// Port of `get_kb_value` and `kb_to_bytes`, erl_alloc.c, OTP-29.1.1.
fn parse_sbct_kilobytes(value: &str) -> Option<usize> {
    let value = value.trim_start();
    let (negative, digits) = if let Some(digits) = value.strip_prefix('-') {
        (true, digits)
    } else {
        (false, value.strip_prefix('+').unwrap_or(value))
    };
    let digits = digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .collect::<Vec<_>>();
    if digits.is_empty() {
        return None;
    }
    let kilobytes = digits.iter().try_fold(0usize, |number, digit| {
        number
            .checked_mul(10)?
            .checked_add(usize::from(digit - b'0'))
    })?;
    if negative && kilobytes != 0 {
        return None;
    }
    let max = usize::MAX / 1024 + 1;
    if kilobytes > max {
        None
    } else if kilobytes == max {
        Some(usize::MAX)
    } else {
        kilobytes.checked_mul(1024)
    }
}

/// Number of instances of the allocator `name`, `None` for an unknown or absent allocator.
pub fn instance_count(name: &str) -> Option<usize> {
    allocator_by_name(name).map(ThreadSpecificAllocators::instance_count)
}

fn allocator_by_name(name: &str) -> Option<&'static ThreadSpecificAllocators> {
    let index = ALLOCATOR_NAMES.iter().position(|known| *known == name)?;
    crate::raw::allocator_entry(index).ok()
}

// Port of erl_alloc.c (erts_alloc_init), OTP-29.1.1.
fn init_mseg(config: InstanceConfig, flags: &[(&str, Option<&str>)]) {
    let mut cache = crate::mseg::CacheConfig::default();
    for &(flag, value) in flags {
        let Some(value) = value.and_then(|value| value.parse::<usize>().ok()) else {
            continue;
        };
        match flag {
            "+MMamcbf" => cache.absolute_bad_fit = value.saturating_mul(1024),
            "+MMrmcbf" => cache.relative_bad_fit = value,
            "+MMmcs" => cache.max_cache_size = value,
            _ => {}
        }
    }
    crate::mseg::erts_mseg_init(config.schedulers, config.dirty_instances, cache, flags);
}

// Port of erl_alloc.c:680-842 (`erts_alloc_init`, `set_au_allocator`, `start_au_allocator`),
// OTP-29.1.1.
fn start_allocators(config: InstanceConfig, flags: &[(&str, Option<&str>)]) {
    let parsed = parse_alloc_args(config.schedulers, flags);
    crate::raw::set_lock_all_physical_memory(parsed.lock_all_physical_memory);
    if parsed.lock_all_physical_memory
        && let Err((err, errstr)) = crate::raw::mlockall_physical_memory()
    {
        let mut stderr = std::io::stderr().lock();
        let _ = if err != 0 {
            writeln!(stderr, "Failed to lock physical memory: {errstr} ({err})")
        } else {
            writeln!(stderr, "Failed to lock physical memory: {errstr}")
        };
        let _ = stderr.flush();
        std::process::exit(1);
    }
    init_mseg(config, flags);
    // Reset `erts_allctrs_info` and mark `sys_alloc` enabled (erl_alloc.c:759-773).
    for alloc_no in 0..=crate::raw::ERTS_ALC_A_MAX {
        crate::raw::set_allocator_info(alloc_no, crate::raw::ErtsAllocatorInfo::default());
    }
    crate::raw::set_allocator_info(
        crate::raw::ERTS_ALC_A_SYSTEM,
        crate::raw::ErtsAllocatorInfo {
            alloc_util: false,
            enabled: true,
            thr_spec: 0,
        },
    );
    crate::raw::apply_sys_alloc_opts(parsed.trim_threshold, parsed.top_pad);
    // Port of erl_alloc_util.c (erts_alcu_init, erts_alcu_start), OTP-29.1.1.
    // Each default pool index names one sentinel shared by its scheduler-local instances.
    let pools = ALLOCATOR_CHARS.map(|_| CarrierPool::new());
    for spec in parsed.specs {
        if !spec.enabled {
            // Port of erl_alloc.c:885-894 (`set_au_allocator` disabled branch):
            // `af->{alloc,realloc,free} = erts_sys_*`, `ai->alloc_util = 0`, `ai->enabled = 0`.
            crate::raw::set_allocator_info(
                spec.alloc_no,
                crate::raw::ErtsAllocatorInfo {
                    alloc_util: false,
                    enabled: false,
                    thr_spec: 0,
                },
            );
            continue;
        }
        let index = spec.alloc_no - crate::allocator::ERTS_ALC_A_TEMPORARY;
        let count =
            crate::allocator::instance_count(&spec, config.schedulers, config.dirty_instances);
        let thr_spec = if spec.thread_specific { count } else { 0 };
        crate::raw::set_allocator_info(
            spec.alloc_no,
            crate::raw::ErtsAllocatorInfo {
                alloc_util: true,
                enabled: true,
                thr_spec,
            },
        );
        let pool_index = spec.options.cpool.map_or(index, |cp| {
            ALLOCATOR_CHARS.iter().position(|&name| name == cp).unwrap()
        });
        let allocators = ThreadSpecificAllocators::new_with_pool(
            count,
            spec.thread_specific,
            spec.strategy,
            spec.global_strategy,
            spec.options,
            spec.name,
            std::sync::Arc::clone(&pools[pool_index]),
        );
        crate::raw::start_allocator_entry(index, allocators);
    }
}

/// `erts_allctrs_info[a]` for allocator `name` (`"sys_alloc"`, `"temp_alloc"`, ..., `"test_alloc"`).
// Port of erts/emulator/beam/erl_alloc.c:103 (`erts_allctrs_info`), OTP-29.1.1.
pub fn allocator_info_entry(name: &str) -> Option<crate::raw::ErtsAllocatorInfo> {
    if name == "sys_alloc" {
        return Some(crate::raw::allocator_info_entry(
            crate::raw::ERTS_ALC_A_SYSTEM,
        ));
    }
    let index = ALLOCATOR_NAMES.iter().position(|known| *known == name)?;
    Some(crate::raw::allocator_info_entry(
        crate::allocator::ERTS_ALC_A_TEMPORARY + index,
    ))
}

/// Whether allocator `name` has `erts_allctrs_info[a].enabled != 0`.
// Port of erts/emulator/beam/erl_alloc.c:2934,3011 (`erts_allctrs_info[a].enabled`), OTP-29.1.1.
pub fn allocator_is_enabled(name: &str) -> bool {
    allocator_info_entry(name).is_some_and(|info| info.enabled)
}

/// Whether `+Mlpm all` locked all physical memory (`lock_all_physical_memory`).
// Port of erts/emulator/beam/erl_alloc.c:100,3004 (`lock_all_physical_memory`), OTP-29.1.1.
pub fn lock_all_physical_memory() -> bool {
    crate::raw::lock_all_physical_memory()
}

/// `system_flag(erts_alloc, {Allocator, sbct, Value})` for the alloc_util allocator `name`;
/// `None` when no such allocator exists.
pub fn try_set_dyn_sbct(name: &str, value: usize) -> Option<bool> {
    allocator_by_name(name).map(|allocators| allocators.try_set_dyn_sbct(value))
}

#[inline(always)]
pub(crate) fn allocator_dispatch(
    allocation_type: ErtsAlcType,
) -> Result<AllocatorDispatch, AllocError> {
    let alloc_no = allocation_type.allocator();
    if let Some(index) = alloc_no.checked_sub(crate::allocator::ERTS_ALC_A_TEMPORARY) {
        if let Ok(allocators) = crate::raw::allocator_entry(index) {
            return Ok(AllocatorDispatch::AllocUtil(allocators));
        }
        if crate::raw::sys_alloc_enabled() {
            return Ok(AllocatorDispatch::SysAlloc);
        }
        return Err(AllocError::InvalidAllocation);
    }
    if alloc_no == crate::raw::ERTS_ALC_A_SYSTEM && crate::raw::sys_alloc_enabled() {
        return Ok(AllocatorDispatch::SysAlloc);
    }
    Err(AllocError::InvalidAllocation)
}

#[inline]
pub(crate) fn allocator_for(
    allocation_type: ErtsAlcType,
) -> Result<&'static ThreadSpecificAllocators, AllocError> {
    let index = allocation_type
        .allocator()
        .checked_sub(crate::allocator::ERTS_ALC_A_TEMPORARY)
        .ok_or(AllocError::InvalidAllocation)?;
    crate::raw::allocator_entry(index)
}

/// Allocates one block of the fixed-size type `allocation_type` (`bytes` long, the same on every
/// call) on the instance of the calling thread, whose allocator index is `ix`; returns the handle
/// that frees it and the payload address.
///
/// Port of erts/emulator/beam/erl_alloc.h (erts_alloc of a FIXED_SIZE type, served by fix_alloc
/// through fix_cpool_alloc), OTP-29.1.1.
pub fn fix_alloc_at(
    ix: usize,
    allocation_type: ErtsAlcType,
    bytes: usize,
) -> Result<(InstanceAllocation, *mut u64), AllocError> {
    let fix_ix = allocation_type
        .fix_index()
        .ok_or(AllocError::InvalidAllocation)?;
    match allocator_dispatch(allocation_type)? {
        AllocatorDispatch::AllocUtil(allocators) => {
            allocators.fix_alloc_with_ptr_at_for(allocation_type, ix, fix_ix, bytes)
        }
        AllocatorDispatch::SysAlloc => {
            let raw = crate::raw::erts_sys_alloc(bytes);
            if raw.is_null() {
                return Err(AllocError::NoSpace);
            }
            Ok((
                InstanceAllocation::from_parts(0, raw as u64, bytes),
                raw.cast::<u64>(),
            ))
        }
    }
}

/// Allocates a fixed-size payload on the calling owner without materializing its allocation handle.
// Port of erts/emulator/beam/erl_alloc_util.c (fix_cpool_alloc), OTP-29.1.1.
#[inline(always)]
pub fn fix_alloc_payload_at(
    ix: usize,
    allocation_type: ErtsAlcType,
    bytes: usize,
) -> Result<*mut u64, AllocError> {
    let fix_ix = allocation_type
        .fix_index()
        .ok_or(AllocError::InvalidAllocation)?;
    match allocator_dispatch(allocation_type)? {
        AllocatorDispatch::AllocUtil(allocators) => {
            allocators.alloc_thr_spec_for(allocation_type, fix_ix, ix, bytes)
        }
        AllocatorDispatch::SysAlloc => {
            let raw = crate::raw::erts_sys_alloc(bytes);
            if raw.is_null() {
                return Err(AllocError::NoSpace);
            }
            Ok(raw.cast::<u64>())
        }
    }
}

/// Frees a payload allocated by [`fix_alloc_payload_at`] from the calling thread: the instance
/// named by the block's carrier puts it on its free list, any other thread queues it there.
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_free_thr_pref, get_used_allctr and
// fix_cpool_free), OTP-29.1.1.
#[inline(always)]
pub fn fix_free_payload_at(
    allocation_type: ErtsAlcType,
    payload: *mut u64,
) -> Result<(), AllocError> {
    allocation_type
        .fix_index()
        .ok_or(AllocError::InvalidAllocation)?;
    match allocator_dispatch(allocation_type)? {
        AllocatorDispatch::AllocUtil(allocators) => {
            allocators.free_payload(allocation_type, payload)
        }
        AllocatorDispatch::SysAlloc => {
            crate::raw::erts_sys_free(payload.cast());
            Ok(())
        }
    }
}

/// Frees a block from [`fix_alloc_at`] from the thread with allocator index `ix`.
///
/// Port of erts/emulator/beam/erl_alloc.h (erts_free of a FIXED_SIZE type), OTP-29.1.1.
pub fn fix_free_at(
    ix: usize,
    allocation_type: ErtsAlcType,
    handle: InstanceAllocation,
) -> Result<(), AllocError> {
    allocation_type
        .fix_index()
        .ok_or(AllocError::InvalidAllocation)?;
    match allocator_dispatch(allocation_type)? {
        AllocatorDispatch::AllocUtil(allocators) => {
            allocators.free_at_for(ix, allocation_type, handle)
        }
        AllocatorDispatch::SysAlloc => {
            crate::raw::erts_sys_free(handle.allocation_id() as *mut u8);
            Ok(())
        }
    }
}

/// One fix_alloc shrink pass of allocator instance `ix` with the fix alloc aux work flags
/// `flgs`; returns the aux work flags that can continue at once (see
/// `ThreadSpecificAllocators::fix_shrink_at`).
// Port of erts/emulator/beam/erl_alloc.c (erts_alloc_fix_alloc_shrink), OTP-29.1.1.
pub fn erts_alloc_fix_alloc_shrink(ix: usize, flgs: u32) -> u32 {
    allocator_for(ErtsAlcType::PROC)
        .and_then(|allocators| allocators.fix_shrink_at(ix, flgs))
        .unwrap_or_default()
}

/// Bytes of the fixed-size type `allocation_type` allocated and in use on `instance`
/// (`alloc_type_atoms` entries of `fix_types`), `None` for a type that is not fixed-size.
pub fn fix_bytes(allocation_type: ErtsAlcType, instance: usize) -> Option<(usize, usize)> {
    let fix_ix = allocation_type.fix_index()?;
    Some(
        allocator_for(allocation_type)
            .ok()?
            .fix_bytes(instance, fix_ix),
    )
}

/// Names of the alloc_util allocators in `ALC_A` order.
pub fn allocator_names() -> &'static [&'static str] {
    crate::allocator::ALLOC_UTIL_ALLOCATORS
}

/// Instances `1..=n` that belong to scheduler threads of the allocator `name`; the instances above
/// are dirty scheduler instances, instance 0 is global. `None` for an unknown allocator.
pub fn scheduler_instances(name: &str) -> Option<usize> {
    allocator_by_name(name).map(ThreadSpecificAllocators::scheduler_instance_count)
}

/// The `alloc_util` counters of instance `instance` of the allocator `name`.
///
/// Port of the data `erts_alcu_info` and `erts_alcu_sz_info` report, OTP-29.1.1; gathered on the
/// instance's owner.
pub fn allocator_info(name: &str, instance: usize) -> Option<crate::alloc_util::AllocatorInfo> {
    let allocators = allocator_by_name(name)?;
    (instance < allocators.instance_count()).then(|| allocators.info(instance))
}

/// Yielding carrier blockscan state for one `(allocator, aux_work_tid)` instance.
// Port of erts/emulator/beam/erl_alloc_util.c:7093-7474 (`blockscan_t`,
// `blockscan_get_specific_allocator`, `blockscan_dispatch`), OTP-29.1.1.
pub struct BlockscanState {
    allocators: &'static ThreadSpecificAllocators,
    instance: usize,
    cursor: crate::alloc_util::BlockscanCursor,
}

impl BlockscanState {
    /// Validate `(name, aux_work_tid)` (`blockscan_get_specific_allocator`) and initialize the
    /// yielding cursor + alternating dummy carriers (`blockscan_dispatch`).
    pub fn new(name: &str, aux_work_tid: usize) -> Option<Self> {
        let allocators = allocator_by_name(name)?;
        let instance = if !allocators.is_thread_specific() {
            if aux_work_tid != 0 {
                return None;
            }
            0
        } else {
            if aux_work_tid >= allocators.instance_count() {
                return None;
            }
            aux_work_tid
        };
        let cursor = allocators.init_blockscan(instance)?;
        Some(Self {
            allocators,
            instance,
            cursor,
        })
    }

    /// Current `scanner->next_op`.
    #[inline]
    pub fn next_op(&self) -> Option<crate::alloc_util::BlockscanOp> {
        self.cursor.next_op
    }

    /// Clear and return `scanner->next_op` (`scanner->next_op = NULL` while waiting for thread
    /// progress).
    #[inline]
    pub fn take_next_op(&mut self) -> Option<crate::alloc_util::BlockscanOp> {
        self.cursor.next_op.take()
    }

    /// Restore `scanner->next_op` (`continue_scan_after_thr_prgr`).
    #[inline]
    pub fn set_next_op(&mut self, op: Option<crate::alloc_util::BlockscanOp>) {
        self.cursor.next_op = op;
    }

    /// Record `scanner->current_op` (`blockscan_finish`).
    #[inline]
    pub fn set_current_op(&mut self, op: crate::alloc_util::BlockscanOp) {
        self.cursor.current_op = Some(op);
    }

    /// Execute one yielding sweep tick (`blockscan_sweep_cpool`, `blockscan_sweep_mbcs`, or
    /// `blockscan_sweep_sbcs`) on the owning `aux_work_tid` thread for `gather_ahist_scan`.
    ///
    /// Returns `true` if a sweep step ran (caller should yield / schedule continuation), or
    /// `false` when `next_op` has reached [`crate::alloc_util::BlockscanOp::Finish`].
    pub fn step_sweep(
        &mut self,
        exiting: bool,
        mut visit: impl FnMut(crate::alloc_util::AlcuAtag, usize),
        unscanned: &mut usize,
    ) -> bool {
        self.allocators
            .blockscan_step_sweep(self.instance, |allocator, thread_safe| {
                allocator.blockscan_step_sweep(
                    &mut self.cursor,
                    thread_safe,
                    exiting,
                    &mut visit,
                    unscanned,
                )
            })
    }

    /// Execute one yielding sweep tick (`blockscan_sweep_cpool`, `blockscan_sweep_mbcs`, or
    /// `blockscan_sweep_sbcs`) on the owning `aux_work_tid` thread for `gather_cinfo_scan`.
    ///
    /// Returns `true` if a sweep step ran (caller should yield / schedule continuation), or
    /// `false` when `next_op` has reached [`crate::alloc_util::BlockscanOp::Finish`].
    // Port of erts/emulator/beam/erl_alloc_util.c:8037-8109 (`gather_cinfo_scan`), OTP-29.1.1.
    pub fn step_sweep_carriers(
        &mut self,
        exiting: bool,
        hist_slot_start: u64,
        hist_slot_count: usize,
        mut visit: impl FnMut(crate::alloc_util::CarrierInfoNode),
    ) -> bool {
        self.allocators
            .blockscan_step_sweep(self.instance, |allocator, thread_safe| {
                allocator.blockscan_step_sweep_carriers(
                    &mut self.cursor,
                    thread_safe,
                    exiting,
                    hist_slot_start,
                    hist_slot_count,
                    &mut visit,
                )
            })
    }
}

/// Current allocated block bytes of the allocator `name` over all its instances
/// (`alcu_size` of erl_alloc.c).
pub fn allocator_blocks_bytes(name: &str) -> Option<u64> {
    allocator_by_name(name).map(|allocators| allocators.current_blocks_size() as u64)
}

/// Blocks of the fixed-size type `allocation_type` in use and allocated on `instance`.
pub fn fix_info(allocation_type: ErtsAlcType, instance: usize) -> Option<(usize, usize)> {
    let fix_ix = allocation_type.fix_index()?;
    Some(
        allocator_for(allocation_type)
            .ok()?
            .fix_info(instance, fix_ix),
    )
}

fn for_each_allocator(mut visit: impl FnMut(&ThreadSpecificAllocators)) {
    for index in 0..ALLOCATOR_NAMES.len() {
        if let Ok(allocators) = crate::raw::allocator_entry(index) {
            visit(allocators);
        }
    }
}

#[inline]
fn driver_handle(user: *mut u8) -> InstanceAllocation {
    let (instance, id, size) = crate::alloc_util::used_block_from_payload(user as usize);
    InstanceAllocation::from_parts(instance, id, size)
}

/// `erts_alloc(ERTS_ALC_T_DRV, bytes)` (`driver_alloc`). Null when the request cannot be served.
// Port of erts/emulator/beam/io.c (driver_alloc) and
// erl_alloc_util.c:1736 (get_used_allctr via ABLK_TO_MBC/BLK_TO_SBC -> crr->allctr), OTP-29.1.1.
pub fn driver_alloc(bytes: usize) -> *mut u8 {
    let Ok(allocators) = allocator_dispatch(ErtsAlcType::DRV) else {
        return std::ptr::null_mut();
    };
    match allocators {
        AllocatorDispatch::AllocUtil(allocators) => match allocators.alloc_thr_spec_for(
            ErtsAlcType::DRV,
            NOT_FIX,
            crate::instances::thread_alloc_ix(),
            bytes,
        ) {
            Ok(base) => base.cast::<u8>(),
            Err(_) => std::ptr::null_mut(),
        },
        AllocatorDispatch::SysAlloc => crate::raw::erts_sys_alloc(bytes),
    }
}

/// `erts_alloc(ERTS_ALC_T_NIF, bytes)` (`enif_alloc`). Null when the request cannot be served.
// Port of erts/emulator/beam/erl_nif.c (enif_alloc: erts_alloc_fnf ERTS_ALC_T_NIF), OTP-29.1.1.
pub fn nif_alloc(bytes: usize) -> *mut u8 {
    let Ok(allocators) = allocator_dispatch(ErtsAlcType::NIF) else {
        return std::ptr::null_mut();
    };
    match allocators {
        AllocatorDispatch::AllocUtil(allocators) => match allocators.alloc_thr_spec_for(
            ErtsAlcType::NIF,
            NOT_FIX,
            crate::instances::thread_alloc_ix(),
            bytes,
        ) {
            Ok(base) => base.cast::<u8>(),
            Err(_) => std::ptr::null_mut(),
        },
        AllocatorDispatch::SysAlloc => crate::raw::erts_sys_alloc(bytes),
    }
}

/// `erts_realloc` of a block from [`nif_alloc`]; a null `ptr` allocates.
// Port of erts/emulator/beam/erl_nif.c (enif_realloc: erts_realloc_fnf ERTS_ALC_T_NIF), OTP-29.1.1.
pub fn nif_realloc(ptr: *mut u8, bytes: usize) -> *mut u8 {
    if ptr.is_null() {
        return nif_alloc(bytes);
    }
    let Ok(allocators) = allocator_dispatch(ErtsAlcType::NIF) else {
        return std::ptr::null_mut();
    };
    match allocators {
        AllocatorDispatch::AllocUtil(allocators) => {
            match allocators.realloc_with_ptr_for(ErtsAlcType::NIF, driver_handle(ptr), bytes) {
                Ok((_, base)) => base.cast::<u8>(),
                Err(_) => std::ptr::null_mut(),
            }
        }
        AllocatorDispatch::SysAlloc => crate::raw::erts_sys_realloc(ptr, bytes),
    }
}

/// `erts_free` of a block from [`nif_alloc`]; null is ignored.
// Port of erts/emulator/beam/erl_nif.c (enif_free: erts_free ERTS_ALC_T_NIF), OTP-29.1.1.
pub fn nif_free(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    if let Ok(allocators) = allocator_dispatch(ErtsAlcType::NIF) {
        match allocators {
            AllocatorDispatch::AllocUtil(allocators) => {
                let _ = allocators.free_payload(ErtsAlcType::NIF, ptr.cast());
            }
            AllocatorDispatch::SysAlloc => crate::raw::erts_sys_free(ptr),
        }
    }
}

/// `erts_realloc` of a block from [`driver_alloc`]; a null `ptr` allocates.
pub fn driver_realloc(ptr: *mut u8, bytes: usize) -> *mut u8 {
    if ptr.is_null() {
        return driver_alloc(bytes);
    }
    let Ok(allocators) = allocator_dispatch(ErtsAlcType::DRV) else {
        return std::ptr::null_mut();
    };
    match allocators {
        AllocatorDispatch::AllocUtil(allocators) => {
            match allocators.realloc_with_ptr_for(ErtsAlcType::DRV, driver_handle(ptr), bytes) {
                Ok((_, base)) => base.cast::<u8>(),
                Err(_) => std::ptr::null_mut(),
            }
        }
        AllocatorDispatch::SysAlloc => crate::raw::erts_sys_realloc(ptr, bytes),
    }
}

/// `erts_alloc_fnf(allocation_type, bytes)`: a block of the allocator serving `allocation_type`,
/// on the calling thread's instance, with no header of the caller's own.
// Port of erts/emulator/beam/erl_alloc.h (erts_alloc_fnf), OTP-29.1.1.
pub fn erts_alloc_fnf(
    allocation_type: ErtsAlcType,
    bytes: usize,
) -> Result<std::ptr::NonNull<u8>, AllocError> {
    erts_alloc_fnf_at(crate::instances::thread_alloc_ix(), allocation_type, bytes)
}

/// Allocate on the calling scheduler's known allocator index.
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_alloc_thr_pref), OTP-29.1.1.
#[inline]
pub fn erts_alloc_fnf_at(
    ix: usize,
    allocation_type: ErtsAlcType,
    bytes: usize,
) -> Result<std::ptr::NonNull<u8>, AllocError> {
    match allocator_dispatch(allocation_type)? {
        AllocatorDispatch::AllocUtil(allocators) => {
            let base = allocators.alloc_thr_spec_for(
                allocation_type,
                allocation_type.fix_type_ix(),
                ix,
                bytes,
            )?;
            std::ptr::NonNull::new(base.cast::<u8>()).ok_or(AllocError::InvalidAllocation)
        }
        AllocatorDispatch::SysAlloc => {
            std::ptr::NonNull::new(crate::raw::erts_sys_alloc(bytes)).ok_or(AllocError::NoSpace)
        }
    }
}

/// Assumed cache line size (`ERTS_CACHE_LINE_SIZE`, `erl_alloc.h:242`).
pub const ERTS_CACHE_LINE_SIZE: usize = 64;

/// Permanent aligned block from `allocation_type`'s allocator; never freed.
// Port of erts/emulator/beam/erl_alloc.c:3073 (erts_alloc_permanent_aligned), OTP-29.1.1.
pub fn erts_alloc_permanent_aligned(
    allocation_type: ErtsAlcType,
    size: usize,
    alignment: usize,
) -> std::ptr::NonNull<u8> {
    debug_assert!(alignment.is_power_of_two());
    let total = size
        .checked_add(alignment - 1)
        .unwrap_or_else(|| erts_alloc_enomem(allocation_type, usize::MAX));
    let base = erts_alloc_fnf(allocation_type, total)
        .unwrap_or_else(|_| erts_alloc_enomem(allocation_type, total))
        .as_ptr();
    let aligned = base.wrapping_add(base.align_offset(alignment));
    debug_assert_eq!(aligned as usize & (alignment - 1), 0);
    std::ptr::NonNull::new(aligned).expect("aligned permanent allocation is non-null")
}

/// Permanent cache-line-aligned block from `allocation_type`'s allocator; never freed.
// Port of erts/emulator/beam/erl_alloc.h:237 (erts_alloc_permanent_cache_aligned), OTP-29.1.1.
pub fn erts_alloc_permanent_cache_aligned(
    allocation_type: ErtsAlcType,
    size: usize,
) -> std::ptr::NonNull<u8> {
    erts_alloc_permanent_aligned(allocation_type, size, ERTS_CACHE_LINE_SIZE)
}

/// `erts_free(allocation_type, block)` dispatches to the type's allocator free entry.
///
/// `block` must come from [`erts_alloc_fnf`] with the same `allocation_type` and is not used
/// again, as with `driver_free` and `msg_free`. A block of a fixed-size type must have been
/// allocated with the type's size. Free a temporary allocation from its allocating thread.
// Port of erts/emulator/beam/erl_alloc.h (erts_free), OTP-29.1.1.
#[inline]
pub fn erts_free(allocation_type: ErtsAlcType, block: std::ptr::NonNull<u8>) {
    if let Ok(allocators) = allocator_dispatch(allocation_type) {
        match allocators {
            AllocatorDispatch::AllocUtil(allocators) => {
                let _ = allocators.free_payload(allocation_type, block.as_ptr().cast());
            }
            AllocatorDispatch::SysAlloc => crate::raw::erts_sys_free(block.as_ptr()),
        }
    }
}

/// `erts_free` of a block from [`driver_alloc`]; null is ignored.
pub fn driver_free(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    if let Ok(allocators) = allocator_dispatch(ErtsAlcType::DRV) {
        match allocators {
            AllocatorDispatch::AllocUtil(allocators) => {
                let _ = allocators.free_payload(ErtsAlcType::DRV, ptr.cast());
            }
            AllocatorDispatch::SysAlloc => crate::raw::erts_sys_free(ptr),
        }
    }
}

/// Allocate `words` machine words in `ets_alloc` (`ERTS_ALC_T_DB_TERM`) without a heap prefix.
// Port of erts/emulator/beam/erl_db.h:191 (`erts_db_alloc`), OTP-29.1.1.
pub fn ets_alloc_words(words: usize) -> Result<*mut u64, AllocError> {
    if words == 0 {
        return Ok(std::ptr::null_mut());
    }
    let bytes = words
        .checked_mul(std::mem::size_of::<u64>())
        .ok_or(AllocError::OutOfBounds)?;
    match allocator_dispatch(ErtsAlcType::DB_TERM)? {
        AllocatorDispatch::AllocUtil(allocators) => allocators.alloc_thr_spec_for(
            ErtsAlcType::DB_TERM,
            NOT_FIX,
            crate::instances::thread_alloc_ix(),
            bytes,
        ),
        AllocatorDispatch::SysAlloc => {
            let raw = crate::raw::erts_sys_alloc(bytes);
            if raw.is_null() {
                return Err(AllocError::NoSpace);
            }
            Ok(raw.cast::<u64>())
        }
    }
}

/// Resize a non-fixed [`erts_alloc_fnf`] block of `old_bytes` with the same allocation type.
// Port of erts/emulator/beam/erl_alloc.h (erts_realloc), OTP-29.1.1.
pub fn erts_realloc(
    allocation_type: ErtsAlcType,
    block: std::ptr::NonNull<u8>,
    old_bytes: usize,
    new_bytes: usize,
) -> Result<std::ptr::NonNull<u8>, AllocError> {
    match allocator_dispatch(allocation_type)? {
        AllocatorDispatch::AllocUtil(allocators) => {
            let base = allocators.realloc_payload(
                allocation_type,
                block.as_ptr().cast(),
                old_bytes,
                new_bytes,
            )?;
            std::ptr::NonNull::new(base.cast::<u8>()).ok_or(AllocError::InvalidAllocation)
        }
        AllocatorDispatch::SysAlloc => {
            std::ptr::NonNull::new(crate::raw::erts_sys_realloc(block.as_ptr(), new_bytes))
                .ok_or(AllocError::NoSpace)
        }
    }
}

/// `erts_alloc(ERTS_ALC_T_MSG, bytes)`: a message node of the eheap allocator, with no header of
/// the caller's own; the owning instance is found from the block's carrier when it is freed.
// Port of erts/emulator/beam/erl_message.c (erts_alloc_message), OTP-29.1.1.
pub fn msg_alloc(bytes: usize) -> Result<std::ptr::NonNull<u8>, AllocError> {
    match msg_allocators()? {
        AllocatorDispatch::AllocUtil(allocators) => {
            let base = allocators.alloc_thr_spec_for(
                ErtsAlcType::MSG,
                NOT_FIX,
                crate::instances::thread_alloc_ix(),
                bytes,
            )?;
            std::ptr::NonNull::new(base.cast::<u8>()).ok_or(AllocError::InvalidAllocation)
        }
        AllocatorDispatch::SysAlloc => {
            std::ptr::NonNull::new(crate::raw::erts_sys_alloc(bytes)).ok_or(AllocError::NoSpace)
        }
    }
}

/// Allocate an empty message node (`ErtsMessageRef`) of `bytes`, the size given to
/// [`init_message_ref_alloc`], from the scheduler pool, falling back to `MSG_REF` fix_alloc.
// Port of `ERTS_SCHED_PREF_QUICK_ALLOC_IMPL(message_ref, ...)` (message_ref_alloc),
// erl_message.c, OTP-29.1.1.
#[inline]
pub fn msg_ref_alloc(bytes: usize) -> Result<MessageRefBlock, AllocError> {
    let (ix, scheduler) = crate::instances::thread_alloc_ix_and_scheduler();
    if scheduler
        && let Some(pool) = MSG_REF_POOL.get()
        && let Some(block) = pool.alloc(ix - 1)
    {
        return Ok(MessageRefBlock(block));
    }
    msg_ref_fix_alloc(ix, bytes)
}

/// The `erts_alloc(ERTS_ALC_T_MSG_REF, ...)` fallback of [`msg_ref_alloc`].
#[inline(never)]
fn msg_ref_fix_alloc(ix: usize, bytes: usize) -> Result<MessageRefBlock, AllocError> {
    let (_, payload) = fix_alloc_at(ix, ErtsAlcType::MSG_REF, bytes)?;
    std::ptr::NonNull::new(payload.cast::<u8>())
        .map(MessageRefBlock)
        .ok_or(AllocError::InvalidAllocation)
}

/// Free an empty message node to its SSPA chunk or to MSG_REF fix_alloc.
// Port of `message_ref_free`, erl_message.c, OTP-29.1.1.
#[inline]
pub fn msg_ref_free(block: MessageRefBlock) {
    let (ix, scheduler) = crate::instances::thread_alloc_ix_and_scheduler();
    let cix = if scheduler { (ix - 1) as isize } else { -1 };
    if let Some(pool) = MSG_REF_POOL.get()
        && pool.free(cix, block.0)
    {
        return;
    }
    msg_ref_fix_free(ix, block);
}

/// The `erts_free(ERTS_ALC_T_MSG_REF, ...)` fallback of [`msg_ref_free`].
#[inline(never)]
fn msg_ref_fix_free(_ix: usize, block: MessageRefBlock) {
    let _ = fix_free_payload_at(ErtsAlcType::MSG_REF, block.0.as_ptr().cast());
}

/// Allocate an `ErtsThrQElement_t` from the scheduler-preferred pool, then `THR_Q_EL_SL` fix_alloc.
// Port of `ERTS_SCHED_PREF_QUICK_ALLOC_IMPL(sl_element, ...)`, erl_thr_queue.c, OTP-29.1.1.
pub fn thr_q_element_alloc(bytes: usize) -> Result<std::ptr::NonNull<u8>, AllocError> {
    let (ix, scheduler) = crate::instances::thread_alloc_ix_and_scheduler();
    if ix != 0
        && scheduler
        && let Some(pool) = THR_Q_ELEMENT_POOL.get()
        && let Some(block) = pool.alloc(ix - 1)
    {
        return Ok(block);
    }
    let payload = fix_alloc_payload_at(ix, ErtsAlcType::THR_Q_EL_SL, bytes)?;
    std::ptr::NonNull::new(payload.cast::<u8>()).ok_or(AllocError::InvalidAllocation)
}

/// Free an element to its scheduler pool or to the `THR_Q_EL_SL` fix_alloc free list.
// Port of `sl_element_free`, erl_thr_queue.c, OTP-29.1.1.
pub fn thr_q_element_free(block: std::ptr::NonNull<u8>) {
    let (ix, scheduler) = crate::instances::thread_alloc_ix_and_scheduler();
    let cix = if scheduler { (ix - 1) as isize } else { -1 };
    if let Some(pool) = THR_Q_ELEMENT_POOL.get()
        && pool.free(cix, block)
    {
        return;
    }
    let _ = fix_free_payload_at(ErtsAlcType::THR_Q_EL_SL, block.as_ptr().cast());
}

pub(crate) fn pre_alloc_data_alloc(
    bytes: usize,
) -> Result<(InstanceAllocation, *mut u64), AllocError> {
    match allocator_dispatch(ErtsAlcType::PRE_ALLOC_DATA)? {
        AllocatorDispatch::AllocUtil(allocators) => allocators.alloc_with_ptr_at_for(
            ErtsAlcType::PRE_ALLOC_DATA,
            crate::instances::thread_alloc_ix(),
            bytes,
        ),
        AllocatorDispatch::SysAlloc => {
            let raw = crate::raw::erts_sys_alloc(bytes);
            if raw.is_null() {
                return Err(AllocError::NoSpace);
            }
            Ok((
                InstanceAllocation::from_parts(0, raw as u64, bytes),
                raw.cast::<u64>(),
            ))
        }
    }
}

pub(crate) fn pre_alloc_data_free(handle: InstanceAllocation) {
    if let Ok(allocators) = allocator_dispatch(ErtsAlcType::PRE_ALLOC_DATA) {
        match allocators {
            AllocatorDispatch::AllocUtil(allocators) => {
                let _ = allocators.free_at_for(
                    crate::instances::thread_alloc_ix(),
                    ErtsAlcType::PRE_ALLOC_DATA,
                    handle,
                );
            }
            AllocatorDispatch::SysAlloc => {
                crate::raw::erts_sys_free(handle.allocation_id() as *mut u8);
            }
        }
    }
}

static MSG_REF_POOL: OnceLock<crate::sspa::SspaPool> = OnceLock::new();
static THR_Q_ELEMENT_POOL: OnceLock<crate::sspa::SspaPool> = OnceLock::new();

/// Create the scheduler-preferred pool of message references of `bytes`, once; false if
/// already created or the pool cannot be created.
// Port of `init_message_ref_alloc` (ERTS_SCHED_PREF_QUICK_ALLOC_IMPL(message_ref, ...,
// ERL_MESSAGE_BUF_SZ, ...)), run by `init_message`, erl_message.c, OTP-29.1.1.
pub fn init_message_ref_alloc(bytes: usize, schedulers: usize) -> bool {
    // erl_message.h ERL_MESSAGE_BUF_SZ is 500; erl_alloc.h ERTS_PRE_ALLOC_SIZE(SZ) is SZ.
    let prealloc_size = 500;
    match crate::sspa::SspaPool::new(bytes, prealloc_size, schedulers) {
        Some(pool) => MSG_REF_POOL.set(pool).is_ok(),
        None => false,
    }
}

/// Create the scheduler-preferred pool of `ErtsThrQElement_t`, once; false if already created
/// or the pool cannot be created.
// Port of `init_sl_element_alloc` (ERTS_SCHED_PREF_QUICK_ALLOC_IMPL(sl_element, ..., 1000, ...)),
// run by `erts_thr_q_init`, erl_thr_queue.c, OTP-29.1.1.
pub fn init_thr_q_element_alloc(bytes: usize, schedulers: usize) -> bool {
    // erl_alloc.h ERTS_PRE_ALLOC_SIZE(1000) is 1000.
    let prealloc_size = 1000;
    match crate::sspa::SspaPool::new(bytes, prealloc_size, schedulers) {
        Some(pool) => THR_Q_ELEMENT_POOL.set(pool).is_ok(),
        None => false,
    }
}

/// `erts_free(ERTS_ALC_T_MSG, block)` of a block from [`msg_alloc`].
// Port of erts/emulator/beam/erl_message.c (erts_free_message), OTP-29.1.1.
pub fn msg_free(block: std::ptr::NonNull<u8>) {
    if let Ok(allocators) = msg_allocators() {
        match allocators {
            AllocatorDispatch::AllocUtil(allocators) => {
                let _ = allocators.free_payload(ErtsAlcType::MSG, block.as_ptr().cast());
            }
            AllocatorDispatch::SysAlloc => crate::raw::erts_sys_free(block.as_ptr()),
        }
    }
}

/// `erts_alloc(ERTS_ALC_T_HEAP_FRAG, bytes)`: a standalone message heap fragment of the eheap
/// allocator (`new_message_buffer`), header inline; freed by [`heap_frag_free`].
// Port of erts/emulator/beam/erl_message.c (new_message_buffer), OTP-29.1.1.
pub fn heap_frag_alloc(bytes: usize) -> Result<std::ptr::NonNull<u8>, AllocError> {
    match heap_frag_allocators()? {
        AllocatorDispatch::AllocUtil(allocators) => {
            let base = allocators.alloc_thr_spec_for(
                ErtsAlcType::HEAP_FRAG,
                NOT_FIX,
                crate::instances::thread_alloc_ix(),
                bytes,
            )?;
            std::ptr::NonNull::new(base.cast::<u8>()).ok_or(AllocError::InvalidAllocation)
        }
        AllocatorDispatch::SysAlloc => {
            std::ptr::NonNull::new(crate::raw::erts_sys_alloc(bytes)).ok_or(AllocError::NoSpace)
        }
    }
}

/// `free_message_buffer`: `erts_free(ERTS_ALC_T_HEAP_FRAG, block)` of a [`heap_frag_alloc`] block.
// Port of erts/emulator/beam/erl_message.c (free_message_buffer), OTP-29.1.1.
pub fn heap_frag_free(block: std::ptr::NonNull<u8>) {
    if let Ok(allocators) = heap_frag_allocators() {
        match allocators {
            AllocatorDispatch::AllocUtil(allocators) => {
                let _ = allocators.free_payload(ErtsAlcType::HEAP_FRAG, block.as_ptr().cast());
            }
            AllocatorDispatch::SysAlloc => crate::raw::erts_sys_free(block.as_ptr()),
        }
    }
}

/// The allocator of `ERTS_ALC_T_HEAP_FRAG`, looked up once.
#[inline(always)]
fn heap_frag_allocators() -> Result<AllocatorDispatch, AllocError> {
    static HEAP_FRAG: OnceLock<AllocatorDispatch> = OnceLock::new();
    if let Some(&allocators) = HEAP_FRAG.get() {
        return Ok(allocators);
    }
    let allocators = allocator_dispatch(ErtsAlcType::HEAP_FRAG)?;
    Ok(*HEAP_FRAG.get_or_init(|| allocators))
}

/// The allocator of `ERTS_ALC_T_MSG`, looked up once.
#[inline(always)]
fn msg_allocators() -> Result<AllocatorDispatch, AllocError> {
    static MSG: OnceLock<AllocatorDispatch> = OnceLock::new();
    if let Some(&allocators) = MSG.get() {
        return Ok(allocators);
    }
    let allocators = allocator_dispatch(ErtsAlcType::MSG)?;
    Ok(*MSG.get_or_init(|| allocators))
}

/// Apply the queued cross-thread frees of scheduler instance `instance`, on its owner.
///
/// Port of the `ERTS_SSI_AUX_WORK_DD` aux-work handler (erl_process.c, `handle_delayed_dealloc`),
/// OTP-29.1.1. The owning scheduler calls this from its aux work; any other thread waits for it.
pub fn drain_owned_deallocations(instance: usize) -> usize {
    let mut total = 0;
    for_each_allocator(|allocators| {
        if allocators.has_delayed_dealloc() && instance < allocators.instance_count() {
            total += allocators.drain_deallocations(instance).unwrap_or(0);
        }
    });
    total
}

/// Runs one unbounded delayed-deallocation pass of scheduler instance `instance` and combines
/// the follow-up work requested by its allocator instances.
pub fn flush_owned_deallocations(instance: usize) -> crate::DdStatus {
    let mut total = crate::DdStatus::default();
    for_each_allocator(|allocators| {
        if allocators.has_delayed_dealloc() && instance < allocators.instance_count() {
            let status = allocators.flush_deallocations(instance).unwrap_or_default();
            total.more_work |= status.more_work;
            total.need_thr_progress |= status.need_thr_progress;
            if let Some(value) = status.earliest_thr_progress {
                total.store_earliest_thr_prgr(value);
            }
        }
    });
    total
}

/// Runs a bounded number of delayed frees of scheduler instance `instance` for every
/// delayed-dealloc allocator. Reports any remaining frees and their earliest pending
/// thread-progress epoch.
///
/// Port of `erts_alloc_handle_delayed_dealloc`, OTP-29.1.1, as run by the owner's aux work after
/// [`notify_owner`](crate::notify_owner).
pub fn handle_owner_work(instance: usize) -> crate::DdStatus {
    let mut total = crate::DdStatus::default();
    for_each_allocator(|allocators| {
        if allocators.has_delayed_dealloc() && instance < allocators.instance_count() {
            let _ = allocators.handle_owner_work(instance, &mut total);
        }
    });
    total
}

/// Bytes of the process heap and process struct allocators (`eheap_alloc` and the process
/// struct blocks of `fix_alloc`), the PROCESSES class of `erlang:memory/0`.
pub fn process_allocation_bytes() -> u64 {
    [ErtsAlcType::HEAP, ErtsAlcType::PROC]
        .into_iter()
        .filter_map(|allocation_type| allocator_for(allocation_type).ok())
        .map(|allocators| allocators.current_blocks_size() as u64)
        .sum()
}

/// Current allocated bytes belonging to the erts `BINARY` allocation type.
// Port of erts/emulator/beam/erl_alloc.c:2124 (alcu_size), OTP-29.1.1.
pub fn binary_allocation_bytes() -> u64 {
    allocator_for(ErtsAlcType::BINARY)
        .map_or(0, |allocators| allocators.current_blocks_size() as u64)
}

/// Current allocated bytes belonging to the erts `ets_alloc` allocator (`ERTS_ALC_A_ETS`).
// Port of erts/emulator/beam/erl_alloc.c:2509 (alcu_size(ERTS_ALC_A_ETS)), OTP-29.1.1.
pub fn ets_allocation_bytes() -> u64 {
    allocator_for(ErtsAlcType::DB_TERM)
        .map_or(0, |allocators| allocators.current_blocks_size() as u64)
}

#[cfg(test)]
mod tests {
    use super::{
        AllocBlock, BinaryBlock, ErtsAlcType, FixAllocArc, FixAllocRefCount, MONITOR_SIZE,
        configure, fix_bytes, is_binary_size_ok, nomem_slogan,
    };
    use std::sync::atomic::Ordering;

    #[test]
    fn packed_allocation_types_follow_otp_fixed_range() {
        let mut fixed_count = 0;
        for entry in crate::types::ALLOCATION_TYPES {
            let ty = ErtsAlcType::from_number(entry.value).unwrap();
            assert_eq!(ty.name(), entry.name);
            assert_eq!(ty.number(), entry.value);
            if entry.allocator == "FIXED_SIZE" {
                let index = ty.fix_index().unwrap();
                assert_eq!(ErtsAlcType::from_fix_type_ix(index), ty);
                fixed_count += 1;
            } else {
                assert_eq!(ty.fix_index(), None);
            }
        }
        assert_eq!(fixed_count, crate::instances::FIX_TYPES);
        assert_eq!(ErtsAlcType::BINARY.allocator_name(), "binary_alloc");
        assert_eq!(ErtsAlcType::DRV_BINARY.allocator_name(), "binary_alloc");
    }

    #[repr(C)]
    struct MonitorPayload {
        references: std::sync::atomic::AtomicU32,
        drops: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        _payload: [u8; MONITOR_SIZE - 2 * std::mem::size_of::<usize>()],
    }

    impl FixAllocRefCount for MonitorPayload {
        const ALLOCATION_TYPE: ErtsAlcType = ErtsAlcType::MONITOR;

        fn reference_count(&self) -> &std::sync::atomic::AtomicU32 {
            &self.references
        }
    }

    impl Drop for MonitorPayload {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn new_with_builds_the_value_in_the_block_and_drops_it_once() {
        configure(1, 0).unwrap();
        let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = drops.clone();
        struct Counted([u64; 64], std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.1.fetch_add(1, Ordering::Relaxed);
            }
        }
        let boxed = super::FixAllocBox::<Counted>::new_with(|| Counted([7; 64], counter)).unwrap();
        similar_asserts::assert_eq!(boxed.0.iter().sum::<u64>(), 7 * 64);
        similar_asserts::assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(boxed);
        similar_asserts::assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn monitor_pair_uses_one_fixed_allocation_and_releases_after_last_owner() {
        const { assert!(std::mem::size_of::<MonitorPayload>() == MONITOR_SIZE) };
        configure(1, 0).unwrap();
        let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (origin, target) = FixAllocArc::new_pair_with(|| MonitorPayload {
            references: std::sync::atomic::AtomicU32::new(0),
            drops: drops.clone(),
            _payload: [0; MONITOR_SIZE - 2 * std::mem::size_of::<usize>()],
        })
        .unwrap();
        similar_asserts::assert_eq!(
            fix_bytes(ErtsAlcType::MONITOR, 0),
            Some((MONITOR_SIZE, MONITOR_SIZE))
        );
        similar_asserts::assert_eq!(origin.as_ptr(), target.as_ptr());
        similar_asserts::assert_eq!(origin.reference_count().load(Ordering::Relaxed), 2);
        let signal = origin.clone();
        similar_asserts::assert_eq!(origin.reference_count().load(Ordering::Relaxed), 3);

        drop(origin);
        drop(target);
        similar_asserts::assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(signal);
        similar_asserts::assert_eq!(drops.load(Ordering::Relaxed), 1);
        similar_asserts::assert_eq!(fix_bytes(ErtsAlcType::MONITOR, 0), Some((0, 0)));

        let (next_origin, next_target) = FixAllocArc::new_pair_with(|| MonitorPayload {
            references: std::sync::atomic::AtomicU32::new(0),
            drops: drops.clone(),
            _payload: [0; MONITOR_SIZE - 2 * std::mem::size_of::<usize>()],
        })
        .unwrap();
        similar_asserts::assert_eq!(next_origin.as_ptr(), next_target.as_ptr());
        FixAllocArc::release_pair(next_origin, next_target);
        similar_asserts::assert_eq!(drops.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn monitor_fix_list_uses_the_startup_payload_size() {
        use crate::instances::{ThreadKind, register_thread};

        configure(1, 0).unwrap();
        crate::test_progress::register_current();
        similar_asserts::assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
        let (_, payload) = super::fix_alloc_at(1, ErtsAlcType::MONITOR, MONITOR_SIZE).unwrap();
        similar_asserts::assert_eq!(
            fix_bytes(ErtsAlcType::MONITOR, 1),
            Some((MONITOR_SIZE, MONITOR_SIZE))
        );
        super::fix_free_payload_at(ErtsAlcType::MONITOR, payload).unwrap();
        similar_asserts::assert_eq!(fix_bytes(ErtsAlcType::MONITOR, 1), Some((MONITOR_SIZE, 0)));
        for allocation_type in [
            ErtsAlcType::MONITOR_TAG,
            ErtsAlcType::MONITOR_EXT,
            ErtsAlcType::MONITOR_SUSPEND,
            ErtsAlcType::ALIAS,
        ] {
            similar_asserts::assert_eq!(allocation_type.allocator_name(), "std_alloc");
            similar_asserts::assert_eq!(allocation_type.fix_index(), None);
        }
    }

    #[test]
    fn typed_block_views_survive_reallocation() {
        configure(1, 0).unwrap();
        let mut block = AllocBlock::new(ErtsAlcType::HEAP, 8).unwrap();
        assert_eq!(block.as_mut_ptr() as usize % std::mem::align_of::<u64>(), 0);
        block
            .as_mut_slice()
            .copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        block.realloc(1024).unwrap();
        assert_eq!(&block.as_slice()[..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(block.allocation_type(), ErtsAlcType::HEAP);
        assert_eq!(block.len(), 1024);
    }

    #[test]
    fn typed_block_can_be_dropped_on_another_thread() {
        configure(1, 0).unwrap();
        let block = AllocBlock::new(ErtsAlcType::HEAP_FRAG, 8).unwrap();
        std::thread::spawn(move || drop(block)).join().unwrap();
    }

    #[test]
    fn fixed_size_blocks_come_back_from_the_free_list() {
        configure(1, 0).unwrap();
        use super::{ErtsAlcType, fix_alloc_at, fix_free_at};
        let ix = crate::instances::thread_alloc_ix();
        let (first, first_ptr) = fix_alloc_at(ix, ErtsAlcType::PROC, 1200).unwrap();
        assert!(matches!(
            fix_alloc_at(ix, ErtsAlcType::PROC, 1208),
            Err(crate::alloc_util::AllocError::InvalidAllocation)
        ));
        fix_free_at(ix, ErtsAlcType::PROC, first).unwrap();
        let (second, second_ptr) = fix_alloc_at(ix, ErtsAlcType::PROC, 1200).unwrap();
        assert_eq!(first_ptr, second_ptr);
        let handle = std::thread::spawn(move || {
            let ix = crate::instances::thread_alloc_ix();
            fix_free_at(ix, ErtsAlcType::PROC, second).unwrap();
        });
        handle.join().unwrap();
        let (third, third_ptr) = fix_alloc_at(ix, ErtsAlcType::PROC, 1200).unwrap();
        assert_eq!(third_ptr, second_ptr);
        fix_free_at(ix, ErtsAlcType::PROC, third).unwrap();
        assert!(fix_alloc_at(ix, ErtsAlcType::HEAP, 8).is_err());
    }

    #[test]
    fn thread_queue_element_type_uses_fix_alloc() {
        configure(1, 0).unwrap();
        use super::ErtsAlcType;

        let ty = ErtsAlcType::THR_Q_EL_SL;
        similar_asserts::assert_eq!(ty.name(), "THR_Q_EL_SL");
        similar_asserts::assert_eq!(ty.allocator_name(), "fix_alloc");
        let block = super::thr_q_element_alloc(2 * std::mem::size_of::<usize>()).unwrap();
        super::thr_q_element_free(block);
    }

    #[test]
    fn erts_free_returns_tmp_blocks_to_the_current_instance() {
        use super::{ErtsAlcType, allocator_for, erts_alloc_fnf, erts_free};
        use crate::instances::{ThreadKind, register_thread};

        configure(2, 1).unwrap();
        let ty = ErtsAlcType::TMP;
        let allocators = allocator_for(ty).unwrap();
        for thread in [ThreadKind::Scheduler(1), ThreadKind::DirtyCpu(1)] {
            std::thread::spawn(move || {
                let ix = register_thread(thread).unwrap();
                let blocks_size = || {
                    let info = allocators.info(ix);
                    info.mbcs.blocks_size + info.sbcs.blocks_size
                };
                let bytes = blocks_size();
                for size in [160, 1024 * 1024] {
                    let block = erts_alloc_fnf(ty, size).unwrap();
                    assert!(blocks_size() > bytes);
                    erts_free(ty, block);
                    similar_asserts::assert_eq!(blocks_size(), bytes);
                    similar_asserts::assert_eq!(allocators.pending_deallocations(ix), 0);
                }
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    fn erts_free_of_a_fixed_size_type_returns_the_block_to_its_list() {
        use super::{
            ErtsAlcType, MAGIC_INDIRECTION_SIZE, allocator_for, erts_alloc_fnf, erts_free,
        };
        use crate::instances::{ThreadKind, register_thread};

        configure(2, 0).unwrap();
        arinsal_erts_process::ssi::init_sched_sleep_info(2, 0);
        crate::test_progress::register_current();
        similar_asserts::assert_eq!(register_thread(ThreadKind::Scheduler(1)), Ok(1));
        let ty = ErtsAlcType::MINDIRECTION;
        let first = erts_alloc_fnf(ty, MAGIC_INDIRECTION_SIZE).unwrap();
        erts_free(ty, first);
        let second = erts_alloc_fnf(ty, MAGIC_INDIRECTION_SIZE).unwrap();
        similar_asserts::assert_eq!(first, second);
        // A free from another thread queues the block for its owner, which lists it again.
        let address = second.as_ptr() as usize;
        std::thread::spawn(move || {
            similar_asserts::assert_eq!(register_thread(ThreadKind::Scheduler(2)), Ok(2));
            erts_free(ty, std::ptr::NonNull::new(address as *mut u8).unwrap());
        })
        .join()
        .unwrap();
        let allocators = allocator_for(ty).unwrap();
        similar_asserts::assert_eq!(allocators.pending_deallocations(1), 1);
        // erl_alloc_util.c:ddq_check_incoming first ends the batch at the only node,
        // then inserts the marker so the next pass can move the end past that node.
        similar_asserts::assert_eq!(allocators.drain_deallocations(1).unwrap(), 0);
        crate::test_progress::advance();
        similar_asserts::assert_eq!(allocators.drain_deallocations(1).unwrap(), 0);
        crate::test_progress::advance();
        similar_asserts::assert_eq!(allocators.drain_deallocations(1).unwrap(), 1);
        let third = erts_alloc_fnf(ty, MAGIC_INDIRECTION_SIZE).unwrap();
        similar_asserts::assert_eq!(third.as_ptr() as usize, address);
        erts_free(ty, third);
    }

    #[test]
    fn periodic_nocpool_shrink_gives_back_blocks_above_the_new_limit() {
        configure(1, 0).unwrap();
        use super::{ErtsAlcType, erts_alloc_fix_alloc_shrink, fix_alloc_at, fix_free_at};
        use crate::instances::{
            ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC, ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM,
        };
        let ix = crate::instances::thread_alloc_ix();
        let allocators = super::allocator_for(ErtsAlcType::PROC).unwrap();
        let fix_ix = ErtsAlcType::PROC.fix_type_ix();
        let blocks: Vec<_> = (0..40)
            .map(|_| fix_alloc_at(ix, ErtsAlcType::PROC, 1200).unwrap().0)
            .collect();
        for block in blocks {
            fix_free_at(ix, ErtsAlcType::PROC, block).unwrap();
        }
        // The first free equals the previous peak and is released. The next interval has
        // no live blocks, so lowering the limit releases 30 cached blocks per pass.
        similar_asserts::assert_eq!(allocators.fix_info(ix, fix_ix), (0, 39));
        let both = ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM | ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
        let first = erts_alloc_fix_alloc_shrink(ix, both);
        similar_asserts::assert_eq!(first, 0);
        similar_asserts::assert_eq!(allocators.fix_info(ix, fix_ix), (0, 39));
        let second = erts_alloc_fix_alloc_shrink(ix, both);
        similar_asserts::assert_eq!(second, ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC);
        similar_asserts::assert_eq!(allocators.fix_info(ix, fix_ix), (0, 9));
        let third = erts_alloc_fix_alloc_shrink(ix, ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC);
        similar_asserts::assert_eq!(third, 0);
        similar_asserts::assert_eq!(allocators.fix_info(ix, fix_ix), (0, 0));
    }

    #[test]
    fn ets_and_driver_blocks_round_trip_without_prefix() {
        configure(1, 0).unwrap();
        use super::{
            driver_alloc, driver_free, driver_realloc, erts_free, erts_realloc, ets_alloc_words,
        };
        use crate::raw::WordView;
        use std::ptr::NonNull;

        const SMALL_BYTES: usize = size_of::<[u64; 8]>();
        const LARGE_BYTES: usize = size_of::<[u64; 96 * 1024]>();
        let mut ets_ptrs = Vec::new();
        for i in 0..80_u64 {
            let p = ets_alloc_words(8).unwrap();
            let mut v = WordView::new(p, 8);
            for w in 0..8 {
                v.write_word(w, i * 100 + w as u64);
            }
            ets_ptrs.push(NonNull::new(p.cast::<u8>()).unwrap());
        }
        let grown =
            erts_realloc(ErtsAlcType::DB_TERM, ets_ptrs[0], SMALL_BYTES, LARGE_BYTES).unwrap();
        ets_ptrs[0] = grown;
        let v0 = WordView::new(grown.as_ptr().cast(), 8);
        for w in 0..8 {
            similar_asserts::assert_eq!(v0.read_word(w), Some(w as u64));
        }
        let shrunk =
            erts_realloc(ErtsAlcType::DB_TERM, ets_ptrs[0], LARGE_BYTES, SMALL_BYTES).unwrap();
        ets_ptrs[0] = shrunk;
        let v0 = WordView::new(shrunk.as_ptr().cast(), 8);
        for w in 0..8 {
            similar_asserts::assert_eq!(v0.read_word(w), Some(w as u64));
        }
        for block in ets_ptrs {
            erts_free(ErtsAlcType::DB_TERM, block);
        }

        let drv = driver_alloc(24);
        assert!(!drv.is_null());
        let mut dv = WordView::new(drv.cast::<u64>(), 3);
        dv.write_word(0, 0x1122_3344_5566_7788);
        dv.write_word(1, 0x99aa_bbcc_ddee_ff00);
        dv.write_word(2, 0xdead_beef_cafe_babe);
        let drv2 = driver_realloc(drv, 768 * 1024);
        assert!(!drv2.is_null());
        let dv2 = WordView::new(drv2.cast::<u64>(), 3);
        similar_asserts::assert_eq!(dv2.read_word(0), Some(0x1122_3344_5566_7788));
        similar_asserts::assert_eq!(dv2.read_word(1), Some(0x99aa_bbcc_ddee_ff00));
        similar_asserts::assert_eq!(dv2.read_word(2), Some(0xdead_beef_cafe_babe));
        let addr = drv2 as usize;
        std::thread::spawn(move || driver_free(addr as *mut u8))
            .join()
            .unwrap();
        super::allocator_for(ErtsAlcType::DRV)
            .unwrap()
            .drain_deallocations(crate::instances::thread_alloc_ix())
            .unwrap();
    }

    #[test]
    fn binary_nomem_slogan_matches_erts() {
        similar_asserts::assert_eq!(
            nomem_slogan(ErtsAlcType::BINARY, 32, false),
            "binary_alloc: Cannot allocate 32 bytes of memory (of type \"binary\")."
        );
        similar_asserts::assert_eq!(
            nomem_slogan(ErtsAlcType::DRV_BINARY, 8, true),
            "binary_alloc: Cannot reallocate 8 bytes of memory (of type \"drv_binary\")."
        );
    }

    #[test]
    fn binary_fnf_rejects_a_size_whose_bit_length_does_not_fit_a_word() {
        assert!(is_binary_size_ok(usize::MAX / 8));
        assert!(!is_binary_size_ok(usize::MAX / 8 + 1));
        assert!(BinaryBlock::new_fnf(usize::MAX / 8 + 1, 0, 0).is_err());
        assert!(BinaryBlock::drv_alloc_fnf(usize::MAX / 8 + 1).is_err());
    }

    #[test]
    fn binary_block_alloc_and_realloc_succeed_for_a_live_size() {
        configure(1, 0).unwrap();
        let mut block = BinaryBlock::new(16, 0, 16);
        assert_eq!(block.size(), 16);
        block.realloc(64);
        assert_eq!(block.size(), 64);
        assert!(block.realloc_fnf(usize::MAX / 8 + 1).is_err());
        let drv = BinaryBlock::drv_alloc(8);
        assert_eq!(drv.size(), 8);
        assert_eq!(drv.flags() & 2, 2);
    }

    #[test]
    fn binary_alloc_reuses_a_block_freed_on_its_scheduler() {
        use super::{ErtsAlcType, allocator_for, erts_alloc_fnf, erts_free};
        use crate::instances::{ThreadKind, register_thread};

        configure(1, 0).unwrap();
        let instance = register_thread(ThreadKind::Scheduler(1)).unwrap();
        let ty = ErtsAlcType::BINARY;
        let allocators = allocator_for(ty).unwrap();
        let bytes = BinaryBlock::HEADER_WORDS * size_of::<u64>() + 1024;
        let first = erts_alloc_fnf(ty, bytes).unwrap();
        erts_free(ty, first);
        similar_asserts::assert_eq!(allocators.pending_deallocations(instance), 0);

        let second = erts_alloc_fnf(ty, bytes).unwrap();
        similar_asserts::assert_eq!(second, first);
        erts_free(ty, second);
    }

    /// `struct binary_internals` and `orig_size` sit at the allocator payload address of
    /// every Binary variant, the bytes right after them (`offsetof(Binary, orig_bytes)`).
    #[test]
    fn binary_header_is_the_allocator_payload() {
        configure(1, 0).unwrap();
        for (flags, size) in [(0, 40), (super::BIN_FLAG_DRV, 40)] {
            let block = BinaryBlock::new(size, flags, size);
            let header = block.header_ptr();
            assert_eq!(header as usize % 8, 0);
            let word = |index: usize| block.as_slice()[index];
            assert_eq!(word(0), flags);
            assert_eq!(word(1), size as u64);
            assert_eq!(word(2), 1);
            assert_eq!(word(3), size as u64);
            assert_eq!(block.bytes().as_ptr() as usize - header as usize, 32);
            let (_, _, allocated) = crate::alloc_util::used_block_from_payload(header as usize);
            assert!(allocated >= 32 + size);
        }
    }

    /// `Binary2ErlDrvBinary` / `ErlDrvBinary2Binary`: the driver view starts at `orig_size`, and
    /// its bytes are the Binary's own `orig_bytes`.
    #[test]
    #[allow(unsafe_code)]
    fn driver_binary_overlaps_orig_size() {
        configure(1, 0).unwrap();
        let block = BinaryBlock::drv_alloc(24);
        let view = block.view();
        let driver = view.driver_binary_ptr();
        assert_eq!(driver as usize - block.header_ptr() as usize, 24);
        // SAFETY: `driver` points at the live header's `orig_size` word.
        assert_eq!(unsafe { driver.cast::<u64>().read() }, 24);
        assert_eq!(driver as usize + 8, block.bytes().as_ptr() as usize);
        assert_eq!(
            crate::raw::header_of_driver_binary(driver),
            block.header_ptr()
        );
    }

    /// `erts_bin_realloc_fnf` runs only at count one and moves `orig_size` alone.
    #[test]
    fn binary_realloc_needs_count_one_and_keeps_apparent_size() {
        configure(1, 0).unwrap();
        let mut block = BinaryBlock::new(8, 0, 8);
        let other = block.clone();
        assert_eq!(block.reference_count(), 2);
        assert!(block.realloc_fnf(64).is_err());
        assert_eq!(block.size(), 8);
        drop(other);
        assert_eq!(block.reference_count(), 1);
        block.realloc_fnf(64).unwrap();
        assert_eq!(block.size(), 64);
        assert_eq!(block.apparent_size(), 8);
        assert_eq!(block.as_slice()[3], 64);
    }

    /// Port of `erts_alloc_register_scheduler` / `erts_alloc_register_delayed_dealloc_handler_thread`
    /// (`erl_alloc.c:1927-1971`), OTP-29.1.1: `deallctr[]` contains only `tspec->enabled && tspec->dd`
    /// allocators (not `temp_alloc` or `literal_alloc` or disabled `test_alloc`), and drains queued
    /// cross-thread frees for both scheduler and aux threads.
    #[test]
    fn deallctr_registers_only_dd_allocators_and_drains_foreign_frees() {
        use super::{ErtsAlcType, allocator_for, erts_alloc_fnf, erts_free};
        use crate::instances::{
            ErtsThrAllocData, ThreadKind, erts_alloc_handle_delayed_dealloc,
            erts_alloc_register_delayed_dealloc_handler_thread, erts_alloc_register_scheduler,
        };

        configure(1, 0).unwrap();
        arinsal_erts_process::ssi::init_sched_sleep_info(1, 0);
        let expected = [
            "sl_alloc",
            "std_alloc",
            "ll_alloc",
            "eheap_alloc",
            "ets_alloc",
            "fix_alloc",
            "binary_alloc",
            "driver_alloc",
        ];

        // Aux thread (instance 0) registers only the 8 DD-enabled allocators.
        let aux_names = std::thread::spawn(|| {
            let alloc_data = ErtsThrAllocData::new();
            erts_alloc_register_delayed_dealloc_handler_thread(&alloc_data, 0);
            assert!(alloc_data.is_delayed_dealloc_handler());
            assert_eq!(alloc_data.alc_ix(), 0);
            let names = alloc_data.registered_deallctr_names();
            let status = erts_alloc_handle_delayed_dealloc(&alloc_data);
            assert!(!status.more_work);
            assert!(!status.need_thr_progress);
            names
        })
        .join()
        .unwrap();
        similar_asserts::assert_eq!(aux_names, expected);

        // Dirty scheduler registers no delayed-dealloc allocators.
        let dirty_names = std::thread::spawn(|| {
            let alloc_data = ErtsThrAllocData::new();
            erts_alloc_register_scheduler(ThreadKind::DirtyIo(1), &alloc_data).unwrap();
            assert!(!alloc_data.is_delayed_dealloc_handler());
            assert_eq!(alloc_data.alc_ix(), 0);
            alloc_data.registered_deallctr_names()
        })
        .join()
        .unwrap();
        similar_asserts::assert_eq!(dirty_names, Vec::<&str>::new());

        // Normal scheduler registers the 8 DD-enabled allocators and drains foreign frees.
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let owner = std::thread::spawn(move || {
            crate::test_progress::register_current();
            let alloc_data = ErtsThrAllocData::new();
            let ix = erts_alloc_register_scheduler(ThreadKind::Scheduler(1), &alloc_data).unwrap();
            assert!(alloc_data.is_delayed_dealloc_handler());
            assert_eq!(alloc_data.alc_ix(), ix);
            similar_asserts::assert_eq!(alloc_data.registered_deallctr_names(), expected);
            let ptr = erts_alloc_fnf(ErtsAlcType::DRV, 64).unwrap();
            tx.send(ptr.as_ptr() as usize).unwrap();
            done_rx.recv().unwrap();
            let drv = allocator_for(ErtsAlcType::DRV).unwrap();
            assert_eq!(drv.pending_deallocations(ix), 1);
            for _ in 0..8 {
                let _ = erts_alloc_handle_delayed_dealloc(&alloc_data);
                if drv.pending_deallocations(ix) == 0 {
                    break;
                }
                crate::test_progress::advance();
            }
            assert_eq!(drv.pending_deallocations(ix), 0);
        });
        let addr = rx.recv().unwrap();
        let ptr = std::ptr::NonNull::new(addr as *mut u8).unwrap();
        erts_free(ErtsAlcType::DRV, ptr);
        done_tx.send(()).unwrap();
        owner.join().unwrap();
    }

    #[test]
    fn erts_alloc_init_mea_min_routes_disabled_allocators_to_sys_alloc() {
        use super::{
            AllocBlock, BinaryBlock, ErtsAlcType, allocator_info_entry, allocator_is_enabled,
            driver_alloc, driver_free, driver_realloc, erts_alloc_fnf, erts_alloc_init, erts_free,
            erts_realloc, ets_alloc_words, fix_alloc_at, fix_alloc_payload_at, fix_free_at,
            fix_free_payload_at, heap_frag_alloc, heap_frag_free, instance_count,
            lock_all_physical_memory, msg_alloc, msg_free, nif_alloc, nif_free, nif_realloc,
            nomem_slogan,
        };

        erts_alloc_init(2, 0, 0, &[("+Mea", Some("min")), ("+Mlpm", Some("no"))]).unwrap();
        assert!(!lock_all_physical_memory());
        assert!(allocator_is_enabled("sys_alloc"));
        assert!(allocator_is_enabled("temp_alloc"));
        assert!(allocator_is_enabled("literal_alloc"));
        assert!(!allocator_info_entry("sys_alloc").unwrap().alloc_util);
        assert!(allocator_info_entry("temp_alloc").unwrap().alloc_util);
        assert!(allocator_info_entry("literal_alloc").unwrap().alloc_util);

        for disabled in [
            "sl_alloc",
            "std_alloc",
            "ll_alloc",
            "eheap_alloc",
            "ets_alloc",
            "fix_alloc",
            "binary_alloc",
            "driver_alloc",
            "test_alloc",
        ] {
            let info = allocator_info_entry(disabled).unwrap();
            assert!(!info.enabled, "{disabled} must be disabled under +Mea min");
            assert!(!info.alloc_util, "{disabled} must not report alloc_util");
            assert_eq!(info.thr_spec, 0, "{disabled} must have thr_spec == 0");
            assert!(instance_count(disabled).is_none());
        }

        // Disabled allocators report sys_alloc in OOM slogans (erl_alloc.c:2048-2052).
        similar_asserts::assert_eq!(
            nomem_slogan(ErtsAlcType::BINARY, 32, false),
            "sys_alloc: Cannot allocate 32 bytes of memory (of type \"binary\")."
        );
        similar_asserts::assert_eq!(
            nomem_slogan(ErtsAlcType::LOADER_TMP, 16, false),
            "temp_alloc: Cannot allocate 16 bytes of memory (of type \"loader_tmp\")."
        );

        // Exercise every disabled allocator route through sys_alloc.
        let mut blk = AllocBlock::new(ErtsAlcType::HEAP, 8).unwrap();
        blk.as_mut_slice().fill(0xdead_beef);
        blk.realloc(16).unwrap();
        assert_eq!(blk.as_slice()[0], 0xdead_beef);
        drop(blk);

        let heap = AllocBlock::detach_heap(ErtsAlcType::HEAP, 8).unwrap();
        let heap = AllocBlock::realloc_detached_heap(heap, 16).unwrap();
        AllocBlock::free_detached_heap(heap);

        let mut bin = BinaryBlock::new(24, 0, 24);
        bin.bytes_mut_unique().unwrap().fill(0x5a);
        bin.realloc(64);
        assert_eq!(bin.bytes()[0], 0x5a);
        drop(bin);

        let (fix_handle, fix_ptr) = fix_alloc_at(0, ErtsAlcType::PROC, 128).unwrap();
        assert!(!fix_ptr.is_null());
        fix_free_at(0, ErtsAlcType::PROC, fix_handle).unwrap();

        let fix_payload = fix_alloc_payload_at(0, ErtsAlcType::MONITOR, MONITOR_SIZE).unwrap();
        assert!(!fix_payload.is_null());
        fix_free_payload_at(ErtsAlcType::MONITOR, fix_payload).unwrap();

        let drv = driver_alloc(32);
        assert!(!drv.is_null());
        let drv = driver_realloc(drv, 96);
        assert!(!drv.is_null());
        driver_free(drv);

        let nif = nif_alloc(32);
        assert!(!nif.is_null());
        let nif = nif_realloc(nif, 96);
        assert!(!nif.is_null());
        nif_free(nif);

        let ets_ptr = ets_alloc_words(12).unwrap();
        assert!(!ets_ptr.is_null());
        erts_free(
            ErtsAlcType::DB_TERM,
            std::ptr::NonNull::new(ets_ptr.cast::<u8>()).unwrap(),
        );

        let std_ptr = erts_alloc_fnf(ErtsAlcType::ETHR_STD, 48).unwrap();
        let std_ptr = erts_realloc(ErtsAlcType::ETHR_STD, std_ptr, 48, 128).unwrap();
        erts_free(ErtsAlcType::ETHR_STD, std_ptr);

        let msg = msg_alloc(64).unwrap();
        msg_free(msg);

        let frag = heap_frag_alloc(64).unwrap();
        heap_frag_free(frag);
    }

    #[test]
    fn erts_alloc_init_respects_flag_order_for_enable_and_disable() {
        use super::{allocator_is_enabled, erts_alloc_init, instance_count};

        erts_alloc_init(
            2,
            0,
            0,
            &[
                ("+Mea", Some("min")),
                ("+MEe", Some("true")),
                ("+MZe", Some("true")),
            ],
        )
        .unwrap();
        assert!(allocator_is_enabled("temp_alloc"));
        assert!(allocator_is_enabled("literal_alloc"));
        assert!(allocator_is_enabled("ets_alloc"));
        assert!(allocator_is_enabled("test_alloc"));
        assert!(!allocator_is_enabled("binary_alloc"));
        assert!(!allocator_is_enabled("std_alloc"));
        assert_eq!(instance_count("ets_alloc"), Some(3));
        assert_eq!(instance_count("test_alloc"), Some(3));
        assert_eq!(instance_count("binary_alloc"), None);
    }
}

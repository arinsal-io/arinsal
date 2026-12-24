//! Allocation origin tags (`+M<S>atags`) written at the end of a block (`alcu_atag_t`).
//! Port of erts/emulator/beam/erl_alloc_util.c (set_alloc_tag), OTP-29.1.1.

use super::{ATAG_SIZE, WORD};
use std::sync::atomic::{AtomicBool, Ordering};

/// Atom index of `am_system`, verified against `arinsal_term::atoms::SYSTEM` at compile time.
pub const AM_SYSTEM_ATOM_INDEX: u32 = 688;
/// Number of low bits reserved in `alcu_atag_t.packed` for `ERTS_ALC_T2N(type)` (`ERTS_ALC_N_BITS`).
// Port of erts/emulator/beam/erl_alloc_util.c:171-193, OTP-29.1.1.
const ERTS_ALC_N_BITS: u32 = 8;
const ERTS_ALC_N_MASK: usize = (1usize << ERTS_ALC_N_BITS) - 1;
const MAX_ATAG_ATOM_ID: usize = usize::MAX >> ERTS_ALC_N_BITS;

/// Global flag enabled when any allocator is configured with `+M<S>atags code`.
// Port of erts/emulator/beam/erl_alloc_util.c:800 (`erts_alcu_enable_code_atags`), OTP-29.1.1.
static ERTS_ALCU_ENABLE_CODE_ATAGS: AtomicBool = AtomicBool::new(false);

/// Whether code allocation tags (`+M<S>atags code`) are enabled for the emulator.
// Port of erts/emulator/beam/erl_alloc_util.h:187 (`erts_alcu_enable_code_atags`), OTP-29.1.1.
#[inline(always)]
pub fn erts_alcu_enable_code_atags() -> bool {
    ERTS_ALCU_ENABLE_CODE_ATAGS.load(Ordering::Relaxed)
}

/// Enable code allocation tags (`erts_alcu_enable_code_atags = 1`).
// Port of erts/emulator/beam/erl_alloc.c:1411 (`+M<S>atags code`), OTP-29.1.1.
pub(crate) fn set_code_atags_enabled() {
    ERTS_ALCU_ENABLE_CODE_ATAGS.store(true, Ordering::Relaxed);
}

/// Per-block allocation origin tag stored at the end of a tagged block (`alcu_atag_t`).
// Port of erts/emulator/beam/erl_alloc_util.c:166-193 (`alcu_atag_t`), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AlcuAtag {
    /// Packed identifying atom index (`>> ERTS_ALC_N_BITS`) and `ERTS_ALC_T2N(type)`.
    pub packed: usize,
    /// `THE_NON_VALUE` (0), internal pid, internal port, or continuation pointer (`make_cp(p->i)`).
    pub term: u64,
}

const _: () = {
    assert!(std::mem::size_of::<AlcuAtag>() == ATAG_SIZE);
    assert!(std::mem::offset_of!(AlcuAtag, packed) == 0);
    assert!(std::mem::offset_of!(AlcuAtag, term) == WORD);
};

impl AlcuAtag {
    /// Atom index of the identifying NIF/driver or `system` (`ATAG_PACKED_ID`).
    #[inline(always)]
    pub const fn id_atom_index(self) -> u32 {
        (self.packed >> ERTS_ALC_N_BITS) as u32
    }

    /// Allocation type number `ERTS_ALC_T2N(type)` (`ATAG_PACKED_TYPE`).
    #[inline(always)]
    pub const fn type_number(self) -> usize {
        self.packed & ERTS_ALC_N_MASK
    }
}

/// Write the allocation origin tag at the end of the allocated block whose payload starts at
/// `payload`, and set `ATAG_BLK_HDR_FLG` in its header word.
///
/// Attribution priority matches `erl_alloc_util.c:802-854` (`set_alloc_tag`):
/// 1. Default `id = am_system`, `term = THE_NON_VALUE`.
/// 2. If `esdp->current_nif` is set and its module is still loaded, `id = mod->module`.
/// 3. If `esdp->current_port` is set (takes precedence over `current_process` during immediate
///    driver calls), `id = p->drv_ptr->name_atom` and `term = p->common.id`.
/// 4. Else if `esdp->current_process` is set, `term = make_cp(p->i)` when `atags > 1`, else
///    `term = p->common.id`.
// Port of erts/emulator/beam/erl_alloc_util.c:802-854 (`set_alloc_tag`), OTP-29.1.1.
#[inline(never)]
pub(crate) fn set_alloc_tag(
    atags: u8,
    payload: *mut u64,
    allocation_type: crate::typed::ErtsAlcType,
) {
    debug_assert!(!payload.is_null());
    debug_assert!(atags != 0);
    let code_atags = atags > 1;
    debug_assert!(!code_atags || erts_alcu_enable_code_atags());
    let (id, term) = arinsal_erts_process::current_alloc_origin(code_atags, AM_SYSTEM_ATOM_INDEX);

    let atom_id = if (id as usize) <= MAX_ATAG_ATOM_ID {
        id as usize
    } else {
        AM_SYSTEM_ATOM_INDEX as usize
    };
    let type_num = allocation_type.type_index();
    debug_assert!(type_num <= ERTS_ALC_N_MASK);
    let packed = (atom_id << ERTS_ALC_N_BITS) | (type_num & ERTS_ALC_N_MASK);
    crate::raw::write_block_alloc_tag(payload, AlcuAtag { packed, term });
}

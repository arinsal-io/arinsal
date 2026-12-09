//! Link-time references to the BIF entries used by BeamAsm.
//! Port of erts/emulator/beam/erl_bif_table.h and export.h, OTP-29.1.1.

#[cfg(target_arch = "x86_64")]
use arinsal_beamasm::beam_asm_module::BeamModuleAssembler;
use arinsal_beamasm::common::args::ArgVal;
#[cfg(target_arch = "aarch64")]
use arinsal_beamasm::module::BeamModuleAssembler;

/// `stp->ba = beamasm_new_assembler(...)`: the loader state owns the module assembler until
/// [`beamasm_delete_assembler`].
// Port of erts/emulator/beam/jit/asm_load.c:50-53 (beam_load_prepare_emit), OTP-29.1.1.
pub(crate) fn set_ba(stp: &mut arinsal_beamops::LoaderState, ba: BeamModuleAssembler) {
    debug_assert!(stp.ba.is_null());
    stp.ba = Box::into_raw(Box::new(ba)).cast();
}

/// `stp->ba`, `None` before `beam_load_prepare_emit` and after `beamasm_delete_assembler`.
pub fn beamasm_ba(stp: &arinsal_beamops::LoaderState) -> Option<&BeamModuleAssembler> {
    // SAFETY: `stp.ba` is null or the assembler `set_ba` boxed, owned by `stp` until
    // `beamasm_delete_assembler`; the borrow of `stp` covers the view.
    unsafe { stp.ba.cast::<BeamModuleAssembler>().as_ref() }
}

/// `stp->ba`, to emit into.
pub fn beamasm_ba_mut(stp: &mut arinsal_beamops::LoaderState) -> Option<&mut BeamModuleAssembler> {
    // SAFETY: as in `beamasm_ba`; `&mut stp` makes the view exclusive.
    unsafe { stp.ba.cast::<BeamModuleAssembler>().as_mut() }
}

/// `f(stp->ba, stp)`: the emit writes the assembler and the loader state together.
pub(crate) fn with_ba<R>(
    stp: &mut arinsal_beamops::LoaderState,
    f: impl FnOnce(&mut BeamModuleAssembler, &mut arinsal_beamops::LoaderState) -> R,
) -> R {
    let ba = stp.ba.cast::<BeamModuleAssembler>();
    assert!(!ba.is_null(), "stp->ba of beam_load_prepare_emit");
    // SAFETY: `ba` is the assembler `set_ba` boxed, a block of its own that `stp` reaches only
    // through this pointer, which `f` cannot follow without `unsafe`: the two borrows are
    // disjoint. `&mut stp` makes the assembler's borrow exclusive.
    f(unsafe { &mut *ba }, stp)
}

/// `beam_load_emit_op(stp, tmp_op)` with `tmp_op = stp->genop`: `f` gets the generic
/// instruction's number and operands and `stp`.
// Port of erts/emulator/beam/beam_load.c:648-650 (load_code), OTP-29.1.1.
pub(crate) fn with_genop<R>(
    stp: &mut arinsal_beamops::LoaderState,
    f: impl FnOnce(u16, &mut [arinsal_beamops::BeamOpArg], &mut arinsal_beamops::LoaderState) -> R,
) -> R {
    // SAFETY: the callers' `f` is the JIT's `beam_load_emit_op`, which emits into `stp->ba`
    // and records lines, labels and functions in `stp`; it never reads, frees or rewrites a
    // generic instruction (no `LoadCode` method, `select_specific` or `beamopallocator_dtor`).
    unsafe { stp.with_genop(f) }
}

/// The operand loop of `beam_load_emit_op`: `massage(i, curr)` gives the `ArgVal` operand `i`
/// becomes, written over it in place (`curr->type = ...; curr->val = ...`); on success the
/// operands are read back as the `Span<const ArgVal>` `beamasm_emit` hands the emitters.
// Port of erts/emulator/beam/jit/asm_load.c:375-620 (beam_load_emit_op, the operand loop)
// and beam_asm.hpp (`Span<const ArgVal>` over `op->a`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn massage_in_place<E>(
    operands: &mut [arinsal_beamops::BeamOpArg],
    mut massage: impl FnMut(usize, arinsal_beamops::BeamOpArg) -> Result<ArgVal, E>,
) -> Result<&[ArgVal], E> {
    for (i, curr) in operands.iter_mut().enumerate() {
        let arg = massage(i, *curr)?;
        curr.ty = arg.ty as u8;
        curr.val = arg.val;
    }
    // SAFETY: `ArgVal` has `BeamOpArg`'s layout (asserted next to its definition), and every
    // operand's `ty` was just written from an `ArgVal::Type` discriminant, so each element is
    // a valid `ArgVal`. The view borrows `operands` for its lifetime.
    Ok(unsafe { std::slice::from_raw_parts(operands.as_ptr().cast::<ArgVal>(), operands.len()) })
}

/// `beamasm_delete_assembler(stp->ba); stp->ba = NULL`.
// Port of erts/emulator/beam/jit/asm_load.c:294-297 (beam_load_prepared_dtor) and
// beam_jit_main.cpp:607-612 (beamasm_delete_assembler), OTP-29.1.1.
pub fn beamasm_delete_assembler(stp: &mut arinsal_beamops::LoaderState) {
    let ba = std::mem::replace(&mut stp.ba, std::ptr::null_mut());
    if !ba.is_null() {
        // SAFETY: `ba` came from `Box::into_raw` in `set_ba` and is taken back once: the field
        // is null from now on.
        drop(unsafe { Box::from_raw(ba.cast::<BeamModuleAssembler>()) });
    }
}

pub(crate) fn emit_with_file<R>(
    assembler: &mut BeamModuleAssembler,
    file: &arinsal_beam::BeamFile,
    emit: impl FnOnce(&mut BeamModuleAssembler) -> R,
) -> R {
    // SAFETY: both emitters mutate the assembler in place while producing a single instruction.
    unsafe { assembler.with_beam_file(file, emit) }
}

mod bif {
    use arinsal_beamops::{bif_table, erts_active_export_entry};
    use arinsal_spec::erl_bif_table::{BIF_SEND_2, Bif, bif_trap_exports__};
    use arinsal_term::Atom;

    // SAFETY: the bif.c port defines send_2 with the same ABI. Emitters take its address.
    unsafe extern "C" {
        safe fn send_2(c_p: *mut arinsal_beamasm::ProcessHeader, reg: *mut u64, i: u64) -> u64;
    }
    const _: arinsal_beamasm::common::beam_jit_common_hpp::Send2Fn = send_2;

    /// `bif_table[erts_active_export_entry(m, f, a)->bif_number].f`.
    // Port of erts/emulator/beam/jit/x86/instr_bif.cpp:912-927 (emit_call_bif_mfa), OTP-29.1.1.
    pub(crate) fn bif_mfa(module: u32, function: u32, arity: u32) -> Result<usize, String> {
        erts_active_export_entry((Atom(module), Atom(function), arity))
            .and_then(|e| usize::try_from(e.bif_number()).ok())
            .map(|number| bif_table[number].f as usize)
            .ok_or_else(|| format!("no body for BIF {module}:{function}/{arity}"))
    }

    // Port of erts/emulator/beam/jit/x86/instr_bif.cpp:687-705 (emit_send), OTP-29.1.1.
    pub(crate) fn send_target() -> (usize, usize) {
        let export = bif_trap_exports__[BIF_SEND_2]
            .get()
            .expect("send trap export initialized before loading code");
        (std::ptr::from_ref(export) as usize, send_2 as Bif as usize)
    }
}

pub(crate) use bif::{bif_mfa, send_target};

// Port of erts/emulator/beam/jit/arm/instr_common.cpp, OTP-29.1.1. The module
// assembler embeds the addresses of these runtime functions.
#[cfg(target_arch = "aarch64")]
unsafe extern "C" {
    pub(crate) safe fn erts_pd_hash_get(c_p: *mut arinsal_beamasm::ProcessHeader, key: u64) -> u64;
    pub(crate) safe fn raw_raise(
        trace: u64,
        class: u64,
        value: u64,
        c_p: *mut arinsal_beamasm::ProcessHeader,
    ) -> i32;
    pub(crate) safe fn build_stacktrace(
        c_p: *mut arinsal_beamasm::ProcessHeader,
        trace: u64,
    ) -> u64;
    pub(crate) safe fn big_to_double(term: u64, result: *mut f64) -> i32;
}
#[cfg(target_arch = "aarch64")]
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsPdHashGetFn = erts_pd_hash_get;
#[cfg(target_arch = "aarch64")]
const _: arinsal_beamasm::common::beam_jit_common_hpp::RawRaiseFn = raw_raise;
#[cfg(target_arch = "aarch64")]
const _: arinsal_beamasm::common::beam_jit_common_hpp::BuildStacktraceFn = build_stacktrace;
#[cfg(target_arch = "aarch64")]
const _: arinsal_beamasm::common::beam_jit_common_hpp::BigToDoubleFn = big_to_double;

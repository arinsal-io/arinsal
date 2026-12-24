//! The `save_calls` ring buffer of a process.
//!
//! Port of erts/emulator/beam/erl_trace.c (save_calls) and the `struct saved_calls` of
//! erl_process.h, OTP-29.1.1.

use super::flags::is_sensitive;
use crate::Process;
use arinsal_beamasm::ProcessHeader;

/// One entry of a process's `save_calls` buffer.
// Port of erts/emulator/beam/erl_trace.c:70 (exp_send, exp_receive, exp_timeout), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) enum SavedCall {
    Export(usize),
    Send,
    Receive,
    Timeout,
}

/// The circular `save_calls` buffer (`struct saved_calls`).
pub(crate) struct SavedCalls {
    len: usize,
    cur: usize,
    n: usize,
    ct: Vec<Option<SavedCall>>,
}

/// Bytes of the `save_calls` buffer of `process`, 0 without one.
// Port of erts/emulator/beam/erl_process_dump.c:188-192 (erts_process_memory:
// `sizeof(struct saved_calls) + (scb->len-1) * sizeof(scb->ct[0])`), OTP-29.1.1.
pub(crate) fn saved_calls_bytes(process: &Process) -> usize {
    crate::proc_create::raw::erts_psd_get::<SavedCalls>(
        process.psd(),
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
    )
    .map_or(0, |scb| {
        std::mem::size_of::<SavedCalls>() + scb.ct.len() * std::mem::size_of::<Option<SavedCall>>()
    })
}

/// Whether the process's PSD has a `save_calls` buffer (`ERTS_PROC_GET_SAVED_CALLS_BUF`).
#[inline(always)]
pub(crate) fn saves_calls(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
) -> bool {
    crate::proc_create::raw::erts_psd_get::<SavedCalls>(
        psd,
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
    )
    .is_some()
}

/// Replaces the `save_calls` buffer of `process` and returns the old length.
// Port of erts/emulator/beam/bif.c:1907-1950 (process_flag save_calls), OTP-29.1.1.
pub(crate) fn set_save_calls(
    psd: &mut std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    len: usize,
) -> usize {
    let new = (len != 0).then(|| {
        Box::new(SavedCalls {
            len,
            cur: 0,
            n: 0,
            ct: vec![None; len],
        })
    });
    let old = crate::proc_create::raw::erts_psd_set(
        psd,
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
        new,
    );
    old.as_ref().map_or(0, |scb| scb.len)
}

/// Records a call in the buffer of `process`, unless it is sensitive.
// Port of erts/emulator/beam/erl_trace.c:1409 (save_calls), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn save_call(p: &mut crate::CP<'_>, call: SavedCall) {
    if is_sensitive(p.process()) {
        return;
    }
    let Some(scb) = crate::proc_create::raw::erts_psd_get_mut::<SavedCalls>(
        p.psd_mut(),
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
    ) else {
        return;
    };
    scb.ct[scb.cur] = Some(call);
    scb.cur += 1;
    if scb.cur >= scb.len {
        scb.cur = 0;
    }
    if scb.n < scb.len {
        scb.n += 1;
    }
}

/// Stores the caller's `Export *` in the same slot that erts stores in `saved_calls.ct`.
fn save_export_call(p: &mut crate::CP<'_>, export: usize) {
    save_call(p, SavedCall::Export(export));
}

/// Records an export in the process's circular saved-call buffer.
// Port of erts/emulator/beam/erl_trace.c:1409-1425 (save_calls), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn save_calls(c_p: *mut ProcessHeader, export: usize) {
    let p = &mut crate::CP::bif_p(c_p);
    save_export_call(p, export);
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::SaveCallsFn = save_calls;

/// Reads the MFA stored in a stable export entry.
pub(crate) fn saved_export_mfa(
    export: usize,
) -> Option<(arinsal_term::Atom, arinsal_term::Atom, u32)> {
    crate::raw::beam_common_ffi::export_mfa(export)
}

/// Saved calls, newest first.
pub(crate) fn saved_calls(process: &Process) -> Option<Vec<SavedCall>> {
    let scb = crate::proc_create::raw::erts_psd_get::<SavedCalls>(
        process.psd(),
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
    )?;
    Some(
        (0..scb.n)
            .filter_map(|i| {
                let j = (scb.cur + scb.len - i - 1) % scb.len;
                scb.ct[j]
            })
            .collect(),
    )
}

#[cfg(test)]
mod runtime_symbol_tests {
    #[test]
    fn save_calls_symbol_has_erts_signature() {
        let _: extern "C" fn(*mut arinsal_beamasm::ProcessHeader, usize) = super::save_calls;
    }
}

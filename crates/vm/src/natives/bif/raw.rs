//! Port of erts/emulator/beam/bif.c (setelement_3), OTP-29.1.1.

use arinsal_term::raw::Tuple;

/// Copy the header and elements into the freshly reserved `hp`, then replace slot `ix`.
/// The caller passes the tuple's full word size, a checked 1-based slot and the BIF registers.
// Port of erts/emulator/beam/bif.c:2995-3001 (setelement_3), OTP-29.1.1.
#[inline(always)]
pub(super) fn copy_setelement(
    hp: *mut u64,
    source: Tuple<'_>,
    size: usize,
    ix: usize,
    reg: *const u64,
) -> u64 {
    let source = source.term().word().wrapping_sub(2) as *const u64;
    // SAFETY: HAlloc reserves `size` words disjoint from the live tuple. The checked slot is
    // within the copy, and the BIF argument vector retains its three words until return.
    let result = unsafe {
        let result = libc::memcpy(hp.cast(), source.cast(), size * size_of::<u64>()).cast::<u64>();
        result.add(ix).write(reg.add(2).read());
        result
    };
    result as u64 + 2
}

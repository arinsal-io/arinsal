// Port of erts/emulator/beam/erl_process_dump.c (erts_process_memory), OTP-29.1.1.
//! The memory a process occupies, as `process_info(P, memory)` and the process dump report it.

/// `erts_process_memory(p, 0)`: bytes of the process structure, its links and monitors (unless
/// it is exiting), its heaps, its message queue, a grown `arg_reg`, its PSD, its saved calls
/// buffer and its dictionary. Only the inner queue is counted: `process_info(P, memory)` has
/// `ERTS_PI_FLAG_NEED_MSGQ`, which moves the middle queue there first.
// Port of erts/emulator/beam/erl_process_dump.c:117 (erts_process_memory with
// include_sigs_in_transit == 0), OTP-29.1.1.
pub(crate) fn erts_process_memory(p: &mut crate::CP<'_>) -> usize {
    let word = std::mem::size_of::<arinsal_term::Term>();
    let mut size = crate::Process::ALLOCATION_SIZE;
    if !crate::raw::dirty_shadow::process_is_exiting(p.process()) {
        size += p
            .process()
            .links()
            .iter()
            .map(|link| link.size())
            .sum::<usize>();
        size += p
            .process()
            .monitors()
            .iter()
            .map(|mon| mon.size())
            .sum::<usize>();
        size += p
            .process()
            .lt_monitors()
            .iter()
            .map(|mon| mon.size())
            .sum::<usize>();
    }
    // `(p->heap_sz + p->mbuf_sz)`, the abandoned heap's replacement, and the old heap.
    size += (p.heap().heap_size_words() + p.heap().abi.mbuf_sz) * word;
    if p.heap().has_abandoned_heap() {
        size += p.heap().capacity_words() * word;
    }
    size += p.heap().old_heap_words() * word;
    size += p.msgq().memory_bytes(crate::erl_init::erts_globals());
    size += p.process().arg_reg_bytes();
    if !p
        .process()
        .psd()
        .load(std::sync::atomic::Ordering::Acquire)
        .is_null()
    {
        size += std::mem::size_of::<crate::proc_create::raw::ErtsPSD>();
    }
    size += crate::trace::saved_calls_bytes(p.process());
    // erts_dicts_mem_size(p).
    size += p
        .process()
        .dictionary()
        .as_ref()
        .map_or(0, |dict| dict.memory_bytes());
    size
}

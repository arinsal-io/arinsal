pub use crate::proc_ref::raw::with_task_main_lock;
mod ets;

/// Allocate and initialize the permanent MSACC record (erl_msacc.c, OTP-29.1.1).
pub fn erts_msacc_init_thread(thread_type: &'static str, id: usize, managed: bool) {
    use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
    use arinsal_erts_process::msacc::raw::{ALLOCATION_WORDS, init_thread};
    let id = arinsal_term::Term::small(id as i64).expect("msacc thread id fits a small integer");
    let allocation = AllocBlock::new(ErtsAlcType::MSACC, ALLOCATION_WORDS)
        .unwrap_or_else(|_| std::process::abort());
    // SAFETY: AllocBlock supplies the required aligned storage, retained until runtime exit.
    unsafe {
        init_thread(
            allocation.into_raw().cast(),
            thread_type,
            id.word(),
            managed,
        )
    };
}

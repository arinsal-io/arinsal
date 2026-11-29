//! Port of erts/emulator/beam/utils.c (do_allocate_logger_message, do_send_logger_message,
//! do_send_to_logger), OTP-29.1.1.

use crate::erl_trace::{SysMsgQ, SysMsgType, enqueue_sys_msg, erts_get_system_logger};
use arinsal_term::message::{MessageHeap, MessageHeapBlock};
use arinsal_term::{ProcessHeap, Term, TermBuilder, TermError, atoms};

/// `erts_send_error_to_logger_nogl`: log without a group leader.
pub fn send_error_to_logger_nogl(from: Option<Term>, text: &str) {
    do_send_to_logger(from, Term::NIL, Term::atom(atoms::ERROR), text);
}

/// `do_send_to_logger`: use format `~s~n` and the text as its single argument.
pub fn do_send_to_logger(from: Option<Term>, gleader: Term, tag: Term, text: &str) {
    do_send_logger_message(from, gleader, tag, "~s~n", |builder| {
        let text = builder.string_to_list(text)?;
        builder.list_from_iter([text])
    });
}

/// Build the logger event and append it with the destination read at enqueue time.
pub fn do_send_logger_message(
    from: Option<Term>,
    gleader: Term,
    tag: Term,
    format: &str,
    args: impl FnOnce(&mut TermBuilder<ProcessHeap>) -> Result<Term, TermError>,
) {
    // `ts = ERTS_MONOTONIC_TO_USEC(erts_os_system_time())`.
    let ts: i64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_micros())
        .try_into()
        .unwrap_or(i64::MAX);
    let mut heap = ProcessHeap::with_words(format.len() * 2 + 512);
    let event = (|| {
        let mut builder = TermBuilder::new(&mut heap);
        let format = builder.string_to_list(format)?;
        let args = args(&mut builder)?;
        let time = Term::small(ts).ok_or(TermError::SystemLimit)?;
        let el_tag = if tag == atom("info") {
            atom("info_msg")
        } else if tag == Term::atom(atoms::WARNING) {
            Term::atom(atoms::WARNING_MSG)
        } else {
            Term::atom(atoms::ERROR)
        };
        let mut random = || erts_sched_local_random(0);
        let md = builder.flatmap_from_pairs_with_random(
            &[
                (Term::atom(atoms::EMULATOR), Term::atom(atoms::TRUE)),
                (Term::atom(atoms::TAG), el_tag),
            ],
            &mut random,
        )?;
        let mut pairs = vec![(Term::atom(atoms::ERROR_LOGGER), md)];
        if gleader != Term::NIL {
            pairs.push((atom("gl"), gleader));
        }
        if let Some(pid) = from {
            pairs.push((Term::atom(atoms::PID), pid));
        }
        pairs.push((Term::atom(atoms::TIME), time));
        let md = builder.flatmap_from_pairs_with_random(&pairs, &mut random)?;
        builder.tuple(&[Term::atom(atoms::LOG), tag, format, args, md])
    })();
    let Ok(term) = event else {
        return;
    };
    let literals = arinsal_term::copy_literal_areas();
    let words = arinsal_term::size_object_litopt(term, &literals);
    let mut message_heap = MessageHeapBlock::with_words(words);
    let term =
        arinsal_term::copy_struct_litopt_infallible(term, &mut message_heap, words, &literals);
    enqueue_sys_msg(SysMsgQ {
        ty: SysMsgType::Errlgr,
        from: from.unwrap_or(Term::NIL),
        to: erts_get_system_logger(),
        term,
        heap: Some(MessageHeap::Heap(message_heap)),
    });
}

fn atom(name: &str) -> Term {
    Term::atom(
        arinsal_term::global_atoms()
            .intern(name)
            .expect("logger atom"),
    )
}

/// `erts_sched_local_random(additional_seed)` for the calling scheduler.
// Port of erts/emulator/beam/erl_process.h:3054 (erts_sched_local_random), OTP-29.1.1.
#[inline]
pub fn erts_sched_local_random(additional_seed: u64) -> u32 {
    arinsal_erts_process::with_head(|esdp| {
        let state = esdp.rand_state.get();
        esdp.rand_state.set(state.wrapping_add(1));
        state
    })
    .map_or_else(
        || arinsal_term::erts_sched_local_random_no_scheduler(additional_seed),
        |state| erts_sched_local_random_hash_64_to_32_shift(state.wrapping_add(additional_seed)),
    )
}

// Port of erts/emulator/beam/erl_process.h:3038 (erts_sched_local_random_hash_64_to_32_shift),
// OTP-29.1.1.
#[inline]
fn erts_sched_local_random_hash_64_to_32_shift(mut key: u64) -> u32 {
    key = (!key).wrapping_add(key << 18);
    key ^= key >> 31;
    key = key.wrapping_add(key << 2).wrapping_add(key << 4);
    key ^= key >> 11;
    key = key.wrapping_add(key << 6);
    key ^= key >> 22;
    key as u32
}

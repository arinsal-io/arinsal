//! Port of erts/emulator/beam/utils.c (do_allocate_logger_message, do_send_logger_message,
//! do_send_to_logger), OTP-29.1.1.

use crate::drv::erl_trace::{SysMsgQ, SysMsgType, enqueue_sys_msg, erts_get_system_logger};
use arinsal_erts_process::sched_random::erts_sched_local_random;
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

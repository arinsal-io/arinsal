//! The `process_info/1,2` BIF entry and the request signal it sends to another process, with the
//! target-side `handle_process_info`.
//! Port of erts/emulator/beam/erl_bif_info.c (`process_info_bif`) and erl_proc_sig_queue.c
//! (`erts_proc_sig_send_process_info_request`, `handle_process_info`), OTP-29.1.1.

use super::badarg;
use super::info::{InfoSource, info_produce, process_info, process_info_with_factory};
use super::info_args::{
    ERTS_PI_FLAG_FORCE_SIG_SEND, ERTS_PI_FLAG_REQUEST_FOR_OTHER, PROCESS_INFO_INLINE,
    process_info_setup,
};
use super::raw;
use crate::Pid;
use crate::natives::bif::{erts_bif_prep_error, erts_bif_prep_trap_ret, erts_bif_yield_ret};
use crate::process_lock::ERTS_PROC_LOCK_MAIN;
use arinsal_term::{HeapFactory, Term};
use std::mem::MaybeUninit;

// Port of erts/emulator/beam/erl_bif_info.c:1555 (process_info_2), OTP-29.1.1.
pub(crate) fn process_info_call(p: &mut crate::CP<'_>, target: Term, item: Option<Term>) -> Term {
    let mut def_items_storage = MaybeUninit::<[i32; PROCESS_INFO_INLINE]>::uninit();
    let mut def_extras_storage = MaybeUninit::<[Term; PROCESS_INFO_INLINE]>::uninit();
    let def_items = def_items_storage.as_mut_ptr().cast::<i32>();
    let def_extras = def_extras_storage.as_mut_ptr().cast::<Term>();
    let mut item_ix = std::ptr::null_mut();
    let mut item_extra = std::ptr::null_mut();
    let mut item_block = None;
    let mut extra_block = None;
    let mut len = 0;
    let mut flags = 0;
    let mut locks = 0;
    let mut reserve_size = 0;
    if !process_info_setup(
        item,
        def_items,
        def_extras,
        &mut item_ix,
        &mut item_extra,
        &mut len,
        &mut flags,
        &mut locks,
        &mut reserve_size,
        &mut item_block,
        &mut extra_block,
    ) {
        return badarg(p);
    }
    // Port of erts/emulator/beam/erl_bif_info.c:1355 (`c_p->common.id == pid`), OTP-29.1.1.
    // The BIF process is `c_p`, not `esdp->current_process`.
    let caller_is_target = target.tagged_word()
        == p.heap()
            .abi
            .common
            .id
            .load(std::sync::atomic::Ordering::Relaxed);
    if caller_is_target {
        match p.pi_maybe_flush_signals() {
            crate::process::FlushSignals::Done => {}
            crate::process::FlushSignals::Yield => {
                use crate::bif_table::{BIF_ERLANG_PROCESS_INFO_1, BIF_ERLANG_PROCESS_INFO_2};
                return match item {
                    None => erts_bif_yield_ret(p, BIF_ERLANG_PROCESS_INFO_1, &[target]),
                    Some(item) => erts_bif_yield_ret(p, BIF_ERLANG_PROCESS_INFO_2, &[target, item]),
                };
            }
            crate::process::FlushSignals::Exiting => {
                return p.erts_bif_exited();
            }
        }
        locks |= ERTS_PROC_LOCK_MAIN;
        let result = process_info(
            InfoSource::Caller,
            p,
            item_ix,
            item_extra,
            len,
            flags,
            locks,
            reserve_size,
            true,
        );
        // Port of erl_bif_info.c:1426-1437 (process_info_bif): read the process word after
        // closing the factory and charging reductions. Wait for an exiting process through
        // the signal path below.
        let state = p.heap_mut().abi.state.read_acqb();
        if !state.intersects(crate::psflg::EXITING | crate::psflg::FREE) {
            return result;
        }
        if state.intersects(crate::psflg::FREE) {
            return Term::atom(arinsal_term::atoms::UNDEFINED);
        }
    }
    let readable = !caller_is_target && flags & ERTS_PI_FLAG_FORCE_SIG_SEND == 0;
    let Some(pid) = Pid::from_term(target) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    // erts publishes no pending signal before the sig-free try-lock
    // (erl_bif_info.c:1381-1417); a held monitor goes out with the next signal to its target.
    if readable {
        use crate::erl_process::process_lock::{ERTS_PROC_LOCK_BUSY, erts_try_lock_sig_free_proc};
        let mut state = crate::psflg::RUNNING;
        let Some(rp) = erts_try_lock_sig_free_proc(pid, locks, Some(&mut state)) else {
            return Term::atom(arinsal_term::atoms::UNDEFINED);
        };
        if rp != ERTS_PROC_LOCK_BUSY {
            if !state.intersects(crate::psflg::EXITING) {
                let term = process_info(
                    InfoSource::Other(&rp),
                    p,
                    item_ix,
                    item_extra,
                    len,
                    flags,
                    locks,
                    reserve_size,
                    true,
                );
                state = rp.proc_state().read_acqb();
                if locks != 0 {
                    rp.erts_proc_unlock(locks);
                }
                if state.intersects(crate::psflg::FREE) {
                    debug_assert_eq!(locks, 0);
                    return Term::atom(arinsal_term::atoms::UNDEFINED);
                }
                // Port of erl_bif_info.c:1439-1443: a result about another process is returned
                // through `ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN` when we have incoming signals.
                if !state.intersects(crate::psflg::EXITING) {
                    if p.process().has_incoming_signals() {
                        return crate::natives::bif::handle_signals_from_return(p, target, term);
                    }
                    return term;
                }
            } else if locks != 0 {
                rp.erts_proc_unlock(locks);
            }
        }
    }
    // Port of erts/emulator/beam/erl_bif_info.c:1491-1500 (erts_proc_sig_send_process_info_request,
    // then ERTS_BIF_PREP_TRAP1(erts_await_result, ref)), OTP-29.1.1.
    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
    crate::proc_create::raw::fetch_signals(p);
    p.msgq_set_save_end();
    let enqueued = raw::with_pi_args(item_ix, item_extra, len, |items, extras| {
        erts_proc_sig_send_process_info_request(
            p,
            pid,
            reference,
            items,
            extras,
            flags | ERTS_PI_FLAG_REQUEST_FOR_OTHER,
            reserve_size,
        )
    });
    if enqueued {
        erts_bif_prep_trap_ret(p, crate::natives::bif::await_result_export(), &[reference])
    } else {
        p.msgq_set_save_first();
        Term::atom(arinsal_term::atoms::UNDEFINED)
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_process_info_request),
// OTP-29.1.1.
fn erts_proc_sig_send_process_info_request(
    p: &mut crate::CP<'_>,
    to: Pid,
    reference: Term,
    items: &[i32],
    extras: Option<&[Term]>,
    flags: i32,
    reserve_size: usize,
) -> bool {
    let from = p.pid();
    let signal =
        crate::ProcessInfoRequest::new(from, reference, items, extras, flags, reserve_size);
    if crate::proc_queue_signal(
        Some(p.process()),
        from.into(),
        to,
        &mut Some(signal.into_signal()),
        false,
        arinsal_term::message::sigtag::OP_PROCESS_INFO,
    ) {
        crate::erl_proc_sig_queue::elevate_sig_handling_prio(p.as_ptr(), to, None);
        true
    } else {
        false
    }
}

/// Answer a `process_info` request signal on the target.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5312 (handle_process_info), OTP-29.1.1.
pub(crate) fn handle_process_info(
    p: &mut crate::CP<'_>,
    request: crate::ProcessInfoRequest,
) -> i32 {
    let mut reds = 0;
    crate::erts_proc_lookup(request.requester(), |recipient| {
        // `mp = erts_alloc_message(0, NULL)`.
        let mut node = crate::erts_alloc_message(0);
        let reserve_size = 6 + request.reserve_size();
        let mut factory = HeapFactory::selfcontained_message_init(reserve_size);
        let items = request.items();
        let item_extra = request.extras().map_or(std::ptr::null(), <[Term]>::as_ptr);
        let info = process_info_with_factory(
            &mut factory,
            InfoSource::CallerForOther,
            p,
            items.as_ptr(),
            item_extra,
            items.len(),
            request.flags(),
            ERTS_PROC_LOCK_MAIN,
            reserve_size,
            &mut reds,
        );
        let mut reply = info_produce(&mut factory, p, 0, 6, |block| {
            let reference = block.copy_struct(request.reference(), 3);
            block.tuple2(reference, info)
        });
        let fragment = factory.trim_and_close(&mut reply);
        // `mp->data.heap_frag = hfrag`, `ERL_MESSAGE_TOKEN(mp) = am_undefined`
        // (erl_proc_sig_queue.c, handle_process_info).
        let message = node.message_words_mut();
        message.data = Some(arinsal_term::message::MessageData::heap_frag(fragment));
        message.set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
        crate::erts_queue_proc_message(p.process(), recipient.proc_ref(), 0, node, reply, None);
    });
    reds.min(i32::MAX / 8) * 4 + 8
}

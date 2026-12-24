//! ets:all: the request that every scheduler answers for the tables it owns.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder};

/// Scheduler-owned continuation state for `ets:all/0`.
// Port of erts/emulator/beam/erl_db.c (ErtsEtsAllYieldData), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct EtsAllYieldData {
    ongoing: Option<std::sync::Arc<crate::raw::ets::EtsAllRequest>>,
    hfrag: Option<arinsal_term::message::MessageHeapBlock>,
    pub(crate) tab: crate::db::EtsAllCursor,
    queue: crate::raw::ets::EtsAllRequests,
}

const ETS_ALL_TB_YCNT: usize = 200;

const ETS_ALL_TB_YCNT_START: usize = 10;

// Port of erts/emulator/beam/erl_db.c (ets_all_reply), OTP-29.1.1.
fn ets_all_reply(
    esdp: &crate::ErtsSchedulerData,
    state: &mut EtsAllYieldData,
    yield_count: &mut usize,
) -> bool {
    let tables = &crate::erts_sched_registers(esdp).ets_tables;
    let (mut heap, mut list) = if let Some(heap) = state.hfrag.take() {
        let list = heap.yielded_term();
        (heap, list)
    } else {
        state.tab = tables.last();
        // One boxed reference and one cons per table, plus the reference and reply tuple.
        let words = tables.table_count() * (3 + 2) + 3 + 3;
        (
            arinsal_term::message::MessageHeapBlock::with_words(words),
            Term::NIL,
        )
    };
    if tables.all_reply(&mut state.tab, &mut heap, &mut list, yield_count) {
        heap.store_yielded_term(list);
        state.hfrag = Some(heap);
        return true;
    }

    let request = state.ongoing.take().expect("an active ETS all request");
    let reference = Term::local_ref(&mut heap, request.refn);
    let mut reply = TermBuilder::new(&mut heap).tuple2(reference, list);
    heap.resize_to_used(&mut reply);
    let recipient = request.take_recipient(esdp.no() - 1);
    let mp = crate::process::Message::from_heap_block(heap);
    let from = Term::atom(arinsal_term::atoms::SYSTEM);
    crate::erts_queue_message(&recipient, 0, mp, reply, from, None);
    state.tab = crate::db::EtsAllCursor::default();
    false
}

// Port of erts/emulator/beam/erl_db.c (handle_ets_all_request), OTP-29.1.1.
fn handle_ets_all_request(
    esdp: &crate::ErtsSchedulerData,
    request: std::sync::Arc<crate::raw::ets::EtsAllRequest>,
) {
    let mut state = crate::erts_sched_registers(esdp).ets_all.borrow_mut();
    if state.ongoing.is_none() && state.queue.is_empty() {
        state.ongoing = Some(request);
        let mut yield_count = ETS_ALL_TB_YCNT;
        if ets_all_reply(esdp, &mut state, &mut yield_count) {
            esdp.erts_more_yield_aux_work();
        }
    } else {
        state.queue.push(esdp.no() - 1, request);
    }
}

// Port of erts/emulator/beam/erl_db.c (handle_ets_all_request), OTP-29.1.1.
pub(crate) fn scheduled_ets_all_request(request: std::sync::Arc<crate::raw::ets::EtsAllRequest>) {
    crate::erts_get_scheduler_data(|esdp| handle_ets_all_request(esdp, request))
        .expect("ETS all request runs on a normal scheduler");
}

/// Continue yielded ETS listing requests within this scheduler's auxiliary work budget.
// Port of erts/emulator/beam/erl_db.c (erts_handle_yielded_ets_all_request), OTP-29.1.1.
pub(crate) fn erts_handle_yielded_ets_all_request(esdp: &crate::ErtsSchedulerData) -> bool {
    let data = crate::erts_sched_registers(esdp);
    let mut state = data.ets_all.borrow_mut();
    let mut yield_count = ETS_ALL_TB_YCNT;
    loop {
        if state.ongoing.is_none() {
            if state.queue.is_empty() {
                return false;
            }
            if yield_count < ETS_ALL_TB_YCNT_START && yield_count > data.ets_tables.table_count() {
                return true;
            }
            state.ongoing = state.queue.pop(esdp.no() - 1);
        }
        if ets_all_reply(esdp, &mut state, &mut yield_count) {
            return true;
        }
    }
}

/// Send each scheduler's table list to the calling process under a common reference.
// Port of erts/emulator/beam/erl_db.c (ets_internal_request_all_0), OTP-29.1.1.
pub(crate) extern "C" fn ets_internal_request_all_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    crate::erts_proc_sched_data(p, |p, esdp| {
        // Port of erts/emulator/beam/erl_db.c:3716 (ets_internal_request_all_0), OTP-29.1.1.
        let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
        let refn = reference
            .local_ref_numbers()
            .expect("erts_make_ref returns an ordinary local reference");
        let request = crate::raw::ets::EtsAllRequest::new(
            crate::erts_current_proc_ref(esdp),
            refn,
            esdp.scheduler_count(),
        );
        if esdp.scheduler_count() > 1 {
            crate::raw::ets::schedule_ets_all_request(esdp.scheduler_count(), &request);
        }
        handle_ets_all_request(esdp, request);
        reference
    })
    .expect("ETS all request BIF runs on a normal scheduler")
}

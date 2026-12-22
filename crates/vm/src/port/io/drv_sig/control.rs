//! Control, call and info signals: `erts_port_control`, `erts_port_call`, `erts_port_info`.
// Port of erts/emulator/beam/io.c (erts_port_control, erts_port_call, erts_port_info), OTP-29.1.1.

use super::*;
use crate::drv::ERL_ONHEAP_BINARY_LIMIT;
use std::mem::MaybeUninit;

#[allow(unsafe_code)]
mod raw;
use raw::ControlData;
pub(crate) use raw::ScheduledControl;

/// Port of erts/emulator/beam/io.c:4268 (erts_port_control) for a loaded driver:
/// the reply term, or a reference the caller waits on. `data` is a byte-aligned bitstring the
/// driver gets in place, or other iodata it gets flattened.
// Inlined into its one caller, the BIF, with `call_driver_control` and the reply, as in erts:
// the control data and the reply stay in registers instead of being passed in memory.
#[inline(always)]
pub(crate) fn control(p: &mut crate::CP<'_>, caller: Pid, drv: Port, op: u32, data: Term) -> Term {
    let sched_flags = drv.sched_flags();
    if sched_flags & PTS_FLG_EXIT != 0 {
        return Term::atom(arinsal_term::atoms::BADARG);
    }
    let try_call = sched_flags & PTS_FLGS_FORCE_SCHEDULE_OP == 0;
    let mut small = [MaybeUninit::uninit(); 64];
    let Some(ctrl) = ControlData::get(&data, try_call, &mut small) else {
        return Term::atom(arinsal_term::atoms::BADARG);
    };
    if try_call {
        match drv.try_imm_call(
            Some(p),
            SFLGS_INVALID_LOOKUP,
            0,
            false,
            true,
            false,
            "control",
        ) {
            Ok(imm) => {
                let mut resp_buf = [MaybeUninit::uninit(); ERL_ONHEAP_BINARY_LIMIT];
                let reply =
                    call_driver_control(drv, caller, op, ctrl.basep(), ctrl.size(), &mut resp_buf);
                imm.finalize(Some(p));
                ctrl.free();
                let Some(reply) = reply else {
                    return Term::atom(arinsal_term::atoms::BADARG);
                };
                // `HAlloc(c_p, port_control_result_size(...))`.
                let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
                let result = write_port_control_result(&mut heap, reply);
                crate::natives::bif::bump_reds(p, REDS_CONTROL);
                return result;
            }
            Err(ImmFail::InvalidPort) => {
                ctrl.free();
                return Term::atom(arinsal_term::atoms::BADARG);
            }
            Err(_) => {}
        }
    }
    schedule_control(p, caller, drv, op, ctrl.schedule())
}

/// "Schedule control() call instead...": the reference the caller waits on.
// Port of erts/emulator/beam/io.c:4422-4457 (erts_port_control), OTP-29.1.1.
#[inline(never)]
fn schedule_control(
    p: &mut crate::CP<'_>,
    caller: Pid,
    drv: Port,
    op: u32,
    ctrl: ScheduledControl,
) -> Term {
    let reference = prepare_port_reply(p);
    schedule(
        drv,
        caller,
        0,
        Some(reference),
        ProcSigPayload::Control {
            command: op,
            data: Cell::new(Some(ctrl)),
        },
        port_sig_control,
    );
    reference_term(p, reference)
}

// Port of erts/emulator/beam/io.c (port_sig_control), OTP-29.1.1.
pub(super) fn port_sig_control(
    port: Option<Port>,
    _state: u32,
    op: SigOp,
    data: &ProcSigData,
) -> i32 {
    let ProcSigPayload::Control {
        command,
        data: ctrl,
    } = &data.payload
    else {
        unreachable!("control signal payload")
    };
    // `cleanup_scheduled_control(binp, bufp)` as `ctrl` drops on return.
    let ctrl = ctrl.take().expect("control signal data");
    if op == SigOp::Exec {
        let port = port.expect("executing control signal has a port");
        let mut resp_buf = [MaybeUninit::uninit(); ERL_ONHEAP_BINARY_LIMIT];
        if data.caller == INVALID_CALLER {
            let _ = port.control(
                *command,
                ctrl.bufp(),
                ctrl.size(),
                crate::erl_process::UNDEFINED_PID.into(),
                &mut resp_buf,
            );
            return REDS_CONTROL;
        }
        let caller = Pid::from_data(data.caller);
        if let Some(result) = call_driver_control(
            port,
            caller,
            *command,
            ctrl.bufp(),
            ctrl.size(),
            &mut resp_buf,
        ) {
            // `rp = erts_proc_lookup_raw(sigdp->caller)`.
            crate::erl_process::proc_tab_lookup_raw(caller, |receiver| {
                let words = port_control_result_size(&result);
                queue_port_sched_op_reply(receiver, port.id(), data.reference, words, |heap| {
                    Some(write_port_control_result(heap, result))
                });
            });
            return REDS_CONTROL;
        }
    }
    data.reply_atom(port, atoms::BADARG);
    REDS_CONTROL
}

/// `call_driver_control` with its receive trace and the `{Port, {control, Reply}}` send trace.
// Port of erts/emulator/beam/io.c:4018 (call_driver_control), OTP-29.1.1.
#[inline(always)]
pub(super) fn call_driver_control<'a>(
    drv: Port,
    caller: Pid,
    op: u32,
    bufp: *mut std::ffi::c_char,
    size: usize,
    resp_buf: &'a mut [MaybeUninit<u8>; ERL_ONHEAP_BINARY_LIMIT],
) -> Option<ControlReply<'a>> {
    if crate::trace::is_port_handle_traced_fl(&drv, crate::trace::RECEIVE) {
        trace_port_receive(
            drv,
            caller.into(),
            PortReceive::Indexed(
                atoms::CONTROL,
                op,
                crate::drv::mem::slice(bufp.cast::<u8>(), size),
            ),
        );
    }
    let reply = drv.control(op, bufp, size, caller.into(), resp_buf)?;
    if crate::trace::is_port_handle_traced_fl(&drv, crate::trace::SEND) {
        trace_port_send_binary(drv, caller, reply.bytes());
    }
    Some(reply)
}

/// `trace_port_send_binary(prt, caller, am_control, *resp_bufp, cres)`.
// Port of erts/emulator/beam/erl_trace.c (trace_port_send_binary), OTP-29.1.1.
#[cold]
fn trace_port_send_binary(drv: Port, caller: Pid, bytes: &[u8]) {
    let mut trace_heap = VecHeap::new();
    let binary = TermBuilder::new(&mut trace_heap).binary(bytes);
    let mut builder = TermBuilder::new(&mut trace_heap);
    let control = builder.tuple2(Term::atom(arinsal_term::atoms::CONTROL), binary);
    let message = builder.tuple2(drv.id(), control);
    trace_port_send(drv, caller, message, true);
}

// Port of erts/emulator/beam/io.c:4093 (port_control_result_size), OTP-29.1.1.
pub(super) fn port_control_result_size(reply: &ControlReply<'_>) -> usize {
    if reply.is_null() {
        0
    } else if !reply.is_binary() {
        2 * reply.len()
    } else if reply.len() > ERL_ONHEAP_BINARY_LIMIT {
        crate::dist::ERL_REFC_BITS_SIZE
    } else {
        arinsal_term::heap_bits_size(reply.len() * 8)
    }
}

// Port of erts/emulator/beam/io.c:4120 (write_port_control_result), OTP-29.1.1.
#[inline(always)]
pub(super) fn write_port_control_result<H: arinsal_term::HeapAlloc>(
    heap: &mut H,
    reply: ControlReply<'_>,
) -> Term {
    let mut builder = TermBuilder::new(heap);
    if reply.is_null() {
        Term::NIL
    } else if !reply.is_binary() {
        builder.bytes_to_list(reply.bytes())
    } else if reply.len() > ERL_ONHEAP_BINARY_LIMIT {
        let bytes = reply.bytes();
        let (payload, bits) = (bytes.as_ptr(), bytes.len() * 8);
        builder.wrap_refc_bitstring(reply.into_driver_binary(), payload, 0, bits)
    } else {
        builder.binary(reply.bytes())
    }
}

/// Execute or schedule a driver `call` and decode its external term on the result heap.
// Port of erts/emulator/beam/io.c:4618 (erts_port_call), OTP-29.1.1.
pub(in crate::port) fn call(
    p: &mut crate::CP<'_>,
    handle: Port,
    drv: Port,
    op: u32,
    data: Term,
) -> Term {
    let badarg = Term::atom(arinsal_term::atoms::BADARG);
    let flags = drv.sched_flags();
    if flags & PTS_FLG_EXIT != 0 {
        return badarg;
    }
    let Ok(bytes) = arinsal_external::encode_term_to_binary(data) else {
        return badarg;
    };
    let caller = p.process().self_pid().expect("a port caller has a pid");
    if flags & PTS_FLGS_FORCE_SCHEDULE_OP == 0 {
        match drv.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, false, true, false, "call") {
            Ok(imm) => {
                let result = call_driver_call(handle, drv, caller, op, &bytes);
                imm.finalize(Some(p));
                let result = result.as_deref().and_then(|bytes| {
                    let (words, body) = erts_decode_ext_size(bytes)?;
                    // `erts_factory_proc_prealloc_init(&factory, c_p, hsz)`; a failed
                    // `erts_decode_ext` already ran `erts_factory_undo`.
                    let mut factory = HeapFactory::proc_prealloc_init(p.heap_mut(), words + 3);
                    let term = erts_decode_ext(&mut factory, body, 0).map(|(term, _)| {
                        factory.produce_tuple2(0, Term::atom(arinsal_term::atoms::OK), term)
                    });
                    factory.erts_factory_close();
                    term
                });
                crate::natives::bif::bump_reds(p, REDS_CALL);
                return result.unwrap_or(badarg);
            }
            Err(ImmFail::InvalidPort) => return badarg,
            Err(_) => {}
        }
    }
    let reference = prepare_port_reply(p);
    schedule(
        drv,
        caller,
        0,
        Some(reference),
        ProcSigPayload::Call {
            command: op,
            bytes: Cell::new(bytes),
        },
        port_sig_call,
    );
    reference_term(p, reference)
}

// Port of erts/emulator/beam/io.c (port_sig_call), OTP-29.1.1.
pub(super) fn port_sig_call(port: Option<Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Call { command, bytes } = &data.payload else {
        unreachable!("call signal payload")
    };
    let bytes = bytes.take();
    let caller = Pid::from_data(data.caller);
    if op == SigOp::Exec {
        let port = port.expect("executing call signal has a port");
        if let Some(bytes) = call_driver_call(port, port, caller, *command, &bytes) {
            // `rp = erts_proc_lookup_raw(sigdp->caller)`.
            let sent = crate::erl_process::proc_tab_lookup_raw(caller, |receiver| {
                let Some((words, body)) = erts_decode_ext_size(&bytes) else {
                    return false;
                };
                queue_port_sched_op_reply(receiver, port.id(), data.reference, words + 3, |heap| {
                    decode_port_call_result(heap, body)
                })
            });
            if sent != Some(false) {
                return REDS_CALL;
            }
        }
    }
    data.reply_atom(port, atoms::BADARG);
    REDS_CALL
}

// Port of erts/emulator/beam/io.c:4460 (call_driver_call), OTP-29.1.1.
pub(super) fn call_driver_call(
    handle: Port,
    drv: Port,
    caller: Pid,
    op: u32,
    bytes: &[u8],
) -> Option<Vec<u8>> {
    if crate::trace::is_port_handle_traced_fl(&handle, crate::trace::RECEIVE) {
        trace_port_receive(
            handle,
            caller.into(),
            PortReceive::Indexed(atoms::CALL, op, bytes),
        );
    }
    let reply = drv.call(op, bytes, caller.into())?;
    if crate::trace::is_port_handle_traced_fl(&handle, crate::trace::SEND) {
        let mut heap = VecHeap::new();
        let mut builder = TermBuilder::new(&mut heap);
        let binary = builder.new_binary_from_data(&reply);
        let call = builder.tuple2(Term::atom(arinsal_term::atoms::CALL), binary);
        trace_port_send(handle, caller, builder.tuple2(handle.id(), call), true);
    }
    Some(reply)
}

// Port of erts/emulator/beam/io.c (port_sig_call), OTP-29.1.1.
pub(super) fn decode_port_call_result(
    heap: &mut HeapFactory,
    body: arinsal_external::external_dec_size::ValidatedBytes<'_>,
) -> Option<Term> {
    let (term, _) = erts_decode_ext(heap, body, 0)?;
    // `hp = erts_produce_heap(&factory, 3, ERTS_QUEUE_PORT_SCHED_OP_REPLY_SIZE)`.
    Some(heap.produce_tuple2(REPLY_WORDS, Term::atom(arinsal_term::atoms::OK), term))
}

// Port of erts/emulator/beam/io.c:4872 (erts_port_info) and :4826 (port_sig_info), OTP-29.1.1.
pub(in crate::port) fn info(p: &mut crate::CP<'_>, handle: Port, item: Option<Term>) -> Term {
    let drv = handle;
    match drv.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, false, true, false, "info") {
        Ok(imm) => {
            let registered_name = handle.registered_atom();
            let mut words = 0;
            let sized =
                make_port_info_term::<HeapFactory>(None, &mut words, handle, item, registered_name);
            // `make_port_info_term(&hp_start, &hp, &hsz, &bp, prt, item)` builds in a heap
            // fragment while the port is locked; the copy to c_p comes after the finalize.
            let mut fragment = (sized.is_some() && words != 0)
                .then(|| arinsal_term::message::NodeFragment::new_message_buffer(words));
            let value = match (sized, fragment.as_mut()) {
                (None, _) => None,
                (Some(value), None) => Some((value, 0)),
                (Some(_), Some(fragment)) => {
                    let mut fragment_heap = fragment.fragment_mut();
                    fragment_heap
                        .build_message_heap(|heap| {
                            make_port_info_term(Some(heap), &mut 0, handle, item, registered_name)
                        })
                        .map(|value| (value, fragment_heap.used()))
                }
            };
            imm.finalize(Some(p));
            let Some((value, used)) = value else {
                return Term::atom(arinsal_term::atoms::BADARG);
            };
            let result = if used == 0 {
                value
            } else {
                HeapFactory::with_process_heap(p.heap_mut(), used, |heap| {
                    arinsal_term::copy_struct(value, heap, used)
                })
            };
            drop(fragment);
            crate::natives::bif::bump_reds(p, REDS_INFO);
            return result;
        }
        Err(ImmFail::InvalidPort) => return Term::atom(arinsal_term::atoms::UNDEFINED),
        Err(_) => {}
    }
    let caller = p.process().self_pid().expect("a port caller has a pid");
    let reference = prepare_port_reply(p);
    schedule(
        drv,
        caller,
        0,
        Some(reference),
        ProcSigPayload::Info { item },
        port_sig_info,
    );
    reference_term(p, reference)
}

// Port of erts/emulator/beam/io.c (port_sig_info), OTP-29.1.1.
pub(super) fn port_sig_info(port: Option<Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Info { item } = data.payload else {
        unreachable!("info signal payload")
    };
    if op != SigOp::Exec {
        data.reply_atom(port, atoms::UNDEFINED);
        return REDS_INFO;
    }
    let port = port.expect("executing info signal has a port");
    // `rp = erts_proc_lookup_raw(sigdp->caller)`.
    crate::erl_process::proc_tab_lookup_raw(Pid::from_data(data.caller), |receiver| {
        let registered_name = port.registered_atom();
        let mut words = REPLY_WORDS;
        if make_port_info_term::<HeapFactory>(None, &mut words, port, item, registered_name)
            .is_none()
        {
            return;
        }
        let (mut mp, mut msg) = Message::alloc_message_fragment(words, false, |fragment| {
            fragment.build_message_heap(|heap| {
                let value = make_port_info_term(Some(heap), &mut 0, port, item, registered_name)
                    .expect("sized port info item");
                wrap_port_reply(heap, data.reference, value)
            })
        });
        Message::factory_trim_and_close(&mut mp, &mut msg);
        crate::erts_queue_message(receiver, 0, mp, msg, port.id(), None);
    });
    REDS_INFO
}

impl Port {
    /// Queue a control command from another port without a reply.
    // Port of erts/emulator/beam/io.c (erl_drv_port_control), OTP-29.1.1.
    pub fn port_control_async(&self, command: u32, bytes: &[u8]) -> bool {
        let payload = ProcSigPayload::Control {
            command,
            data: Cell::new(Some(ScheduledControl::from_driver(bytes))),
        };
        self.schedule_signal(
            ProcSigData::new(INVALID_CALLER, SIG_REPLY, None, payload),
            port_sig_control,
            0,
            None,
        )
    }
}

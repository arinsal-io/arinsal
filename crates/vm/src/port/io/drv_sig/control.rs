//! Control, call and info signals: `erts_port_control`, `erts_port_call`, `erts_port_info`.
// Port of erts/emulator/beam/io.c (erts_port_control, erts_port_call, erts_port_info), OTP-29.1.1.

use super::*;

/// Port of erts/emulator/beam/io.c:4268 (erts_port_control) for a loaded driver:
/// the reply term, or a reference the caller waits on.
pub(crate) fn control(
    p: &mut crate::CP<'_>,
    caller: Pid,
    drv: Port,
    op: u32,
    mut bytes: smallvec::SmallVec<[u8; 256]>,
) -> Term {
    let sched_flags = drv.sched_flags();
    if sched_flags & PTS_FLG_EXIT != 0 {
        return Term::atom(arinsal_term::atoms::BADARG);
    }
    if sched_flags & PTS_FLGS_FORCE_SCHEDULE_OP == 0 {
        match drv.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, false, "control") {
            Ok(imm) => {
                let reply = call_driver_control(drv, caller, op, &mut bytes);
                imm.finalize(Some(p));
                let Some(reply) = reply else {
                    return Term::atom(arinsal_term::atoms::BADARG);
                };
                let words = port_control_result_size(&reply);
                let result = MessageHeapBuilder::with_process_heap(p.heap_mut(), words, |heap| {
                    write_port_control_result(heap, reply)
                        .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::BADARG))
                });
                crate::natives::bif::bump_reds(p, REDS_CONTROL);
                return result;
            }
            Err(ImmFail::InvalidPort) => return Term::atom(arinsal_term::atoms::BADARG),
            Err(_) => {}
        }
    }
    let reference = prepare_port_reply(p);
    schedule(
        drv,
        caller,
        0,
        Some(reference),
        ProcSigPayload::Control {
            command: op,
            bytes: Cell::new(bytes.into_vec()),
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
    let ProcSigPayload::Control { command, bytes } = &data.payload else {
        unreachable!("control signal payload")
    };
    let mut bytes = bytes.take();
    if op == SigOp::Exec {
        let port = port.expect("executing control signal has a port");
        if data.caller == INVALID_CALLER {
            let _ = port.control(*command, &mut bytes, INVALID_CALLER);
            return REDS_CONTROL;
        }
        let caller = Pid::from_data(data.caller);
        if let Some(result) = call_driver_control(port, caller, *command, &mut bytes) {
            // `rp = erts_proc_lookup_raw(sigdp->caller)`.
            crate::erl_process::proc_tab_lookup_raw(caller, |receiver| {
                let words = port_control_result_size(&result);
                queue_port_sched_op_reply(receiver, port.id(), data.reference, words, |heap| {
                    write_port_control_result(heap, result).ok()
                });
            });
            return REDS_CONTROL;
        }
    }
    data.reply_atom(port, atoms::BADARG);
    REDS_CONTROL
}

/// Port of erts/emulator/beam/io.c:4018 (call_driver_control) with its receive trace,
/// the `{Port, {control, Reply}}` send trace and long_schedule accounting.
pub(super) fn call_driver_control(
    drv: Port,
    caller: Pid,
    op: u32,
    bytes: &mut [u8],
) -> Option<crate::drv::ControlReply> {
    let id = drv.id();
    if crate::trace::is_port_handle_traced_fl(&drv, crate::trace::RECEIVE) {
        trace_port_receive(
            drv,
            caller.into(),
            PortReceive::Indexed(atoms::CONTROL, op, bytes),
        );
    }
    let started = (crate::raw::erl_process_ffi::erts_system_monitor_long_schedule
        .load(Ordering::Relaxed)
        != 0)
        .then(std::time::Instant::now);
    let reply = drv.control(op, bytes, caller_data(caller));
    if let Some(started) = started {
        crate::natives::erts_debug::after_port_task(
            id,
            "proc_sig",
            started.elapsed().as_nanos() as u64,
        );
    }
    let reply = reply?;
    let handle = drv;
    if crate::trace::is_port_handle_traced_fl(&handle, crate::trace::SEND) {
        let response = match &reply {
            crate::drv::ControlReply::Nil => &[][..],
            crate::drv::ControlReply::Binary(bytes) | crate::drv::ControlReply::List(bytes) => {
                bytes.as_slice()
            }
            ControlReply::DriverBinary(binary) => {
                let len = binary.capacity().expect("driver binary size");
                binary.payload(0, len).expect("driver binary payload")
            }
        };
        let mut trace_heap = VecHeap::new();
        let binary = TermBuilder::new(&mut trace_heap).binary(response);
        let mut builder = TermBuilder::new(&mut trace_heap);
        let control = builder.tuple2(Term::atom(arinsal_term::atoms::CONTROL), binary);
        let message = builder.tuple2(id, control);
        trace_port_send(handle, caller, message, true);
    }
    Some(reply)
}

// Port of erts/emulator/beam/io.c:4093 (port_control_result_size), OTP-29.1.1.
pub(super) fn port_control_result_size(reply: &ControlReply) -> usize {
    match reply {
        ControlReply::Nil => 0,
        ControlReply::Binary(bytes) if bytes.len() > crate::drv::ERL_ONHEAP_BINARY_LIMIT => 8,
        ControlReply::Binary(bytes) => arinsal_term::heap_bits_size(bytes.len() * 8),
        ControlReply::DriverBinary(binary) => {
            let len = binary.capacity().expect("driver binary size");
            if len > crate::drv::ERL_ONHEAP_BINARY_LIMIT {
                8
            } else {
                arinsal_term::heap_bits_size(len * 8)
            }
        }
        ControlReply::List(bytes) => bytes.len() * 2,
    }
}

// Port of erts/emulator/beam/io.c:4120 (write_port_control_result), OTP-29.1.1.
pub(super) fn write_port_control_result(
    heap: &mut MessageHeapBuilder<'_>,
    reply: ControlReply,
) -> Result<Term, arinsal_term::TermError> {
    let mut builder = TermBuilder::new(heap);
    match reply {
        ControlReply::Nil => Ok(Term::NIL),
        ControlReply::Binary(bytes) => Ok(builder.binary(&bytes)),
        ControlReply::List(bytes) => Ok(builder.bytes_to_list(&bytes)),
        ControlReply::DriverBinary(binary) => {
            let len = binary.capacity().expect("driver binary size");
            let bytes = binary.payload(0, len).expect("driver binary payload");
            if len > crate::drv::ERL_ONHEAP_BINARY_LIMIT {
                let payload = bytes.as_ptr();
                Ok(builder.wrap_refc_bitstring(binary, payload, 0, len * 8))
            } else {
                Ok(builder.binary(bytes))
            }
        }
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
        match drv.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, false, "call") {
            Ok(imm) => {
                let result = call_driver_call(handle, drv, caller, op, &bytes);
                imm.finalize(Some(p));
                let result = result.as_deref().and_then(|bytes| {
                    let (words, body) = erts_decode_ext_size(bytes)?;
                    // `erts_factory_proc_prealloc_init(&factory, c_p, hsz)` ... close.
                    let mark = p.heap_mut().factory_mark();
                    let term = {
                        let mut factory = HeapReservation::new(p.heap_mut(), words + 3);
                        erts_decode_ext(&mut factory, body, 0).map(|(term, _)| {
                            TermBuilder::new(&mut factory)
                                .tuple2(Term::atom(arinsal_term::atoms::OK), term)
                        })
                    };
                    if term.is_none() {
                        p.heap_mut().factory_undo(mark);
                    }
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
                    decode_port_call_result(heap, words, body)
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
    let reply = drv.call(op, bytes, caller_data(caller))?;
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
    heap: &mut MessageHeapBuilder<'_>,
    words: usize,
    body: arinsal_external::external_dec_size::ValidatedBytes<'_>,
) -> Option<Term> {
    let (term, _) = erts_decode_ext(&mut HeapReservation::new(&mut *heap, words), body, 0)?;
    // `erts_produce_heap(&factory, 3, ERTS_QUEUE_PORT_SCHED_OP_REPLY_SIZE)`.
    let mut tuple = HeapReservation::with_extra(heap, 3, REPLY_WORDS);
    Some(TermBuilder::new(&mut tuple).tuple2(Term::atom(arinsal_term::atoms::OK), term))
}

// Port of erts/emulator/beam/io.c:4872 (erts_port_info) and :4826 (port_sig_info), OTP-29.1.1.
pub(in crate::port) fn info(p: &mut crate::CP<'_>, handle: Port, item: Option<Term>) -> Term {
    let drv = handle;
    match drv.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, false, "info") {
        Ok(imm) => {
            let registered_name = handle.registered_atom();
            let mut words = 0;
            let sized = make_port_info_term::<MessageHeapBuilder<'_>>(
                None,
                &mut words,
                handle,
                item,
                registered_name,
            );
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
                MessageHeapBuilder::with_process_heap(p.heap_mut(), used, |heap| {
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
        if make_port_info_term::<MessageHeapBuilder<'_>>(
            None,
            &mut words,
            port,
            item,
            registered_name,
        )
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
    pub fn port_control_async(&self, command: u32, bytes: Vec<u8>) -> bool {
        let payload = ProcSigPayload::Control {
            command,
            bytes: Cell::new(bytes),
        };
        self.schedule_signal(
            ProcSigData::new(INVALID_CALLER, SIG_REPLY, None, payload),
            port_sig_control,
            0,
            None,
        )
    }
}

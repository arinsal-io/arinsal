//! Opening a port: `erts_open_driver`, `create_port`, `driver_create_port`, the init ack
//! reply and `erts_init_io`.
// Port of erts/emulator/beam/io.c, OTP-29.1.1.

use super::*;

/// Open a port on `driver` for `pid`: for the spawn driver, pick the driver the command's first
/// word names (`spawn`, `spawn_driver`), then create the port, publish it and run the driver's
/// `start` with `opts`. The port is returned locked (`create_port` locks it); dropping it is
/// `erts_port_release`. `Err((err_type, err_num))` as `*error_type_ptr` and `*error_number_ptr`.
// Port of erts/emulator/beam/io.c:542 (erts_open_driver), OTP-29.1.1.
pub(crate) fn erts_open_driver(
    mut driver: crate::drv::io::DriverPtr,
    pid: Pid,
    mut name: Vec<u8>,
    opts: &mut crate::spawn_drv::SysDriverOpts,
) -> Result<crate::drv::ports::raw::LockedPort, (i32, i32)> {
    let badarg = (ERR_TYPE_ARGS, BADARG);
    let list = crate::drv::io::driver_list_read();
    if driver == crate::drv::io::spawn_driver() {
        // No spawn driver default for `spawn_driver`.
        let spawn = driver;
        let mut found =
            (opts.spawn_type & crate::spawn_drv::ERTS_SPAWN_EXECUTABLE != 0).then_some(spawn);
        if opts.spawn_type != crate::spawn_drv::ERTS_SPAWN_EXECUTABLE {
            // The first word of the command names a driver; `spawn` defaults to the spawn
            // driver.
            let first = name.split(|&byte| byte == b' ').next().unwrap_or_default();
            if let Some(d) = list.find_driver(first) {
                found = Some(d);
            }
        }
        let Some(found) = found else {
            return Err(badarg);
        };
        driver = found;
    }
    let is_sys = driver == crate::drv::io::spawn_driver() || driver == crate::drv::io::fd_driver();
    if (driver != crate::drv::io::spawn_driver() && opts.exit_status)
        || (opts.port_watermarks_set && !is_sys)
        || (opts.msgq_watermarks_set
            && driver.flags() & crate::drv::ERL_DRV_FLAG_NO_BUSY_MSGQ != 0
            && opts.high_msgq_watermark != crate::drv::BUSY_MSGQ_DISABLED)
    {
        return Err(badarg);
    }
    let driver_lock = driver.lock.as_ref().map(crate::drv::io::DriverLock::as_ptr);
    if let Some(handle) = driver.handle() {
        handle.increment_port_count();
        handle.reference();
    }
    drop(list);
    // The port is set up before `start`, to allow message sending and timers in it.
    let mut cprt_flgs = 0;
    if opts.parallelism {
        cprt_flgs |= ERTS_CREATE_PORT_FLAG_PARALLELISM;
    }
    let mut port_errno = 0;
    let Some(port) = create_port(
        &name,
        driver,
        driver_lock,
        cprt_flgs,
        pid,
        Some(&mut port_errno),
    ) else {
        if let Some(dh) = driver.handle() {
            let list = crate::drv::io::driver_list_read();
            dh.decrement_port_count();
            drop(list);
            crate::ddll::erts_ddll_dereference_driver(dh);
        }
        return Err(if port_errno != 0 {
            (ERR_TYPE_ERRNO, port_errno)
        } else {
            (ERR_TYPE_ARGS, SYSTEM_LIMIT)
        });
    };
    let drv_port: Port = *port;
    // The open trace follows publication and precedes start.
    if crate::trace::is_port_handle_traced_fl(&drv_port, crate::trace::PORTS)
        && let Some(caller) = pid.to_term()
    {
        crate::trace::emit_port_event_scoped(
            &drv_port,
            crate::trace::PORTS,
            arinsal_term::atoms::OPEN,
            &[
                caller,
                global_atoms()
                    .put(
                        drv_port.command_name(),
                        arinsal_term::AtomEncoding::Latin1,
                        true,
                    )
                    .map_or(Term::NIL, Term::atom),
            ],
        );
    }
    if opts.msgq_watermarks_set {
        drv_port.busy_msgq_limits(
            Some(&mut opts.low_msgq_watermark),
            Some(&mut opts.high_msgq_watermark),
        );
    }
    let mut drv_data: crate::drv::DrvData = std::ptr::null_mut();
    let mut error_type = 0;
    let mut error_number = 0;
    if let Some(start) = driver.start {
        let msacc = erts_msacc_push_state();
        io::trace_sched_port(&drv_port, true, Some("open"));
        drv_port.set_caller(pid.into());
        // `name_buf` is NUL-terminated for the driver.
        name.push(0);
        msacc.set_state_cached(MsaccState::Port);
        drv_data = drv_port.call_driver_start(
            start,
            &mut name,
            std::ptr::from_mut(opts).cast::<std::ffi::c_void>(),
        );
        if drv_data == crate::drv::ERL_DRV_ERROR_GENERAL {
            error_type = ERR_TYPE_GENERAL;
        } else if drv_data == crate::drv::ERL_DRV_ERROR_ERRNO {
            // We need to save errno quickly after the call to the 'start' callback before
            // something else modify it.
            error_type = ERR_TYPE_ERRNO;
            error_number = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        } else if drv_data == crate::drv::ERL_DRV_ERROR_BADARG {
            error_type = ERR_TYPE_ARGS;
            error_number = BADARG;
        }
        drop(msacc);
        drv_port.clear_caller();
        io::trace_sched_port(&drv_port, false, Some("open"));
        if drv_port.has_xports() {
            drv_port.erts_port_handle_xports();
        }
    }
    if error_type != 0 {
        // Must clean up the port.
        crate::erl_process::timer::erts_cancel_port_timer(drv_port);
        drv_port.stopq();
        if let Some(linebuf) = drv_port.locked_linebuf(drv_port.lock().is_locked(), Option::take) {
            linebuf.free();
        }
        if let Some(dh) = driver.handle() {
            let list = crate::drv::io::driver_list_read();
            dh.decrement_port_count();
            drop(list);
        }
        kill_port(drv_port);
        // erts_port_release(port): `port` drops on return.
        return Err((error_type, error_number));
    }
    drv_port
        .f_drv_data()
        .store(drv_data as usize, Ordering::Release);
    Ok(port)
}

/// Answer the `open_port` waiting for `erl_drv_init_ack` with `resp`: the port, or the error
/// atom after the opener is unlinked from the port that failed to open; frees
/// `prt->async_open_port`. The caller holds `prt->lock` and `prt->async_open_port` is set.
// Port of erts/emulator/beam/io.c:2912 (init_ack_send_reply), OTP-29.1.1.
pub(crate) fn init_ack_send_reply(port: Port, resp: Term) {
    let (to, reference) = port
        .take_async_open_port()
        .expect("init_ack_send_reply with port->async_open_port set");
    if !resp.is_port() {
        unlink_proc(port, to);
    }
    drv_sig::port_sched_op_reply(to, port.id(), reference, resp);
}

/// Initialize the port table and linked-in drivers before the first port opens.
// Port of erts/emulator/beam/io.c (erts_init_io), OTP-29.1.1.
pub(crate) fn erts_init_io(
    port_tab_size: i32,
    port_tab_size_ignore_files: bool,
    legacy_port_tab: bool,
    no_schedulers: usize,
) {
    const ERTS_MIN_PORTS: i32 = 1024;
    const ERTS_MAX_PORTS: i32 = arinsal_term::ptab::PTAB_MAX_SIZE as i32 - 1;
    crate::drv::ports::raw::init_xports_list_alloc(no_schedulers);
    crate::drv::io::init_driver_list_lock();
    let mut port_tab_size = port_tab_size;
    if !port_tab_size_ignore_files {
        let max_files = i32::try_from(arinsal_alloc::cpuinfo::poll_max_fds()).unwrap_or(i32::MAX);
        if port_tab_size < max_files {
            port_tab_size = max_files;
        }
    }
    let port_tab_size = port_tab_size.clamp(ERTS_MIN_PORTS, ERTS_MAX_PORTS);
    ERTS_PORT.init(init_port_table(port_tab_size as u32, legacy_port_tab));
    crate::drv::io::init_static_drivers();
}

/// `erts_ptab_init_table(&erts_port, ...)` of `erts_init_io`.
// Port of erts/emulator/beam/io.c (erts_init_io) and erl_ptab.c (erts_ptab_init_table), OTP-29.1.1.
pub(in crate::port) fn init_port_table(port_tab_size: u32, legacy: bool) -> ErtsPTab {
    ErtsPTab::erts_ptab_init_table(
        arinsal_alloc::typed::ErtsAlcType::PORT_TABLE,
        crate::drv::ports::raw::invalid_port_common(),
        port_tab_size,
        legacy,
    )
}

/// Allocate a port of `driver` named `name` and connected to `pid` in one `ERTS_ALC_T_PORT`
/// block, lock it (`driver_lock`, or the port's own lock when `None`) and insert it in the
/// port table. The port is returned locked. `None` when the allocation fails (`*enop` =
/// `ENOMEM`) or the port table is full (`*enop` = 0).
// Port of erts/emulator/beam/io.c:291 (create_port), OTP-29.1.1.
pub(crate) fn create_port(
    name: &[u8],
    driver: crate::drv::io::DriverPtr,
    driver_lock: Option<std::ptr::NonNull<crate::drv::ports::raw::PortMtx>>,
    create_flags: i32,
    pid: Pid,
    enop: Option<&mut i32>,
) -> Option<crate::drv::ports::raw::LockedPort> {
    use crate::drv::port_task::{PTS_FLG_FORCE_SCHED, PTS_FLG_PARALLELISM};
    use crate::drv::ports::raw::{BPQ_SIZE, LockedPort, NewPort, PORT_MTX_SIZE, PORT_SIZE};

    let mut state = crate::drv::SFLG_CONNECTED;
    let mut x_pts_flgs = 0;

    let port_size = PORT_SIZE;
    let mut size = port_size;
    if driver_lock.is_none() {
        // Align size for mutex following port struct.
        size += PORT_MTX_SIZE;
    }

    // Make sure the debug flags survives until port is freed.
    #[cfg(debug_assertions)]
    {
        state |= crate::drv::SFLG_PORT_DEBUG;
    }

    let busy_port_queue_size = if driver.flags() & crate::drv::ERL_DRV_FLAG_NO_BUSY_MSGQ != 0 {
        0
    } else {
        BPQ_SIZE
    };
    size += busy_port_queue_size;

    size += name.len() + 1;

    let Some(p) = crate::drv::ports::raw::PortBlock::alloc_fnf(size) else {
        if let Some(enop) = enop {
            *enop = libc::ENOMEM;
        }
        return None;
    };

    let prt = NewPort::init(p, busy_port_queue_size, driver_lock, name, driver, pid);

    let driver_guard = if driver_lock.is_some() {
        Some(prt.lock().lock())
    } else {
        state |= crate::drv::SFLG_PORT_SPECIFIC_LOCK;
        None
    };

    // erts_init_runq_port(prt, runq).
    let runq = crate::erts_get_scheduler_data(|esdp| esdp.runq())
        .unwrap_or_else(|| crate::run_queue::runq(0));
    prt.run_queue().set(runq);

    // port_init_instr(prt) and erts_ptab_new_element(&erts_port, .., insert_port_struct).
    let Some((_, port_guard)) = raw::insert_port_struct(&prt) else {
        // port_init_instr_abort(prt) released the port's own lock.
        drop(driver_guard);
        if let Some(enop) = enop {
            *enop = 0;
        }
        prt.free_unpublished();
        return None;
    };

    // ERTS_P_ALL_TRACE_FLAGS(prt) and the new port tracing of erts_new_ports_trace_cnt.
    crate::trace::port_opened(&prt);

    prt.initq();

    if ERTS_PORT_SCHEDULE_ALL_OPS.load(Ordering::Relaxed) {
        x_pts_flgs |= PTS_FLG_FORCE_SCHED;
    }

    if create_flags & ERTS_CREATE_PORT_FLAG_PARALLELISM != 0 {
        x_pts_flgs |= PTS_FLG_PARALLELISM;
    }

    if x_pts_flgs != 0 {
        prt.f_sched_flags().fetch_or(x_pts_flgs, Ordering::Relaxed);
    }

    prt.state_set_relb(state);
    let guard = driver_guard
        .or(port_guard)
        .expect("create_port holds the driver lock or the port's own lock");
    Some(LockedPort::new(&prt, guard))
}

/// `driver_create_port(creator, owner, name, drv_data)`: a port of the creator's driver owned
/// by and linked to `owner`, locked by this thread until the creator's callback returns
/// (`erts_port_handle_xports`).
// Port of erts/emulator/beam/io.c:781 (driver_create_port), OTP-29.1.1.
pub(crate) fn driver_create_port(
    creator_port: crate::drv::Port,
    pid: Pid,
    name: &[u8],
    drv_data: usize,
) -> Option<crate::drv::Port> {
    if arinsal_erts_process::erts_get_scheduler_id() == 0 {
        return None;
    }
    let driver = creator_port.drv_ptr();
    let list = crate::drv::io::driver_list_read();
    if !list.driver_ok(&driver) {
        return None;
    }
    if let Some(handle) = driver.handle() {
        handle.increment_port_count();
        crate::ddll::erts_ddll_reference_referenced_driver(handle);
    }
    let driver_lock = driver.lock.as_ref().map(crate::drv::io::DriverLock::as_ptr);
    drop(list);
    // Inherit parallelism flag from parent.
    let mut cprt_flgs = 0;
    if creator_port.sched_flags() & crate::drv::port_task::PTS_FLG_PARALLELISM != 0 {
        cprt_flgs |= ERTS_CREATE_PORT_FLAG_PARALLELISM;
    }
    let Some(port) = create_port(name, driver, driver_lock, cprt_flgs, pid, None) else {
        if let Some(dh) = driver.handle() {
            let list = crate::drv::io::driver_list_read();
            dh.decrement_port_count();
            drop(list);
            crate::ddll::erts_ddll_dereference_driver(dh);
        }
        return None;
    };
    let drv_port: Port = *port;
    let port_id = drv_port.id();
    // io.c:838 (driver_create_port): the port's half of the owner link, inserted once the
    // port is in the table.
    drv_port.links().with(drv_port, |links| {
        links.insert(crate::proc_create::port_peer_link(pid));
    });
    // A failed link releases the port's driver reference through erts_port_free.
    let proc_lnk =
        crate::proc_create::ProcessMonitorData::link_signal(crate::proc_create::port_link(port_id));
    if crate::erts_proc_sig_send_link(None, port_id, pid, proc_lnk).is_err() {
        drv_port
            .links()
            .with(drv_port, |links| links.remove(pid.into()));
        if let Some(dh) = driver.handle() {
            let list = crate::drv::io::driver_list_read();
            dh.decrement_port_count();
            drop(list);
        }
        kill_port(drv_port);
        return None;
    }
    if driver_lock.is_none() {
        creator_port.add_xport(port);
    } else {
        // The new port stays locked by this callback: no erts_port_release.
        port.keep_locked();
    }
    drv_port
        .f_drv_data()
        .store(drv_data, std::sync::atomic::Ordering::Release);
    Some(drv_port)
}

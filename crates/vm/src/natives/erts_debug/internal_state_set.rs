//! `erts_debug:set_internal_state/2`: the selectors that change the internal state of the
//! emulator or run a test action in it, for the OTP test suites.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (erts_debug_set_internal_state_2,
//! test_multizero_timeout_in_timeout{,2,3}) and erl_db.c (erts_ets_colliding_names),
//! OTP-29.1.1.

use super::{
    BINARY_LOOP_LIMIT, EmptyMagicRef, INTERNAL_STATE, TEST_LONG_GC_SLEEP,
    UNIQUE_MONOTONIC_INTEGER_STATE, arg_name, uint_words,
};
use crate::natives::bif::erts_bif_prep_error;
use arinsal_term::exc::{EXC_BADARG, EXC_SYSTEM_LIMIT, EXC_UNDEF};
use arinsal_term::{
    HeapAlloc, HeapReservation, ProcessHeapHandle, Term, TermBuilder, atoms, global_atoms,
};
use std::sync::atomic::Ordering;

/// Port of erts/emulator/beam/erl_db.c:5765-5785 (`erts_ets_colliding_names`), OTP-29.1.1.
fn colliding_names(p: &mut crate::CP<'_>, name: arinsal_term::Atom, count: u64) -> Term {
    const META_NAME_TAB_MASK: u64 = 8191;
    let Ok(mut remaining) = usize::try_from(count) else {
        return erts_bif_prep_error(p, EXC_SYSTEM_LIMIT);
    };
    let Some(words) = remaining.checked_mul(2) else {
        return erts_bif_prep_error(p, EXC_SYSTEM_LIMIT);
    };
    if remaining == 0 {
        return Term::NIL;
    }
    let atom_index = u64::from(name.0);
    let mut hp = HeapReservation::new(p.heap_mut(), words);
    let mut builder = TermBuilder::new(&mut hp);
    let mut list = Term::NIL;
    let mut index = atom_index & META_NAME_TAB_MASK;
    while remaining > 0 {
        if index != atom_index {
            while (global_atoms().len() as u64) <= index {
                let next = global_atoms().len();
                let text = format!("am{next:x}");
                if global_atoms().intern(&text).is_err() {
                    drop(hp);
                    return erts_bif_prep_error(p, EXC_SYSTEM_LIMIT);
                }
            }
            list = builder.cons(Term::atom(arinsal_term::Atom(index as u32)), list);
            remaining -= 1;
        }
        index += META_NAME_TAB_MASK + 1;
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    list
}

/// Port of erts/emulator/beam/erl_bif_info.c:5036-5500, OTP-29.1.1.
pub(crate) fn internal_state_set(
    p: &mut crate::CP<'_>,
    esdp: &crate::process::ErtsSchedulerData,
    selector: Term,
    value: Term,
) -> Term {
    if selector == crate::atom_cache::put("available_internal_state")
        && matches!(
            value.as_atom(),
            Some(arinsal_term::atoms::TRUE | arinsal_term::atoms::FALSE)
        )
    {
        let previous = INTERNAL_STATE.swap(
            value == Term::atom(arinsal_term::atoms::TRUE),
            Ordering::Relaxed,
        );
        if value == Term::atom(arinsal_term::atoms::TRUE)
            && let Some(pid) = p.process().pid().to_term()
        {
            // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_set_internal_state_2,
            // available_internal_state), OTP-29.1.1: "Process %T [on node %T ]enabled ...".
            let mut text = b"Process ".to_vec();
            arinsal_arith::printf_term::erts_printf_t(&mut text, pid, -1);
            text.push(b' ');
            if crate::node_tables::is_alive() {
                let (sysname, _) = crate::node_tables::this_node();
                text.extend_from_slice(b"on node ");
                arinsal_arith::printf_term::erts_printf_t(
                    &mut text,
                    crate::atom_cache::put(sysname),
                    -1,
                );
                text.push(b' ');
            }
            text.extend_from_slice(
            b"enabled access to the emulator internal state.\nNOTE: This is an erts internal test feature and should *only* be used by OTP test-suites.\n",
        );
            let text = String::from_utf8_lossy(&text);
            let group_leader = p.heap().abi.group_leader;
            crate::utils::send_warning_to_logger_str(group_leader, &text);
        }
        return Term::atom(if previous {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        });
    }
    if !INTERNAL_STATE.load(Ordering::Relaxed) {
        return erts_bif_prep_error(p, EXC_UNDEF);
    }
    // Port of erts/emulator/beam/erl_bif_info.c:5385-5400 (erts_debug_set_internal_state_2,
    // code_mod_permission), OTP-29.1.1: a busy permission suspends the caller in
    // `erts_try_seize_code_mod_permission` and the BIF yields to its own export
    // (ERTS_BIF_YIELD2), retried once the holder hands the permission over.
    if arg_name(selector) == Some("code_mod_permission") {
        if value == Term::atom(atoms::FALSE) {
            crate::code_ix::release_code_mod_permission();
            return Term::atom(atoms::TRUE);
        }
        if value != Term::atom(atoms::TRUE) {
            return erts_bif_prep_error(p, EXC_BADARG);
        }
        if crate::code_ix::try_seize_code_mod_permission(p.proc_ptr()) {
            return Term::atom(atoms::TRUE);
        }
        crate::bif_traps::vbump_all_reds(p);
        let trap =
            crate::bif_table::trap_export(crate::bif_table::BIF_ERTS_DEBUG_SET_INTERNAL_STATE_2);
        let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
        crate::natives::bif::erts_bif_prep_trap(p, reg, trap, &[selector, value]);
        return Term::NON_VALUE;
    }
    if arg_name(selector) == Some("wait") {
        // Port of erts/emulator/beam/erl_bif_info.c:5248-5265 and erl_process.c:2499
        // (erts_debug_wait_completed), OTP-29.1.1: only one process at a time can wait; the
        // caller is suspended and the last thread to finish its wait resumes it, so `ok` is
        // returned to a process that schedule_out_process leaves out of the run queue.
        let flags = match arg_name(value) {
            Some("deallocations") => {
                crate::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_DEALLOCATIONS
            }
            Some("timer_cancellations") => {
                crate::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_TIMER_CANCELLATIONS
            }
            Some("aux_work") => crate::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_AUX_WORK,
            Some("thread_progress") => {
                crate::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_THREAD_PROGRESS
            }
            _ => {
                return erts_bif_prep_error(p, EXC_BADARG);
            }
        };
        if !p.proc_ptr().erts_debug_wait_completed(esdp, flags) {
            return erts_bif_prep_error(p, EXC_SYSTEM_LIMIT);
        }
        // erl_bif_info.c:5260-5261: ERTS_BIF_YIELD_RETURN (ERTS_VBUMP_ALL_REDS).
        return crate::natives::bif::erts_bif_prep_yield_return(p, Term::atom(atoms::OK));
    }
    match arg_name(selector) {
        // Port of erts/emulator/beam/erl_bif_info.c:5066-5078 (reds_left), OTP-29.1.1.
        Some("reds_left") => {
            let Some(reductions) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if (0..=4000).contains(&reductions) {
                p.heap_mut().abi.fcalls = reductions as i32;
            }
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5079-5106 (block, sleep, block_scheduler),
        // OTP-29.1.1.
        Some(op @ ("block" | "sleep" | "block_scheduler")) => {
            let Some(milliseconds) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if milliseconds > 0 {
                let duration = std::time::Duration::from_millis(milliseconds as u64);
                if op == "block" {
                    crate::erts_thr_progress_block_for(esdp, duration);
                } else {
                    std::thread::sleep(duration);
                }
            }
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5228-5231 (test_long_gc_sleep), OTP-29.1.1.
        Some("test_long_gc_sleep") => {
            let Some(milliseconds) = arinsal_arith::big::term_to_uint(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            TEST_LONG_GC_SLEEP.store(milliseconds, Ordering::Relaxed);
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4976-4996,5402-5413
        // (multizero_timeout_in_timeout), OTP-29.1.1: a timer callback that starts a zero timer
        // callback from within a timer callback, carrying `erts_proc_inc_refc(BIF_P)`.
        Some("multizero_timeout_in_timeout") => {
            let Some(timeout) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            crate::erl_process::timer::erts_start_timer_callback(
                timeout.max(0) as u64,
                test_multizero_timeout_in_timeout,
                p.proc_ptr().inc_refc().into_raw().cast(),
            );
            return Term::atom(atoms::OK);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5107-5123 (next_pid, next_port), OTP-29.1.1.
        Some(op @ ("next_pid" | "next_port")) => {
            let Some(next) = arinsal_arith::big::term_to_uint(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            return match op {
                "next_pid" => match crate::erl_process::erts_scheduler_if_started()
                    .map(|scheduler| scheduler.test_next_process_id(true, next))
                {
                    Some(result) => {
                        TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(result)
                    }
                    None => Term::atom(atoms::FALSE),
                },
                _ => TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                    .int_from_i64(crate::port::test_next_port_id(true, next)),
            };
        }
        Some("force_gc") => {
            let Some(pid) = crate::Pid::from_term(value) else {
                return Term::atom(atoms::FALSE);
            };
            // `rp = erts_pid2proc(BIF_P, ERTS_PROC_LOCK_MAIN, BIF_ARG_2, ERTS_PROC_LOCK_MAIN)`:
            // erts leaves another process's MAIN locked; the callers (hash_SUITE, map_SUITE)
            // pass self().
            let rp = crate::erl_process::erts_pid2proc(
                Some(p.proc_ptr()),
                crate::ERTS_PROC_LOCK_MAIN,
                pid,
                crate::ERTS_PROC_LOCK_MAIN,
            );
            if rp.is_none() {
                return Term::atom(atoms::FALSE);
            }
            // Port of erts/emulator/beam/erl_bif_info.c:5124-5133 and
            // erts/emulator/beam/erl_gc.h:146-153, OTP-29.1.1. The target PID is only
            // checked for existence; ERTS_FORCE_GC sets F_FORCE_GC and gives up the rest of
            // the slice, the collection is the BIF epilogue's (erts_gc_after_bif_call_lhf).
            p.heap_mut().set_force_gc(true);
            crate::bif_traps::vbump_all_reds(p);
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5270-5273
        // (unique_monotonic_integer_state), OTP-29.1.1.
        Some("unique_monotonic_integer_state") => {
            let Some(state) = arinsal_arith::big::to_i64(value)
                .map(|value| value as u64)
                .or_else(|| arinsal_arith::big::term_to_uint(value))
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            UNIQUE_MONOTONIC_INTEGER_STATE.store(state, Ordering::Relaxed);
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5206-5216 (re_loop_limit), OTP-29.1.1:
        // `erts_re_set_loop_limit` owns the process-wide limit used by re_run/re_exec_trap.
        Some("re_loop_limit") => {
            let next = if value == Term::atom(atoms::DEFAULT) {
                0
            } else {
                let Some(limit) = arinsal_arith::big::term_to_uint(value) else {
                    return erts_bif_prep_error(p, EXC_BADARG);
                };
                limit
            };
            let previous = arinsal_re::set_max_loop_limit(next);
            return TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(previous);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5195-5205 (binary_loop_limit), OTP-29.1.1.
        Some("binary_loop_limit") => {
            let next = if value == Term::atom(atoms::DEFAULT) {
                0
            } else {
                let Some(limit) = arinsal_arith::big::term_to_uint(value) else {
                    return erts_bif_prep_error(p, EXC_BADARG);
                };
                limit
            };
            let previous = BINARY_LOOP_LIMIT.swap(next, Ordering::Relaxed);
            return TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(previous);
        }
        Some("unicode_loop_limit") => {
            // Port of erts/emulator/beam/erl_bif_info.c:5217-5227
            // (erts_debug_set_internal_state_2), OTP-29.1.1.
            let next = if value == Term::atom(atoms::DEFAULT) {
                -1
            } else {
                let Some(limit) = crate::natives::erl_bif_binary::term_to_uint(value) else {
                    return erts_bif_prep_error(p, EXC_BADARG);
                };
                limit as i64
            };
            let previous = crate::natives::erl_unicode::erts_unicode_set_loop_limit(next);
            return Term::make_small(previous);
        }
        Some("gc_state")
            if value == Term::atom(atoms::TRUE) || value == Term::atom(atoms::FALSE) =>
        {
            let previous = p.set_gc_enabled(value == Term::atom(atoms::TRUE));
            return Term::atom(if previous { atoms::TRUE } else { atoms::FALSE });
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5150-5183 (inconsistent_heap), OTP-29.1.1.
        Some("inconsistent_heap") if value == Term::atom(atoms::START) => {
            p.set_gc_enabled(false);
            let index = p.heap().used_words();
            let broken = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .tuple(&[Term::atom(atoms::OK)]);
            let base = p.heap().heap_bounds().0 as usize;
            let address = broken.tagged_word() & !7;
            let Some(word_index) = address
                .checked_sub(base as u64)
                .and_then(|offset| usize::try_from(offset / 8).ok())
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if word_index != index
                || !p.heap_mut().debug_write_heap_word(word_index, 1234 << 6)
                || !p.heap_mut().debug_write_heap_word(word_index + 1, u64::MAX)
            {
                return erts_bif_prep_error(p, EXC_BADARG);
            }
            return broken;
        }
        Some("inconsistent_heap") => {
            let address = value.tagged_word() & !7;
            let base = p.heap().heap_bounds().0 as usize;
            let Some(word_index) = address
                .checked_sub(base as u64)
                .and_then(|offset| usize::try_from(offset / 8).ok())
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if !p.heap_mut().debug_write_heap_word(word_index, 1 << 6)
                || !p
                    .heap_mut()
                    .debug_write_heap_word(word_index + 1, Term::atom(atoms::OK).tagged_word())
            {
                return erts_bif_prep_error(p, EXC_BADARG);
            }
            p.set_gc_enabled(true);
            return Term::atom(atoms::OK);
        }
        Some("debugger_support") if value == Term::atom(atoms::TRUE) => {
            crate::trace_bp::enable_debugger_support();
            return Term::atom(atoms::OK);
        }
        Some("debugger_support") => return Term::atom(atoms::BADARG),
        Some("jit_asm_dump")
            if value == Term::atom(atoms::TRUE) || value == Term::atom(atoms::FALSE) =>
        {
            // Port of erts/emulator/beam/erl_bif_info.c:5416-5428 (jit_asm_dump), OTP-29.1.1.
            let previous = arinsal_beamops::ERTS_JIT_ASM_DUMP
                .swap(value == Term::atom(atoms::TRUE), Ordering::Relaxed);
            return Term::atom(if previous { atoms::TRUE } else { atoms::FALSE });
        }
        Some(op @ ("ets_force_split" | "ets_debug_random_split_join")) => {
            let Some([table, on]) = crate::natives::ets::tuple_items(value)
                .as_deref()
                .and_then(|items| <&[Term; 2]>::try_from(items).ok().copied())
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let Ok(table) = crate::raw::ets::tid2tab(table) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let random = op == "ets_debug_random_split_join";
            let enabled = on == Term::atom(atoms::TRUE);
            // Port of erts/emulator/beam/erl_db.c (erts_ets_force_split,
            // erts_ets_debug_random_split_join), OTP-29.1.1.
            let changed = table.with(|table| {
                if random {
                    crate::db::erts_ets_debug_random_split_join(table, enabled)
                } else {
                    crate::db::erts_ets_force_split(table, enabled)
                }
            });
            return if changed {
                Term::atom(atoms::OK)
            } else {
                erts_bif_prep_error(p, EXC_BADARG)
            };
        }
        Some("ets_force_trap") => return Term::atom(atoms::NOTSUP),
        Some("proc_sig_buffers") if value == Term::atom(atoms::TRUE) => {
            return Term::atom(
                if p.process().message_queue_data() == crate::process::MessageQueueData::OffHeap
                    && p.process().force_parallel_signal_buffers()
                {
                    atoms::TRUE
                } else {
                    atoms::FALSE
                },
            );
        }
        Some("proc_sig_buffers") => return Term::atom(atoms::NOTSUP),
        // Port of erts/emulator/beam/erl_bif_info.c:5232-5234 (abort), OTP-29.1.1:
        // `erts_exit(ERTS_ABORT_EXIT, "%T\n", BIF_ARG_2)`.
        Some("abort") => {
            let mut text = Vec::new();
            arinsal_arith::printf_term::erts_printf_t(&mut text, value, -1);
            eprintln!("{}", String::from_utf8_lossy(&text));
            std::process::abort();
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4967-4974,5266-5269 (broken_halt), OTP-29.1.1:
        // `erts_exit(ERTS_DUMP_EXIT, "%T", bif_arg_2)`: the slogan, then the crash dump
        // bif_SUITE:erlang_halt/1 reads back. erts sets the scheduler's `run_queue` to NULL first
        // so the dump's scheduler block faults and the SEGV handler resumes it; the Rust dump
        // never dereferences it, so there is nothing to fault.
        Some("broken_halt") => {
            let mut text = Vec::new();
            arinsal_arith::printf_term::erts_printf_t(&mut text, value, -1);
            crate::natives::node::erts_exit_dump(&text);
        }
        // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_set_internal_state_2,
        // "kill_dist_connection") and dist.c (erts_kill_dist_connection), OTP-29.1.1.
        Some("kill_dist_connection") => {
            let Some(node) = value.as_atom() else {
                return Term::atom(atoms::FALSE);
            };
            let Some(dep) = crate::node_tables::erts_sysname_to_connected_dist_entry(node) else {
                return Term::atom(atoms::FALSE);
            };
            let connection_id = {
                let _entry = dep.rlock();
                dep.connection_id()
            };
            crate::dist::erts_kill_dist_connection(&dep, connection_id);
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5184-5194 (colliding_names), OTP-29.1.1.
        Some("colliding_names") => {
            let Some((2, [name, count])) = crate::natives::raw::tuple_prefix::<2>(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let (Some(name), Some(count)) =
                (name.as_atom(), arinsal_arith::big::term_to_uint(count))
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            return colliding_names(p, name, count);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5285-5295 (fill_heap), OTP-29.1.1:
        // HeapWordsLeft is bounded by HEAP_LIMIT, which leaves the redzone free.
        Some("fill_heap") => {
            let left = p.heap().words_left();
            if left > 1 {
                let hp = p.heap_mut().alloc_halloc(left);
                p.heap_mut().write_filler(hp, left);
            }
            if value == Term::atom(atoms::TRUE) {
                p.heap_mut().set_fullsweep_after(0);
            }
            return Term::atom(atoms::OK);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5358-5367 (mbuf), OTP-29.1.1.
        Some("mbuf") => {
            return arinsal_term::copy_term(
                value,
                &mut arinsal_term::FragmentAlloc::new(p.heap_mut()),
            );
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5296-5310 (make, magic_ref), OTP-29.1.1:
        // HAlloc(ERTS_MAGIC_REF_THING_SIZE + 3 + erts_bld_uword(bin_addr)) once.
        Some("make") if value == Term::atom(atoms::MAGIC_REF) => {
            // Port of erts/emulator/beam/erl_binary.h:416 (erts_create_magic_binary_x ->
            // erts_make_magic_ref_in_array), OTP-29.1.1.
            let mut refn = [0; 3];
            crate::unique::erts_make_magic_ref_in_array(&mut refn);
            let owner =
                arinsal_term::MagicBin::with_erts_payload_size_and_refn(EmptyMagicRef, 0, refn);
            let address = arinsal_term::MagicBin::as_ptr(&owner) as u64;
            let sz = 3 + 3 + uint_words(address);
            let mut hp = HeapReservation::new(p.heap_mut(), sz);
            let mut builder = TermBuilder::new(&mut hp);
            let address_term = builder.int_from_u64(address);
            let reference = builder.magic_ref(owner);
            let res = builder.tuple2(reference, address_term);
            debug_assert_eq!(hp.cursor(), hp.limit());
            return res;
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5311-5334 (binary), OTP-29.1.1:
        // allocate a zero-filled driver refc binary via erts_bin_drv_alloc_fnf and wrap it
        // directly in a refc bitstring on the process heap.
        Some("binary") => {
            let Some(size) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let Ok(size) = usize::try_from(size) else {
                return Term::atom(atoms::FALSE);
            };
            let Some(bit_len) = size.checked_mul(8) else {
                return Term::atom(atoms::FALSE);
            };
            let Some(mut binary) = arinsal_term::RefcBinary::drv_alloc_fnf(size) else {
                return Term::atom(atoms::FALSE);
            };
            if let Some(bytes) = binary.bytes_mut_unique() {
                bytes.fill(0);
            }
            return TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .refc_binary(binary, bit_len);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5274-5284 (node_tab_delayed_delete),
        // OTP-29.1.1.
        Some("node_tab_delayed_delete") => {
            let Some(timeout) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            crate::erts_thr_progress_block_for(esdp, std::time::Duration::ZERO);
            crate::node_tables::test_node_tab_delayed_delete(timeout);
            return Term::atom(atoms::OK);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5368-5384 (remove_dflags), OTP-29.1.1.
        Some("remove_dflags") => {
            let Some(flags) = arinsal_arith::big::term_to_uint(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if flags & crate::node_tables::DFLAG_DIST_MANDATORY != 0 {
                return erts_bif_prep_error(p, EXC_BADARG);
            }
            crate::node_tables::test_remove_dflags(Some(flags));
            return Term::atom(atoms::OK);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5445-5451 (process_uniq_counter), OTP-29.1.1.
        Some("process_uniq_counter") => {
            let Some(counter) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            p.heap_mut().abi.uniq = counter;
            return Term::atom(atoms::OK);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5452-5470 (proc_sig_block), OTP-29.1.1.
        Some("proc_sig_block") => {
            let Some((2, [pid_term, time_term])) = crate::natives::raw::tuple_prefix::<2>(value)
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let (Some(pid), Some(milliseconds)) = (
                crate::Pid::from_term(pid_term),
                arinsal_arith::big::to_i64(time_term),
            ) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let from = p.pid().into();
            let signal = crate::process::Message::signal_node(
                from,
                crate::Signal::ProcSigBlock(milliseconds),
            );
            return Term::atom(
                if crate::proc_queue_signal(
                    Some(p.process()),
                    from,
                    pid,
                    &mut Some(signal),
                    false,
                    arinsal_term::message::sigtag::OP_RPC,
                ) {
                    atoms::TRUE
                } else {
                    atoms::FALSE
                },
            );
        }
        _ => {}
    }
    erts_bif_prep_error(p, EXC_BADARG)
}

// Port of erts/emulator/beam/erl_bif_info.c:4976-4996 (test_multizero_timeout_in_timeout,
// test_multizero_timeout_in_timeout2, test_multizero_timeout_in_timeout3), OTP-29.1.1.
fn test_multizero_timeout_in_timeout(vproc: *mut std::ffi::c_void) {
    crate::erl_process::timer::erts_start_timer_callback(
        0,
        test_multizero_timeout_in_timeout2,
        vproc,
    );
}

fn test_multizero_timeout_in_timeout2(vproc: *mut std::ffi::c_void) {
    crate::erl_process::timer::erts_start_timer_callback(
        0,
        test_multizero_timeout_in_timeout3,
        vproc,
    );
}

fn test_multizero_timeout_in_timeout3(vproc: *mut std::ffi::c_void) {
    let proc = crate::erl_process::erts_proc_take_callback_refc(vproc.cast());
    let mp = crate::erts_alloc_message(0);
    let msg = crate::atom_cache::put("multizero_timeout_in_timeout_done");
    crate::erts_queue_message(
        &proc,
        0,
        mp,
        msg,
        Term::atom(arinsal_term::atoms::SYSTEM),
        None,
    );
    // erts_proc_dec_refc(proc) when `proc` drops.
}

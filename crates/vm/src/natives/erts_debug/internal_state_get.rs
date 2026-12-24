//! `erts_debug:get_internal_state/1`: the selectors that read the internal state of the
//! emulator, as atoms and as tuples, for the OTP test suites.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1), OTP-29.1.1.

use super::relations::{
    current_relations, internal_link_list_from, internal_monitor_list_from, remote_relations,
};
use super::stack_check::{
    erts_check_stack_recursion_downwards, erts_check_stack_recursion_upwards,
    erts_is_above_stack_limit,
};
use super::tier2_state::{
    tier2_image_state, tier2_install_state, tier2_installed_state, tier2_internal_state,
    tier2_regions_state,
};
use super::{EmptyMagicRef, INTERNAL_STATE, UNIQUE_MONOTONIC_INTEGER_STATE, arg_name, uint_words};
use crate::natives::bif::erts_bif_prep_error;
use arinsal_term::exc::{EXC_BADARG, EXC_SYSTEM_LIMIT, EXC_UNDEF};
use arinsal_term::{HeapReservation, ProcessHeapHandle, Term, TermBuilder, atoms, global_atoms};
use std::sync::atomic::Ordering;

/// Port of erts/emulator/beam/erl_bif_info.c:4591-4928 (`erts_debug_get_internal_state_1`,
/// tuple selectors), OTP-29.1.1.
fn internal_state_tuple_get(p: &mut crate::CP<'_>, selector: Term) -> Option<Term> {
    let (arity, fields) = crate::natives::raw::tuple_prefix::<4>(selector)?;
    let name = arg_name(fields[0])?;
    if arity == 4 {
        return match name {
            "tier2_install" => Some(tier2_install_state(
                p,
                fields[1].as_atom()?,
                fields[2].as_atom()?,
                fields[3],
            )),
            "tier2_installed" => Some(tier2_installed_state(
                p,
                fields[1].as_atom()?,
                fields[2].as_atom()?,
                fields[3],
            )),
            _ => None,
        };
    }
    if arity == 3 {
        return match name {
            // Port of erts/emulator/beam/erl_bif_info.c:4920-4922, OTP-29.1.1.
            "term_to_binary" => Some(crate::natives::external::erts_debug_term_to_binary(
                p, fields[1], fields[2],
            )),
            // Port of erts/emulator/beam/erl_bif_info.c:4891-4911, OTP-29.1.1.
            "check_time_config" => {
                let valid_correction =
                    fields[1] == Term::atom(atoms::TRUE) || fields[1] == Term::atom(atoms::FALSE);
                let valid_mode = matches!(
                    arg_name(fields[2]),
                    Some("no_time_warp" | "single_time_warp" | "multi_time_warp")
                );
                (valid_correction && valid_mode).then(|| Term::atom(atoms::TRUE))
            }
            // Port of erts/emulator/beam/erl_bif_info.c:4912-4919, OTP-29.1.1.
            "make_unique_integer" => {
                let (Some(first), Some(second)) = (
                    arinsal_arith::big::term_to_uint(fields[1]),
                    arinsal_arith::big::term_to_uint(fields[2]),
                ) else {
                    return Some(erts_bif_prep_error(p, EXC_BADARG));
                };
                let value = crate::unique::debug_make_unique_integer(first, second);
                Some(TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_i128(value))
            }
            _ => None,
        };
    }
    if arity != 2 {
        return None;
    }
    let value = fields[1];
    match name {
        "tier2_image" => Some(tier2_image_state(p, value.as_atom()?)),
        // Port of erts/emulator/beam/erl_bif_info.c:4842-4852 ({atom, Ix}), OTP-29.1.1.
        "atom" => {
            let Some(index) = arinsal_arith::big::term_to_uint(value)
                .and_then(|value| usize::try_from(value).ok())
            else {
                return Some(erts_bif_prep_error(p, EXC_BADARG));
            };
            let table = global_atoms();
            while index >= table.len() {
                let size = table.len();
                let name = format!("am{size:x}");
                if table.intern(&name).is_err() {
                    return Some(erts_bif_prep_error(p, EXC_SYSTEM_LIMIT));
                }
            }
            Some(Term::atom(arinsal_term::Atom(index as u32)))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4834-4841 ({internal_hash, Term}), OTP-29.1.1.
        "internal_hash" => {
            let hash = arinsal_term::internal_hash(value);
            Some(TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(hash))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4609-4625 ({connection_id, Node}), OTP-29.1.1.
        "connection_id" => {
            let dep = value
                .as_atom()
                .and_then(crate::node_tables::erts_sysname_to_connected_dist_entry);
            let Some(dep) = dep else {
                return Some(erts_bif_prep_error(p, EXC_BADARG));
            };
            let con_id = {
                let _entry = dep.rlock();
                u64::from(dep.connection_id())
            };
            Some(TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(con_id))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4881-4886 ({native_record_def, Rec}), OTP-29.1.1.
        "native_record_def" => value.record_snapshot().map(|record| record.definition),
        // Port of erts/emulator/beam/erl_bif_info.c:4595-4601, OTP-29.1.1.
        "node_and_dist_references" if arg_name(value) == Some("blocked") => {
            if crate::erts_is_multi_scheduling_blocked() <= 0 {
                return Some(erts_bif_prep_error(p, EXC_BADARG));
            }
            Some(crate::node_tables::references::erts_get_node_and_dist_references(p))
        }
        // Beyond erts: `{tier2_resume_point, Pid}`, whether the scheduled-out process `Pid` will
        // resume in tier-2 region code: `true` or `false`. The MAIN lock is taken as
        // erl_bif_info.c's `{link_list, Pid}` takes it: erts_pid2proc waits for it.
        "tier2_resume_point" => {
            let pid = crate::Pid::from_term(value)?;
            let Some(remote) = crate::erts_pid2proc(
                Some(p.proc_ptr()),
                crate::ERTS_PROC_LOCK_MAIN,
                pid,
                crate::ERTS_PROC_LOCK_MAIN,
            ) else {
                return Some(Term::atom(atoms::UNDEFINED));
            };
            let mut main = crate::MainLock::from_held(remote.native_abi());
            let pc = crate::CP::new(&remote, &mut main).heap().abi.i.addr();
            Some(Term::atom(
                if crate::beam_ranges::erts_tier2_resolve_pc(pc).is_some() {
                    atoms::TRUE
                } else {
                    atoms::FALSE
                },
            ))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4602-4608 ({process_status, Pid}), OTP-29.1.1.
        "process_status" => {
            let pid = crate::Pid::from_term(value)?;
            Some(crate::process::erts_process_status(pid))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4626-4664 ({link_list, Pid}), OTP-29.1.1.
        "link_list" => {
            let pid = crate::Pid::from_term(value)?;
            if Some(pid) != p.process().self_pid() {
                return match remote_relations(p, pid) {
                    Some(relations) => Some(internal_link_list_from(p, &relations.links)),
                    None => Some(Term::atom(atoms::UNDEFINED)),
                };
            }
            match current_relations(p) {
                Some(relations) => Some(internal_link_list_from(p, &relations.links)),
                None => Some(p.erts_bif_exited()),
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4692-4735 ({monitor_list, Pid}), OTP-29.1.1.
        "monitor_list" => {
            let pid = crate::Pid::from_term(value)?;
            if Some(pid) != p.process().self_pid() {
                return match remote_relations(p, pid) {
                    Some(relations) => Some(internal_monitor_list_from(
                        p,
                        &relations.monitors,
                        &relations.monitored_by,
                    )),
                    None => Some(Term::atom(atoms::UNDEFINED)),
                };
            }
            match current_relations(p) {
                Some(relations) => Some(internal_monitor_list_from(
                    p,
                    &relations.monitors,
                    &relations.monitored_by,
                )),
                None => Some(p.erts_bif_exited()),
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4751-4761 ({channel_number, Node}), OTP-29.1.1.
        "channel_number" => {
            let channel = value
                .as_atom()
                .and_then(crate::node_tables::find_dist_entry)
                .map_or(Term::atom(atoms::UNDEFINED), |dep| {
                    Term::make_small(i64::from(dep.channel_no()))
                });
            Some(channel)
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4802-4812 ({dist_ctrl, Node}), OTP-29.1.1.
        "dist_ctrl" => {
            let controller = value.as_atom().and_then(|node| {
                let dep = crate::node_tables::erts_sysname_to_connected_dist_entry(node)?;
                let _entry = dep.rlock();
                let cid = dep.cid();
                (cid.is_pid() || cid.is_port()).then_some(cid)
            });
            Some(controller.unwrap_or_else(|| Term::atom(atoms::UNDEFINED)))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4824-4833 ({reader_groups_map, N}), OTP-29.1.1.
        "reader_groups_map" => {
            let groups = value.as_small()?;
            if !(1..=i64::from(i32::MAX)).contains(&groups) {
                return None;
            }
            Some(crate::natives::erl_cpu_topology::erts_debug_reader_groups_map(p, groups))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4821-4823, OTP-29.1.1.
        "fake_scheduler_bindings" => {
            let mode = arg_name(value)?;
            Some(crate::natives::erl_cpu_topology::erts_fake_scheduler_bindings(p, mode))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4813-4820, OTP-29.1.1.
        "atom_out_cache_index" => {
            let atom = value.as_atom()?;
            Some(Term::make_small(i64::from(atom.0 % 2039)))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4762-4801 ({binary_info, Bin}), OTP-29.1.1.
        "binary_info" => {
            let view = arinsal_term::raw::BinRef::try_from(value).ok()?;
            if let Some(owner) = arinsal_term::binary_owner(value) {
                let orig_size = view.referenced_byte_size() as u64;
                let nbytes = view.bit_len().div_ceil(8) as u64;
                let flags = owner.flags().unwrap_or(0) as i64;
                let heap_size = 3 + 5 + uint_words(orig_size) + uint_words(nbytes);
                let mut hp = HeapReservation::new(p.heap_mut(), heap_size);
                let mut builder = TermBuilder::new(&mut hp);
                let orig_term = builder.int_from_u64(orig_size);
                let bin_info = builder.tuple2(Term::atom(atoms::BINARY), orig_term);
                let size_term = builder.int_from_u64(nbytes);
                let res = builder.tuple4(
                    crate::atom_cache::put("refc_binary"),
                    size_term,
                    bin_info,
                    Term::make_small(flags),
                );
                debug_assert_eq!(hp.cursor(), hp.limit());
                Some(res)
            } else {
                Some(crate::atom_cache::put("heap_binary"))
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4853-4880 ({magic_ref, Ref}), OTP-29.1.1.
        "magic_ref" => {
            if !value.is_magic_ref() {
                return Some(Term::atom(atoms::FALSE));
            }
            let Some(owner) = value.magic_owner() else {
                return Some(Term::atom(atoms::FALSE));
            };
            let address = arinsal_term::MagicBin::as_ptr(&owner) as u64;
            let references = owner.refc().saturating_sub(1) as u64;
            let test_type = Term::atom(if owner.downcast_ref::<EmptyMagicRef>().is_some() {
                atoms::TRUE
            } else {
                atoms::FALSE
            });
            let sz = 4 + uint_words(address) + uint_words(references);
            let mut hp = HeapReservation::new(p.heap_mut(), sz);
            let mut builder = TermBuilder::new(&mut hp);
            let address_term = builder.int_from_u64(address);
            let references_term = builder.int_from_u64(references);
            let res = builder.tuple3(address_term, references_term, test_type);
            debug_assert_eq!(hp.cursor(), hp.limit());
            Some(res)
        }
        _ => None,
    }
}

/// Port of erts/emulator/beam/erl_bif_info.c:4339-4947, OTP-29.1.1.
pub(crate) fn internal_state_get(p: &mut crate::CP<'_>, selector: Term) -> Term {
    if !INTERNAL_STATE.load(Ordering::Relaxed) {
        return erts_bif_prep_error(p, EXC_UNDEF);
    }
    if selector.classify() == arinsal_term::TermKind::Tuple
        && let Some(result) = internal_state_tuple_get(p, selector)
    {
        return result;
    }
    match arg_name(selector) {
        // Port of erts/emulator/beam/erl_bif_info.c:4350-4353 (reds_left), OTP-29.1.1.
        Some("reds_left") => Term::make_small(i64::from(p.heap().abi.fcalls.max(0))),
        Some("available_internal_state") => Term::atom(atoms::TRUE),
        Some("force_heap_frags" | "hashmap_collision_bonanza") => Term::atom(atoms::FALSE),
        // Port of erl_bif_info.c:4503 (`ERTS_HAVE_TRY_CATCH && ERTS_SYS_SUSPEND_SIGNAL`).
        // erl_unix_sys.h defines ERTS_HAVE_TRY_CATCH only `!defined(__APPLE__)`.
        Some("scheduler_dump") => Term::atom(if cfg!(all(unix, not(target_vendor = "apple"))) {
            atoms::TRUE
        } else {
            atoms::FALSE
        }),
        Some("debugger_support") => Term::atom(if crate::trace_bp::debugger_supported() {
            atoms::TRUE
        } else {
            atoms::FALSE
        }),
        Some("lc_graph" | "flxctr_memory_usage") => Term::atom(atoms::NOTSUP),
        Some("re_yield_coverage") => Term::atom(atoms::UNDEFINED),
        Some("dirty_gc_limit") => Term::make_small(131_072),
        Some("max_atom_out_cache_index") => Term::make_small(2038),
        // Port of erts/emulator/beam/erl_bif_info.c:4414-4424 (process_info_args), OTP-29.1.1.
        Some("process_info_args") => {
            const NAMES: [&str; 41] = [
                "registered_name",
                "current_function",
                "initial_call",
                "status",
                "messages",
                "message_queue_len",
                "links",
                "monitors",
                "monitored_by",
                "dictionary",
                "trap_exit",
                "error_handler",
                "heap_size",
                "stack_size",
                "memory",
                "garbage_collection",
                "group_leader",
                "reductions",
                "priority",
                "trace",
                "binary",
                "sequential_trace_token",
                "catchlevel",
                "backtrace",
                "last_calls",
                "total_heap_size",
                "suspending",
                "min_heap_size",
                "min_bin_vheap_size",
                "max_heap_size",
                "current_location",
                "current_stacktrace",
                "message_queue_data",
                "garbage_collection_info",
                "magic_ref",
                "fullsweep_after",
                "parent",
                "async_dist",
                "dictionary",
                "label",
                "priority_messages",
            ];
            let mut hp = HeapReservation::new(p.heap_mut(), 2 * NAMES.len());
            let mut builder = TermBuilder::new(&mut hp);
            let mut res = Term::NIL;
            for &name in NAMES.iter().rev() {
                res = builder.cons(crate::atom_cache::put(name), res);
            }
            debug_assert_eq!(hp.cursor(), hp.limit());
            res
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4373-4379 (DbTable_words), OTP-29.1.1.
        Some("DbTable_words") => TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).tuple2(
            Term::make_small(crate::db::DB_TABLE_WORDS as i64),
            Term::make_small(crate::db::raw::erts_ets_hash_sizeof_ext_segtab() as i64),
        ),
        // Port of erts/emulator/beam/erl_bif_info.c:4380-4413 (check_io_debug), OTP-29.1.1.
        Some("check_io_debug") => {
            let stats = crate::check_io::debug_info();
            let used_fds = stats.used_fds as u64;
            let driver_selects = stats.driver_selects as u64;
            let nif_selects = stats.nif_selects as u64;
            let sz =
                5 + uint_words(used_fds) + uint_words(driver_selects) + uint_words(nif_selects);
            let mut hp = HeapReservation::new(p.heap_mut(), sz);
            let mut builder = TermBuilder::new(&mut hp);
            let used_fds = builder.int_from_u64(used_fds);
            let driver_selects = builder.int_from_u64(driver_selects);
            let nif_selects = builder.int_from_u64(nif_selects);
            let res = builder.tuple4(Term::make_small(0), used_fds, driver_selects, nif_selects);
            debug_assert_eq!(hp.cursor(), hp.limit());
            res
        }
        Some("mmap") => Term::atom(atoms::UNDEFINED),
        Some("tier2") => tier2_internal_state(p),
        Some("tier2_regions") => tier2_regions_state(p),
        Some("tier2_idle") => {
            if crate::beamasm_integration::tier2::erts_tier2_wait_idle(p) {
                // The serving of the last request resumes the caller.
                return crate::natives::bif::erts_bif_prep_yield_return(p, Term::atom(atoms::OK));
            }
            Term::atom(atoms::OK)
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4489-4503 (stack_check), OTP-29.1.1.
        Some("stack_check") => {
            use arinsal_alloc::ethr::stack_marker;
            let c = stack_marker();
            let size = if erts_is_above_stack_limit(c) {
                erts_check_stack_recursion_downwards(c, c)
            } else {
                erts_check_stack_recursion_upwards(c, c)
            };
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(size as u64)
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4466-4468, OTP-29.1.1.
        Some("unique_monotonic_integer_state") => {
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .int_from_u64(UNIQUE_MONOTONIC_INTEGER_STATE.load(Ordering::Relaxed))
        }
        // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1).
        Some("persistent_term") => {
            crate::natives::erl_bif_persistent::erts_debug_persistent_term_xtra_info(p)
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4469-4488, OTP-29.1.1.
        Some("min_unique_monotonic_integer" | "min_unique_integer") => {
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .int_from_i64(-576_460_752_303_423_488)
        }
        // Port of erts/emulator/beam/erl_process.c:5538 (erts_debug_nbalance),
        // OTP-29.1.1.
        Some("nbalance") => {
            let checks = crate::erl_process::erts_scheduler_if_started()
                .map_or(0, |scheduler| scheduler.balance_checks());
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(checks)
        }
        Some("monitoring_nodes") => crate::node_tables::erts_processes_monitoring_nodes(p),
        // Port of erts/emulator/beam/erl_bif_info.c:4354-4357 (node_and_dist_references):
        // `BIF_TRAP1(get_internal_state_blocked, ...)` blocks multi scheduling first.
        Some("node_and_dist_references") => crate::natives::bif::erts_bif_prep_trap_ret(
            p,
            crate::natives::erl_bif_info::get_internal_state_blocked_export(),
            &[selector],
        ),
        // Port of erts/emulator/beam/erl_bif_info.c:4454-4462 (erts_debug_get_internal_state_1,
        // memory) and erts_memory, OTP-29.1.1.
        Some("memory") => {
            let mut result = None;
            crate::erl_process::erts_scheduler().with_thread_progress_blocked(|| {
                let values = crate::natives::erl_alloc::memory_values();
                let sz: usize = values.iter().map(|(_, value)| 5 + uint_words(*value)).sum();
                let mut hp = HeapReservation::new(p.heap_mut(), sz);
                let mut builder = TermBuilder::new(&mut hp);
                let mut list = Term::NIL;
                for &(name, value) in values.iter().rev() {
                    let value_term = builder.int_from_u64(value);
                    let pair = builder.tuple2(crate::atom_cache::put(name), value_term);
                    list = builder.cons(pair, list);
                }
                debug_assert_eq!(hp.cursor(), hp.limit());
                result = Some(list);
            });
            result.expect("thread progress block runs the memory request")
        }
        // Port of erts/emulator/beam/erl_ptab.c (erts_debug_ptab_list), OTP-29.1.1:
        // every element of the process table.
        Some("processes") => {
            let pids = crate::process::process_pids();
            let count = pids.iter().filter(|pid| pid.to_term().is_some()).count();
            if count == 0 {
                return Term::NIL;
            }
            let mut hp = HeapReservation::new(p.heap_mut(), 2 * count);
            let mut builder = TermBuilder::new(&mut hp);
            let mut res = Term::NIL;
            for pid in pids.iter().rev() {
                if let Some(pid_term) = pid.to_term() {
                    res = builder.cons(pid_term, res);
                }
            }
            debug_assert_eq!(hp.cursor(), hp.limit());
            res
        }
        Some("processes_bif_info") => crate::natives::erl_ptab::erts_debug_ptab_list_bif_info(p),
        // Port of erts/emulator/beam/erl_bif_info.c:4361-4372 (next_pid, next_port), OTP-29.1.1.
        Some("next_pid") => {
            let next = crate::erl_process::erts_scheduler_if_started()
                .map(|scheduler| scheduler.test_next_process_id(false, 0));
            match next {
                Some(next) => {
                    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(next)
                }
                None => Term::atom(atoms::FALSE),
            }
        }
        Some("next_port") => {
            let next = crate::port::test_next_port_id(false, 0);
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_i64(next)
        }
        _ => erts_bif_prep_error(p, EXC_BADARG),
    }
}

//! The `process_info` items that need more than a field read: messages, dictionary, links, monitors,
//! binary, initial and current function, label and the like.
//! Port of erts/emulator/beam/erl_bif_info.c (`process_info_aux` arms, `current_function`, `current_stacktrace`),
//! OTP-29.1.1.

use super::erts_stack_dump;
use super::info::{InfoSource, info_produce, info_unreserve};
use super::info_args::ERTS_PI_FLAG_REQUEST_FOR_OTHER;
use crate::beam_ranges::{erts_lookup_function_info, erts_set_current_function};
use crate::natives::erl_process_dict;
use crate::{Pid, Process};
use arinsal_term::{HeapAlloc, HeapFactory, HeapFactoryBuilder, Term, TermBuilder, TermError};

#[inline(never)]
// Port of erts/emulator/beam/erl_bif_info.c:1689 (ERTS_PI_IX_MESSAGES), OTP-29.1.1.
pub(super) fn process_info_item_messages(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    msgq_len: &mut isize,
    flags: i32,
    reserve: &mut usize,
    info_reds: &mut i32,
) -> Term {
    let sensitive = crate::trace::is_sensitive(p.process());
    if p.heap().abi.sig_qs.mq_len == 0 || sensitive {
        *msgq_len = 0;
        return Term::NIL;
    }
    let info_on_self = flags & ERTS_PI_FLAG_REQUEST_FOR_OTHER == 0;
    let self_on_heap = info_on_self
        && p.process().message_queue_data() == crate::process::MessageQueueData::OnHeap;
    let (mut messages, heap_need) = p.msgq().prep_msgq_for_inspection(self_on_heap);
    *msgq_len = messages.len() as isize;
    *reserve += heap_need + messages.len() * 2;
    *info_reds = info_reds.saturating_add((messages.len() / 4) as i32);
    let mut result = Term::NIL;
    for (message, copy_words) in messages.iter().rev() {
        let words = copy_words + 2;
        info_unreserve(reserve, words);
        result = info_produce(factory, p, *reserve, words, |block| {
            let copied = if copy_words == 0 {
                message
            } else {
                block.copy_struct(message, copy_words)
            };
            Ok::<_, TermError>(block.cons(copied, result))
        })
        .expect("process_info reserves the words it builds");
    }
    result
}

#[inline(never)]
pub(super) fn process_info_item_dictionary(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: usize,
    info_reds: &mut i32,
) -> Term {
    let sensitive = crate::trace::is_sensitive(p.process());
    let Some(dictionary) = p.process().dictionary().as_ref().filter(|_| !sensitive) else {
        return Term::NIL;
    };
    let result = erl_process_dict::erts_dictionary_copy(factory, p.heap_mut(), dictionary, reserve)
        .expect("process_info reserves the words it builds");
    *info_reds = info_reds.saturating_add((dictionary.num_elements() / 4) as i32);
    result
}

/// `NC_HEAP_SIZE(term)`, 0 for an immediate.
fn nc_heap_size(term: Term) -> usize {
    if term.is_immed() {
        0
    } else {
        arinsal_term::size_object(term)
    }
}

/// `STORE_NC(&hp, hfact->off_heap, term)`; an immediate is its own copy.
fn store_nc(block: &mut TermBuilder<'_, HeapFactoryBuilder<'_>>, term: Term) -> Term {
    match nc_heap_size(term) {
        0 => term,
        words => block.copy_struct(term, words),
    }
}

/// `MI_INC`: the records `EXTEND_MONITOR_INFOS` adds at a time.
const MI_INC: usize = 50;

#[inline(never)]
// Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, ERTS_PI_IX_LINKS, and
// collect_one_link), OTP-29.1.1.
pub(super) fn process_info_item_links(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: &mut usize,
    info_reds: &mut i32,
) -> Term {
    let mut links = Vec::<Term>::new();
    for link in p.process().links().iter() {
        if link.unlinking() != 0 {
            continue;
        }
        if links.len() == links.capacity() {
            links.reserve_exact(MI_INC);
        }
        links.push(link.other());
        *reserve += 2 + nc_heap_size(link.other());
    }
    *info_reds = info_reds.saturating_add((links.len() / 4) as i32);
    let mut result = Term::NIL;
    for link in links {
        let words = 2 + nc_heap_size(link);
        info_unreserve(reserve, words);
        result = info_produce(factory, p, *reserve, words, |block| {
            let item = store_nc(block, link);
            block.cons(item, result)
        });
    }
    result
}

/// What `process_info(P, monitors)` shows of one origin.
struct OriginInfo {
    kind: Term,
    /// `other.item`, or the name for a monitor made by name.
    entity: Term,
    /// The node of a monitor made by name.
    node: Option<Term>,
}

impl OriginInfo {
    /// `None` for a target, an origin of another type (alias, node, suspend) and the monitor of a
    /// spawn that has not been answered.
    // Port of erts/emulator/beam/erl_bif_info.c (collect_one_origin_monitor and the `m_type` of
    // process_info_aux, ERTS_PI_IX_MONITORS), OTP-29.1.1.
    fn of(mon: crate::proc_create::ProcessMonitorRef<'_>) -> Option<Self> {
        use crate::monitor_link::node_type;
        use arinsal_term::atoms;
        let kind = mon.kind();
        if mon.is_target()
            || mon.spawn_pending()
            || !matches!(
                kind,
                node_type::MONITOR_PROC
                    | node_type::MONITOR_PORT
                    | node_type::MONITOR_DIST_PROC
                    | node_type::MONITOR_DIST_PORT
                    | node_type::MONITOR_TIME_OFFSET
            )
        {
            return None;
        }
        let other = mon.other();
        Some(match mon.port_name() {
            Some(name) => Self {
                // A name that nothing had is shown as one of a process.
                kind: Term::atom(if other.is_port() {
                    atoms::PORT
                } else {
                    atoms::PROCESS
                }),
                entity: Term::atom(name),
                node: Some(if kind == node_type::MONITOR_DIST_PROC {
                    Term::atom(arinsal_term::Atom(mon.dist().nodename()))
                } else {
                    crate::atom_cache::put(crate::node_tables::this_node().0)
                }),
            },
            None => Self {
                kind: Term::atom(match kind {
                    node_type::MONITOR_PORT => atoms::PORT,
                    node_type::MONITOR_TIME_OFFSET => atoms::TIME_OFFSET,
                    _ => atoms::PROCESS,
                }),
                entity: other,
                node: None,
            },
        })
    }

    /// The cons, `{Kind, Object}` and the object.
    fn words(&self) -> usize {
        2 + 3 + self.node.map_or_else(|| nc_heap_size(self.entity), |_| 3)
    }
}

#[inline(never)]
// Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, ERTS_PI_IX_MONITORS), OTP-29.1.1.
pub(super) fn process_info_item_monitors(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: &mut usize,
    _pid: Pid,
    info_reds: &mut i32,
) -> Term {
    let entries = p
        .process()
        .monitors()
        .iter()
        .filter_map(OriginInfo::of)
        .collect::<Vec<_>>();
    *info_reds = info_reds.saturating_add((entries.len() / 4) as i32);
    *reserve += entries.iter().map(OriginInfo::words).sum::<usize>();
    let mut result = Term::NIL;
    for entry in entries {
        let words = entry.words();
        info_unreserve(reserve, words);
        result = info_produce(factory, p, *reserve, words, |block| {
            let object = match entry.node {
                Some(node) => block.tuple2(entry.entity, node),
                None => store_nc(block, entry.entity),
            };
            let pair = block.tuple2(entry.kind, object);
            block.cons(pair, result)
        });
    }
    result
}

#[inline(never)]
pub(super) fn process_info_item_monitored_by(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: &mut usize,
    _pid: Pid,
    info_reds: &mut i32,
) -> Term {
    enum Item {
        Term(Term),
        ExternalPid(Term),
        Magic(arinsal_term::MagicBin),
    }
    let mut items = p
        .process()
        .lt_monitors()
        .iter()
        .filter_map(|monitor| match monitor.kind() {
            crate::monitor_link::node_type::MONITOR_SUSPEND => None,
            crate::monitor_link::node_type::MONITOR_RESOURCE => {
                arinsal_nif::monitored_resource_ref(monitor).map(Item::Magic)
            }
            _ => Some(Item::Term(monitor.other())),
        })
        .collect::<Vec<_>>();
    for monitor in p
        .monitors_mut()
        .iter()
        .filter(|monitor| monitor.is_target())
    {
        match monitor.info().external_origin() {
            Some(origin) => {
                items.push(Item::ExternalPid(origin.watcher()));
            }
            None => {
                if let Some(pid) = Some(monitor.other()) {
                    items.push(Item::Term(pid));
                }
            }
        }
    }
    items.reverse();
    let words_of = |item: &Item| match item {
        Item::Term(_) => 2,
        Item::ExternalPid(_) => 6,
        Item::Magic(_) => 5,
    };
    // `reserve_size += mic.sz` (collect_one_target_monitor sums each cons and entity).
    *reserve += items.iter().map(words_of).sum::<usize>();
    *info_reds = info_reds.saturating_add((items.len() / 4) as i32);

    let mut result = Term::NIL;
    for item in items.into_iter().rev() {
        let words = words_of(&item);
        info_unreserve(reserve, words);
        result = info_produce(factory, p, *reserve, words, |block| {
            let term = match &item {
                Item::Term(term) => *term,
                Item::ExternalPid(pid) => block.copy_struct(*pid, 4),
                Item::Magic(owner) => block.magic_ref(owner.clone()),
            };
            Ok::<_, TermError>(block.cons(term, result))
        })
        .expect("process_info reserves the words it builds");
    }
    result
}

#[inline(never)]
pub(super) fn process_info_item_backtrace(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: usize,
) -> Term {
    // erl_bif_info.c (process_info_aux, ERTS_PI_IX_BACKTRACE): erts_stack_dump into a
    // temporary dsbuf.
    let mut text = Vec::new();
    erts_stack_dump(&mut text, p.process());
    let words = if text.len() <= 64 {
        2 + text.len().div_ceil(8)
    } else {
        8
    };
    info_produce(factory, p, reserve, words, |block| block.binary(&text))
}

#[inline(never)]
pub(super) fn process_info_item_binary(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: usize,
    magic: bool,
) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c (ERTS_PI_IX_BINARY, ERTS_PI_IX_MAGIC_REF),
    // OTP-29.1.1.
    let words = p.heap().process_info_bin_list_words(magic);
    info_produce(factory, p, reserve, words, |block| {
        block.heap_alloc().build_process_info_bin_list(magic)
    })
}

#[inline(never)]
pub(super) fn process_info_item_initial_call(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    p: &mut crate::CP<'_>,
    reserve: usize,
) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c:1649-1654 (`ERTS_PI_IX_INITIAL_CALL`): read
    // `rp->u.initial` as words and preserve the stored terms as-is.
    let initial = src.read(p.process()).initial_mfa();
    let arity = Term::small(initial.arity as i64).expect("a small integer");
    info_produce(factory, p, reserve, 4, |block| {
        block.tuple3(initial.module, initial.function, arity)
    })
}

#[inline(never)]
pub(super) fn process_info_item_current_function(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: &mut usize,
    src: InfoSource<'_>,
) -> Term {
    current_function(factory, p, reserve, src, false)
}

#[inline(never)]
pub(super) fn process_info_item_current_location(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: &mut usize,
    src: InfoSource<'_>,
) -> Term {
    current_function(factory, p, reserve, src, true)
}

/// Port of erts/emulator/beam/erl_bif_info.c:2341 (`current_function`), OTP-29.1.1.
///
/// `full_info` is 0 for `current_function` and 1 for `current_location`. A request answered
/// by the target (`CallerForOther`) carries `ERTS_PI_FLAG_REQUEST_FOR_OTHER`, so it reports
/// `rp->current` / `rp->i` rather than the continuation on the stack.
fn current_function(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: &mut usize,
    src: InfoSource<'_>,
    full_info: bool,
) -> Term {
    let (mut current, i) = {
        let rp = src.read(p.process());
        (
            rp.heap.abi.current,
            crate::beam_ranges::erts_tier2_code_pc(rp.heap.abi.i.addr()),
        )
    };
    let mut write_current = false;
    let mut current_info = std::mem::MaybeUninit::uninit();
    let fi = if current.is_null() {
        let fi = erts_lookup_function_info(&mut current_info, i, full_info);
        current = fi.mfa;
        write_current = true;
        fi
    } else if full_info {
        let fi = erts_lookup_function_info(&mut current_info, i, full_info);
        if fi.present() {
            fi
        } else {
            erts_set_current_function(&mut current_info, current)
        }
    } else {
        erts_set_current_function(&mut current_info, current)
    };
    if matches!(src, InfoSource::Caller) {
        // process_info is a heavy BIF: the continuation on E is the caller, which is what
        // this item has historically returned for a process inspecting itself.
        let return_address = crate::raw::beam_common_ffi::printable_return_address(
            std::ptr::from_ref(&p.heap().abi),
            p.heap().abi.stop,
        );
        let mut caller = std::mem::MaybeUninit::uninit();
        let caller = erts_lookup_function_info(&mut caller, return_address, full_info);
        if caller.present() {
            *fi = *caller;
            current = caller.mfa;
            write_current = true;
        }
    }
    if write_current && !matches!(src, InfoSource::Other(_)) {
        p.heap_mut().abi.current = current;
    }
    if current.is_null() && !fi.present() {
        return Term::atom(arinsal_term::atoms::UNDEFINED);
    }
    if full_info {
        // erl_bif_info.c:2384 / utils.c:3430 (`erts_build_mfa_item`): names come from `fi.mfa`.
        info_produce(factory, p, *reserve, fi.needed, |block| {
            let mut hp = block.heap_alloc().halloc(fi.needed);
            crate::stacktrace::erts_build_mfa_item(
                fi,
                &mut hp,
                Term::atom(arinsal_term::atoms::TRUE),
                Term::NIL,
            )
        })
    } else if !current.is_null() {
        // erl_bif_info.c:2388: TUPLE3 from `rp->current` after the writes above.
        let mfa_ref = crate::natives::raw::code_mfa(current);
        let arity = Term::small(mfa_ref.arity as i64).expect("a small integer");
        info_produce(factory, p, *reserve, 4, |block| {
            block.tuple3(mfa_ref.module, mfa_ref.function, arity)
        })
    } else {
        let mfa = fi.mfa();
        let arity = Term::small(mfa.arity as i64).expect("a small integer");
        info_produce(factory, p, *reserve, 4, |block| {
            block.tuple3(mfa.module, mfa.function, arity)
        })
    }
}

#[inline(never)]
// Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, ERTS_PI_IX_REGISTERED_NAME).
pub(super) fn process_info_item_registered_name(process: &Process) -> Term {
    process.registered_atom().map_or(Term::NIL, Term::atom)
}

#[inline(never)]
// Port of erts/emulator/beam/erl_bif_info.c (process_info_aux, ERTS_PI_IX_LABEL), OTP-29.1.1.
pub(super) fn process_info_item_label(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    flags: i32,
    reserve: usize,
) -> Term {
    let label_key = Term::atom(arinsal_term::atoms::DOLLARPROCESSLABEL);
    let label = p
        .dictionary_mut()
        .as_ref()
        .and_then(|dictionary| dictionary.get(label_key))
        .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED));
    let words = if flags & ERTS_PI_FLAG_REQUEST_FOR_OTHER != 0 && label.is_pointer() {
        arinsal_term::size_object(label)
    } else {
        0
    };
    info_produce(factory, p, reserve, words, |block| {
        if words == 0 {
            label
        } else {
            block.copy_struct(label, words)
        }
    })
}

#[inline(never)]
pub(super) fn process_info_item_priority_messages(process: &Process) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c:2320 (ERTS_PI_IX_PRIORITY_MESSAGES), OTP-29.1.1.
    Term::atom(
        if process.heap.abi.sig_qs.flags & crate::receive::FS_PRIO_MQ != 0 {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        },
    )
}

pub(super) fn current_stacktrace(
    factory: &mut HeapFactory,
    c_p: &mut crate::CP<'_>,
    reserve: &mut usize,
    include_i: bool,
) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c:2397-2404 (current_stacktrace), OTP-29.1.1:
    // erts reads the runtime-wide limit, shared by every scheduler.
    let depth = crate::erl_init::erts_backtrace_depth() as usize;
    crate::stacktrace::build_for_process_info(factory, c_p, depth, include_i, reserve)
}

pub(super) fn suspending_term(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: &mut usize,
) -> Term {
    let rows = crate::suspend::suspending_of(p.process());
    *reserve += rows.len() * 6;
    let mut result = Term::NIL;
    for (target, active, outstanding) in rows {
        let target = target.to_term().unwrap_or(Term::NIL);
        let active = Term::small(active as i64).expect("a small integer");
        let outstanding = Term::small(outstanding as i64).expect("a small integer");
        info_unreserve(reserve, 6);
        result = info_produce(factory, p, *reserve, 6, |block| {
            let tuple = block.tuple3(target, active, outstanding);
            block.cons(tuple, result)
        });
    }
    result
}

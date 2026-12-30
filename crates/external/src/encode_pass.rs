//! The encoding pass of `term_to_binary`: `enc_term_int` walks a term and writes its external
//! format through a byte pointer, yielding when its counts run out and writing the
//! `LOCAL_EXT` header and hash.
//!
//! Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::erl_term::{TagValDef, tag_val_def};
use arinsal_term::raw::{
    Cons, PinnedBitstring, Tuple, WStackDefault, erts_pin_bitstring, float_value, fun_view,
    record_view, term_at_pointer, term_from_bits, with_bignum_digits,
};
use arinsal_term::{FunRef, Term};

use crate::dist;
use crate::enc_integers::{big_to_bytes, enc_small, enc_term_small};
use crate::enc_node_terms::{
    Atoms, enc_atom, enc_external_ref, enc_internal_ref, enc_pid, enc_port,
};
use crate::enc_walk::{
    ENC_BIN_COPY, ENC_HASHMAP_NODE, ENC_LAST_ARRAY_ELEMENT, ENC_MAP_PAIR, ENC_ONE_CONS,
    ENC_PATCH_FUN_SIZE, ENC_START_SORTING_MAP, ENC_TERM, WStack, atom_val, encode_one_cons,
    external_string_prefix, pop_stack_small, push_flatmap_task, push_hashmap_node_tasks,
    push_hashmap_root_tasks, push_sorted_map_tasks, push_term_task, push_tuple_pointer_task,
    signed_val,
};
use crate::encode_error::EncodeError;
use crate::ext_format::{
    DFLAG_DETERMINISTIC, DFLAG_ETS_COMPRESSED, DFLAG_LOCAL_EXT, DFLAG_NEW_FLOATS,
    EMPTY_MAP_INTERNAL_REF, ERL_ONHEAP_BITS_LIMIT, LOCAL_EXT, TERM_TO_BINARY_MEMCPY_FACTOR,
};
use crate::local_hash::{BlockHashWalk, IovBlockHashWalk};
use crate::map_sort::MapSort;
use crate::raw;
use crate::raw::Ep;
use crate::ttb_context::{EncodeCtx, LextState};

/// What `enc_term_int` returns: whether it finished (0) or yielded (-1), `*reds` and `*res`.
// Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
pub(super) struct EncodePass {
    pub(super) done: bool,
    pub(super) reds: i64,
    pub(super) ep: Ep,
}

/// `enc_term_int`: one out-of-line function shared by every encoder (`erts_term_to_binary_int`
/// and `_simple`, `erts_encode_ext`, `erts_encode_ext_ets`, the dist encoder), as the `static`
/// function of `external.c` that beam.smp keeps out of line: its tag dispatch does not move with
/// the code of whichever caller it would otherwise be inlined into.
// Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
#[inline(never)]
pub(super) fn enc_term_int(
    mut ctx: Option<&mut EncodeCtx<'_, '_>>,
    acmp: Option<&dist::ErtsAtomCacheMap>,
    obj: Term,
    mut ep: Ep,
    dflags: u64,
    mut off_heap: Option<&mut usize>,
    mut r: i64,
) -> Result<EncodePass, EncodeError> {
    let table = Atoms { acmp };
    // The stack, the object and `ep` live in locals so that the output writes cannot alias
    // them; erts keeps them in registers (`DECLARE_WSTACK`, `obj`, `ep`).
    let mut default = WStackDefault::new();
    let mut stack = WStack::declare(&mut default);
    let mut term = obj;
    let mut use_iov = false;
    // Where the `LOCAL_EXT` hash goes.
    let mut lext_hash = Ep::from_word(0);
    // `map_array` of a deterministic map sort.
    let mut map_sort = None;
    // `goto continue_make_lext_hash_*`: the walk finished before the hash yielded.
    let mut continue_make_lext_hash = false;
    // Port of erts/emulator/beam/external.c (enc_term_int), OTP-29.1.1.
    'start: {
        if let Some(context) = ctx.as_deref_mut() {
            stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
            use_iov = context.iov.is_some();
            if context.ec.work.is_saved() {
                // Restore saved stacks and byte pointer.
                stack.restore(&mut context.ec.work);
                ep = Ep::from_word(context.ec.ep);
                term = context.ec.obj;
                map_sort = context.ec.map_sort.take();
                lext_hash = Ep::from_word(context.ec.lext_hash);
                break 'start;
            }
            if context.ec.continue_make_lext_hash {
                lext_hash = Ep::from_word(context.ec.lext_hash);
                ep = Ep::from_word(context.ec.ep);
                continue_make_lext_hash = true;
                break 'start;
            }
        }
        // We only pass here once at the start of the encoding...
        if dflags & DFLAG_LOCAL_EXT != 0 {
            ep = ep.put_int8(LOCAL_EXT);
            lext_hash = ep;
            ep = ep.add(4); // 32-bit hash
            if let Some(context) = ctx.as_deref_mut() {
                context.ec.lext_hash = lext_hash.word();
                if let Some(sink) = context.iov.as_mut() {
                    sink.store_in_vec(ep, None);
                    // Current vlen is now where to start calculating the hash.
                    context.ec.lext_vlen = sink.ctx.vlen();
                }
            }
        }
    }
    // `if (ctx && --r <= 0)`: save the stack, the byte pointer and the object, and yield.
    macro_rules! count_or_yield {
        () => {{
            if let Some(context) = ctx.as_deref_mut() {
                r -= 1;
                if r <= 0 {
                    stack.save(&mut context.ec.work);
                    context.ec.ep = ep.word();
                    context.ec.obj = term;
                    context.ec.map_sort = map_sort;
                    return Ok(EncodePass {
                        done: false,
                        reds: 0,
                        ep,
                    });
                }
            }
        }};
    }
    if !continue_make_lext_hash {
        'walk: loop {
            // L_jump_start
            match tag_val_def(term) {
                TagValDef::Nil => ep = ep.put_int8(106),
                TagValDef::Atom => ep = enc_atom(table, atom_val(term), ep, dflags),
                TagValDef::Small => ep = enc_small(signed_val(term), ep),
                TagValDef::Big => {
                    ep = with_bignum_digits(term, |digits, negative| {
                        big_to_bytes(digits, negative, ep)
                    })
                    .ok_or(EncodeError::BadArg)?;
                }
                TagValDef::List => {
                    let Some(cons) = Cons::list_val(term) else {
                        unreachable!("list tag")
                    };
                    let (len, is_string) = external_string_prefix(term, cons);
                    if is_string {
                        ep = ep.put_int8(107).put_int16(len as u16);
                        let mut cursor = term;
                        while let Some(cell) = Cons::list_val(cursor) {
                            ep = ep.put_int8(signed_val(cell.head()) as u8);
                            cursor = cell.tail();
                        }
                        r -= len as i64;
                    } else {
                        r -= (len / 2) as i64;
                        ep = ep.put_int8(108);
                        // Patch list length when we find end of list.
                        stack.push2(ep.word(), 1);
                        ep = ep.add(4);
                        // goto encode_one_cons
                        term = encode_one_cons(&mut stack, cons)?;
                        count_or_yield!();
                        continue;
                    }
                }
                TagValDef::Tuple => {
                    let tuple = Tuple::try_from(term).map_err(|_| EncodeError::BadArg)?;
                    let arity = tuple.arity();
                    ep = if arity <= 0xff {
                        ep.put(&[104, arity as u8])
                    } else {
                        ep.put_int8(105).put_int32(arity as u32)
                    };
                    if let Some(pointer) = tuple.element_pointer(0) {
                        push_tuple_pointer_task(
                            &mut stack,
                            ENC_LAST_ARRAY_ELEMENT + arity as u64 - 1,
                            pointer,
                        );
                    }
                }
                TagValDef::Float => {
                    let f = float_value(term).ok_or(EncodeError::BadArg)?;
                    ep = if dflags & DFLAG_NEW_FLOATS != 0 {
                        ep.put_int8(70).put_int64(f.to_bits())
                    } else {
                        let s = format!("{f:.20e}");
                        let (mantissa, exponent) = s.split_once('e').unwrap();
                        let exp: i32 = exponent.parse().unwrap();
                        let rendered = format!(
                            "{mantissa}e{}{:02}",
                            if exp < 0 { '-' } else { '+' },
                            exp.abs()
                        );
                        // Don't leave garbage after the float.
                        let mut buf = [0; 31];
                        buf[..rendered.len()].copy_from_slice(rendered.as_bytes());
                        ep.put_int8(99).put(&buf)
                    };
                }
                TagValDef::Bitstring => {
                    let pinned = erts_pin_bitstring(term);
                    if let Some(head) = off_heap.as_deref_mut().filter(|_| pinned.is_off_heap()) {
                        ep = raw::put_ets_bitstring(ep, term, pinned, head);
                    } else {
                        let PinnedBitstring {
                            base: src,
                            offset,
                            size,
                            ..
                        } = pinned;
                        let tail_bits = size % 8;
                        let wire_size = size.wrapping_add(7) >> 3;
                        let copy_payload =
                            size <= ERL_ONHEAP_BITS_LIMIT || !offset.is_multiple_of(8) || !use_iov;
                        // Port of erts/emulator/beam/external.c (enc_term_int, BITSTRING_DEF:
                        // `switch (encoding)` then `if (copy_payload) ... else if (use_iov)`),
                        // OTP-29.1.1.
                        if tail_bits == 0 {
                            ep = ep.put_int8(109).put_int32(wire_size as u32);
                        } else {
                            ep = ep
                                .put_int8(77)
                                .put_int32(wire_size as u32)
                                .put_int8(tail_bits as u8);
                            if copy_payload {
                                // The unused bits at the end of the binary are cleared; the used
                                // ones are copied in later.
                                ep.add(wire_size - 1).put_int8(0);
                            } else {
                                // The trailing bits, which the I/O vector cannot address, are
                                // copied here.
                                ep.put_int8(0);
                                ep.copy_binary_to_buffer(
                                    0,
                                    src,
                                    offset + size - tail_bits,
                                    tail_bits,
                                );
                            }
                        }
                        if copy_payload {
                            let data_dst = ep;
                            ep = ep.add(wire_size);
                            if ctx.is_some()
                                && wire_size > r.wrapping_mul(TERM_TO_BINARY_MEMCPY_FACTOR) as usize
                            {
                                // WSTACK_PUSH6(s, data_dst, base, 0, offset, ENC_BIN_COPY, size)
                                stack.push(data_dst.word());
                                stack.push(src);
                                stack.push(0);
                                stack.push(offset as u64);
                                stack.push2(ENC_BIN_COPY, size as u64);
                            } else {
                                data_dst.copy_binary_to_buffer(0, src, offset, size);
                            }
                        } else {
                            // `use_iov`: reference the stored data (`br->val`) directly.
                            let (bin, bin_base) =
                                raw::refc_payload(term).ok_or(EncodeError::BadArg)?;
                            let sink = ctx
                                .as_deref_mut()
                                .and_then(|context| context.iov.as_mut())
                                .ok_or(EncodeError::BadArg)?;
                            sink.store_in_vec(ep, Some((bin, term, bin_base, size / 8)));
                            ep = ep.add(usize::from(tail_bits != 0));
                        }
                    }
                }
                TagValDef::Ref if dflags & DFLAG_ETS_COMPRESSED != 0 && term.is_magic_ref() => {
                    ep = raw::put_ets_magic_ref(
                        ep,
                        term,
                        off_heap.as_deref_mut().expect("ETS chain"),
                    );
                }
                // `if (is_non_value(obj)) goto outer_loop;` of a resumed walk.
                TagValDef::Invalid if term.is_non_value() => {}
                TagValDef::Map => {
                    let checked =
                        arinsal_maps::checked_map(term).map_err(|_| EncodeError::BadArg)?;
                    match checked.kind() {
                        arinsal_maps::CheckedMapKind::Flatmap(_) => {
                            let len = checked.size();
                            debug_assert!(u32::try_from(len).is_ok());
                            let tag = if len == 0 && dflags & DFLAG_ETS_COMPRESSED != 0 {
                                EMPTY_MAP_INTERNAL_REF
                            } else {
                                116
                            };
                            ep = ep.put_int8(tag).put_int32(len as u32);
                            if len > 0 && dflags & DFLAG_DETERMINISTIC != 0 {
                                let pairs = arinsal_maps::term_to_binary_pairs(term)
                                    .map_err(|_| EncodeError::BadArg)?;
                                map_sort = Some(Box::new(MapSort::new(pairs)));
                                stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                            } else if len > 0 {
                                let (kptr, vptr, n) =
                                    raw::flatmap_key_value_ptrs(term).ok_or(EncodeError::BadArg)?;
                                debug_assert_eq!(n, len);
                                // WSTACK_PUSH4(s, kptr, vptr, ENC_MAP_PAIR, size)
                                push_flatmap_task(&mut stack, kptr as u64, vptr as u64, n as u64);
                            }
                        }
                        arinsal_maps::CheckedMapKind::Hashmap(_) => {
                            let children = arinsal_term::MapNodeChildren::new(term)
                                .ok_or(EncodeError::BadArg)?;
                            if children.is_head() {
                                let len = checked.size();
                                ep = ep.put_int8(116);
                                ep = ep.put_int32(
                                    u32::try_from(len).map_err(|_| EncodeError::SystemLimit)?,
                                );
                                if len > 0 && dflags & DFLAG_DETERMINISTIC != 0 {
                                    let pairs = arinsal_maps::term_to_binary_pairs(term)
                                        .map_err(|_| EncodeError::BadArg)?;
                                    map_sort = Some(Box::new(MapSort::new(pairs)));
                                    stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                                } else {
                                    push_hashmap_root_tasks(
                                        &mut stack,
                                        term,
                                        ENC_HASHMAP_NODE,
                                        Some(ENC_TERM),
                                    )?;
                                }
                            } else {
                                push_hashmap_root_tasks(
                                    &mut stack,
                                    term,
                                    ENC_HASHMAP_NODE,
                                    Some(ENC_TERM),
                                )?;
                            }
                        }
                    }
                }
                TagValDef::Pid | TagValDef::ExternalPid => ep = enc_pid(table, term, ep, dflags)?,
                TagValDef::Ref => ep = enc_internal_ref(table, term, ep, dflags),
                TagValDef::Port | TagValDef::ExternalPort => ep = enc_port(table, term, ep, dflags),
                TagValDef::ExternalRef => ep = enc_external_ref(table, term, ep, dflags),
                TagValDef::Fun => match fun_view(&term).ok_or(EncodeError::BadArg)? {
                    FunRef::Export { entry } => {
                        ep = ep.put_int8(113);
                        ep = enc_atom(table, entry.module(), ep, dflags);
                        ep = enc_atom(table, entry.function(), ep, dflags);
                        ep = enc_term_small(i64::from(entry.arity()), ep);
                    }
                    FunRef::Local { entry, free_vars } => {
                        ep = ep.put_int8(112);
                        stack.push2(ENC_PATCH_FUN_SIZE, ep.word());
                        ep = ep.add(4);
                        ep = ep.put_int8(entry.arity);
                        ep = ep.put(&entry.uniq);
                        ep = ep.put_int32(entry.index);
                        ep = ep.put_int32(free_vars.len() as u32);
                        ep = enc_atom(table, entry.module, ep, dflags);
                        ep = enc_term_small(i64::from(entry.old_index), ep);
                        ep = enc_term_small(i64::from(entry.old_uniq), ep);
                        ep = enc_pid(
                            table,
                            arinsal_term::ptab::erts_init_process_id(),
                            ep,
                            dflags,
                        )?;
                        let view = fun_view(&term).ok_or(EncodeError::BadArg)?;
                        for i in (0..view.num_free()).rev() {
                            push_term_task(
                                &mut stack,
                                ENC_TERM,
                                view.free(i).ok_or(EncodeError::BadArg)?,
                            );
                        }
                    }
                },
                TagValDef::Record => {
                    // Port of erts/emulator/beam/external.c:4010-4031, OTP-29.1.1.
                    let record = record_view(&term).ok_or(EncodeError::BadArg)?;
                    ep = ep.put_int8(67);
                    ep = ep.put_int32(record.len() as u32);
                    ep = ep.put_int8(u8::from(record.is_exported()));
                    ep = enc_atom(table, record.module(), ep, dflags);
                    ep = enc_atom(table, record.name(), ep, dflags);
                    for i in 0..record.len() {
                        let sorted = record.sorted_index(i).ok_or(EncodeError::BadArg)?;
                        ep = enc_atom(
                            table,
                            record.key(sorted).ok_or(EncodeError::BadArg)?,
                            ep,
                            dflags,
                        );
                    }
                    for i in (0..record.len()).rev() {
                        let sorted = record.sorted_index(i).ok_or(EncodeError::BadArg)?;
                        push_term_task(
                            &mut stack,
                            ENC_TERM,
                            record.value(sorted).ok_or(EncodeError::BadArg)?,
                        );
                    }
                }
                _ => return Err(EncodeError::BadArg),
            }
            // outer_loop
            loop {
                let Some(object_word) = stack.pop() else {
                    break 'walk;
                };
                let command = stack.pop_word();
                match command {
                    ENC_TERM => term = term_from_bits(object_word),
                    ENC_ONE_CONS => {
                        let Some(cons) = Cons::list_val(term_from_bits(object_word)) else {
                            unreachable!("list tag")
                        };
                        term = encode_one_cons(&mut stack, cons)?;
                    }
                    ENC_PATCH_FUN_SIZE => {
                        let size_p = Ep::from_word(object_word);
                        let fun_sz = match ctx.as_deref().and_then(|context| context.iov.as_ref()) {
                            Some(iov) => iov.fun_size(ep, size_p),
                            None => ep.offset_from(size_p),
                        };
                        size_p.put_int32(
                            u32::try_from(fun_sz).map_err(|_| EncodeError::SystemLimit)?,
                        );
                        continue;
                    }
                    ENC_BIN_COPY => {
                        let size = object_word as usize;
                        let src_offset = pop_stack_small(&mut stack);
                        let dst_offset = pop_stack_small(&mut stack);
                        let src = stack.pop_word();
                        let dst = Ep::from_word(stack.pop_word());
                        let n = r.wrapping_mul(TERM_TO_BINARY_MEMCPY_FACTOR) as usize;
                        if size > n {
                            dst.copy_binary_to_buffer(dst_offset, src, src_offset, n);
                            stack.push(dst.word());
                            stack.push(src);
                            stack.push((dst_offset + n) as u64);
                            stack.push((src_offset + n) as u64);
                            stack.push2(ENC_BIN_COPY, (size - n) as u64);
                            term = Term::NON_VALUE;
                            r = 0; // yield
                        } else {
                            dst.copy_binary_to_buffer(dst_offset, src, src_offset, size);
                            r -= size as i64 / TERM_TO_BINARY_MEMCPY_FACTOR;
                            continue;
                        }
                    }
                    ENC_MAP_PAIR => {
                        let pairs_left = object_word - 1;
                        let vptr = stack.pop_word();
                        let kptr = stack.pop_word();
                        term = term_at_pointer(kptr);
                        let value = term_at_pointer(vptr);
                        if pairs_left > 0 {
                            push_flatmap_task(&mut stack, kptr + 8, vptr + 8, pairs_left);
                        }
                        push_term_task(&mut stack, ENC_TERM, value);
                    }
                    ENC_HASHMAP_NODE => {
                        let node = term_from_bits(object_word);
                        term = push_hashmap_node_tasks(
                            &mut stack,
                            node,
                            Some(ENC_HASHMAP_NODE),
                            Some(ENC_TERM),
                        )?;
                    }
                    ENC_START_SORTING_MAP => {
                        let mut sorting = map_sort.take().ok_or(EncodeError::BadArg)?;
                        r -= sorting.step(r.max(1) as usize) as i64;
                        if sorting.is_done() {
                            push_sorted_map_tasks(&mut stack, (*sorting).finish());
                            continue;
                        }
                        map_sort = Some(sorting);
                        stack.push2(ENC_START_SORTING_MAP, Term::NON_VALUE.word());
                        term = Term::NON_VALUE;
                        r = 0; // yield
                    }
                    ENC_LAST_ARRAY_ELEMENT => term = term_at_pointer(object_word),
                    command => {
                        // ENC_LAST_ARRAY_ELEMENT+1 and upwards
                        debug_assert!(command > ENC_LAST_ARRAY_ELEMENT);
                        term = term_at_pointer(object_word);
                        push_tuple_pointer_task(&mut stack, command - 1, object_word + 8);
                    }
                }
                break;
            }
            count_or_yield!();
        }
    }
    if !continue_make_lext_hash
        && let Some(sink) = ctx.as_deref_mut().and_then(|context| context.iov.as_mut())
    {
        sink.store_in_vec(ep, None);
    }
    if dflags & DFLAG_LOCAL_EXT != 0 {
        let Some(context) = ctx else {
            // Do it all at once...
            raw::put_local_ext_hash(lext_hash, ep);
            return Ok(EncodePass {
                done: true,
                reds: r,
                ep,
            });
        };
        let start = lext_hash.add(4); // 32 bit hash value
        if !continue_make_lext_hash {
            context.ec.lext_state = match context.iov.as_ref() {
                Some(_) => LextState::IovBlock(IovBlockHashWalk::local(context.ec.lext_vlen)),
                None => LextState::Block(BlockHashWalk::local(ep.offset_from(start))),
            };
        }
        // Do 128 bytes per reduction...
        let chunk_len = (r as usize).wrapping_mul(128);
        let (hash, chunk_len) = match &mut context.ec.lext_state {
            LextState::IovBlock(state) => {
                let sink = context.iov.as_ref().ok_or(EncodeError::BadArg)?;
                state.step(|ix| sink.meta.iov_bytes(ix), sink.ctx.vlen(), chunk_len)
            }
            LextState::Block(state) => {
                let (done, chunk_len) = state.step(start.bytes(ep.offset_from(start)), chunk_len);
                (done.then(|| state.hash()).flatten(), chunk_len)
            }
            LextState::Unset => unreachable!("lext_state initialized above"),
        };
        let Some(hash) = hash else {
            // Yield; more work calculating hash...
            context.ec.ep = ep.word();
            context.ec.continue_make_lext_hash = true;
            return Ok(EncodePass {
                done: false,
                reds: 0,
                ep,
            });
        };
        r -= (chunk_len / 128) as i64;
        lext_hash.put_int32(hash);
    }
    Ok(EncodePass {
        done: true,
        reds: r,
        ep,
    })
}

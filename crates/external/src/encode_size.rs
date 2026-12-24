//! The size pass of `term_to_binary`: `encode_size_struct_int` walks a term and counts the bytes
//! of its external format, yielding when its counts run out; the `erts_encode_ext_size*` entries.
//!
//! Port of erts/emulator/beam/external.c (erts_encode_ext_size, erts_encode_ext_size_2,
//! erts_encode_ext_size_ets, encode_size_struct_int), OTP-29.1.1.

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::erl_term::{TagValDef, tag_val_def};
use arinsal_term::raw::{
    Cons, Tuple, WStackDefault, erts_pin_bitstring, fun_view, record_view, term_at_pointer,
    term_from_bits,
};
use arinsal_term::{FunRef, Term};

use crate::dist;
use crate::enc_integers::{bignum_size, small_size};
use crate::enc_node_terms::{
    Atoms, atom_size_in, encode_pid_size, encode_port_size, internal_ref_size,
};
use crate::enc_walk::{
    HASHMAP_NODE_OP, LIST_TAIL_OP, WStack, atom_val, external_string_prefix, is_list_term,
    push_hashmap_node_tasks, push_hashmap_root_tasks, push_size_tuple_array, signed_val,
    term_array_op,
};
use crate::encode_error::EncodeError;
use crate::ext_format::{
    BIN_REF_BYTES, BITSTRING_INTERNAL_REF, DFLAG_ETS_COMPRESSED, DFLAG_LOCAL_EXT, DFLAG_NEW_FLOATS,
    ERL_ONHEAP_BITS_LIMIT, MAGIC_REF_BYTES, MAX_SYSIOVEC_IOVLEN, SUB_BITS_BYTES,
    TERM_TO_BINARY_DFLAGS,
};
use crate::raw;
use crate::ttb_context::TtbSizeContext;

/// Count the unversioned external bytes of a live compressed ETS field.
// Port of erts/emulator/beam/external.c (erts_encode_ext_size_ets), OTP-29.1.1.
pub fn erts_encode_ext_size_ets(term: Term) -> usize {
    let flags = TERM_TO_BINARY_DFLAGS | DFLAG_ETS_COMPRESSED;
    match encode_size_struct_int(None, None, term, flags, 0, 0) {
        Ok(size) => size.result,
        // `ASSERT(res == ERTS_EXT_SZ_OK)`: ETS stores only terms the size pass accepts.
        Err(error) => unreachable!("erts_encode_ext_size_ets: {error:?}"),
    }
}

/// `erts_encode_ext_size_2`: size an external term with a frame-local work stack and no TTB
/// context, plus the version byte.
// Port of erts/emulator/beam/external.c (erts_encode_ext_size_2), OTP-29.1.1.
pub fn erts_encode_ext_size_2(term: Term, dflags: u64) -> Result<usize, EncodeError> {
    let pass = encode_size_struct_int(None, None, term, dflags, 0, 0)?;
    // `ERTS_EXT_SZ_YIELD` needs a context; without one the pass always finishes.
    debug_assert!(pass.done);
    Ok(pass.result + 1 /* VERSION_MAGIC */)
}

/// `erts_encode_ext_size`: `erts_encode_ext_size_2` with the `term_to_binary/1` flags.
// Port of erts/emulator/beam/external.c (erts_encode_ext_size), OTP-29.1.1.
pub fn erts_encode_ext_size(term: Term) -> Result<usize, EncodeError> {
    erts_encode_ext_size_2(term, TERM_TO_BINARY_DFLAGS)
}

/// Pop the next object of the size pass, resolving the operation words.
// Port of the pop section of erts/emulator/beam/external.c (encode_size_struct_int),
// OTP-29.1.1.
#[inline(always)]
fn size_pop(stack: &mut WStack<'_>) -> Result<Option<Term>, EncodeError> {
    if stack.is_empty() {
        return Ok(None);
    }
    let obj = stack.pop_word();
    if obj & 3 != 0 {
        return Ok(Some(term_from_bits(obj)));
    }
    match obj {
        LIST_TAIL_OP => {
            let tail = term_from_bits(stack.pop_word());
            if is_list_term(tail) {
                let (head, rest) = Cons::try_from(tail)
                    .map_err(|_| EncodeError::BadArg)?
                    .pair();
                stack.push2(rest.word(), LIST_TAIL_OP);
                Ok(Some(head))
            } else {
                Ok(Some(tail))
            }
        }
        HASHMAP_NODE_OP => {
            let node = term_from_bits(stack.pop_word());
            Ok(Some(push_hashmap_node_tasks(
                stack,
                node,
                Some(HASHMAP_NODE_OP),
                None,
            )?))
        }
        op if op == term_array_op(1) => Ok(Some(term_at_pointer(stack.pop_word()))),
        op => {
            let remaining = op >> 6;
            let pointer = stack.pop_word();
            stack.push2(pointer + 8, term_array_op(remaining - 1));
            Ok(Some(term_at_pointer(pointer)))
        }
    }
}

/// What `encode_size_struct_int` returns: whether it finished, `*reds` and `*res`.
// Port of erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
pub(super) struct SizePass {
    pub(super) done: bool,
    /// `*reds`.
    pub(super) reds: i64,
    /// `*res`.
    pub(super) result: usize,
}

/// `encode_size_struct_int`: size the term with `r` yield counts, a loop over a frame-local
/// work stack; on running out of counts only the stack, the pending object and the size so far
/// are saved into the context. Returns whether the pass finished.
///
/// One out-of-line function shared by every caller (`erts_encode_ext_size_2`,
/// `erts_encode_ext_size_ets`, the `term_to_binary` and dist size passes), as the `static`
/// function of `external.c` that beam.smp keeps out of line: the walker's code and its tag
/// dispatch do not move with the code of whichever BIF calls it.
// Port of erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
#[inline(never)]
pub(super) fn encode_size_struct_int(
    mut ctx: Option<&mut TtbSizeContext>,
    acmp: Option<&dist::ErtsAtomCacheMap>,
    mut obj: Term,
    dflags: u64,
    reds: i64,
    mut result: usize,
) -> Result<SizePass, EncodeError> {
    let mut default = WStackDefault::new();
    let mut stack = WStack::declare(&mut default);
    let table = Atoms { acmp };
    macro_rules! add {
        ($size:expr) => {{
            result += $size;
        }};
    }
    let mut r = 0;
    // `int vlen = -1; ... vlen = ctx->vlen;`: a local of the walk, written back to the ctx at
    // yield and at the end; `vlen < 0` is a size pass without an I/O vector.
    let mut vlen: isize = -1;
    match ctx.as_deref_mut() {
        None => {
            if dflags & DFLAG_LOCAL_EXT != 0 {
                result += 5;
            }
        }
        Some(context) => {
            // Port of erts/emulator/beam/external.c:5593 (encode_size_struct_int), OTP-29.1.1.
            stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
            r = reds;
            vlen = context.vlen;
            match context.obj.take() {
                None => {
                    context.last_result = result;
                    if dflags & DFLAG_LOCAL_EXT != 0 {
                        result += 5;
                        if vlen >= 0 {
                            vlen += 1;
                        }
                    }
                }
                Some(saved) => {
                    // Restore the saved stack.
                    stack.restore(&mut context.wstack);
                    result = context.result;
                    obj = saved;
                }
            }
        }
    }
    loop {
        if let Some(context) = ctx.as_deref_mut() {
            r -= 1;
            if r <= 0 {
                context.obj = Some(obj);
                context.result = result;
                context.vlen = vlen;
                stack.save(&mut context.wstack);
                return Ok(SizePass {
                    done: false,
                    reds: 0,
                    result,
                });
            }
        }
        match tag_val_def(obj) {
            TagValDef::Nil => result += 1,
            TagValDef::Atom => result += atom_size_in(table, atom_val(obj), dflags)?,
            TagValDef::Small => result += small_size(signed_val(obj)),
            TagValDef::Big => result += bignum_size(obj)?,
            TagValDef::List => {
                let Some(cons) = Cons::list_val(obj) else {
                    unreachable!("list tag")
                };
                let (len, is_string) = external_string_prefix(obj, cons);
                r -= (len / 2) as i64;
                if is_string {
                    result += len + 2 + 1;
                } else {
                    result += 5;
                    let (head, rest) = cons.pair();
                    stack.push2(rest.word(), LIST_TAIL_OP);
                    obj = head;
                    continue;
                }
            }
            TagValDef::Tuple => {
                let tuple = Tuple::try_from(obj).map_err(|_| EncodeError::BadArg)?;
                let arity = tuple.arity();
                result += if arity <= 0xff { 2 } else { 5 };
                if arity > 1 {
                    let pointer = tuple.element_pointer(1).ok_or(EncodeError::BadArg)?;
                    push_size_tuple_array(&mut stack, pointer, arity - 1);
                }
                if let Some(first) = tuple.get(0) {
                    obj = first;
                    continue;
                }
            }
            TagValDef::Float => {
                result += if dflags & DFLAG_NEW_FLOATS == 0 {
                    32
                } else {
                    9
                };
            }
            TagValDef::Bitstring => {
                // Port of erts/emulator/beam/external.c (encode_size_struct_int,
                // BITSTRING_DEF), OTP-29.1.1.
                let pinned = erts_pin_bitstring(obj);
                let size = pinned.size;
                let wire_size = size.wrapping_add(7) >> 3;
                if wire_size >= u32::MAX as usize {
                    return Err(EncodeError::SystemLimit);
                }
                // `copy_payload = size <= ERL_ONHEAP_BITS_LIMIT || BIT_OFFSET(offset) != 0 ||
                // vlen < 0`: only a dist encode (`vlen >= 0`) references a large aligned refc
                // payload in the I/O vector.
                let copy_payload =
                    size <= ERL_ONHEAP_BITS_LIMIT || !pinned.offset.is_multiple_of(8) || vlen < 0;
                // `(dflags & DFLAG_ETS_COMPRESSED) && (br != NULL)`
                if pinned.is_off_heap() && dflags & DFLAG_ETS_COMPRESSED != 0 {
                    result += 1 + BIN_REF_BYTES;
                    if raw::ets_bitstring_internal_tag(obj, pinned) == BITSTRING_INTERNAL_REF {
                        result += SUB_BITS_BYTES;
                    }
                } else {
                    let tail_bits = size % 8;
                    result += if tail_bits == 0 { 1 + 4 } else { 1 + 4 + 1 };
                    if copy_payload {
                        result += wire_size;
                    } else if let Some(context) = ctx.as_deref_mut() {
                        let csz = result - context.last_result;
                        context.last_result = result;
                        // Trailing bits, if any.
                        result += usize::from(tail_bits != 0);
                        let size = size / 8;
                        vlen +=
                            (2 + csz / MAX_SYSIOVEC_IOVLEN + size / MAX_SYSIOVEC_IOVLEN) as isize;
                        context.extra_size += size;
                    }
                }
            }
            TagValDef::Map => {
                let checked = arinsal_maps::checked_map(obj).map_err(|_| EncodeError::BadArg)?;
                match checked.kind() {
                    arinsal_maps::CheckedMapKind::Flatmap(_) => {
                        let size = checked.size();
                        add!(5);
                        if size > 0 {
                            let (kptr, vptr, n) =
                                raw::flatmap_key_value_ptrs(obj).ok_or(EncodeError::BadArg)?;
                            debug_assert_eq!(n, size);
                            // WSTACK_PUSH4(values, TERM_ARRAY_OP(size), keys, TERM_ARRAY_OP(size))
                            stack.push4(
                                vptr as u64,
                                term_array_op(n as u64),
                                kptr as u64,
                                term_array_op(n as u64),
                            );
                        }
                    }
                    arinsal_maps::CheckedMapKind::Hashmap(_) => {
                        let children =
                            arinsal_term::MapNodeChildren::new(obj).ok_or(EncodeError::BadArg)?;
                        if children.is_head() {
                            add!(5);
                        }
                        push_hashmap_root_tasks(&mut stack, obj, HASHMAP_NODE_OP, None)?;
                    }
                }
            }
            TagValDef::Pid | TagValDef::ExternalPid => add!(encode_pid_size(table, obj, dflags)?),
            TagValDef::Ref if dflags & DFLAG_ETS_COMPRESSED != 0 && obj.is_magic_ref() => {
                result += 1 + MAGIC_REF_BYTES;
            }
            TagValDef::Ref => add!(internal_ref_size(table, obj, dflags)?),
            TagValDef::Port | TagValDef::ExternalPort => {
                add!(encode_port_size(table, obj, dflags)?)
            }
            TagValDef::ExternalRef => {
                // Port of erts/emulator/beam/external.c:5654-5661 (EXTERNAL_REF_DEF), OTP-29.1.1.
                let nlen = atom_size_in(table, obj.external_node_name_creation().0, dflags)?;
                let (_, i) = obj.external_ref_numbers_n();
                add!(1 + 2 + nlen + 4 + 4 * i);
            }
            TagValDef::Fun => {
                let fun = fun_view(&obj).ok_or(EncodeError::BadArg)?;
                match &fun {
                    FunRef::Export { entry } => {
                        add!(
                            1 + atom_size_in(table, entry.module(), dflags)?
                                + atom_size_in(table, entry.function(), dflags)?
                                + small_size(i64::from(entry.arity()))
                        );
                        // Port of external.c EXPORT_EXT: the arity is emitted by a nested enc_term.
                        if dflags & DFLAG_LOCAL_EXT != 0
                            && let Some(context) = ctx.as_deref_mut()
                        {
                            context.local_headers += 5;
                        }
                    }
                    FunRef::Local { entry, free_vars } => {
                        add!(
                            1 + 4
                                + 1
                                + 16
                                + 4
                                + 4
                                + atom_size_in(table, entry.module, dflags)?
                                + small_size(i64::from(entry.old_index))
                                + small_size(i64::from(entry.old_uniq))
                        );
                        // Port of external.c FUN_DEF: old_index and old_uniq use nested enc_term.
                        if dflags & DFLAG_LOCAL_EXT != 0
                            && let Some(context) = ctx.as_deref_mut()
                        {
                            context.local_headers += 10;
                        }
                        // Port of external.c FUN_DEF: `erts_init_process_id` is the creator pid.
                        result += encode_pid_size(
                            table,
                            arinsal_term::ptab::erts_init_process_id(),
                            dflags,
                        )?;
                        // `funp->env`.
                        let env = free_vars.as_ptr();
                        let free = free_vars.len();
                        if free > 1 {
                            stack.push2(
                                env.wrapping_add(1) as u64,
                                term_array_op((free - 1) as u64),
                            );
                        }
                        if free != 0 {
                            obj = term_at_pointer(env as u64);
                            continue;
                        }
                    }
                }
            }
            TagValDef::Record => {
                let record = record_view(&obj).ok_or(EncodeError::BadArg)?;
                let mut size = 1
                    + 4
                    + 1
                    + atom_size_in(table, record.module(), dflags)?
                    + atom_size_in(table, record.name(), dflags)?;
                for index in 0..record.len() {
                    let sorted = record.sorted_index(index).ok_or(EncodeError::BadArg)?;
                    size = size
                        .checked_add(atom_size_in(
                            table,
                            record.key(sorted).ok_or(EncodeError::BadArg)?,
                            dflags,
                        )?)
                        .ok_or(EncodeError::SystemLimit)?;
                }
                add!(size);
                // `values = instance->values`.
                let values = raw::record_values(obj);
                let size = record.len();
                if size > 1 {
                    stack.push2(values + 8, term_array_op((size - 1) as u64));
                }
                if size != 0 {
                    obj = term_at_pointer(values);
                    continue;
                }
            }
            _ => return Err(EncodeError::BadArg),
        }
        match size_pop(&mut stack)? {
            Some(next) => obj = next,
            None => break,
        }
    }
    if let Some(context) = ctx {
        r = r.max(0);
        if vlen >= 0 {
            let csz = result - context.last_result;
            if csz != 0 {
                vlen += (csz / MAX_SYSIOVEC_IOVLEN + 1) as isize;
            }
            context.vlen = vlen;
        }
    }
    Ok(SizePass {
        done: true,
        reds: r,
        result,
    })
}

//! The work stack of the size and encode passes: the task words that stand for "the rest of a
//! list", "the next hashmap node", "the next array element", and the pushes and pops of them.
//!
//! Port of erts/emulator/beam/external.c (ENC_* and the WSTACK_PUSH/POP calls of
//! encode_size_struct_int and enc_term_int, encode_one_cons, is_external_string), OTP-29.1.1.

use arinsal_term::raw::{Cons, DEF_WSTACK_SIZE, WordStack};
use arinsal_term::{Atom, Term, TermKind};

use crate::encode_error::EncodeError;
use crate::raw::Ep;

/// One cons of `ENC_ONE_CONS`: returns the head and queues the tail.
// Port of erts/emulator/beam/external.c (encode_one_cons), OTP-29.1.1.
#[inline(always)]
pub(super) fn encode_one_cons(stack: &mut WStack<'_>, cons: Cons<'_>) -> Result<Term, EncodeError> {
    let len_cnt = stack.pop_word();
    let (head, tail) = cons.pair();
    if is_list_term(tail) {
        stack.push3(len_cnt + 1, ENC_ONE_CONS, tail.word());
    } else {
        let list_lenp = Ep::from_word(stack.pop_word());
        list_lenp.put_int32(u32::try_from(len_cnt).map_err(|_| EncodeError::SystemLimit)?);
        push_term_task(stack, ENC_TERM, tail);
    }
    Ok(head)
}

/// Leading byte-valued elements of a list and whether the whole list is a string.
// Port of erts/emulator/beam/external.c (is_external_string), OTP-29.1.1.
pub(super) fn external_string_prefix(mut term: Term, first: Cons<'static>) -> (usize, bool) {
    let mut len = 0usize;
    let mut first = Some(first);
    loop {
        let cell = match first.take() {
            Some(cell) => cell,
            None => match Cons::try_from(term) {
                Ok(cell) => cell,
                Err(_) => return (len, term == Term::NIL),
            },
        };
        // A small integer in 0..=255: the low four tag bits are 1111 and the value is above.
        let head = cell.head().word();
        if head & 15 != 15 || head >> 4 > 255 {
            return (len, false);
        }
        len += 1;
        if len > 0xffff {
            return (len, false);
        }
        term = cell.tail();
    }
}

/// `DECLARE_WSTACK` of the encoder passes (`DEF_WSTACK_SIZE`).
pub(super) type WStack<'a> = WordStack<'a, DEF_WSTACK_SIZE>;

// Port of LIST_TAIL_OP / HASHMAP_NODE_OP / TERM_ARRAY_OP(N) in
// erts/emulator/beam/external.c (encode_size_struct_int), OTP-29.1.1.
pub(super) const LIST_TAIL_OP: u64 = 0;
pub(super) const HASHMAP_NODE_OP: u64 = 1 << 2;
pub(super) const fn term_array_op(n: u64) -> u64 {
    n << 6
}

// Port of ENC_* in erts/emulator/beam/external.c:3200-3209, OTP-29.1.1.
pub(super) const ENC_TERM: u64 = 0;
pub(super) const ENC_ONE_CONS: u64 = 1;
pub(super) const ENC_PATCH_FUN_SIZE: u64 = 2;
pub(super) const ENC_BIN_COPY: u64 = 3;
pub(super) const ENC_MAP_PAIR: u64 = 4;
pub(super) const ENC_HASHMAP_NODE: u64 = 5;
pub(super) const ENC_START_SORTING_MAP: u64 = 7;
pub(super) const ENC_LAST_ARRAY_ELEMENT: u64 = 10;

/// `signed_val(x)` of a small.
#[inline(always)]
pub(super) fn signed_val(term: Term) -> i64 {
    (term.word() as i64) >> 4
}

/// `atom_val(x)`.
#[inline(always)]
pub(super) fn atom_val(term: Term) -> Atom {
    Atom((term.word() >> 6) as u32)
}

#[inline(always)]
pub(super) fn is_list_term(term: Term) -> bool {
    term.word() & 3 == 1
}

// Port of WSTACK_PUSH2(s, ENC_TERM, obj) in erts/emulator/beam/external.c, OTP-29.1.1.
#[inline(always)]
pub(super) fn push_term_task(stack: &mut WStack<'_>, command: u64, term: Term) {
    stack.push2(command, term.word());
}

// Port of WSTACK_PUSH2(s, ENC_LAST_ARRAY_ELEMENT+i-1, ptr), OTP-29.1.1.
#[inline(always)]
pub(super) fn push_tuple_pointer_task(stack: &mut WStack<'_>, command: u64, pointer: u64) {
    stack.push2(command, pointer);
}

// Port of WSTACK_PUSH4(s, kptr, vptr, ENC_MAP_PAIR, size), OTP-29.1.1.
#[inline(always)]
pub(super) fn push_flatmap_task(stack: &mut WStack<'_>, kptr: u64, vptr: u64, remaining: u64) {
    stack.push4(kptr, vptr, ENC_MAP_PAIR, remaining);
}

// Port of the `WSTACK_PUSH` / `WSTACK_PUSH2` calls that push a node, OTP-29.1.1.
#[inline(always)]
fn push_task(stack: &mut WStack<'_>, command: Option<u64>, term: Term) {
    match command {
        // Size-pass HASHMAP_NODE_OP is header-tagged: WSTACK_PUSH2(node, HASHMAP_NODE_OP).
        Some(HASHMAP_NODE_OP) => stack.push2(term.word(), HASHMAP_NODE_OP),
        Some(command) => stack.push2(command, term.word()),
        None => stack.push(term.word()),
    }
}

// Port of the saved integer WSTACK words in erts/emulator/beam/external.c (enc_term_int).
#[inline(always)]
pub(super) fn pop_stack_small(stack: &mut WStack<'_>) -> usize {
    usize::try_from(stack.pop_word()).expect("WSTACK integer fits usize")
}

// Port of WSTACK_PUSH2(s, ptr, TERM_ARRAY_OP(remaining)), OTP-29.1.1.
#[inline(always)]
pub(super) fn push_size_tuple_array(stack: &mut WStack<'_>, pointer: u64, remaining: usize) {
    stack.push2(pointer, term_array_op(remaining as u64));
}

// Port of erts/emulator/beam/external.c:5812-5825 (HASHMAP_NODE_OP), OTP-29.1.1.
#[inline(always)]
pub(super) fn push_hashmap_root_tasks(
    stack: &mut WStack<'_>,
    map: Term,
    node_command: u64,
    term_command: Option<u64>,
) -> Result<(), EncodeError> {
    let children = arinsal_term::MapNodeChildren::new(map).ok_or(EncodeError::BadArg)?;
    for child in children.rev() {
        let command = if matches!(child.classify(), TermKind::List | TermKind::Tuple) {
            Some(node_command)
        } else {
            term_command
        };
        push_task(stack, command, child);
    }
    Ok(())
}

// Port of erts/emulator/beam/external.c:3404-3419 (ENC_HASHMAP_NODE), OTP-29.1.1.
#[inline(always)]
pub(super) fn push_hashmap_node_tasks(
    stack: &mut WStack<'_>,
    node: Term,
    node_command: Option<u64>,
    value_command: Option<u64>,
) -> Result<Term, EncodeError> {
    if node.classify() == TermKind::List {
        let (key, value) = arinsal_term::hashmap_leaf_pair(node).ok_or(EncodeError::BadArg)?;
        push_task(stack, value_command, value);
        return Ok(key);
    }
    let children = arinsal_term::MapNodeChildren::new(node).ok_or(EncodeError::BadArg)?;
    let mut children = children;
    let last = children.next().ok_or(EncodeError::BadArg)?;
    for child in children.rev() {
        push_task(stack, node_command, child);
    }
    let (key, value) = arinsal_term::hashmap_leaf_pair(last).ok_or(EncodeError::BadArg)?;
    push_task(stack, value_command, value);
    Ok(key)
}

#[inline(always)]
pub(super) fn push_sorted_map_tasks(stack: &mut WStack<'_>, pairs: Vec<(Term, Term)>) {
    // Port of erts/emulator/beam/external.c:3491-3510 (ENC_PUSH_SORTED_MAP), OTP-29.1.1.
    for (key, value) in pairs.into_iter().rev() {
        push_term_task(stack, ENC_TERM, value);
        push_term_task(stack, ENC_TERM, key);
    }
}

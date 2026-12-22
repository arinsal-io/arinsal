//! Port of erts/emulator/beam/io.c (driver_deliver_term, b2t_states__), OTP-29.1.1.

use super::*;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free, erts_realloc};
use arinsal_term::raw::estack::ErtsEStack;
use arinsal_term::raw::{hashmap_from_array, validate_and_sort_flatmap, write_heap_bitstring};
use arinsal_term::{Header, RefcBinary, global_empty_tuple};
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};

const HEAP_EXTRA: usize = 200;

/// `b2t_states__`, including the uninitialized default array and the TMP growth block.
// Port of erts/emulator/beam/io.c (init_b2t_states, grow_b2t_states, cleanup_b2t_states).
pub(in crate::port::io) struct B2tStates<'a> {
    def_states: [MaybeUninit<ErtsBinary2TermState<'a>>; ERTS_B2T_STATES_DEF_STATES_SZ],
    state: Option<NonNull<ErtsBinary2TermState<'a>>>,
    len: usize,
    used: usize,
    ix: usize,
}

impl<'a> B2tStates<'a> {
    #[inline(always)]
    pub(in crate::port::io) fn new() -> Self {
        Self {
            def_states: [const { MaybeUninit::uninit() }; ERTS_B2T_STATES_DEF_STATES_SZ],
            state: None,
            len: ERTS_B2T_STATES_DEF_STATES_SZ,
            used: 0,
            ix: 0,
        }
    }

    fn states(&mut self) -> *mut ErtsBinary2TermState<'a> {
        self.state
            .map_or_else(|| self.def_states.as_mut_ptr().cast(), NonNull::as_ptr)
    }

    pub(super) fn push(&mut self, state: ErtsBinary2TermState<'a>) {
        const { assert!(align_of::<ErtsBinary2TermState<'_>>() <= align_of::<u64>()) };
        if self.used == self.len {
            let state_bytes = size_of::<ErtsBinary2TermState<'_>>();
            if let Some(old) = self.state {
                self.len += ERTS_B2T_STATES_DEF_STATES_INC;
                self.state =
                    Some(erts_realloc(ErtsAlcType::TMP, old.cast(), self.len * state_bytes).cast());
            } else {
                self.len = ERTS_B2T_STATES_DEF_STATES_INC;
                let grown = erts_alloc(ErtsAlcType::TMP, self.len * state_bytes)
                    .cast::<ErtsBinary2TermState<'a>>();
                // SAFETY: all default entries are initialized. Move them to the new block;
                // once state is set, only the grown block owns these entries.
                unsafe {
                    ptr::copy_nonoverlapping(
                        self.def_states.as_ptr().cast(),
                        grown.as_ptr(),
                        self.used,
                    )
                };
                self.state = Some(grown);
            }
        }
        // SAFETY: growth left a vacant slot at used in the active array.
        unsafe { self.states().add(self.used).write(state) };
        self.used += 1;
    }

    fn next(&mut self) -> ErtsBinary2TermState<'a> {
        assert!(self.ix < self.used);
        let ix = self.ix;
        self.ix += 1;
        // SAFETY: the check pass wrote this slot and ix advances once per consumed state.
        unsafe { self.states().add(ix).read() }
    }
}

impl Drop for B2tStates<'_> {
    fn drop(&mut self) {
        if self.ix != self.used {
            let unread = self.used - self.ix;
            // SAFETY: exactly ix..used contains the initialized, still-owned decode states.
            unsafe {
                ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
                    self.states().add(self.ix),
                    unread,
                ))
            };
        }
        if let Some(state) = self.state {
            erts_free(ErtsAlcType::TMP, state.cast());
        }
    }
}

/// `ERL_DRV_BINARY`: `size` bytes at `offset` of a live driver binary, which the caller checked.
// Port of erts/emulator/beam/io.c:5970-6004 (driver_deliver_term).
#[inline]
pub(super) fn driver_binary(
    heap: &mut HeapFactory,
    bin: *mut crate::drv::ErlDrvBinary,
    offset: usize,
    size: usize,
    esdp: Option<&crate::ErtsSchedulerData>,
) -> Term {
    io_bytes_in(esdp, size);
    let bytes = crate::drv::binary::bytes_ptr(bin);
    if size <= ERL_ONHEAP_BINARY_LIMIT {
        let hp = heap.alloc_halloc_with_extra(binary_need(size), HEAP_EXTRA);
        // SAFETY: the range is inside this live driver binary; the factory supplied a disjoint
        // heap-bitstring block.
        unsafe { write_heap_bitstring(hp, bytes.wrapping_add(offset), 0, size * 8) }
    } else {
        let hp = heap.alloc_halloc_with_extra(ERL_REFC_BITS_SIZE, HEAP_EXTRA);
        let owner = OwnedBinaryRef::retain(crate::drv::binary::view(bin));
        wrap_refc_bitstring(heap, hp, owner, bytes, offset * 8, size * 8)
    }
}

/// `ERL_DRV_BUF2BINARY`: a copy of the `size` live bytes at `buf`, which the caller checked.
// Port of erts/emulator/beam/io.c:6006-6035 (driver_deliver_term).
#[inline]
pub(super) fn buffer_binary(
    heap: &mut HeapFactory,
    buf: *const u8,
    size: usize,
    esdp: Option<&crate::ErtsSchedulerData>,
) -> Term {
    io_bytes_in(esdp, size);
    if size <= ERL_ONHEAP_BINARY_LIMIT {
        let hp = heap.alloc_halloc_with_extra(binary_need(size), HEAP_EXTRA);
        // SAFETY: nonempty data has a live pointer supplied by the driver; the factory block
        // accommodates the separate heap bitstring.
        return unsafe { write_heap_bitstring(hp, buf, 0, size * 8) };
    }
    let binary = RefcBinary::new_uninit(size);
    let payload = binary.as_ptr();
    let hp = heap.alloc_halloc_with_extra(ERL_REFC_BITS_SIZE, HEAP_EXTRA);
    let term = wrap_refc_bitstring(heap, hp, binary.into_reference(), payload, 0, size * 8);
    // SAFETY: this new Binary has size writable bytes, the supplied driver buffer has size
    // readable bytes, and term has yet to be published.
    unsafe { ptr::copy_nonoverlapping(buf, payload.cast_mut(), size) };
    term
}

// Port of erts/emulator/beam/io.c:5914-6153 (driver_deliver_term).
// The words are the ones `check` accepted.
pub(super) fn build<'a>(
    data: &'a [usize],
    b2t: &mut B2tStates<'a>,
    heap: &mut HeapFactory,
    esdp: Option<&crate::ErtsSchedulerData>,
) -> Option<Term> {
    let mut def_stack = [MaybeUninit::uninit(); DEF_ESTACK_SIZE];
    let mut stack = ErtsEStack::new(&mut def_stack);
    let range = data.as_ptr_range();
    let mut p = range.start;
    while p != range.end {
        // SAFETY: check accepted every opcode and its operand count. The build traverses
        // the same immutable prefix, advancing by the operand count of each opcode.
        let (tag, arg) = unsafe {
            let tag = p.read();
            p = p.add(1);
            (tag, |n| p.add(n).read())
        };
        let (mess, words) = match tag {
            NIL => (Term::NIL, 0),
            ATOM | PORT | PID => {
                // SAFETY: the first pass validated the immediate's complete tag.
                (unsafe { Term::from_raw_bits(arg(0) as u64) }, 1)
            }
            INT | INT64 => {
                let value = if tag == INT {
                    arg(0) as i64
                } else {
                    // SAFETY: the checked operand points to a live Sint64 for this call.
                    unsafe { (arg(0) as *const i64).read() }
                };
                let hp = heap.reserve_heap(BIG_UINT_HEAP_SIZE);
                let term = if let Some(small) = Term::small(value) {
                    small
                } else {
                    heap.set_cursor(hp.wrapping_add(BIG_UINT_HEAP_SIZE));
                    // SAFETY: hp holds the reserved header and single magnitude digit.
                    unsafe { big(hp, value < 0, value.unsigned_abs()) }
                };
                (term, 1)
            }
            UINT | UINT64 => {
                let value = if tag == UINT {
                    arg(0) as u64
                } else {
                    // SAFETY: the checked operand points to a live Uint64 for this call.
                    unsafe { (arg(0) as *const u64).read() }
                };
                let hp = heap.reserve_heap(BIG_UINT_HEAP_SIZE);
                let term = if value <= arinsal_term::MAX_SMALL as u64 {
                    Term::make_small(value as i64)
                } else {
                    heap.set_cursor(hp.wrapping_add(BIG_UINT_HEAP_SIZE));
                    // SAFETY: hp holds the reserved header and single magnitude digit.
                    unsafe { big(hp, false, value) }
                };
                (term, 1)
            }
            BINARY => {
                let (bin, size, offset) = (arg(0) as *mut crate::drv::ErlDrvBinary, arg(1), arg(2));
                let term = driver_binary(heap, bin, offset, size, esdp);
                (term, 3)
            }
            BUF2BINARY => {
                let (buf, size) = (arg(0) as *const u8, arg(1));
                let term = buffer_binary(heap, buf, size, esdp);
                (term, 2)
            }
            STRING | STRING_CONS => {
                let size = arg(1);
                let mut tail = if tag == STRING {
                    io_bytes_in(esdp, size);
                    Term::NIL
                } else {
                    stack.pop()
                };
                let hp = heap.alloc_halloc_with_extra(size * 2, HEAP_EXTRA);
                // SAFETY: the checked spec supplies size bytes and the factory supplies
                // exactly size cons cells, which are filled in reverse byte order.
                unsafe {
                    for i in 0..size {
                        let byte = (arg(0) as *const u8).add(size - 1 - i).read();
                        tail = cons(hp.add(i * 2), Term::make_small(i64::from(byte)), tail);
                    }
                }
                (tail, 2)
            }
            LIST => {
                let cells = arg(0) - 1;
                let mut tail = stack.pop();
                let hp = heap.alloc_halloc_with_extra(cells * 2, HEAP_EXTRA);
                // SAFETY: the check pass validated stack depth and the allocation reserves
                // two words per remaining component.
                unsafe {
                    for i in 0..cells {
                        tail = cons(hp.add(i * 2), stack.pop(), tail);
                    }
                }
                (tail, 1)
            }
            TUPLE => {
                let arity = arg(0);
                if arity == 0 {
                    (global_empty_tuple(), 1)
                } else {
                    let hp = heap.alloc_halloc_with_extra(arity + 1, HEAP_EXTRA);
                    // SAFETY: the factory reserved the arity word and every element, and
                    // check proved that all these elements are on the stack.
                    let tuple = unsafe {
                        hp.write((arity as u64) << 6);
                        for i in (1..=arity).rev() {
                            hp.add(i).write(stack.pop().word());
                        }
                        Term::from_raw_bits(hp.addr() as u64 | 2)
                    };
                    (tuple, 1)
                }
            }
            FLOAT => {
                let hp = heap.alloc_halloc_with_extra(FLOAT_SIZE_OBJECT, HEAP_EXTRA);
                let value = termspec::arg_f64(arg(0))?;
                if !value.is_finite() {
                    return None;
                }
                // SAFETY: these are the two reserved words of the boxed float.
                let float = unsafe {
                    hp.write(0x58);
                    hp.add(1).write(value.to_bits());
                    Term::from_raw_bits(hp.addr() as u64 | 2)
                };
                (float, 1)
            }
            EXT2TERM => (b2t.next().create(heap)?, 2),
            MAP => (build_map(heap, &mut stack, arg(0))?, 1),
            _ => unreachable!("checked driver term tag"),
        };
        p = p.wrapping_add(words);
        stack.push(mess);
    }
    Some(stack.pop())
}

/// `if (esdp) esdp->io.in += size; else erts_atomic64_add_nob(&bytes_in, size)` with the
/// `esdp` driver_deliver_term read on entry.
#[inline(always)]
fn io_bytes_in(esdp: Option<&crate::ErtsSchedulerData>, size: usize) {
    match esdp {
        Some(esdp) => esdp.io.add_in(size as u64),
        None => crate::port::io::erts_io_bytes_in(size),
    }
}

// Port of erts/emulator/beam/erl_term.h (CONS), OTP-29.1.1.
#[inline(always)]
unsafe fn cons(hp: *mut u64, head: Term, tail: Term) -> Term {
    // SAFETY: the caller has reserved two writable words for this cell.
    unsafe {
        hp.write(head.word());
        hp.add(1).write(tail.word());
        Term::from_raw_bits(hp.addr() as u64 | 1)
    }
}

// Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring), OTP-29.1.1.
fn wrap_refc_bitstring(
    heap: &mut (impl HeapAlloc + ?Sized),
    hp: *mut u64,
    owner: OwnedBinaryRef,
    bytes: *const u8,
    offset: usize,
    bits: usize,
) -> Term {
    let overhead = (owner.capacity().expect("live Binary") / 8) as u64;
    // SAFETY: hp is the factory's eight-word reservation, and the BinRef takes over owner.
    let term = unsafe {
        arinsal_term::raw::wrap_refc_bitstring(hp, owner.view(), bytes.addr(), offset, bits)
    };
    heap.link_bin_ref(hp, false, overhead, Some(owner));
    term
}

// Port of erts/emulator/beam/big.c (small_to_big, uint_to_big), OTP-29.1.1.
#[inline(always)]
unsafe fn big(hp: *mut u64, negative: bool, digit: u64) -> Term {
    // SAFETY: the caller produced the two words of the one-digit bignum.
    unsafe {
        hp.write(if negative { 0x4c } else { 0x48 });
        hp.add(1).write(digit);
        Term::from_raw_bits(hp.addr() as u64 | 2)
    }
}

// Port of erts/emulator/beam/io.c:6110-6153 (driver_deliver_term, ERL_DRV_MAP).
fn build_map(
    heap: &mut (impl HeapAlloc + ?Sized),
    stack: &mut ErtsEStack<'_, Term, DEF_ESTACK_SIZE>,
    size: usize,
) -> Option<Term> {
    if size == 0 {
        return Some(arinsal_maps::erts_empty_map());
    }
    if size > MAP_SMALL_MAP_LIMIT {
        let hp = heap.alloc_halloc_with_extra(2 * size, HEAP_EXTRA);
        // SAFETY: the factory reserved size pairs and check proved that all terms are on
        // the stack. The initialized pairs remain on the heap for the resulting HAMT.
        unsafe {
            for i in (0..2 * size).rev() {
                hp.add(i).write(stack.pop().word());
            }
            let leaves = std::slice::from_raw_parts(hp.cast::<[Term; 2]>(), size);
            return hashmap_from_array(leaves, true, heap, &mut || {
                arinsal_term::erts_sched_local_random_no_scheduler(0)
            });
        }
    }
    let key_words = size + 1;
    let hp = heap.alloc_halloc_with_extra(key_words + MAP_HEADER_FLATMAP_SZ + size, HEAP_EXTRA);
    // SAFETY: this block holds the key tuple, flatmap header and values, and the checked
    // depth covers every pop. The map is handed to the sorter once fully initialized.
    let flatmap = unsafe {
        let mp = hp.add(key_words);
        let values = mp.add(MAP_HEADER_FLATMAP_SZ);
        for i in (0..size).rev() {
            values.add(i).write(stack.pop().word());
            hp.add(i + 1).write(stack.pop().word());
        }
        hp.write((size as u64) << 6);
        let keys = Term::from_raw_bits(hp.addr() as u64 | 2);
        mp.write(Header::make_map_header(0, 1, 0).bits());
        mp.add(1).write(size as u64);
        mp.add(2).write(keys.word());
        Term::from_raw_bits(mp.addr() as u64 | 2)
    };
    validate_and_sort_flatmap(flatmap).then_some(flatmap)
}

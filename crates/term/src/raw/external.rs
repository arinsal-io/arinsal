//! External pids, ports and references: node entry, numbers, identities and key comparison.
//!
//! Port of erts/emulator/beam/erl_term.h, erl_node_container_utils.h and erl_monitor_link.c, OTP-29.1.1.

use super::boxed::boxed_header;
use super::boxed::boxed_word;
use super::{load_at, read_tagged};
use crate::{Header, Term};
use std::ptr::NonNull;

/// The node table entry `np` points to: an `ExternalThing`'s `node`, `erts_this_node`, or an
/// entry `erts_node_table` stores.
///
/// Contract: `np` is a live `ErlNode`: either the caller holds a counted reference on it (a
/// `Node`, or a live external thing that names it), or it holds the node table lock under which
/// the entry is linked.
// Port of erts/emulator/beam/erl_node_tables.h (ErlNode *), OTP-29.1.1.
#[inline(always)]
pub(crate) fn node_entry<'a>(
    np: *const crate::node_table::ErlNode,
) -> &'a crate::node_table::ErlNode {
    // SAFETY: the contract above; entries are freed only by `try_delete_node` under the write
    // lock once no reference remains.
    unsafe { &*np }
}

/// `external_thing_ptr(term)->node`: the node table entry of a live external pid, port or
/// reference, which holds a reference on it.
// Port of erts/emulator/beam/erl_term.h (external_thing_ptr, ExternalThing.node), OTP-29.1.1.
#[inline(always)]
pub(crate) fn external_thing_node<'a>(term: Term) -> &'a crate::node_table::ErlNode {
    let field = term.0.wrapping_add(size_of::<u64>() as u64 - 2)
        as *const *const crate::node_table::ErlNode;
    // SAFETY: the caller holds a live external thing, whose word after the header is `node`.
    let node = unsafe { field.read() };
    // The thing's reference keeps the entry live (`node_entry`'s contract).
    node_entry(node)
}

/// The header, `ExternalThing.node` and first data word of an external pid or port.
fn external_thing_identity<'a>(
    term: Term,
) -> Option<(u64, &'a crate::node_table::ErlNode, [u64; 1])> {
    let header = term.header()?;
    if !matches!(header & 63, crate::EXTERNAL_PID | crate::EXTERNAL_PORT) {
        return None;
    }
    Some((
        header,
        external_thing_node(term),
        [external_thing_data(term)],
    ))
}

/// Packed first data word of a live external pid, port, or reference.
// Port of erts/emulator/beam/erl_node_container_utils.h (external_*_data), OTP-29.1.1.
#[inline(always)]
pub(crate) fn external_thing_data(term: Term) -> u64 {
    read_tagged(term.0, 3 * size_of::<u64>() as i64 - 2)
}

// Port of erts/emulator/beam/erl_term.h (ExternalThing.data.ui32), OTP-29.1.1.
#[inline(always)]
fn external_thing_data32(term: Term) -> *const u32 {
    term.0.wrapping_add(3 * size_of::<u64>() as u64 - 2) as *const u32
}

/// PID number stored in the `ExternalThing` data union before the serial.
// Port of erts/emulator/beam/erl_term.h (external_pid_number), OTP-29.1.1.
#[inline(always)]
pub(crate) fn external_pid_number(term: Term) -> u32 {
    // SAFETY: the caller holds a live external PID, whose payload starts with num.
    unsafe { *external_thing_data32(term) }
}

/// First number of a live external reference.
// Port of erts/emulator/beam/erl_node_container_utils.h (external_ref_numbers), OTP-29.1.1.
#[inline(always)]
pub(crate) fn external_ref_number(term: Term) -> u32 {
    // SAFETY: the caller holds a live external reference, with at least its first number.
    unsafe { *external_thing_data32(term).wrapping_add(1) }
}

/// First number of a live internal reference.
// Port of erts/emulator/beam/erl_node_container_utils.h (internal_ref_numbers), OTP-29.1.1.
#[inline(always)]
pub(crate) fn internal_ref_number(term: Term, header: u64) -> u32 {
    term.internal_ref_numbers_from_header(header)[0]
}

/// `external_dist_entry(term)`: the `DistEntry *` of a boxed external PID, port or reference.
// Port of erts/emulator/beam/erl_term.h (external_dist_entry), OTP-29.1.1.
pub fn external_dist_entry(term: Term) -> Option<NonNull<crate::DistEntryHead>> {
    let header = term.header()? & 63;
    if !matches!(
        header,
        crate::EXTERNAL_PID | crate::EXTERNAL_PORT | crate::EXTERNAL_REF
    ) {
        return None;
    }
    Some(external_thing_node(term).dist_entry())
}

/// The node name of a local or external PID (`pid_node_name`).
// Port of erts/emulator/beam/erl_node_container_utils.h (pid_node_name), OTP-29.1.1.
pub fn pid_node_name(term: Term) -> Option<crate::Atom> {
    if term.is_pid() {
        return Some(crate::node_table::this_node().0);
    }
    let (header, node, _) = external_thing_identity(term)?;
    (header & 63 == crate::EXTERNAL_PID).then(|| node.sysname())
}

/// An external PID copied into the inline heap of a link or distribution signal: an
/// `ExternalThing` whose `node` holds its own reference.
// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_external_create, STORE_NC)
// and erl_proc_sig_queue.c (make_sig_dist_unlink_op); erl_term.h (ExternalThing), OTP-29.1.1.
#[repr(C)]
#[derive(Debug, Eq, PartialEq)]
pub struct InlineExternalPid {
    header: u64,
    /// `node`: dropping it is `erts_deref_node_entry`.
    node: crate::Node,
    next: u64,
    data: u64,
}

impl InlineExternalPid {
    /// The external node's name, used for receive tracing of distributed signals.
    pub fn node_name(&self) -> crate::Atom {
        self.node.sysname()
    }

    /// Copy the external PID and take its heap's reference to the node.
    pub fn copy_from(pid: Term) -> Self {
        let (header, node, [data]) = external_thing_identity(pid).expect("external PID");
        assert_eq!(header & 63, crate::EXTERNAL_PID);
        Self {
            header,
            // `erts_ref_node_entry(etp->node, 2, ..)` of copy_struct_x.
            node: crate::Node::ref_raw(node),
            next: 0,
            data,
        }
    }

    /// Borrow the boxed term for as long as the inline heap stays at this address.
    pub fn term(&self) -> Term {
        Term::from_ptr(std::ptr::from_ref(self).cast::<u64>().cast_mut(), 2)
    }
}

impl Clone for InlineExternalPid {
    fn clone(&self) -> Self {
        Self::copy_from(self.term())
    }
}

/// Compare the boxed keys of two links, external pids or ports, as `ml_cmp_keys`: by the type,
/// then the node, then the bytes of the data.
// Port of erts/emulator/beam/erl_monitor_link.c (ml_cmp_keys), OTP-29.1.1.
pub(crate) fn compare_external_link_keys(left: Term, right: Term) -> std::cmp::Ordering {
    /// `_TAG_HEADER_MASK`
    const TAG_HEADER_MASK: u64 = 0x3f;
    let (left_header, left_node, [left_data]) =
        external_thing_identity(left).expect("external link key");
    let (right_header, right_node, [right_data]) =
        external_thing_identity(right).expect("external link key");
    let (left_tag, right_tag) = (
        left_header & TAG_HEADER_MASK,
        right_header & TAG_HEADER_MASK,
    );
    if left_tag != right_tag {
        return left_tag.cmp(&right_tag);
    }
    if std::ptr::eq(left_node, right_node) {
        return left_data.to_ne_bytes().cmp(&right_data.to_ne_bytes());
    }
    left_node
        .sysname()
        .0
        .cmp(&right_node.sysname().0)
        .then_with(|| left_node.creation().cmp(&right_node.creation()))
}

/// Compare reference keys by their stored numbers and, for external refs, the node.
///
/// # Safety
///
/// Both terms must be live ordinary, PID, or external reference terms.
// Port of erts/emulator/beam/erl_monitor_link.c (ml_cmp_keys), OTP-29.1.1.
#[inline]
pub(crate) unsafe fn compare_monitor_ref_keys(left: Term, right: Term) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let (left_term, right_term) = (left, right);
    // SAFETY: the caller holds a live boxed reference as the left key.
    let left = unsafe { left.raw_ptr() };
    // SAFETY: the caller holds a live boxed reference as the right key.
    let right = unsafe { right.raw_ptr() };
    let left_header = load_at(left);
    let right_header = load_at(right);
    let left_external = left_header & 63 == crate::EXTERNAL_REF;
    let right_external = right_header & 63 == crate::EXTERNAL_REF;
    match (left_external, right_external) {
        (false, false) => {
            let left = left.cast::<u32>().wrapping_add(3).cast::<[u8; 12]>();
            let right = right.cast::<u32>().wrapping_add(3).cast::<[u8; 12]>();
            // SAFETY: the left internal reference holds three numbers after the marker.
            let left = unsafe { &*left };
            // SAFETY: the right internal reference holds three numbers after the marker.
            let right = unsafe { &*right };
            left.cmp(right)
        }
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (true, true) => {
            std::hint::cold_path();
            let left_node = external_thing_node(left_term);
            let right_node = external_thing_node(right_term);
            if !std::ptr::eq(left_node, right_node) {
                let (left, right) = (left_node, right_node);
                return left
                    .sysname()
                    .0
                    .cmp(&right.sysname().0)
                    .then_with(|| left.creation().cmp(&right.creation()));
            }
            let data = |ptr: *const u64, header| {
                let words = Header::from_bits(header).arityval() - 2;
                let bytes = ptr.wrapping_add(3).cast::<u8>();
                // SAFETY: the header gives the initialized payload extent of this live ref.
                unsafe { std::slice::from_raw_parts(bytes, words * size_of::<u64>()) }
            };
            data(left, left_header).cmp(data(right, right_header))
        }
    }
}

/// The node pointer and normalized reference numbers of an external reference.
pub(crate) fn external_ref_identity(term: Term) -> Option<(usize, [u32; 5], usize)> {
    let header = term.header()?;
    if header & 63 != crate::EXTERNAL_REF {
        return None;
    }
    let (node, numbers) = external_ref_numbers(&term);
    let mut ids = [0; 5];
    ids[..numbers.len()].copy_from_slice(numbers);
    Some((node, ids, numbers.len()))
}

/// The node and the numbers of a reference of another node.
// Port of erts/emulator/beam/erl_node_container_utils.h (external_thing_ref_numbers,
// external_thing_ref_no_numbers), OTP-29.1.1.
#[inline(always)]
pub(crate) fn external_ref_numbers(term: &Term) -> (usize, &[u32]) {
    debug_assert!(boxed_header(*term).is_some_and(|header| header & 63 == crate::EXTERNAL_REF));
    let data = external_thing_data32(*term);
    // SAFETY: the live ExternalThing starts its reference payload with a Uint32 count.
    let len = unsafe { *data } as usize;
    // SAFETY: the count delimits the initialized numbers after it in this live reference.
    let numbers = unsafe { std::slice::from_raw_parts(data.wrapping_add(1), len) };
    (usize::try_from(boxed_word(*term, 1)).unwrap(), numbers)
}

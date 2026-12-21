//! Port of erts/emulator/beam/erl_term.h and erl_bif_unique.h for term identities.
use crate::raw::{boxed_word, external_thing_data, external_thing_node};
use crate::{Atom, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, REF, Term, atoms};

/// The two `Uint32` fields a heap word holds, `[low, high]`: the `ui32` view erts reads of
/// `ErtsORefThing.num`, `ErtsPRefThing.num` and `ExternalThing.data` (the
/// `ERTS_ENDIANNESS <= 0` layout the ref and external-thing writers store as word values).
// Port of erts/emulator/beam/erl_term.h (ErtsORefThing, ErtsPRefThing, ExternalThing.data),
// OTP-29.1.1.
#[inline(always)]
fn ui32_pair(word: u64) -> [u32; 2] {
    let [a, b, c, d, e, f, g, h] = word.to_le_bytes();
    [
        u32::from_le_bytes([a, b, c, d]),
        u32::from_le_bytes([e, f, g, h]),
    ]
}

/// Reference classification used by erts_get_pid_of_ref.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RefKind {
    /// The term is not a reference.
    NotRef,
    /// The reference carries no local creator PID.
    NonPidRef,
    /// The encoded local creator PID.
    PidRef(u64),
}

/// Process identifier, port, or ordinary reference decoded from a tagged term.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Identity {
    /// Process index and generation on a node.
    Pid {
        node: Atom,
        creation: u32,
        index: u32,
        serial: u32,
    },
    /// Port number on a node.
    Port { node: Atom, creation: u32, id: u64 },
    /// Ordinary reference numbers on a node.
    Ref {
        node: Atom,
        creation: u32,
        ids: smallvec::SmallVec<[u32; 5]>,
    },
}
impl Term {
    /// Decode a local creator PID from its serialized PID-reference words.
    ///
    /// Port of erts/emulator/beam/erl_bif_unique.h (`erts_get_pid_of_ref`), OTP-29.1.1.
    pub fn local_pid_ref_data_from_words(pid_low: u32, pid_high: u32) -> Option<u64> {
        Term(u64::from(pid_low) | (u64::from(pid_high) << 32)).as_pid_data()
    }

    /// `pid_ref_thing_get_pid(internal_ref_val(ref))`: the creator pid stored in this local
    /// PID reference, if it is one.
    // Port of erts/emulator/beam/erl_bif_unique.h (erts_get_pid_of_ref), OTP-29.1.1.
    #[inline]
    pub fn local_pid_ref_pid(self) -> Option<Term> {
        match self.ref_kind() {
            RefKind::PidRef(word) => {
                debug_assert!(Term(word).is_pid(), "pid reference without a pid");
                Some(Term(word))
            }
            _ => None,
        }
    }

    /// Classify a reference and read its creator PID word if present.
    // Port of erts/emulator/beam/erl_bif_unique.h (erts_get_pid_of_ref), OTP-29.1.1.
    pub fn ref_kind(self) -> RefKind {
        match self.header() {
            Some(crate::PID_REF_THING_HEADER) => RefKind::PidRef(boxed_word(self, 3)),
            Some(header) if matches!(header & 63, REF | EXTERNAL_REF) => RefKind::NonPidRef,
            _ => RefKind::NotRef,
        }
    }

    /// Numbers of a local ordinary reference without allocating, as `identity` reads them.
    pub fn local_ref_numbers(self) -> Option<[u32; 3]> {
        let header = self.header()?;
        if header & 63 != REF {
            return None;
        }
        let one = boxed_word(self, 1);
        if crate::is_magic_ref_thing_with_hdr(header, one) {
            return None;
        }
        let [_marker, num0] = ui32_pair(one);
        let [num1, num2] = ui32_pair(boxed_word(self, 2));
        Some([num0, num1, num2])
    }

    /// Ref numbers of an internal reference, ordinary or magic, read in place.
    // Port of erts/emulator/beam/erl_term.h (internal_ref_numbers), OTP-29.1.1.
    #[inline]
    pub(crate) fn internal_ref_numbers(self) -> [u32; 3] {
        self.internal_ref_numbers_from_header(self.header().unwrap())
    }

    // Port of erts/emulator/beam/erl_term.h (internal_ref_numbers), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn internal_ref_numbers_from_header(self, header: u64) -> [u32; 3] {
        let one = boxed_word(self, 1);
        if crate::is_magic_ref_thing_with_hdr(header, one) {
            return crate::raw::magic_bin::thing_block(one).ref_numbers();
        }
        let [_marker, num0] = ui32_pair(one);
        let [num1, num2] = ui32_pair(boxed_word(self, 2));
        [num0, num1, num2]
    }

    /// `internal_ref_numbers(x)` with `internal_ref_no_numbers(x)` of an internal reference,
    /// read in place: a pid reference continues its three numbers with the two `Uint32`
    /// halves of its creator pid (`ERTS_PID_REF_NUMBERS`).
    // Port of erts/emulator/beam/erl_term.h (internal_ref_no_numbers, internal_ref_numbers),
    // OTP-29.1.1.
    #[inline]
    pub fn internal_ref_numbers_n(self) -> ([u32; 5], usize) {
        let header = self.header().unwrap();
        let [num0, num1, num2] = self.internal_ref_numbers_from_header(header);
        if header == crate::PID_REF_THING_HEADER {
            let [num3, num4] = ui32_pair(boxed_word(self, 3));
            ([num0, num1, num2, num3, num4], 5)
        } else {
            ([num0, num1, num2, 0, 0], 3)
        }
    }

    /// `external_node(x)->sysname` and `->creation` of an external pid, port or reference
    /// (`external_pid_node_name`, `external_port_creation`, ...), read in place.
    // Port of erts/emulator/beam/erl_term.h and erl_node_tables.h (external_node_name,
    // external_pid_creation, external_port_creation, external_ref_creation), OTP-29.1.1.
    #[inline]
    pub fn external_node_name_creation(self) -> (Atom, u32) {
        let node = external_thing_node(self);
        (node.sysname(), node.creation())
    }

    /// `external_pid_number(x)`, `external_pid_serial(x)`: `data.pid.num`, `data.pid.ser`.
    // Port of erts/emulator/beam/erl_term.h (external_pid_number, external_pid_serial),
    // OTP-29.1.1.
    #[inline]
    pub fn external_pid_number_serial(self) -> (u32, u32) {
        let [number, serial] = ui32_pair(external_thing_data(self));
        (number, serial)
    }

    /// `external_port_number(x)`: `data.port.id`.
    // Port of erts/emulator/beam/erl_term.h (external_port_number), OTP-29.1.1.
    #[inline]
    pub fn external_port_number(self) -> u64 {
        external_thing_data(self)
    }

    /// `external_ref_numbers(x)` with `external_ref_no_numbers(x)`: `data.ui32[0]` numbers
    /// follow it in `data.ui32[1 ..]`.
    // Port of erts/emulator/beam/erl_term.h (external_ref_no_numbers, external_ref_numbers),
    // OTP-29.1.1.
    #[inline]
    pub fn external_ref_numbers_n(self) -> ([u32; 5], usize) {
        let [count, num0] = ui32_pair(external_thing_data(self));
        let count = count as usize;
        debug_assert!(count <= 5);
        let mut numbers = [num0, 0, 0, 0, 0];
        for index in 2..=count {
            numbers[index - 1] = ui32_pair(boxed_word(self, 3 + index / 2))[index % 2];
        }
        (numbers, count)
    }

    /// Read an identity as owned numeric fields.
    // Port of erts/emulator/beam/external.c (`enc_term`, `REF_DEF`), OTP-29.1.1: a local PID
    // reference contributes its three ref numbers and the two words of its creator PID.
    pub fn identity(self) -> Option<Identity> {
        if let Some((index, serial)) = self.as_pid() {
            return Some(Identity::Pid {
                node: atoms::NONAME,
                creation: 0,
                index,
                serial,
            });
        }
        if let Some(id) = self.as_port() {
            return Some(Identity::Port {
                node: atoms::NONAME,
                creation: 0,
                id,
            });
        }
        let header = self.header()?;
        match header & 63 {
            REF => {
                let mut ids = self
                    .local_ref_numbers()
                    .or_else(|| self.magic_ref_numbers())?
                    .into_iter()
                    .collect::<smallvec::SmallVec<[u32; 5]>>();
                if let RefKind::PidRef(pid_word) = self.ref_kind() {
                    // `num[3]`, `num[4]` of the ErtsPRefThing.
                    ids.extend(ui32_pair(pid_word));
                }
                Some(Identity::Ref {
                    node: atoms::NONAME,
                    creation: 0,
                    ids,
                })
            }
            EXTERNAL_PID | EXTERNAL_PORT | EXTERNAL_REF => {
                let node = external_thing_node(self);
                match header & 63 {
                    EXTERNAL_PID => {
                        // `data.pid.num`, `data.pid.ser`.
                        let [index, serial] = ui32_pair(external_thing_data(self));
                        Some(Identity::Pid {
                            node: node.sysname(),
                            creation: node.creation(),
                            index,
                            serial,
                        })
                    }
                    EXTERNAL_PORT => {
                        let id = external_thing_data(self);
                        Some(Identity::Port {
                            node: node.sysname(),
                            creation: node.creation(),
                            id,
                        })
                    }
                    _ => {
                        // `external_ref_no_numbers` is `data.ui32[0]` and the numbers follow
                        // it (`external_ref_numbers`): `data.ui32[1 ..= count]`.
                        let [count, _] = ui32_pair(external_thing_data(self));
                        let ids = (1..=count as usize)
                            .map(|index| ui32_pair(boxed_word(self, 3 + index / 2))[index % 2])
                            .collect();
                        Some(Identity::Ref {
                            node: node.sysname(),
                            creation: node.creation(),
                            ids,
                        })
                    }
                }
            }
            _ => None,
        }
    }
}

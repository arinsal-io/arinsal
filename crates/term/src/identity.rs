//! Port of erts/emulator/beam/erl_term.h and erl_bif_unique.h for term identities.
use crate::raw::{boxed_word, external_thing_data, node_entry};
use crate::{Atom, EXTERNAL_PID, EXTERNAL_PORT, EXTERNAL_REF, REF, Term, atoms};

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

    /// Creator PID data stored in this local PID reference, if it is one.
    pub fn local_pid_ref_pid_data(self) -> Option<u64> {
        match self.ref_kind() {
            RefKind::PidRef(word) => Term(word).as_pid_data(),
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
        let two = boxed_word(self, 2);
        Some([(one >> 32) as u32, two as u32, (two >> 32) as u32])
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
        let two = boxed_word(self, 2);
        [(one >> 32) as u32, two as u32, (two >> 32) as u32]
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
                    ids.push(pid_word as u32);
                    ids.push((pid_word >> 32) as u32);
                }
                Some(Identity::Ref {
                    node: atoms::NONAME,
                    creation: 0,
                    ids,
                })
            }
            EXTERNAL_PID | EXTERNAL_PORT | EXTERNAL_REF => {
                let node = node_entry(boxed_word(self, 1) as usize);
                match header & 63 {
                    EXTERNAL_PID => {
                        let data = external_thing_data(self);
                        Some(Identity::Pid {
                            node: node.sysname(),
                            creation: node.creation(),
                            index: data as u32,
                            serial: (data >> 32) as u32,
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
                        // OTP packs the ETF arity before the 32-bit ids in the data words.
                        // SAFETY: the live reference header bounds its count and packed ids.
                        let count = external_thing_data(self) as u32 as usize;
                        let ids = (1..=count)
                            .map(|index| {
                                let word = boxed_word(self, 3 + index / 2);
                                if index % 2 == 0 {
                                    word as u32
                                } else {
                                    (word >> 32) as u32
                                }
                            })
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

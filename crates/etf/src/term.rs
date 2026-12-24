//! The owned term value: [`OwnedTerm`], its magic reference owner, `~w`-style printing and
//! the iterative drop that keeps deep terms off the stack.

use crate::bigint::BigInt;

/// The owner of a magic reference inside an [`OwnedTerm`]: an opaque counted owner (the
/// magic binary) plus the reference identity.
#[derive(Clone)]
pub struct MagicHandle {
    pub(super) id: u64,
    owner: std::sync::Arc<dyn std::any::Any + Send + Sync>,
}

impl MagicHandle {
    /// A handle carrying `owner`, which the term crate interprets.
    pub fn new(id: u64, owner: std::sync::Arc<dyn std::any::Any + Send + Sync>) -> Self {
        Self { id, owner }
    }
    /// The reference identity (low and high 32 bits are the first two reference numbers).
    pub fn id(&self) -> u64 {
        self.id
    }
    /// The opaque owner.
    pub fn owner(&self) -> &(dyn std::any::Any + Send + Sync) {
        &*self.owner
    }
    /// The plain reference with the same numbers, which is what a magic reference encodes as.
    pub fn as_plain_ref(&self) -> OwnedTerm {
        OwnedTerm::Ref {
            node: "nonode@nohost".into(),
            creation: 0,
            ids: vec![self.id as u32, (self.id >> 32) as u32, u32::MAX],
        }
    }
}

impl std::fmt::Debug for MagicHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MagicHandle({})", self.id)
    }
}

impl PartialEq for MagicHandle {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

/// A decoded Erlang term independent of the VM heap.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum OwnedTerm {
    /// Any integer in the `i64` range, regardless of source tag.
    Int(i64),
    /// An integer outside the `i64` range.
    BigInt(BigInt),
    /// A finite Erlang float. Compare its bits when negative zero matters.
    Float(f64),
    /// Atom text in UTF-8, including atoms encoded in Latin-1.
    Atom(String),
    /// The empty list.
    Nil,
    /// A list, with `Nil` as the tail for a proper list. `STRING_EXT` becomes this form.
    List {
        /// Consecutive list heads.
        elems: Vec<OwnedTerm>,
        /// The final tail, possibly improper.
        tail: Box<OwnedTerm>,
    },
    /// Tuple elements.
    Tuple(Vec<OwnedTerm>),
    /// Entries in ETF order. Small-map atom keys can follow atom-table index order.
    Map(Vec<(OwnedTerm, OwnedTerm)>),
    /// Whole byte binary.
    Binary(Vec<u8>),
    /// Partial-byte binary, with 1..=7 used high bits in the last byte.
    BitString { bytes: Vec<u8>, bits: u8 },
    /// PID identity.
    Pid {
        node: String,
        id: u32,
        serial: u32,
        creation: u32,
    },
    /// Port identity.
    Port {
        node: String,
        id: u64,
        creation: u32,
    },
    /// Reference identity.
    Ref {
        node: String,
        creation: u32,
        ids: Vec<u32>,
    },
    /// An internal magic reference. Besides the reference numbers it carries the owner,
    /// the way an `ErtsMRefThing` carries its `mb` pointer, so copies keep the resource.
    /// Encoding gives a plain reference with the same numbers, as in erts.
    MagicRef(MagicHandle),
    /// External fun, `fun M:F/A`.
    Export {
        module: String,
        function: String,
        arity: u32,
    },
    /// Local fun (`NEW_FUN_EXT`). The embedded creator PID is retained for ETF fidelity.
    Fun {
        arity: u8,
        uniq: [u8; 16],
        index: u32,
        module: String,
        old_index: u32,
        old_uniq: u32,
        pid: Box<OwnedTerm>,
        free_vars: Vec<OwnedTerm>,
    },
    /// OTP 29 native record (`RECORD_EXT`), introduced after the original contract.
    Record {
        /// Whether the definition is exported.
        exported: bool,
        /// Defining module.
        module: String,
        /// Record name.
        name: String,
        /// Fields in definition order, each with its value.
        fields: Vec<(String, OwnedTerm)>,
    },
    /// An opaque extension, currently used for `LOCAL_EXT` (tag and raw payload).
    Other { tag: u8, raw: Vec<u8> },
}

impl OwnedTerm {
    /// Construct an integer in the smallest owned ETF representation.
    pub fn integer(value: BigInt) -> Self {
        match value.to_i64() {
            Some(value) => Self::Int(value),
            None => Self::BigInt(value),
        }
    }

    /// Construct an atom.
    pub fn atom(value: impl Into<String>) -> Self {
        Self::Atom(value.into())
    }
    /// Construct a proper list.
    pub fn list(elems: Vec<Self>) -> Self {
        if elems.is_empty() {
            Self::Nil
        } else {
            Self::List {
                elems,
                tail: Box::new(Self::Nil),
            }
        }
    }
    /// Construct a tuple.
    pub fn tuple(elems: Vec<Self>) -> Self {
        Self::Tuple(elems)
    }
    /// Construct a list of Unicode code points.
    pub fn charlist(value: &str) -> Self {
        Self::list(value.chars().map(|c| Self::Int(c as i64)).collect())
    }
}

impl std::fmt::Display for OwnedTerm {
    /// Formats common terms in `~w` style. Atom quoting, fun identities, and
    /// bit syntax are approximations because `OwnedTerm` has no atom table or
    /// live process identity; this formatter is intended for diagnostics.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Write;
        match self {
            Self::Int(n) => write!(f, "{n}"),
            Self::BigInt(n) => write!(f, "{n}"),
            Self::Float(n) => write!(f, "{n:?}"),
            Self::Atom(a) => {
                let bare = !a.is_empty()
                    && a.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                    && a.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '@');
                if bare {
                    f.write_str(a)
                } else {
                    f.write_char('\'')?;
                    for c in a.chars() {
                        if c == '\'' || c == '\\' {
                            f.write_char('\\')?;
                        }
                        f.write_char(c)?;
                    }
                    f.write_char('\'')
                }
            }
            Self::Nil => f.write_str("[]"),
            Self::List { elems, tail } => {
                f.write_char('[')?;
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        f.write_char(',')?;
                    }
                    write!(f, "{e}")?;
                }
                if !matches!(**tail, Self::Nil) {
                    write!(f, "|{tail}")?;
                }
                f.write_char(']')
            }
            Self::Tuple(v) => {
                f.write_char('{')?;
                for (i, e) in v.iter().enumerate() {
                    if i > 0 {
                        f.write_char(',')?;
                    }
                    write!(f, "{e}")?;
                }
                f.write_char('}')
            }
            Self::Map(v) => {
                f.write_str("#{")?;
                for (i, (k, val)) in v.iter().enumerate() {
                    if i > 0 {
                        f.write_char(',')?;
                    }
                    write!(f, "{k} => {val}")?;
                }
                f.write_char('}')
            }
            Self::Binary(v) => {
                f.write_str("<<")?;
                for (i, b) in v.iter().enumerate() {
                    if i > 0 {
                        f.write_char(',')?;
                    }
                    write!(f, "{b}")?;
                }
                f.write_str(">>")
            }
            Self::BitString { bytes, bits } => {
                f.write_str("<<")?;
                for (i, b) in bytes.iter().enumerate() {
                    if i > 0 {
                        f.write_char(',')?;
                    }
                    if i + 1 == bytes.len() {
                        write!(f, "{}:{bits}", b >> (8 - bits))?;
                    } else {
                        write!(f, "{b}")?;
                    }
                }
                f.write_str(">>")
            }
            Self::Pid {
                node, id, serial, ..
            } => write!(f, "<{}.{id}.{serial}>", node),
            Self::Port { node, id, .. } => write!(f, "#Port<{}.{id}>", node),
            Self::Ref { node, ids, .. } => write!(f, "#Ref<{}.{ids:?}>", node),
            Self::MagicRef(handle) => write!(f, "#Ref<nonode@nohost.{}>", handle.id),
            Self::Export {
                module,
                function,
                arity,
            } => write!(f, "fun {module}:{function}/{arity}"),
            Self::Fun { module, index, .. } => write!(f, "#Fun<{module}.{index}>"),
            Self::Record {
                module,
                name,
                fields,
                ..
            } => write!(f, "#record<{module}:{name}/{}>", fields.len()),
            Self::Other { tag, raw } => write!(f, "#etf<{tag}:{} bytes>", raw.len()),
        }
    }
}

impl OwnedTerm {
    fn detach_children(&mut self, pending: &mut Vec<OwnedTerm>) {
        match self {
            Self::List { elems, tail } => {
                pending.extend(std::mem::take(elems));
                if !matches!(**tail, Self::Nil) {
                    pending.push(*std::mem::replace(tail, Box::new(Self::Nil)));
                }
            }
            Self::Tuple(v) => pending.extend(std::mem::take(v)),
            Self::Map(v) => {
                for (key, value) in std::mem::take(v) {
                    pending.push(key);
                    pending.push(value);
                }
            }
            Self::Fun { pid, free_vars, .. } => {
                pending.extend(std::mem::take(free_vars));
                pending.push(*std::mem::replace(pid, Box::new(Self::Nil)));
            }
            Self::Record { fields, .. } => {
                for (_, value) in std::mem::take(fields) {
                    pending.push(value);
                }
            }
            _ => {}
        }
    }
}

impl Drop for OwnedTerm {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        self.detach_children(&mut pending);
        while let Some(mut term) = pending.pop() {
            term.detach_children(&mut pending);
        }
    }
}

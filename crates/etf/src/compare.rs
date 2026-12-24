//! Erlang term order over [`OwnedTerm`](crate::OwnedTerm), as used for deterministic map keys.

use std::cmp::Ordering;

use crate::term::OwnedTerm;

pub(super) fn flatmap_key_cmp(a: &OwnedTerm, b: &OwnedTerm) -> Ordering {
    // Port of erts/emulator/beam/erl_utils.h:269
    // (erts_cmp_flatmap_keys), OTP-29.1.1. Atom-table order is retained
    // from the vector because atom indexes are unavailable here.
    match (a, b) {
        (OwnedTerm::Atom(_), OwnedTerm::Atom(_)) => Ordering::Equal,
        _ => erl_cmp(a, b),
    }
}

fn rank(t: &OwnedTerm) -> u8 {
    match t {
        OwnedTerm::Int(_) | OwnedTerm::BigInt(_) | OwnedTerm::Float(_) => 0,
        OwnedTerm::Atom(_) => 1,
        OwnedTerm::Ref { .. } | OwnedTerm::MagicRef(_) => 2,
        OwnedTerm::Fun { .. } | OwnedTerm::Export { .. } => 3,
        OwnedTerm::Port { .. } => 4,
        OwnedTerm::Pid { .. } => 5,
        OwnedTerm::Tuple(_) => 6,
        OwnedTerm::Record { .. } => 7,
        OwnedTerm::Map(_) => 8,
        OwnedTerm::Nil => 9,
        OwnedTerm::List { .. } => 10,
        OwnedTerm::Binary(_) | OwnedTerm::BitString { .. } => 11,
        OwnedTerm::Other { .. } => 12,
    }
}
fn num_cmp(a: &OwnedTerm, b: &OwnedTerm) -> Ordering {
    match (a, b) {
        (OwnedTerm::Float(x), OwnedTerm::Float(y)) => x.total_cmp(y),
        (OwnedTerm::Float(_), _) => Ordering::Greater,
        (_, OwnedTerm::Float(_)) => Ordering::Less,
        (OwnedTerm::Int(x), OwnedTerm::Int(y)) => x.cmp(y),
        (OwnedTerm::Int(x), OwnedTerm::BigInt(y)) => y.cmp_i64(*x).reverse(),
        (OwnedTerm::BigInt(x), OwnedTerm::Int(y)) => x.cmp_i64(*y),
        (OwnedTerm::BigInt(x), OwnedTerm::BigInt(y)) => x.cmp(y),
        _ => unreachable!(),
    }
}
fn cmp_slices(a: &[OwnedTerm], b: &[OwnedTerm]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        let c = erl_cmp(x, y);
        if c != Ordering::Equal {
            return c;
        }
    }
    a.len().cmp(&b.len())
}
fn bit_data(t: &OwnedTerm) -> (&[u8], usize) {
    match t {
        OwnedTerm::Binary(b) => (b, b.len() * 8),
        OwnedTerm::BitString { bytes, bits } => (bytes, (bytes.len() - 1) * 8 + *bits as usize),
        _ => unreachable!(),
    }
}

/// Compare terms in Erlang's exact term order, as used for deterministic map keys.
///
/// A map used as a key may differ from erts when its atom keys were ordered by
/// the runtime atom table rather than their names; that table is not present in
/// [`OwnedTerm`]. Other supported variants follow OTP's type and value order.
pub fn erl_cmp(a: &OwnedTerm, b: &OwnedTerm) -> Ordering {
    let ranks = rank(a).cmp(&rank(b));
    if ranks != Ordering::Equal {
        return ranks;
    }
    match (a, b) {
        (OwnedTerm::MagicRef(handle), _) => erl_cmp(&handle.as_plain_ref(), b),
        (_, OwnedTerm::MagicRef(handle)) => erl_cmp(a, &handle.as_plain_ref()),
        (OwnedTerm::Int(_) | OwnedTerm::BigInt(_) | OwnedTerm::Float(_), _) => num_cmp(a, b),
        (OwnedTerm::Atom(x), OwnedTerm::Atom(y)) => x.cmp(y),
        (
            OwnedTerm::Ref {
                node: an,
                creation: ac,
                ids: ai,
            },
            OwnedTerm::Ref {
                node: bn,
                creation: bc,
                ids: bi,
            },
        ) => {
            let a_len = ai
                .iter()
                .rposition(|n| *n != 0)
                .map_or(ai.len().min(1), |i| i + 1);
            let b_len = bi
                .iter()
                .rposition(|n| *n != 0)
                .map_or(bi.len().min(1), |i| i + 1);
            an.cmp(bn)
                .then(ac.cmp(bc))
                .then_with(|| ai[..a_len].iter().rev().cmp(bi[..b_len].iter().rev()))
        }
        (
            OwnedTerm::Export {
                module: am,
                function: af,
                arity: aa,
            },
            OwnedTerm::Export {
                module: bm,
                function: bf,
                arity: ba,
            },
        ) => am.cmp(bm).then(af.cmp(bf)).then(aa.cmp(ba)),
        (OwnedTerm::Export { .. }, OwnedTerm::Fun { .. }) => Ordering::Greater,
        (OwnedTerm::Fun { .. }, OwnedTerm::Export { .. }) => Ordering::Less,
        (
            OwnedTerm::Fun {
                module: am,
                index: ai,
                old_uniq: au,
                free_vars: af,
                ..
            },
            OwnedTerm::Fun {
                module: bm,
                index: bi,
                old_uniq: bu,
                free_vars: bf,
                ..
            },
        ) => am
            .cmp(bm)
            .then(ai.cmp(bi))
            .then(au.cmp(bu))
            .then(af.len().cmp(&bf.len()))
            .then_with(|| cmp_slices(af, bf)),
        (
            OwnedTerm::Port {
                node: an,
                id: ai,
                creation: ac,
            },
            OwnedTerm::Port {
                node: bn,
                id: bi,
                creation: bc,
            },
        ) => an.cmp(bn).then(ac.cmp(bc)).then(ai.cmp(bi)),
        (
            OwnedTerm::Pid {
                node: an,
                id: ai,
                serial: aser,
                creation: ac,
            },
            OwnedTerm::Pid {
                node: bn,
                id: bi,
                serial: bser,
                creation: bc,
            },
        ) => aser
            .cmp(bser)
            .then(ai.cmp(bi))
            .then(an.cmp(bn))
            .then(ac.cmp(bc)),
        (OwnedTerm::Tuple(x), OwnedTerm::Tuple(y)) => {
            x.len().cmp(&y.len()).then_with(|| cmp_slices(x, y))
        }
        (OwnedTerm::Map(x), OwnedTerm::Map(y)) => {
            let size = x.len().cmp(&y.len());
            if size != Ordering::Equal {
                return size;
            }
            let mut ax: Vec<_> = x.iter().collect();
            let mut by: Vec<_> = y.iter().collect();
            if x.len() <= 32 {
                ax.sort_by(|l, r| flatmap_key_cmp(&l.0, &r.0));
                by.sort_by(|l, r| flatmap_key_cmp(&l.0, &r.0));
            } else {
                ax.sort_by(|l, r| erl_cmp(&l.0, &r.0));
                by.sort_by(|l, r| erl_cmp(&l.0, &r.0));
            }
            for ((ak, _), (bk, _)) in ax.iter().zip(by.iter()) {
                let c = erl_cmp(ak, bk);
                if c != Ordering::Equal {
                    return c;
                }
            }
            for ((_, av), (_, bv)) in ax.iter().zip(by.iter()) {
                let c = erl_cmp(av, bv);
                if c != Ordering::Equal {
                    return c;
                }
            }
            Ordering::Equal
        }
        (OwnedTerm::Nil, OwnedTerm::Nil) => Ordering::Equal,
        (
            OwnedTerm::List {
                elems: ae,
                tail: at,
            },
            OwnedTerm::List {
                elems: be,
                tail: bt,
            },
        ) => {
            for (x, y) in ae.iter().zip(be) {
                let c = erl_cmp(x, y);
                if c != Ordering::Equal {
                    return c;
                }
            }
            if ae.len() == be.len() {
                erl_cmp(at, bt)
            } else if ae.len() < be.len() {
                erl_cmp(
                    at,
                    &OwnedTerm::List {
                        elems: be[ae.len()..].to_vec(),
                        tail: bt.clone(),
                    },
                )
            } else {
                erl_cmp(
                    &OwnedTerm::List {
                        elems: ae[be.len()..].to_vec(),
                        tail: at.clone(),
                    },
                    bt,
                )
            }
        }
        (OwnedTerm::Binary(_) | OwnedTerm::BitString { .. }, _) => {
            let (ab, al) = bit_data(a);
            let (bb, bl) = bit_data(b);
            let common = al.min(bl);
            for i in 0..common {
                let abit = (ab[i / 8] >> (7 - i % 8)) & 1;
                let bbit = (bb[i / 8] >> (7 - i % 8)) & 1;
                let c = abit.cmp(&bbit);
                if c != Ordering::Equal {
                    return c;
                }
            }
            al.cmp(&bl)
        }
        (
            OwnedTerm::Record {
                module: am,
                name: an,
                fields: af,
                exported: ae,
            },
            OwnedTerm::Record {
                module: bm,
                name: bn,
                fields: bf,
                exported: be,
            },
        ) => {
            let header = am
                .cmp(bm)
                .then(an.cmp(bn))
                .then(ae.cmp(be))
                .then(af.len().cmp(&bf.len()));
            if header != Ordering::Equal {
                return header;
            }
            for ((ak, _), (bk, _)) in af.iter().zip(bf) {
                let c = ak.cmp(bk);
                if c != Ordering::Equal {
                    return c;
                }
            }
            for ((_, av), (_, bv)) in af.iter().zip(bf) {
                let c = erl_cmp(av, bv);
                if c != Ordering::Equal {
                    return c;
                }
            }
            Ordering::Equal
        }
        (OwnedTerm::Other { tag: at, raw: ar }, OwnedTerm::Other { tag: bt, raw: br }) => {
            at.cmp(bt).then(ar.cmp(br))
        }
        _ => Ordering::Equal,
    }
}

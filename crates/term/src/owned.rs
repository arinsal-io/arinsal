//! Test support: converts between live terms and heap-independent `OwnedTerm` values, so tests
//! can compare with the reference `erl`. Not part of the runtime build.
use crate::{
    FLOAT, FunEntry, FunRef, HeapAlloc, Identity, MagicBin, Node, Term, TermBuilder, TermError,
    TermKind, global_atoms,
};
use arinsal_etf::{BigInt, OwnedTerm};

/// An [`arinsal_etf::MagicHandle`] that keeps `owner` alive.
fn magic_handle(owner: MagicBin) -> arinsal_etf::MagicHandle {
    arinsal_etf::MagicHandle::new(owner.id(), std::sync::Arc::new(owner))
}

/// The magic binary an [`arinsal_etf::MagicHandle`] names.
fn magic_handle_owner(handle: &arinsal_etf::MagicHandle) -> Option<MagicBin> {
    handle.owner().downcast_ref::<MagicBin>().cloned()
}

/// Build a runtime term from an owned ETF value, using an explicit work stack.
pub fn from_owned<H: HeapAlloc>(input: &OwnedTerm, heap: &mut H) -> Result<Term, TermError> {
    enum Task<'a> {
        Visit(&'a OwnedTerm),
        Tuple(usize),
        List(usize),
        Map(usize),
        Fun(&'a OwnedTerm),
        Record(&'a OwnedTerm),
    }
    let mut tasks = vec![Task::Visit(input)];
    let mut values = Vec::new();
    let mut builder = TermBuilder::new(heap);
    while let Some(task) = tasks.pop() {
        match task {
            Task::Visit(value) => match value {
                OwnedTerm::Int(n) => values.push(builder.int_from_i64(*n)),
                OwnedTerm::BigInt(n) => {
                    values.push(builder.int_from_digits(n.digits(), n.is_negative())?)
                }
                OwnedTerm::Float(n) => values.push(builder.float(*n)),
                OwnedTerm::Atom(name) => values.push(Term::atom(
                    global_atoms()
                        .intern(name)
                        .map_err(|_| TermError::SystemLimit)?,
                )),
                OwnedTerm::Nil => values.push(Term::NIL),
                OwnedTerm::Binary(bytes) => values.push(builder.binary(bytes)),
                OwnedTerm::BitString { bytes, bits } => {
                    if !(1..=7).contains(bits) || bytes.is_empty() {
                        return Err(TermError::BadArg);
                    }
                    values.push(builder.bitstring(bytes, (bytes.len() - 1) * 8 + *bits as usize));
                }
                OwnedTerm::Tuple(items) => {
                    if items.len() > crate::MAX_ARITYVAL {
                        return Err(TermError::SystemLimit);
                    }
                    tasks.push(Task::Tuple(items.len()));
                    for item in items.iter().rev() {
                        tasks.push(Task::Visit(item));
                    }
                }
                OwnedTerm::List { elems, tail } => {
                    // Heads before the tail: erts creates atoms in ETF stream order.
                    tasks.push(Task::List(elems.len()));
                    tasks.push(Task::Visit(tail));
                    for item in elems.iter().rev() {
                        tasks.push(Task::Visit(item));
                    }
                }
                OwnedTerm::Map(pairs) => {
                    tasks.push(Task::Map(pairs.len()));
                    for (key, val) in pairs.iter().rev() {
                        tasks.push(Task::Visit(val));
                        tasks.push(Task::Visit(key));
                    }
                }
                OwnedTerm::MagicRef(handle) => {
                    let owner = magic_handle_owner(handle).ok_or(TermError::BadArg)?;
                    values.push(builder.magic_ref(owner));
                }
                OwnedTerm::Pid {
                    node,
                    id,
                    serial,
                    creation,
                } if node == "nonode@nohost" && *creation == 0 => {
                    values.push(Term::pid(*id, *serial).ok_or(TermError::BadArg)?);
                }
                OwnedTerm::Port { node, id, creation }
                    if node == "nonode@nohost" && *creation == 0 =>
                {
                    values.push(Term::port(*id).ok_or(TermError::BadArg)?);
                }
                OwnedTerm::Ref {
                    node,
                    creation,
                    ids,
                } if ids.len() <= 5
                    && ((*node == "nonode@nohost" && *creation == 0)
                        || (crate::node_table::this_node().1 == *creation
                            && global_atoms()
                                .text(crate::node_table::this_node().0)
                                .is_some_and(|local| local == node))) =>
                {
                    // Port of erts/emulator/beam/external.c (dec_term, NEWER_REFERENCE_EXT),
                    // OTP-29.1.1: numbers of a saved magic reference give that reference.
                    let mut local_ids = [0; 3];
                    let id_count = ids.len().min(3);
                    local_ids[..id_count].copy_from_slice(&ids[..id_count]);
                    let saved = (local_ids[1] & (1 << 17) != 0)
                        .then(|| MagicBin::lookup_saved_numbers(local_ids))
                        .flatten();
                    values.push(match saved {
                        Some(owner) => builder.magic_ref(owner),
                        None if ids.len() == 5 && ids[1] & (1 << 16) != 0 => {
                            Term::local_pid_ref_data_from_words(ids[3], ids[4])
                                .ok_or(TermError::BadArg)?;
                            builder.local_pid_ref_from_words(local_ids, ids[3], ids[4])
                        }
                        None => builder.local_ref(local_ids),
                    });
                }
                OwnedTerm::Pid {
                    node,
                    id,
                    serial,
                    creation,
                } => {
                    let name = global_atoms()
                        .intern(node)
                        .map_err(|_| TermError::SystemLimit)?;
                    values.push(builder.external_pid(Node::new(name, *creation), *id, *serial));
                }
                OwnedTerm::Port { node, id, creation } => {
                    let name = global_atoms()
                        .intern(node)
                        .map_err(|_| TermError::SystemLimit)?;
                    values.push(builder.external_port(Node::new(name, *creation), *id));
                }
                OwnedTerm::Ref {
                    node,
                    ids,
                    creation,
                } => {
                    if !(1..=5).contains(&ids.len()) {
                        return Err(TermError::BadArg);
                    }
                    let name = global_atoms()
                        .intern(node)
                        .map_err(|_| TermError::SystemLimit)?;
                    values.push(builder.external_ref(Node::new(name, *creation), ids));
                }
                OwnedTerm::Export {
                    module,
                    function,
                    arity,
                } => {
                    let module = global_atoms()
                        .intern(module)
                        .map_err(|_| TermError::SystemLimit)?;
                    let function = global_atoms()
                        .intern(function)
                        .map_err(|_| TermError::SystemLimit)?;
                    values.push(crate::fun::export_lambda(module, function, *arity));
                }
                OwnedTerm::Fun { free_vars, .. } => {
                    tasks.push(Task::Fun(value));
                    for free in free_vars.iter().rev() {
                        tasks.push(Task::Visit(free));
                    }
                }
                OwnedTerm::Record { fields, .. } => {
                    // Port of erts/emulator/beam/external.c:5257, OTP-29.1.1.
                    tasks.push(Task::Record(value));
                    for (_, field_value) in fields.iter().rev() {
                        tasks.push(Task::Visit(field_value));
                    }
                }
                _ => return Err(TermError::BadArg),
            },
            Task::Fun(OwnedTerm::Fun {
                arity,
                uniq,
                index,
                module,
                old_index,
                old_uniq,
                free_vars,
                ..
            }) => {
                let start = values.len() - free_vars.len();
                if free_vars.len() > u8::MAX as usize {
                    return Err(TermError::SystemLimit);
                }
                let module = global_atoms()
                    .intern(module)
                    .map_err(|_| TermError::SystemLimit)?;
                let entry = FunEntry {
                    dispatch_target: Default::default(),
                    pend_purge_address: Default::default(),
                    module,
                    arity: *arity,
                    uniq: *uniq,
                    index: *index,
                    old_index: *old_index,
                    old_uniq: *old_uniq,
                };
                // Port of erts/emulator/beam/external.c:5162-5168, OTP-29.1.1: the creator pid
                // of the NEW_FUN_EXT is discarded.
                let fun = builder.local_fun(&entry, &values[start..]);
                values.truncate(start);
                values.push(fun);
            }
            Task::Fun(_) => return Err(TermError::BadArg),
            Task::Record(OwnedTerm::Record {
                exported,
                module,
                name,
                fields,
            }) => {
                let start = values.len() - fields.len();
                let module = global_atoms()
                    .intern(module)
                    .map_err(|_| TermError::SystemLimit)?;
                let name = global_atoms()
                    .intern(name)
                    .map_err(|_| TermError::SystemLimit)?;
                let mut record_fields = Vec::with_capacity(fields.len());
                for ((field_name, _), field_value) in
                    fields.iter().zip(values[start..].iter().copied())
                {
                    let field = global_atoms()
                        .intern(field_name)
                        .map_err(|_| TermError::SystemLimit)?;
                    record_fields.push((field, field_value));
                }
                let record = builder.native_record(module, name, *exported, &record_fields)?;
                values.truncate(start);
                values.push(record);
            }
            Task::Record(_) => return Err(TermError::BadArg),
            Task::Tuple(n) => {
                let start = values.len() - n;
                let term = builder.tuple(&values[start..]);
                values.truncate(start);
                values.push(term);
            }
            Task::List(n) => {
                let start = values.len() - n - 1;
                let mut tail = values[values.len() - 1];
                for i in (start..values.len() - 1).rev() {
                    tail = builder.cons(values[i], tail);
                }
                values.truncate(start);
                values.push(tail);
            }
            Task::Map(n) => {
                let start = values.len() - 2 * n;
                let pairs = values[start..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|x| (x[0], x[1]))
                    .collect::<Vec<_>>();
                let map = builder.flatmap_from_pairs(&pairs)?;
                values.truncate(start);
                values.push(map);
            }
        }
    }
    values.pop().ok_or(TermError::BadArg)
}

/// Convert a runtime term to its heap-independent form, iteratively.
pub fn to_owned(root: Term) -> Result<OwnedTerm, TermError> {
    enum Task {
        Visit(Term),
        Tuple(usize),
        List(usize),
        Map(usize),
        Fun(FunEntry, usize),
        Record {
            module: String,
            name: String,
            exported: bool,
            fields: Vec<String>,
        },
    }
    let mut tasks = vec![Task::Visit(root)];
    let mut values: Vec<OwnedTerm> = Vec::new();
    while let Some(task) = tasks.pop() {
        match task {
            Task::Visit(term) => match term.classify() {
                TermKind::Number => {
                    if let Some(n) = term.as_small() {
                        values.push(OwnedTerm::Int(n));
                        continue;
                    }
                    if term.header().is_some_and(|header| header & 63 == FLOAT) {
                        values.push(OwnedTerm::Float(crate::raw::float_value(term).unwrap()));
                    } else if term.bignum_digit_count().is_some() {
                        let number = crate::raw::with_bignum_digits(term, |digits, negative| {
                            BigInt::from_digits(digits.to_vec(), negative)
                        })
                        .ok_or(TermError::BadArg)?;
                        values.push(OwnedTerm::integer(number));
                    }
                }
                TermKind::Atom => values.push(OwnedTerm::Atom(
                    global_atoms()
                        .text(term.as_atom().unwrap())
                        .ok_or(TermError::BadArg)?
                        .to_string(),
                )),
                TermKind::Nil => values.push(OwnedTerm::Nil),
                TermKind::Pid | TermKind::Port | TermKind::Ref => {
                    match term.identity().ok_or(TermError::BadArg)? {
                        Identity::Pid {
                            node,
                            creation,
                            index,
                            serial,
                        } => values.push(OwnedTerm::Pid {
                            node: global_atoms()
                                .text(node)
                                .ok_or(TermError::BadArg)?
                                .to_string(),
                            id: index,
                            serial,
                            creation,
                        }),
                        Identity::Port { node, creation, id } => values.push(OwnedTerm::Port {
                            node: global_atoms()
                                .text(node)
                                .ok_or(TermError::BadArg)?
                                .to_string(),
                            id,
                            creation,
                        }),
                        Identity::Ref { .. } if term.is_magic_ref() => {
                            let owner = term.magic_owner().ok_or(TermError::BadArg)?;
                            values.push(OwnedTerm::MagicRef(magic_handle(owner)));
                        }
                        Identity::Ref {
                            node: ref_node,
                            creation: ref_creation,
                            ids,
                        } => {
                            let (node, creation) =
                                if matches!(term.ref_kind(), crate::RefKind::PidRef(_)) {
                                    crate::node_table::this_node()
                                } else {
                                    (ref_node, ref_creation)
                                };
                            values.push(OwnedTerm::Ref {
                                node: global_atoms()
                                    .text(node)
                                    .ok_or(TermError::BadArg)?
                                    .to_string(),
                                creation,
                                ids: ids.to_vec(),
                            });
                        }
                    }
                }
                TermKind::Bitstring => {
                    let view = crate::raw::BinRef::try_from(term).expect("bitstring");
                    let mut bytes = vec![0_u8; view.bit_len().div_ceil(8)];
                    if let Some(aligned) = view.bytes() {
                        bytes.copy_from_slice(aligned);
                    } else {
                        let window = view.window();
                        for i in 0..view.bit_len() {
                            let bit = (window[(view.start_bit() + i) / 8]
                                >> (7 - (view.start_bit() + i) % 8))
                                & 1;
                            bytes[i / 8] |= bit << (7 - i % 8);
                        }
                    }
                    // Port of erts/emulator/beam/external.c (enc_term, TAIL_BITS for
                    // BIT_BINARY_EXT), OTP-29.1.1.
                    let bits = u8::try_from(view.bit_len() % 8).unwrap();
                    if bits == 0 {
                        values.push(OwnedTerm::Binary(bytes));
                    } else {
                        values.push(OwnedTerm::BitString { bytes, bits });
                    }
                }
                TermKind::Fun => {
                    match crate::raw::fun_view(&term).unwrap() {
                        FunRef::Export { entry } => values.push(OwnedTerm::Export {
                            module: global_atoms()
                                .text(entry.module())
                                .ok_or(TermError::BadArg)?
                                .to_string(),
                            function: global_atoms()
                                .text(entry.function())
                                .ok_or(TermError::BadArg)?
                                .to_string(),
                            arity: entry.arity(),
                        }),
                        FunRef::Local { entry, free_vars } => {
                            tasks.push(Task::Fun(entry.clone(), free_vars.len()));
                            for value in free_vars.iter().rev() {
                                tasks.push(Task::Visit(Term(*value)));
                            }
                            // `enc_term` encodes `erts_init_process_id` as the creator pid.
                            tasks.push(Task::Visit(crate::ptab::erts_init_process_id()));
                        }
                    }
                }
                TermKind::Record => {
                    // Port of erts/emulator/beam/external.c:4018, OTP-29.1.1.
                    let snapshot = term.record_snapshot().ok_or(TermError::BadArg)?;
                    let module = global_atoms()
                        .text(snapshot.module)
                        .ok_or(TermError::BadArg)?
                        .to_string();
                    let name = global_atoms()
                        .text(snapshot.name)
                        .ok_or(TermError::BadArg)?
                        .to_string();
                    let fields = snapshot
                        .fields
                        .iter()
                        .map(|field| {
                            global_atoms()
                                .text(*field)
                                .map(|name| name.to_string())
                                .ok_or(TermError::BadArg)
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let mut ordered_values = vec![Term::NIL; fields.len()];
                    let mut order: Vec<_> = snapshot.fields.iter().copied().enumerate().collect();
                    order.sort_by_key(|(_, field)| field.0);
                    for (sorted_index, (original_index, _)) in order.into_iter().enumerate() {
                        ordered_values[original_index] = snapshot.values[sorted_index];
                    }
                    tasks.push(Task::Record {
                        module,
                        name,
                        exported: snapshot.is_exported,
                        fields,
                    });
                    for value in ordered_values.into_iter().rev() {
                        tasks.push(Task::Visit(value));
                    }
                }
                TermKind::Tuple => {
                    let tuple = crate::raw::Tuple::try_from(term).unwrap();
                    tasks.push(Task::Tuple(tuple.arity()));
                    for value in tuple.elements().collect::<Vec<_>>().into_iter().rev() {
                        tasks.push(Task::Visit(value));
                    }
                }
                TermKind::List => {
                    let mut elems = Vec::new();
                    let mut tail = term;
                    while tail.classify() == TermKind::List {
                        let (head, next) = crate::raw::Cons::try_from(tail).unwrap().pair();
                        elems.push(head);
                        tail = next;
                    }
                    tasks.push(Task::List(elems.len()));
                    for value in elems.into_iter().rev() {
                        tasks.push(Task::Visit(value));
                    }
                    tasks.push(Task::Visit(tail));
                }
                TermKind::Map => {
                    let pairs = crate::hamt::pairs(term);
                    tasks.push(Task::Map(pairs.len()));
                    for (key, value) in pairs.into_iter().rev() {
                        tasks.push(Task::Visit(value));
                        tasks.push(Task::Visit(key));
                    }
                }
                _ => return Err(TermError::BadArg),
            },
            Task::Fun(entry, n) => {
                let start = values.len() - n - 1;
                let mut parts = values.split_off(start);
                let pid = Box::new(parts.remove(0));
                values.push(OwnedTerm::Fun {
                    arity: entry.arity,
                    uniq: entry.uniq,
                    index: entry.index,
                    module: global_atoms()
                        .text(entry.module)
                        .ok_or(TermError::BadArg)?
                        .to_string(),
                    old_index: entry.old_index,
                    old_uniq: entry.old_uniq,
                    pid,
                    free_vars: parts,
                });
            }
            Task::Record {
                module,
                name,
                exported,
                fields,
            } => {
                let start = values.len() - fields.len();
                let field_values = values.split_off(start);
                values.push(OwnedTerm::Record {
                    exported,
                    module,
                    name,
                    fields: fields.into_iter().zip(field_values).collect(),
                });
            }
            Task::Tuple(n) => {
                let start = values.len() - n;
                let items = values.split_off(start);
                values.push(OwnedTerm::Tuple(items));
            }
            Task::List(n) => {
                let start = values.len() - n - 1;
                let mut tail = values.split_off(start);
                let last = tail.remove(0);
                values.push(OwnedTerm::List {
                    elems: tail,
                    tail: Box::new(last),
                });
            }
            Task::Map(n) => {
                let start = values.len() - n * 2;
                let pairs = values.split_off(start);
                values.push(OwnedTerm::Map(
                    pairs
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|p| (p[0].clone(), p[1].clone()))
                        .collect(),
                ));
            }
        }
    }
    values.pop().ok_or(TermError::BadArg)
}

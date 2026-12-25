# Finding an atom by its name

`binary_to_existing_atom/1,2`, `binary_to_atom/1,2`, `list_to_atom/1`, `binary_to_term/1` and the
loader look up atoms by name. OTP takes the read lock of the atom table, because the table may grow
meanwhile, hashes the name with the table's hash function and walks a chain of table entries. Arinsal
finds an existing atom in a second, smaller index. The index is replaced as a whole when it grows, so
reading it is safe without the lock.

## What stays identical

Results, errors, atom indices and their order, term order, `atom_count`, the atom limit and
reductions. The vector takes 256 KiB up to 16,384 atoms and is allocated as atom table memory;
`erlang:memory(atom)` and `system_info(allocated_areas)` do not include it, as they are computed
from the table.

## The index

The atom table itself is as in OTP: the same indices, hash function, chains, growth and limit. It
decides which atoms exist, and `phash2/1` and the crash dump see its hash values.

Next to it is a vector of 64-bit slots with open addressing, at most half full. A slot holds a
32-bit hash of the name and the index of the atom. The hash is one that is only used here: it reads a
name of up to 16 bytes as two words and multiplies once, and longer names 16 bytes at a time. The hash
in the slot rejects other names, so a lookup normally reads one slot and one atom entry, and compares
a name of up to 16 bytes as the same two words.

A new atom enters the atom table first and then the vector, both under the table's write lock. The
slot is published last, so a reader sees no slot or a complete atom. Atoms are never removed.

## Readers without a lock

When the vector becomes half full, the writer builds one of twice the size and publishes it. The old
one stays allocated until every managed thread has passed a thread progress point, as code and
other shared tables do. A scheduler can therefore read the vector it loaded without a lock. A
reader that still has the old vector can only miss atoms created at the same time.

A thread without thread progress takes the read lock instead, which keeps a writer from replacing
the vector. If the name is not found and the atom is to be created, the ordinary path takes the
write lock and looks again in the atom table.

## Measured effect

x86-64, one scheduler, user cycles (instructions) per call, medians of rotated runs. "Before" is
the same runtime without the index.

| Workload | erts | before | now |
|---|---:|---:|---:|
| `binary_to_existing_atom/2` | 141 (687) | 153 (680) | 85 (317) |
| `binary_to_term/1`, small term with atoms | 383 (1,916) | 393 (1,910) | 319 (1,906) |

Tests: `crates/term/src/atom/lookup.rs` and
`crates/vm/tests/bifs/atom_table_differential.rs`, which compares names of every length and
lookups on four schedulers while the vector grows with OTP 29.1.1.

# `c_p->mbuf`: the heap fragment list (plan)

Ledger: PROC-NATIVE-1 (part 3). Reference: OTP-29.1.1 `erl_message.h:72-78` (`ErlHeapFragment`),
`erl_message.c` (`free_message_buffer`, `erts_save_message_in_proc`), `erl_gc.c`
(`erts_heap_alloc`, `remove_message_buffers`, `sweep_*`, `collect_heap_frags`),
`erl_process.h` (`ErlHeapFragment *mbuf; Uint mbuf_sz;`, `abandoned_heap`, `msg_frag`).

## erts

* `p->mbuf`: singly linked list of `ErlHeapFragment { next, off_heap, alloc_size, used_size,
  mem[] }`, newest first, one `ERTS_ALC_T_HEAP_FRAG` block each. `p->mbuf_sz` counts the words.
  `erts_heap_alloc` (erl_gc.c / `HAlloc` slow path) either extends the head fragment when
  `used_size + need <= alloc_size` (`ERTS_HEAP_FRAG_SIZE`) or allocates a new one and links it
  at the head.
* `p->abandoned_heap`: separate pointer, not in `mbuf` or `mbuf_sz`.
* `p->msg_frag`: separate list of `ErtsMessage` whose heap fragment is inline.
* JIT: after a light BIF erts tests `mbuf_sz` (arm `ldr [c_p, mbuf_sz]` in the GC-desired test)
  and x86 `call_light_bif_shared` compares `[c_p + mbuf]` with the saved value to see whether
  the BIF allocated a fragment (`live_hf_end`).
* Collection: `erts_garbage_collect` copies live data out of all fragments and frees the list
  (`remove_message_buffers` → `free_message_buffer` per fragment); `live_hf_end` limits the
  fragments treated as roots.

## Arinsal today

`ProcessHeap.fragments: Vec<Fragment>` with `enum Fragment { Block{memory, used}, Abandoned{..},
Node(NodeFragment) }`. It holds `p->mbuf`, `p->abandoned_heap` and `p->msg_frag` in one vector,
plus `mbuf_fast: MbufFast { base, alloc_size, used_size, fragment_index }` as a cached cursor of
the current mbuf, and `fragment_words` (`mbuf_sz`).
`live_frag_mark` / `live_frag_saved` are vector indices (`live_hf_end` as an index). JIT code
cannot test the list head: it reads `fragment_words` through `LightGcOffsets`.

## Target

* `term` raw module: `#[repr(C)] struct ErlHeapFragment { next: *mut ErlHeapFragment,
  off_heap: ErlOffHeap, alloc_size: usize, used_size: usize, mem: [u64; 0] }`, allocated with
  `arinsal_alloc` `ERTS_ALC_T_HEAP_FRAG` (header + words in one block), freed by a port of
  `free_message_buffer` (which also releases the fragment's off-heap list).
* `NativeAbi` (or the `ProcessHeap` prefix right after it, at a fixed offset from `c_p`):
  `mbuf: *mut ErlHeapFragment`, `mbuf_sz: usize`. Export `PROCESS_MBUF_OFFSET` /
  `PROCESS_MBUF_SZ_OFFSET` from the VM as for `PROCESS_STATE_OFFSET`.
* `abandoned_heap: Option<WordBlock>` field and `msg_frag` list as separate fields.
* `live_hf_end`: a fragment pointer (`ERTS_INVALID_HFRAG_PTR` sentinel), not an index.
* Delete `Fragment`, `MbufFast`, `fragment_index`, `release_fragments(Vec)`.

## Sites to change (tree at 6616acc1)

| file | what |
|---|---|
| crates/term/src/heap.rs (45 `fragments`, 28 `mbuf_fast`, 19 `fragment_words`, 16 `Fragment::`) | `Fragment` enum (38-80), `MbufFast` (57-63), `release_fragments` (1942), `factory_mark`/`factory_undo` (1956-2010), `sync_mbuf_fast`/`set_mbuf_fast`/`rebuild_mbuf_fast`/`fragment_used_words` (2594-2645), `heap_fragment_with_extra` (2646, = `erts_heap_alloc` mbuf path), `adopt_message_fragment`/`adopt_message_heap_block`/`adopt_message_node`/`adopt_message_heap`/`flush_dirty_shadow` (2698-2800), `note_bif_entry`/`save_live_frags_mark`/`take_live_frags_from` (3110-3140), `clear_for_exit`, constructors |
| crates/term/src/gc.rs (43 `fragments`, 10 `mbuf_fast`, 15 `fragment_words`, 5 `Fragment::`) | root/owner scans (`has_heap_reference` 877, `owns_term*` 998-1033, `gc_fragment` 1034), `abandoned_heap`/`delay_collection` (1086-1195), `fragment_count`/`fragment_words`/`gc_info_words*` (1201-1260), collection fragment sweep and free (1533-1760, 1923), tests 2588-2675 |
| crates/term/src/message.rs (17 `fragment_words`, 1 `Fragment::`) | `NodeFragment` / message heap blocks feeding `msg_frag` and `mbuf` |
| crates/term/src/validate.rs (6) | fragment walks in heap validation |
| crates/term/src/raw.rs (2) | raw helpers touching `fragment_words` |
| crates/vm/src/process/message.rs, message_queue.rs, natives/proc.rs, beamasm_integration.rs (`LightGcOffsets.fragment_words`) | one or two each |
| crates/beamasm/src/arm/dispatch.rs (`emit_gc_desired_test`) | read `mbuf_sz` at its new offset (unchanged shape) |
| crates/sched/src/sig_queue/msgq.rs, crates/bits/tests/contexts_append.rs, crates/term/tests/gc.rs | one each |

(`fragments` in crates/vm/src/beamasm_integration.rs, crates/beamasm/src/arm/module.rs and the
beamasm tests are code fragments, not heap fragments.)

## Order

1. Raw `ErlHeapFragment` + alloc/free in the term raw module, with unit tests against
   `free_message_buffer` semantics (off-heap release, size accounting).
2. Split `Fragment::Abandoned` into `abandoned_heap` and `Fragment::Node` into `msg_frag`
   (no behaviour change, the vector then holds only mbufs).
3. Replace the vector of `Block`s and `MbufFast` by the list head + `mbuf_sz` in the `c_p`
   prefix; `live_hf_end` becomes a pointer.
4. GC: walk the list (`collect_heap_frags`, `remove_message_buffers`).
5. Export the offsets; switch `LightGcOffsets.fragment_words` to `mbuf_sz`.

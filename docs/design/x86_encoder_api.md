# x86_64 encoder API (`crates/x64/src/enc`)

How the x86_64 encoder is organised and how an instruction family is added. Boxes E14-E27 of
`x86_port_plan.md` add families in parallel, each in its own files, using the core described here.
Scope of forms: `x86_encoder_forms.md`, `x86_encoder_calls.tsv`.

## Two standing rules

1. **Everything follows erts.** The encoder implements exactly the asmjit x86 operations that erts'
   `erts/emulator/beam/jit/x86/*.cpp` calls, and for each call it emits the *same bytes asmjit emits*:
   same opcode, same imm8/imm16/imm32 choice, same short (`rAX`) forms, same disp0/disp8/disp32
   choice, same short/near jump choice, same size optimisations. The reference is the asmjit
   source shipped with OTP: `ref/otp-29/erts/emulator/asmjit/x86/x86assembler.cpp`
   (`x86::Assembler::_emit`, one `case InstDB::kEncoding...` per family) plus the opcode tables in
   `x86instdb.cpp`. erts configures asmjit in `jit/beam_jit_common.cpp`:
   `EncodingOptions::kOptimizeForSize | kOptimizedAlign`, no base address. Port the `case` for your
   mnemonic line by line and cite it in the file header. When unsure what asmjit emits, check erts'
   own output: `erl +JDdump true -noshell -eval 'halt().'` writes the emitted assembly of every
   loaded module (`<module>.asm`) into the cwd; `beam_asm_global.asm` holds the global fragments.
   The dump shows operands as erts passed them, so read the asmjit `case` for the encoding choice.
   The emitters will later be ported 1:1 from `jit/x86/*.cpp`; the encoder must not force any
   deviation on them.
2. **Minimal unsafe.** The encoder (operands, prefixes, ModRM/SIB, buffers, labels, fixups,
   relocations) is 100% safe Rust. `unsafe` exists only for executable memory and calling
   generated code, in one raw module (`exec.rs`) with a `// SAFETY:` comment per block - the same
   split as `crates/a64`, where all unsafe sites are in `exec.rs`.

## Layout

```
crates/x64/src/enc/
  mod.rs      Emitter, EncodeError, RipFixup, family module list
  operand.rs  Gp (8/16/32/64 views, asmjit ids), Xmm, Ymm, Mem, MemBase, *_ptr helpers, register consts
  core.rs     Opcode/Pp/Map, Imm, ByteRex, Rm; REX/VEX/EVEX prefixes, ModRM/SIB/disp, RIP, immediates
  alu.rs      add/or/adc/sbb/and/sub/xor/cmp, test, neg/not, inc/dec     (E10-E12)
  mov.rs      mov, lea, movzx/movsx/movsxd, bswap, movbe                  (E13-E14)
  avx.rs      AVX/AVX2 scalar and packed forms (VEX/EVEX)
  <family>.rs one file per new family
crates/x64/tests/enc/
  main.rs     test binary; one `mod <family>;` line per family
  golden.rs   golden-byte helper (GNU as)
  <family>.rs golden tests of one family
```

Labels, fixups, relocations, data sections and executable memory (E4-E8) live in their own
modules (`label`, `reloc`, `section`, `exec`) and build on `Emitter`; they are not part of `enc`.

## Public API

```rust
use arinsal_x64::enc::*;

let mut e = Emitter::new();
e.mov_rm(RAX, qword_ptr(R13, 0x58))?;       // a.mov(x86::rax, x86::qword_ptr(c_p, 0x58))
e.add_ri(RAX, 16)?;                          // a.add(x86::rax, imm(16))
e.and_ri(RAX, 0xff)?;                        // emits `and eax, 0xff` as asmjit does
e.cmp_mi(qword_ptr(RBX, 8), -1)?;
e.lea(RDI, Mem::base_index(RAX, RCX, 3, 8, 0))?;
let bytes: &[u8] = &e.bytes;
```

* **Method names**: asmjit mnemonic (`and_` -> `and`, `not_` -> `not`) plus one letter per operand:
  `r` = `Gp`, `m` = `Mem`, `i` = immediate (`i64`), `x` = `Xmm`, `y` = `Ymm`. `a.add(Gp, Imm)` is
  `add_ri`, `a.vpxor(Xmm, Xmm, Mem)` is `vpxor_xxm`. Mnemonics with a single operand shape keep the
  bare name (`lea`, `bswap`, later `ret`, `cqo`). Every method returns
  `Result<(), EncodeError>` and emits nothing on error.
* **Registers**: `Gp { id, kind }` with asmjit ids (rax=0 ... r15=15) and views `r64/r32/r16/r8/r8_hi`;
  constants `RAX..R15`, `EAX..R15D`, `AX..R15W`, `AL..R15B` (incl. `SPL/BPL/SIL/DIL`), `AH/CH/DH/BH`.
  `Gp::q/d/w/b/b_hi(id)` build views from an id. The erts fixed registers (`beam_asm.hpp`) are
  defined by the emitter crate from these, not here.
* **Memory**: `Mem { base: Option<MemBase>, index, shift, disp: i32, size }`, `MemBase::Gp(Gp64)` or
  `MemBase::Rip`. Helpers `byte_ptr/word_ptr/dword_ptr/qword_ptr/xmmword_ptr/ymmword_ptr/ptr`,
  `Mem::base_disp/base_index/rip/abs`, `with_size`, `adjusted`. As in asmjit, forms with a register
  take the width from the register and ignore `Mem::size`; forms without one require it
  (`AmbiguousOperandSize`).
* **Immediates** are `i64`. Width selection is the encoder's job and follows asmjit. Values that
  asmjit would silently truncate (not representable in the operand width; 64-bit forms outside int32
  except `mov` and `and`) are rejected with `InvalidImmediate` - this never changes bytes of an
  accepted call.
* **RIP-relative / labels**: asmjit's `x86::qword_ptr(label)` is `[rip + disp32]`. Emit with
  `Mem::rip(addend, size)`; afterwards `Emitter::last_rip_fixup()` returns
  `RipFixup { disp_at, end }`. The label layer writes `label_offset - end + addend` into the four
  bytes at `disp_at` (asmjit `EmitModSib`, `kX86MemInfo_BaseLabel`). `end` already accounts for a
  trailing immediate.
* **Errors** (`EncodeError`) mirror asmjit's: `InvalidRegister`, `InvalidVecRegister`,
  `OperandSizeMismatch`, `InvalidImmediate`, `InvalidRexPrefix` (`ah`..`bh` with a REX-requiring
  operand), `InvalidAddress`, `InvalidAddressIndex`, `AmbiguousOperandSize`, `InvalidInstruction`.

## Core (`core.rs`, `pub(crate)`)

Family code never writes bytes itself. It validates operands, builds an `Opcode`, and calls one of:

| core function | asmjit label | shape |
|---|---|---|
| `x86_op(opcode, imm)` | `EmitX86Op` | `[pp] [REX.W] [map] op [imm]` |
| `x86_op_reg(opcode, reg, byte_rex, imm)` | `EmitX86OpReg` | register in low opcode bits (`B8+r`, `0F C8+r`, `50+r`) |
| `x86_rm(opcode, reg, Rm::Reg/Mem, byte_rex, imm)` | `EmitX86R` / `EmitX86M` + `EmitModSib` | ModRM (+SIB/disp) form; `reg` = register id or `/n` extension |
| `vex_rm(opcode, l256, reg, vvvv, Rm, imm)` | `EmitVexEvexR/M` | EVEX when a register needs bit 4; otherwise `C5` when W=X=B=0 and map 0F, else `C4` |

Helpers:

* `Opcode::legacy/m0f/m0f38/m0f3a(byte)`, `.with_pp(Pp::P66|PF3|PF2)`, `.with_w(bool)`,
  `.prefix_by_size(size)` (asmjit `add_prefix_by_size`: 66h for 16, REX.W for 64),
  `.arith_by_size(size)` (asmjit `add_arith_by_size`: 16-entry low-nibble size mask for the opcode and prefix).
* `Emitter::gp_id(gp, &mut ByteRex)`: validates a `Gp` and applies asmjit `FIXUP_GPB` (hi-byte regs
  encode as 4..7 and forbid REX; `spl..dil` force REX). Call it for every `Gp` operand, then pass the
  `ByteRex` to the core function.
* `Emitter::vec_id(id)`, `Emitter::same_size(a, b)`, `Emitter::mem_size(&mem)`.
* `Imm::new(value, size)` / `Imm::NONE`; `is_int(v, bits)` / `is_uint(v, bits)` (asmjit
  `is_int_n`/`is_uint_n`); `check_imm(v, size)`.

`Pp::PF3/PF2`, `Map::M0F3A` and `Opcode::m0f3a` carry `#[expect(dead_code)]` until their first
family (E22/E25) uses them; delete the attribute in that box.

If a family needs an encoding shape the core lacks (e.g. `EmitJmpCall` for rel8/rel32, FPU-free
implicit forms), add it to `core.rs` as a new port of the asmjit label in a box of its own and say
so in the report; do not write prefix/ModRM bytes inside a family file.

## Adding a family (E14-E27)

1. Read the asmjit `case InstDB::kEncoding<X>` for the mnemonic in `x86assembler.cpp` and its
   `INST(...)` row in `x86instdb.cpp` (opcode, alt opcode, `/n`, W, pp, map). List the forms erts
   uses from `x86_encoder_forms.md`.
2. Create `crates/x64/src/enc/<family>.rs`:
   ```rust
   //! <Family> forms.
   //!
   //! Port of `x86::Assembler::_emit` case `kEncodingX86<X>` in
   //! `erts/emulator/asmjit/x86/x86assembler.cpp`, OTP-29.1.1.

   use super::core::{ByteRex, Imm, Opcode, Rm};
   use super::{EncodeError, Emitter, Gp, Mem};

   impl Emitter {
       /// `shl dst, imm` (asmjit `a.shl(Gp, Imm)`): `D0|D1 /4` for 1, `C0|C1 /4 ib` otherwise.
       pub fn shl_ri(&mut self, dst: Gp, imm: i64) -> Result<(), EncodeError> { ... }
   }
   ```
   Add `mod <family>;` to `enc/mod.rs` (the only shared line; keep the list sorted).
3. Create `crates/x64/tests/enc/<family>.rs` and add `mod <family>;` to `tests/enc/main.rs`:
   ```rust
   use arinsal_x64::enc::*;
   use crate::golden::{Case, check};

   #[test]
   fn shift_forms() {
       let cases: &[Case] = &[
           ("shl rax, 1", |e| e.shl_ri(RAX, 1)),
           ("shl r9d, 4", |e| e.shl_ri(R9D, 4)),
       ];
       check(cases);
   }
   ```
   Cover every operand form erts uses, low (0-7) and high (8-15) registers on every operand, the
   byte registers that force/forbid REX, each immediate-width boundary, and the memory shapes the
   form allows (`[rsp]`, `[rbp]`, `[r12]`, `[r13]`, disp8/disp32, index, RIP). Add a
   `*_rejects_illegal_forms` test asserting the `EncodeError` of each invalid input and that the
   emitter stayed empty.
4. Golden helper (`tests/enc/golden.rs`):
   * `check(&[Case])` assembles every expected text with GNU `as --64` (Intel syntax, noprefix) in
     one run, splits the `.text` bytes at a label after every line, and reports all mismatches as
     `as: .. / emitter: ..`. `Case = (&str, fn(&mut Emitter) -> Result<(), EncodeError>)`; use
     non-capturing closures.
   * `assemble(&[&str]) -> Option<Vec<Vec<u8>>>` for generated case lists (see
     `tests/enc/mem.rs`).
   * The text is *the encoding asmjit emits*, which is not always what you wrote in Rust. Where GNU
     `as` would pick a different equivalent encoding, write text that forces asmjit's: the operand
     asmjit really encodes (`and eax, 0xff` for `and_ri(RAX, 0xff)`), GNU pseudo-prefixes
     (`{load}`, `{store}`, `{disp8}`, `{disp32}`, `{vex3}`), or raw `.byte` lines when no syntax
     forces it (asmjit's imm32 in `and rcx, 0xffffffff`). Put such cases in an
     `asmjit_specific_choices` test with a comment naming the asmjit rule.
   * Without GNU binutils (`as`, `objcopy`, `nm`) the helper prints why and checks only that each
     case encodes; the x86 host has them.
5. asmjit oracle (`tests/enc/asmjit_oracle.rs`): the authority for "same bytes as asmjit". A C++
   harness (`tests/asmjit_oracle/oracle.cpp`) is built at test time from the asmjit sources erts
   ships (`ref/otp-29/erts/emulator/asmjit`, or `$ASMJIT_SRC` = the directory containing
   `asmjit/`; `$CXX` or `c++`), with erts' `ASMJIT_FLAGS`, `CodeHolder::init(Environment::host())`,
   no base address and `kOptimizeForSize | kOptimizedAlign`. Objects and binary are cached in
   `target/tmp/asmjit_oracle`. Without sources or a compiler the tests print why and skip.
   * A case is `case(text, |e| e.method(..))` (`oracle_cases::OCase`): `text` is what the harness
     assembles, the closure is the `Emitter` call. Both sides must give the same bytes, or both an
     error (asmjit error name mapped by `asmjit_names`). Every mismatch is printed, with both byte
     strings.
   * Add a family: create `tests/enc/oracle_cases/<family>.rs` with
     `pub fn cases(out: &mut Vec<OCase>)`, add `mod <family>;` and `("<family>", <family>::cases)`
     to `FAMILIES` in `oracle_cases/mod.rs`, and the name to `family_tests!(..)` in
     `asmjit_oracle.rs`. Build cases with the loops and helpers there: `gps(size)` / `gps_few(size)`
     (all / representative register views per size, `ah..bh` included for size 1), `mems(size)`
     (rsp/r12 SIB, rbp/r13, disp8/disp32 edges, index, rip, absolute, no-base index),
     `IMMS` (every width boundary, signed and unsigned).
   * Family tables cover `alu`, `mov`, `branch`, `cond`, `stack`, `muldiv`, `shift`, `misc`,
     `bmi`, `sse`, and `avx`. Branch label fixups and short/near choices are checked separately
     by `harness_labels_and_align`; `misc` compares each optimized alignment NOP size. Register-only
     forms stay register-only when the encoder API has no memory overload.
   * Text syntax: `mnemonic op, op, ...` (asmjit mnemonic names, e.g. `not`, `movsxd`, `vpxor`);
     operands are registers (`rax eax ax al ah r8 r8d r8w r8b xmm0 ymm0`), integers (decimal or
     `0x`, negative ok, up to 64 bit), memory `[size ptr] [base + index*scale + disp]`
     (`dword ptr [rbx+rcx*4-8]`, `[rip+16]`, absolute `[0x1000]`, no-base `[rcx*8+0x10]`, label
     `[L+8]`), or a label name. Statements are separated by `;`: `bind L`, `align 16`
     (`align(kCode, 16)`), `jmp L`, `jne L`, `call L` give label-relative and padding cases for
     the branch/label layer (a label never bound is bound at the end of the case; see
     `harness_labels_and_align` for asmjit's choices). Cases may be multi-statement; the closure
     then emits the whole sequence.
   * Do not "improve" on asmjit: asmjit performs no operand validation with release settings, so
     most size/immediate combinations are accepted and truncated. Only paths with an explicit
     `goto <Error>` in `x86assembler.cpp` return errors (e.g. 64-bit arith immediate that is not
     int32, `rsp` index, `ah` with REX, ambiguous memory size). Cases for non-erts territory
     (32-bit addressing, `67h`) are not generated.
6. Validate: `cargo fmt --all -- --check`,
   `cargo clippy -p arinsal-x64 --all-targets -- -D warnings`, `cargo nextest run -p arinsal-x64`.

Parallel boxes touch disjoint files; the only shared lines are the `mod` lists in `enc/mod.rs`
and `tests/enc/main.rs`, which merge trivially.

## Conventions

* Validate everything before the first byte is written; a failed call leaves `Emitter` unchanged.
* Feature-gated instructions (BMI2, LZCNT, MOVBE, AVX, ...) are plain encoder methods; the feature
  check belongs to the emitter, exactly where erts checks `CpuFeatures::X86::k*`. Name the feature in
  the doc comment.
* No operand enums or trait-based overloading: one method per asmjit operand shape keeps the calls
  statically typed, as in `crates/a64`.
* No `unsafe`, no global state, no fallback encodings.

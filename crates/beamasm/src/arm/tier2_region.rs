//! Beyond erts: AArch64 placement of a tier-2 region's code, `codegen` into region memory
//! instead of a module span: the code is flattened, relocated to the region's executable
//! address and copied through its writable alias, then the region's literal, import, string
//! and lambda sites are patched with the installed module instance's values. The arm side of
//! `x86/tier2_region.rs`.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:87-140 (BeamAssemblerCommon::codegen) and
// :533-579 (patchImport, patchLambda, patchLiteral, patchStrings), OTP-29.1.1.

use super::beam_asm::{E, SCHEDULER_REGS, x_ref};
use super::module::BeamModuleAssembler;
use super::tier2_core::Label;
use crate::common::tier2::{CachedSlot, Tier2CodegenError, Tier2Installed, Tier2ModuleLayout};
use crate::{RegionArea, RegionMemory};
use arinsal_a64::exec::ExecError;

/// The installed string table of a module whose layout's `string_site` is `(site, val_offs)`
/// at `code_hdr`: the `ldr` at `site` loads the pool word `patchStrings` set to
/// `string_table + val_offs`. `read` reads installed code.
pub fn tier2_string_table(
    code_hdr: usize,
    (site, val_offs): (usize, usize),
    read: impl Fn(usize, &mut [u8]),
) -> usize {
    let mut insn = [0u8; 4];
    read(code_hdr + site, &mut insn);
    let insn = u32::from_le_bytes(insn);
    // LDR (literal), 64-bit: `0x58000000 | imm19 << 5 | Rt`, the word at `pc + imm19 * 4`.
    debug_assert_eq!(insn & 0xff00_0000, 0x5800_0000);
    let offset = ((insn << 8) as i32 >> 13) as isize * 4;
    let mut word = [0u8; 8];
    read((code_hdr + site).wrapping_add_signed(offset), &mut word);
    (u64::from_le_bytes(word) as usize).wrapping_sub(val_offs)
}

impl BeamModuleAssembler {
    /// Places the code emitted so far in region memory allocated for its size (plus
    /// erts' 16 bytes of slack), patched for `installed`, and returns the region with the
    /// code's size. The region is left unsealed; [`Self::tier2_label_offset`] resolves labels
    /// against it afterwards.
    #[inline(never)]
    pub fn tier2_codegen(
        &mut self,
        placement: Option<(&'static RegionArea, core::ops::Range<usize>)>,
        installed: &Tier2Installed<'_>,
    ) -> Result<(RegionMemory, usize), Tier2CodegenError> {
        let flat = self
            .flatten()
            .map_err(|e| Tier2CodegenError::Assembler(format!("{e:?}")))?;
        let code_size = flat.total_bytes;
        let mut region =
            RegionMemory::allocate(code_size + 16, placement).map_err(|e| match e {
                ExecError::OutOfReach => Tier2CodegenError::OutOfReach,
                e => Tier2CodegenError::Alloc(e.to_string()),
            })?;
        let base = region.rx_addr();
        let rw = region
            .writable(0, code_size)
            .map_err(|e| Tier2CodegenError::Alloc(e.to_string()))?;
        self.place(flat, base, rw);

        for &index in self.literals.keys() {
            let lit = *installed
                .literals
                .get(&index)
                .ok_or(Tier2CodegenError::MissingLiteral { index })?;
            self.patch_literal(rw, index, lit);
        }
        for &index in self.imports.keys() {
            let import = *installed
                .imports
                .get(index as usize)
                .ok_or(Tier2CodegenError::MissingImport { index })?;
            self.patch_import(rw, index, import);
        }
        // The string segments of an opaque `bs_create_bin` (`patchStrings`).
        self.patch_strings(rw, installed.string_table);
        for (&index, lambda) in &self.lambdas {
            if lambda.patches.is_empty() {
                continue;
            }
            let fe = *installed
                .lambdas
                .get(index as usize)
                .ok_or(Tier2CodegenError::MissingLambda { index })?;
            self.patch_lambda(rw, index, fe);
        }
        Ok((region, code_size))
    }

    /// Where the patch sites of the module emitted so far lie, as offsets from its code
    /// header at `header`, read before codegen consumes the assembler (`emit_int_code_end`
    /// has flushed every literal pool, so each literal-pool word has its offset).
    pub fn tier2_layout(&self, header: usize, lambda_count: usize) -> Tier2ModuleLayout {
        let lambda_trampolines = (0..lambda_count as u32)
            .map(|index| {
                let tramp = self
                    .lambdas
                    .contains_key(&index)
                    .then(|| self.lambda_label(index))?;
                self.code
                    .label_offset(tramp)
                    .map(|offset| (offset - header) as u32)
            })
            .collect();
        // `patchStrings` writes `string_table + index` into each literal-pool word; the pool
        // word lies wherever the load flushed it, the `ldr` that loads it in its instruction.
        let string_site = self
            .strings
            .first()
            .map(|&(index, _, ldr)| (ldr - header, index as usize));
        Tier2ModuleLayout {
            lambda_trampolines,
            string_site,
        }
    }

    /// The BEAM registers the register cache holds in machine registers at the current
    /// offset, as `(slot, machine register number)`: the next instruction may read them from
    /// the machine register instead of the slot, so code entering there must load them first.
    /// Empty where the cache is not valid (after a label, a call, any code that is not
    /// cached).
    pub fn cached_beam_registers(&self) -> impl Iterator<Item = (CachedSlot, u8)> + '_ {
        let entries = if self.reg_cache.valid_at(self.code.offset()) {
            &self.reg_cache.entries[..]
        } else {
            &[]
        };
        let x0 = x_ref(0);
        entries.iter().filter_map(move |&(slot, reg)| {
            let cached = if slot.base == SCHEDULER_REGS {
                CachedSlot::X(slot.offset.checked_sub(x0)? / 8)
            } else if slot.base == E {
                CachedSlot::Y(slot.offset / 8)
            } else {
                return None;
            };
            Some((cached, reg.number))
        })
    }

    /// The offset of a bound `label` from the start of the placed region.
    pub fn tier2_label_offset(&self, label: Label) -> Option<usize> {
        self.label_offset_from_base(label)
    }
}

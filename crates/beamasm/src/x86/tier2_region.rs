//! Beyond erts: x86-64 placement of a tier-2 region's code, `codegen` into region memory
//! instead of a module span: the code is flattened, relocated to the region's executable
//! address and copied through its writable alias, then the region's literal, import, string
//! and lambda sites are patched with the installed module instance's values.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:87-140 (BeamAssemblerCommon::codegen) and
// :533-579 (patchImport, patchLambda, patchLiteral, patchStrings), OTP-29.1.1.

use super::beam_asm_module::BeamModuleAssembler;
use super::tier2_core::Label;
use crate::common::tier2::{Tier2CodegenError, Tier2Installed, Tier2ModuleLayout};
use crate::{RegionArea, RegionMemory};
use arinsal_x64::buf::Section;
use arinsal_x64::exec::ExecError;

/// The installed string table of a module whose layout's `string_site` is `(site, val_offs)`
/// at `code_hdr`: `patchStrings` set the `mov` immediate at `site` to
/// `string_table + val_offs`. `read` reads installed code.
pub fn tier2_string_table(
    code_hdr: usize,
    (site, val_offs): (usize, usize),
    read: impl Fn(usize, &mut [u8]),
) -> usize {
    let mut word = [0u8; 8];
    read(code_hdr + site, &mut word);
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
        let mut code = self
            .asm
            .a
            .finish()
            .map_err(|e| Tier2CodegenError::Assembler(format!("{e:?}")))?;
        let code_size = code.code_size();
        let mut region =
            RegionMemory::allocate(code_size + 16, placement).map_err(|e| match e {
                ExecError::OutOfReach => Tier2CodegenError::OutOfReach,
                e => Tier2CodegenError::Alloc(e.to_string()),
            })?;
        let base = region.rx_addr();
        code.relocate(base as u64)
            .map_err(|e| Tier2CodegenError::Assembler(format!("{e:?}")))?;
        let rw = region
            .writable(0, code_size)
            .map_err(|e| Tier2CodegenError::Alloc(e.to_string()))?;
        code.copy_flattened_data(rw)
            .map_err(|e| Tier2CodegenError::Assembler(format!("{e:?}")))?;
        self.asm.set_placed(code, base);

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
    /// header at `header`, read before codegen consumes the assembler.
    pub fn tier2_layout(&self, header: usize, lambda_count: usize) -> Tier2ModuleLayout {
        let code_offset = |label| {
            self.asm.a.label_location(label).map(|loc| {
                debug_assert_eq!(loc.section, Section::Code);
                loc.offset - header
            })
        };
        let lambda_trampolines = (0..lambda_count as u32)
            .map(|index| code_offset(self.lambda_trampoline(index)).map(|offset| offset as u32))
            .collect();
        // A string patch is the immediate of a `mov` in the text (`make_move_patch`).
        let string_site = self.strings.first().map(|patch| {
            let at = code_offset(patch.at).expect("bound patch label");
            (at + patch.ptr_offs, patch.val_offs)
        });
        Tier2ModuleLayout {
            lambda_trampolines,
            string_site,
        }
    }

    /// The offset of a bound `label` from the start of the placed region.
    pub fn tier2_label_offset(&self, label: Label) -> Option<usize> {
        self.asm.label_offset_from_base(label)
    }

    /// A replay that emits only some functions of a module stands for the code of the ones
    /// it skips with filler up to `offset`, the place of the next code it emits in the load.
    pub fn tier2_skip_to(&mut self, offset: usize) {
        let at = self.asm.a.offset();
        assert!(offset >= at, "replay positioned backwards");
        self.asm.a.embed(&vec![0xCC; offset - at]);
    }

    /// Binds BEAM label `label` here, where the load bound it: a branch emitted after it
    /// selects its encoding as against the loaded label.
    pub fn tier2_bind_label(&mut self, label: u32) {
        let label = self.resolve_beam_label(crate::common::args::ArgLabel::new(label));
        self.asm.bind(label);
    }
}

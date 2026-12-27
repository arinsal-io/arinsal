//! Beyond erts: the executable region memory area of the optimizing JIT tier. Region spans come
//! from the process-wide JIT allocator, dual-mapped and sealed like module code. Their PC maps
//! are published in the region ranges of `beam_ranges`, apart from the module ranges.
// Anchor: erts/emulator/beam/jit/beam_jit_main.cpp (jit_allocator, beamasm_unseal_module,
// beamasm_seal_module, beamasm_flush_icache, beamasm_purge_module), OTP-29.1.1.

#[cfg(target_arch = "aarch64")]
use arinsal_a64::exec::{CodeMemory, ExecError, beamasm_seal_module, beamasm_unseal_module};
#[cfg(target_arch = "x86_64")]
use arinsal_x64::exec::{
    CodeMemory, ExecError, beamasm_flush_icache, beamasm_seal_module, beamasm_unseal_module,
};
use std::sync::atomic::{AtomicU64, Ordering};

/// Accounting and allocation entry point for tier-2 region memory.
#[derive(Default)]
pub struct RegionArea {
    /// Total live bytes allocated across all active regions.
    bytes: AtomicU64,
    /// Number of live regions.
    allocations: AtomicU64,
}

impl RegionArea {
    /// An empty region area (no mappings are created until the first region is allocated).
    pub const fn new() -> Self {
        Self {
            bytes: AtomicU64::new(0),
            allocations: AtomicU64::new(0),
        }
    }

    /// Live bytes allocated in this region area.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Number of live region spans in this area.
    pub fn allocations(&self) -> u64 {
        self.allocations.load(Ordering::Relaxed)
    }

    /// Allocates an unsealed dual-mapped region span of at least `size` bytes, accounted to
    /// `self`. Call [`RegionMemory::seal`] after writing and patching the code.
    pub fn alloc(&'static self, size: usize) -> Result<RegionMemory, ExecError> {
        Ok(self.account(alloc_unsealed(CodeMemory::new(size)?, size), size))
    }

    /// [`Self::alloc`] inside `window`: the addresses within branch reach of the module whose
    /// prologues and resume points link the region. `OutOfReach` when no executable mapping
    /// lands there.
    pub fn alloc_within(
        &'static self,
        size: usize,
        window: core::ops::Range<usize>,
    ) -> Result<RegionMemory, ExecError> {
        let memory = CodeMemory::new_within(size, window)?;
        Ok(self.account(alloc_unsealed(memory, size), size))
    }

    fn account(&'static self, memory: CodeMemory, size: usize) -> RegionMemory {
        self.bytes
            .fetch_add(memory.capacity() as u64, Ordering::Relaxed);
        self.allocations.fetch_add(1, Ordering::Relaxed);
        RegionMemory {
            memory,
            len: size,
            area: Some(self),
            pc_span: None,
        }
    }

    /// Allocates an unsealed dual-mapped region span not attached to a global [`RegionArea`],
    /// for unit tests.
    pub fn alloc_standalone(size: usize) -> Result<RegionMemory, ExecError> {
        let memory = alloc_unsealed(CodeMemory::new(size)?, size);
        Ok(RegionMemory {
            memory,
            len: size,
            area: None,
            pc_span: None,
        })
    }
}

fn alloc_unsealed(memory: CodeMemory, size: usize) -> CodeMemory {
    beamasm_unseal_module(memory.as_ptr(), memory.as_rw_ptr().cast_mut(), size);
    memory
}

/// One owned region span in dual-mapped executable memory. Dropping it releases the span back
/// to the JIT allocator and updates its [`RegionArea`] counters.
pub struct RegionMemory {
    memory: CodeMemory,
    len: usize,
    area: Option<&'static RegionArea>,
    /// The map of its PCs to the baseline, once published in the region ranges of a code
    /// index; the ranges point at it, so it lives exactly as long as the code it maps.
    pc_span: Option<Box<crate::RegionPcSpan>>,
}

impl RegionMemory {
    /// Allocates code close to its module when it will be installed in the VM.
    pub(crate) fn allocate(
        size: usize,
        placement: Option<(&'static RegionArea, core::ops::Range<usize>)>,
    ) -> Result<Self, ExecError> {
        match placement {
            Some((area, window)) => area.alloc_within(size, window),
            None => RegionArea::alloc_standalone(size),
        }
    }

    /// Attaches the PC map of the code in this memory before its range is published.
    pub fn set_pc_span(&mut self, span: crate::RegionPcSpan) -> &crate::RegionPcSpan {
        debug_assert!(span.start >= self.rx_addr() && span.end <= self.rx_addr() + self.len);
        self.pc_span.insert(Box::new(span))
    }

    /// The PC map attached by [`Self::set_pc_span`].
    pub fn pc_span(&self) -> Option<&crate::RegionPcSpan> {
        self.pc_span.as_deref()
    }

    /// Executable address of the start of the region.
    pub fn as_ptr(&self) -> *const u8 {
        self.memory.as_ptr()
    }

    /// Executable address of the start of the region as a `usize`.
    pub fn rx_addr(&self) -> usize {
        self.memory.as_ptr() as usize
    }

    /// Allocator-rounded capacity of the span in bytes.
    pub fn capacity(&self) -> usize {
        self.memory.capacity()
    }

    /// Requested byte length of the region.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the requested byte length is zero.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Borrows `len` bytes at `offset` through the writable alias.
    #[cfg(target_arch = "x86_64")]
    pub fn writable(&mut self, offset: usize, len: usize) -> Result<&mut [u8], ExecError> {
        self.memory.writable(offset, len)
    }

    /// Borrows `len` bytes at `offset` through the writable alias (enabling writes for this
    /// thread where the mapping uses per-thread protection).
    #[cfg(target_arch = "aarch64")]
    pub fn writable(&mut self, offset: usize, len: usize) -> Result<&mut [u8], ExecError> {
        let span = self.memory.writable();
        let capacity = span.len();
        let end = offset.checked_add(len).ok_or(ExecError::InvalidSize)?;
        span.get_mut(offset..end).ok_or(ExecError::OutOfBounds {
            offset,
            len,
            capacity,
        })
    }

    /// Copies bytes out of the span through the writable alias.
    pub fn read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), ExecError> {
        self.memory.read(offset, bytes)
    }

    /// Seals the region for execution and flushes the instruction cache.
    pub fn seal(&mut self) {
        let rx = self.memory.as_ptr();
        let rw = self.memory.as_rw_ptr().cast_mut();
        beamasm_seal_module(rx, rw, self.len);
        self.flush_icache();
    }

    /// Flushes the instruction cache of the region after stores through [`Self::writable`], and
    /// leaves the access of this thread to code memory as it is. For stores made while the caller
    /// has module code unsealed: where the access is one switch per thread (MAP_JIT on Apple
    /// Silicon), [`Self::seal`] would end the caller's access to the module too.
    pub fn flush_icache(&self) {
        #[cfg(target_arch = "x86_64")]
        beamasm_flush_icache(self.memory.as_ptr(), self.len);
        #[cfg(target_arch = "aarch64")]
        self.memory.flush(0, self.len).expect("flush region icache");
    }
}

impl Drop for RegionMemory {
    fn drop(&mut self) {
        if let Some(area) = self.area {
            area.bytes
                .fetch_sub(self.memory.capacity() as u64, Ordering::Relaxed);
            area.allocations.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Once;

    fn ensure_jit_allocator() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let dual = !cfg!(all(target_os = "macos", target_arch = "aarch64"));
            let alloc = arinsal_asmjit::JitAllocator::new(dual).expect("jit allocator");
            arinsal_asmjit::init_allocator(alloc);
        });
    }

    #[test]
    fn region_area_tracks_live_allocations_and_frees_on_drop() {
        ensure_jit_allocator();
        static AREA: RegionArea = RegionArea::new();
        assert_eq!(AREA.bytes(), 0);
        assert_eq!(AREA.allocations(), 0);

        let mut region = AREA.alloc(128).expect("alloc region");
        assert_eq!(AREA.allocations(), 1);
        assert!(AREA.bytes() >= 128);
        assert_eq!(region.len(), 128);
        assert!(!region.is_empty());
        assert_ne!(region.rx_addr(), 0);

        region.writable(0, 4).unwrap().copy_from_slice(&[0x90; 4]);
        region.seal();
        let mut bytes = [0; 4];
        region.read(0, &mut bytes).unwrap();
        assert_eq!(bytes, [0x90; 4]);
        // A store into the sealed region, as an unlink makes it inside the unseal of the module.
        region.writable(0, 4).unwrap().copy_from_slice(&[0xCC; 4]);
        region.flush_icache();
        region.read(0, &mut bytes).unwrap();
        assert_eq!(bytes, [0xCC; 4]);
        region.seal();

        drop(region);
        assert_eq!(AREA.allocations(), 0);
        assert_eq!(AREA.bytes(), 0);
    }
}

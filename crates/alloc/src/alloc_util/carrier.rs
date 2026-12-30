//! Creating, linking, resizing and releasing carriers.
//! Port of erts/emulator/beam/erl_alloc_util.c (create_carrier, destroy_carrier, resize_carrier), OTP-29.1.1.

use super::layout::{
    FREE, LAST, MBC_SZ_MAX_LIMIT, MSEG_CARRIER, SACRR_UNIT_SZ, SBC, SBC_BLK_HDR_FLG, SBC_HEADER,
    set_carrier_hdr,
};
use super::options::{ALLOW_SYS_ALLOC_CARRIERS, MAX_MSEG_CARRIERS, sys_alloc_carrier_ceiling};
use super::stats::{ERTS_CRR_ALLOC_MSEG, inc_cc};
use super::strategy::is_aoff;
use super::{AllctrState, AllocError, MIN_MBC_SZ, WORD, align_up, cpool};
use crate::mmap::{
    ERTS_MMAPFLG_SUPERALIGNED, ERTS_MMAPFLG_SUPERCARRIER_ONLY, erts_mmap, erts_mremap, erts_munmap,
};
use crate::mseg::{
    ERTS_MSEG_FLG_2POW, ERTS_MSEG_FLG_NONE, erts_mseg_alloc_opt, erts_mseg_dealloc_opt,
    erts_mseg_realloc_opt,
};
use crate::raw::{
    CarrierRef, erts_sys_aligned_alloc, erts_sys_aligned_free, erts_sys_aligned_realloc,
    erts_sys_alloc, erts_sys_free, erts_sys_realloc,
};
use cpool::{carrier_list_link, carrier_list_unlink};
use std::sync::atomic::Ordering;

impl AllctrState {
    /// Port of create_carrier's SBC branch, erl_alloc_util.c, OTP-29.1.1.
    pub(super) fn add_sbc(&mut self, size: usize) -> Result<usize, AllocError> {
        self.add_sbc_with_allocation(size, false, false, false)
    }

    /// Creates an SBC carrier with create_carrier's force-source flags.
    // Port of `create_carrier`'s SBC source selection, erl_alloc_util.c, OTP-29.1.1.
    pub(super) fn add_sbc_with_allocation(
        &mut self,
        size: usize,
        force_size: bool,
        force_sys_alloc: bool,
        force_mseg_alloc: bool,
    ) -> Result<usize, AllocError> {
        let total = align_up(SBC_HEADER + size)?;
        self.cpool_alloc_block();
        let ((base, total), mseg) = self.allocate_carrier(
            true,
            total,
            total,
            force_size,
            force_sys_alloc,
            force_mseg_alloc,
        )?;
        let flags = SBC | if mseg { MSEG_CARRIER } else { 0 };
        let crr = set_carrier_hdr(base, total, flags, self.owner_address());
        let start = base + SBC_HEADER;
        // Port of SET_SBC_BLK_HDR, erl_alloc_util.c, OTP-29.1.1.
        crr.store(start, size | SBC_BLK_HDR_FLG);
        self.link_carrier(true, crr);
        self.carrier_added(true, mseg, total);
        Ok(start)
    }

    /// The size of the next multiblock carrier: it grows from `smallest_mbc_size` to
    /// `largest_mbc_size` over `mbc_growth_stages` carriers, the main carrier not counted.
    // Port of erts/emulator/beam/erl_alloc_util.c (get_next_mbc_size), OTP-29.1.1.
    fn get_next_mbc_size(&self) -> usize {
        let allctr = crate::raw::allctr(self.owner_address());
        let cs = self.cstats(false).curr().no - usize::from(self.main_carrier != 0);
        let size = if cs >= allctr.mbc_growth_stages {
            allctr.largest_mbc_size
        } else {
            cs * (allctr.largest_mbc_size - allctr.smallest_mbc_size) / allctr.mbc_growth_stages
                + allctr.smallest_mbc_size
        };
        size.max(MIN_MBC_SZ)
    }

    /// Port of create_carrier's MBC branch, erl_alloc_util.c, OTP-29.1.1: the carrier header,
    /// `link_carrier(&allctr->mbc_list)`, `creating_mbc` and the one free block. `is_main` is
    /// `CFLG_MAIN_CARRIER`, which only `erts_alcu_start` passes: the carrier is
    /// `main_carrier_size` raised to `min_mbc_size`.
    pub(super) fn add_mbc(
        &mut self,
        needed: usize,
        is_main: bool,
    ) -> Result<CarrierRef, AllocError> {
        // Port of create_carrier, erl_alloc_util.c, OTP-29.1.1: the main carrier is
        // `main_carrier_size` raised to `min_mbc_size` on either source
        // (`CFLG_FORCE_SYS_ALLOC|CFLG_FORCE_SIZE`); another carrier is `get_next_mbc_size` from
        // mseg and `MAX(MBC_HEADER_SIZE + blk_sz, smallest_mbc_size)` from sys_alloc.
        let blk = align_up(self.mbc_header_size() + needed)?;
        let (mseg_size, bcrr_sz) = if is_main {
            debug_assert_eq!(self.main_carrier, 0);
            let size = align_up(self.options.mmbcs.max(MIN_MBC_SZ))?;
            (size, size)
        } else {
            let smallest = crate::raw::allctr(self.owner_address()).smallest_mbc_size;
            (self.get_next_mbc_size().max(blk), blk.max(smallest))
        };
        if mseg_size > MBC_SZ_MAX_LIMIT {
            return Err(AllocError::Overflow);
        }
        let ((base, size), mseg) =
            self.allocate_carrier(false, mseg_size, bcrr_sz, is_main, is_main, false)?;
        let crr = set_carrier_hdr(
            base,
            size,
            if mseg { MSEG_CARRIER } else { 0 },
            self.owner_address(),
        );
        let start = crr.first_blk(self.mbc_header_size());
        let free_size = size - (start - base);
        // Port of SET_MBC_FBLK_HDR, erl_alloc_util.c, OTP-29.1.1.
        crr.store(start, free_size | FREE | LAST);
        crr.store(start + WORD, base);
        if is_main {
            self.main_carrier = base;
        }
        self.cpool_init_carrier_data(crr);
        self.link_carrier(false, crr);
        if let Some(creating_mbc) = self.creating_mbc {
            creating_mbc(self.owner_address(), crr.start());
        }
        self.carrier_added(false, mseg, size);
        Ok(crr)
    }

    /// Port of link_carrier, erl_alloc_util.c, OTP-29.1.1: appends `crr` to `mbc_list` or
    /// `sbc_list` (`sbc`).
    pub(super) fn link_carrier(&mut self, sbc: bool, crr: CarrierRef) {
        let list = if sbc {
            &mut self.sbc_list
        } else {
            &mut self.mbc_list
        };
        carrier_list_link(list, crr);
        if !sbc {
            self.free_pages_link(crr);
        }
    }

    /// Port of unlink_carrier, erl_alloc_util.c, OTP-29.1.1.
    pub(super) fn unlink_carrier(&mut self, sbc: bool, crr: CarrierRef) {
        let list = if sbc {
            &mut self.sbc_list
        } else {
            self.free_pages_unlink(crr);
            &mut self.mbc_list
        };
        carrier_list_unlink(list, crr);
    }

    /// Port of dealloc_mbc / dealloc_carrier, erl_alloc_util.c, OTP-29.1.1.
    pub(super) fn dealloc_mbc(&mut self, crr: CarrierRef) {
        if let Some(destroying_mbc) = self.destroying_mbc {
            destroying_mbc(self.owner_address(), crr.start());
        }
        self.release_carrier(crr);
    }

    /// Repairs the list neighbors after `mseg_realloc` or `sys_realloc` moved a carrier.
    // Port of relink_carrier, erts/emulator/beam/erl_alloc_util.c, OTP-29.1.1.
    pub(super) fn relink_resized_carrier(
        &mut self,
        sbc: bool,
        old_base: usize,
        prev: usize,
        next: usize,
        resized: CarrierRef,
    ) {
        let list = if sbc {
            &mut self.sbc_list
        } else {
            &mut self.mbc_list
        };
        if prev != 0 {
            Self::crr_unlinked(prev).set_next(resized.start());
        } else {
            debug_assert_eq!(list.first, old_base);
            list.first = resized.start();
        }
        if next != 0 {
            Self::crr_unlinked(next).set_prev(resized.start());
        } else {
            debug_assert_eq!(list.last, old_base);
            list.last = resized.start();
        }
        resized.set_prev(prev);
        resized.set_next(next);
    }

    /// `allctr->mseg_alloc`: `erts_alcu_mmapper_mseg_alloc` for an allocator with its own
    /// mapper (literal_alloc), `erts_alcu_mseg_alloc` otherwise.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_mseg_alloc,
    // erts_alcu_mmapper_mseg_alloc), OTP-29.1.1.
    fn mseg_alloc(&mut self, size_p: &mut usize, flags: u32) -> usize {
        let res = if let Some(mm) = self.mseg_mmapper {
            let mut mmap_flags = ERTS_MMAPFLG_SUPERCARRIER_ONLY;
            if flags & ERTS_MSEG_FLG_2POW != 0 {
                mmap_flags |= ERTS_MMAPFLG_SUPERALIGNED;
            }
            erts_mmap(mm, mmap_flags, size_p)
        } else {
            erts_mseg_alloc_opt(size_p, flags, &self.mseg_opt)
        };
        inc_cc(&mut self.calls.mseg_alloc);
        res
    }

    /// `allctr->mseg_realloc`.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_mseg_realloc,
    // erts_alcu_mmapper_mseg_realloc), OTP-29.1.1.
    pub(super) fn mseg_realloc(
        &mut self,
        seg: usize,
        old_size: usize,
        new_size_p: &mut usize,
    ) -> usize {
        let res = if let Some(mm) = self.mseg_mmapper {
            erts_mremap(mm, ERTS_MSEG_FLG_NONE, seg, old_size, new_size_p)
        } else {
            erts_mseg_realloc_opt(
                seg,
                old_size,
                new_size_p,
                ERTS_MSEG_FLG_NONE,
                &self.mseg_opt,
            )
        };
        inc_cc(&mut self.calls.mseg_realloc);
        res
    }

    /// `allctr->mseg_dealloc`.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_mseg_dealloc,
    // erts_alcu_mmapper_mseg_dealloc), OTP-29.1.1.
    fn mseg_dealloc(&mut self, seg: usize, size: usize, flags: u32) {
        if let Some(mm) = self.mseg_mmapper {
            let mut mmap_flags = ERTS_MMAPFLG_SUPERCARRIER_ONLY;
            if flags & ERTS_MSEG_FLG_2POW != 0 {
                mmap_flags |= ERTS_MMAPFLG_SUPERALIGNED;
            }
            erts_munmap(mm, mmap_flags, seg, size);
        } else {
            erts_mseg_dealloc_opt(seg, size, flags, &self.mseg_opt);
        }
        inc_cc(&mut self.calls.mseg_dealloc);
    }

    /// `allctr->sys_alloc`: superaligned (`ERTS_SACRR_UNIT_SZ`) for multiblock carriers.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_sys_alloc), OTP-29.1.1.
    fn sys_alloc(&mut self, size_p: &mut usize, superalign: bool) -> usize {
        let size = *size_p;
        let res = if superalign {
            erts_sys_aligned_alloc(SACRR_UNIT_SZ, size)
        } else {
            erts_sys_alloc(size)
        };
        inc_cc(&mut self.calls.sys_alloc);
        res.expose_provenance()
    }

    /// `allctr->sys_realloc`.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_sys_realloc), OTP-29.1.1.
    pub(super) fn sys_realloc(
        &mut self,
        ptr: usize,
        size_p: &mut usize,
        old_size: usize,
        superalign: bool,
    ) -> usize {
        let size = *size_p;
        let ptr = std::ptr::with_exposed_provenance_mut::<u8>(ptr);
        let res = if superalign {
            erts_sys_aligned_realloc(SACRR_UNIT_SZ, ptr, size, old_size)
        } else {
            erts_sys_realloc(ptr, size)
        };
        inc_cc(&mut self.calls.sys_realloc);
        res.expose_provenance()
    }

    /// `allctr->sys_dealloc`.
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_sys_dealloc), OTP-29.1.1.
    fn sys_dealloc(&mut self, ptr: usize, _size: usize, superalign: bool) {
        let ptr = std::ptr::with_exposed_provenance_mut::<u8>(ptr);
        if superalign {
            erts_sys_aligned_free(SACRR_UNIT_SZ, ptr);
        } else {
            erts_sys_free(ptr);
        }
        inc_cc(&mut self.calls.sys_free);
    }

    /// Releases the unlinked carrier `crr`: `allctr->mseg_dealloc(allctr, crr, CARRIER_SZ(crr),
    /// flags)` or `allctr->sys_dealloc(allctr, crr, CARRIER_SZ(crr), superalign)`.
    // Port of erts/emulator/beam/erl_alloc_util.c (dealloc_carrier), OTP-29.1.1.
    fn release_carrier(&mut self, crr: CarrierRef) {
        let (sbc, mseg) = (crr.is_sbc(), crr.is_mseg());
        let (seg, size) = (crr.start(), crr.size());
        if mseg {
            let flags = if sbc {
                ERTS_MSEG_FLG_NONE
            } else {
                ERTS_MSEG_FLG_2POW
            };
            self.mseg_dealloc(seg, size, flags);
        } else {
            self.sys_dealloc(seg, size, !sbc);
        }
    }

    /// The memory of a new carrier and whether it came from mseg: `mseg_size` bytes from mseg,
    /// or `bcrr_sz` rounded up to `sys_alloc_carrier_size` (to the unit when `force_size`) from
    /// sys_alloc, in create_carrier's order with its fallback between the two.
    // Port of erts/emulator/beam/erl_alloc_util.c (create_carrier: try_mseg, try_sys_alloc),
    // OTP-29.1.1.
    fn allocate_carrier(
        &mut self,
        sbc: bool,
        mseg_size: usize,
        bcrr_sz: usize,
        force_size: bool,
        mut force_sys_alloc: bool,
        mut force_mseg_alloc: bool,
    ) -> Result<((usize, usize), bool), AllocError> {
        let mseg_flags = if sbc {
            ERTS_MSEG_FLG_NONE
        } else {
            ERTS_MSEG_FLG_2POW
        };
        if !ALLOW_SYS_ALLOC_CARRIERS.load(Ordering::Relaxed) {
            force_mseg_alloc = true;
            force_sys_alloc = false;
        }
        // `flags |= allctr->crr_set_flgs; flags &= ~allctr->crr_clr_flgs;`: an allocator with
        // its own `mseg_alloc` and no `sys_alloc` (literal_alloc's mmapper) gets
        // `CFLG_FORCE_MSEG` set and `CFLG_FORCE_SYS_ALLOC` cleared (erts_alcu_start).
        if self.mseg_mmapper.is_some() {
            force_mseg_alloc = true;
            force_sys_alloc = false;
        }
        debug_assert!(!(force_sys_alloc && force_mseg_alloc));
        let cs = self.cstats(sbc);
        let mut try_mseg = !force_sys_alloc
            && (force_mseg_alloc
                || (cs.carriers[ERTS_CRR_ALLOC_MSEG].no.get()
                    < if sbc {
                        self.options.mmsbc
                    } else {
                        self.options.mmmbc
                    }
                    && crate::mseg::erts_mseg_no(&self.mseg_opt)
                        < MAX_MSEG_CARRIERS.load(Ordering::Relaxed)));
        let (mut tried_mseg, mut tried_sys) = (false, false);
        loop {
            if try_mseg {
                let mut crr_sz = mseg_size;
                let crr = self.mseg_alloc(&mut crr_sz, mseg_flags);
                if crr != 0 {
                    return Ok(((crr, crr_sz), true));
                }
                tried_mseg = true;
                if tried_sys || force_mseg_alloc {
                    return Err(AllocError::NoSpace);
                }
            }
            let unit = align_up(bcrr_sz)?;
            let mut crr_sz = if force_size {
                unit
            } else {
                sys_alloc_carrier_ceiling(bcrr_sz)?
            };
            let mut crr = self.sys_alloc(&mut crr_sz, !sbc);
            if crr == 0 && crr_sz > unit {
                crr_sz = unit;
                crr = self.sys_alloc(&mut crr_sz, !sbc);
            }
            if crr != 0 {
                return Ok(((crr, crr_sz), false));
            }
            tried_sys = true;
            if tried_mseg || force_sys_alloc {
                return Err(AllocError::NoSpace);
            }
            try_mseg = true;
        }
    }

    /// Destroys a carrier whose only block was just freed and never linked into a free index.
    ///
    /// Port of destroy_carrier, erl_alloc_util.c, OTP-29.1.1: `unlink_carrier`, `remove_mbc`,
    /// the carrier statistics, then the mapping goes back.
    pub(super) fn remove_carrier(&mut self, crr: CarrierRef) {
        let (sbc, mseg, size) = (crr.is_sbc(), crr.is_mseg(), crr.size());
        self.carrier_removed(sbc, mseg, size);
        self.unlink_and_release_carrier(crr);
    }

    /// Unlinks and releases a carrier whose counters have already been updated.
    // Port of `unlink_carrier` and `dealloc_carrier`, erl_alloc_util.c, OTP-29.1.1.
    pub(super) fn unlink_and_release_carrier(&mut self, crr: CarrierRef) {
        let sbc = crr.is_sbc();
        if !sbc && is_aoff(self.strategy) {
            self.aoff_remove_mbc(crr);
        }
        self.unlink_carrier(sbc, crr);
        self.release_carrier(crr);
    }
}

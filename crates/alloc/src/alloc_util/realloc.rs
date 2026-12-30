//! Block reallocation.
//! Port of erts/emulator/beam/erl_alloc_util.c (mbc_realloc, sbc_realloc, alcu_realloc), OTP-29.1.1.

use super::layout::{
    FREE, LAST, MBC_ABLK_SZ_MASK, MBC_FBLK_SZ_MASK, MSEG_CARRIER, PREV_FREE, SACRR_UNIT_SZ, SBC,
    SBC_BLK_HDR_FLG, SBC_BLK_SZ_MASK, SBC_HEADER, ablk_to_mbc, blk_to_sbc, is_sbc_blk_hdr,
    mbc_ablk_hdr,
};
use super::options::sys_alloc_carrier_ceiling;
use super::stats::inc_cc;
use super::{
    AllctrState, AllocError, Allocation, BLOCK_HEADER, WORD, align_to_unit, align_up, block_size,
};
use crate::raw::{CarrierRef, WordView, page_size};
use crate::typed::allocator_abort;

impl AllctrState {
    /// Resizes a block in the branch order of `do_erts_alcu_realloc`, then returns the resized
    /// payload address encoded by its block header.
    // Port of erts/emulator/beam/erl_alloc_util.c (`do_erts_alcu_realloc`), OTP-29.1.1.
    pub(crate) fn realloc(
        &mut self,
        allocation: Allocation,
        size: usize,
        busy: &mut Option<CarrierRef>,
    ) -> Result<Allocation, AllocError> {
        if size > SBC_BLK_SZ_MASK {
            return Err(AllocError::Overflow);
        }
        inc_cc(&mut self.calls.realloc);
        let blk = allocation.id as usize;
        let header = WordView::new(blk as *mut u64, 1)
            .read_word(0)
            .unwrap_or_else(|| allocator_abort("Missing allocated block header"))
            as usize;
        let sbc = is_sbc_blk_hdr(header);

        if size < self.sbct() {
            if !sbc {
                return self
                    .mbc_realloc(blk, header, size, busy)
                    .map(|resized| Allocation {
                        id: resized as u64,
                        size,
                    });
            }

            let old_block_size = header & SBC_BLK_SZ_MASK;
            if old_block_size == 0 {
                allocator_abort("Invalid allocated SBC block size");
            }
            let crr = self.crr(blk_to_sbc(blk));
            let new_block_size = block_size(size, self.min_block_size, self.options.atags);
            let used_size = SBC_HEADER
                .checked_add(BLOCK_HEADER)
                .and_then(|used| used.checked_add(size))
                .ok_or(AllocError::Overflow)?;
            let carrier_unit = if crr.is_mseg() {
                SACRR_UNIT_SZ.max(page_size())
            } else {
                page_size()
            };
            let new_carrier_size = align_to_unit(used_size, carrier_unit)?;
            let free_space = new_carrier_size - used_size;
            let (free_space, carrier_size) = if free_space < usize::MAX / 100 {
                (free_space, new_carrier_size)
            } else {
                let carrier_size = new_carrier_size >> 7;
                if carrier_size == 0 {
                    (free_space, new_carrier_size)
                } else {
                    (free_space >> 7, carrier_size)
                }
            };

            if (free_space as u128) * 100 >= (self.options.rsbcmt as u128) * carrier_size as u128 {
                let new_blk = self.alloc_mbc_blk(new_block_size)?;
                let (new_crr, _) = self.live_block(new_blk);
                self.copy_payload(
                    crr,
                    blk,
                    new_crr,
                    new_blk,
                    size.min(old_block_size - BLOCK_HEADER),
                );
                self.block_removed(true, old_block_size);
                self.remove_carrier(crr);
                return Ok(Allocation {
                    id: new_blk as u64,
                    size,
                });
            }

            return self
                .resize_sbc(crr, old_block_size, new_block_size)
                .map(|resized| Allocation {
                    id: resized as u64,
                    size,
                });
        }

        let new_block_size = block_size(size, self.min_block_size, self.options.atags);
        if sbc {
            let old_block_size = header & SBC_BLK_SZ_MASK;
            if old_block_size == 0 {
                allocator_abort("Invalid allocated SBC block size");
            }
            let crr = self.crr(blk_to_sbc(blk));
            return self
                .resize_sbc(crr, old_block_size, new_block_size)
                .map(|resized| Allocation {
                    id: resized as u64,
                    size,
                });
        }

        let old_block_size = header & MBC_ABLK_SZ_MASK;
        if header & FREE != 0 || old_block_size == 0 {
            allocator_abort("Invalid allocated MBC block header");
        }
        let crr = self.crr(ablk_to_mbc(blk, header));
        let new_blk = self.alloc_sbc(new_block_size)?;
        let new_crr = self.crr(blk_to_sbc(new_blk));
        self.copy_payload(
            crr,
            blk,
            new_crr,
            new_blk,
            size.min(old_block_size - BLOCK_HEADER),
        );
        let busy_carrier = busy.is_some();
        self.mbc_free(crr, blk, self.alloc_no(), busy_carrier.then_some(busy));
        Ok(Allocation {
            id: new_blk as u64,
            size,
        })
    }

    /// Reallocates an MBC block in OTP's shrink, adjacent-grow, then move order.
    // Port of erts/emulator/beam/erl_alloc_util.c (`mbc_realloc`), OTP-29.1.1.
    fn mbc_realloc(
        &mut self,
        blk: usize,
        header: usize,
        size: usize,
        busy: &mut Option<CarrierRef>,
    ) -> Result<usize, AllocError> {
        let old_block_size = header & MBC_ABLK_SZ_MASK;
        if header & FREE != 0 || old_block_size == 0 {
            allocator_abort("Invalid allocated MBC block header");
        }
        let crr = self.crr(ablk_to_mbc(blk, header));
        let block_size = block_size(size, self.min_block_size, self.options.atags);
        if busy.is_some() {
            // A pooled carrier cannot be used for the new block while it is BUSY.
            let new_blk = self.alloc_mbc_blk(block_size)?;
            let (new_crr, _) = self.live_block(new_blk);
            self.copy_payload(
                crr,
                blk,
                new_crr,
                new_blk,
                size.min(old_block_size - BLOCK_HEADER),
            );
            self.mbc_free(crr, blk, self.alloc_no(), Some(busy));
            return Ok(new_blk);
        }
        let is_last = header & LAST != 0;
        let prev_free = header & PREV_FREE;
        if old_block_size == block_size {
            return Ok(blk);
        }
        let old_next = blk + old_block_size;
        let min_size = self.min_block_size;

        let (new_blk, candidate) = 'select_block: {
            if block_size < old_block_size {
                let diff = old_block_size - block_size;
                let (diff_value, old_size_value) = if diff >= usize::MAX / 100 {
                    (diff >> 7, old_block_size >> 7)
                } else {
                    (diff, old_block_size)
                };
                if 100 * diff_value > self.options.rmbcmt * old_size_value {
                    let candidate = if prev_free == 0 {
                        blk
                    } else {
                        self.previous_block(crr, blk)
                    };
                    let mut candidate_size = old_next - candidate;
                    if !is_last {
                        let next_header = crr.load(old_next);
                        if next_header & FREE != 0 {
                            candidate_size += next_header & MBC_FBLK_SZ_MASK;
                        }
                    }
                    let new_blk =
                        (self.get_free_block)(self, block_size, candidate, candidate_size);
                    if new_blk != 0 || candidate != blk {
                        break 'select_block (new_blk, candidate);
                    }
                }

                if diff < min_size && (is_last || crr.load(old_next) & FREE == 0) {
                    return Ok(blk);
                }

                crr.store(blk, mbc_ablk_hdr(blk, crr.start(), block_size, prev_free));
                let tail = blk + block_size;
                self.cpool_realloc_op();
                self.stat_mbc_blk_free(crr, self.alloc_no(), false, old_block_size);
                self.stat_mbc_blk_alloc(crr, block_size);

                let mut tail_size = diff;
                let mut last = header & LAST;
                if !is_last {
                    let next_header = crr.load(old_next);
                    if next_header & FREE != 0 {
                        tail_size += next_header & MBC_FBLK_SZ_MASK;
                        (self.unlink_free_block)(self, old_next);
                        last = next_header & LAST;
                    } else {
                        crr.set_prev_free(old_next);
                    }
                    crr.store(tail + tail_size - WORD, tail_size);
                }
                crr.store(tail, tail_size | FREE | last);
                crr.store(tail + WORD, crr.start());
                self.link_free_in(crr, tail, tail_size);
                self.schedule_free_pages(crr, tail_size);
                self.check_abandon_carrier(crr);
                return Ok(blk);
            }

            if !is_last {
                let mut next_header = crr.load(old_next);
                if next_header & FREE == 0 && self.uncache_block(crr, old_next, next_header) {
                    next_header = crr.load(old_next);
                }
                let next_size = next_header & MBC_FBLK_SZ_MASK;
                if next_header & FREE != 0 && block_size <= old_block_size + next_size {
                    (self.unlink_free_block)(self, old_next);
                    let last = next_header & LAST;
                    let remainder = old_block_size + next_size - block_size;
                    let used_size;
                    if remainder < min_size {
                        used_size = block_size + remainder;
                        crr.store(
                            blk,
                            mbc_ablk_hdr(blk, crr.start(), used_size, prev_free | last),
                        );
                        if last == 0 {
                            crr.clear_prev_free(blk + used_size);
                        }
                    } else {
                        used_size = block_size;
                        crr.store(blk, mbc_ablk_hdr(blk, crr.start(), used_size, prev_free));
                        let tail = blk + used_size;
                        crr.store(tail, remainder | FREE | last);
                        crr.store(tail + WORD, crr.start());
                        if last == 0 {
                            crr.store(tail + remainder - WORD, remainder);
                        }
                        self.link_free_in(crr, tail, remainder);
                    }
                    self.free_pages_taken(crr, next_size);
                    self.cpool_realloc_op();
                    self.stat_mbc_blk_free(crr, self.alloc_no(), false, old_block_size);
                    self.stat_mbc_blk_alloc(crr, used_size);
                    return Ok(blk);
                }
            }

            let (candidate, candidate_size) = if prev_free != 0 {
                let candidate = self.previous_block(crr, blk);
                let mut candidate_size = old_next - candidate;
                if !is_last {
                    let next_header = crr.load(old_next);
                    if next_header & FREE != 0 {
                        candidate_size += next_header & MBC_FBLK_SZ_MASK;
                    }
                }
                (candidate, candidate_size)
            } else {
                (0, 0)
            };
            if candidate_size < block_size {
                let new_blk = self.alloc_mbc_blk(block_size)?;
                let (new_crr, _) = self.live_block(new_blk);
                self.copy_payload(
                    crr,
                    blk,
                    new_crr,
                    new_blk,
                    size.min(old_block_size - BLOCK_HEADER),
                );
                self.mbc_free(crr, blk, self.alloc_no(), None);
                return Ok(new_blk);
            }
            (
                (self.get_free_block)(self, block_size, candidate, candidate_size),
                candidate,
            )
        };

        // move_into_new_blk: shrink and grow share candidate finalization.
        if new_blk != 0 {
            let new_crr = self.fblk_to_mbc(new_blk);
            let new_header = new_crr.load(new_blk);
            self.mbc_alloc_finalize(
                new_crr,
                new_blk,
                new_header & MBC_FBLK_SZ_MASK,
                new_header,
                block_size,
                true,
            );
            self.copy_payload(
                crr,
                blk,
                new_crr,
                new_blk,
                size.min(old_block_size - BLOCK_HEADER),
            );
            self.mbc_free(crr, blk, self.alloc_no(), None);
            return Ok(new_blk);
        }

        debug_assert_ne!(prev_free, 0);
        debug_assert_eq!(candidate, self.previous_block(crr, blk));
        let previous_size = blk - candidate;
        let mut new_size = previous_size + old_block_size;
        let mut new_header = crr.load(candidate);
        (self.unlink_free_block)(self, candidate);
        if is_last {
            new_header |= LAST;
        } else {
            let next_header = crr.load(old_next);
            if next_header & FREE != 0 {
                new_header |= next_header & LAST;
                new_size += next_header & MBC_FBLK_SZ_MASK;
                (self.unlink_free_block)(self, old_next);
            }
        }

        // Finalization can write the new tail header into the old payload.
        let copy_block_size = block_size.min(old_block_size);
        let copy_size = copy_block_size - BLOCK_HEADER;
        if previous_size >= copy_block_size {
            self.copy_payload(crr, blk, crr, candidate, copy_size);
        } else {
            crr.move_bytes(blk + BLOCK_HEADER, candidate + BLOCK_HEADER, copy_size);
        }
        self.mbc_alloc_finalize(crr, candidate, new_size, new_header, block_size, false);
        self.cpool_free_op();
        self.stat_mbc_blk_free(crr, self.alloc_no(), false, old_block_size);
        // What is left behind the moved block was part of it.
        self.schedule_free_pages(crr, new_size - block_size);
        Ok(candidate)
    }

    /// Port of the SBC branch of resize_carrier, erl_alloc_util.c, OTP-29.1.1: resize the listed
    /// mapping while preserving its carrier links, then repair neighboring links if its address
    /// changed.
    fn resize_sbc(
        &mut self,
        crr: CarrierRef,
        old_block_size: usize,
        new_block_size: usize,
    ) -> Result<usize, AllocError> {
        let old_base = crr.start();
        let old_carrier_size = crr.size();
        let old_prev = crr.prev();
        let old_next = crr.next();
        let is_mseg = crr.is_mseg();
        let requested_size = SBC_HEADER
            .checked_add(new_block_size)
            .ok_or(AllocError::Overflow)?;
        let (new_base, new_carrier_size) = if is_mseg {
            let mut new_crr_sz = align_to_unit(requested_size, SACRR_UNIT_SZ)?;
            let new_crr = self.mseg_realloc(old_base, old_carrier_size, &mut new_crr_sz);
            if new_crr == 0 {
                // since mseg_realloc() failed
                return self.replace_sbc_carrier(crr, old_block_size, new_block_size, true);
            }
            (new_crr, new_crr_sz)
        } else {
            let unit = align_up(requested_size)?;
            let mut new_crr_sz = sys_alloc_carrier_ceiling(requested_size)?;
            let mut new_crr = self.sys_realloc(old_base, &mut new_crr_sz, old_carrier_size, false);
            if new_crr == 0 && new_crr_sz > unit {
                new_crr_sz = unit;
                new_crr = self.sys_realloc(old_base, &mut new_crr_sz, old_carrier_size, false);
            }
            if new_crr == 0 {
                // Since sys_realloc() failed
                return self.replace_sbc_carrier(crr, old_block_size, new_block_size, false);
            }
            (new_crr, new_crr_sz)
        };
        let flags = SBC | if is_mseg { MSEG_CARRIER } else { 0 };
        let new_crr = Self::crr_unlinked(new_base);
        new_crr.store(new_base, new_carrier_size | flags);
        self.relink_resized_carrier(true, old_base, old_prev, old_next, new_crr);
        let new_offset = new_base + SBC_HEADER;
        self.block_resized(true, old_block_size, new_block_size);
        self.carrier_resized(true, is_mseg, old_carrier_size, new_carrier_size);
        new_crr.store(new_offset, new_block_size | SBC_BLK_HDR_FLG);
        Ok(new_offset)
    }

    /// Recreates an SBC after its current carrier allocator cannot resize it.
    // Port of the fallback branches of `resize_carrier`, erl_alloc_util.c, OTP-29.1.1.
    fn replace_sbc_carrier(
        &mut self,
        old_crr: CarrierRef,
        old_block_size: usize,
        new_block_size: usize,
        force_sys_alloc: bool,
    ) -> Result<usize, AllocError> {
        let (old_mseg, old_carrier_size) = (old_crr.is_mseg(), old_crr.size());
        self.carrier_removed(true, old_mseg, old_carrier_size);

        let replacement =
            self.add_sbc_with_allocation(new_block_size, false, force_sys_alloc, !force_sys_alloc);
        let new_blk = match replacement {
            Ok(new_blk) => new_blk,
            Err(error) => {
                self.carrier_added(true, old_mseg, old_carrier_size);
                return Err(error);
            }
        };
        let new_crr = Self::crr_unlinked(blk_to_sbc(new_blk));
        self.copy_payload(
            old_crr,
            old_crr.start() + SBC_HEADER,
            new_crr,
            new_blk,
            new_block_size.min(old_block_size) - BLOCK_HEADER,
        );
        self.block_resized(true, old_block_size, new_block_size);
        self.unlink_and_release_carrier(old_crr);
        Ok(new_blk)
    }
}

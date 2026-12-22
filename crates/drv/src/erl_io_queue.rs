//! `ErtsIOQueue`, shared by the driver API (`driver_enq*`) and the NIF API (`enif_ioq_*`).
// Port of erts/emulator/beam/erl_io_queue.c, OTP-29.1.1.

mod raw;
pub use raw::{
    ERTS_SMALL_IO_QUEUE, ErtsIOQBinary, ErtsIOQueue, ErtsIOVec, IodataVecLen, IolistToBuf,
    MAX_SYSIOVEC_IOVLEN, SysIOVec, erts_iolist_size, erts_iolist_to_buf, erts_iolist_to_buf_raw,
    erts_ioq_iodata_to_vec, erts_ioq_iodata_vec_len, erts_ioq_iolist_to_vec,
    erts_ioq_iolist_vec_len, erts_ioq_small_iodata_to_vec,
};

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_alloc::raw::DRIVER_BINARY_OFFSET;
    use arinsal_alloc::typed::{BinaryBlock, ErtsAlcType};
    use std::ffi::c_int;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A driver Binary holding `bytes`: its `ErlDrvBinary*`, header and data address.
    fn binary(bytes: &[u8]) -> (*mut ErtsIOQBinary, *const u64, *mut u8) {
        let header = BinaryBlock::drv_alloc_fnf(bytes.len()).unwrap().into_raw();
        let data = header.cast::<u8>().wrapping_add(32).cast_mut();
        // SAFETY: the new Binary holds `bytes.len()` bytes of payload at `data`.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
        let drv = header.cast::<u8>().wrapping_add(DRIVER_BINARY_OFFSET);
        (drv.cast_mut().cast(), header, data)
    }

    fn refc(header: *const u64) -> u64 {
        // SAFETY: word 2 of a live Binary header is its atomic count.
        unsafe { (*header.add(2).cast::<AtomicU64>()).load(Ordering::Relaxed) }
    }

    fn release(header: *const u64) {
        // SAFETY: the test owns one count of this live Binary.
        unsafe {
            arinsal_alloc::raw::erts_bin_release(std::ptr::NonNull::new(header.cast_mut()).unwrap())
        }
    }

    /// A vector of `parts` over their own Binaries (`None`: NULL Binary, bytes copied).
    struct Vector {
        iov: Vec<SysIOVec>,
        binv: Vec<*mut ErtsIOQBinary>,
        size: usize,
    }

    impl Vector {
        fn new(parts: &[(*mut ErtsIOQBinary, *mut u8, usize)]) -> Self {
            Vector {
                iov: parts
                    .iter()
                    .map(|&(_, base, len)| SysIOVec {
                        iov_base: base.cast(),
                        iov_len: len,
                    })
                    .collect(),
                binv: parts.iter().map(|part| part.0).collect(),
                size: parts.iter().map(|part| part.2).sum(),
            }
        }

        fn common(&mut self) -> ErtsIOVec {
            ErtsIOVec {
                vsize: self.iov.len() as c_int,
                size: self.size,
                iov: self.iov.as_mut_ptr(),
                binv: self.binv.as_mut_ptr(),
            }
        }
    }

    fn contents(queue: &ErtsIOQueue) -> Vec<u8> {
        let (iov, count) = queue.peekq();
        if count == 0 {
            return Vec::new();
        }
        // SAFETY: `peekq` names `count` live elements, each `iov_len` readable bytes.
        let iov = unsafe { std::slice::from_raw_parts(iov, count as usize) };
        iov.iter()
            .flat_map(|e| {
                // SAFETY: as above.
                unsafe { std::slice::from_raw_parts(e.iov_base.cast::<u8>(), e.iov_len) }.to_vec()
            })
            .collect()
    }

    #[test]
    fn enq_push_and_deq_follow_erts() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let (bin, header, data) = binary(b"abcdef");
        let mut vec = Vector::new(&[(bin, data, 6)]);
        let mut queue = ErtsIOQueue::boxed(ErtsAlcType::IOQ, true);
        assert_eq!(queue.as_mut().enqv(vec.common(), 2), 0);
        assert_eq!(queue.size(), 4);
        assert_eq!(refc(header), 2);
        let mut head = Vector::new(&[(bin, data, 2)]);
        assert_eq!(queue.as_mut().pushqv(head.common(), 0), 0);
        // Two queue elements reference one Binary: one count each.
        assert_eq!(refc(header), 3);
        assert_eq!(contents(&queue), b"abcdef");
        assert_eq!(queue.as_mut().deq(7), -1);
        assert_eq!(queue.as_mut().deq(3), 0);
        // The pushed element is released; the cut one keeps its count.
        assert_eq!(refc(header), 2);
        assert_eq!(contents(&queue), b"def");
        assert_eq!(queue.size(), 3);
        queue.as_mut().clear();
        assert_eq!(refc(header), 1);
        release(header);
    }

    #[test]
    fn missing_binary_is_copied() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        for driver in [true, false] {
            let mut bytes = *b"xyz";
            let mut vec = Vector::new(&[(std::ptr::null_mut(), bytes.as_mut_ptr(), 3)]);
            let mut queue = ErtsIOQueue::boxed(ErtsAlcType::IOQ, driver);
            assert_eq!(queue.as_mut().enqv(vec.common(), 0), 0);
            bytes[0] = b'!';
            std::hint::black_box(&bytes);
            assert_eq!(contents(&queue), b"xyz");
            assert_eq!(queue.as_mut().deq(3), 0);
            assert_eq!(queue.peekq().1, 0);
        }
    }

    #[test]
    fn grows_past_the_small_arrays_at_both_ends() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let (bin, header, data) = binary(b"0123456789abcdef");
        let mut queue = ErtsIOQueue::boxed(ErtsAlcType::IOQ, true);
        // Tail growth: eight one-byte elements need the allocated arrays.
        for at in 0..8 {
            let mut vec = Vector::new(&[(bin, data.wrapping_add(at), 1)]);
            assert_eq!(queue.as_mut().enqv(vec.common(), 0), 0);
        }
        assert_eq!(contents(&queue), b"01234567");
        // Head growth: pushed in front, in order.
        let mut vec = Vector::new(&[
            (bin, data.wrapping_add(8), 4),
            (bin, data.wrapping_add(12), 4),
        ]);
        assert_eq!(queue.as_mut().pushqv(vec.common(), 0), 0);
        assert_eq!(contents(&queue), b"89abcdef01234567");
        assert_eq!(queue.size(), 16);
        assert_eq!(refc(header), 11);
        // Dequeue across elements, then refill so the arrays restart and compact.
        assert_eq!(queue.as_mut().deq(10), 0);
        assert_eq!(contents(&queue), b"01234567"[2..].to_vec());
        for at in 0..8 {
            let mut vec = Vector::new(&[(bin, data.wrapping_add(at), 1)]);
            assert_eq!(queue.as_mut().enqv(vec.common(), 0), 0);
        }
        assert_eq!(
            contents(&queue),
            b"234567"
                .iter()
                .chain(b"01234567")
                .copied()
                .collect::<Vec<_>>()
        );
        queue.as_mut().clear();
        assert_eq!(refc(header), 1);
        release(header);
    }

    #[test]
    fn peekqv_describes_the_queue() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let (bin, header, data) = binary(b"hello");
        let mut queue = ErtsIOQueue::boxed(ErtsAlcType::IOQ, true);
        let mut ev = ErtsIOVec {
            vsize: -1,
            size: 9,
            iov: std::ptr::dangling_mut(),
            binv: std::ptr::dangling_mut(),
        };
        assert_eq!(queue.peekqv(&mut ev), 0);
        assert_eq!((ev.vsize, ev.size), (0, 0));
        assert!(ev.iov.is_null() && ev.binv.is_null());
        let mut vec = Vector::new(&[(bin, data, 5)]);
        assert_eq!(queue.as_mut().enqv(vec.common(), 1), 0);
        assert_eq!(queue.peekqv(&mut ev), 4);
        assert_eq!((ev.vsize, ev.size), (1, 4));
        queue.as_mut().clear();
        release(header);
    }
}

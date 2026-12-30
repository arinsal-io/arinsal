//! What the queue of auxiliary work uses of the `alloc` crate: blocks that live until the end of
//! the order, and no pool of its own.

pub mod instances {
    pub fn get_aux_work_tid() -> Option<usize> {
        None
    }
}

pub mod sspa {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    pub struct SspaPool;
    impl SspaPool {
        pub fn new(_: usize, _: usize, _: usize) -> Option<Self> {
            Some(Self)
        }
        pub fn alloc(&self, _: usize) -> Option<NonNull<c_void>> {
            None
        }
        pub fn free(&self, _: isize, _: NonNull<c_void>) -> bool {
            false
        }
    }
}

pub mod typed {
    use crate::model::alloc_block;
    use std::ffi::c_void;
    use std::ptr::NonNull;

    #[expect(non_camel_case_types, reason = "the shipped names")]
    #[derive(Clone, Copy)]
    pub enum ErtsAlcType {
        MISC_AUX_WORK,
        MISC_AUX_WORK_Q,
        THR_Q_EL,
    }
    /// With the atomics of the model.
    pub const THR_Q_EL_SL_SIZE: usize = 32;

    pub fn erts_alloc(_: ErtsAlcType, size: usize) -> NonNull<c_void> {
        NonNull::new(alloc_block(size)).expect("a block")
    }
    pub fn erts_alloc_fnf(kind: ErtsAlcType, size: usize) -> Result<NonNull<c_void>, ()> {
        Ok(erts_alloc(kind, size))
    }
    pub fn erts_alloc_enomem(_: ErtsAlcType, size: usize) -> ! {
        panic!("no block of {size} bytes")
    }
    pub fn erts_free(_: ErtsAlcType, _: NonNull<u8>) {}
    pub fn init_thr_q_element_alloc(_: usize, _: usize) -> bool {
        true
    }
    pub fn thr_q_element_alloc(size: usize) -> NonNull<c_void> {
        erts_alloc(ErtsAlcType::THR_Q_EL, size)
    }
    pub fn thr_q_element_free(_: NonNull<u8>) {}
}

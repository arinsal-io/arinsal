//! Memory that faults when it is read past an end.

/// A multiple of every page size.
const PAGE: usize = 16384;

/// A page of words between two that cannot be read.
pub fn guarded_page() -> &'static mut [u64] {
    // SAFETY: a new private mapping.
    let pages = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            3 * PAGE,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(pages, libc::MAP_FAILED);
    let page = pages.wrapping_byte_add(PAGE);
    // SAFETY: the second page of the new mapping.
    let result = unsafe { libc::mprotect(page, PAGE, libc::PROT_READ | libc::PROT_WRITE) };
    assert_eq!(result, 0);
    // SAFETY: the page is readable, writable, zeroed, and stays mapped; nothing else has it.
    unsafe { std::slice::from_raw_parts_mut(page.cast(), PAGE / 8) }
}

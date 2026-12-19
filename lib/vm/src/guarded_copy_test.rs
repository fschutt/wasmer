use super::*;

#[test]
fn copies_every_length() {
    for len in [0usize, 1, 7, 15, 16, 17, 31, 4097, 70_000] {
        let src: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
        let mut dst = vec![0u8; len];
        let r = unsafe { guarded_copy(dst.as_mut_ptr(), src.as_ptr(), len) };
        assert_eq!(r, Ok(()), "length {len}");
        assert_eq!(dst, src, "length {len}");
    }
}

#[cfg(unix)]
mod faults {
    use super::*;
    use crate::MemObject;

    /// Two host pages of a memory object mapped shared; the object then
    /// shrinks to one page, so the second page raises SIGBUS.
    struct Truncated {
        at: *mut u8,
        page: usize,
        _object: MemObject,
    }

    impl Truncated {
        fn new() -> Self {
            let page = region::page::size();
            let object = MemObject::new(2 * page).unwrap();
            let at = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    2 * page,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    object.raw_fd(),
                    0,
                )
            };
            assert_ne!(at, libc::MAP_FAILED);
            let at = at as *mut u8;
            unsafe { at.write_bytes(0x5a, 2 * page) };
            object.set_len(page).unwrap();
            Self {
                at,
                page,
                _object: object,
            }
        }
    }

    impl Drop for Truncated {
        fn drop(&mut self) {
            unsafe { libc::munmap(self.at as *mut libc::c_void, 2 * self.page) };
        }
    }

    #[test]
    fn a_read_past_the_end_of_a_truncated_object_fails() {
        if !SUPPORTED {
            return;
        }
        let t = Truncated::new();
        let mut buf = vec![0u8; 2 * t.page];
        let ok = unsafe { guarded_copy(buf.as_mut_ptr(), t.at, t.page) };
        assert_eq!(ok, Ok(()));
        assert!(buf[..t.page].iter().all(|&b| b == 0x5a));
        let r = unsafe { guarded_copy(buf.as_mut_ptr(), t.at.add(t.page - 8), 16) };
        assert_eq!(r, Err(CopyFault));
        // The handler is still in place: a second fault is caught too.
        let r = unsafe { guarded_copy(buf.as_mut_ptr(), t.at.add(t.page), 1) };
        assert_eq!(r, Err(CopyFault));
    }

    #[test]
    fn a_write_past_the_end_of_a_truncated_object_fails() {
        if !SUPPORTED {
            return;
        }
        let t = Truncated::new();
        let src = vec![1u8; 64];
        let r = unsafe { guarded_copy(t.at.add(t.page + 100), src.as_ptr(), 64) };
        assert_eq!(r, Err(CopyFault));
        let r = unsafe { guarded_copy(t.at.add(100), src.as_ptr(), 64) };
        assert_eq!(r, Ok(()));
    }

    #[test]
    fn a_read_of_an_inaccessible_page_fails() {
        if !SUPPORTED {
            return;
        }
        let page = region::page::size();
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                page,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(at, libc::MAP_FAILED);
        let mut buf = [0u8; 32];
        let r = unsafe { guarded_copy(buf.as_mut_ptr(), at as *const u8, 32) };
        unsafe { libc::munmap(at, page) };
        assert_eq!(r, Err(CopyFault));
    }

    #[test]
    fn pages_that_fault_are_reported_and_the_rest_copied() {
        if !SUPPORTED {
            return;
        }
        let t = Truncated::new();
        let mut buf = vec![0u8; 2 * t.page];
        let faulted = unsafe { guarded_copy_pages(buf.as_mut_ptr(), t.at, 2 * t.page, t.page) };
        assert_eq!(faulted, vec![t.page]);
        assert!(buf[..t.page].iter().all(|&b| b == 0x5a));
    }
}

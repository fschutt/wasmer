// This file contains code from external sources.
// Attributions: https://github.com/wasmerio/wasmer/blob/main/docs/ATTRIBUTIONS.md

//! Low-level abstraction for allocating and managing zero-filled pages
//! of memory.

use more_asserts::assert_le;
use std::io;
use std::ptr;
use std::slice;

/// A simple struct consisting of a page-aligned pointer to page-aligned
/// and initially-zeroed memory and a length.
#[derive(Debug)]
pub struct Mmap {
    // Note that this is stored as a `usize` instead of a `*const` or `*mut`
    // pointer to allow this structure to be natively `Send` and `Sync` without
    // `unsafe impl`. This type is sendable across threads and shareable since
    // the coordination all happens at the OS layer.
    ptr: usize,
    total_size: usize,
    accessible_size: usize,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    sync_on_drop: bool,
}

/// The type of mmap to create
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MmapType {
    /// The memory is private to the process and not shared with other processes.
    Private,
    /// The memory is shared with other processes. This is only supported on Unix.
    /// When the memory is flushed it will update the file data.
    Shared,
}

impl Mmap {
    /// Construct a new empty instance of `Mmap`.
    pub fn new() -> Self {
        // Rust's slices require non-null pointers, even when empty. `Vec`
        // contains code to create a non-null dangling pointer value when
        // constructed empty, so we reuse that here.
        let empty = Vec::<u8>::new();
        Self {
            ptr: empty.as_ptr() as usize,
            total_size: 0,
            accessible_size: 0,
            sync_on_drop: false,
        }
    }

    /// Create a new `Mmap` pointing to at least `size` bytes of page-aligned accessible memory.
    pub fn with_at_least(size: usize, hint_huge_pages: bool) -> Result<Self, String> {
        let page_size = region::page::size();
        let rounded_size = size.next_multiple_of(page_size);
        Self::accessible_reserved(
            rounded_size,
            rounded_size,
            None,
            MmapType::Private,
            hint_huge_pages,
        )
    }

    /// Create a new `Mmap` pointing to `accessible_size` bytes of page-aligned accessible memory,
    /// within a reserved mapping of `mapping_size` bytes. `accessible_size` and `mapping_size`
    /// must be native page-size multiples.
    #[cfg(not(target_os = "windows"))]
    pub fn accessible_reserved(
        mut accessible_size: usize,
        mapping_size: usize,
        mut backing_file: Option<std::path::PathBuf>,
        memory_type: MmapType,
        hint_huge_pages: bool,
    ) -> Result<Self, String> {
        use std::os::fd::IntoRawFd;

        let page_size = region::page::size();
        assert_le!(accessible_size, mapping_size);
        assert_eq!(mapping_size & (page_size - 1), 0);
        assert_eq!(accessible_size & (page_size - 1), 0);

        // Mmap may return EINVAL if the size is zero, so just
        // special-case that.
        if mapping_size == 0 {
            return Ok(Self::new());
        }

        // If there is a backing file, resize the file so that its at least
        // `mapping_size` bytes.
        let mut memory_fd = -1;
        if let Some(backing_file_path) = &mut backing_file {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&backing_file_path)
                .map_err(|e| e.to_string())?;

            let mut backing_file_accessible = backing_file_path.clone();
            backing_file_accessible.set_extension("accessible");

            let len = file.metadata().map_err(|e| e.to_string())?.len() as usize;
            if len < mapping_size {
                std::fs::write(&backing_file_accessible, format!("{len}").as_bytes()).ok();

                file.set_len(mapping_size as u64)
                    .map_err(|e| e.to_string())?;
            }

            if backing_file_accessible.exists() {
                let accessible = std::fs::read_to_string(&backing_file_accessible)
                    .map_err(|e| e.to_string())?
                    .parse::<usize>()
                    .map_err(|e| e.to_string())?;
                accessible_size = accessible_size.max(accessible);
            } else {
                accessible_size = accessible_size.max(len);
            }

            accessible_size = accessible_size.min(mapping_size);
            memory_fd = file.into_raw_fd();
        }

        // Compute the flags
        let mut flags = match memory_fd {
            fd if fd < 0 => libc::MAP_ANON,
            _ => libc::MAP_FILE,
        };
        flags |= match memory_type {
            MmapType::Private => libc::MAP_PRIVATE,
            MmapType::Shared => libc::MAP_SHARED,
        };

        Ok(if accessible_size == mapping_size {
            // Allocate a single read-write region at once.
            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    mapping_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    flags,
                    memory_fd,
                    0,
                )
            };
            if ptr as isize == -1_isize {
                return Err(io::Error::last_os_error().to_string());
            }

            if hint_huge_pages {
                advise_huge_pages(ptr, mapping_size);
            }

            Self {
                ptr: ptr as usize,
                total_size: mapping_size,
                accessible_size,
                sync_on_drop: memory_fd != -1 && memory_type == MmapType::Shared,
            }
        } else {
            // Reserve the mapping size.
            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    mapping_size,
                    libc::PROT_NONE,
                    flags,
                    memory_fd,
                    0,
                )
            };
            if ptr as isize == -1_isize {
                return Err(io::Error::last_os_error().to_string());
            }

            if hint_huge_pages {
                advise_huge_pages(ptr, mapping_size);
            }

            let mut result = Self {
                ptr: ptr as usize,
                total_size: mapping_size,
                accessible_size,
                sync_on_drop: memory_fd != -1 && memory_type == MmapType::Shared,
            };

            if accessible_size != 0 {
                // Commit the accessible size.
                result.make_accessible(0, accessible_size)?;
            }

            result
        })
    }

    /// Create a new `Mmap` pointing to `accessible_size` bytes of page-aligned accessible memory,
    /// within a reserved mapping of `mapping_size` bytes. `accessible_size` and `mapping_size`
    /// must be native page-size multiples.
    #[cfg(target_os = "windows")]
    pub fn accessible_reserved(
        accessible_size: usize,
        mapping_size: usize,
        _backing_file: Option<std::path::PathBuf>,
        _memory_type: MmapType,
        _hint_huge_pages: bool,
    ) -> Result<Self, String> {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc,
        };

        let page_size = region::page::size();
        assert_le!(accessible_size, mapping_size);
        assert_eq!(mapping_size & (page_size - 1), 0);
        assert_eq!(accessible_size & (page_size - 1), 0);

        // VirtualAlloc may return ERROR_INVALID_PARAMETER if the size is zero,
        // so just special-case that.
        if mapping_size == 0 {
            return Ok(Self::new());
        }

        Ok(if accessible_size == mapping_size {
            // Allocate a single read-write region at once.
            let ptr = unsafe {
                VirtualAlloc(
                    ptr::null_mut(),
                    mapping_size,
                    MEM_RESERVE | MEM_COMMIT,
                    PAGE_READWRITE,
                )
            };
            if ptr.is_null() {
                return Err(io::Error::last_os_error().to_string());
            }

            Self {
                ptr: ptr as usize,
                total_size: mapping_size,
                accessible_size,
                sync_on_drop: false,
            }
        } else {
            // Reserve the mapping size.
            let ptr =
                unsafe { VirtualAlloc(ptr::null_mut(), mapping_size, MEM_RESERVE, PAGE_NOACCESS) };
            if ptr.is_null() {
                return Err(io::Error::last_os_error().to_string());
            }

            let mut result = Self {
                ptr: ptr as usize,
                total_size: mapping_size,
                accessible_size,
                sync_on_drop: false,
            };

            if accessible_size != 0 {
                // Commit the accessible size.
                result.make_accessible(0, accessible_size)?;
            }

            result
        })
    }

    /// Make the memory starting at `start` and extending for `len` bytes accessible.
    /// `start` and `len` must be native page-size multiples and describe a range within
    /// `self`'s reserved memory.
    #[cfg(not(target_os = "windows"))]
    pub fn make_accessible(&mut self, start: usize, len: usize) -> Result<(), String> {
        let page_size = region::page::size();
        assert_eq!(start & (page_size - 1), 0);
        assert_eq!(len & (page_size - 1), 0);
        assert_le!(len, self.total_size);
        assert_le!(start, self.total_size - len);

        // Commit the accessible size.
        let ptr = self.ptr as *const u8;
        unsafe { region::protect(ptr.add(start), len, region::Protection::READ_WRITE) }
            .map_err(|e| e.to_string())
    }

    /// Make the memory starting at `start` and extending for `len` bytes accessible.
    /// `start` and `len` must be native page-size multiples and describe a range within
    /// `self`'s reserved memory.
    #[cfg(target_os = "windows")]
    pub fn make_accessible(&mut self, start: usize, len: usize) -> Result<(), String> {
        use std::ffi::c_void;
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_READWRITE, VirtualAlloc};
        let page_size = region::page::size();
        assert_eq!(start & (page_size - 1), 0);
        assert_eq!(len & (page_size - 1), 0);
        assert_le!(len, self.len());
        assert_le!(start, self.len() - len);

        // Commit the accessible size.
        let ptr = self.ptr as *const u8;
        if unsafe {
            VirtualAlloc(
                ptr.add(start) as *mut c_void,
                len,
                MEM_COMMIT,
                PAGE_READWRITE,
            )
        }
        .is_null()
        {
            return Err(io::Error::last_os_error().to_string());
        }

        Ok(())
    }

    /// Return the allocated memory as a slice of u8.
    pub fn as_slice(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr as *const u8, self.total_size) }
    }

    /// Return the allocated memory as a slice of u8.
    pub fn as_slice_accessible(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr as *const u8, self.accessible_size) }
    }

    /// Return the allocated memory as a slice of u8.
    pub fn as_slice_arbitary(&self, size: usize) -> &[u8] {
        let size = usize::min(size, self.total_size);
        unsafe { slice::from_raw_parts(self.ptr as *const u8, size) }
    }

    /// Return the allocated memory as a mutable slice of u8.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.ptr as *mut u8, self.total_size) }
    }

    /// Return the allocated memory as a mutable slice of u8.
    pub fn as_mut_slice_accessible(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.ptr as *mut u8, self.accessible_size) }
    }

    /// Return the allocated memory as a mutable slice of u8.
    pub fn as_mut_slice_arbitrary(&mut self, size: usize) -> &mut [u8] {
        let size = usize::min(size, self.total_size);
        unsafe { slice::from_raw_parts_mut(self.ptr as *mut u8, size) }
    }

    /// Return the allocated memory as a pointer to u8.
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr as *const u8
    }

    /// Return the allocated memory as a mutable pointer to u8.
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr as *mut u8
    }

    /// Return the length of the allocated memory.
    pub fn len(&self) -> usize {
        self.total_size
    }

    /// Return whether any memory has been allocated.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Duplicate in a new memory mapping.
    #[deprecated = "use `copy` instead"]
    pub fn duplicate(&self, size_hint: Option<usize>) -> Result<Self, String> {
        self.copy(size_hint)
    }

    /// Duplicate in a new memory mapping.
    pub fn copy(&self, size_hint: Option<usize>) -> Result<Self, String> {
        let mut new = self.reserve_like(size_hint)?;
        let copy_size = new.accessible_size;
        copy_gaps(
            self.as_slice_arbitary(copy_size),
            new.as_mut_slice_arbitrary(copy_size),
            &[],
        );
        Ok(new)
    }

    /// A new reservation of the same size, with at least as many accessible
    /// bytes as this one (or `size_hint`, if larger), all zero.
    pub(crate) fn reserve_like(&self, size_hint: Option<usize>) -> Result<Self, String> {
        // NOTE: accessible_size != used size as the value is not
        //       automatically updated when the pre-provisioned space is used
        let mut copy_size = self.accessible_size;
        if let Some(size_hint) = size_hint {
            copy_size = usize::max(copy_size, size_hint);
        }
        Self::accessible_reserved(copy_size, self.total_size, None, MmapType::Private, true)
    }

    /// Map `len` bytes of `object`, from `object_offset` on, over the bytes
    /// `start..start + len` of this mapping (`MAP_FIXED`, shared or
    /// private). With `accessible` false the pages are mapped `PROT_NONE`.
    /// All offsets and lengths must be host page multiples.
    #[cfg(unix)]
    pub(crate) fn map_object_fixed(
        &mut self,
        start: usize,
        len: usize,
        object: &crate::mem_object::MemObject,
        object_offset: usize,
        sharing: crate::mem_object::Sharing,
        accessible: bool,
    ) -> Result<(), String> {
        self.check_fixed_range(start, len)?;
        // An object that may shrink (a file) may be mapped past its end, as
        // `mmap` allows; those pages fault until the file reaches them.
        if object_offset % region::page::size() != 0
            || object_offset
                .checked_add(len)
                .is_none_or(|end| end > object.len() && !object.may_shrink())
        {
            return Err(format!(
                "the object range {object_offset:#x}+{len:#x} is unaligned or beyond the object"
            ));
        }
        let offset = libc::off_t::try_from(object_offset).map_err(|e| e.to_string())?;
        let flags = match sharing {
            crate::mem_object::Sharing::Shared => libc::MAP_SHARED,
            crate::mem_object::Sharing::Private => libc::MAP_PRIVATE,
        };
        // A shared mapping of a file opened read-only can only be read:
        // writes to it fault (a trap in wasm code, an error in the engine).
        let read_only = object.read_only() && sharing == crate::mem_object::Sharing::Shared;
        self.map_fixed(
            start,
            len,
            flags | libc::MAP_FIXED,
            object.raw_fd(),
            offset,
            accessible,
            read_only,
        )
    }

    /// Replace the bytes `start..start + len` with fresh private zero pages.
    #[cfg(unix)]
    pub(crate) fn map_anon_fixed(
        &mut self,
        start: usize,
        len: usize,
        accessible: bool,
    ) -> Result<(), String> {
        self.check_fixed_range(start, len)?;
        self.map_fixed(
            start,
            len,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
            -1,
            0,
            accessible,
            false,
        )
    }

    #[cfg(unix)]
    fn check_fixed_range(&self, start: usize, len: usize) -> Result<(), String> {
        let page_size = region::page::size();
        if start % page_size != 0 || len % page_size != 0 || len == 0 {
            return Err(format!(
                "the range {start:#x}+{len:#x} is not aligned to the host page size {page_size:#x}"
            ));
        }
        if start
            .checked_add(len)
            .is_none_or(|end| end > self.total_size)
        {
            return Err("the range is beyond the mapping".to_string());
        }
        Ok(())
    }

    #[cfg(unix)]
    fn map_fixed(
        &mut self,
        start: usize,
        len: usize,
        flags: libc::c_int,
        fd: libc::c_int,
        offset: libc::off_t,
        accessible: bool,
        read_only: bool,
    ) -> Result<(), String> {
        let want = (self.ptr + start) as *mut libc::c_void;
        let prot = match (accessible, read_only) {
            (true, false) => libc::PROT_READ | libc::PROT_WRITE,
            (true, true) => libc::PROT_READ,
            (false, _) => libc::PROT_NONE,
        };
        let got = unsafe { libc::mmap(want, len, prot, flags, fd, offset) };
        if got == libc::MAP_FAILED {
            return Err(io::Error::last_os_error().to_string());
        }
        assert_eq!(got, want, "MAP_FIXED returned another address");
        if fd >= 0 {
            // Object pages get huge pages where the host allows them for
            // shmem (shmem_enabled=advise); a hint only.
            advise_huge_pages(got, len);
        }
        Ok(())
    }
}

/// Copy `src` into `dst` (same length) except the `(start, len)` ranges in
/// `skip`, which are sorted and disjoint. Ranges past the end are cut. `dst`
/// is fresh, all zero: pages of zeros are not written, so memory that the
/// program never used costs the copy nothing.
pub(crate) fn copy_gaps(src: &[u8], dst: &mut [u8], skip: &[(usize, usize)]) {
    debug_assert_eq!(src.len(), dst.len());
    let end = src.len();
    let mut at = 0;
    for &(start, len) in skip {
        let start = start.min(end);
        if start > at {
            copy_used(&src[at..start], &mut dst[at..start]);
        }
        at = at.max(start.saturating_add(len).min(end));
    }
    if at < end {
        copy_used(&src[at..end], &mut dst[at..end]);
    }
}

pub(crate) fn is_zero(bytes: &[u8]) -> bool {
    // SAFETY: any bit pattern is a valid u128.
    let (head, mid, tail) = unsafe { bytes.align_to::<u128>() };
    head.iter().all(|&b| b == 0) && mid.iter().all(|&w| w == 0) && tail.iter().all(|&b| b == 0)
}

/// Copy the pages of `src` that hold a byte other than zero.
fn copy_used(src: &[u8], dst: &mut [u8]) {
    const PAGE: usize = 4096;
    for (from, to) in src.chunks(PAGE).zip(dst.chunks_mut(PAGE)) {
        if !is_zero(from) {
            to.copy_from_slice(from);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn advise_huge_pages(ptr: *mut libc::c_void, len: usize) {
    #[cfg(target_os = "linux")]
    unsafe {
        // This is only a hint; allocation must still succeed if huge pages are unavailable.
        let _ = libc::madvise(ptr, len, libc::MADV_HUGEPAGE);
    }

    // The system call is unavailable on macOS system.
    #[cfg(not(target_os = "linux"))]
    let _ = (ptr, len);
}

impl Drop for Mmap {
    #[cfg(not(target_os = "windows"))]
    fn drop(&mut self) {
        if self.total_size != 0 {
            if self.sync_on_drop {
                let r = unsafe {
                    libc::msync(
                        self.ptr as *mut libc::c_void,
                        self.total_size,
                        libc::MS_SYNC | libc::MS_INVALIDATE,
                    )
                };
                assert_eq!(r, 0, "msync failed: {}", io::Error::last_os_error());
            }
            let r = unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.total_size) };
            assert_eq!(r, 0, "munmap failed: {}", io::Error::last_os_error());
        }
    }

    #[cfg(target_os = "windows")]
    fn drop(&mut self) {
        if !self.is_empty() {
            use std::ffi::c_void;
            use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
            let r = unsafe { VirtualFree(self.ptr as *mut c_void, 0, MEM_RELEASE) };
            assert_ne!(r, 0);
        }
    }
}

fn _assert() {
    fn _assert_send_sync<T: Send + Sync>() {}
    _assert_send_sync::<Mmap>();
}

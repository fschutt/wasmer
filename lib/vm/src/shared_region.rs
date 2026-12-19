//! Host shared objects that back page ranges of a linear memory.
//!
//! A WASIX `mmap(MAP_SHARED)` lives inside linear memory. `fork` copies
//! linear memory, so without help the parent and the child each end up
//! with a private copy of the mapping. A [`SharedRegion`] is a host
//! shared-memory object (a memfd on Linux, an unlinked `shm_open` object
//! on the other Unix hosts) that is mapped with `MAP_FIXED | MAP_SHARED`
//! over the guest pages, at the same guest offset in every memory that
//! holds it. The fork copy maps it again instead of copying its bytes,
//! so both processes see the same physical pages.

use std::any::Any;
use std::fmt;
use std::sync::{Arc, Mutex};

/// The most shared ranges one linear memory holds. Each new range holds
/// a host file descriptor and splits the host mapping, so `share_range`
/// fails past this count instead of running the host out of either.
pub const MAX_SHARED_RANGES: usize = 4096;

/// A host shared-memory object, mapped into one or more linear memories.
pub struct SharedRegion {
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
    len: usize,
    /// One object of the embedder's choice, created on first use and
    /// dropped with the region (WASIX keeps the futex waiters of the
    /// region's words here).
    attachment: Mutex<Option<Arc<dyn Any + Send + Sync>>>,
}

impl fmt::Debug for SharedRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("SharedRegion");
        #[cfg(unix)]
        d.field("fd", &self.fd);
        d.field("len", &self.len).finish_non_exhaustive()
    }
}

impl SharedRegion {
    /// Create a zero-filled host shared object of `len` bytes.
    #[cfg(unix)]
    pub fn new(len: usize) -> Result<Self, String> {
        let fd =
            create_fd(len).map_err(|e| format!("cannot create a shared memory object: {e}"))?;
        Ok(Self {
            fd,
            len,
            attachment: Mutex::new(None),
        })
    }

    /// Shared regions need a Unix host.
    #[cfg(not(unix))]
    pub fn new(_len: usize) -> Result<Self, String> {
        Err("shared page ranges need a Unix host".to_string())
    }

    /// The size of the object in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the object has no bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The host file descriptor of the object.
    #[cfg(unix)]
    pub(crate) fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.fd.as_raw_fd()
    }

    /// The object of type `T` attached to this region, created with
    /// `T::default()` on first use. `None` when another type was
    /// attached first.
    pub fn attachment<T: Any + Send + Sync + Default>(&self) -> Option<Arc<T>> {
        let mut slot = self.attachment.lock().unwrap();
        let any = slot
            .get_or_insert_with(|| Arc::new(T::default()) as Arc<dyn Any + Send + Sync>)
            .clone();
        any.downcast::<T>().ok()
    }
}

/// A page range of one linear memory that is backed by a [`SharedRegion`].
#[derive(Debug, Clone)]
pub struct SharedMapping {
    /// The guest offset of the first byte.
    pub start: usize,
    /// The length in bytes, a multiple of the host page size.
    pub len: usize,
    /// The host object.
    pub region: Arc<SharedRegion>,
    /// The offset in the host object that `start` maps.
    pub region_offset: usize,
}

impl SharedMapping {
    /// One past the last guest byte.
    pub fn end(&self) -> usize {
        self.start + self.len
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn create_fd(len: usize) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let raw = unsafe { libc::memfd_create(c"wasmer-shared-range".as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
    set_len(&fd, len)?;
    Ok(fd)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn create_fd(len: usize) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::os::fd::FromRawFd;
    // shm_open needs a name; it is unlinked at once, so only the
    // descriptor keeps the object. macOS allows 31 bytes.
    for _ in 0..64 {
        let nonce = RandomState::new().build_hasher().finish();
        let name = format!(
            "/wsm{:x}-{:012x}",
            std::process::id(),
            nonce & 0xffff_ffff_ffff
        );
        let cname = std::ffi::CString::new(name).expect("the name has no NUL");
        // No cast on the mode: macOS declares shm_open variadic (the
        // literal goes as an int), the BSDs take a mode_t.
        let raw = unsafe {
            libc::shm_open(
                cname.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
        };
        if raw < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return Err(err);
        }
        unsafe { libc::shm_unlink(cname.as_ptr()) };
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
        set_len(&fd, len)?;
        return Ok(fd);
    }
    Err(std::io::Error::from_raw_os_error(libc::EEXIST))
}

#[cfg(unix)]
fn set_len(fd: &std::os::fd::OwnedFd, len: usize) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let len =
        libc::off_t::try_from(len).map_err(|_| std::io::Error::from_raw_os_error(libc::EFBIG))?;
    if unsafe { libc::ftruncate(fd.as_raw_fd(), len) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[path = "shared_region_test.rs"]
mod tests;

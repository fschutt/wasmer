//! Host memory objects that back linear memory.
//!
//! A linear memory is a reservation of host address space. By default its
//! bytes are anonymous private pages ([`MemoryBacking::Anonymous`]). With
//! [`MemoryBacking::Object`] they live in a host memory object instead (a
//! memfd on Linux, an unlinked `shm_open` object on the other Unix hosts),
//! mapped over the reservation. Further objects can be mapped over parts of
//! a memory as [`Segment`]s, shared (`MAP_SHARED`) or copy-on-write
//! (`MAP_PRIVATE`). That is what WASIX `mmap` and a copy-on-write `fork`
//! are built on: an object can be mapped into several memories at once.

use std::any::Any;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// What backs the bytes of a linear memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MemoryBacking {
    /// Anonymous private pages (the classic layout).
    #[default]
    Anonymous,
    /// A host memory object mapped over the whole reservation. Needs a Unix
    /// host; elsewhere a memory asked for this falls back to `Anonymous`
    /// and says so through `LinearMemory::backing`.
    Object,
}

impl MemoryBacking {
    /// The backing this host can give for a request.
    pub fn effective(self) -> Self {
        if cfg!(unix) { self } else { Self::Anonymous }
    }
}

/// How a segment maps its object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sharing {
    /// `MAP_SHARED`: writes go to the object and every mapping sees them.
    Shared,
    /// `MAP_PRIVATE`: copy-on-write; writes stay in this memory.
    Private,
}

/// The most segments one linear memory holds. Each splits a host mapping
/// (and a new object holds a descriptor), so mapping fails past this count
/// instead of running the host out of either.
pub const MAX_SEGMENTS: usize = 4096;

/// A host memory object.
pub struct MemObject {
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
    len: AtomicUsize,
    /// Someone other than the engine can shrink the object (a host file,
    /// or an object a guest holds a descriptor of): a mapping of it can
    /// fault past the new end.
    may_shrink: AtomicBool,
    /// The descriptor is open for reading only (a file): shared mappings
    /// of it can only be read.
    read_only: bool,
    /// One object of the embedder's choice, created on first use and
    /// dropped with the object (WASIX keeps the futex waiters of the
    /// object's words here).
    attachment: Mutex<Option<Arc<dyn Any + Send + Sync>>>,
}

impl fmt::Debug for MemObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("MemObject");
        #[cfg(unix)]
        d.field("fd", &self.fd);
        d.field("len", &self.len()).finish_non_exhaustive()
    }
}

impl MemObject {
    /// Create a zero-filled object of `len` bytes. The object is sparse:
    /// pages cost memory only once they are written.
    #[cfg(unix)]
    pub fn new(len: usize) -> Result<Self, String> {
        let fd = create_fd().map_err(|e| format!("cannot create a memory object: {e}"))?;
        let object = Self {
            fd,
            len: AtomicUsize::new(0),
            may_shrink: AtomicBool::new(false),
            read_only: false,
            attachment: Mutex::new(None),
        };
        object.set_len(len)?;
        Ok(object)
    }

    /// An object for an open host file (or any descriptor that `mmap`
    /// takes). Its size is the file's size now; the file may shrink later,
    /// so the object counts as [`MemObject::may_shrink`]. Without
    /// `writable`, or when the descriptor is open for reading only, shared
    /// mappings of it can only be read.
    #[cfg(unix)]
    pub fn from_fd(fd: std::os::fd::OwnedFd, writable: bool) -> Result<Self, String> {
        use std::os::fd::AsRawFd;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(format!(
                "cannot read the size of a file: {}",
                std::io::Error::last_os_error()
            ));
        }
        let len = usize::try_from(st.st_size).map_err(|e| e.to_string())?;
        let mode = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if mode < 0 {
            return Err(format!(
                "cannot read the mode of a file: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self {
            fd,
            len: AtomicUsize::new(len),
            may_shrink: AtomicBool::new(true),
            read_only: !writable || mode & libc::O_ACCMODE == libc::O_RDONLY,
            attachment: Mutex::new(None),
        })
    }

    /// Objects for host files need a Unix host.
    #[cfg(not(unix))]
    pub fn from_fd(_fd: std::convert::Infallible, _writable: bool) -> Result<Self, String> {
        Err("memory objects need a Unix host".to_string())
    }

    /// Whether something other than the engine can shrink the object, so
    /// that a mapping of it can fault ([`crate::guarded_copy`]).
    pub fn may_shrink(&self) -> bool {
        self.may_shrink.load(Ordering::Acquire)
    }

    /// The device and inode of the object: the same for every descriptor of
    /// one file.
    #[cfg(unix)]
    #[allow(trivial_numeric_casts, reason = "`dev_t` is an i32 on macOS")]
    pub fn identity(&self) -> std::io::Result<(u64, u64)> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(self.raw_fd(), &mut st) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((st.st_dev as u64, st.st_ino as u64))
    }

    /// Whether shared mappings of the object can only be read.
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Whether the object can shrink under its mappings; the caller knows who
    /// else holds it. A mapping behind its end can fault all the same.
    pub fn set_may_shrink(&self, may: bool) {
        self.may_shrink.store(may, Ordering::Release);
    }

    /// A new descriptor of the object, for a guest that opens it as a file.
    #[cfg(unix)]
    pub fn try_clone_fd(&self) -> std::io::Result<std::os::fd::OwnedFd> {
        self.fd.try_clone()
    }

    /// Memory objects need a Unix host.
    #[cfg(not(unix))]
    pub fn new(_len: usize) -> Result<Self, String> {
        Err("memory objects need a Unix host".to_string())
    }

    /// The size of the object in bytes.
    pub fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    /// Whether the object has no bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Resize the object. New bytes read as zero.
    #[cfg(unix)]
    pub fn set_len(&self, len: usize) -> Result<(), String> {
        use std::os::fd::AsRawFd;
        let off = libc::off_t::try_from(len).map_err(|e| e.to_string())?;
        if unsafe { libc::ftruncate(self.fd.as_raw_fd(), off) } != 0 {
            return Err(format!(
                "cannot resize a memory object to {len:#x} bytes: {}",
                std::io::Error::last_os_error()
            ));
        }
        self.len.store(len, Ordering::Release);
        Ok(())
    }

    /// Memory objects need a Unix host.
    #[cfg(not(unix))]
    pub fn set_len(&self, _len: usize) -> Result<(), String> {
        Err("memory objects need a Unix host".to_string())
    }

    /// Make the bytes `offset..offset + len` read as zero again and give
    /// their memory back to the host. Mappings of the object see the zeros.
    #[cfg(unix)]
    pub fn zero(&self, offset: usize, len: usize) -> Result<(), String> {
        if offset.checked_add(len).is_none_or(|end| end > self.len()) {
            return Err("the range is beyond the memory object".to_string());
        }
        if len == 0 {
            return Ok(());
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::fd::AsRawFd;
            let r = unsafe {
                libc::fallocate(
                    self.fd.as_raw_fd(),
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    offset as libc::off_t,
                    len as libc::off_t,
                )
            };
            if r == 0 {
                return Ok(());
            }
        }
        // No hole punching (or it failed): write the zeros.
        self.window(offset, len, |at| unsafe { std::ptr::write_bytes(at, 0, len) })
    }

    /// Map the bytes `offset..offset + len` for the time of `f`, which gets
    /// the address of the first one. Shared memory objects of macOS take no
    /// `pwrite`, a mapping works everywhere.
    #[cfg(unix)]
    fn window(&self, offset: usize, len: usize, f: impl FnOnce(*mut u8)) -> Result<(), String> {
        let page = region::page::size();
        let start = offset - offset % page;
        let span = (offset + len - start).next_multiple_of(page);
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                span,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                self.raw_fd(),
                start as libc::off_t,
            )
        };
        if at == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // SAFETY: `f` stays inside `offset..offset + len`, which is mapped.
        f(unsafe { (at as *mut u8).add(offset - start) });
        unsafe { libc::munmap(at, span) };
        Ok(())
    }

    /// Memory objects need a Unix host.
    #[cfg(not(unix))]
    pub fn zero(&self, _offset: usize, _len: usize) -> Result<(), String> {
        Err("memory objects need a Unix host".to_string())
    }

    /// Write `bytes` into the object at `offset`; its mappings see them. Not
    /// for objects that may shrink.
    #[cfg(unix)]
    pub fn write_at(&self, offset: usize, bytes: &[u8]) -> Result<(), String> {
        if offset
            .checked_add(bytes.len())
            .is_none_or(|end| end > self.len())
        {
            return Err("the write is beyond the memory object".to_string());
        }
        if self.may_shrink() {
            return Err("the object may shrink during the write".to_string());
        }
        if bytes.is_empty() {
            return Ok(());
        }
        self.window(offset, bytes.len(), |at| unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len())
        })
    }

    /// Memory objects need a Unix host.
    #[cfg(not(unix))]
    pub fn write_at(&self, _offset: usize, _bytes: &[u8]) -> Result<(), String> {
        Err("memory objects need a Unix host".to_string())
    }

    /// The host file descriptor of the object.
    #[cfg(unix)]
    pub(crate) fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.fd.as_raw_fd()
    }

    /// The object of type `T` attached to this object, created with
    /// `T::default()` on first use. `None` when another type was attached
    /// first.
    pub fn attachment<T: Any + Send + Sync + Default>(&self) -> Option<Arc<T>> {
        let mut slot = self.attachment.lock().unwrap();
        let any = slot
            .get_or_insert_with(|| Arc::new(T::default()) as Arc<dyn Any + Send + Sync>)
            .clone();
        any.downcast::<T>().ok()
    }

    /// Attach `value`, which other objects may share: two descriptors of
    /// one file have an object each and one attachment. Without effect when
    /// something is attached already.
    pub fn attach<T: Any + Send + Sync>(&self, value: Arc<T>) {
        self.attachment.lock().unwrap().get_or_insert(value);
    }
}

/// A page range of one linear memory that maps a [`MemObject`] over what
/// is otherwise there.
#[derive(Debug, Clone)]
pub struct Segment {
    /// The guest offset of the first byte.
    pub start: usize,
    /// The length in bytes, a multiple of the host page size.
    pub len: usize,
    /// The host object.
    pub object: Arc<MemObject>,
    /// The offset in the object that `start` maps.
    pub object_offset: usize,
    /// Shared or copy-on-write.
    pub sharing: Sharing,
}

impl Segment {
    /// One past the last guest byte.
    pub fn end(&self) -> usize {
        self.start + self.len
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn create_fd() -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let raw = unsafe { libc::memfd_create(c"wasmer-memory".as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) })
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn create_fd() -> std::io::Result<std::os::fd::OwnedFd> {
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
        return Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) });
    }
    Err(std::io::Error::from_raw_os_error(libc::EEXIST))
}

#[cfg(all(test, unix))]
#[path = "mem_object_test.rs"]
mod tests;

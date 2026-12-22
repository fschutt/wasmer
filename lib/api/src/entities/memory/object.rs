//! Host memory objects that can be mapped into linear memories.

use std::fmt;
#[cfg(feature = "sys")]
use std::sync::Arc;

use wasmer_types::MemoryError;

/// How a memory maps an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectSharing {
    /// `MAP_SHARED`: writes go to the object, every mapping sees them, and a
    /// copy of the memory (a fork) maps the same object.
    Shared,
    /// `MAP_PRIVATE`: copy-on-write; writes stay in this memory, and a copy
    /// of the memory gets the bytes as its own.
    Private,
}

/// A host memory object (a memfd on Linux, an unlinked `shm_open` object on
/// the other Unix hosts) that lives apart from any memory and can be mapped
/// into several of them at once, with [`crate::Memory::map_object`].
///
/// Clones are handles to the same object. Needs the `sys` backend on a Unix
/// host; elsewhere [`MemoryObject::new`] fails.
#[derive(Clone)]
pub struct MemoryObject {
    #[cfg(feature = "sys")]
    pub(crate) inner: Arc<wasmer_vm::MemObject>,
    _private: (),
}

impl MemoryObject {
    /// A zero-filled object of `len` bytes. Pages cost memory only once
    /// they are written.
    pub fn new(len: u64) -> Result<Self, MemoryError> {
        #[cfg(feature = "sys")]
        {
            let len = usize::try_from(len).map_err(|_| MemoryError::InvalidMemory {
                reason: "the length does not fit the host".to_string(),
            })?;
            let inner = wasmer_vm::MemObject::new(len).map_err(|message| {
                if cfg!(unix) {
                    MemoryError::Region(message)
                } else {
                    MemoryError::UnsupportedOperation { message }
                }
            })?;
            Ok(Self {
                inner: Arc::new(inner),
                _private: (),
            })
        }
        #[cfg(not(feature = "sys"))]
        {
            let _ = len;
            Err(MemoryError::UnsupportedOperation {
                message: "memory objects need the sys backend".to_string(),
            })
        }
    }

    /// An object for an open host file, to map it into memories
    /// (`mmap` of a file). The file can shrink later; the pages past its
    /// new end then fault: in wasm code that is a trap, and the engine's
    /// own accesses to such a memory fail with an error instead. Without
    /// `writable` (or when `fd` is open for reading only) shared mappings of
    /// it can only be read: a write of wasm code there is a trap.
    #[cfg(unix)]
    pub fn from_fd(fd: std::os::fd::OwnedFd, writable: bool) -> Result<Self, MemoryError> {
        #[cfg(feature = "sys")]
        {
            let inner = wasmer_vm::MemObject::from_fd(fd, writable).map_err(MemoryError::Region)?;
            Ok(Self {
                inner: Arc::new(inner),
                _private: (),
            })
        }
        #[cfg(not(feature = "sys"))]
        {
            let _ = (fd, writable);
            Err(MemoryError::UnsupportedOperation {
                message: "memory objects need the sys backend".to_string(),
            })
        }
    }

    /// The device and inode of the object on this host: the same for every
    /// descriptor of one file.
    #[cfg(unix)]
    pub fn identity(&self) -> std::io::Result<(u64, u64)> {
        #[cfg(feature = "sys")]
        return self.inner.identity();
        #[cfg(not(feature = "sys"))]
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    /// Attach `value` to the object: [`crate::Memory::shared_attachment`]
    /// finds it at every address that maps the object shared. Without effect
    /// when something is attached already.
    pub fn attach<T: Send + Sync + 'static>(&self, value: std::sync::Arc<T>) {
        #[cfg(feature = "sys")]
        self.inner.attach(value);
        #[cfg(not(feature = "sys"))]
        let _ = value;
    }

    /// Write `bytes` into the object at `offset`; its mappings see them.
    pub fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        #[cfg(feature = "sys")]
        {
            let offset = usize::try_from(offset).map_err(|_| MemoryError::InvalidMemory {
                reason: "the offset does not fit the host".to_string(),
            })?;
            self.inner
                .write_at(offset, bytes)
                .map_err(|reason| MemoryError::InvalidMemory { reason })
        }
        #[cfg(not(feature = "sys"))]
        {
            let _ = (offset, bytes);
            Err(MemoryError::UnsupportedOperation {
                message: "memory objects need the sys backend".to_string(),
            })
        }
    }

    /// Whether this host can map objects that may shrink (files): it needs
    /// the guarded copy, so that a fault never reaches the host.
    pub fn files_mappable() -> bool {
        #[cfg(feature = "sys")]
        return wasmer_vm::guarded_copy::SUPPORTED;
        #[cfg(not(feature = "sys"))]
        false
    }

    /// Whether the object can shrink under its mappings (a file).
    pub fn may_shrink(&self) -> bool {
        #[cfg(feature = "sys")]
        return self.inner.may_shrink();
        #[cfg(not(feature = "sys"))]
        false
    }

    /// Say whether the object can shrink under its mappings: not one that
    /// only the engine holds and that it never cuts.
    pub fn set_may_shrink(&self, may: bool) {
        #[cfg(feature = "sys")]
        self.inner.set_may_shrink(may);
        #[cfg(not(feature = "sys"))]
        let _ = may;
    }

    /// A new host descriptor of the object.
    #[cfg(unix)]
    pub fn try_clone_fd(&self) -> std::io::Result<std::os::fd::OwnedFd> {
        #[cfg(feature = "sys")]
        return self.inner.try_clone_fd();
        #[cfg(not(feature = "sys"))]
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    /// The size of the object in bytes.
    pub fn len(&self) -> u64 {
        #[cfg(feature = "sys")]
        return self.inner.len() as u64;
        #[cfg(not(feature = "sys"))]
        0
    }

    /// Whether the object has no bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `self` and `other` are handles to the same object.
    pub fn same(&self, other: &Self) -> bool {
        #[cfg(feature = "sys")]
        return Arc::ptr_eq(&self.inner, &other.inner);
        #[cfg(not(feature = "sys"))]
        {
            let _ = other;
            true
        }
    }
}

impl fmt::Debug for MemoryObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryObject")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

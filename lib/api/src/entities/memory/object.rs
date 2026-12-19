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

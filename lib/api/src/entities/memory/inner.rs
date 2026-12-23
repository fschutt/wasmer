use super::{SharedMemory, shared_memory_detach_error, view::*};
use wasmer_types::{MemoryError, MemoryType, Pages};

use crate::{
    AsStoreMut, AsStoreRef, ExportError, Exportable, Extern, StoreMut, StoreRef,
    macros::backend::{gen_rt_ty, match_rt},
    vm::{VMExtern, VMExternMemory, VMMemory},
};

gen_rt_ty! {
    #[cfg_attr(feature = "artifact-size", derive(loupe::MemoryUsage))]
    #[derive(Debug, Clone, PartialEq, Eq, derive_more::From)]
    pub BackendMemory(entities::memory::Memory);
}

impl BackendMemory {
    /// Creates a new host [`BackendMemory`] from the provided [`MemoryType`].
    ///
    /// This function will construct the `Memory` using the store
    /// `BaseTunables`.
    ///
    /// # Example
    ///
    /// ```
    /// # use wasmer::{Memory, MemoryType, Pages, Store, Type, Value};
    /// # let mut store = Store::default();
    /// #
    /// let m = Memory::new(&mut store, MemoryType::new(1, None, false)).unwrap();
    /// ```
    #[inline]
    pub fn new(store: &mut impl AsStoreMut, ty: MemoryType) -> Result<Self, MemoryError> {
        match &store.as_store_mut().inner.store {
            #[cfg(feature = "sys")]
            crate::BackendStore::Sys(s) => Ok(Self::Sys(
                crate::backend::sys::entities::memory::Memory::new(store, ty)?,
            )),
            #[cfg(feature = "v8")]
            crate::BackendStore::V8(s) => Ok(Self::V8(
                crate::backend::v8::entities::memory::Memory::new(store, ty)?,
            )),
            #[cfg(feature = "js")]
            crate::BackendStore::Js(s) => Ok(Self::Js(
                crate::backend::js::entities::memory::Memory::new(store, ty)?,
            )),
        }
    }

    /// Create a memory object from an existing memory and attaches it to the store
    #[inline]
    pub fn new_from_existing(new_store: &mut impl AsStoreMut, memory: VMMemory) -> Self {
        match new_store.as_store_mut().inner.store {
            #[cfg(feature = "sys")]
            crate::BackendStore::Sys(_) => Self::Sys(
                crate::backend::sys::entities::memory::Memory::new_from_existing(
                    new_store,
                    memory.unwrap_sys(),
                ),
            ),
            #[cfg(feature = "v8")]
            crate::BackendStore::V8(_) => Self::V8(
                crate::backend::v8::entities::memory::Memory::new_from_existing(
                    new_store,
                    memory.unwrap_v_8(),
                ),
            ),
            #[cfg(feature = "js")]
            crate::BackendStore::Js(_) => Self::Js(
                crate::backend::js::entities::memory::Memory::new_from_existing(
                    new_store,
                    memory.unwrap_js(),
                ),
            ),
        }
    }

    /// Returns the [`MemoryType`] of the [`BackendMemory`].
    ///
    /// # Example
    ///
    /// ```
    /// # use wasmer::{Memory, MemoryType, Pages, Store, Type, Value};
    /// # let mut store = Store::default();
    /// #
    /// let mt = MemoryType::new(1, None, false);
    /// let m = Memory::new(&mut store, mt).unwrap();
    ///
    /// assert_eq!(m.ty(&mut store), mt);
    /// ```
    #[inline]
    pub fn ty(&self, store: &impl AsStoreRef) -> MemoryType {
        match_rt!(on self => s {
            s.ty(store)
        })
    }

    /// Retrieve the size of the memory in pages.
    pub fn size(&self, store: &impl AsStoreRef) -> Pages {
        match_rt!(on self => s {
            s.size(store)
        })
    }

    /// Grow memory by the specified amount of WebAssembly [`Pages`] and return
    /// the previous memory size.
    ///
    /// # Example
    ///
    /// ```
    /// # use wasmer::{Memory, MemoryType, Pages, Store, Type, Value, WASM_MAX_PAGES};
    /// # let mut store = Store::default();
    /// #
    /// let m = Memory::new(&mut store, MemoryType::new(1, Some(3), false)).unwrap();
    /// let p = m.grow(&mut store, 2).unwrap();
    ///
    /// assert_eq!(p, Pages(1));
    /// assert_eq!(m.view(&mut store).size(), Pages(3));
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if memory can't be grown by the specified amount
    /// of pages.
    ///
    /// ```should_panic
    /// # use wasmer::{Memory, MemoryType, Pages, Store, Type, Value, WASM_MAX_PAGES};
    /// # use wasmer::FunctionEnv;
    /// # let mut store = Store::default();
    /// # let env = FunctionEnv::new(&mut store, ());
    /// #
    /// let m = Memory::new(&mut store, MemoryType::new(1, Some(1), false)).unwrap();
    ///
    /// // This results in an error: `MemoryError::CouldNotGrow`.
    /// let s = m.grow(&mut store, 1).unwrap();
    /// ```
    #[inline]
    pub fn grow<IntoPages>(
        &self,
        store: &mut impl AsStoreMut,
        delta: IntoPages,
    ) -> Result<Pages, MemoryError>
    where
        IntoPages: Into<Pages>,
    {
        match_rt!(on self => s {
            s.grow(store, delta)
        })
    }

    /// Grows the memory to at least a minimum size.
    ///
    /// # Note
    ///
    /// If the memory is already big enough for the min size this function does nothing.
    #[inline]
    pub fn grow_at_least(
        &self,
        store: &mut impl AsStoreMut,
        min_size: u64,
    ) -> Result<(), MemoryError> {
        match_rt!(on self => s {
            s.grow_at_least(store, min_size)
        })
    }

    /// Resets the memory back to zero length
    #[inline]
    pub fn reset(&self, store: &mut impl AsStoreMut) -> Result<(), MemoryError> {
        match_rt!(on self => s {
            s.reset(store)
        })
    }

    /// Attempts to duplicate shared memory in a new store with a byte-for-byte copy.
    /// Returns [`MemoryError::MemoryNotShared`] for non-shared memory.
    #[inline]
    #[deprecated(
        since = "8.0.0",
        note = "Since `Store` is no longer `Send + Sync`, this method cannot be used meaningfully. \
                Use `copy`, then `attach` on the thread owning the other `Store` instead."
    )]
    pub fn copy_to_store(
        &self,
        store: &impl AsStoreRef,
        new_store: &mut impl AsStoreMut,
    ) -> Result<Self, MemoryError> {
        self.copy(store)
            .and_then(|new_memory| new_memory.try_attach(new_store))
            .map(|new_memory| new_memory.0)
    }

    #[inline]
    pub(crate) fn from_vm_extern(store: &mut impl AsStoreMut, vm_extern: VMExternMemory) -> Self {
        match &store.as_store_mut().inner.store {
            #[cfg(feature = "sys")]
            crate::BackendStore::Sys(s) => Self::Sys(
                crate::backend::sys::entities::memory::Memory::from_vm_extern(store, vm_extern),
            ),
            #[cfg(feature = "v8")]
            crate::BackendStore::V8(s) => Self::V8(
                crate::backend::v8::entities::memory::Memory::from_vm_extern(store, vm_extern),
            ),
            #[cfg(feature = "js")]
            crate::BackendStore::Js(s) => Self::Js(
                crate::backend::js::entities::memory::Memory::from_vm_extern(store, vm_extern),
            ),
        }
    }

    /// Checks whether this `Memory` can be used with the given context.
    #[inline]
    pub fn is_from_store(&self, store: &impl AsStoreRef) -> bool {
        match_rt!(on self => s {
            s.is_from_store(store)
        })
    }

    /// Attempts to create an independent copy of shared memory, detached from
    /// its store, that can later be attached to a different store.
    /// Returns [`MemoryError::MemoryNotShared`] for non-shared memory.
    #[inline]
    pub fn copy(&self, store: &impl AsStoreRef) -> Result<SharedMemory, MemoryError> {
        match_rt!(on self => s {
            s.copy(store)
        })
    }

    /// Like [`Self::copy`], for a fork: on the sys backend parent and copy
    /// share their pages copy-on-write where the host can. No other thread
    /// may write the memory during the call.
    #[inline]
    pub fn copy_on_write(
        &self,
        store: &impl AsStoreRef,
        scan: crate::DirtyScan,
    ) -> Result<SharedMemory, MemoryError> {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.copy_on_write(store, scan),
            #[allow(unreachable_patterns)]
            _ => {
                let _ = scan;
                self.copy(store)
            }
        }
    }

    /// Map a new host object of `len` bytes over `start..start + len`,
    /// shared: copies of this memory (a fork) map the same object.
    #[inline]
    pub fn map_new_shared(
        &self,
        store: &mut impl AsStoreMut,
        start: u64,
        len: u64,
    ) -> Result<(), MemoryError> {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.map_new_shared(store, start, len),
            #[allow(unreachable_patterns)]
            _ => {
                let _ = (store, start, len);
                Err(unsupported("map_new_shared"))
            }
        }
    }

    /// Map `len` bytes of `object` over `start..start + len`.
    #[inline]
    pub fn map_object(
        &self,
        store: &mut impl AsStoreMut,
        start: u64,
        len: u64,
        object: &super::MemoryObject,
        object_offset: u64,
        sharing: super::ObjectSharing,
    ) -> Result<(), MemoryError> {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.map_object(
                store,
                start,
                len,
                object.inner.clone(),
                object_offset,
                match sharing {
                    super::ObjectSharing::Shared => wasmer_vm::Sharing::Shared,
                    super::ObjectSharing::Private => wasmer_vm::Sharing::Private,
                },
            ),
            #[allow(unreachable_patterns)]
            _ => {
                let _ = (store, start, len, object, object_offset, sharing);
                Err(unsupported("map_object"))
            }
        }
    }

    /// Take the objects mapped over `start..start + len` out again.
    #[inline]
    pub fn unmap_object(
        &self,
        store: &mut impl AsStoreMut,
        start: u64,
        len: u64,
    ) -> Result<(), MemoryError> {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.unmap_object(store, start, len),
            #[allow(unreachable_patterns)]
            _ => {
                let _ = (store, start, len);
                Err(unsupported("unmap_object"))
            }
        }
    }

    /// Zero the private bytes of `start..start + len` and give their pages
    /// back to the host.
    #[inline]
    pub fn discard(
        &self,
        store: &mut impl AsStoreMut,
        start: u64,
        len: u64,
    ) -> Result<(), MemoryError> {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.discard(store, start, len),
            #[allow(unreachable_patterns)]
            _ => {
                let _ = (store, start, len);
                Err(unsupported("discard"))
            }
        }
    }

    /// Guard the engine's accesses from now on.
    #[inline]
    pub fn expect_faults(&self, store: &impl AsStoreRef) {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.expect_faults(store),
            // No objects are mapped there.
            #[allow(unreachable_patterns)]
            _ => {
                let _ = store;
            }
        }
    }

    /// The attachment of type `T` of the object mapped shared at `addr`,
    /// and the offset of `addr` in that object.
    #[inline]
    pub fn shared_attachment<T: Default + Send + Sync + 'static>(
        &self,
        store: &impl AsStoreRef,
        addr: u64,
    ) -> Option<(std::sync::Arc<T>, u64)> {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => match s.object_at(store, addr)? {
                (object, offset, wasmer_vm::Sharing::Shared) => {
                    Some((object.attachment::<T>()?, offset))
                }
                _ => None,
            },
            #[allow(unreachable_patterns)]
            _ => {
                let _ = (store, addr);
                None
            }
        }
    }

    /// Attempts to clone this memory (if its cloneable) in a new store
    /// (cloned memory will be shared between those that clone it)
    #[inline]
    #[deprecated(
        since = "8.0.0",
        note = "Since `Store` is no longer `Send + Sync`, this method cannot be used meaningfully. \
                Use `as_shared`, then `attach` on the thread owning the other `Store` instead."
    )]
    pub fn share_in_store(
        &self,
        store: &impl AsStoreRef,
        new_store: &mut impl AsStoreMut,
    ) -> Result<Self, MemoryError> {
        if !self.ty(store).shared {
            return Err(MemoryError::MemoryNotShared);
        }

        self.as_shared(store)
            .ok_or_else(shared_memory_detach_error)
            .and_then(|new_memory| new_memory.try_attach(new_store))
            .map(|new_memory| new_memory.0)
    }

    /// Get a [`SharedMemory`].
    ///
    /// Only returns `Some(_)` if the memory is shared, and if the target
    /// backend supports shared memory operations.
    ///
    /// See [`SharedMemory`] and its methods for more information.
    #[inline]
    pub fn as_shared(&self, store: &impl AsStoreRef) -> Option<SharedMemory> {
        if !self.ty(store).shared {
            return None;
        }

        match_rt!(on self => s {
            s.as_shared(store).ok()
        })
    }

    /// Create a [`VMExtern`] from self.
    #[inline]
    pub(crate) fn to_vm_extern(&self) -> VMExtern {
        match_rt!(on self => s {
            s.to_vm_extern()
        })
    }
}

#[allow(dead_code)]
fn unsupported(what: &str) -> MemoryError {
    MemoryError::UnsupportedOperation {
        message: format!("{what}() needs the sys backend on a Unix host"),
    }
}

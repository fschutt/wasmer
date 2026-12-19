use wasmer_types::{StoreId, UnwindError, UnwindPhase, UnwindSnapshot};

use crate::{BackendStore, macros::backend::match_rt};

/// Set of objects managed by a context.
#[derive(Debug)]
pub enum StoreObjects {
    #[cfg(feature = "sys")]
    /// Store objects for the `sys` runtime.
    Sys(crate::backend::sys::store::StoreObjects),

    #[cfg(feature = "v8")]
    /// Store objects for the `v8` runtime.
    V8(crate::backend::v8::store::StoreObjects),

    #[cfg(feature = "js")]
    /// Store objects for the `js` runtime.
    Js(crate::backend::js::store::StoreObjects),
}

impl StoreObjects {
    /// Checks whether two stores are identical. A store is considered
    /// equal to another store if both have the same engine.
    #[inline]
    pub fn same(a: &Self, b: &Self) -> bool {
        match (a, b) {
            #[cfg(feature = "sys")]
            (Self::Sys(a), Self::Sys(b)) => a.id() == b.id(),
            #[cfg(feature = "v8")]
            (Self::V8(a), Self::V8(b)) => a.id() == b.id(),
            #[cfg(feature = "js")]
            (Self::Js(a), Self::Js(b)) => a.id() == b.id(),

            _ => panic!(
                "Incompatible `StoreObjects` instance: {}, {}!",
                a.id(),
                b.id()
            ),
        }
    }

    /// Returns the ID of this store
    #[inline]
    pub fn id(&self) -> StoreId {
        match_rt!(on self => s {
            s.id()
        })
    }

    #[inline]
    pub(crate) fn from_store_ref(store: &BackendStore) -> Self {
        match store {
            #[cfg(feature = "sys")]
            BackendStore::Sys(_) => Self::Sys(Default::default()),
            #[cfg(feature = "v8")]
            BackendStore::V8(_) => Self::V8(Default::default()),
            #[cfg(feature = "js")]
            BackendStore::Js(_) => Self::Js(Default::default()),
        }
    }

    /// Return a vector of all globals and converted to u128
    #[inline]
    pub fn as_u128_globals(&self) -> Vec<u128> {
        match_rt!(on self => s {
            s.as_u128_globals()
        })
    }

    /// Set a global, at index idx. Will panic if idx is out of range
    /// Safety: the caller should check that the raw value is compatible
    /// with destination VMGlobal type
    #[inline]
    pub fn set_global_unchecked(&self, idx: usize, val: u128) {
        match_rt!(on self => s {
            s.set_global_unchecked(idx, val)
        })
    }

    /// What the wasm stack of this store is doing.
    ///
    /// A host function that calls into wasm reads this when the call
    /// returns. While the stack unwinds, the results of the call mean nothing.
    #[inline]
    pub fn unwind_phase(&self) -> UnwindPhase {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.unwind_phase(),
            _ => UnwindPhase::Normal,
        }
    }

    /// Starts an unwind of the wasm stack.
    ///
    /// Call it in a host function that the module imports and that the
    /// compiler knows as an unwind import, then return. Every wasm function
    /// on the stack saves its frame and returns to its caller. When the call
    /// into wasm is back in the host, [`Self::unwind_finish`] ends the
    /// unwind.
    ///
    /// The values that the host function and the call into wasm return
    /// during an unwind are not used.
    pub fn unwind_start(&mut self) -> Result<(), UnwindError> {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.unwind_start(),
            _ => Err(UnwindError::Unsupported),
        }
    }

    /// Ends an unwind and returns the saved wasm stack.
    pub fn unwind_finish(&mut self) -> Result<UnwindSnapshot, UnwindError> {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.unwind_finish(),
            _ => Err(UnwindError::Unsupported),
        }
    }

    /// Starts a rewind of a saved wasm stack.
    ///
    /// Then call the wasm function again that was called when the unwind
    /// began. Its arguments are not used. Every saved function takes its
    /// frame back and calls on, until the host function that started the
    /// unwind runs again. That function sees [`UnwindPhase::Rewinding`], ends
    /// the rewind with [`Self::rewind_finish`], and returns its real results.
    ///
    /// The snapshot may come from another store that runs the same module.
    /// The linear memory, the globals and the tables are not part of a
    /// snapshot. A snapshot that holds a `funcref` or an `externref` is bound
    /// to its store, see [`UnwindSnapshot::is_store_bound`].
    pub fn rewind_start(&mut self, snapshot: &UnwindSnapshot) -> Result<(), UnwindError> {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.rewind_start(snapshot),
            _ => Err(UnwindError::Unsupported),
        }
    }

    /// Ends a rewind. The wasm stack runs normally again.
    pub fn rewind_finish(&mut self) -> Result<(), UnwindError> {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.rewind_finish(),
            _ => Err(UnwindError::Unsupported),
        }
    }

    /// Gives up an unwind or a rewind and drops the saved frames.
    pub fn unwind_reset(&mut self) {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => s.unwind_reset(),
            _ => {}
        }
    }

    #[cfg(all(unix, feature = "experimental-host-interrupt"))]
    /// Builds an [`Interrupter`] for this store
    pub fn interrupter(&self) -> Interrupter {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(s) => Interrupter(InterrupterInner::Sys(
                crate::backend::sys::store::Interrupter::new(s.id()),
            )),
            _ => panic!("Interrupters can only be built for stores from the sys backend"),
        }
    }
}

/// Allows embedders to interrupt a running WASM instance.
#[cfg(all(unix, feature = "experimental-host-interrupt"))]
#[derive(Clone)]
pub struct Interrupter(InterrupterInner);

#[cfg(all(unix, feature = "experimental-host-interrupt"))]
impl Interrupter {
    /// Interrupts running WASM instances from the owning [`Store`](crate::Store).
    pub fn interrupt(&self) {
        self.0.interrupt()
    }
}

/// Allows embedders to interrupt a running WASM instance.
#[cfg(all(unix, feature = "experimental-host-interrupt"))]
#[derive(Clone)]
pub enum InterrupterInner {
    #[cfg(feature = "sys")]
    /// Interrupter for the `sys` runtime.
    Sys(crate::backend::sys::store::Interrupter),
}

#[cfg(all(unix, feature = "experimental-host-interrupt"))]
impl InterrupterInner {
    /// Interrupts running WASM instances from the owning [`Store`](crate::Store).
    pub fn interrupt(&self) {
        match self {
            #[cfg(feature = "sys")]
            Self::Sys(i) => i.interrupt(),
        }
    }
}

#[cfg(all(test, feature = "sys", feature = "cranelift", feature = "wat"))]
#[path = "obj_test.rs"]
mod tests;

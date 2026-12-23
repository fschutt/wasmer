use std::sync::Arc;

use crate::FsError;

pub use self::tracked_vec::TrackedVec;

/// Allows tracking and limiting the memory usage of a memfs [`FileSystem`](crate::FileSystem).
pub trait FsMemoryLimiter: Send + Sync + std::fmt::Debug {
    fn on_grow(&self, grown_bytes: usize) -> std::result::Result<(), FsError>;
    fn on_shrink(&self, shrunk_bytes: usize);

    /// The most bytes the file system may hold, if the limiter caps it.
    /// `statfs` reports it as the size of the file system.
    fn capacity(&self) -> Option<u64> {
        None
    }
}

pub type DynFsMemoryLimiter = Arc<dyn FsMemoryLimiter + Send + Sync>;

/// The capacity a buffer of `capacity` bytes takes to hold `len`: twice what it
/// has, so that a file written in small pieces is not copied for each.
fn next_capacity(capacity: usize, len: usize) -> usize {
    capacity.saturating_mul(2).max(len)
}

/// Makes room for `capacity` bytes. A file grows by what a program asks for, so
/// memory that is not there is an error of the program and not of the host.
fn reserve(data: &mut Vec<u8>, capacity: usize) -> Result<(), FsError> {
    data.try_reserve_exact(capacity.saturating_sub(data.len()))
        .map_err(|_| FsError::StorageFull)
}

#[cfg(feature = "tracking")]
mod tracked_vec {
    use super::{next_capacity, reserve};
    use crate::FsError;

    use super::DynFsMemoryLimiter;

    #[derive(Debug, Clone)]
    pub struct TrackedVec {
        data: Vec<u8>,
        pub(super) limiter: Option<DynFsMemoryLimiter>,
    }

    impl TrackedVec {
        pub fn new(limiter: Option<DynFsMemoryLimiter>) -> Self {
            Self {
                data: Vec::new(),
                limiter,
            }
        }

        pub fn limiter(&self) -> Option<&DynFsMemoryLimiter> {
            self.limiter.as_ref()
        }

        pub fn with_capacity(
            capacity: usize,
            limiter: Option<DynFsMemoryLimiter>,
        ) -> Result<Self, FsError> {
            if let Some(limiter) = &limiter {
                limiter.on_grow(capacity)?;
            }
            Ok(Self {
                data: Vec::with_capacity(capacity),
                limiter,
            })
        }

        pub fn clear(&mut self) {
            self.data.clear();
        }

        pub fn append(&mut self, other: &mut Self) -> Result<(), FsError> {
            let old_capacity = self.data.capacity();
            self.data.append(&mut other.data);

            if let Some(limiter) = &self.limiter {
                let new = self.data.capacity() - old_capacity;
                limiter.on_grow(new)?;
            }

            Ok(())
        }

        pub fn split_off(&mut self, at: usize) -> Result<Self, FsError> {
            let other = self.data.split_off(at);

            if let Some(limiter) = &self.limiter {
                // NOTE: split_off leaves the original vector capacity intact, so
                // we can just add the new length.
                let new_len = other.capacity();
                limiter.on_grow(new_len)?;
            }

            Ok(Self {
                data: other,
                limiter: self.limiter.clone(),
            })
        }

        pub fn resize(&mut self, new_len: usize, value: u8) -> Result<(), FsError> {
            self.make_room(new_len)?;
            self.data.resize(new_len, value);
            Ok(())
        }

        pub fn extend_from_slice(&mut self, other: &[u8]) -> Result<(), FsError> {
            self.make_room(self.data.len().saturating_add(other.len()))?;
            self.data.extend_from_slice(other);
            Ok(())
        }

        pub fn reserve_exact(&mut self, additional: usize) -> Result<(), FsError> {
            self.grow_to(self.data.len().saturating_add(additional))
        }

        /// Room for `len` bytes, and for more to come where that is allowed.
        fn make_room(&mut self, len: usize) -> Result<(), FsError> {
            if len <= self.data.capacity() {
                return Ok(());
            }
            self.grow_to(next_capacity(self.data.capacity(), len))
                .or_else(|_| self.grow_to(len))
        }

        /// Asks the limiter first: what it refuses is never allocated.
        fn grow_to(&mut self, capacity: usize) -> Result<(), FsError> {
            let old = self.data.capacity();
            let Some(more) = capacity.checked_sub(old).filter(|more| *more > 0) else {
                return Ok(());
            };
            if let Some(limiter) = &self.limiter {
                limiter.on_grow(more)?;
            }
            let done = reserve(&mut self.data, capacity);
            if let Some(limiter) = &self.limiter {
                // The allocator may give more than it was asked for, or nothing.
                match (self.data.capacity() - old).checked_sub(more) {
                    Some(0) => {}
                    Some(extra) => {
                        if let Err(err) = limiter.on_grow(extra) {
                            self.data.shrink_to(old);
                            limiter.on_shrink(more);
                            return Err(err);
                        }
                    }
                    None => limiter.on_shrink(more),
                }
            }
            done
        }
    }

    impl Drop for TrackedVec {
        fn drop(&mut self) {
            if let Some(limiter) = &self.limiter {
                limiter.on_shrink(self.data.capacity());
            }
        }
    }

    impl std::ops::Deref for TrackedVec {
        type Target = [u8];

        fn deref(&self) -> &Self::Target {
            &self.data
        }
    }

    impl std::ops::DerefMut for TrackedVec {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.data
        }
    }
}

#[cfg(not(feature = "tracking"))]
mod tracked_vec {
    use super::{next_capacity, reserve};
    use crate::FsError;

    use super::DynFsMemoryLimiter;

    #[derive(Debug)]
    pub struct TrackedVec {
        data: Vec<u8>,
    }

    impl TrackedVec {
        pub fn new(_limiter: Option<DynFsMemoryLimiter>) -> Self {
            Self { data: Vec::new() }
        }

        pub fn limiter(&self) -> Option<&DynFsMemoryLimiter> {
            None
        }

        pub fn with_capacity(
            capacity: usize,
            _limiter: Option<DynFsMemoryLimiter>,
        ) -> Result<Self, FsError> {
            Ok(Self {
                data: Vec::with_capacity(capacity),
            })
        }

        pub fn clear(&mut self) {
            self.data.clear();
        }

        pub fn append(&mut self, other: &mut Self) -> Result<(), FsError> {
            self.data.append(&mut other.data);
            Ok(())
        }

        pub fn split_off(&mut self, at: usize) -> Result<Self, FsError> {
            let other = self.data.split_off(at);
            Ok(Self { data: other })
        }

        pub fn resize(&mut self, new_len: usize, value: u8) -> Result<(), FsError> {
            self.make_room(new_len)?;
            self.data.resize(new_len, value);
            Ok(())
        }

        pub fn extend_from_slice(&mut self, other: &[u8]) -> Result<(), FsError> {
            self.make_room(self.data.len().saturating_add(other.len()))?;
            self.data.extend_from_slice(other);
            Ok(())
        }

        pub fn reserve_exact(&mut self, additional: usize) -> Result<(), FsError> {
            let len = self.data.len().saturating_add(additional);
            reserve(&mut self.data, len)
        }

        /// Room for `len` bytes, and for more to come where there is memory.
        fn make_room(&mut self, len: usize) -> Result<(), FsError> {
            if len <= self.data.capacity() {
                return Ok(());
            }
            let more = next_capacity(self.data.capacity(), len);
            reserve(&mut self.data, more).or_else(|_| reserve(&mut self.data, len))
        }
    }

    impl std::ops::Deref for TrackedVec {
        type Target = Vec<u8>;

        fn deref(&self) -> &Self::Target {
            &self.data
        }
    }

    impl std::ops::DerefMut for TrackedVec {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.data
        }
    }
}

#[cfg(test)]
#[path = "limiter_test.rs"]
mod tests;

//! Advisory locks of the host on a file of a volume.
//!
//! Every process on the host sees them: other processes of the engine and native programs.
//! They belong to an open file description, not to a process (`flock`, and the `F_OFD_*`
//! calls for ranges), so the engine can hold locks on one file for several programs, and
//! closing another descriptor of the file does not take them away. The kernel gives them
//! back when the description ends, also when the engine is killed.
//!
//! No call here waits.
//!
//! On macOS the two kinds of lock see each other, also those of one program and of one
//! description: a `flock` lock is a lock on all ranges for whoever asks for one. On Linux they
//! do not.

use std::io;

#[cfg(all(
    feature = "host-fs",
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
use kernel as host;
#[cfg(not(all(
    feature = "host-fs",
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
)))]
use nowhere as host;

pub use host::HostLockFile;

/// What a lock lets others hold beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostLockMode {
    /// Other shared locks.
    Shared,
    /// Nothing.
    Exclusive,
}

/// A lock on the bytes from `start` to `end`, both included. `i64::MAX` as the end is the end
/// of the file and everything beyond.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostRangeLock {
    pub mode: HostLockMode,
    pub start: i64,
    pub end: i64,
}

impl HostRangeLock {
    /// The length as `fcntl` takes it: 0 is "to the end".
    #[cfg_attr(not(feature = "host-fs"), allow(dead_code))]
    fn len(&self) -> i64 {
        if self.end == i64::MAX {
            0
        } else {
            self.end - self.start + 1
        }
    }
}

/// Why the host did not give a lock.
#[derive(Debug)]
pub enum HostLockError {
    /// Somebody else has a lock on the file that excludes this one.
    Held,
    /// The file is not open for what the lock is about: a shared lock on a range needs a file
    /// that is open for reading, an exclusive one a file that is open for writing.
    NotOpenForIt,
    /// Any other answer, for example of a file system without locks.
    Failed(io::Error),
}

#[cfg(all(
    feature = "host-fs",
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
mod kernel {
    use std::{
        fs, io,
        os::{
            fd::AsRawFd,
            unix::fs::{MetadataExt, OpenOptionsExt},
        },
    };

    use super::{HostLockError, HostLockMode, HostRangeLock};

    /// An open file description that carries the locks of the engine on one file.
    #[derive(Debug)]
    pub struct HostLockFile {
        file: fs::File,
    }

    impl HostLockFile {
        /// For the file behind `open`, opened for the same as `open` is.
        ///
        /// It is a description of its own: a program that holds `open` may pass it on, and
        /// the locks must end when the engine says so. Only where the file cannot be opened
        /// a second time (its mode forbids it to everybody but the one who made it) the
        /// locks go to the description of `open`.
        ///
        /// `None` for what is no regular file.
        pub(crate) fn of(open: &fs::File) -> io::Result<Option<HostLockFile>> {
            let metadata = open.metadata()?;
            if !metadata.is_file() {
                return Ok(None);
            }
            // SAFETY: a call without pointers on an open descriptor.
            let flags = unsafe { libc::fcntl(open.as_raw_fd(), libc::F_GETFL) };
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            let access = flags & libc::O_ACCMODE;
            let again = crate::host_place::path_of_open(open).and_then(|path| {
                fs::OpenOptions::new()
                    .read(access != libc::O_WRONLY)
                    .write(access != libc::O_RDONLY)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                    .open(path)
            });
            let file = match again {
                Ok(file) if same_file(&metadata, &file.metadata()?) => file,
                _ => open.try_clone()?,
            };
            Ok(Some(HostLockFile { file }))
        }

        /// Takes the lock on the whole file, or turns the one that is there into it. When
        /// that fails, the one that was there is gone.
        pub fn flock(&self, mode: HostLockMode) -> Result<(), HostLockError> {
            self.flock_call(match mode {
                HostLockMode::Shared => libc::LOCK_SH,
                HostLockMode::Exclusive => libc::LOCK_EX,
            })
        }

        /// Gives the lock on the whole file back.
        pub fn flock_release(&self) -> Result<(), HostLockError> {
            self.flock_call(libc::LOCK_UN)
        }

        fn flock_call(&self, operation: libc::c_int) -> Result<(), HostLockError> {
            // SAFETY: a call without pointers on an open descriptor.
            let result = unsafe { libc::flock(self.file.as_raw_fd(), operation | libc::LOCK_NB) };
            if result == 0 {
                Ok(())
            } else {
                Err(refusal(io::Error::last_os_error()))
            }
        }

        /// Takes a lock on a range. It replaces what this file holds there; when it fails,
        /// nothing has changed.
        pub fn lock_range(&self, lock: HostRangeLock) -> Result<(), HostLockError> {
            let mut record = record(type_of(lock.mode), lock.start, lock.len());
            self.range_call(libc::F_OFD_SETLK, &mut record)
        }

        /// Gives everything back that this file holds from `start` to `end`.
        pub fn unlock_range(&self, start: i64, end: i64) -> Result<(), HostLockError> {
            // the mode does not matter for the length
            let len = HostRangeLock {
                mode: HostLockMode::Shared,
                start,
                end,
            }
            .len();
            self.range_call(
                libc::F_OFD_SETLK,
                &mut record(libc::F_UNLCK as _, start, len),
            )
        }

        /// A lock of somebody else that excludes `lock`.
        pub fn range_held(
            &self,
            lock: HostRangeLock,
        ) -> Result<Option<HostRangeLock>, HostLockError> {
            let mut record = record(type_of(lock.mode), lock.start, lock.len());
            self.range_call(libc::F_OFD_GETLK, &mut record)?;
            let mode = if record.l_type == libc::F_UNLCK as libc::c_short {
                return Ok(None);
            } else if record.l_type == libc::F_WRLCK as libc::c_short {
                HostLockMode::Exclusive
            } else {
                HostLockMode::Shared
            };
            let end = match record.l_len {
                0 => i64::MAX,
                len => record.l_start.saturating_add(len - 1),
            };
            Ok(Some(HostRangeLock {
                mode,
                start: record.l_start,
                end,
            }))
        }

        fn range_call(
            &self,
            command: libc::c_int,
            record: &mut libc::flock,
        ) -> Result<(), HostLockError> {
            // SAFETY: the descriptor is open, and `record` is a record of the C library that
            // lives until the call is over.
            let result =
                unsafe { libc::fcntl(self.file.as_raw_fd(), command, record as *mut libc::flock) };
            if result == -1 {
                Err(refusal(io::Error::last_os_error()))
            } else {
                Ok(())
            }
        }
    }

    fn same_file(one: &fs::Metadata, other: &fs::Metadata) -> bool {
        (one.dev(), one.ino()) == (other.dev(), other.ino())
    }

    fn type_of(mode: HostLockMode) -> libc::c_short {
        match mode {
            HostLockMode::Shared => libc::F_RDLCK as libc::c_short,
            HostLockMode::Exclusive => libc::F_WRLCK as libc::c_short,
        }
    }

    fn record(kind: libc::c_short, start: i64, len: i64) -> libc::flock {
        // SAFETY: a record of numbers, for which zero is a value. `l_pid` has to be 0 for the
        // locks of a description.
        let mut record: libc::flock = unsafe { std::mem::zeroed() };
        record.l_type = kind;
        record.l_whence = libc::SEEK_SET as libc::c_short;
        record.l_start = start;
        record.l_len = len;
        record
    }

    fn refusal(error: io::Error) -> HostLockError {
        match error.raw_os_error() {
            // EWOULDBLOCK, the answer of `flock`, is the same number as EAGAIN here
            Some(libc::EAGAIN | libc::EACCES) => HostLockError::Held,
            Some(libc::EBADF) => HostLockError::NotOpenForIt,
            _ => HostLockError::Failed(error),
        }
    }
}

/// Hosts without locks that belong to an open file description. Windows has locks, but they
/// keep others from reading and writing, and no program that asks for an advisory lock
/// expects that.
#[cfg(not(all(
    feature = "host-fs",
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
)))]
mod nowhere {
    use super::{HostLockError, HostLockMode, HostRangeLock};

    /// There is none on this host.
    #[derive(Debug)]
    pub enum HostLockFile {}

    impl HostLockFile {
        #[cfg(feature = "host-fs")]
        pub(crate) fn of(_open: &std::fs::File) -> std::io::Result<Option<HostLockFile>> {
            Ok(None)
        }

        pub fn flock(&self, _mode: HostLockMode) -> Result<(), HostLockError> {
            match *self {}
        }

        pub fn flock_release(&self) -> Result<(), HostLockError> {
            match *self {}
        }

        pub fn lock_range(&self, _lock: HostRangeLock) -> Result<(), HostLockError> {
            match *self {}
        }

        pub fn unlock_range(&self, _start: i64, _end: i64) -> Result<(), HostLockError> {
            match *self {}
        }

        pub fn range_held(
            &self,
            _lock: HostRangeLock,
        ) -> Result<Option<HostRangeLock>, HostLockError> {
            match *self {}
        }
    }
}

#[cfg(all(
    test,
    feature = "host-fs",
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
#[path = "host_lock_test.rs"]
mod tests;

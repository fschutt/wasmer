//! The identity of a file, the same for every open of it.

use std::sync::Arc;

/// The identity of one file: every open of the file, in any process of one
/// runtime instance, gives the same key.
///
/// WASIX keys its advisory lock table (flock and fcntl record locks) on it.
/// It is also the key of the planned inode registry for shared file
/// mappings, so the registry can take over these keys when it lands.
///
/// - Host files give [`FileKey::Host`]: `st_dev` and `st_ino` of the open
///   host file. A renamed or unlinked file that is still open keeps its key.
/// - Files of an in-process filesystem (mem_fs, tmp_fs, ...) give
///   [`FileKey::Virtual`]: the address of the filesystem instance and the
///   inode number inside that filesystem. An open file keeps its filesystem
///   alive, so the address is not reused while a lock on the file exists.
///
/// Files without a stable identity (pipes, sockets, stdio, files of a
/// filesystem that has no inode numbers) give no key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FileKey {
    /// A host file: `(st_dev, st_ino)`.
    Host { dev: u64, ino: u64 },
    /// A file of an in-process filesystem: (address of the filesystem
    /// instance, inode number in that filesystem).
    Virtual { fs: usize, ino: u64 },
}

impl FileKey {
    /// The key of a host file from its device and inode numbers.
    pub fn host(dev: u64, ino: u64) -> Self {
        Self::Host { dev, ino }
    }

    /// The key of inode `ino` of the filesystem instance behind `fs`.
    pub fn virtual_file<T: ?Sized>(fs: &Arc<T>, ino: u64) -> Self {
        Self::Virtual {
            fs: Arc::as_ptr(fs) as *const () as usize,
            ino,
        }
    }
}

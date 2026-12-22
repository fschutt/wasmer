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
/// - Files of a read-only volume (a webc package) give [`FileKey::Volume`]:
///   the identity of the volume and the normalized path inside it. Such a
///   volume has no renames and no hard links, so the path names one file.
///
/// Files without a stable identity (pipes, sockets, stdio) give no key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FileKey {
    /// A host file: `(st_dev, st_ino)`.
    Host { dev: u64, ino: u64 },
    /// A file of an in-process filesystem: (address of the filesystem
    /// instance, inode number in that filesystem).
    Virtual { fs: usize, ino: u64 },
    /// A file of a read-only volume: (address of the volume's identity,
    /// the exact normalized path in the volume).
    Volume { fs: usize, path: Arc<str> },
}

impl FileKey {
    /// The key as an inode number: never 0, which is "unknown" to a libc.
    pub fn number(&self) -> u64 {
        // the mixing step of splitmix64: no two inputs give one output
        fn mix(mut z: u64) -> u64 {
            z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        let number = match self {
            Self::Host { dev, ino } => mix(mix(*dev) ^ ino),
            Self::Virtual { fs, ino } => mix(mix(*fs as u64) ^ ino),
            Self::Volume { fs, path } => path
                .as_bytes()
                .iter()
                .fold(mix(*fs as u64), |sum, byte| mix(sum ^ u64::from(*byte))),
        };
        number.max(1)
    }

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

    /// The key of the entry at the normalized `path` of the read-only
    /// volume whose identity is `volume`. Whoever holds the key's file open
    /// keeps `volume` alive, so its address is not reused meanwhile.
    pub fn volume_file<T: ?Sized>(volume: &Arc<T>, path: impl Into<Arc<str>>) -> Self {
        Self::Volume {
            fs: Arc::as_ptr(volume) as *const () as usize,
            path: path.into(),
        }
    }
}

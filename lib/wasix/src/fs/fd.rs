use std::{
    borrow::Cow,
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak, atomic::AtomicU64},
};

use virtual_fs::{FileKey, Pipe, PipeRx, PipeTx, VirtualFile};
use wasmer_wasix_types::wasi::{Fdflags, Fdflagsext, Filestat, Rights};

use crate::net::socket::InodeSocket;
use crate::os::epoll::EpollState;
use crate::os::task::file_locks::FileLockTable;

use super::{DirListing, InodeGuard, InodeWeakGuard, NotificationInner};

/// Shared handle to an open [`VirtualFile`].
pub(crate) type VirtualFileLock = Arc<RwLock<Box<dyn VirtualFile + Send + Sync + 'static>>>;

#[derive(Debug, Clone)]
pub struct Fd {
    pub inner: FdInner,

    /// Flags that determine how the [`Fd`] can be used.
    ///
    /// Used when reopening a [`VirtualFile`] during deserialization.
    pub open_flags: u16,
    pub inode: InodeGuard,
    pub is_stdio: bool,
}

// This struct contains the bits of Fd that are safe to mutate, so that
// FdList::get_mut can safely return mutable references.
#[derive(Debug, Clone)]
pub struct FdInner {
    pub rights: Rights,
    pub rights_inheriting: Rights,
    pub flags: Fdflags,         // This is file table related flags, not fd flags
    pub offset: Arc<AtomicU64>, // This also belongs in the file table
    /// The listing that `fd_readdir` made at cookie 0, for the calls that continue at a cookie. It belongs
    /// to the open file description like the offset: a duplicate and a forked process share it, and it
    /// goes away with the last descriptor that holds it.
    pub readdir: Arc<Mutex<Option<DirListing>>>,
    pub fd_flags: Fdflagsext,   // This is the actual FD flags that belongs here
    /// The open file description this fd refers to. dup, dup2, F_DUPFD and
    /// fork clone the Arc; open() makes a new one.
    pub ofd: Arc<OpenFileDescription>,
}

/// One open file description: what open() creates, and what dup, dup2,
/// F_DUPFD and fork share. It owns the flock lock of its fds. The lock goes
/// away when the last fd that shares the description closes, in whichever
/// process that happens.
#[derive(Debug, Default)]
pub struct OpenFileDescription {
    flock: Mutex<Option<OfdFlock>>,
    pub(crate) lock_reach: LockReach,
}

/// Who sees the locks that a program takes through an open file description.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockReach {
    /// The programs of this instance.
    #[default]
    Instance,
    /// Everybody on the host, if the file is one of the host. The description
    /// comes from a folder that the program may write to.
    Host,
}

impl LockReach {
    /// For a file in a folder that the program has with `rights`. Where it may
    /// not write, its locks must not be in the way of those who may.
    pub(crate) fn of_folder(rights: Rights) -> Self {
        if rights.contains(Rights::FD_WRITE) {
            LockReach::Host
        } else {
            LockReach::Instance
        }
    }
}

/// What an advisory lock on an fd is a lock on.
#[derive(Debug)]
pub(crate) struct LockTarget {
    pub key: FileKey,
    /// The size of the file, for a range that is counted from its end.
    pub size: u64,
}

/// Where this description's flock lock lives: the table, the file, and the
/// owner id the table knows the description by.
#[derive(Debug)]
struct OfdFlock {
    table: Weak<FileLockTable>,
    key: FileKey,
    id: u64,
}

impl OfdFlock {
    fn release(&self) {
        if let Some(table) = self.table.upgrade() {
            table.flock_unlock(&self.key, self.id);
        }
    }
}

impl OpenFileDescription {
    pub(crate) fn with_lock_reach(lock_reach: LockReach) -> Self {
        Self {
            flock: Mutex::default(),
            lock_reach,
        }
    }

    /// The owner id of this description for flock locks on `key` in
    /// `table`, made on first use. The id lives as long as the description,
    /// so the table never sees a stale owner.
    pub(crate) fn flock_owner(&self, table: &Arc<FileLockTable>, key: &FileKey) -> u64 {
        let mut binding = self.flock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(current) = binding.as_ref()
            && current.key == *key
            && std::ptr::eq(current.table.as_ptr(), Arc::as_ptr(table))
        {
            return current.id;
        }
        // The description now names another file (or table): its old lock
        // cannot stay behind.
        if let Some(old) = binding.take() {
            old.release();
        }
        let id = table.new_ofd_id();
        *binding = Some(OfdFlock {
            table: Arc::downgrade(table),
            key: key.clone(),
            id,
        });
        id
    }

    /// LOCK_UN: removes the flock lock of this description, if it has one.
    pub(crate) fn flock_unlock(&self) {
        let binding = self.flock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(current) = binding.as_ref() {
            current.release();
        }
    }
}

impl Drop for OpenFileDescription {
    fn drop(&mut self) {
        let binding = self
            .flock
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(binding) = binding {
            binding.release();
        }
    }
}

impl Fd {
    /// This [`Fd`] can be used with read system calls.
    pub const READ: u16 = 1;
    /// This [`Fd`] can be used with write system calls.
    pub const WRITE: u16 = 2;
    /// This [`Fd`] can append in write system calls. Note that the append
    /// permission implies the write permission.
    pub const APPEND: u16 = 4;
    /// This [`Fd`] will delete everything before writing. Note that truncate
    /// permissions require the write permission.
    ///
    /// This permission is currently unused when deserializing.
    pub const TRUNCATE: u16 = 8;
    /// This [`Fd`] may create a file before writing to it. Note that create
    /// permissions require write permissions.
    ///
    /// This permission is currently unused when deserializing.
    pub const CREATE: u16 = 16;
}

/// A file that Wasi knows about that may or may not be open
#[derive(Debug)]
pub struct InodeVal {
    pub stat: RwLock<Filestat>,
    pub is_preopened: bool,
    pub name: RwLock<Cow<'static, str>>,
    pub kind: RwLock<Kind>,
}

impl InodeVal {
    pub fn read(&self) -> RwLockReadGuard<'_, Kind> {
        self.kind.read().unwrap()
    }

    pub fn write(&self) -> RwLockWriteGuard<'_, Kind> {
        self.kind.write().unwrap()
    }
}

/// The core of the filesystem abstraction.  Includes directories,
/// files, and symlinks.
#[derive(Debug)]
pub enum Kind {
    File {
        /// The open file, if it's open
        handle: Option<VirtualFileLock>,
        /// The path on the host system where the file is located
        /// This is deprecated and will be removed soon
        path: PathBuf,
        /// Marks the file as a special file that only one `fd` can exist for
        /// This is useful when dealing with host-provided special files that
        /// should be looked up by path
        /// TODO: clarify here?
        fd: Option<u32>,
    },
    Socket {
        /// Represents a networking socket
        socket: InodeSocket,
    },
    PipeTx {
        tx: PipeTx,
    },
    PipeRx {
        rx: PipeRx,
    },
    DuplexPipe {
        pipe: Pipe,
    },
    Epoll {
        state: Arc<EpollState>,
    },
    Dir {
        /// Parent directory
        parent: InodeWeakGuard,
        /// The path on the host system where the directory is located
        // TODO: wrap it like VirtualFile
        path: PathBuf,
        /// The entries of a directory are lazily filled.
        entries: HashMap<String, InodeGuard>,
    },
    /// The same as Dir but without the irrelevant bits
    /// The root is immutable after creation; generally the Kind::Root
    /// branch of whatever code you're writing will be a simpler version of
    /// your Kind::Dir logic
    Root {
        entries: HashMap<String, InodeGuard>,
    },
    /// The first two fields are data _about_ the symlink; the last field is
    /// the data _inside_ the symlink.
    Symlink {
        /// Whether the link came from the backing filesystem or from a WASI
        /// `path_symlink` call. Backing links are resolved within their mount;
        /// virtual links are resolved from the WASIX virtual root.
        symlink_kind: SymlinkKind,
        /// Full path to the symlink from the WASIX virtual root, with no
        /// leading slash.
        path_to_symlink: PathBuf,
        /// the value of the symlink as a relative path
        relative_path: PathBuf,
    },
    Buffer {
        buffer: Vec<u8>,
    },
    EventNotifications {
        inner: Arc<NotificationInner>,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum SymlinkKind {
    Backing,
    Virtual,
}

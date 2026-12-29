// TODO: currently, hard links are broken in the presence or renames.
// It is impossible to fix them with the current setup, since a hard
// link must point to the actual file rather than its path, but the
// only way we can get to a file on a FileSystem instance is by going
// through its respective FileOpener and giving it a path as input.
// TODO: refactor away the InodeVal type
//
// ## FD map / inode lock order
//
// When both locks are needed: acquire `fd_map` before `inode`, never the reverse.
// Do not hold an `inode` lock while waiting on `fd_map`. Mutations that install or
// remove map entries (`insert`, `remove`, `acquire_handle`, `drop_one_handle`) must
// run under `fd_map.write()`. Capture `VirtualFile` handles (or cloned `Fd` data)
// under the map lock before any `await`; never resolve I/O by fd number after dropping
// the lock.

mod fd;
mod fd_list;
mod inode_guard;
mod notification;
mod path_posix;
mod proc_mounts;

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, RwLock, Weak,
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    },
    task::{Context, Poll},
};

use crate::{
    net::socket::InodeSocketKind,
    state::{Stderr, Stdin, Stdout},
};
use futures::{Future, future::BoxFuture};
use tracing::{debug, trace, warn};
use virtual_fs::{
    ArcFileSystem, FileKey, FileSystem, FsError, MountFileSystem, OpenOptions, OverlayFileSystem,
    SubtreeFileSystem, TmpFileSystem, VirtualFile, limiter::DynFsMemoryLimiter,
};
use wasmer_config::package::PackageId;
use wasmer_wasix_types::{
    types::{__WASI_STDERR_FILENO, __WASI_STDIN_FILENO, __WASI_STDOUT_FILENO},
    wasi::{
        Errno, Fd as WasiFd, Fdflags, Fdflagsext, Fdstat, Filesize, Filestat, Filetype, Fsstat,
        Preopentype, Prestat, PrestatEnum, Rights, Socktype,
    },
};

pub(crate) use self::fd::VirtualFileLock;
pub use self::fd::{Fd, FdInner, InodeVal, Kind, OpenFileDescription, SymlinkKind};
pub(crate) use self::fd_list::FdList;
pub(crate) use self::inode_guard::{
    InodeValFilePollGuard, InodeValFilePollGuardJoin, InodeValFilePollGuardMode,
    InodeValFileReadGuard, InodeValFileWriteGuard, WasiStateFileGuard,
};
pub use self::notification::NotificationInner;
pub(crate) use self::path_posix::{NoEntryName, PosixPath, PosixPathBuf, PosixPathComponent};
use crate::{
    ALL_RIGHTS,
    bin_factory::BinaryPackage,
    os::task::file_locks::{FcntlLockOwner, FileLockTable},
    state::PreopenedDir,
};

// POSIX bounds descriptor numbers by the process fd limit (`OPEN_MAX`,
// `RLIMIT_NOFILE` on Linux). Other OSes commonly override the default, so
// use a Linux-like 64k ceiling until WASIX models per-process fd limits.
pub(crate) const MAX_FD: WasiFd = (64 * 1024) - 1;
/// The file type of a pipe in a Linux `st_mode`.
const S_IFIFO: u32 = 0o010000;
/// Where a program starts to look for its folders (WASI preview1).
const FIRST_FOLDER_FD: WasiFd = 3;

pub(crate) struct FlushPoller {
    pub(crate) file: VirtualFileLock,
}

/// Result of removing an fd under `fd_map.write()`, with an optional flush target
/// captured before `drop_one_handle` may clear the inode handle.
pub(crate) struct CloseFdOutcome {
    pub skipped_preopen: bool,
    pub removed: bool,
    pub flush_target: Option<VirtualFileLock>,
}

impl CloseFdOutcome {
    fn not_found() -> Self {
        Self {
            skipped_preopen: false,
            removed: false,
            flush_target: None,
        }
    }
}

impl Future for FlushPoller {
    type Output = Result<(), Errno>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut file = self.file.write().unwrap();
        Pin::new(file.as_mut())
            .poll_flush(cx)
            .map_err(|_| Errno::Io)
    }
}

/// the fd value of the virtual root
///
/// Used for interacting with the file system when it has no
/// pre-opened file descriptors at the root level. Normally
/// a WASM process will do this in the libc initialization stage
/// however that does not happen when the WASM process has never
/// been run. Further that logic could change at any time in libc
/// which would then break functionality. Instead we use this fixed
/// file descriptor
///
/// This is especially important for fuse mounting journals which
/// use the same syscalls as a normal WASI application but do not
/// run the libc initialization logic
///
/// The value lies above [`MAX_FD`], outside the numbers a guest can
/// allocate or `dup2` onto, so it always means the root. The guest's own
/// fd 3 is the root preopen that `create_rootfd` makes; like every other
/// fd it can be replaced with `dup2` (posix_spawn file actions in libuv
/// park stdio fds at 3), and the engine's path lookups keep working.
pub const VIRTUAL_ROOT_FD: WasiFd = WasiFd::MAX - 1;

/// The root inode and stdio inodes are the first inodes in the
/// file system tree
pub const FS_STDIN_INO: Inode = Inode(10);
pub const FS_STDOUT_INO: Inode = Inode(11);
pub const FS_STDERR_INO: Inode = Inode(12);
pub const FS_ROOT_INO: Inode = Inode(13);

const STDIN_DEFAULT_RIGHTS: Rights = {
    // This might seem a bit overenineered, but it's the only way I
    // discovered for getting the values in a const environment
    Rights::from_bits_truncate(
        Rights::FD_DATASYNC.bits()
            | Rights::FD_READ.bits()
            | Rights::FD_SYNC.bits()
            | Rights::FD_ADVISE.bits()
            | Rights::FD_FILESTAT_GET.bits()
            | Rights::FD_FDSTAT_SET_FLAGS.bits()
            | Rights::POLL_FD_READWRITE.bits(),
    )
};
const STDOUT_DEFAULT_RIGHTS: Rights = {
    // This might seem a bit overenineered, but it's the only way I
    // discovered for getting the values in a const environment
    Rights::from_bits_truncate(
        Rights::FD_DATASYNC.bits()
            | Rights::FD_SYNC.bits()
            | Rights::FD_WRITE.bits()
            | Rights::FD_ADVISE.bits()
            | Rights::FD_FILESTAT_GET.bits()
            | Rights::FD_FDSTAT_SET_FLAGS.bits()
            | Rights::POLL_FD_READWRITE.bits(),
    )
};
const STDERR_DEFAULT_RIGHTS: Rights = STDOUT_DEFAULT_RIGHTS;

/// A completely arbitrary "big enough" number used as the upper limit for
/// the number of symlinks that can be traversed when resolving a path
pub const MAX_SYMLINKS: u32 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Inode(u64);

impl Inode {
    pub fn as_u64(&self) -> u64 {
        self.0
    }

    pub fn from_path(str: &str) -> Self {
        Inode(xxhash_rust::xxh64::xxh64(str.as_bytes(), 0))
    }
}

#[derive(Debug, Clone)]
pub struct InodeGuard {
    ino: Inode,
    inner: Arc<InodeVal>,

    // This exists because self.inner doesn't really represent the
    // number of FDs referencing this InodeGuard. We need that number
    // so we can know when to drop the file handle, which should result
    // in the backing file (which may be a host file) getting closed.
    open_handles: Arc<AtomicI32>,
}
impl InodeGuard {
    pub fn ino(&self) -> Inode {
        self.ino
    }

    pub fn downgrade(&self) -> InodeWeakGuard {
        InodeWeakGuard {
            ino: self.ino,
            open_handles: self.open_handles.clone(),
            inner: Arc::downgrade(&self.inner),
        }
    }

    pub fn ref_cnt(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    pub fn handle_count(&self) -> u32 {
        self.open_handles.load(Ordering::SeqCst) as u32
    }

    pub fn acquire_handle(&self) {
        let prev_handles = self.open_handles.fetch_add(1, Ordering::SeqCst);
        trace!(ino = %self.ino.0, new_count = %(prev_handles + 1), "acquiring handle for InodeGuard");
    }

    pub fn drop_one_handle(&self) {
        let prev_handles = self.open_handles.fetch_sub(1, Ordering::SeqCst);

        trace!(ino = %self.ino.0, %prev_handles, "dropping handle for InodeGuard");

        // If this wasn't the last handle, nothing else to do...
        if prev_handles > 1 {
            return;
        }

        // ... otherwise, drop the VirtualFile reference
        let mut guard = self.inner.write();

        // Must have at least one open handle before we can drop.
        // This check happens after `inner` is locked so we can
        // poison the lock and keep people from using this (possibly
        // corrupt) InodeGuard.
        if prev_handles != 1 {
            panic!("InodeGuard handle dropped too many times");
        }

        // Re-check the open handles to account for race conditions
        if self.open_handles.load(Ordering::SeqCst) != 0 {
            return;
        }

        let ino = self.ino.0;
        trace!(%ino, "InodeGuard has no more open handles");

        match guard.deref_mut() {
            Kind::File { handle, .. } if handle.is_some() => {
                let file_ref_count = Arc::strong_count(handle.as_ref().unwrap());
                trace!(%file_ref_count, %ino, "dropping file handle");
                drop(handle.take().unwrap());
            }
            Kind::PipeRx { rx } => {
                trace!(%ino, "closing pipe rx");
                rx.close();
            }
            Kind::PipeTx { tx } => {
                trace!(%ino, "closing pipe tx");
                tx.close();
            }
            _ => (),
        }
    }
}
impl std::ops::Deref for InodeGuard {
    type Target = InodeVal;
    fn deref(&self) -> &Self::Target {
        self.inner.deref()
    }
}

#[derive(Debug, Clone)]
pub struct InodeWeakGuard {
    ino: Inode,
    // Needed for when we want to upgrade back. We don't exactly
    // care too much when the AtomicI32 is dropped, so this is
    // a strong reference to keep things simple.
    open_handles: Arc<AtomicI32>,
    inner: Weak<InodeVal>,
}
impl InodeWeakGuard {
    pub fn ino(&self) -> Inode {
        self.ino
    }
    pub fn upgrade(&self) -> Option<InodeGuard> {
        Weak::upgrade(&self.inner).map(|inner| InodeGuard {
            ino: self.ino,
            open_handles: self.open_handles.clone(),
            inner,
        })
    }
}

#[derive(Debug)]
struct EphemeralSymlinkEntry {
    path_to_symlink: PathBuf,
    relative_path: PathBuf,
}

#[derive(Debug)]
#[warn(unused)]
enum ComponentResolution {
    Create {
        kind: Kind,
        name: String,
        entry_name: String,
        is_ephemeral: bool,
    },
    BackingSymlink {
        file: PathBuf,
        link_value: PathBuf,
        entry_name: String,
    },
    #[cfg(unix)]
    Special {
        kind: Kind,
        name: Cow<'static, str>,
        entry_name: String,
        stat: Filestat,
    },
}

#[derive(Debug)]
struct WasiInodesProtected {
    lookup: HashMap<Inode, Weak<InodeVal>>,
    /// How many files without a path were made: pipes, sockets and the like.
    nameless: u64,
}

#[derive(Clone, Debug)]
pub struct WasiInodes {
    protected: Arc<RwLock<WasiInodesProtected>>,
}

impl WasiInodes {
    pub fn new() -> Self {
        Self {
            protected: Arc::new(RwLock::new(WasiInodesProtected {
                lookup: Default::default(),
                nameless: 0,
            })),
        }
    }

    /// What tells a file without a path from the others of its kind.
    fn nameless_key(&self, kind: &str) -> String {
        let mut guard = self.protected.write().unwrap();
        guard.nameless += 1;
        format!("{kind}:[{}]", guard.nameless)
    }

    /// adds another value to the inodes
    pub fn add_inode_val(&self, val: InodeVal) -> InodeGuard {
        let val = Arc::new(val);
        let st_ino = {
            let guard = val.stat.read().unwrap();
            guard.st_ino
        };

        let mut guard = self.protected.write().unwrap();
        let ino = Inode(st_ino);
        guard.lookup.insert(ino, Arc::downgrade(&val));

        // every 100 calls we clear out dead weaks
        if guard.lookup.len() % 100 == 1 {
            guard.lookup.retain(|_, v| Weak::strong_count(v) > 0);
        }

        let open_handles = Arc::new(AtomicI32::new(0));

        InodeGuard {
            ino,
            open_handles,
            inner: val,
        }
    }

    /// Get the `VirtualFile` object at stdout mutably
    pub(crate) fn stdout_mut(fd_map: &RwLock<FdList>) -> Result<InodeValFileWriteGuard, FsError> {
        Self::std_dev_get_mut(fd_map, __WASI_STDOUT_FILENO)
    }

    /// Get the `VirtualFile` object at stderr mutably
    pub(crate) fn stderr_mut(fd_map: &RwLock<FdList>) -> Result<InodeValFileWriteGuard, FsError> {
        Self::std_dev_get_mut(fd_map, __WASI_STDERR_FILENO)
    }

    /// Get the `VirtualFile` object at stdin
    /// TODO: Review why this is dead
    #[allow(dead_code)]
    pub(crate) fn stdin(fd_map: &RwLock<FdList>) -> Result<InodeValFileReadGuard, FsError> {
        Self::std_dev_get(fd_map, __WASI_STDIN_FILENO)
    }
    /// Get the `VirtualFile` object at stdin mutably
    pub(crate) fn stdin_mut(fd_map: &RwLock<FdList>) -> Result<InodeValFileWriteGuard, FsError> {
        Self::std_dev_get_mut(fd_map, __WASI_STDIN_FILENO)
    }

    /// Internal helper function to get a standard device handle.
    /// Expects one of `__WASI_STDIN_FILENO`, `__WASI_STDOUT_FILENO`, `__WASI_STDERR_FILENO`.
    fn std_dev_get(fd_map: &RwLock<FdList>, fd: WasiFd) -> Result<InodeValFileReadGuard, FsError> {
        if let Some(fd) = fd_map.read().unwrap().get(fd) {
            let guard = fd.inode.read();
            if let Kind::File {
                handle: Some(handle),
                ..
            } = guard.deref()
            {
                Ok(InodeValFileReadGuard::new(handle))
            } else {
                // Our public API should ensure that this is not possible
                Err(FsError::NotAFile)
            }
        } else {
            // this should only trigger if we made a mistake in this crate
            Err(FsError::NoDevice)
        }
    }
    /// Internal helper function to mutably get a standard device handle.
    /// Expects one of `__WASI_STDIN_FILENO`, `__WASI_STDOUT_FILENO`, `__WASI_STDERR_FILENO`.
    fn std_dev_get_mut(
        fd_map: &RwLock<FdList>,
        fd: WasiFd,
    ) -> Result<InodeValFileWriteGuard, FsError> {
        if let Some(fd) = fd_map.read().unwrap().get(fd) {
            let guard = fd.inode.read();
            if let Kind::File {
                handle: Some(handle),
                ..
            } = guard.deref()
            {
                Ok(InodeValFileWriteGuard::new(handle))
            } else {
                // Our public API should ensure that this is not possible
                Err(FsError::NotAFile)
            }
        } else {
            // this should only trigger if we made a mistake in this crate
            Err(FsError::NoDevice)
        }
    }
}

impl Default for WasiInodes {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct WasiFsRoot {
    root: Arc<MountFileSystem>,
    memory_limiter: Option<DynFsMemoryLimiter>,
}

impl WasiFsRoot {
    pub fn from_mount_fs(root: MountFileSystem) -> Self {
        Self {
            root: Arc::new(root),
            memory_limiter: None,
        }
    }

    pub fn from_filesystem(fs: Arc<dyn FileSystem + Send + Sync>) -> Self {
        let root = MountFileSystem::new();
        root.mount(Path::new("/"), fs)
            .expect("mounting the root fs on an empty mount fs should succeed");

        Self {
            root: Arc::new(root),
            memory_limiter: None,
        }
    }

    pub fn with_memory_limiter_opt(mut self, limiter: Option<DynFsMemoryLimiter>) -> Self {
        self.memory_limiter = limiter;
        self
    }

    pub(crate) fn memory_limiter(&self) -> Option<&DynFsMemoryLimiter> {
        self.memory_limiter.as_ref()
    }

    pub(crate) fn root(&self) -> &Arc<MountFileSystem> {
        &self.root
    }

    pub(crate) fn writable_root(&self) -> Option<TmpFileSystem> {
        let root = self.root.filesystem_at(Path::new("/"))?;
        find_writable_root(root.as_ref())
    }

    pub(crate) fn stack_root_filesystem(
        &self,
        lower: Arc<dyn FileSystem + Send + Sync>,
    ) -> Result<(), FsError> {
        let current = self
            .root
            .filesystem_at(Path::new("/"))
            .ok_or(FsError::EntryNotFound)?;
        let overlay =
            OverlayFileSystem::new(ArcFileSystem::new(current), [ArcFileSystem::new(lower)]);
        self.root.set_mount(Path::new("/"), Arc::new(overlay))
    }
}

fn find_writable_root(fs: &(dyn FileSystem + Send + Sync)) -> Option<TmpFileSystem> {
    if let Some(tmp) = fs.upcast_any_ref().downcast_ref::<TmpFileSystem>() {
        return Some(tmp.clone());
    }

    if let Some(arc_fs) = fs.upcast_any_ref().downcast_ref::<ArcFileSystem>() {
        return find_writable_root(arc_fs.inner().as_ref());
    }

    if let Some(overlay) = fs
        .upcast_any_ref()
        .downcast_ref::<OverlayFileSystem<ArcFileSystem, Vec<Arc<dyn FileSystem + Send + Sync>>>>()
    {
        return find_writable_root(overlay.primary());
    }

    if let Some(overlay) = fs
        .upcast_any_ref()
        .downcast_ref::<OverlayFileSystem<ArcFileSystem, [ArcFileSystem; 1]>>()
    {
        return find_writable_root(overlay.primary());
    }

    None
}

impl WasiFsRoot {
    /// The normalised absolute path, when `path` lies in the engine's `/proc`
    /// view: it is at or below `/proc` and the guest's root has no `/proc`.
    fn proc_path(&self, path: &Path) -> Option<PathBuf> {
        // Most paths do not name /proc at all: answer them without allocating.
        if !path
            .as_os_str()
            .as_encoded_bytes()
            .windows(4)
            .any(|w| w == b"proc")
        {
            return None;
        }
        let mut abs = PathBuf::from("/");
        for component in path.components() {
            match component {
                std::path::Component::Normal(part) => abs.push(part),
                std::path::Component::ParentDir => {
                    abs.pop();
                }
                _ => {}
            }
        }
        if !proc_mounts::under_proc(&abs)
            || self.root.metadata(Path::new(proc_mounts::PROC_DIR)).is_ok()
        {
            return None;
        }
        Some(abs)
    }

    /// Whether `path` is the folder `/` and the engine's `/proc` view is one of
    /// its entries.
    fn lists_proc(&self, path: &Path) -> bool {
        path.components().all(|c| {
            matches!(
                c,
                std::path::Component::RootDir | std::path::Component::CurDir
            )
        }) && self.proc_path(Path::new(proc_mounts::PROC_DIR)).is_some()
    }

    fn proc_node(&self, path: &Path) -> Option<virtual_fs::Result<proc_mounts::ProcNode>> {
        self.proc_path(path)
            .map(|p| proc_mounts::proc_node(&p).ok_or(FsError::EntryNotFound))
    }

    fn proc_metadata(&self, path: &Path) -> Option<virtual_fs::Result<virtual_fs::Metadata>> {
        self.proc_node(path)
            .map(|node| node.map(|node| proc_mounts::proc_metadata(node, &self.root)))
    }

    /// Whether `path` is `/proc/self/exe` of the `/proc` view.
    pub(crate) fn is_proc_self_exe(&self, path: &Path) -> bool {
        matches!(
            self.proc_node(path),
            Some(Ok(proc_mounts::ProcNode::SelfExe))
        )
    }

    /// Writes below `/proc` are refused: the view is read-only.
    fn refuse_in_proc(&self, path: &Path) -> virtual_fs::Result<()> {
        match self.proc_path(path) {
            Some(_) => Err(FsError::PermissionDenied),
            None => Ok(()),
        }
    }
}

/// The guest id of a file owner: `owner` as the backend has it, `own` the
/// engine process's own id on the host, `instance` the id the guest runs as.
pub(crate) fn guest_owner_id(owner: Option<u32>, own: Option<u32>, instance: u32) -> u32 {
    match owner {
        None => instance,
        Some(id) if Some(id) == own => instance,
        Some(_) => crate::OVERFLOW_ID,
    }
}

/// The guest (uid, gid) of a file: an owner the guest recorded as it is, a
/// host owner mapped with [`guest_owner_id`], and no owner as the instance's
/// own (`instance`, the ids the instance started as).
pub(crate) fn guest_owner(
    owner: Option<virtual_fs::Owner>,
    own: (Option<u32>, Option<u32>),
    instance: (u32, u32),
) -> (u32, u32) {
    match owner {
        Some(virtual_fs::Owner::Guest { uid, gid }) => (uid, gid),
        Some(virtual_fs::Owner::Host { uid, gid }) => (
            guest_owner_id(Some(uid), own.0, instance.0),
            guest_owner_id(Some(gid), own.1, instance.1),
        ),
        None => instance,
    }
}

/// The engine process's effective user and group id on the host.
fn host_ids() -> (Option<u32>, Option<u32>) {
    #[cfg(unix)]
    {
        // SAFETY: geteuid and getegid have no preconditions and cannot fail.
        unsafe { (Some(libc::geteuid()), Some(libc::getegid())) }
    }
    #[cfg(not(unix))]
    {
        (None, None)
    }
}

impl FileSystem for WasiFsRoot {
    fn readlink(&self, path: &Path) -> virtual_fs::Result<PathBuf> {
        if let Some(node) = self.proc_node(path) {
            return match node? {
                proc_mounts::ProcNode::SelfExe => Err(FsError::EntryNotFound),
                _ => Err(FsError::InvalidInput),
            };
        }
        self.root.readlink(path)
    }

    fn set_mode(&self, path: &Path, mode: u32) -> virtual_fs::Result<()> {
        self.root.set_mode(path, mode)
    }

    fn set_owner(&self, path: &Path, uid: u32, gid: u32) -> virtual_fs::Result<()> {
        self.root.set_owner(path, uid, gid)
    }

    fn set_times(
        &self,
        path: &Path,
        atime: Option<u64>,
        mtime: Option<u64>,
    ) -> virtual_fs::Result<()> {
        self.root.set_times(path, atime, mtime)
    }

    fn create_dir_mode(&self, path: &Path, mode: u32) -> virtual_fs::Result<()> {
        self.root.create_dir_mode(path, mode)
    }

    fn read_dir(&self, path: &Path) -> virtual_fs::Result<virtual_fs::ReadDir> {
        if let Some(node) = self.proc_node(path) {
            return match node? {
                proc_mounts::ProcNode::Dir => Ok(virtual_fs::ReadDir::new(
                    proc_mounts::proc_dir_entries(&self.proc_path(path).unwrap(), &self.root),
                )),
                proc_mounts::ProcNode::Mounts | proc_mounts::ProcNode::SelfExe => {
                    Err(FsError::BaseNotDirectory)
                }
            };
        }
        let entries = self.root.read_dir(path)?;
        if self.lists_proc(path) {
            let mut all: Vec<_> = entries.filter_map(|e| e.ok()).collect();
            all.push(proc_mounts::proc_root_entry(&self.root));
            return Ok(virtual_fs::ReadDir::new(all));
        }
        Ok(entries)
    }

    fn list_dir(&self, path: &Path) -> virtual_fs::Result<Vec<virtual_fs::ListedEntry>> {
        if self.lists_proc(path) || self.proc_path(path).is_some() {
            return virtual_fs::listed(self.read_dir(path)?);
        }
        self.root.list_dir(path)
    }

    fn check_list_dir(&self, path: &Path) -> virtual_fs::Result<()> {
        if self.lists_proc(path) || self.proc_path(path).is_some() {
            return Ok(());
        }
        self.root.check_list_dir(path)
    }

    fn create_dir(&self, path: &Path) -> virtual_fs::Result<()> {
        self.refuse_in_proc(path)?;
        self.root.create_dir(path)
    }

    fn create_symlink(&self, source: &Path, target: &Path) -> virtual_fs::Result<()> {
        self.refuse_in_proc(target)?;
        self.root.create_symlink(source, target)
    }

    fn hard_link(&self, source: &Path, target: &Path) -> virtual_fs::Result<()> {
        self.refuse_in_proc(source)?;
        self.refuse_in_proc(target)?;
        self.root.hard_link(source, target)
    }

    fn remove_dir(&self, path: &Path) -> virtual_fs::Result<()> {
        self.refuse_in_proc(path)?;
        self.root.remove_dir(path)
    }

    fn rename<'a>(&'a self, from: &Path, to: &Path) -> BoxFuture<'a, virtual_fs::Result<()>> {
        let refused = self
            .refuse_in_proc(from)
            .and_then(|_| self.refuse_in_proc(to));
        let from = from.to_owned();
        let to = to.to_owned();
        let this = self.clone();
        Box::pin(async move {
            refused?;
            this.root.rename(&from, &to).await
        })
    }

    fn metadata(&self, path: &Path) -> virtual_fs::Result<virtual_fs::Metadata> {
        if self.is_proc_self_exe(path) {
            // Following the link: the shared view has no program to point at.
            return Err(FsError::EntryNotFound);
        }
        if let Some(md) = self.proc_metadata(path) {
            return md;
        }
        self.root.metadata(path)
    }

    fn symlink_metadata(&self, path: &Path) -> virtual_fs::Result<virtual_fs::Metadata> {
        if let Some(md) = self.proc_metadata(path) {
            return md;
        }
        self.root.symlink_metadata(path)
    }

    fn remove_file(&self, path: &Path) -> virtual_fs::Result<()> {
        self.refuse_in_proc(path)?;
        self.root.remove_file(path)
    }

    fn new_open_options(&self) -> OpenOptions<'_> {
        OpenOptions::new(self)
    }

    fn statfs(&self, path: &Path) -> virtual_fs::Result<virtual_fs::FsStats> {
        if let Some(node) = self.proc_node(path) {
            node?;
            return Ok(proc_mounts::proc_statfs());
        }
        self.root.statfs(path)
    }

    fn lock_key_at(&self, path: &Path) -> Option<FileKey> {
        self.root.lock_key_at(path)
    }

    fn sync_dir(&self, path: &Path) -> virtual_fs::Result<()> {
        self.root.sync_dir(path)
    }
}

impl virtual_fs::FileOpener for WasiFsRoot {
    fn open(
        &self,
        path: &Path,
        conf: &virtual_fs::OpenOptionsConfig,
    ) -> virtual_fs::Result<Box<dyn VirtualFile + Send + Sync + 'static>> {
        if let Some(node) = self.proc_node(path) {
            if conf.write || conf.append || conf.truncate || conf.create || conf.create_new {
                return Err(FsError::PermissionDenied);
            }
            return match node? {
                proc_mounts::ProcNode::Mounts => Ok(Box::new(virtual_fs::StaticFile::new(
                    proc_mounts::render_mounts(&self.root).into_bytes(),
                ))),
                proc_mounts::ProcNode::Dir => Err(FsError::NotAFile),
                proc_mounts::ProcNode::SelfExe => Err(FsError::EntryNotFound),
            };
        }
        self.root
            .new_open_options()
            .options(conf.clone())
            .open(path)
    }
}

/// The entries of one directory as `fd_readdir` serves them: name, file type and inode.
pub type DirListing = Arc<Vec<(String, Filetype, u64)>>;

/// Warning, modifying these fields directly may cause invariants to break and
/// should be considered unsafe.  These fields may be made private in a future release
///
/// Lock order when touching both the fd map and an inode: **`fd_map` first, then
/// `inode`**. Prefer the `*_locked` helpers on [`WasiFs`] (`insert_fd_locked`,
/// `clone_fd_locked`, `close_fd_locked`, `dup2_at`) so handle counts and map slots
/// stay consistent under concurrency.
pub struct WasiFs {
    //pub repo: Repo,
    /// The folder descriptors (preopens) of the running program, in the order
    /// they were made, each under the number the program found it at when it
    /// started. Its libc remembers these numbers for good. The program may put
    /// something else there (`exec 3>&1`), so the entry is kept here as well:
    /// see [`Self::get_dir_fd`] and [`Self::seat_folders`].
    folders: RwLock<Vec<(WasiFd, Fd)>>,
    pub fd_map: RwLock<FdList>,
    pub current_dir: Mutex<String>,
    pub root_fs: WasiFsRoot,
    pub root_inode: InodeGuard,
    pub has_unioned: Mutex<HashSet<PackageId>>,
    ephemeral_symlinks: Arc<RwLock<HashMap<PathBuf, EphemeralSymlinkEntry>>>,
    /// The guest path of the program this process runs, the target of
    /// `/proc/self/exe`. Each process has its own: a fork copies it, and a
    /// spawn or exec sets the path of the program it loads.
    exe_path: RwLock<Option<String>>,
    /// Rights each preopen was configured with. Every path operation is capped
    /// by the ceiling of the preopen that owns what it resolves to, however
    /// the path got there. Keyed by inode identity: inode numbers derive from
    /// the backing path, so two aliases of one directory would collide.
    preopen_ceilings: RwLock<Vec<(InodeGuard, Rights)>>,

    // TODO: remove
    // using an atomic is a hack to enable customization after construction,
    // but it shouldn't be necessary
    // It should not be necessary at all.
    is_wasix: AtomicBool,

    // The preopens when this was initialized
    pub(crate) init_preopens: Vec<PreopenedDir>,
    // The virtual file system preopens when this was initialized
    pub(crate) init_vfs_preopens: Vec<String>,

    /// The process whose fcntl record locks a close in this fd table
    /// releases. Set by the process's first fd_lock_range; a forked table
    /// starts without one, as the child is another process.
    fcntl_lock_owner: Mutex<Option<FcntlLockOwner>>,
}

impl WasiFs {
    fn writable_package_mount(
        fs: Arc<dyn FileSystem + Send + Sync>,
        limiter: Option<&DynFsMemoryLimiter>,
    ) -> Arc<dyn FileSystem + Send + Sync> {
        let upper = TmpFileSystem::new();
        if let Some(limiter) = limiter {
            upper.set_memory_limiter(limiter.clone());
        }

        Arc::new(OverlayFileSystem::new(upper, [ArcFileSystem::new(fs)]))
    }

    pub fn is_wasix(&self) -> bool {
        // NOTE: this will only be set once very early in the instance lifetime,
        // so Relaxed should be okay.
        self.is_wasix.load(Ordering::Relaxed)
    }

    pub fn set_is_wasix(&self, is_wasix: bool) {
        self.is_wasix.store(is_wasix, Ordering::SeqCst);
    }

    pub(crate) fn register_ephemeral_symlink(
        &self,
        full_path: PathBuf,
        path_to_symlink: PathBuf,
        relative_path: PathBuf,
    ) {
        let mut guard = self.ephemeral_symlinks.write().unwrap();
        guard.insert(
            PosixPath::from_path(&full_path)
                .normalize_virtual_symlink_key()
                .into_path_buf(),
            EphemeralSymlinkEntry {
                path_to_symlink: PosixPath::from_path(&path_to_symlink)
                    .normalize_virtual_symlink_key()
                    .into_path_buf(),
                relative_path,
            },
        );
    }

    /// The guest path of the program this process runs (`/proc/self/exe`).
    pub fn exe_path(&self) -> Option<String> {
        self.exe_path.read().unwrap().clone()
    }

    /// Sets the guest path of the program this process runs. It should be
    /// absolute. `.` and `..` are taken out (a spawn of `./main.wasm` in `/home`
    /// arrives as `/home/./main.wasm`), so `/proc/self/exe` holds `/home/main.wasm`
    /// as on Linux.
    pub fn set_exe_path(&self, path: impl Into<String>) {
        let path = path.into();
        let path = if path.starts_with('/') {
            PosixPath::new(&path)
                .normalize_virtual_symlink_key()
                .as_str()
                .to_string()
        } else {
            path
        };
        *self.exe_path.write().unwrap() = Some(path);
    }

    /// Replaces the program path, `None` included.
    pub(crate) fn replace_exe_path(&self, path: Option<String>) {
        *self.exe_path.write().unwrap() = path;
    }

    /// `/proc/self/exe` of this process as a virtual symlink, like an
    /// ephemeral one: the link's key and its target. `None` when `full_path` is
    /// not that node or the process has no program path.
    fn proc_self_exe_at(&self, full_path: &Path) -> Option<(PathBuf, PathBuf)> {
        if !self.root_fs.is_proc_self_exe(full_path) {
            return None;
        }
        let exe = self.exe_path()?;
        let key = PosixPath::from_path(full_path)
            .normalize_virtual_symlink_key()
            .into_path_buf();
        Some((key, PathBuf::from(exe)))
    }

    pub(crate) fn ephemeral_symlink_at(&self, full_path: &Path) -> Option<(PathBuf, PathBuf)> {
        let guard = self.ephemeral_symlinks.read().unwrap();
        let key = PosixPath::from_path(full_path)
            .normalize_virtual_symlink_key()
            .into_path_buf();
        let entry = guard.get(&key)?;
        Some((entry.path_to_symlink.clone(), entry.relative_path.clone()))
    }

    pub(crate) fn unregister_ephemeral_symlink(&self, full_path: &Path) {
        let mut guard = self.ephemeral_symlinks.write().unwrap();
        let key = PosixPath::from_path(full_path)
            .normalize_virtual_symlink_key()
            .into_path_buf();
        guard.remove(&key);
    }

    /// Removes a symlink's backing file (if any) and drops its ephemeral record.
    ///
    /// A purely ephemeral (virtual) link has no host file, so `Noent` for a
    /// still-registered ephemeral link counts as success. Returns the `Errno`
    /// the syscall should report.
    pub(crate) fn remove_symlink_file(&self, host_path: &Path) -> Errno {
        match self
            .root_fs
            .remove_file(host_path)
            .map_err(fs_error_into_wasi_err)
        {
            Ok(()) => {
                self.unregister_ephemeral_symlink(host_path);
                Errno::Success
            }
            Err(Errno::Noent) if self.ephemeral_symlink_at(host_path).is_some() => {
                self.unregister_ephemeral_symlink(host_path);
                Errno::Success
            }
            Err(e) => e,
        }
    }

    /// The links below a directory that has moved go along with it.
    pub(crate) fn move_ephemeral_symlinks_below(&self, old_dir: &Path, new_dir: &Path) {
        let key = |path: &Path| {
            PosixPath::from_path(path)
                .normalize_virtual_symlink_key()
                .into_path_buf()
        };
        let (old_dir, new_dir) = (key(old_dir), key(new_dir));
        let mut guard = self.ephemeral_symlinks.write().unwrap();
        let below: Vec<PathBuf> = guard
            .keys()
            .filter(|link| link.starts_with(&old_dir))
            .cloned()
            .collect();
        for link in below {
            let Some(mut entry) = guard.remove(&link) else {
                continue;
            };
            let link = crate::syscalls::adjust_path(&link, &old_dir, &new_dir);
            entry.path_to_symlink = key(&self.rebase_symlink_location(&link));
            guard.insert(link, entry);
        }
    }

    pub(crate) fn move_ephemeral_symlink(
        &self,
        old_full_path: &Path,
        new_full_path: &Path,
        path_to_symlink: PathBuf,
        relative_path: PathBuf,
    ) {
        let old_key = PosixPath::from_path(old_full_path)
            .normalize_virtual_symlink_key()
            .into_path_buf();
        let new_key = PosixPath::from_path(new_full_path)
            .normalize_virtual_symlink_key()
            .into_path_buf();

        let mut guard = self.ephemeral_symlinks.write().unwrap();
        guard.remove(&old_key);
        guard.insert(
            new_key,
            EphemeralSymlinkEntry {
                path_to_symlink: PosixPath::from_path(&path_to_symlink)
                    .normalize_virtual_symlink_key()
                    .into_path_buf(),
                relative_path,
            },
        );
    }

    /// Forking the WasiState is used when either fork or vfork is called
    pub fn fork(&self) -> Self {
        Self {
            folders: RwLock::new(self.folders.read().unwrap().clone()),
            fd_map: RwLock::new(self.fd_map.read().unwrap().clone()),
            current_dir: Mutex::new(self.current_dir.lock().unwrap().clone()),
            is_wasix: AtomicBool::new(self.is_wasix.load(Ordering::Acquire)),
            root_fs: self.root_fs.clone(),
            root_inode: self.root_inode.clone(),
            has_unioned: Mutex::new(self.has_unioned.lock().unwrap().clone()),
            ephemeral_symlinks: self.ephemeral_symlinks.clone(),
            exe_path: RwLock::new(self.exe_path.read().unwrap().clone()),
            preopen_ceilings: RwLock::new(self.preopen_ceilings.read().unwrap().clone()),
            init_preopens: self.init_preopens.clone(),
            init_vfs_preopens: self.init_vfs_preopens.clone(),
            fcntl_lock_owner: Mutex::new(None),
        }
    }

    /// Closes all file descriptors marked CLOEXEC (except stdio and preopens).
    pub async fn close_cloexec_fds(&self) {
        let flush_targets = {
            let mut fd_map = self.fd_map.write().unwrap();
            let folders = self.folders.read().unwrap();
            let to_close: Vec<WasiFd> = fd_map
                .iter()
                .filter_map(|(k, v)| {
                    if v.inner.fd_flags.contains(Fdflagsext::CLOEXEC)
                        && !v.is_stdio
                        && !Self::is_folder_entry(&folders, k, v)
                    {
                        tracing::trace!(fd = %k, "Closing FD due to CLOEXEC flag");
                        Some(k)
                    } else {
                        None
                    }
                })
                .collect();
            drop(folders);
            let mut flush_targets = Vec::new();
            for fd in to_close {
                let outcome = self.close_fd_locked(&mut fd_map, fd);
                if let Some(target) = outcome.flush_target {
                    flush_targets.push(target);
                }
            }
            flush_targets
        };

        for file in flush_targets {
            Self::flush_file_best_effort(file).await;
        }
    }

    /// Whether `fd` still holds the folder that the program found there.
    fn is_folder_entry(folders: &[(WasiFd, Fd)], fd: WasiFd, entry: &Fd) -> bool {
        folders.iter().any(|(number, folder)| {
            *number == fd && Arc::ptr_eq(&folder.inode.inner, &entry.inode.inner)
        })
    }

    /// Gives a new program its folders. A program finds them by asking for the
    /// preopens from fd 3 on until one is missing, and it starts with the
    /// descriptors of the program before it, which may have put something else
    /// on these numbers. Each folder goes to the lowest free number from 3 on,
    /// so every number up to the last folder is open; [`Self::prestat_fd`]
    /// lets the search pass the others.
    pub(crate) fn seat_folders(&self) {
        let mut fd_map = self.fd_map.write().unwrap();
        let mut folders = self.folders.write().unwrap();
        for (number, folder) in folders.iter() {
            if fd_map
                .get(*number)
                .is_some_and(|entry| Arc::ptr_eq(&entry.inode.inner, &folder.inode.inner))
            {
                fd_map.remove(*number);
            }
        }
        for (number, folder) in folders.iter_mut() {
            *number = fd_map.insert_first_free_after(folder.clone(), FIRST_FOLDER_FD);
        }
    }

    /// Remembers `fd` as a folder of the program.
    fn add_folder(&self, fd: WasiFd) {
        if let Ok(entry) = self.get_fd(fd) {
            self.folders.write().unwrap().push((fd, entry));
        }
    }

    /// Forgets the folders, before they are made again.
    pub(crate) fn clear_folders(&self) {
        self.folders.write().unwrap().clear();
    }

    /// Closes all file descriptors, flushing captured handles after dropping the map lock.
    pub async fn close_all(&self) {
        let flush_targets = {
            let mut fd_map = self.fd_map.write().unwrap();
            let mut fds: HashSet<WasiFd> = fd_map.keys().collect();
            fds.insert(__WASI_STDOUT_FILENO);
            fds.insert(__WASI_STDERR_FILENO);

            let mut flush_targets = Vec::new();
            for fd in fds {
                let outcome = self.close_fd_locked(&mut fd_map, fd);
                if let Some(target) = outcome.flush_target {
                    flush_targets.push(target);
                }
            }

            // Preopens skipped by close_fd_locked remain until clear().
            for (_fd, fd_ref) in fd_map.iter().collect::<Vec<_>>() {
                if let Some(target) = Self::file_flush_target(&fd_ref.inode) {
                    flush_targets.push(target);
                }
            }
            fd_map.clear();
            flush_targets
        };

        for file in flush_targets {
            Self::flush_file_best_effort(file).await;
        }
    }

    /// Will conditionally union the binary file system with this one
    /// if it has not already been unioned
    pub async fn conditional_union(
        &self,
        binary: &BinaryPackage,
    ) -> Result<(), virtual_fs::FsError> {
        let Some(package_mounts) = &binary.package_mounts else {
            return Ok(());
        };

        let needs_to_be_unioned = self.has_unioned.lock().unwrap().insert(binary.id.clone());
        if !needs_to_be_unioned {
            return Ok(());
        }

        if let Some(root_layer) = &package_mounts.root_layer {
            self.root_fs
                .stack_root_filesystem(Self::writable_package_mount(
                    root_layer.clone(),
                    self.root_fs.memory_limiter(),
                ))?;
        }

        for mount in &package_mounts.mounts {
            let package =
                Self::writable_package_mount(mount.fs.clone(), self.root_fs.memory_limiter());
            match self.view_of_folder(&mount.guest_path) {
                // the folder has files already (the `/bin` of another package, or of the root layer): the package stacks below them, so the
                // files of both stay visible
                Some(current) => {
                    let lower: Arc<dyn FileSystem + Send + Sync> =
                        if mount.source_path == Path::new("/") {
                            package
                        } else {
                            Arc::new(SubtreeFileSystem::new(package, mount.source_path.clone()))
                        };
                    let stacked = OverlayFileSystem::new(
                        ArcFileSystem::new(current),
                        [ArcFileSystem::new(lower)],
                    );
                    self.root_fs
                        .root()
                        .set_mount(&mount.guest_path, Arc::new(stacked))?;
                }
                None => {
                    self.root_fs.root().mount_with_source(
                        &mount.guest_path,
                        &mount.source_path,
                        package,
                    )?;
                }
            }
        }

        Ok(())
    }

    /// The folder `path` as the root file system shows it now, as a file system of its own: the deepest mount that holds the folder,
    /// seen from the folder down. `None` when no file system has a folder there.
    fn view_of_folder(&self, path: &Path) -> Option<Arc<dyn FileSystem + Send + Sync>> {
        let wanted: PathBuf = Path::new("/").join(path.strip_prefix("/").unwrap_or(path));
        let best = self
            .root_fs
            .root()
            .mount_entries()
            .into_iter()
            .filter(|entry| wanted.starts_with(&entry.path))
            .max_by_key(|entry| entry.path.components().count())?;
        let inside = wanted.strip_prefix(&best.path).ok()?;
        let view: Arc<dyn FileSystem + Send + Sync> = Arc::new(SubtreeFileSystem::new(
            best.fs,
            best.source_path.join(inside),
        ));
        view.metadata(Path::new("/"))
            .ok()
            .filter(|meta| meta.is_dir())
            .map(|_| view)
    }

    /// Created for the builder API. like `new` but with more information
    pub(crate) fn new_with_preopen(
        inodes: &WasiInodes,
        preopens: &[PreopenedDir],
        vfs_preopens: &[String],
        fs_backing: WasiFsRoot,
    ) -> Result<Self, String> {
        let mut wasi_fs = Self::new_init(fs_backing, inodes, FS_ROOT_INO)?;
        wasi_fs.init_preopens = preopens.to_vec();
        wasi_fs.init_vfs_preopens = vfs_preopens.to_vec();
        wasi_fs.create_preopens(inodes, false)?;
        Ok(wasi_fs)
    }

    /// Converts a relative path into an absolute path
    pub(crate) fn relative_path_to_absolute(&self, path: String) -> String {
        if path.starts_with('/') {
            return path;
        }

        let current_dir = self.current_dir.lock().unwrap();
        format!("{}/{}", current_dir.trim_end_matches('/'), path)
    }

    /// Private helper function to init the filesystem, called in `new` and
    /// `new_with_preopen`
    fn new_init(
        fs_backing: WasiFsRoot,
        inodes: &WasiInodes,
        st_ino: Inode,
    ) -> Result<Self, String> {
        debug!("Initializing WASI filesystem");

        let stat = Filestat {
            st_filetype: Filetype::Directory,
            st_ino: st_ino.as_u64(),
            ..Filestat::default()
        };
        let root_kind = Kind::Root {
            entries: HashMap::new(),
        };
        let root_inode = inodes.add_inode_val(InodeVal {
            stat: RwLock::new(stat),
            is_preopened: true,
            name: RwLock::new("/".into()),
            kind: RwLock::new(root_kind),
        });

        let wasi_fs = Self {
            folders: RwLock::new(vec![]),
            fd_map: RwLock::new(FdList::new()),
            current_dir: Mutex::new("/".to_string()),
            is_wasix: AtomicBool::new(false),
            root_fs: fs_backing,
            root_inode,
            has_unioned: Mutex::new(HashSet::new()),
            ephemeral_symlinks: Arc::new(RwLock::new(HashMap::new())),
            exe_path: RwLock::new(None),
            preopen_ceilings: RwLock::new(Vec::new()),
            init_preopens: Default::default(),
            init_vfs_preopens: Default::default(),
            fcntl_lock_owner: Mutex::new(None),
        };
        wasi_fs.create_stdin(inodes);
        wasi_fs.create_stdout(inodes);
        wasi_fs.create_stderr(inodes);
        wasi_fs.create_rootfd()?;

        Ok(wasi_fs)
    }

    /// This function is like create dir all, but it also opens it.
    /// Function is unsafe because it may break invariants and hasn't been tested.
    /// This is an experimental function and may be removed
    ///
    /// # Safety
    /// - Virtual directories created with this function must not conflict with
    ///   the standard operation of the WASI filesystem.  This is vague and
    ///   unlikely in practice.  [Join the discussion](https://github.com/wasmerio/wasmer/issues/1219)
    ///   for what the newer, safer WASI FS APIs should look like.
    #[allow(dead_code)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn open_dir_all(
        &mut self,
        inodes: &WasiInodes,
        base: WasiFd,
        name: String,
        rights: Rights,
        rights_inheriting: Rights,
        flags: Fdflags,
        fd_flags: Fdflagsext,
    ) -> Result<WasiFd, FsError> {
        // TODO: check permissions here? probably not, but this should be
        // an explicit choice, so justify it in a comment when we remove this one
        let mut cur_inode = self.get_fd_inode(base).map_err(fs_error_from_wasi_err)?;

        let path: &Path = Path::new(&name);
        //let n_components = path.components().count();
        for c in path.components() {
            let segment_name = c.as_os_str().to_string_lossy().to_string();
            let guard = cur_inode.read();
            match guard.deref() {
                Kind::Dir { entries, .. } | Kind::Root { entries } => {
                    if let Some(_entry) = entries.get(&segment_name) {
                        // TODO: this should be fixed
                        return Err(FsError::AlreadyExists);
                    }

                    let kind = Kind::Dir {
                        parent: cur_inode.downgrade(),
                        path: PathBuf::from(""),
                        entries: HashMap::new(),
                    };

                    drop(guard);
                    let inode = self.create_inode_with_default_stat(
                        inodes,
                        kind,
                        false,
                        segment_name.clone().into(),
                    );

                    // reborrow to insert
                    {
                        let mut guard = cur_inode.write();
                        match guard.deref_mut() {
                            Kind::Dir { entries, .. } | Kind::Root { entries } => {
                                entries.insert(segment_name, inode.clone());
                            }
                            _ => unreachable!("Dir or Root became not Dir or Root"),
                        }
                    }
                    cur_inode = inode;
                }
                _ => return Err(FsError::BaseNotDirectory),
            }
        }

        // TODO: review open flags (read, write); they were added without consideration
        self.create_fd(
            rights,
            rights_inheriting,
            flags,
            fd_flags,
            Fd::READ | Fd::WRITE,
            cur_inode,
        )
        .map_err(fs_error_from_wasi_err)
    }

    /// Opens a user-supplied file in the directory specified with the
    /// name and flags given
    // dead code because this is an API for external use
    // TODO: is this used anywhere? Is it even sound?
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn open_file_at(
        &mut self,
        inodes: &WasiInodes,
        base: WasiFd,
        file: Box<dyn VirtualFile + Send + Sync + 'static>,
        open_flags: u16,
        name: String,
        rights: Rights,
        rights_inheriting: Rights,
        flags: Fdflags,
        fd_flags: Fdflagsext,
    ) -> Result<WasiFd, FsError> {
        // TODO: check permissions here? probably not, but this should be
        // an explicit choice, so justify it in a comment when we remove this one
        let base_inode = self.get_fd_inode(base).map_err(fs_error_from_wasi_err)?;

        let guard = base_inode.read();
        match guard.deref() {
            Kind::Dir { entries, .. } | Kind::Root { entries } => {
                if let Some(_entry) = entries.get(&name) {
                    // TODO: eventually change the logic here to allow overwrites
                    return Err(FsError::AlreadyExists);
                }

                let kind = Kind::File {
                    handle: Some(Arc::new(RwLock::new(file))),
                    path: PathBuf::from(""),
                    fd: None,
                };

                drop(guard);
                let inode = self
                    .create_inode(inodes, kind, false, name.clone())
                    .map_err(|_| FsError::IOError)?;

                {
                    let mut guard = base_inode.write();
                    match guard.deref_mut() {
                        Kind::Dir { entries, .. } | Kind::Root { entries } => {
                            entries.insert(name, inode.clone());
                        }
                        _ => unreachable!("Dir or Root became not Dir or Root"),
                    }
                }

                // Here, we clone the inode so we can use it to overwrite the fd field below.
                let real_fd = self
                    .create_fd(
                        rights,
                        rights_inheriting,
                        flags,
                        fd_flags,
                        open_flags,
                        inode.clone(),
                    )
                    .map_err(fs_error_from_wasi_err)?;

                {
                    let mut guard = inode.kind.write().unwrap();
                    match guard.deref_mut() {
                        Kind::File { fd, .. } => {
                            *fd = Some(real_fd);
                        }
                        _ => unreachable!("We just created a Kind::File"),
                    }
                }

                Ok(real_fd)
            }
            _ => Err(FsError::BaseNotDirectory),
        }
    }

    /// Change the backing of a given file descriptor
    /// Returns the old backing
    /// TODO: add examples
    #[allow(dead_code)]
    pub fn swap_file(
        &self,
        fd: WasiFd,
        mut file: Box<dyn VirtualFile + Send + Sync + 'static>,
    ) -> Result<Option<Box<dyn VirtualFile + Send + Sync + 'static>>, FsError> {
        match fd {
            __WASI_STDIN_FILENO => {
                let mut target = WasiInodes::stdin_mut(&self.fd_map)?;
                Ok(Some(target.swap(file)))
            }
            __WASI_STDOUT_FILENO => {
                let mut target = WasiInodes::stdout_mut(&self.fd_map)?;
                Ok(Some(target.swap(file)))
            }
            __WASI_STDERR_FILENO => {
                let mut target = WasiInodes::stderr_mut(&self.fd_map)?;
                Ok(Some(target.swap(file)))
            }
            _ => {
                let base_inode = self.get_fd_inode(fd).map_err(fs_error_from_wasi_err)?;
                {
                    // happy path
                    let guard = base_inode.read();
                    match guard.deref() {
                        Kind::File { handle, .. } => {
                            if let Some(handle) = handle {
                                let mut handle = handle.write().unwrap();
                                std::mem::swap(handle.deref_mut(), &mut file);
                                return Ok(Some(file));
                            }
                        }
                        _ => return Err(FsError::NotAFile),
                    }
                }
                // slow path
                let mut guard = base_inode.write();
                match guard.deref_mut() {
                    Kind::File { handle, .. } => {
                        if let Some(handle) = handle {
                            let mut handle = handle.write().unwrap();
                            std::mem::swap(handle.deref_mut(), &mut file);
                            Ok(Some(file))
                        } else {
                            handle.replace(Arc::new(RwLock::new(file)));
                            Ok(None)
                        }
                    }
                    _ => Err(FsError::NotAFile),
                }
            }
        }
    }

    /// refresh size from filesystem
    pub fn filestat_resync_size(&self, fd: WasiFd) -> Result<Filesize, Errno> {
        let inode = self.get_fd_inode(fd)?;
        let mut guard = inode.write();
        match guard.deref_mut() {
            Kind::File { handle, .. } => {
                if let Some(h) = handle {
                    let h = h.read().unwrap();
                    let new_size = h.size();
                    drop(h);
                    drop(guard);

                    inode.stat.write().unwrap().st_size = new_size;
                    Ok(new_size as Filesize)
                } else {
                    Err(Errno::Badf)
                }
            }
            Kind::Dir { .. } | Kind::Root { .. } => Err(Errno::Isdir),
            _ => Err(Errno::Inval),
        }
    }

    /// Changes the current directory
    pub fn set_current_dir(&self, path: &str) {
        let mut guard = self.current_dir.lock().unwrap();
        *guard = path.to_string();
    }

    /// Gets the current directory
    pub fn get_current_dir(
        &self,
        inodes: &WasiInodes,
        base: WasiFd,
    ) -> Result<(InodeGuard, String), Errno> {
        self.get_current_dir_inner(inodes, base, 0)
    }

    pub(crate) fn get_current_dir_inner(
        &self,
        inodes: &WasiInodes,
        base: WasiFd,
        symlink_count: u32,
    ) -> Result<(InodeGuard, String), Errno> {
        let mut symlink_count = symlink_count;
        let current_dir = {
            let guard = self.current_dir.lock().unwrap();
            guard.clone()
        };
        let cur_inode = self.get_fd_inode(base)?;
        let (inode, _) = self.get_inode_at_path_inner(
            inodes,
            cur_inode,
            current_dir.as_str(),
            &mut symlink_count,
            true,
        )?;
        Ok((inode, current_dir))
    }

    /// Resolve a path in the POSIX namespace visible to the WASIX guest.
    ///
    /// This function intentionally resolves guest paths, not host-native paths.
    /// A Windows host path may contain `\`, drive prefixes, or UNC prefixes, but
    /// those belong to mount setup and backing filesystem access. Once a host
    /// directory is mounted into WASIX, the guest observes a POSIX path tree
    /// where `/` is the only separator. Raw syscall paths must therefore be
    /// parsed with POSIX rules even when the runtime itself is running on
    /// Windows.
    ///
    /// POSIX path resolution is stricter than Rust's `Path::components()`:
    /// explicit `.`, explicit `..`, an empty pathname, and a trailing slash are
    /// all observable. In particular, `file/` and `file/.` must fail with
    /// `Errno::Notdir`, `lstat("symlink_to_dir/")` must follow the symlink to
    /// prove the result is a directory, and `lstat("symlink_to_file/")` must
    /// fail with `Errno::Notdir`. For that reason this function uses a small
    /// POSIX component parser instead of `Path::components()`.
    ///
    /// Symlink following follows the POSIX rule used by `openat`-style APIs:
    /// intermediate symlinks are always followed, while the final component is
    /// followed only when `follow_symlinks` is true. Recursive symlink
    /// resolution increments `symlink_count`, and symlink depth exhaustion maps
    /// to `Errno::Loop`.
    ///
    /// There are two loops here with different jobs. The outer loop walks the
    /// parsed path components. The inner `component_lookup` loop normally runs
    /// once, but has one virtual-root overlay case: when the current inode is
    /// `Kind::Root` and a component is not found directly, it can jump through
    /// the mounted `entries["/"]` inode and retry the same component. That is
    /// WASIX virtual-root behavior, not plain POSIX filesystem traversal.
    ///
    /// Keep these edge cases intact when editing this function:
    ///
    /// - Empty pathnames are `Errno::Noent`; they do not resolve to the base
    ///   inode unless a separate `AT_EMPTY_PATH`-style extension is introduced.
    /// - Absolute paths resolve from `VIRTUAL_ROOT_FD`, independent of the
    ///   caller-provided starting inode.
    /// - A literal root pathname (`/`, `//`, and so on) preserves historical
    ///   WASIX behavior: if the virtual root contains a mounted `entries["/"]`
    ///   directory, the literal root path resolves to that mounted directory.
    ///   This special case is intentionally limited to an all-slashes pathname.
    /// - Parent traversal is semantic, not a string rewrite. The virtual root's
    ///   parent is itself, but a mounted directory whose guest name is `/` still
    ///   has the virtual root as its parent. A path that ends at `Kind::Root`
    ///   (for example `/.`, `/..`, or relative `..` from the `/` preopen, which
    ///   is how wasi-libc guests reach it) resolves to the mounted
    ///   `entries["/"]` directory when present, matching literal `/`. The
    ///   container itself is an implementation detail and is never the result
    ///   when a mounted `/` exists; without one it remains the result so guests
    ///   can still discover sibling preopens via `..`.
    /// - `.` and `..` are semantic components: they require the current inode
    ///   to be a directory or virtual root, otherwise they fail with
    ///   `Errno::Notdir`.
    /// - Special files may be returned only as the final component. As path
    ///   prefixes, they fail with `Errno::Notdir`.
    ///
    /// The returned `InodeGuard` is the inode for the resolved final object in
    /// the WASIX inode graph. It is not necessarily an already-open host file:
    /// file inodes discovered here are normally created with `handle: None`,
    /// and `path_open` or a similar caller opens the backing file later. If the
    /// final object is a symlink and `follow_symlinks` is false, the returned
    /// inode is the symlink itself; otherwise symlink targets are resolved
    /// recursively and the returned inode is the target.
    ///
    /// Directory `entries` are a lazy cache over the backing filesystem. When a
    /// child name is already present in the current `Kind::Dir` or `Kind::Root`,
    /// that cached inode wins. When a child is missing from a `Kind::Dir`, this
    /// resolver builds the backing path for that one component, checks the
    /// ephemeral symlink table, then calls `root_fs.symlink_metadata()` without
    /// following symlinks. Based on that metadata it materializes a `Kind::Dir`,
    /// `Kind::File`, `Kind::Symlink`, or supported special-file inode. Persistent
    /// backing entries are inserted into the parent directory cache; ephemeral
    /// symlink inodes are transient and are not cached as directory entries.
    ///
    /// Cached directory entries are part of the guest-visible directory model,
    /// not merely an implementation detail. A later `fd_readdir` over a backing
    /// directory must merge these cached children with host children instead of
    /// hiding non-preopen cache entries; otherwise cleanup and tree-walking code
    /// can miss inodes that this resolver can still reach.
    ///
    /// This function is therefore not a full synchronization pass. It observes
    /// the backing filesystem on cache misses, but cached entries are reused
    /// without re-statting. Syscalls that mutate the filesystem are responsible
    /// for keeping the inode cache and ephemeral symlink map coherent with their
    /// changes.
    /// Resolves `path_str` from `cur_inode`, returning the resolved inode and
    /// the preopen (or root) that owns it.
    fn get_inode_at_path_inner(
        &self,
        inodes: &WasiInodes,
        mut cur_inode: InodeGuard,
        path_str: &str,
        symlink_count: &mut u32,
        follow_symlinks: bool,
    ) -> Result<(InodeGuard, InodeGuard), Errno> {
        if *symlink_count > MAX_SYMLINKS {
            return Err(Errno::Loop);
        }

        if path_str.is_empty() {
            return Err(Errno::Noent);
        }

        if path_str.starts_with('/') {
            cur_inode = self.get_fd_inode(VIRTUAL_ROOT_FD)?;
        }

        let is_all_slashes = path_str.bytes().all(|b| b == b'/');

        // Absolute root paths should resolve to the mounted "/" inode when present.
        // This keeps "/" behavior aligned with historical path traversal semantics.
        if is_all_slashes {
            if let Kind::Root { entries } = cur_inode.read().deref()
                && let Some(root_entry) = entries.get("/")
            {
                return Ok((root_entry.clone(), root_entry.clone()));
            }
            return Ok((cur_inode.clone(), cur_inode));
        }

        let mut owner = self.owner_of(&cur_inode)?;

        // POSIX path resolution is stricter than `Path::components()`: explicit
        // `.`/`..` and a trailing slash are observable because they require the
        // current result to be a directory after symlink resolution.
        let path = PosixPath::new(path_str);
        let components = path.components(true, true);

        let n_components = components.len();

        // TODO: rights checks
        // for each component traverse file structure loading inodes as
        // necessary.
        'path_iter: for (i, component) in components.into_iter().enumerate() {
            // Since we're resolving the path against the given inode, we want to
            // assume '/a/b' to be the same as `a/b` relative to the inode, so
            // we skip over the RootDir component.
            if matches!(component, PosixPathComponent::RootDir) {
                continue 'path_iter;
            }

            // Note: when current component is last and follow is off, then we
            // return inode of the symlink itself, however if current component
            // is inner we will follow symlinks even with follow off.
            // Following symlinks uses recursive resolution, thus if current
            // component is not last, we recurse with follow always on. Only
            // last component with follow off will result in symlink not being
            // followed.
            let last_component = i == n_components - 1;

            let component_str = match component {
                PosixPathComponent::CurDir => {
                    let is_dir = {
                        let guard = cur_inode.read();
                        matches!(guard.deref(), Kind::Dir { .. } | Kind::Root { .. })
                    };
                    if is_dir {
                        continue 'path_iter;
                    }
                    return Err(Errno::Notdir);
                }
                PosixPathComponent::ParentDir => {
                    let parent_inode = {
                        let guard = cur_inode.read();
                        match guard.deref() {
                            Kind::Root { .. } => None,
                            Kind::Dir { parent, .. } => {
                                Some(parent.upgrade().ok_or(Errno::Access)?)
                            }
                            _ => return Err(Errno::Notdir),
                        }
                    };
                    if let Some(parent_inode) = parent_inode {
                        cur_inode = parent_inode;
                        if matches!(cur_inode.read().deref(), Kind::Root { .. }) {
                            owner = cur_inode.clone();
                        }
                    }
                    continue 'path_iter;
                }
                PosixPathComponent::Normal(component) => component,
                PosixPathComponent::RootDir => unreachable!("RootDir is handled above"),
            };

            'component_lookup: loop {
                // 1. Read-Only Lookup Phase
                // --
                // Match current inode against known entry types, and if it happens
                // to be a directory, then resolve current component as an entry in
                // that directory.
                // Note: this loop practically never does more than one iteration.
                // There is only one exotic case when this loop would do another
                // iteration, and it is when current inode happens to be Root
                // containing '/' entry.
                let component_resolution = {
                    match cur_inode.clone().read().deref() {
                        Kind::Buffer { .. } => {
                            unimplemented!("state::get_inode_at_path for buffers")
                        }
                        Kind::File { .. }
                        | Kind::Socket { .. }
                        | Kind::PipeRx { .. }
                        | Kind::PipeTx { .. }
                        | Kind::DuplexPipe { .. }
                        | Kind::EventNotifications { .. }
                        | Kind::Epoll { .. } => {
                            return Err(Errno::Notdir);
                        }
                        Kind::Symlink { .. } => break 'component_lookup,
                        Kind::Root { entries } => {
                            if let Some(entry) = entries.get(component_str) {
                                cur_inode = entry.clone();
                                owner = entry.clone();
                                break 'component_lookup;
                            } else if let Some(root) = entries.get("/") {
                                // This is quite exotic case where Root itself
                                // has '/' entry in it, and we want to follow
                                // from there.
                                // Note: this is one and only case where
                                // 'component_lookup loop would do another
                                // iteration - the only actual reason for it to
                                // be a loop.
                                cur_inode = root.clone();
                                owner = root.clone();
                                continue 'component_lookup;
                            } else {
                                // Root is not capable of having something other
                                // then preopenned folders
                                return Err(Errno::Notcapable);
                            }
                        }
                        Kind::Dir {
                            entries,
                            path: cur_dir,
                            ..
                        } => {
                            // When component resolves to directory entry, then
                            // next component needs to resolve to a child node
                            // within that directory.
                            // Here we are handling all variants of directory
                            // children.

                            if let Some(entry) = entries.get(component_str) {
                                // We found component in cached entries, so we
                                // can continue. If it is a symlink it will be
                                // resolved in next the step.
                                cur_inode = entry.clone();
                                break 'component_lookup;
                            }

                            // We did not find the component in cached entries,
                            // so we will create new inode for it.
                            let entry_path_buf = PosixPath::from_path(cur_dir)
                                .join(&PosixPath::new(component_str))
                                .into_path_buf();

                            // Current component of the path we're resolving, as
                            // a string...
                            let entry_name = component_str.to_string();

                            // ...and its relevant path within current inode
                            // being the directory.
                            // Note: the entry_path does not need to match the
                            // path we're resolving, e.g. if this is a recursive
                            // call from symlink resolution branch.
                            let entry_path = entry_path_buf.to_string_lossy().to_string();

                            if let Some((path_to_symlink, relative_path)) = self
                                .ephemeral_symlink_at(&entry_path_buf)
                                .or_else(|| self.proc_self_exe_at(&entry_path_buf))
                            {
                                // Ephemeral symlink are transient records; they
                                // are virtual, and they are not persisted in
                                // directory like symbolic links, so we will
                                // create a temporary inode for them.
                                // We resolve them but don't cache them as dir
                                // entries.
                                ComponentResolution::Create {
                                    kind: Kind::Symlink {
                                        symlink_kind: SymlinkKind::Virtual,
                                        path_to_symlink,
                                        relative_path,
                                    },
                                    name: entry_path,
                                    entry_name,
                                    is_ephemeral: true,
                                }
                            } else {
                                // Otherwise it is persistent, and we create new
                                // inode for it that we will cache in directory
                                // entries.
                                // Note: this gets metadata of the file entry
                                // without following symbolic links.
                                let metadata = self
                                    .root_fs
                                    .symlink_metadata(&entry_path_buf)
                                    .ok()
                                    .ok_or(Errno::Noent)?;
                                let file_type = metadata.file_type();
                                if file_type.is_dir() {
                                    // load DIR
                                    ComponentResolution::Create {
                                        kind: Kind::Dir {
                                            parent: cur_inode.downgrade(),
                                            path: entry_path_buf,
                                            entries: Default::default(),
                                        },
                                        name: entry_path,
                                        entry_name,
                                        is_ephemeral: false,
                                    }
                                } else if file_type.is_file() {
                                    // load file
                                    ComponentResolution::Create {
                                        kind: Kind::File {
                                            handle: None,
                                            path: entry_path_buf,
                                            fd: None,
                                        },
                                        name: entry_path,
                                        entry_name,
                                        is_ephemeral: false,
                                    }
                                } else if file_type.is_symlink() {
                                    // load symbolic link
                                    // Note: as opposed to ephemeral symlinks,
                                    // which are transient, these are
                                    // persistent, i.e. they have actual entry
                                    // in the directory
                                    // structure.
                                    let link_value = self
                                        .root_fs
                                        .readlink(&entry_path_buf)
                                        .ok()
                                        .ok_or(Errno::Noent)?;
                                    debug!("attempting to decompose path {:?}", link_value);
                                    ComponentResolution::BackingSymlink {
                                        file: entry_path_buf,
                                        link_value,
                                        entry_name,
                                    }
                                } else {
                                    #[cfg(unix)]
                                    {
                                        //use std::os::unix::fs::FileTypeExt;
                                        let file_type: Filetype = if file_type.is_char_device() {
                                            Filetype::CharacterDevice
                                        } else if file_type.is_block_device() {
                                            Filetype::BlockDevice
                                        } else if file_type.is_fifo() {
                                            // FIFO doesn't seem to fit any other type, so unknown
                                            Filetype::Unknown
                                        } else if file_type.is_socket() {
                                            // TODO: how do we know if it's a `SocketStream` or
                                            // a `SocketDgram`?
                                            Filetype::SocketStream
                                        } else {
                                            unimplemented!(
                                                "state::get_inode_at_path unknown file type: not file, directory, symlink, char device, block device, fifo, or socket"
                                            );
                                        };

                                        ComponentResolution::Special {
                                            kind: Kind::File {
                                                handle: None,
                                                path: entry_path_buf,
                                                fd: None,
                                            },
                                            name: entry_path.into(),
                                            entry_name,
                                            stat: Filestat {
                                                st_filetype: file_type,
                                                st_ino: Inode::from_path(path_str).as_u64(),
                                                st_size: metadata.len(),
                                                st_ctim: metadata.created(),
                                                st_mtim: metadata.modified(),
                                                st_atim: metadata.accessed(),
                                                ..Filestat::default()
                                            },
                                        }
                                    }
                                    #[cfg(not(unix))]
                                    unimplemented!(
                                        "state::get_inode_at_path unknown file type: not file, directory, or symlink"
                                    );
                                }
                            } // end of non-ephemeral entry case
                        } // end of Kind::Dir match case
                    } // end of match
                }; // end of component_resolution block

                // 2. Create an INode and update directory entries
                // --
                // The cur_inode is definitely a directory (Kind::Dir) at this
                // stage, and we need to create an inode (new_inode) and cache
                // as an entry in current directory (entry_name => cur_inode).
                let (entry_name, new_inode, should_insert, should_return) =
                    match component_resolution {
                        ComponentResolution::Create {
                            kind,
                            name,
                            entry_name,
                            is_ephemeral,
                        } => {
                            let new_inode = self.create_inode(inodes, kind, false, name)?;
                            (entry_name, new_inode, !is_ephemeral, false)
                        }
                        ComponentResolution::BackingSymlink {
                            file,
                            link_value,
                            entry_name,
                        } => {
                            let new_inode = self.create_inode(
                                inodes,
                                Kind::Symlink {
                                    symlink_kind: SymlinkKind::Backing,
                                    path_to_symlink: PosixPath::from_path(&file)
                                        .strip_root_prefix()
                                        .into_path_buf(),
                                    relative_path: link_value,
                                },
                                false,
                                file.to_string_lossy().to_string(),
                            )?;
                            (entry_name, new_inode, false, false)
                        }
                        #[cfg(unix)]
                        ComponentResolution::Special {
                            kind,
                            name,
                            entry_name,
                            stat,
                        } => {
                            let new_inode =
                                self.create_inode_with_stat(inodes, kind, false, name, stat);
                            (entry_name, new_inode, true, true)
                        }
                    };

                {
                    let mut guard = cur_inode.write();
                    let Kind::Dir { entries, .. } = guard.deref_mut() else {
                        unreachable!("Attempted to insert special device into non-directory");
                    };

                    if should_insert {
                        entries.insert(entry_name, new_inode.clone());
                    }

                    if should_return {
                        // Special files cannot be traversed further, so return the inode directly.
                        if last_component {
                            return Ok((new_inode, owner));
                        }
                        return Err(Errno::Notdir);
                    }
                }

                // Assign current inode and leave 'component_loop
                // Note: this is a shortcut for doing next iteration matching
                // Kind::Dir for same cur_inode and finding there matching entry
                // that we just inserted, and exiting 'component_lookup.
                cur_inode = new_inode;
                break 'component_lookup;
            } // end of 'component_lookup loop

            // 3. Follow Symbolic Links
            // --
            // We continue with Symlink resolution unless...
            if last_component && !follow_symlinks {
                // ...this symlink is the very last component of the path to
                // resolve, and symlink following is off,
                // ...or this is not a symlink at all
                continue 'path_iter;
            }

            // The cur_inode can be a symlink (Kind::Symlink) or something else.
            let (symlink_kind, path_to_symlink, relative_path) = {
                let guard = cur_inode.read();
                let Kind::Symlink {
                    symlink_kind,
                    path_to_symlink,
                    relative_path,
                } = guard.deref()
                else {
                    // not a symlink, so we continue with next path component
                    continue 'path_iter;
                };
                (
                    *symlink_kind,
                    path_to_symlink.clone(),
                    relative_path.clone(),
                )
            };

            let (new_base_fd, new_path) =
                self.resolve_symlink_target_path(symlink_kind, &path_to_symlink, &relative_path)?;
            let new_base_inode = self.get_dir_inode(new_base_fd)?;
            let new_path = PosixPath::from_path(&new_path).as_str().to_owned();

            // We want to always follow symlinks unless we're resolving very
            // last path component, then and only then we want to stop symlink
            // following if it was originally off.
            let follow_symlinks_inner = !last_component || follow_symlinks;

            debug!("Following symlink recursively");
            *symlink_count += 1;
            if *symlink_count > MAX_SYMLINKS {
                return Err(Errno::Loop);
            }
            let (symlink_inode, symlink_owner) = self.get_inode_at_path_inner(
                inodes,
                new_base_inode,
                &new_path,
                symlink_count,
                follow_symlinks_inner,
            )?;

            // The rest of the path resolution will be relative to resolved
            // symlink target.
            cur_inode = symlink_inode;
            owner = symlink_owner;
        }

        // Paths such as `/.`, `/..`, and relative `..` from the `/` preopen
        // end on the virtual-root container. Resolve that container to the
        // mounted `/` directory, exactly as the all-slashes fast path does,
        // so listing it shows the root contents instead of the bogus preopen
        // names `/.` and `//`.
        if let Kind::Root { entries } = cur_inode.read().deref()
            && let Some(root_entry) = entries.get("/")
        {
            return Ok((root_entry.clone(), root_entry.clone()));
        }

        Ok((cur_inode, owner))
    }

    /// The preopen whose tree contains `inode`: the directory just below the
    /// root on its parent chain, or the root itself.
    fn owner_of(&self, inode: &InodeGuard) -> Result<InodeGuard, Errno> {
        let mut cur = inode.clone();
        loop {
            let parent = match cur.read().deref() {
                Kind::Dir { parent, .. } => Some(parent.upgrade().ok_or(Errno::Access)?),
                _ => None,
            };
            let Some(parent) = parent else {
                return Ok(cur);
            };
            if matches!(parent.read().deref(), Kind::Root { .. }) {
                return Ok(cur);
            }
            cur = parent;
        }
    }

    /// Rights `owner` was preopened with. Only preopens record a ceiling;
    /// anything else reachable from the root keeps full rights.
    pub(crate) fn preopen_ceiling(&self, owner: &InodeGuard) -> Rights {
        self.preopen_ceilings
            .read()
            .unwrap()
            .iter()
            .find(|(preopen, _)| Arc::ptr_eq(&preopen.inner, &owner.inner))
            .map_or(ALL_RIGHTS, |(_, rights)| *rights)
    }

    /// Fails with `Errno::Access` unless both `fd` and the preopen owning the
    /// resolved object grant `right`.
    pub(crate) fn check_path_right(
        &self,
        fd: &Fd,
        owner: &InodeGuard,
        right: Rights,
    ) -> Result<(), Errno> {
        if (fd.inner.rights & self.preopen_ceiling(owner)).contains(right) {
            Ok(())
        } else {
            Err(Errno::Access)
        }
    }

    /// Fails with `Errno::Xdev` if moving or linking a file from `source` into
    /// `target` would give it rights its original preopen did not.
    pub(crate) fn check_cross_preopen(
        &self,
        source: &InodeGuard,
        target: &InodeGuard,
    ) -> Result<(), Errno> {
        let source_ceiling = self.preopen_ceiling(source);
        if source_ceiling.contains(self.preopen_ceiling(target)) {
            Ok(())
        } else {
            Err(Errno::Xdev)
        }
    }

    pub(crate) fn resolve_symlink_target_path(
        &self,
        symlink_kind: SymlinkKind,
        path_to_symlink: &Path,
        relative_path: &Path,
    ) -> Result<(WasiFd, PathBuf), Errno> {
        let relative_posix = PosixPath::from_path(relative_path);
        if matches!(symlink_kind, SymlinkKind::Virtual) && relative_posix.is_absolute() {
            return Ok((VIRTUAL_ROOT_FD, relative_path.to_owned()));
        }

        let symlink_parent = match symlink_kind {
            SymlinkKind::Virtual => PosixPath::from_path(path_to_symlink)
                .parent()
                .into_path_buf(),
            SymlinkKind::Backing => {
                let symlink_path_buf =
                    PosixPath::new("/").join(&PosixPath::from_path(path_to_symlink));
                let symlink_path = symlink_path_buf.as_posix_path();
                let mount_entry = self
                    .root_fs
                    .root()
                    .mount_entries()
                    .into_iter()
                    .filter(|entry| {
                        symlink_path
                            .strip_prefix(&PosixPath::from_path(&entry.path))
                            .is_some()
                    })
                    .max_by_key(|entry| PosixPath::from_path(&entry.path).as_str().len())
                    .ok_or(Errno::Perm)?;
                // A folder of the machine or of the guest: an absolute target is a path of
                // the guest, as on Linux.
                if relative_posix.is_absolute() && !mount_entry.fs.links_from_own_root() {
                    return Ok((VIRTUAL_ROOT_FD, relative_path.to_owned()));
                }
                let mount_path = mount_entry.path;

                let symlink_relative = symlink_path
                    .strip_prefix(&PosixPath::from_path(&mount_path))
                    .ok_or(Errno::Perm)?;
                let symlink_parent = symlink_relative.parent().into_path_buf();
                let contained_target = if relative_posix.is_absolute() {
                    let stripped = relative_posix
                        .strip_prefix(&PosixPath::from_path(&mount_entry.source_path))
                        .ok_or(Errno::Perm)?;
                    PosixPathBuf::from(stripped.as_str().to_owned())
                } else {
                    PosixPathBuf::resolve_relative(
                        &PosixPath::from_path(&symlink_parent),
                        &relative_posix,
                        false,
                    )?
                };

                return Ok((
                    VIRTUAL_ROOT_FD,
                    PosixPath::from_path(&mount_path)
                        .join(&contained_target.as_posix_path())
                        .into_path_buf(),
                ));
            }
        };

        Ok((
            VIRTUAL_ROOT_FD,
            PosixPathBuf::resolve_relative(
                &PosixPath::from_path(&symlink_parent),
                &relative_posix,
                true,
            )?
            .into_path_buf(),
        ))
    }

    pub(crate) fn rebase_symlink_location(&self, new_symlink_path: &Path) -> PathBuf {
        PosixPath::from_path(new_symlink_path)
            .strip_root_prefix()
            .into_path_buf()
    }

    /// gets a host file from a base directory and a path
    /// this function ensures the fs remains sandboxed
    // NOTE: follow symlinks is super weird right now
    // even if it's false, it still follows symlinks, just not the last
    // symlink so
    // This will be resolved when we have tests asserting the correct behavior
    pub(crate) fn get_inode_at_path(
        &self,
        inodes: &WasiInodes,
        base: WasiFd,
        path: &str,
        follow_symlinks: bool,
    ) -> Result<InodeGuard, Errno> {
        self.get_owned_inode_at_path(inodes, base, path, follow_symlinks)
            .map(|(inode, _)| inode)
    }

    /// Like [`Self::get_inode_at_path`], also returning the preopen that owns
    /// the resolved inode, for [`Self::check_path_right`].
    pub(crate) fn get_owned_inode_at_path(
        &self,
        inodes: &WasiInodes,
        base: WasiFd,
        path: &str,
        follow_symlinks: bool,
    ) -> Result<(InodeGuard, InodeGuard), Errno> {
        let base_inode = self.get_dir_inode(base)?;
        self.get_owned_inode_at_path_from_inode(inodes, base_inode, path, follow_symlinks)
    }

    pub(crate) fn get_owned_inode_at_path_from_inode(
        &self,
        inodes: &WasiInodes,
        base_inode: InodeGuard,
        path: &str,
        follow_symlinks: bool,
    ) -> Result<(InodeGuard, InodeGuard), Errno> {
        let mut symlink_count = 0;
        self.get_inode_at_path_inner(
            inodes,
            base_inode,
            path,
            &mut symlink_count,
            follow_symlinks,
        )
    }

    /// Returns the parent Dir or Root that the file at a given path is in, the
    /// preopen that owns that parent (for [`Self::check_path_right`]), and the
    /// file name stripped off.
    pub(crate) fn get_owned_parent_inode_at_path(
        &self,
        inodes: &WasiInodes,
        base: WasiFd,
        path: &Path,
        follow_symlinks: bool,
    ) -> Result<(InodeGuard, InodeGuard, String), Errno> {
        let (parent_dir, new_entity_name) = PosixPath::from_path(path).parent_path_and_name()?;
        let (parent, owner) = if parent_dir.as_str().is_empty() {
            let parent = self.get_dir_inode(base)?;
            let owner = self.owner_of(&parent)?;
            (parent, owner)
        } else {
            self.get_owned_inode_at_path(inodes, base, parent_dir.as_str(), follow_symlinks)?
        };
        Ok((parent, owner, new_entity_name))
    }

    /// [`Self::get_owned_parent_inode_at_path`] for a call that makes, moves or removes
    /// the entry a path ends with. An empty path is `ENOENT`, and `refused` gives the
    /// error of the call for a path that ends with no name. `folder/.` must not get any
    /// further: it is its own parent, and a call that locks both would wait for itself.
    pub(crate) fn get_owned_parent_of_entry(
        &self,
        inodes: &WasiInodes,
        base: WasiFd,
        path: &str,
        follow_symlinks: bool,
        refused: impl Fn(NoEntryName) -> Errno,
    ) -> Result<(InodeGuard, InodeGuard, String), Errno> {
        if path.is_empty() {
            return Err(Errno::Noent);
        }
        let no_name = PosixPath::new(path).no_entry_name();
        if no_name == Some(NoEntryName::Root) {
            return Err(refused(NoEntryName::Root));
        }
        let found =
            self.get_owned_parent_inode_at_path(inodes, base, Path::new(path), follow_symlinks)?;
        if !matches!(found.0.read().deref(), Kind::Dir { .. } | Kind::Root { .. }) {
            return Err(Errno::Notdir);
        }
        match no_name {
            Some(no_name) => Err(refused(no_name)),
            None => Ok(found),
        }
    }

    pub fn get_fd(&self, fd: WasiFd) -> Result<Fd, Errno> {
        let ret = self
            .fd_map
            .read()
            .unwrap()
            .get(fd)
            .ok_or(Errno::Badf)
            .cloned();

        if ret.is_err() && fd == VIRTUAL_ROOT_FD {
            Ok(Self::virtual_root_fd(self.root_inode.clone()))
        } else {
            ret
        }
    }

    /// The descriptor that a path starts from. It is the folder that the
    /// program found at this number, when something that is no directory
    /// stands there now: the libc resolves absolute paths from the numbers it
    /// saw at the start of the program, whatever the program does with them.
    pub fn get_dir_fd(&self, fd: WasiFd) -> Result<Fd, Errno> {
        let entry = self.get_fd(fd);
        if let Ok(entry) = &entry
            && matches!(
                entry.inode.read().deref(),
                Kind::Dir { .. } | Kind::Root { .. }
            )
        {
            return Ok(entry.clone());
        }
        let folders = self.folders.read().unwrap();
        match folders.iter().find(|(number, _)| *number == fd) {
            Some((_, folder)) => Ok(folder.clone()),
            None => entry,
        }
    }

    /// The inode of [`Self::get_dir_fd`].
    pub(crate) fn get_dir_inode(&self, fd: WasiFd) -> Result<InodeGuard, Errno> {
        if fd == VIRTUAL_ROOT_FD {
            return Ok(self.root_inode.clone());
        }
        self.get_dir_fd(fd).map(|entry| entry.inode)
    }

    pub fn get_fd_inode(&self, fd: WasiFd) -> Result<InodeGuard, Errno> {
        // see `VIRTUAL_ROOT_FD` for details as to why this exists
        if fd == VIRTUAL_ROOT_FD {
            return Ok(self.root_inode.clone());
        }
        self.fd_map
            .read()
            .unwrap()
            .get(fd)
            .ok_or(Errno::Badf)
            .map(|a| a.inode.clone())
    }

    pub fn filestat_fd(&self, fd: WasiFd) -> Result<Filestat, Errno> {
        let inode = self.get_fd_inode(fd)?;
        let guard = inode.stat.read().unwrap();
        Ok(*guard.deref())
    }

    pub fn fdstat(&self, fd: WasiFd) -> Result<Fdstat, Errno> {
        // fds 0 to 2 answer as the character devices of stdio only while they still hold the
        // stdio of the process. A guest may replace them (dup2 of a pipe or a file onto fd 0,
        // as a shell does for `cmd <<EOF` and `cmd < file`); then they answer like any other fd.
        // Otherwise isatty(0) stays true on a pipe, and bash's `read` takes a here-document for
        // a terminal, reads ahead and cannot seek back.
        let replaced_stdio = fd <= __WASI_STDERR_FILENO
            && self
                .get_fd(fd)
                .map(|entry| !entry.is_stdio)
                .unwrap_or(false);
        match fd {
            _ if replaced_stdio => (),
            __WASI_STDIN_FILENO => {
                return Ok(Fdstat {
                    fs_filetype: Filetype::CharacterDevice,
                    fs_flags: Fdflags::empty(),
                    fs_rights_base: STDIN_DEFAULT_RIGHTS,
                    fs_rights_inheriting: Rights::empty(),
                });
            }
            __WASI_STDOUT_FILENO => {
                return Ok(Fdstat {
                    fs_filetype: Filetype::CharacterDevice,
                    fs_flags: Fdflags::APPEND,
                    fs_rights_base: STDOUT_DEFAULT_RIGHTS,
                    fs_rights_inheriting: Rights::empty(),
                });
            }
            __WASI_STDERR_FILENO => {
                return Ok(Fdstat {
                    fs_filetype: Filetype::CharacterDevice,
                    fs_flags: Fdflags::APPEND,
                    fs_rights_base: STDERR_DEFAULT_RIGHTS,
                    fs_rights_inheriting: Rights::empty(),
                });
            }
            VIRTUAL_ROOT_FD => {
                return Ok(Fdstat {
                    fs_filetype: Filetype::Directory,
                    fs_flags: Fdflags::empty(),
                    // TODO: fix this
                    fs_rights_base: ALL_RIGHTS,
                    fs_rights_inheriting: ALL_RIGHTS,
                });
            }
            _ => (),
        }
        // The libc asks the number of a folder for what it may open below it, also
        // when the program has put something else there.
        let below = self.get_dir_fd(fd)?.inner.rights_inheriting;
        let fd = self.get_fd(fd)?;

        let guard = fd.inode.read();
        let deref = guard.deref();
        Ok(Fdstat {
            fs_filetype: match deref {
                Kind::File { .. } => Filetype::RegularFile,
                Kind::Dir { .. } | Kind::Root { .. } => Filetype::Directory,
                Kind::Symlink { .. } => Filetype::SymbolicLink,
                Kind::Socket { socket } => match &socket.inner.protected.read().unwrap().kind {
                    InodeSocketKind::TcpStream { .. } => Filetype::SocketStream,
                    InodeSocketKind::Raw { .. } => Filetype::SocketRaw,
                    InodeSocketKind::PreSocket { props, .. } => match props.ty {
                        Socktype::Stream => Filetype::SocketStream,
                        Socktype::Dgram => Filetype::SocketDgram,
                        Socktype::Raw => Filetype::SocketRaw,
                        Socktype::Seqpacket => Filetype::SocketSeqpacket,
                        _ => Filetype::Unknown,
                    },
                    _ => Filetype::Unknown,
                },
                _ => Filetype::Unknown,
            },
            fs_flags: fd.inner.flags,
            fs_rights_base: fd.inner.rights,
            fs_rights_inheriting: below,
        })
    }

    pub fn prestat_fd(&self, fd: WasiFd) -> Result<Prestat, Errno> {
        // No program looks for its folders at stdin, stdout and stderr, and one that
        // probes from fd 3 down ends there: WASI preview1 wants `EBADF` for them.
        if fd < FIRST_FOLDER_FD {
            return Err(Errno::Badf);
        }
        if fd == VIRTUAL_ROOT_FD {
            return Ok(self.prestat_fd_inner(self.root_inode.deref()));
        }
        let entry = self.get_fd(fd)?;
        let folders = self.folders.read().unwrap();
        if Self::is_folder_entry(&folders, fd, &entry) {
            return Ok(self.prestat_fd_inner(entry.inode.deref()));
        }
        // An ordinary descriptor among the folders: a program that looks for its
        // folders stops at the first EBADF, and goes on after one that is none.
        if folders.iter().any(|(number, _)| *number > fd) {
            return Ok(Prestat {
                pr_type: Preopentype::Unknown,
                u: PrestatEnum::Dir { pr_name_len: 0 }.untagged(),
            });
        }
        Err(Errno::Badf)
    }

    pub(crate) fn prestat_fd_inner(&self, inode_val: &InodeVal) -> Prestat {
        Prestat {
            pr_type: Preopentype::Dir,
            u: PrestatEnum::Dir {
                // WASI spec: pr_name_len is the length of the path string, NOT including null terminator
                pr_name_len: inode_val.name.read().unwrap().len() as u32,
            }
            .untagged(),
        }
    }

    /// Creates an inode and inserts it given a Kind and some extra data
    pub(crate) fn create_inode(
        &self,
        inodes: &WasiInodes,
        kind: Kind,
        is_preopened: bool,
        name: String,
    ) -> Result<InodeGuard, Errno> {
        let stat = self.get_stat_for_kind(&kind)?;
        Ok(self.create_inode_with_stat(inodes, kind, is_preopened, name.into(), stat))
    }

    /// Creates the inode of a name that was hard-linked to `source`. It has a backing path of its
    /// own and the file identity of `source`, so that `stat` of the two names gives one inode.
    pub(crate) fn create_linked_inode(
        &self,
        inodes: &WasiInodes,
        kind: Kind,
        name: String,
        source: &InodeGuard,
    ) -> Result<InodeGuard, Errno> {
        let mut stat = self.get_stat_for_kind(&kind)?;
        stat.st_ino = source.ino().as_u64();
        Ok(inodes.add_inode_val(InodeVal {
            stat: RwLock::new(stat),
            is_preopened: false,
            name: RwLock::new(name.into()),
            kind: RwLock::new(kind),
        }))
    }

    /// Creates an inode and inserts it given a Kind, does not assume the file exists.
    pub(crate) fn create_inode_with_default_stat(
        &self,
        inodes: &WasiInodes,
        kind: Kind,
        is_preopened: bool,
        name: Cow<'static, str>,
    ) -> InodeGuard {
        let stat = Filestat::default();
        self.create_inode_with_stat(inodes, kind, is_preopened, name, stat)
    }

    /// Creates an inode with the given filestat and inserts it.
    pub(crate) fn create_inode_with_stat(
        &self,
        inodes: &WasiInodes,
        kind: Kind,
        is_preopened: bool,
        name: Cow<'static, str>,
        mut stat: Filestat,
    ) -> InodeGuard {
        match &kind {
            Kind::File {
                handle: Some(handle),
                ..
            } => {
                let guard = handle.read().unwrap();
                stat.st_size = guard.size();
            }
            Kind::Buffer { buffer } => {
                stat.st_size = buffer.len() as u64;
            }
            _ => {}
        }

        let inode_key: Cow<'_, str> = match &kind {
            Kind::File { path, .. } | Kind::Dir { path, .. } => {
                let path_str = path.to_string_lossy();
                if path_str.is_empty() {
                    Cow::Borrowed(name.as_ref())
                } else {
                    path_str
                }
            }
            Kind::Symlink {
                path_to_symlink, ..
            } => {
                let path_str = path_to_symlink.to_string_lossy();
                if path_str.is_empty() {
                    Cow::Borrowed(name.as_ref())
                } else {
                    path_str
                }
            }
            // Two pipes are two files: diff and cat compare the numbers and take
            // equal ones for the same file.
            _ => Cow::Owned(inodes.nameless_key(&name)),
        };

        // The file system numbers its files. A file of a package, which is never moved,
        // and a thing without a file system get the number of their name.
        if stat.st_ino == 0 {
            stat.st_ino = Inode::from_path(&inode_key).as_u64();
        }

        inodes.add_inode_val(InodeVal {
            stat: RwLock::new(stat),
            is_preopened,
            name: RwLock::new(name),
            kind: RwLock::new(kind),
        })
    }

    fn make_fd(
        rights: Rights,
        rights_inheriting: Rights,
        fs_flags: Fdflags,
        fd_flags: Fdflagsext,
        open_flags: u16,
        inode: InodeGuard,
    ) -> Fd {
        Fd {
            inner: FdInner {
                rights,
                rights_inheriting,
                flags: fs_flags,
                offset: Arc::new(AtomicU64::new(0)),
                readdir: Arc::default(),
                fd_flags,
                ofd: Arc::new(OpenFileDescription::default()),
            },
            open_flags,
            inode,
            // only the streams of the engine itself (`create_std_dev_inner`) are: a file
            // that is opened as descriptor 1 is a file, with an offset of its own
            is_stdio: false,
        }
    }

    /// Insert a new fd into an already write-locked fd map.
    ///
    /// Lock order: callers must hold `fd_map.write()` and must not hold any inode
    /// lock while acquiring the fd map lock.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_fd_locked(
        fd_map: &mut FdList,
        rights: Rights,
        rights_inheriting: Rights,
        fs_flags: Fdflags,
        fd_flags: Fdflagsext,
        open_flags: u16,
        inode: InodeGuard,
        idx: Option<WasiFd>,
        exclusive: bool,
    ) -> Result<WasiFd, Errno> {
        let fd = Self::make_fd(
            rights,
            rights_inheriting,
            fs_flags,
            fd_flags,
            open_flags,
            inode,
        );

        match idx {
            Some(idx) => {
                if idx > MAX_FD {
                    return Err(Errno::Badf);
                }
                if fd_map.insert(exclusive, idx, fd) {
                    Ok(idx)
                } else {
                    Err(Errno::Exist)
                }
            }
            None => Ok(fd_map.insert_first_free(fd)),
        }
    }

    /// Duplicate an fd into an already write-locked fd map.
    pub(crate) fn clone_fd_locked(
        fs: &WasiFs,
        fd_map: &mut FdList,
        fd: WasiFd,
        min_result_fd: WasiFd,
        cloexec: Option<bool>,
    ) -> Result<WasiFd, Errno> {
        let fd = Self::get_fd_from_locked_map(fs, fd_map, fd)?;
        Self::ensure_file_handle_present(&fd)?;
        if min_result_fd > MAX_FD {
            return Err(Errno::Inval);
        }
        Ok(fd_map.insert_first_free_after(
            Fd {
                inner: FdInner {
                    rights: fd.inner.rights,
                    rights_inheriting: fd.inner.rights_inheriting,
                    flags: fd.inner.flags,
                    offset: fd.inner.offset.clone(),
                    readdir: fd.inner.readdir.clone(),
                    ofd: fd.inner.ofd.clone(),
                    fd_flags: match cloexec {
                        None => fd.inner.fd_flags,
                        Some(cloexec) => {
                            let mut f = fd.inner.fd_flags;
                            f.set(Fdflagsext::CLOEXEC, cloexec);
                            f
                        }
                    },
                },
                open_flags: fd.open_flags,
                inode: fd.inode,
                is_stdio: fd.is_stdio,
            },
            min_result_fd,
        ))
    }

    /// Resolve an fd from a write-locked map (includes [`VIRTUAL_ROOT_FD`] fallback).
    pub(crate) fn get_fd_from_locked_map(
        fs: &WasiFs,
        fd_map: &FdList,
        fd: WasiFd,
    ) -> Result<Fd, Errno> {
        match fd_map.get(fd) {
            Some(fd) => Ok(fd.clone()),
            None if fd == VIRTUAL_ROOT_FD => Ok(Self::virtual_root_fd(fs.root_inode.clone())),
            None => Err(Errno::Badf),
        }
    }

    fn virtual_root_fd(root_inode: InodeGuard) -> Fd {
        Fd {
            inner: FdInner {
                rights: ALL_RIGHTS,
                rights_inheriting: ALL_RIGHTS,
                flags: Fdflags::empty(),
                offset: Arc::new(AtomicU64::new(0)),
                readdir: Arc::default(),
                fd_flags: Fdflagsext::empty(),
                ofd: Arc::new(OpenFileDescription::default()),
            },
            open_flags: 0,
            inode: root_inode,
            is_stdio: false,
        }
    }

    fn ensure_file_handle_present(fd: &Fd) -> Result<(), Errno> {
        let guard = fd.inode.read();
        match guard.deref() {
            Kind::File { handle: None, .. } => Err(Errno::Badf),
            _ => Ok(()),
        }
    }

    /// POSIX dup2: copy `src` onto exact slot `dst`, replacing any existing entry.
    ///
    /// Holds `fd_map.write()` for the full remove+insert. Returns a flush target for
    /// the replaced `dst` entry (if any), captured while the lock is held and before
    /// `remove` calls `drop_one_handle`, which may clear the inode's file handle.
    pub(crate) fn dup2_at(
        &self,
        src: WasiFd,
        dst: WasiFd,
    ) -> Result<Option<VirtualFileLock>, Errno> {
        self.dup2_at_impl(src, dst, false)
    }

    /// Apply a dup2 spawn action, including its same-fd CLOEXEC semantics.
    pub(crate) fn dup2_for_spawn(
        &self,
        src: WasiFd,
        dst: WasiFd,
    ) -> Result<Option<VirtualFileLock>, Errno> {
        self.dup2_at_impl(src, dst, true)
    }

    fn dup2_at_impl(
        &self,
        src: WasiFd,
        dst: WasiFd,
        clear_cloexec_on_same_fd: bool,
    ) -> Result<Option<VirtualFileLock>, Errno> {
        if dst > MAX_FD {
            return Err(Errno::Badf);
        }

        let flush_target = {
            let mut fd_map = self.fd_map.write().unwrap();

            let fd_entry = fd_map.get(src).ok_or(Errno::Badf)?;
            Self::ensure_file_handle_present(fd_entry)?;

            if src == dst {
                if clear_cloexec_on_same_fd {
                    fd_map
                        .get_mut(src)
                        .unwrap()
                        .fd_flags
                        .set(Fdflagsext::CLOEXEC, false);
                }
                return Ok(None);
            }

            // Anything but a directory may take the number of a folder of the
            // program: see `get_dir_fd`. A directory there would answer for the
            // folder, so absolute paths of the program would end in the wrong place.
            let is_dir = matches!(
                fd_entry.inode.read().deref(),
                Kind::Dir { .. } | Kind::Root { .. }
            );
            let another_folder = |(number, folder): &(WasiFd, Fd)| {
                *number == dst && !Arc::ptr_eq(&folder.inode.inner, &fd_entry.inode.inner)
            };
            if is_dir && self.folders.read().unwrap().iter().any(another_folder) {
                warn!("Refusing dup2({src}, {dst}): FD {dst} is a folder of the program");
                return Err(Errno::Notsup);
            }

            let new_fd_entry = Fd {
                inner: FdInner {
                    offset: fd_entry.inner.offset.clone(),
                    readdir: fd_entry.inner.readdir.clone(),
                    ofd: fd_entry.inner.ofd.clone(),
                    // dup2 aliases an existing descriptor; it does not open a
                    // child beneath it. Preserve the descriptor's active
                    // rights just like clone_fd does. In particular, stdio's
                    // inheriting rights are intentionally empty.
                    rights: fd_entry.inner.rights,
                    fd_flags: {
                        let mut f = fd_entry.inner.fd_flags;
                        f.set(Fdflagsext::CLOEXEC, false);
                        f
                    },
                    ..fd_entry.inner
                },
                inode: fd_entry.inode.clone(),
                ..*fd_entry
            };

            let flush_target = fd_map
                .get(dst)
                .and_then(|fd| Self::file_flush_target(&fd.inode));

            // dup2 over an open fd closes it: fcntl locks follow the close.
            if let Some(replaced) = fd_map.remove(dst) {
                self.release_fcntl_locks_on_close(&replaced, flush_target.as_ref());
            }

            if !fd_map.insert(true, dst, new_fd_entry) {
                panic!("Internal error: expected FD {dst} to be free after remove in dup2_at");
            }

            flush_target
        };

        Ok(flush_target)
    }

    pub fn create_fd(
        &self,
        rights: Rights,
        rights_inheriting: Rights,
        fs_flags: Fdflags,
        fd_flags: Fdflagsext,
        open_flags: u16,
        inode: InodeGuard,
    ) -> Result<WasiFd, Errno> {
        self.create_fd_ext(
            rights,
            rights_inheriting,
            fs_flags,
            fd_flags,
            open_flags,
            inode,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_fd(
        &self,
        rights: Rights,
        rights_inheriting: Rights,
        fs_flags: Fdflags,
        fd_flags: Fdflagsext,
        open_flags: u16,
        inode: InodeGuard,
        idx: WasiFd,
    ) -> Result<(), Errno> {
        self.create_fd_ext(
            rights,
            rights_inheriting,
            fs_flags,
            fd_flags,
            open_flags,
            inode,
            Some(idx),
            true,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_fd_ext(
        &self,
        rights: Rights,
        rights_inheriting: Rights,
        fs_flags: Fdflags,
        fd_flags: Fdflagsext,
        open_flags: u16,
        inode: InodeGuard,
        idx: Option<WasiFd>,
        exclusive: bool,
    ) -> Result<WasiFd, Errno> {
        let mut fd_map = self.fd_map.write().unwrap();
        Self::insert_fd_locked(
            &mut fd_map,
            rights,
            rights_inheriting,
            fs_flags,
            fd_flags,
            open_flags,
            inode,
            idx,
            exclusive,
        )
    }

    /// The descriptor that a path names: `/dev/stdin`, `/dev/stdout`,
    /// `/dev/stderr`, `/dev/fd/N` and `/proc/self/fd/N`. These belong to one
    /// program, so they are answered here and not by the file system, which all
    /// programs share. `path` starts at the folder `dirfd`.
    pub(crate) fn fd_named_by(&self, dirfd: WasiFd, path: &str) -> Option<WasiFd> {
        let name = path.rsplit('/').next()?;
        let number = match name {
            "stdin" => __WASI_STDIN_FILENO,
            "stdout" => __WASI_STDOUT_FILENO,
            "stderr" => __WASI_STDERR_FILENO,
            _ if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) => {
                name.parse().ok()?
            }
            _ => return None,
        };
        let by_name = !name.starts_with(|c: char| c.is_ascii_digit());

        let mut folder = path[..path.len() - name.len()].to_owned();
        if !path.starts_with('/') {
            folder = match self.get_dir_inode(dirfd).ok()?.read().deref() {
                Kind::Root { .. } => format!("/{folder}"),
                Kind::Dir { path, .. } => {
                    format!("{}/{folder}", PosixPath::from_path(path).as_str())
                }
                _ => return None,
            };
        }
        let mut parts = folder.split('/').filter(|part| !matches!(*part, "" | "."));
        let named = match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some("dev"), None, _, _) => by_name,
            (Some("dev"), Some("fd"), None, _) => !by_name,
            (Some("proc"), Some("self"), Some("fd"), None) => {
                !by_name && self.root_fs.proc_path(Path::new("/proc/self")).is_some()
            }
            _ => false,
        };
        named.then_some(number)
    }

    /// The absolute path of the file or folder behind `entry`, when that path
    /// still leads to it: not for a pipe, a stream of the engine or a file that
    /// was deleted.
    pub(crate) fn path_of_open_file(&self, inodes: &WasiInodes, entry: &Fd) -> Option<String> {
        let path = match entry.inode.read().deref() {
            Kind::File { path, fd: None, .. } | Kind::Dir { path, .. } => {
                PosixPath::from_path(path).as_str().to_owned()
            }
            Kind::Root { .. } => "/".to_owned(),
            _ => return None,
        };
        if !path.starts_with('/') {
            return None;
        }
        let found = self
            .get_inode_at_path(inodes, VIRTUAL_ROOT_FD, &path, false)
            .ok()?;
        Arc::ptr_eq(&found.inner, &entry.inode.inner).then_some(path)
    }

    /// Opens what is behind `source` once more, at `at` or at the first free
    /// number. A deleted file gets an offset of its own; a stream has none, so
    /// this is a duplicate then.
    pub(crate) fn open_fd_again(
        &self,
        source: WasiFd,
        fs_flags: Fdflags,
        fd_flags: Fdflagsext,
        at: Option<WasiFd>,
    ) -> Result<WasiFd, Errno> {
        let mut fd_map = self.fd_map.write().unwrap();
        let mut entry = fd_map.get(source).ok_or(Errno::Noent)?.clone();
        Self::ensure_file_handle_present(&entry)?;
        if matches!(entry.inode.read().deref(), Kind::File { fd: None, .. }) {
            entry.inner.offset = Arc::default();
            entry.inner.ofd = Arc::default();
        }
        entry.inner.flags = fs_flags;
        entry.inner.fd_flags = fd_flags;
        match at {
            None => Ok(fd_map.insert_first_free(entry)),
            Some(at) if at > MAX_FD => Err(Errno::Badf),
            Some(at) if fd_map.insert(true, at, entry) => Ok(at),
            Some(_) => Err(Errno::Exist),
        }
    }

    pub fn clone_fd(&self, fd: WasiFd) -> Result<WasiFd, Errno> {
        self.clone_fd_ext(fd, 0, None)
    }

    pub fn clone_fd_ext(
        &self,
        fd: WasiFd,
        min_result_fd: WasiFd,
        cloexec: Option<bool>,
    ) -> Result<WasiFd, Errno> {
        let mut fd_map = self.fd_map.write().unwrap();
        Self::clone_fd_locked(self, &mut fd_map, fd, min_result_fd, cloexec)
    }

    /// Low level function to remove an inode, that is it deletes the WASI FS's
    /// knowledge of a file.
    ///
    /// This function returns the inode if it existed and was removed.
    ///
    /// # Safety
    /// - The caller must ensure that all references to the specified inode have
    ///   been removed from the filesystem.
    pub unsafe fn remove_inode(&self, inodes: &WasiInodes, ino: Inode) -> Option<Arc<InodeVal>> {
        let mut guard = inodes.protected.write().unwrap();
        guard.lookup.remove(&ino).and_then(|a| Weak::upgrade(&a))
    }

    pub(crate) fn create_stdout(&self, inodes: &WasiInodes) {
        self.create_std_dev_inner(
            inodes,
            Box::<Stdout>::default(),
            "stdout",
            __WASI_STDOUT_FILENO,
            STDOUT_DEFAULT_RIGHTS,
            Fdflags::APPEND,
            FS_STDOUT_INO,
        );
    }

    pub(crate) fn create_stdin(&self, inodes: &WasiInodes) {
        self.create_std_dev_inner(
            inodes,
            Box::<Stdin>::default(),
            "stdin",
            __WASI_STDIN_FILENO,
            STDIN_DEFAULT_RIGHTS,
            Fdflags::empty(),
            FS_STDIN_INO,
        );
    }

    pub(crate) fn create_stderr(&self, inodes: &WasiInodes) {
        self.create_std_dev_inner(
            inodes,
            Box::<Stderr>::default(),
            "stderr",
            __WASI_STDERR_FILENO,
            STDERR_DEFAULT_RIGHTS,
            Fdflags::APPEND,
            FS_STDERR_INO,
        );
    }

    pub(crate) fn create_rootfd(&self) -> Result<(), String> {
        // create virtual root
        let all_rights = ALL_RIGHTS;
        // TODO: make this a list of positive rights instead of negative ones
        // root gets all right for now
        let root_rights = all_rights
            /*
            & (!Rights::FD_WRITE)
            & (!Rights::FD_ALLOCATE)
            & (!Rights::PATH_CREATE_DIRECTORY)
            & (!Rights::PATH_CREATE_FILE)
            & (!Rights::PATH_LINK_SOURCE)
            & (!Rights::PATH_RENAME_SOURCE)
            & (!Rights::PATH_RENAME_TARGET)
            & (!Rights::PATH_FILESTAT_SET_SIZE)
            & (!Rights::PATH_FILESTAT_SET_TIMES)
            & (!Rights::FD_FILESTAT_SET_SIZE)
            & (!Rights::FD_FILESTAT_SET_TIMES)
            & (!Rights::PATH_SYMLINK)
            & (!Rights::PATH_UNLINK_FILE)
            & (!Rights::PATH_REMOVE_DIRECTORY)
            */;
        let fd = self
            .create_fd(
                root_rights,
                root_rights,
                Fdflags::empty(),
                Fdflagsext::empty(),
                Fd::READ,
                self.root_inode.clone(),
            )
            .map_err(|e| format!("Could not create root fd: {e}"))?;
        self.add_folder(fd);
        Ok(())
    }

    pub(crate) fn create_preopens(
        &self,
        inodes: &WasiInodes,
        ignore_duplicates: bool,
    ) -> Result<(), String> {
        // Rebuilds (see `WasiEnv::reinit`) replace every preopen; keeping the
        // old entries would pin their inode trees.
        self.preopen_ceilings.write().unwrap().clear();
        for preopen_name in self.init_vfs_preopens.iter() {
            let kind = Kind::Dir {
                parent: self.root_inode.downgrade(),
                path: PathBuf::from(preopen_name),
                entries: Default::default(),
            };
            let rights = Rights::FD_ADVISE
                | Rights::FD_TELL
                | Rights::FD_SEEK
                | Rights::FD_READ
                | Rights::PATH_OPEN
                | Rights::FD_READDIR
                | Rights::PATH_READLINK
                | Rights::PATH_FILESTAT_GET
                | Rights::FD_FILESTAT_GET
                | Rights::PATH_LINK_SOURCE
                | Rights::POLL_FD_READWRITE
                | Rights::SOCK_SHUTDOWN;
            let inode = self
                .create_inode(inodes, kind, true, preopen_name.clone())
                .map_err(|e| {
                    format!(
                        "Failed to create inode for preopened dir (name `{preopen_name}`): WASI error code: {e}",
                    )
                })?;
            let fd_flags = Fd::READ;
            let fd = self
                .create_fd(
                    rights,
                    rights,
                    Fdflags::empty(),
                    Fdflagsext::empty(),
                    fd_flags,
                    inode.clone(),
                )
                .map_err(|e| format!("Could not open fd for file {preopen_name:?}: {e}"))?;
            self.preopen_ceilings
                .write()
                .unwrap()
                .push((inode.clone(), rights));
            {
                let mut guard = self.root_inode.write();
                if let Kind::Root { entries } = guard.deref_mut() {
                    let existing_entry = entries.insert(preopen_name.clone(), inode);
                    if existing_entry.is_some() && !ignore_duplicates {
                        return Err(format!("Found duplicate entry for alias `{preopen_name}`"));
                    }
                }
            }
            self.add_folder(fd);
        }

        for PreopenedDir {
            path,
            alias,
            read,
            write,
            create,
        } in self.init_preopens.iter()
        {
            debug!(
                "Attempting to preopen {} with alias {:?}",
                &path.to_string_lossy(),
                &alias
            );
            let cur_dir_metadata = self
                .root_fs
                .metadata(path)
                .map_err(|e| format!("Could not get metadata for file {path:?}: {e}"))?;

            let kind = if cur_dir_metadata.is_dir() {
                Kind::Dir {
                    parent: self.root_inode.downgrade(),
                    path: path.clone(),
                    entries: Default::default(),
                }
            } else {
                return Err(format!(
                    "WASI only supports pre-opened directories right now; found \"{}\"",
                    path.to_string_lossy()
                ));
            };

            let rights = {
                // TODO: review tell' and fd_readwrite
                let mut rights = Rights::FD_ADVISE | Rights::FD_TELL | Rights::FD_SEEK;
                if *read {
                    rights |= Rights::FD_READ
                        | Rights::PATH_OPEN
                        | Rights::FD_READDIR
                        | Rights::PATH_READLINK
                        | Rights::PATH_FILESTAT_GET
                        | Rights::FD_FILESTAT_GET
                        | Rights::PATH_LINK_SOURCE
                        | Rights::POLL_FD_READWRITE
                        | Rights::SOCK_SHUTDOWN;
                }
                if *write {
                    // Renaming removes the entry from this directory.
                    rights |= Rights::PATH_RENAME_SOURCE
                        | Rights::FD_DATASYNC
                        | Rights::FD_FDSTAT_SET_FLAGS
                        | Rights::FD_WRITE
                        | Rights::FD_SYNC
                        | Rights::FD_ALLOCATE
                        | Rights::PATH_OPEN
                        | Rights::PATH_RENAME_TARGET
                        | Rights::PATH_FILESTAT_SET_SIZE
                        | Rights::PATH_FILESTAT_SET_TIMES
                        | Rights::FD_FILESTAT_SET_SIZE
                        | Rights::FD_FILESTAT_SET_TIMES
                        | Rights::PATH_REMOVE_DIRECTORY
                        | Rights::PATH_UNLINK_FILE
                        | Rights::POLL_FD_READWRITE
                        | Rights::SOCK_SHUTDOWN;
                }
                if *create {
                    rights |= Rights::PATH_CREATE_DIRECTORY
                        | Rights::PATH_CREATE_FILE
                        | Rights::PATH_LINK_TARGET
                        | Rights::PATH_OPEN
                        | Rights::PATH_RENAME_TARGET
                        | Rights::PATH_SYMLINK;
                }

                rights
            };
            let inode = if let Some(alias) = &alias {
                self.create_inode(inodes, kind, true, alias.clone())
            } else {
                self.create_inode(inodes, kind, true, path.to_string_lossy().into_owned())
            }
            .map_err(|e| {
                format!("Failed to create inode for preopened dir: WASI error code: {e}")
            })?;
            let fd_flags = {
                let mut fd_flags = 0;
                if *read {
                    fd_flags |= Fd::READ;
                }
                if *write {
                    // TODO: introduce API for finer grained control
                    fd_flags |= Fd::WRITE | Fd::APPEND | Fd::TRUNCATE;
                }
                if *create {
                    fd_flags |= Fd::CREATE;
                }
                fd_flags
            };
            let fd = self
                .create_fd(
                    rights,
                    rights,
                    Fdflags::empty(),
                    Fdflagsext::empty(),
                    fd_flags,
                    inode.clone(),
                )
                .map_err(|e| format!("Could not open fd for file {path:?}: {e}"))?;
            self.preopen_ceilings
                .write()
                .unwrap()
                .push((inode.clone(), rights));
            {
                let mut guard = self.root_inode.write();
                if let Kind::Root { entries } = guard.deref_mut() {
                    let key = if let Some(alias) = &alias {
                        alias.clone()
                    } else {
                        path.to_string_lossy().into_owned()
                    };
                    let existing_entry = entries.insert(key.clone(), inode);
                    if existing_entry.is_some() && !ignore_duplicates {
                        return Err(format!("Found duplicate entry for alias `{key}`"));
                    }
                }
            }
            self.add_folder(fd);
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_std_dev_inner(
        &self,
        inodes: &WasiInodes,
        handle: Box<dyn VirtualFile + Send + Sync + 'static>,
        name: &'static str,
        raw_fd: WasiFd,
        rights: Rights,
        fd_flags: Fdflags,
        st_ino: Inode,
    ) {
        let inode = {
            let stat = Filestat {
                st_filetype: Filetype::CharacterDevice,
                st_ino: st_ino.as_u64(),
                ..Filestat::default()
            };
            let kind = Kind::File {
                fd: Some(raw_fd),
                handle: Some(Arc::new(RwLock::new(handle))),
                path: "".into(),
            };
            inodes.add_inode_val(InodeVal {
                stat: RwLock::new(stat),
                is_preopened: true,
                name: RwLock::new(name.to_string().into()),
                kind: RwLock::new(kind),
            })
        };
        self.fd_map.write().unwrap().insert(
            false,
            raw_fd,
            Fd {
                inner: FdInner {
                    rights,
                    rights_inheriting: Rights::empty(),
                    flags: fd_flags,
                    offset: Arc::new(AtomicU64::new(0)),
                    readdir: Arc::default(),
                    fd_flags: Fdflagsext::empty(),
                    ofd: Arc::new(OpenFileDescription::default()),
                },
                // since we're not calling open on this, we don't need open flags
                open_flags: 0,
                inode,
                is_stdio: true,
            },
        );
    }

    pub fn get_stat_for_kind(&self, kind: &Kind) -> Result<Filestat, Errno> {
        self.stat_and_links(kind).map(|(stat, _)| stat)
    }

    /// Whether the file or folder of `inode` is gone from its file system, though nobody in
    /// this engine deleted it: the machine did, or a program of another engine that works on
    /// the same folder.
    pub(crate) fn is_deleted_outside(&self, inode: &InodeGuard) -> bool {
        let path = match inode.read().deref() {
            Kind::File { path, .. } | Kind::Dir { path, .. } => path.clone(),
            _ => return false,
        };
        matches!(
            self.root_fs.symlink_metadata(&path),
            Err(FsError::EntryNotFound)
        )
    }

    /// Takes the name `path` away from `inode` when its file is gone
    /// ([`Self::is_deleted_outside`]). Returns whether it did.
    pub(crate) fn forget_if_deleted(
        &self,
        inodes: &WasiInodes,
        base: WasiFd,
        path: &str,
        inode: &InodeGuard,
    ) -> bool {
        if !self.is_deleted_outside(inode) {
            return false;
        }
        let Ok((parent, _, name)) =
            self.get_owned_parent_inode_at_path(inodes, base, Path::new(path), true)
        else {
            return false;
        };
        let mut guard = parent.write();
        let Kind::Dir { entries, .. } = guard.deref_mut() else {
            return false;
        };
        let leads_there = entries
            .get(&name)
            .is_some_and(|entry| Arc::ptr_eq(&entry.inner, &inode.inner));
        if leads_there {
            entries.remove(&name);
        }
        leads_there
    }

    /// The stat of an inode for a program that asks. Its link count is the one of the
    /// file system; where that counts none, it is the count of the names in memory.
    /// (The count in `InodeVal::stat` is of those only: `unlink` deletes at 0.)
    pub(crate) fn stat_to_tell(&self, inode: &InodeGuard, kind: &Kind) -> Result<Filestat, Errno> {
        let (mut stat, links) = self.stat_and_links(kind)?;
        let noted = *inode.stat.read().unwrap();
        stat.st_nlink = links.unwrap_or(noted.st_nlink);
        // an open file knows its size, and not that it is a device
        if matches!(kind, Kind::File { .. }) && noted.st_filetype == Filetype::CharacterDevice {
            stat.st_filetype = noted.st_filetype;
        }
        Ok(stat)
    }

    fn stat_and_links(&self, kind: &Kind) -> Result<(Filestat, Option<u64>), Errno> {
        let md = match kind {
            Kind::File { handle, path, .. } => match handle {
                Some(wf) => {
                    let wf = wf.read().unwrap();
                    let stat = Filestat {
                        st_filetype: Filetype::RegularFile,
                        // as `Metadata::file_id`: a file of a package has no number
                        st_ino: wf
                            .lock_key()
                            .filter(|key| !matches!(key, FileKey::Volume { .. }))
                            .map_or(0, |key| key.number()),
                        st_size: wf.size(),
                        st_atim: wf.last_accessed(),
                        st_mtim: wf.last_modified(),
                        st_ctim: wf.created_time(),

                        ..Filestat::default()
                    };
                    return Ok((stat, wf.links()));
                }
                None => self
                    .root_fs
                    .metadata(path)
                    .map_err(fs_error_into_wasi_err)?,
            },
            Kind::Dir { path, .. } => self
                .root_fs
                .metadata(path)
                .map_err(fs_error_into_wasi_err)?,
            Kind::Symlink {
                path_to_symlink,
                relative_path,
                ..
            } => {
                let symlink_path = PosixPath::new("/")
                    .join(&PosixPath::from_path(path_to_symlink))
                    .into_path_buf();

                // The shared /proc view knows no target, so its size is this
                // process's.
                if self.proc_self_exe_at(&symlink_path).is_some() {
                    let stat = Filestat {
                        st_filetype: Filetype::SymbolicLink,
                        st_size: relative_path.as_os_str().len() as u64,
                        ..Filestat::default()
                    };
                    return Ok((stat, None));
                }

                match self.root_fs.symlink_metadata(&symlink_path) {
                    Ok(md) => md,
                    Err(FsError::EntryNotFound)
                        if self.ephemeral_symlink_at(&symlink_path).is_some() =>
                    {
                        let stat = Filestat {
                            st_filetype: Filetype::SymbolicLink,
                            st_size: relative_path.as_os_str().len() as u64,
                            ..Filestat::default()
                        };
                        return Ok((stat, None));
                    }
                    Err(err) => return Err(fs_error_into_wasi_err(err)),
                }
            }
            _ => return Err(Errno::Io),
        };
        let stat = Filestat {
            st_filetype: virtual_file_type_to_wasi_file_type(md.file_type()),
            st_size: md.len(),
            st_atim: md.accessed(),
            st_mtim: md.modified(),
            st_ctim: md.created(),
            st_ino: md.file_id.unwrap_or(0),
            ..Filestat::default()
        };
        Ok((stat, md.links))
    }

    /// `statfs` of the file system that holds `path`. A path that is gone
    /// (unlinked while open) is answered by its nearest existing parent,
    /// which lies in the same file system unless a mount was removed too.
    fn statfs_of_nearest(&self, path: &Path) -> Result<virtual_fs::FsStats, Errno> {
        let mut at = path;
        loop {
            match self.root_fs.statfs(at) {
                Err(FsError::EntryNotFound) => match at.parent() {
                    Some(parent) => at = parent,
                    None => return Err(Errno::Noent),
                },
                other => return other.map_err(fs_error_into_wasi_err),
            }
        }
    }

    /// `statfs` of the file system that holds an inode. Pipes, sockets and the
    /// other kernel-object fds report Linux's pseudo file systems for them.
    pub fn get_statfs_for_kind(&self, kind: &Kind) -> Result<Fsstat, Errno> {
        use virtual_fs::fs_stats::fs_type;
        let pseudo = |t: u64| virtual_fs::FsStats::memory(t, 0, 0, t);
        let stats = match kind {
            // An open file answers itself (fstatfs), so it still answers
            // after it was unlinked.
            Kind::File {
                handle: Some(handle),
                path,
                ..
            } => match handle.read().unwrap().fs_stats() {
                Ok(stats) => stats,
                Err(_) => self.statfs_of_nearest(path)?,
            },
            Kind::File { path, .. } | Kind::Dir { path, .. } => self.statfs_of_nearest(path)?,
            Kind::Root { .. } => self
                .root_fs
                .statfs(Path::new("/"))
                .map_err(fs_error_into_wasi_err)?,
            Kind::Symlink {
                path_to_symlink, ..
            } => {
                let symlink_path = PosixPath::new("/")
                    .join(&PosixPath::from_path(path_to_symlink))
                    .into_path_buf();
                // The symlink itself lives in its parent directory's file system.
                let dir = symlink_path.parent().unwrap_or(Path::new("/"));
                self.root_fs.statfs(dir).map_err(fs_error_into_wasi_err)?
            }
            Kind::PipeTx { .. } | Kind::PipeRx { .. } | Kind::DuplexPipe { .. } => {
                pseudo(fs_type::PIPEFS)
            }
            Kind::Socket { .. } => pseudo(fs_type::SOCKFS),
            Kind::Epoll { .. } | Kind::EventNotifications { .. } => pseudo(fs_type::ANON_INODE),
            Kind::Buffer { .. } => pseudo(fs_type::TMPFS),
        };
        Ok(fsstat_from(stats))
    }

    /// What `stat` reports beyond WASI's filestat for the file behind `kind`,
    /// in an instance that started as `instance_ids`.
    ///
    /// - The mode, when the backend keeps one (host files; memory files after
    ///   a chmod).
    /// - The owner, mapped the way a Linux user namespace maps it: a host file
    ///   owned by the engine's own user and group shows the instance's ids,
    ///   one owned by anybody else shows [`OVERFLOW_ID`](crate::OVERFLOW_ID),
    ///   files the engine made (memory, packages, pipes) are the instance's
    ///   own, and a file a process made shows that process's ids at the
    ///   time (recorded with `set_owner`).
    pub fn filestat_ext_for_kind(
        &self,
        kind: &Kind,
        instance_ids: (u32, u32),
    ) -> wasmer_wasix_types::wasi::Filestat2Ext {
        use wasmer_wasix_types::wasi::Filestat2Ext;
        let md = match kind {
            Kind::File { path, .. } | Kind::Dir { path, .. } => self.root_fs.metadata(path).ok(),
            _ => None,
        };
        let (uid, gid) = guest_owner(
            md.as_ref().and_then(|md| md.owner),
            host_ids(),
            instance_ids,
        );
        let mut ext = Filestat2Ext {
            uid,
            gid,
            valid: Filestat2Ext::UID | Filestat2Ext::GID,
            ..Filestat2Ext::default()
        };
        let mode = match kind {
            // WASI has no file type for a pipe, so its mode carries the type as well
            Kind::PipeRx { .. } | Kind::PipeTx { .. } | Kind::DuplexPipe { .. } => {
                Some(S_IFIFO | 0o600)
            }
            _ => md.and_then(|md| md.mode),
        };
        if let Some(mode) = mode {
            ext.mode = mode;
            ext.valid |= Filestat2Ext::MODE;
        }
        ext
    }

    /// Closes an open FD under `fd_map.write()`, capturing a file handle for
    /// post-close flush while the map lock is held.
    ///
    /// Lock order: `fd_map` write, then inode read (never the reverse).
    pub(crate) fn close_fd_and_capture_flush(&self, fd: WasiFd) -> CloseFdOutcome {
        let mut fd_map = self.fd_map.write().unwrap();
        self.close_fd_locked(&mut fd_map, fd)
    }

    /// Closes an open FD in an already write-locked fd map.
    ///
    /// The fd's open file description drops its flock lock when this was
    /// its last fd; the process drops its fcntl record locks on the file.
    fn close_fd_locked(&self, fd_map: &mut FdList, fd: WasiFd) -> CloseFdOutcome {
        let Some(fd_ref) = fd_map.get(fd) else {
            trace!(%fd, "closing file descriptor failed - {}", Errno::Badf);
            return CloseFdOutcome::not_found();
        };

        if !fd_ref.is_stdio && Self::is_folder_entry(&self.folders.read().unwrap(), fd, fd_ref) {
            return CloseFdOutcome {
                skipped_preopen: true,
                removed: false,
                flush_target: None,
            };
        }

        let flush_target = Self::file_flush_target(&fd_ref.inode);

        match fd_map.remove(fd) {
            Some(fd_ref) => {
                let inode = fd_ref.inode.ino().as_u64();
                let ref_cnt = fd_ref.inode.ref_cnt();
                if ref_cnt == 1 {
                    trace!(%fd, %inode, %ref_cnt, "closing file descriptor");
                } else {
                    trace!(%fd, %inode, %ref_cnt, "weakening file descriptor");
                }
                self.release_fcntl_locks_on_close(&fd_ref, flush_target.as_ref());
            }
            None => {
                trace!(%fd, "closing file descriptor failed - {}", Errno::Badf);
                return CloseFdOutcome::not_found();
            }
        }

        // What stood on the number of a folder is gone: the folder is there again.
        // The libc starts its paths from it, and nothing else may take the number.
        let folders = self.folders.read().unwrap();
        if let Some((_, folder)) = folders.iter().find(|(number, _)| *number == fd) {
            fd_map.insert(true, fd, folder.clone());
        }

        CloseFdOutcome {
            skipped_preopen: false,
            removed: true,
            flush_target,
        }
    }

    pub(crate) async fn flush_file_best_effort(file: VirtualFileLock) {
        let result = FlushPoller { file }.await;
        match result {
            Ok(())
            | Err(Errno::Isdir)
            | Err(Errno::Io)
            | Err(Errno::Access)
            // EINVAL is returned by e.g. pipe-backed stdio and is safe to ignore.
            | Err(Errno::Inval) => {}
            Err(err) => trace!("flush during bulk close failed - {}", err),
        }
    }

    fn file_flush_target(inode: &InodeGuard) -> Option<VirtualFileLock> {
        let guard = inode.read();
        match guard.deref() {
            Kind::File {
                handle: Some(file), ..
            } => Some(file.clone()),
            _ => None,
        }
    }

    /// Closes an open FD, handling all details such as FD being preopen
    pub(crate) fn close_fd(&self, fd: WasiFd) -> Result<(), Errno> {
        let _ = self.close_fd_and_capture_flush(fd);
        Ok(())
    }

    /// Makes `pid` the owner whose fcntl record locks the closes of this fd
    /// table release.
    pub(crate) fn bind_fcntl_lock_owner(&self, table: &Arc<FileLockTable>, pid: u32) {
        let mut owner = self
            .fcntl_lock_owner
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let bound = matches!(
            owner.as_ref(),
            Some(current) if current.pid == pid && Arc::ptr_eq(&current.table, table)
        );
        if !bound {
            *owner = Some(FcntlLockOwner {
                table: table.clone(),
                pid,
            });
        }
    }

    /// POSIX: a process that closes any fd of a file loses all its record
    /// locks on that file. `file` is the closed fd's open file, captured
    /// before the close. The key is read only if the file is not busy, so a
    /// close never waits under the fd map lock; the table also finds the key
    /// through the fd's inode.
    fn release_fcntl_locks_on_close(&self, closed: &Fd, file: Option<&VirtualFileLock>) {
        let owner = {
            let owner = self
                .fcntl_lock_owner
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match owner.as_ref() {
                Some(owner) => owner.clone(),
                None => return,
            }
        };
        if !owner.table.holds_range_locks(owner.pid) {
            return;
        }
        let key = match file {
            Some(file) => file.try_read().ok().and_then(|file| file.lock_key()),
            None => {
                let path = match closed.inode.read().deref() {
                    Kind::Dir { path, .. } => Some(path.clone()),
                    _ => None,
                };
                path.and_then(|path| self.root_fs.lock_key_at(&path))
            }
        };
        owner
            .table
            .release_ranges_on_close(owner.pid, key, closed.inode.ino().as_u64());
    }

    /// The lock key of the file behind `fd` and the file's size (for
    /// whence END). EBADF for a closed handle, EINVAL for an fd with no key:
    /// pipes, sockets, stdio and files of a filesystem without identities.
    pub(crate) fn lock_target(&self, fd: &Fd) -> Result<(FileKey, u64), Errno> {
        enum Target {
            File(VirtualFileLock),
            Dir(PathBuf),
        }
        let target = {
            let guard = fd.inode.read();
            match guard.deref() {
                // Special files (stdio) have one shared handle that a
                // blocked read may hold; they have no key anyway.
                Kind::File { fd: Some(_), .. } => return Err(Errno::Inval),
                Kind::File {
                    handle: Some(handle),
                    ..
                } => Target::File(handle.clone()),
                Kind::File { handle: None, .. } => return Err(Errno::Badf),
                Kind::Dir { path, .. } => Target::Dir(path.clone()),
                _ => return Err(Errno::Inval),
            }
        };
        match target {
            Target::File(handle) => {
                let file = handle.read().unwrap_or_else(|p| p.into_inner());
                let key = file.lock_key().ok_or(Errno::Inval)?;
                Ok((key, file.size()))
            }
            Target::Dir(path) => {
                let key = self.root_fs.lock_key_at(&path).ok_or(Errno::Inval)?;
                let size = self.root_fs.metadata(&path).map(|m| m.len).unwrap_or(0);
                Ok((key, size))
            }
        }
    }
}

impl std::fmt::Debug for WasiFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Ok(guard) = self.current_dir.try_lock() {
            write!(f, "current_dir={} ", guard.as_str())?;
        } else {
            write!(f, "current_dir=(locked) ")?;
        }
        if let Ok(guard) = self.fd_map.read() {
            write!(
                f,
                "next_fd={} max_fd={:?} ",
                guard.next_free_fd(),
                guard.last_fd()
            )?;
        } else {
            write!(f, "next_fd=(locked) max_fd=(locked) ")?;
        }
        write!(f, "{:?}", self.root_fs)
    }
}

/// Returns the default filesystem backing
pub fn default_fs_backing() -> Arc<dyn virtual_fs::FileSystem + Send + Sync> {
    cfg_select! {
        feature = "host-fs" => {
            Arc::new(virtual_fs::host_fs::FileSystem::new(tokio::runtime::Handle::current(), "/").unwrap())
        }
        not(feature = "host-fs") => {
            Arc::<virtual_fs::mem_fs::FileSystem>::default()
        }
        _ => {
            Arc::<FallbackFileSystem>::default()
        }
    }
}

#[derive(Debug, Default)]
pub struct FallbackFileSystem;

impl FallbackFileSystem {
    fn fail() -> ! {
        panic!(
            "No filesystem set for wasmer-wasi, please enable either the `host-fs` or `mem-fs` feature or set your custom filesystem with `WasiEnvBuilder::set_fs`"
        );
    }
}

impl FileSystem for FallbackFileSystem {
    fn readlink(&self, _path: &Path) -> virtual_fs::Result<PathBuf> {
        Self::fail()
    }
    fn read_dir(&self, _path: &Path) -> Result<virtual_fs::ReadDir, FsError> {
        Self::fail();
    }
    fn create_dir(&self, _path: &Path) -> Result<(), FsError> {
        Self::fail();
    }
    fn remove_dir(&self, _path: &Path) -> Result<(), FsError> {
        Self::fail();
    }
    fn rename<'a>(&'a self, _from: &Path, _to: &Path) -> BoxFuture<'a, Result<(), FsError>> {
        Self::fail();
    }
    fn metadata(&self, _path: &Path) -> Result<virtual_fs::Metadata, FsError> {
        Self::fail();
    }
    fn symlink_metadata(&self, _path: &Path) -> Result<virtual_fs::Metadata, FsError> {
        Self::fail();
    }
    fn remove_file(&self, _path: &Path) -> Result<(), FsError> {
        Self::fail();
    }
    fn new_open_options(&self) -> virtual_fs::OpenOptions<'_> {
        Self::fail();
    }
}

pub fn virtual_file_type_to_wasi_file_type(file_type: virtual_fs::FileType) -> Filetype {
    // TODO: handle other file types
    if file_type.is_dir() {
        Filetype::Directory
    } else if file_type.is_file() {
        Filetype::RegularFile
    } else if file_type.is_symlink() {
        Filetype::SymbolicLink
    } else if file_type.is_char_device() {
        Filetype::CharacterDevice
    } else if file_type.is_block_device() {
        Filetype::BlockDevice
    } else {
        Filetype::Unknown
    }
}

pub fn fs_error_from_wasi_err(err: Errno) -> FsError {
    match err {
        Errno::Badf => FsError::InvalidFd,
        Errno::Exist => FsError::AlreadyExists,
        Errno::Io => FsError::IOError,
        Errno::Addrinuse => FsError::AddressInUse,
        Errno::Addrnotavail => FsError::AddressNotAvailable,
        Errno::Pipe => FsError::BrokenPipe,
        Errno::Connaborted => FsError::ConnectionAborted,
        Errno::Connrefused => FsError::ConnectionRefused,
        Errno::Connreset => FsError::ConnectionReset,
        Errno::Xdev => FsError::CrossesDevices,
        Errno::Intr => FsError::Interrupted,
        Errno::Inval => FsError::InvalidInput,
        Errno::Notconn => FsError::NotConnected,
        Errno::Nodev => FsError::NoDevice,
        Errno::Noent => FsError::EntryNotFound,
        Errno::Perm => FsError::PermissionDenied,
        Errno::Timedout => FsError::TimedOut,
        Errno::Proto => FsError::UnexpectedEof,
        Errno::Again => FsError::WouldBlock,
        Errno::Nospc => FsError::StorageFull,
        Errno::Notempty => FsError::DirectoryNotEmpty,
        _ => FsError::UnknownError,
    }
}

/// The ABI form of a file system's statistics.
pub fn fsstat_from(s: virtual_fs::FsStats) -> Fsstat {
    Fsstat {
        fs_type: s.fs_type,
        bsize: s.bsize,
        frsize: s.frsize,
        blocks: s.blocks,
        bfree: s.bfree,
        bavail: s.bavail,
        files: s.files,
        ffree: s.ffree,
        fsid: s.fsid,
        namemax: s.namemax,
        flags: s.flags,
    }
}

pub fn fs_error_into_wasi_err(fs_error: FsError) -> Errno {
    match fs_error {
        FsError::AlreadyExists => Errno::Exist,
        FsError::AddressInUse => Errno::Addrinuse,
        FsError::AddressNotAvailable => Errno::Addrnotavail,
        FsError::BaseNotDirectory => Errno::Notdir,
        FsError::BrokenPipe => Errno::Pipe,
        FsError::ConnectionAborted => Errno::Connaborted,
        FsError::ConnectionRefused => Errno::Connrefused,
        FsError::ConnectionReset => Errno::Connreset,
        FsError::CrossesDevices => Errno::Xdev,
        FsError::Interrupted => Errno::Intr,
        FsError::InvalidData => Errno::Io,
        FsError::InvalidFd => Errno::Badf,
        FsError::InvalidInput => Errno::Inval,
        FsError::IOError => Errno::Io,
        FsError::NoDevice => Errno::Nodev,
        FsError::NotAFile => Errno::Inval,
        FsError::NotConnected => Errno::Notconn,
        FsError::EntryNotFound => Errno::Noent,
        FsError::PermissionDenied => Errno::Perm,
        FsError::TimedOut => Errno::Timedout,
        FsError::UnexpectedEof => Errno::Proto,
        FsError::WouldBlock => Errno::Again,
        FsError::WriteZero => Errno::Nospc,
        FsError::DirectoryNotEmpty => Errno::Notempty,
        FsError::StorageFull => Errno::Nospc,
        FsError::Lock | FsError::UnknownError => Errno::Io,
        FsError::Unsupported => Errno::Notsup,
        FsError::TooManyOpenFiles => Errno::Nfile,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use once_cell::sync::OnceCell;
    use tempfile::tempdir;
    use virtual_fs::{RootFileSystemBuilder, TmpFileSystem};
    use wasmer::{Engine, Store};
    use wasmer_config::package::PackageId;
    use wasmer_wasix_types::wasi::Oflags;

    use crate::WasiEnvBuilder;

    #[test]
    fn a_file_owner_maps_like_a_user_namespace() {
        // Files the engine made, and host files of the engine's own user.
        assert_eq!(guest_owner_id(None, Some(501), 1000), 1000);
        assert_eq!(guest_owner_id(Some(501), Some(501), 1000), 1000);
        // Anybody else's host file is nobody's.
        assert_eq!(guest_owner_id(Some(0), Some(501), 1000), crate::OVERFLOW_ID);
        assert_eq!(guest_owner_id(Some(7), None, 1000), crate::OVERFLOW_ID);
        // An engine run as root, with a root guest.
        assert_eq!(guest_owner_id(Some(0), Some(0), 0), 0);
    }

    #[tokio::test]
    async fn an_instance_runs_as_1000_unless_told_and_children_inherit() {
        let env = WasiEnvBuilder::new("t")
            .engine(Engine::default())
            .build()
            .unwrap();
        assert_eq!(
            env.state.credentials(),
            crate::state::credentials_for(1000, 1000)
        );
        assert_eq!(env.state.instance_ids, (1000, 1000));

        let root = WasiEnvBuilder::new("t")
            .engine(Engine::default())
            .identity(0, 0)
            .build()
            .unwrap();
        assert_eq!(
            root.state.credentials(),
            crate::state::credentials_for(0, 0)
        );

        // A set before a fork is inherited; exec makes the saved ids effective.
        root.state.credentials.lock().unwrap().euid = 1234;
        let child = root.state.fork();
        assert_eq!(child.credentials(), root.state.credentials());
        assert_eq!(child.instance_ids, (0, 0));
        child.exec_credentials();
        assert_eq!(child.credentials().suid, 1234);
        assert_eq!(root.state.credentials().suid, 0);
    }

    #[test]
    fn a_recorded_owner_is_shown_as_it_is() {
        use virtual_fs::Owner;
        let own = (Some(501), Some(20));
        // Recorded by a guest process: no mapping.
        let guest = Some(Owner::Guest {
            uid: 1234,
            gid: 4321,
        });
        assert_eq!(guest_owner(guest, own, (0, 0)), (1234, 4321));
        // Host owners map; nothing recorded is the instance's.
        let mine = Some(Owner::Host { uid: 501, gid: 20 });
        assert_eq!(guest_owner(mine, own, (0, 0)), (0, 0));
        let roots = Some(Owner::Host { uid: 0, gid: 0 });
        let nobody = (crate::OVERFLOW_ID, crate::OVERFLOW_ID);
        assert_eq!(guest_owner(roots, own, (1000, 1000)), nobody);
        assert_eq!(guest_owner(None, own, (1000, 1000)), (1000, 1000));
    }

    #[tokio::test]
    async fn memory_files_belong_to_the_instance_and_keep_a_chmod() {
        use wasmer_wasix_types::wasi::Filestat2Ext;

        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let wasi_fs =
            WasiFs::new_with_preopen(&inodes, &[], &["/".to_string()], fs_backing).unwrap();
        wasi_fs.root_fs.create_dir(Path::new("/d")).unwrap();
        let ext_of = |path: &str| {
            let inode = wasi_fs
                .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, path, false)
                .unwrap();
            let guard = inode.read();
            wasi_fs.filestat_ext_for_kind(guard.deref(), (1000, 1000))
        };

        // No mode yet: the libc uses its defaults.
        let ext = ext_of("/d");
        assert_eq!((ext.uid, ext.gid), (1000, 1000));
        assert_eq!(ext.valid, Filestat2Ext::UID | Filestat2Ext::GID);

        // A directory keeps a chmod, 0 included.
        for mode in [0o700, 0] {
            wasi_fs.root_fs.set_mode(Path::new("/d"), mode).unwrap();
            let ext = ext_of("/d");
            assert_eq!(
                ext.valid,
                Filestat2Ext::MODE | Filestat2Ext::UID | Filestat2Ext::GID
            );
            assert_eq!(ext.mode, mode);
        }
    }
    use crate::bin_factory::{BinaryPackage, BinaryPackageMount, BinaryPackageMounts};

    #[test]
    fn cross_device_errors_preserve_wasi_errno() {
        let error = FsError::from(std::io::Error::from(std::io::ErrorKind::CrossesDevices));
        assert_eq!(fs_error_into_wasi_err(error), Errno::Xdev);
        let error: std::io::Error = fs_error_from_wasi_err(Errno::Xdev).into();
        assert_eq!(error.kind(), std::io::ErrorKind::CrossesDevices);
    }

    #[tokio::test]
    async fn dup2_preserves_active_stdio_rights() {
        let init = WasiEnvBuilder::new("test_prog")
            .engine(Engine::default())
            .build_init()
            .unwrap();
        let fs = &init.state.fs;
        let stdout = fs.get_fd(__WASI_STDOUT_FILENO).unwrap();
        assert!(stdout.inner.rights.contains(Rights::FD_FILESTAT_GET));
        assert!(stdout.inner.rights_inheriting.is_empty());

        fs.dup2_at(__WASI_STDOUT_FILENO, 42).unwrap();
        let duplicate = fs.get_fd(42).unwrap();
        assert_eq!(duplicate.inner.rights, stdout.inner.rights);
        assert!(duplicate.inner.rights.contains(Rights::FD_FILESTAT_GET));
    }

    fn webc_symlink_fs() -> virtual_fs::WebcVolumeFileSystem {
        let timestamps = webc::v3::Timestamps::default();
        let dir = webc::v3::write::Directory::new(
            std::collections::BTreeMap::from_iter([
                (
                    webc::PathSegment::parse("target.txt").unwrap(),
                    webc::v3::write::DirEntry::File(webc::v3::write::FileEntry::borrowed(
                        b"target", timestamps,
                    )),
                ),
                (
                    webc::PathSegment::parse("link").unwrap(),
                    webc::v3::write::DirEntry::Symlink(webc::v3::write::SymlinkEntry::borrowed(
                        "target.txt",
                        timestamps,
                    )),
                ),
            ]),
            timestamps,
        );
        let manifest = webc::metadata::Manifest::default();
        let mut writer = webc::v3::write::Writer::new(webc::v3::ChecksumAlgorithm::Sha256)
            .write_manifest(&manifest)
            .unwrap()
            .write_atoms(std::collections::BTreeMap::new())
            .unwrap();
        writer.write_volume("atom", dir).unwrap();
        let webc = writer.finish(webc::v3::SignatureAlgorithm::None).unwrap();
        let container = wasmer_package::utils::from_bytes(webc).unwrap();
        let volume = container.volumes()["atom"].clone();

        virtual_fs::WebcVolumeFileSystem::new(volume)
    }

    fn assert_same_fd_state(before: &Fd, after: &Fd) {
        assert_eq!(before.inner.rights, after.inner.rights);
        assert_eq!(
            before.inner.rights_inheriting,
            after.inner.rights_inheriting
        );
        assert_eq!(before.inner.flags, after.inner.flags);
        assert!(Arc::ptr_eq(&before.inner.offset, &after.inner.offset));
        assert_eq!(before.open_flags, after.open_flags);
        assert_eq!(before.inode.ino(), after.inode.ino());
        assert!(Arc::ptr_eq(&before.inode.inner, &after.inode.inner));
        assert_eq!(before.is_stdio, after.is_stdio);
    }

    fn spawn_dup2_test_file(env: &crate::WasiEnv, name: &str) -> WasiFd {
        let fs = &env.state.fs;
        let inode = fs.create_inode_with_default_stat(
            &env.state.inodes,
            Kind::File {
                handle: Some(Arc::new(RwLock::new(Box::new(
                    virtual_fs::StaticFile::new(vec![b'S']),
                )))),
                path: name.into(),
                fd: None,
            },
            false,
            name.to_owned().into(),
        );
        fs.create_fd(
            Rights::FD_READ,
            Rights::FD_WRITE,
            Fdflags::APPEND | Fdflags::NONBLOCK,
            Fdflagsext::from_bits_preserve(Fdflagsext::CLOEXEC.bits() | 0x80),
            Fd::READ,
            inode,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn spawn_dup2_identity_is_child_local_and_preserves_fd_state() {
        let store = Store::default();
        let env = WasiEnvBuilder::new("test")
            .engine(store.engine().clone())
            .build()
            .unwrap();
        let parent = &env.state.fs;
        let fd = spawn_dup2_test_file(&env, "source");
        let control = spawn_dup2_test_file(&env, "control");
        let parent_before = parent.get_fd(fd).unwrap();
        parent_before.inner.offset.store(37, Ordering::Relaxed);
        assert!(fd > 2 && !parent_before.is_stdio && !parent_before.inode.is_preopened);

        let child = parent.fork();
        let before = child.get_fd(fd).unwrap();
        let handles = before.inode.handle_count();

        assert_eq!(child.dup2_for_spawn(99, fd).unwrap_err(), Errno::Badf);
        assert_eq!(child.dup2_for_spawn(99, 99).unwrap_err(), Errno::Badf);
        assert_eq!(
            child.dup2_for_spawn(fd, MAX_FD + 1).unwrap_err(),
            Errno::Badf
        );
        let after_invalid_source = child.get_fd(fd).unwrap();
        assert_same_fd_state(&before, &after_invalid_source);
        assert_eq!(before.inner.fd_flags, after_invalid_source.inner.fd_flags);

        assert!(child.dup2_for_spawn(fd, fd).unwrap().is_none());
        assert!(child.dup2_for_spawn(fd, fd).unwrap().is_none());
        let after_spawn_action = child.get_fd(fd).unwrap();
        assert_same_fd_state(&before, &after_spawn_action);
        let mut expected_flags = before.inner.fd_flags;
        expected_flags.set(Fdflagsext::CLOEXEC, false);
        assert_eq!(after_spawn_action.inner.fd_flags, expected_flags);
        assert_eq!(after_spawn_action.inner.offset.load(Ordering::Relaxed), 37);
        assert_eq!(before.inode.handle_count(), handles);

        child.close_cloexec_fds().await;
        assert_same_fd_state(&before, &child.get_fd(fd).unwrap());
        assert_eq!(child.get_fd(control).unwrap_err(), Errno::Badf);
        assert!(parent.get_fd(control).is_ok());
        assert_eq!(before.inode.handle_count(), handles);

        assert!(parent.dup2_at(fd, fd).unwrap().is_none());
        let parent_after = parent.get_fd(fd).unwrap();
        assert_same_fd_state(&parent_before, &parent_after);
        assert_eq!(parent_before.inner.fd_flags, parent_after.inner.fd_flags);
    }

    /// A guest's fd 3 is the root preopen, and a dup2 onto it is refused: the
    /// programs it starts look for their folders there. The engine finds the
    /// root through `VIRTUAL_ROOT_FD`, which no guest can replace.
    /// `exec 3>&1` in a shell: the number of a folder is an ordinary descriptor
    /// for the program, its own paths go on working, and the next program finds
    /// every folder without a gap.
    #[tokio::test]
    async fn a_folder_descriptor_can_be_replaced_and_the_next_program_finds_its_folders() {
        let store = Store::default();
        let env = WasiEnvBuilder::new("test")
            .engine(store.engine().clone())
            .build()
            .unwrap();
        let fs = &env.state.fs;
        assert!(VIRTUAL_ROOT_FD > MAX_FD);
        let folders_of = |fs: &WasiFs| -> Vec<WasiFd> {
            // what a libc does at the start of a program
            let mut found = vec![];
            for fd in FIRST_FOLDER_FD.. {
                match fs.prestat_fd(fd) {
                    Ok(stat) if matches!(stat.pr_type, Preopentype::Dir) => found.push(fd),
                    Ok(_) => {}
                    Err(err) => {
                        assert_eq!(err, Errno::Badf);
                        break;
                    }
                }
            }
            found
        };
        let before = folders_of(fs);
        assert_eq!(before.first(), Some(&3));
        let root = fs.get_fd_inode(3).unwrap();

        let of_folder = fs.fdstat(3).unwrap();
        fs.dup2_at(__WASI_STDOUT_FILENO, 3).unwrap();
        let replaced = fs.fdstat(3).unwrap();
        assert_ne!(replaced.fs_filetype, Filetype::Directory);
        assert_eq!(
            replaced.fs_rights_inheriting,
            of_folder.fs_rights_inheriting
        );
        assert!(Arc::ptr_eq(
            &fs.get_dir_inode(3).unwrap().inner,
            &root.inner
        ));

        let next = fs.fork();
        next.seat_folders();
        assert_eq!(folders_of(&next).len(), before.len());
        assert!(!folders_of(&next).contains(&3));
        assert_ne!(next.fdstat(3).unwrap().fs_filetype, Filetype::Directory);

        // closed again: the folder is back at 3 at once, and nothing is left behind
        fs.close_fd(3).unwrap();
        assert_eq!(folders_of(fs), before);
        next.close_fd(3).unwrap();
        next.seat_folders();
        assert_eq!(folders_of(&next), before);
        assert_eq!(
            next.fd_map.read().unwrap().last_fd(),
            before.last().copied()
        );

        // a folder itself cannot be closed, and no other directory takes its place
        next.close_fd(3).unwrap();
        assert_eq!(folders_of(&next), before);
        let other = next.create_fd(
            ALL_RIGHTS,
            ALL_RIGHTS,
            Fdflags::empty(),
            Fdflagsext::empty(),
            Fd::READ,
            next.create_inode_with_default_stat(
                &env.state.inodes,
                Kind::Dir {
                    parent: root.downgrade(),
                    path: "/x".into(),
                    entries: Default::default(),
                },
                false,
                "x".into(),
            ),
        );
        assert_eq!(next.dup2_at(other.unwrap(), 3).unwrap_err(), Errno::Notsup);
    }

    #[tokio::test]
    async fn two_pipes_have_two_inode_numbers() {
        let env = WasiEnvBuilder::new("test")
            .engine(Engine::default())
            .build()
            .unwrap();
        let pipe = || {
            let (tx, _) = virtual_fs::Pipe::new().split();
            env.state.fs.create_inode_with_default_stat(
                &env.state.inodes,
                Kind::PipeTx { tx },
                false,
                "pipe".into(),
            )
        };
        assert_ne!(pipe().ino().as_u64(), pipe().ino().as_u64());
    }

    /// `/dev/fd/N` opens the file of descriptor N anew, also a deleted one, and
    /// a stream of the engine is duplicated.
    #[tokio::test]
    async fn dev_fd_opens_the_file_behind_a_descriptor() {
        let store = Store::default();
        let env = WasiEnvBuilder::new("test")
            .engine(store.engine().clone())
            .preopen_dir("/")
            .unwrap()
            .build()
            .unwrap();
        let fs = &env.state.fs;
        let open = |path: &str, o_flags: Oflags, at: Option<WasiFd>| {
            crate::syscalls::path_open_internal(
                &env,
                VIRTUAL_ROOT_FD,
                0,
                path,
                o_flags,
                Rights::FD_READ | Rights::FD_WRITE,
                Rights::empty(),
                Fdflags::empty(),
                Fdflagsext::empty(),
                at,
            )
            .unwrap()
        };
        let offset = |fd: WasiFd| {
            let entry = fs.get_fd(fd).unwrap();
            entry.inner.offset.load(Ordering::Relaxed)
        };
        let same_file = |a: WasiFd, b: WasiFd| {
            let (a, b) = (fs.get_fd_inode(a).unwrap(), fs.get_fd_inode(b).unwrap());
            Arc::ptr_eq(&a.inner, &b.inner)
        };

        let fd = open("/tmp/f", Oflags::CREATE, None).unwrap();
        fs.get_fd(fd)
            .unwrap()
            .inner
            .offset
            .store(2, Ordering::Relaxed);
        let name = format!("/dev/fd/{fd}");
        let again = open(&name, Oflags::empty(), None).unwrap();
        assert!(again != fd && same_file(again, fd));
        assert_eq!((offset(again), offset(fd)), (0, 2));
        assert_eq!(open(&name, Oflags::empty(), Some(60)), Ok(60));
        assert!(same_file(60, fd));

        // the name leads to another file now
        let tmp = fs
            .get_inode_at_path(&env.state.inodes, VIRTUAL_ROOT_FD, "/tmp", true)
            .unwrap();
        match tmp.write().deref_mut() {
            Kind::Dir { entries, .. } => entries.remove("f").unwrap(),
            _ => unreachable!(),
        };
        let deleted = open(&name, Oflags::empty(), None).unwrap();
        assert!(same_file(deleted, fd));
        assert_eq!(offset(deleted), 0);

        let stdin = open("/dev/stdin", Oflags::empty(), Some(61)).unwrap();
        assert!(fs.get_fd(stdin).unwrap().is_stdio && same_file(stdin, 0));
        assert_eq!(open("/dev/fd/77", Oflags::empty(), None), Err(Errno::Noent));
        assert_eq!(
            open("/dev/fd/0", Oflags::CREATE | Oflags::EXCL, None),
            Err(Errno::Exist)
        );

        for (path, named) in [
            ("dev/fd/4", Some(4)),
            ("/dev//fd/./4", Some(4)),
            ("/proc/self/fd/4", Some(4)),
            ("/dev/stderr", Some(2)),
            ("/dev/fd/stderr", None),
            ("/dev/2", None),
            ("/tmp/4", None),
            ("/dev/fd/", None),
        ] {
            assert_eq!(fs.fd_named_by(VIRTUAL_ROOT_FD, path), named, "{path}");
        }
    }

    #[tokio::test]
    async fn spawn_dup2_rejects_a_file_without_an_open_handle() {
        let store = Store::default();
        let env = WasiEnvBuilder::new("test")
            .engine(store.engine().clone())
            .build()
            .unwrap();
        let fs = &env.state.fs;
        let fd = spawn_dup2_test_file(&env, "closed");
        let target = spawn_dup2_test_file(&env, "target");
        let before = fs.get_fd(fd).unwrap();
        let target_before = fs.get_fd(target).unwrap();
        if let Kind::File { handle, .. } = &mut *before.inode.write() {
            *handle = None;
        } else {
            panic!("expected a file");
        }
        for destination in [fd, target] {
            assert_eq!(fs.dup2_for_spawn(fd, destination).unwrap_err(), Errno::Badf);
        }
        assert_eq!(fs.dup2_at(fd, fd).unwrap_err(), Errno::Badf);
        let after = fs.get_fd(fd).unwrap();
        let target_after = fs.get_fd(target).unwrap();
        assert_same_fd_state(&before, &after);
        assert_same_fd_state(&target_before, &target_after);
        assert_eq!(before.inner.fd_flags, after.inner.fd_flags);
        assert_eq!(target_before.inner.fd_flags, target_after.inner.fd_flags);
    }

    #[tokio::test]
    async fn spawn_dup2_distinct_fd_keeps_existing_dup2_behavior() {
        let store = Store::default();
        let env = WasiEnvBuilder::new("test")
            .engine(store.engine().clone())
            .build()
            .unwrap();
        let fs = &env.state.fs;
        let src = spawn_dup2_test_file(&env, "source");
        let dst = spawn_dup2_test_file(&env, "target");
        let source = fs.get_fd(src).unwrap();
        let ordinary = fs.fork();

        assert!(fs.dup2_for_spawn(src, dst).unwrap().is_some());
        assert!(ordinary.dup2_at(src, dst).unwrap().is_some());

        let target = fs.get_fd(dst).unwrap();
        let ordinary_target = ordinary.get_fd(dst).unwrap();
        assert_same_fd_state(&ordinary_target, &target);
        assert_eq!(ordinary_target.inner.fd_flags, target.inner.fd_flags);
        assert_eq!(source.inode.ino(), target.inode.ino());
        assert!(Arc::ptr_eq(&source.inner.offset, &target.inner.offset));
        assert!(source.inner.fd_flags.contains(Fdflagsext::CLOEXEC));
        assert!(!target.inner.fd_flags.contains(Fdflagsext::CLOEXEC));
    }

    #[tokio::test]
    async fn rebuilding_preopens_replaces_their_ceilings() {
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let preopen = PreopenedDir {
            path: PathBuf::from("/"),
            alias: Some("data".to_string()),
            read: true,
            ..Default::default()
        };
        let wasi_fs = WasiFs::new_with_preopen(&inodes, &[preopen], &[], fs_backing).unwrap();

        wasi_fs.create_preopens(&inodes, true).unwrap();

        assert_eq!(wasi_fs.preopen_ceilings.read().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_relative_path_to_absolute() {
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let wasi_fs = WasiFs::new_init(fs_backing, &inodes, FS_ROOT_INO).unwrap();

        // Test absolute path (returned as-is, no normalization)
        assert_eq!(
            wasi_fs.relative_path_to_absolute("/foo/bar".to_string()),
            "/foo/bar"
        );
        assert_eq!(wasi_fs.relative_path_to_absolute("/".to_string()), "/");

        // Absolute paths with special components are not normalized
        assert_eq!(
            wasi_fs.relative_path_to_absolute("//foo//bar//".to_string()),
            "//foo//bar//"
        );
        assert_eq!(
            wasi_fs.relative_path_to_absolute("/a/b/./c".to_string()),
            "/a/b/./c"
        );
        assert_eq!(
            wasi_fs.relative_path_to_absolute("/a/b/../c".to_string()),
            "/a/b/../c"
        );

        // Test relative path with root as current dir
        assert_eq!(
            wasi_fs.relative_path_to_absolute("foo/bar".to_string()),
            "/foo/bar"
        );
        assert_eq!(wasi_fs.relative_path_to_absolute("foo".to_string()), "/foo");

        // Test with different current directory
        wasi_fs.set_current_dir("/home/user");
        assert_eq!(
            wasi_fs.relative_path_to_absolute("file.txt".to_string()),
            "/home/user/file.txt"
        );
        assert_eq!(
            wasi_fs.relative_path_to_absolute("dir/file.txt".to_string()),
            "/home/user/dir/file.txt"
        );

        // Test relative paths with . and .. components
        wasi_fs.set_current_dir("/a/b/c");
        assert_eq!(
            wasi_fs.relative_path_to_absolute("./file.txt".to_string()),
            "/a/b/c/./file.txt"
        );
        assert_eq!(
            wasi_fs.relative_path_to_absolute("../file.txt".to_string()),
            "/a/b/c/../file.txt"
        );
        assert_eq!(
            wasi_fs.relative_path_to_absolute("../../file.txt".to_string()),
            "/a/b/c/../../file.txt"
        );

        // Test edge cases
        assert_eq!(
            wasi_fs.relative_path_to_absolute(".".to_string()),
            "/a/b/c/."
        );
        assert_eq!(
            wasi_fs.relative_path_to_absolute("..".to_string()),
            "/a/b/c/.."
        );
        assert_eq!(wasi_fs.relative_path_to_absolute("".to_string()), "/a/b/c/");

        // Test current directory with trailing slash
        wasi_fs.set_current_dir("/home/user/");
        assert_eq!(
            wasi_fs.relative_path_to_absolute("file.txt".to_string()),
            "/home/user/file.txt"
        );

        // Test current directory without trailing slash
        wasi_fs.set_current_dir("/home/user");
        assert_eq!(
            wasi_fs.relative_path_to_absolute("file.txt".to_string()),
            "/home/user/file.txt"
        );
    }

    #[cfg(feature = "host-fs")]
    #[tokio::test]
    async fn mapped_preopen_inode_paths_should_stay_in_guest_space() {
        let root_dir = tempdir().unwrap();
        let hamlet_dir = root_dir.path().join("hamlet");
        std::fs::create_dir_all(&hamlet_dir).unwrap();

        let host_fs = virtual_fs::host_fs::FileSystem::new(
            tokio::runtime::Handle::current(),
            root_dir.path(),
        )
        .unwrap();

        let init = WasiEnvBuilder::new("test_prog")
            .engine(Engine::default())
            .fs(Arc::new(host_fs) as Arc<dyn FileSystem + Send + Sync>)
            .map_dir("hamlet", "/hamlet")
            .unwrap()
            .build_init()
            .unwrap();

        let preopen_inode = {
            let guard = init.state.fs.root_inode.read();
            let Kind::Root { entries } = guard.deref() else {
                panic!("expected root inode");
            };
            entries.get("hamlet").unwrap().clone()
        };
        let guard = preopen_inode.read();

        let Kind::Dir { path, .. } = guard.deref() else {
            panic!("expected preopen inode to be a directory");
        };

        assert_eq!(path, std::path::Path::new("/hamlet"));
    }

    #[cfg(all(unix, feature = "host-fs", feature = "sys"))]
    #[tokio::test]
    async fn backing_absolute_host_symlink_targets_stay_within_guest_mount() {
        let root_dir = tempfile::Builder::new()
            .prefix("wasix-backing-symlink")
            .tempdir_in("/tmp")
            .unwrap();
        let dir1 = root_dir.path().join("dir1");
        let dir2 = root_dir.path().join("dir2");
        std::fs::create_dir_all(&dir1).unwrap();
        std::fs::write(dir1.join("file1"), b"hello").unwrap();
        std::os::unix::fs::symlink(&dir1, &dir2).unwrap();

        let host_fs = virtual_fs::host_fs::FileSystem::new(
            tokio::runtime::Handle::current(),
            root_dir.path(),
        )
        .unwrap();
        let mount_fs = virtual_fs::MountFileSystem::new();
        mount_fs
            .mount(
                Path::new("/"),
                Arc::new(RootFileSystemBuilder::default().build_tmp()),
            )
            .unwrap();
        mount_fs
            .mount(
                Path::new("/host"),
                Arc::new(host_fs) as Arc<dyn FileSystem + Send + Sync>,
            )
            .unwrap();

        let inodes = WasiInodes::new();
        let fs_backing = WasiFsRoot::from_mount_fs(mount_fs);
        let wasi_fs =
            WasiFs::new_with_preopen(&inodes, &[], &["/".to_string()], fs_backing).unwrap();

        let literal_link = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/host/dir2", false)
            .unwrap();
        assert!(matches!(
            literal_link.read().deref(),
            Kind::Symlink {
                symlink_kind: SymlinkKind::Backing,
                relative_path,
                ..
            } if relative_path == Path::new("dir1")
        ));

        let followed_dir = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/host/dir2", true)
            .unwrap();
        let followed_dir_path = {
            let guard = followed_dir.read();
            let Kind::Dir { path, .. } = guard.deref() else {
                panic!("expected followed backing symlink to resolve to a directory");
            };
            assert_eq!(path, Path::new("/host/dir1"));
            path.clone()
        };
        let mut entries = wasi_fs.root_fs.read_dir(&followed_dir_path).unwrap();
        assert!(entries.any(|entry| entry.unwrap().path() == Path::new("/host/dir1/file1")));

        let child = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/host/dir2/file1", true)
            .unwrap();
        assert!(matches!(
            child.read().deref(),
            Kind::File { path, .. } if path == Path::new("/host/dir1/file1")
        ));
    }

    #[tokio::test]
    async fn dot_mapped_preopen_uses_guest_current_dir() {
        let init = WasiEnvBuilder::new("test_prog")
            .engine(Engine::default())
            .current_dir("/work")
            .map_dir(".", "/work")
            .unwrap()
            .build_init()
            .unwrap();

        let preopen_inode = {
            let guard = init.state.fs.root_inode.read();
            let Kind::Root { entries } = guard.deref() else {
                panic!("expected root inode");
            };
            entries.get(".").unwrap().clone()
        };
        let guard = preopen_inode.read();

        let Kind::Dir { path, .. } = guard.deref() else {
            panic!("expected preopen inode to be a directory");
        };

        assert_eq!(path, std::path::Path::new("/work"));
    }

    #[tokio::test]
    async fn symlinked_directory_components_resolve_to_target_entries() {
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let wasi_fs =
            WasiFs::new_with_preopen(&inodes, &[], &["/".to_string()], fs_backing).unwrap();
        let root = &wasi_fs.root_fs;

        root.create_dir(Path::new("/orig")).unwrap();
        root.new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/orig/child.txt"))
            .unwrap();
        root.create_symlink(Path::new("/orig"), Path::new("/linked"))
            .unwrap();

        let literal_link = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/linked", false)
            .unwrap();
        assert!(matches!(
            literal_link.read().deref(),
            Kind::Symlink {
                relative_path,
                ..
            } if relative_path == Path::new("/orig")
        ));

        let followed_dir = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/linked", true)
            .unwrap();
        assert!(matches!(
            followed_dir.read().deref(),
            Kind::Dir { path, .. } if path == Path::new("/orig")
        ));

        let child = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/linked/child.txt", true)
            .unwrap();
        assert!(matches!(
            child.read().deref(),
            Kind::File { path, .. } if path == Path::new("/orig/child.txt")
        ));

        let child_without_final_follow = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/linked/child.txt", false)
            .unwrap();
        assert!(matches!(
            child_without_final_follow.read().deref(),
            Kind::File { path, .. } if path == Path::new("/orig/child.txt")
        ));
    }

    #[tokio::test]
    async fn webc_backing_symlink_resolves_to_target_entry() {
        let inodes = WasiInodes::new();
        let fs_backing = WasiFsRoot::from_filesystem(Arc::new(webc_symlink_fs()));
        let wasi_fs =
            WasiFs::new_with_preopen(&inodes, &[], &["/".to_string()], fs_backing).unwrap();

        let literal_link = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/link", false)
            .unwrap();
        assert!(matches!(
            literal_link.read().deref(),
            Kind::Symlink {
                relative_path,
                ..
            } if relative_path == Path::new("target.txt")
        ));

        let followed_file = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/link", true)
            .unwrap();
        assert!(matches!(
            followed_file.read().deref(),
            Kind::File { path, .. } if path == Path::new("/target.txt")
        ));
    }

    /// wasmerio/wasmer#7226: a path that ends on the virtual root lists the
    /// mounted `/`, not the inner root container. The container would show the
    /// bogus names `/.` and `//`; `/`, `/.`, `/..`, `/./..`, a subfolder's `..`,
    /// and relative `..`/`.` must all name the one mounted root, with and without
    /// a mapped folder. Example: `wasmer run dir.wasm /..` lists what `/` lists.
    #[tokio::test]
    async fn parent_of_root_lists_the_mounted_root() {
        fn fs_with(mapped: &[PreopenedDir]) -> (WasiInodes, WasiFs) {
            let inodes = WasiInodes::new();
            let fs_backing = WasiFsRoot::from_filesystem(Arc::new(
                RootFileSystemBuilder::default().build_tmp(),
            ));
            let wasi_fs =
                WasiFs::new_with_preopen(&inodes, mapped, &["/".to_string()], fs_backing).unwrap();
            // a real subfolder, so that "/sub/.." names a folder on the way up
            wasi_fs.root_fs.create_dir(Path::new("/sub")).unwrap();
            (inodes, wasi_fs)
        }
        fn lists_root(inodes: &WasiInodes, wasi_fs: &WasiFs, paths: &[&str]) {
            let root = wasi_fs
                .get_inode_at_path(inodes, crate::VIRTUAL_ROOT_FD, "/", true)
                .unwrap();
            for path in paths {
                let got = wasi_fs
                    .get_inode_at_path(inodes, crate::VIRTUAL_ROOT_FD, path, true)
                    .unwrap_or_else(|e| panic!("{path}: {e:?}"));
                assert_eq!(
                    got.ino(),
                    root.ino(),
                    "{path} should list the one mounted root, not the inner container"
                );
            }
        }

        // without a mapped folder
        let (inodes, wasi_fs) = fs_with(&[]);
        lists_root(&inodes, &wasi_fs, &["/.", "/..", "/./..", "/sub/..", "..", "."]);

        // with a mapped folder /data: "/data/.." must also land on the mounted root
        let mapped = PreopenedDir {
            path: PathBuf::from("/"),
            alias: Some("data".to_string()),
            read: true,
            ..Default::default()
        };
        let (inodes, wasi_fs) = fs_with(std::slice::from_ref(&mapped));
        lists_root(
            &inodes,
            &wasi_fs,
            &["/.", "/..", "/./..", "/sub/..", "/data/..", "..", "."],
        );
    }

    #[tokio::test]
    async fn path_resolution_preserves_posix_directory_component_rules() {
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let wasi_fs =
            WasiFs::new_with_preopen(&inodes, &[], &["/".to_string()], fs_backing).unwrap();
        let root = &wasi_fs.root_fs;

        root.create_dir(Path::new("/dir")).unwrap();
        root.new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/file"))
            .unwrap();
        root.create_symlink(Path::new("/dir"), Path::new("/dir-link"))
            .unwrap();
        root.create_symlink(Path::new("/file"), Path::new("/file-link"))
            .unwrap();

        let empty_path = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "", true)
            .unwrap_err();
        assert_eq!(empty_path, Errno::Noent);

        let (single_component_parent, _, single_component_name) = wasi_fs
            .get_owned_parent_inode_at_path(
                &inodes,
                crate::VIRTUAL_ROOT_FD,
                Path::new("new-file"),
                true,
            )
            .unwrap();
        assert_eq!(single_component_name, "new-file");
        assert!(matches!(
            single_component_parent.read().deref(),
            Kind::Root { .. }
        ));

        let root_inode = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/", true)
            .unwrap();
        for path in ["/.", "/..", "/./..", "/dir/..", "..", "."] {
            let resolved = wasi_fs
                .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, path, true)
                .unwrap();
            assert_eq!(
                resolved.ino(),
                root_inode.ino(),
                "{path} should resolve to /"
            );
        }

        let escaped_symlink_target = wasi_fs
            .resolve_symlink_target_path(
                SymlinkKind::Virtual,
                Path::new("fs_sandbox_symlink.dir/link"),
                Path::new("../../README.md"),
            )
            .unwrap_err();
        assert_eq!(escaped_symlink_target, Errno::Perm);

        let (_, contained_symlink_target) = wasi_fs
            .resolve_symlink_target_path(
                SymlinkKind::Virtual,
                Path::new("fs_sandbox_symlink.dir/link"),
                Path::new("../README.md"),
            )
            .unwrap();
        assert_eq!(contained_symlink_target, Path::new("README.md"));

        let (_, sibling_preopen_symlink_target) = wasi_fs
            .resolve_symlink_target_path(
                SymlinkKind::Virtual,
                Path::new("temp/act3"),
                Path::new("../hamlet/act3"),
            )
            .unwrap();
        assert_eq!(sibling_preopen_symlink_target, Path::new("hamlet/act3"));

        let escaped_sibling_preopen_symlink_target = wasi_fs
            .resolve_symlink_target_path(
                SymlinkKind::Virtual,
                Path::new("temp/act3"),
                Path::new("../../outside"),
            )
            .unwrap_err();
        assert_eq!(escaped_sibling_preopen_symlink_target, Errno::Perm);

        root.create_dir(Path::new("/outerdir")).unwrap();
        root.create_dir(Path::new("/outerdir/dest")).unwrap();
        root.new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/outerdir/evil"))
            .unwrap();
        let dest_dir = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/outerdir/dest", true)
            .unwrap();
        let current_link = wasi_fs.create_inode_with_default_stat(
            &inodes,
            Kind::Symlink {
                symlink_kind: SymlinkKind::Virtual,
                path_to_symlink: PathBuf::from("outerdir/dest/current"),
                relative_path: PathBuf::from("."),
            },
            false,
            Cow::Borrowed("current"),
        );
        let parent_link = wasi_fs.create_inode_with_default_stat(
            &inodes,
            Kind::Symlink {
                symlink_kind: SymlinkKind::Virtual,
                path_to_symlink: PathBuf::from("outerdir/dest/parent"),
                relative_path: PathBuf::from("current/.."),
            },
            false,
            Cow::Borrowed("parent"),
        );
        {
            let mut guard = dest_dir.write();
            let Kind::Dir { entries, .. } = guard.deref_mut() else {
                panic!("expected destination to be a directory");
            };
            entries.insert("current".to_string(), current_link);
            entries.insert("parent".to_string(), parent_link);
        }

        let parent_symlink_target = wasi_fs
            .get_inode_at_path(
                &inodes,
                crate::VIRTUAL_ROOT_FD,
                "/outerdir/dest/parent/evil",
                true,
            )
            .unwrap();
        assert!(matches!(
            parent_symlink_target.read().deref(),
            Kind::File { path, .. } if path == Path::new("/outerdir/evil")
        ));

        let file_dot = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/file/.", true)
            .unwrap_err();
        assert_eq!(file_dot, Errno::Notdir);

        let file_slash = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/file/", true)
            .unwrap_err();
        assert_eq!(file_slash, Errno::Notdir);

        let symlinked_dir_slash = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/dir-link/", false)
            .unwrap();
        assert!(matches!(
            symlinked_dir_slash.read().deref(),
            Kind::Dir { path, .. } if path == Path::new("/dir")
        ));

        let symlinked_file_slash = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/file-link/", false)
            .unwrap_err();
        assert_eq!(symlinked_file_slash, Errno::Notdir);

        root.create_symlink(Path::new("/loop"), Path::new("/loop"))
            .unwrap();
        let symlink_loop = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/loop", true)
            .unwrap_err();
        assert_eq!(symlink_loop, Errno::Loop);
    }

    #[tokio::test]
    async fn writable_root_is_preserved_through_root_overlays() {
        let base_root = Arc::new(RootFileSystemBuilder::default().build_tmp());
        let root = WasiFsRoot::from_filesystem(base_root);
        assert!(root.writable_root().is_some());

        let lower = Arc::new(TmpFileSystem::new()) as Arc<dyn FileSystem + Send + Sync>;
        root.stack_root_filesystem(lower).unwrap();

        assert!(root.writable_root().is_some());
    }

    #[tokio::test]
    async fn conditional_union_merges_root_and_non_root_package_mounts_once() {
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let wasi_fs = WasiFs::new_init(fs_backing, &inodes, FS_ROOT_INO).unwrap();

        let root_layer = TmpFileSystem::new();
        root_layer
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/root.txt"))
            .unwrap();

        let public_mount = TmpFileSystem::new();
        public_mount
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/index.html"))
            .unwrap();

        let pkg = BinaryPackage {
            id: PackageId::new_named("ns/pkg", "0.1.0".parse().unwrap()),
            package_ids: vec![],
            webc_version: webc::Version::V3,
            when_cached: None,
            entrypoint_cmd: None,
            hash: OnceCell::new(),
            package_mounts: Some(Arc::new(BinaryPackageMounts {
                root_layer: Some(Arc::new(root_layer)),
                mounts: vec![BinaryPackageMount {
                    guest_path: PathBuf::from("/public"),
                    fs: Arc::new(public_mount),
                    source_path: PathBuf::from("/"),
                }],
            })),
            commands: vec![],
            uses: vec![],
            additional_host_mapped_directories: vec![],
        };

        wasi_fs.conditional_union(&pkg).await.unwrap();
        assert!(
            wasi_fs
                .root_fs
                .metadata(Path::new("/root.txt"))
                .unwrap()
                .is_file()
        );
        assert!(
            wasi_fs
                .root_fs
                .metadata(Path::new("/public/index.html"))
                .unwrap()
                .is_file()
        );

        wasi_fs.conditional_union(&pkg).await.unwrap();
        assert!(
            wasi_fs
                .root_fs
                .metadata(Path::new("/root.txt"))
                .unwrap()
                .is_file()
        );
        assert!(
            wasi_fs
                .root_fs
                .metadata(Path::new("/public/index.html"))
                .unwrap()
                .is_file()
        );
    }

    /// A package whose only mount is a `/bin` folder that holds the one file `name`.
    fn package_with_bin(id: &str, name: &str) -> BinaryPackage {
        let bin = TmpFileSystem::new();
        bin.new_open_options()
            .create(true)
            .write(true)
            .open(Path::new(&format!("/{name}")))
            .unwrap();
        BinaryPackage {
            id: PackageId::new_named(id, "0.1.0".parse().unwrap()),
            package_ids: vec![],
            webc_version: webc::Version::V3,
            when_cached: None,
            entrypoint_cmd: None,
            hash: OnceCell::new(),
            package_mounts: Some(Arc::new(BinaryPackageMounts {
                root_layer: None,
                mounts: vec![BinaryPackageMount {
                    guest_path: PathBuf::from("/bin"),
                    fs: Arc::new(bin),
                    source_path: PathBuf::from("/"),
                }],
            })),
            commands: vec![],
            uses: vec![],
            additional_host_mapped_directories: vec![],
        }
    }

    #[tokio::test]
    async fn packages_that_mount_bin_stack_and_the_files_of_the_root_and_of_both_stay_visible() {
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let wasi_fs = WasiFs::new_init(fs_backing, &inodes, FS_ROOT_INO).unwrap();
        // the file that the first package (bash) puts into the root layer
        let _ = wasi_fs.root_fs.create_dir(Path::new("/bin"));
        wasi_fs
            .root_fs
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/bin/sh"))
            .unwrap();

        wasi_fs
            .conditional_union(&package_with_bin("ns/gawk", "gawk"))
            .await
            .unwrap();
        wasi_fs
            .conditional_union(&package_with_bin("ns/m4", "m4"))
            .await
            .unwrap();

        for name in ["sh", "gawk", "m4"] {
            let found = wasi_fs.root_fs.metadata(&Path::new("/bin").join(name));
            assert!(found.is_ok_and(|m| m.is_file()), "/bin/{name} is missing");
        }
        let names: Vec<String> = wasi_fs
            .root_fs
            .read_dir(Path::new("/bin"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        for name in ["sh", "gawk", "m4"] {
            assert!(names.iter().any(|n| n == name), "{names:?}");
        }
    }

    #[tokio::test]
    async fn ephemeral_symlink_resolves_without_caching_a_directory_entry() {
        // An ephemeral symlink must resolve to a `Kind::Symlink` that is NOT cached in
        // the parent's `entries`, so unlink takes the uncached branch.
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let wasi_fs =
            WasiFs::new_with_preopen(&inodes, &[], &["/".to_string()], fs_backing).unwrap();

        wasi_fs.register_ephemeral_symlink(
            PathBuf::from("/link"),
            PathBuf::from("link"),
            PathBuf::from("target.txt"),
        );

        let link = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/link", false)
            .unwrap();
        let stat = *link.stat.read().unwrap();
        assert_eq!(stat.st_filetype, Filetype::SymbolicLink);
        assert_ne!(stat.st_ino, 0);
        assert_eq!(stat.st_nlink, 1);
        assert_eq!(stat.st_size, 10);

        let resolved_again = wasi_fs
            .get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/link", false)
            .unwrap();
        assert_eq!(resolved_again.ino(), link.ino());
        assert!(matches!(
            link.read().deref(),
            Kind::Symlink {
                symlink_kind: SymlinkKind::Virtual,
                relative_path,
                ..
            } if relative_path == Path::new("target.txt")
        ));

        // Parent must not have cached the symlink.
        let (parent_inode, _, child_name) = wasi_fs
            .get_owned_parent_inode_at_path(
                &inodes,
                crate::VIRTUAL_ROOT_FD,
                Path::new("/link"),
                false,
            )
            .unwrap();
        assert_eq!(child_name, "link");
        match parent_inode.read().deref() {
            Kind::Dir { entries, .. } | Kind::Root { entries } => {
                assert!(!entries.contains_key("link"));
            }
            _ => panic!("expected the parent of /link to be a directory"),
        }
    }

    #[tokio::test]
    async fn proc_self_exe_links_to_each_process_program() {
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let wasi_fs =
            WasiFs::new_with_preopen(&inodes, &[], &["/".to_string()], fs_backing).unwrap();
        let exe_link = |fs: &WasiFs, follow: bool| {
            fs.get_inode_at_path(&inodes, crate::VIRTUAL_ROOT_FD, "/proc/self/exe", follow)
        };
        let target_of = |inode: &InodeGuard| match inode.read().deref() {
            Kind::Symlink { relative_path, .. } => Some(relative_path.clone()),
            _ => None,
        };

        // Without a program path the link does not resolve, as for a process
        // that runs no program file.
        assert!(matches!(exe_link(&wasi_fs, false), Err(Errno::Noent)));

        wasi_fs
            .root_fs
            .new_open_options()
            .write(true)
            .create_new(true)
            .open(Path::new("/bin/sh"))
            .unwrap();
        wasi_fs.set_exe_path("/bin/sh");
        let link = exe_link(&wasi_fs, false).unwrap();
        assert_eq!(target_of(&link), Some(PathBuf::from("/bin/sh")));
        let stat = *link.stat.read().unwrap();
        assert_eq!(stat.st_filetype, Filetype::SymbolicLink);
        assert_eq!(stat.st_size, "/bin/sh".len() as u64);
        // Following it reaches the program file.
        let program = exe_link(&wasi_fs, true).unwrap();
        assert_eq!(
            program.stat.read().unwrap().st_filetype,
            Filetype::RegularFile
        );

        // A path with `.` and `..` in it is stored without them.
        wasi_fs.set_exe_path("/bin/./x/../sh");
        assert_eq!(wasi_fs.exe_path().as_deref(), Some("/bin/sh"));

        // A fork keeps the path, and the program it loads next is its own.
        let child = wasi_fs.fork();
        assert_eq!(child.exe_path().as_deref(), Some("/bin/sh"));
        child.set_exe_path("/usr/bin/python3");
        assert_eq!(
            target_of(&exe_link(&child, false).unwrap()),
            Some(PathBuf::from("/usr/bin/python3"))
        );
        assert_eq!(
            target_of(&exe_link(&wasi_fs, false).unwrap()),
            Some(PathBuf::from("/bin/sh"))
        );

        // /proc/self lists it.
        let names: Vec<_> = wasi_fs
            .root_fs
            .read_dir(Path::new("/proc/self"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path)
            .collect();
        assert!(
            names.contains(&PathBuf::from("/proc/self/exe")),
            "{names:?}"
        );
        // fd_readdir takes the names alone.
        for (folder, name) in [("/", "proc"), ("/proc", "mounts"), ("/proc/self", "exe")] {
            let listed = wasi_fs.root_fs.list_dir(Path::new(folder)).unwrap();
            assert!(
                listed.iter().any(|e| e.name == name),
                "{folder}: {listed:?}"
            );
        }
    }

    #[tokio::test]
    async fn remove_symlink_file_drops_ephemeral_link_without_backing_file() {
        // Ephemeral link, no host file: removal succeeds, unregisters, target untouched.
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let wasi_fs =
            WasiFs::new_with_preopen(&inodes, &[], &["/".to_string()], fs_backing).unwrap();

        wasi_fs
            .root_fs
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/target.txt"))
            .unwrap();
        wasi_fs.register_ephemeral_symlink(
            PathBuf::from("/link"),
            PathBuf::from("link"),
            PathBuf::from("target.txt"),
        );
        assert!(wasi_fs.ephemeral_symlink_at(Path::new("/link")).is_some());

        assert_eq!(
            wasi_fs.remove_symlink_file(Path::new("/link")),
            Errno::Success
        );
        assert!(wasi_fs.ephemeral_symlink_at(Path::new("/link")).is_none());
        assert!(
            wasi_fs
                .root_fs
                .metadata(Path::new("/target.txt"))
                .unwrap()
                .is_file()
        );
    }

    #[tokio::test]
    async fn remove_symlink_file_reports_noent_when_nothing_to_remove() {
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let wasi_fs =
            WasiFs::new_with_preopen(&inodes, &[], &["/".to_string()], fs_backing).unwrap();

        assert_eq!(
            wasi_fs.remove_symlink_file(Path::new("/missing")),
            Errno::Noent
        );
    }

    fn listing_fs() -> (WasiInodes, WasiFs) {
        let inodes = WasiInodes::new();
        let fs_backing =
            WasiFsRoot::from_filesystem(Arc::new(RootFileSystemBuilder::default().build_tmp()));
        let fs = WasiFs::new_with_preopen(&inodes, &[], &["/".to_string()], fs_backing).unwrap();
        (inodes, fs)
    }

    fn listing_dir(inodes: &WasiInodes, fs: &WasiFs) -> InodeGuard {
        fs.create_inode_with_default_stat(
            inodes,
            Kind::Dir {
                parent: fs.root_inode.downgrade(),
                path: PathBuf::from("/"),
                entries: HashMap::new(),
            },
            false,
            "listed".into(),
        )
    }

    /// Opens `inode` as a new descriptor, at the number `at` if there is one.
    fn open_listing_dir(
        fs: &WasiFs,
        inode: &InodeGuard,
        at: Option<WasiFd>,
        fd_flags: Fdflagsext,
    ) -> WasiFd {
        let rights = Rights::FD_READDIR | Rights::FD_READ;
        match at {
            Some(fd) => {
                fs.with_fd(
                    rights,
                    Rights::empty(),
                    Fdflags::empty(),
                    fd_flags,
                    Fd::READ,
                    inode.clone(),
                    fd,
                )
                .unwrap();
                fd
            }
            None => fs
                .create_fd(
                    rights,
                    Rights::empty(),
                    Fdflags::empty(),
                    fd_flags,
                    Fd::READ,
                    inode.clone(),
                )
                .unwrap(),
        }
    }

    /// The listing that `fd_readdir` finds for `fd` when a call continues at a cookie.
    fn listing_of(fs: &WasiFs, fd: WasiFd) -> Option<DirListing> {
        let held = fs.get_fd(fd).ok()?;
        held.inner.readdir.lock().unwrap().clone()
    }

    /// What `fd_readdir` does with the listing it made for `held`, the descriptor that it read.
    fn keep_listing(_fs: &WasiFs, _fd: WasiFd, held: &Fd, listing: DirListing) {
        *held.inner.readdir.lock().unwrap() = Some(listing);
    }

    fn some_listing(names: &[&str]) -> DirListing {
        Arc::new(
            names
                .iter()
                .map(|name| (name.to_string(), Filetype::RegularFile, 0))
                .collect(),
        )
    }

    #[tokio::test]
    async fn a_listing_made_after_the_close_is_not_served_to_the_next_descriptor() {
        let (inodes, fs) = listing_fs();
        let dir = listing_dir(&inodes, &fs);
        let fd = open_listing_dir(&fs, &dir, None, Fdflagsext::empty());
        let held = fs.get_fd(fd).unwrap();
        keep_listing(&fs, fd, &held, some_listing(&["a", "b"]));
        assert!(listing_of(&fs, fd).is_some());

        fs.close_fd(fd).unwrap();
        assert_eq!(fs.get_fd(fd).unwrap_err(), Errno::Badf);
        // A call of `fd_readdir` that was still running when the descriptor closed keeps its listing now.
        keep_listing(&fs, fd, &held, some_listing(&["a", "b"]));

        // The same number opens the same directory again. This is a new open file description that has read nothing.
        open_listing_dir(&fs, &dir, Some(fd), Fdflagsext::empty());
        assert!(listing_of(&fs, fd).is_none());
    }

    #[tokio::test]
    async fn a_forked_process_continues_the_read_of_its_parent() {
        let (inodes, fs) = listing_fs();
        let dir = listing_dir(&inodes, &fs);
        let fd = open_listing_dir(&fs, &dir, None, Fdflagsext::empty());
        let held = fs.get_fd(fd).unwrap();
        let listing = some_listing(&["a", "b", "c"]);
        keep_listing(&fs, fd, &held, listing.clone());

        let child = fs.fork();
        let seen = listing_of(&child, fd).expect("the child holds the listing of its parent");
        assert!(Arc::ptr_eq(&seen, &listing));
    }

    #[tokio::test]
    async fn closing_the_cloexec_descriptors_drops_their_listings() {
        let (inodes, fs) = listing_fs();
        let dir = listing_dir(&inodes, &fs);
        let fd = open_listing_dir(&fs, &dir, None, Fdflagsext::CLOEXEC);
        let held = fs.get_fd(fd).unwrap();
        keep_listing(&fs, fd, &held, some_listing(&["a"]));

        fs.close_cloexec_fds().await;
        assert_eq!(fs.get_fd(fd).unwrap_err(), Errno::Badf);

        open_listing_dir(&fs, &dir, Some(fd), Fdflagsext::empty());
        assert!(listing_of(&fs, fd).is_none());
    }

    #[tokio::test]
    async fn closing_all_descriptors_drops_their_listings() {
        let (inodes, fs) = listing_fs();
        let dir = listing_dir(&inodes, &fs);
        let fd = open_listing_dir(&fs, &dir, None, Fdflagsext::empty());
        let held = fs.get_fd(fd).unwrap();
        keep_listing(&fs, fd, &held, some_listing(&["a"]));

        fs.close_all().await;
        assert_eq!(fs.get_fd(fd).unwrap_err(), Errno::Badf);

        open_listing_dir(&fs, &dir, Some(fd), Fdflagsext::empty());
        assert!(listing_of(&fs, fd).is_none());
    }

    #[tokio::test]
    async fn dup2_over_a_descriptor_drops_its_listing() {
        let (inodes, fs) = listing_fs();
        let dir = listing_dir(&inodes, &fs);
        let source = open_listing_dir(&fs, &dir, None, Fdflagsext::empty());
        let target = open_listing_dir(&fs, &dir, None, Fdflagsext::empty());
        let held = fs.get_fd(target).unwrap();
        keep_listing(&fs, target, &held, some_listing(&["a", "b"]));

        // `target` is now another number for the open file description of `source`, which has read nothing.
        fs.dup2_at(source, target).unwrap();
        assert!(listing_of(&fs, target).is_none());
    }

    #[tokio::test]
    async fn a_duplicate_continues_the_read_of_its_original() {
        let (inodes, fs) = listing_fs();
        let dir = listing_dir(&inodes, &fs);
        let source = open_listing_dir(&fs, &dir, None, Fdflagsext::empty());
        let target = open_listing_dir(&fs, &dir, None, Fdflagsext::empty());
        let held = fs.get_fd(source).unwrap();
        let listing = some_listing(&["a", "b"]);
        keep_listing(&fs, source, &held, listing.clone());

        fs.dup2_at(source, target).unwrap();
        let seen = listing_of(&fs, target).expect("a duplicate shares the open file description");
        assert!(Arc::ptr_eq(&seen, &listing));
    }
}

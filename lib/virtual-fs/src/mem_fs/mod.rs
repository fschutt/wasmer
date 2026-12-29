mod file;
mod file_opener;
mod filesystem;
#[cfg(test)]
#[path = "hard_link_test.rs"]
mod hard_link_tests;
#[cfg(all(unix, feature = "host-fs"))]
mod host_bytes;
mod offloaded_file;
mod stdio;

use file::{File, FileHandle, ReadOnlyFile};
pub use filesystem::FileSystem;
pub use offloaded_file::OffloadBackingStore;
#[cfg(not(feature = "js"))]
use std::time::{SystemTime, UNIX_EPOCH};
pub use stdio::{Stderr, Stdin, Stdout};
#[cfg(feature = "js")]
pub use web_time::{SystemTime, UNIX_EPOCH};

use crate::Metadata;
use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use self::offloaded_file::OffloadedFile;

type Inode = usize;
const ROOT_INODE: Inode = 0;

/// What keeps a file: its names and the handles that are open to it. After
/// `ln a b; rm a` the file is still there as `b`. After `rm b` a program that has it
/// open can go on with it, and its place is free when the last handle is closed.
#[derive(Debug)]
struct FileLifecycle {
    open_handles: AtomicUsize,
    names: AtomicUsize,
}

impl Default for FileLifecycle {
    /// A new file has the one name that it was made with.
    fn default() -> Self {
        Self {
            open_handles: AtomicUsize::new(0),
            names: AtomicUsize::new(1),
        }
    }
}

impl FileLifecycle {
    fn opened(&self) {
        self.open_handles.fetch_add(1, Ordering::AcqRel);
    }

    // Last-close and unlink need one order across both atomics: either unlink
    // observes zero handles, or the last close observes that no name is left.
    fn closed(&self) -> usize {
        let previous = self
            .open_handles
            .try_update(Ordering::SeqCst, Ordering::Acquire, |count| {
                count.checked_sub(1)
            })
            .expect("FileLifecycle::closed called with zero open handles");
        previous - 1
    }

    fn open_handle_count(&self) -> usize {
        self.open_handles.load(Ordering::SeqCst)
    }

    fn name_added(&self) {
        self.names.fetch_add(1, Ordering::SeqCst);
    }

    fn name_removed(&self) {
        self.names
            .try_update(Ordering::SeqCst, Ordering::Acquire, |count| {
                count.checked_sub(1)
            })
            .expect("FileLifecycle::name_removed called for a file without a name");
    }

    fn name_count(&self) -> usize {
        self.names.load(Ordering::SeqCst)
    }

    /// Whether the file can go: it has no name and no open handle any more.
    fn is_over(&self) -> bool {
        self.name_count() == 0 && self.open_handle_count() == 0
    }
}

#[derive(Debug)]
struct FileNode {
    inode: Inode,
    file: File,
    metadata: Metadata,
    lifecycle: Arc<FileLifecycle>,
}

#[derive(Debug)]
struct ReadOnlyFileNode {
    inode: Inode,
    file: ReadOnlyFile,
    metadata: Metadata,
    lifecycle: Arc<FileLifecycle>,
}

#[derive(Debug)]
struct OffloadedFileNode {
    inode: Inode,
    file: OffloadedFile,
    metadata: Metadata,
    lifecycle: Arc<FileLifecycle>,
}

#[derive(Debug)]
struct ArcFileNode {
    inode: Inode,
    fs: Arc<dyn crate::FileSystem + Send + Sync>,
    path: PathBuf,
    metadata: Metadata,
    lifecycle: Arc<FileLifecycle>,
}

// FIXME: this is broken!!! A `VirtualFile` stores its own offset,
// so a file stored this way can only be read once!
#[derive(Debug)]
struct CustomFileNode {
    inode: Inode,
    file: Mutex<Box<dyn crate::VirtualFile + Send + Sync>>,
    metadata: Metadata,
    lifecycle: Arc<FileLifecycle>,
}

/// One name in a folder, and the node that it stands for. Several names can stand
/// for one file: after `ln a b` the folder has the children `a` and `b`, both with
/// the same inode.
#[derive(Debug)]
struct Child {
    name: OsString,
    inode: Inode,
}

/// Whether a folder has exactly these names, in this order, each for its inode.
#[cfg(test)]
fn holds(children: &[Child], expected: &[(&str, Inode)]) -> bool {
    children
        .iter()
        .map(|child| (child.name.to_str().unwrap(), child.inode))
        .eq(expected.iter().copied())
}

#[derive(Debug)]
struct DirectoryNode {
    inode: Inode,
    children: Vec<Child>,
    metadata: Metadata,
}

#[derive(Debug)]
struct ArcDirectoryNode {
    inode: Inode,
    fs: Arc<dyn crate::FileSystem + Send + Sync>,
    path: PathBuf,
    metadata: Metadata,
}

#[derive(Debug)]
struct SymlinkNode {
    inode: Inode,
    target: PathBuf,
    metadata: Metadata,
    lifecycle: Arc<FileLifecycle>,
}

#[derive(Debug)]
enum Node {
    File(FileNode),
    OffloadedFile(OffloadedFileNode),
    ReadOnlyFile(ReadOnlyFileNode),
    ArcFile(ArcFileNode),
    CustomFile(CustomFileNode),
    Symlink(SymlinkNode),
    Directory(DirectoryNode),
    ArcDirectory(ArcDirectoryNode),
}

impl Node {
    fn inode(&self) -> Inode {
        *match self {
            Self::File(FileNode { inode, .. }) => inode,
            Self::OffloadedFile(OffloadedFileNode { inode, .. }) => inode,
            Self::ReadOnlyFile(ReadOnlyFileNode { inode, .. }) => inode,
            Self::ArcFile(ArcFileNode { inode, .. }) => inode,
            Self::CustomFile(CustomFileNode { inode, .. }) => inode,
            Self::Symlink(SymlinkNode { inode, .. }) => inode,
            Self::Directory(DirectoryNode { inode, .. }) => inode,
            Self::ArcDirectory(ArcDirectoryNode { inode, .. }) => inode,
        }
    }

    fn metadata(&self) -> &Metadata {
        match self {
            Self::File(FileNode { metadata, .. }) => metadata,
            Self::OffloadedFile(OffloadedFileNode { metadata, .. }) => metadata,
            Self::ReadOnlyFile(ReadOnlyFileNode { metadata, .. }) => metadata,
            Self::ArcFile(ArcFileNode { metadata, .. }) => metadata,
            Self::CustomFile(CustomFileNode { metadata, .. }) => metadata,
            Self::Symlink(SymlinkNode { metadata, .. }) => metadata,
            Self::Directory(DirectoryNode { metadata, .. }) => metadata,
            Self::ArcDirectory(ArcDirectoryNode { metadata, .. }) => metadata,
        }
    }

    fn file_lifecycle(&self) -> Option<&Arc<FileLifecycle>> {
        match self {
            Self::File(FileNode { lifecycle, .. })
            | Self::OffloadedFile(OffloadedFileNode { lifecycle, .. })
            | Self::ReadOnlyFile(ReadOnlyFileNode { lifecycle, .. })
            | Self::ArcFile(ArcFileNode { lifecycle, .. })
            | Self::CustomFile(CustomFileNode { lifecycle, .. })
            | Self::Symlink(SymlinkNode { lifecycle, .. }) => Some(lifecycle),
            Self::Directory(_) | Self::ArcDirectory(_) => None,
        }
    }

    fn metadata_mut(&mut self) -> &mut Metadata {
        match self {
            Self::File(FileNode { metadata, .. }) => metadata,
            Self::OffloadedFile(OffloadedFileNode { metadata, .. }) => metadata,
            Self::ReadOnlyFile(ReadOnlyFileNode { metadata, .. }) => metadata,
            Self::ArcFile(ArcFileNode { metadata, .. }) => metadata,
            Self::CustomFile(CustomFileNode { metadata, .. }) => metadata,
            Self::Symlink(SymlinkNode { metadata, .. }) => metadata,
            Self::Directory(DirectoryNode { metadata, .. }) => metadata,
            Self::ArcDirectory(ArcDirectoryNode { metadata, .. }) => metadata,
        }
    }
}

fn time() -> u64 {
    // SAFETY: It's very unlikely that the system returns a time that
    // is before `UNIX_EPOCH` :-).
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

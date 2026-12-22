//! The engine's `/proc` view: `/proc/mounts` and `/proc/self/mounts`, rendered
//! on each open from the live mount table, in Linux's format, so `getmntent`
//! and `fopen("/proc/mounts")` see the guest's mounts; and `/proc/self/exe`, a
//! symlink to the running program. The view is shared by every process of
//! the file system, so it holds no program: each process's
//! [`WasiFs`](super::WasiFs) resolves `/proc/self/exe` to its own.
//!
//! The view only exists when the guest's root has no `/proc` of its own.

use std::path::{Path, PathBuf};

use virtual_fs::{
    DirEntry, FileType, FsStats, Metadata, MountFileSystem,
    fs_stats::{flags, fs_type},
};

/// A node of the `/proc` view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcNode {
    /// `/proc` and `/proc/self`.
    Dir,
    /// `/proc/mounts` and `/proc/self/mounts`.
    Mounts,
    /// `/proc/self/exe`. Here it is a symlink without a target, as for a
    /// process that runs no program file.
    SelfExe,
}

pub(crate) const PROC_DIR: &str = "/proc";

/// The `/proc` node at `path` (already normalised to an absolute path), if any.
pub(crate) fn proc_node(path: &Path) -> Option<ProcNode> {
    match path.to_str()? {
        "/proc" | "/proc/self" => Some(ProcNode::Dir),
        "/proc/mounts" | "/proc/self/mounts" => Some(ProcNode::Mounts),
        "/proc/self/exe" => Some(ProcNode::SelfExe),
        _ => None,
    }
}

/// Whether `path` is `/proc` or below it.
pub(crate) fn under_proc(path: &Path) -> bool {
    path.starts_with(PROC_DIR)
}

/// The entries of a `/proc` directory.
pub(crate) fn proc_dir_entries(path: &Path, root: &MountFileSystem) -> Vec<DirEntry> {
    let names: &[(&str, ProcNode)] = match path.to_str() {
        Some("/proc") => &[("mounts", ProcNode::Mounts), ("self", ProcNode::Dir)],
        Some("/proc/self") => &[("exe", ProcNode::SelfExe), ("mounts", ProcNode::Mounts)],
        _ => &[],
    };
    names
        .iter()
        .map(|(name, node)| DirEntry {
            path: path.join(name),
            metadata: Ok(proc_metadata(*node, root)),
        })
        .collect()
}

/// The metadata of a `/proc` node: read-only directories, files and symlinks.
pub(crate) fn proc_metadata(node: ProcNode, root: &MountFileSystem) -> Metadata {
    match node {
        ProcNode::Dir => Metadata {
            ft: FileType::new_dir(),
            ..Default::default()
        },
        ProcNode::Mounts => Metadata {
            ft: FileType::new_file(),
            len: render_mounts(root).len() as u64,
            ..Default::default()
        },
        ProcNode::SelfExe => Metadata {
            ft: FileType {
                symlink: true,
                ..Default::default()
            },
            ..Default::default()
        },
    }
}

/// `statfs` of the `/proc` view.
pub(crate) fn proc_statfs() -> FsStats {
    FsStats::memory(fs_type::PROC, 0, 0, fs_type::PROC).read_only()
}

/// The entry for the `/proc` directory in a listing of `/`.
pub(crate) fn proc_root_entry(root: &MountFileSystem) -> DirEntry {
    DirEntry {
        path: PathBuf::from(PROC_DIR),
        metadata: Ok(proc_metadata(ProcNode::Dir, root)),
    }
}

/// The mount table in `/proc/mounts` format:
/// `<source> <mount point> <type> <options> 0 0`, one line per mount, parents
/// before children. Mount points are guest paths.
pub(crate) fn render_mounts(root: &MountFileSystem) -> String {
    let mut entries = root.mount_entries();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let mut out = String::new();
    for entry in entries {
        let stats = entry.fs.statfs(&entry.source_path).ok();
        let fs_type = stats.map(|s| s.fs_type).unwrap_or(fs_type::UNKNOWN);
        let read_only = stats.map(|s| s.flags & flags::RDONLY != 0).unwrap_or(false);
        let mount_point = entry.path.to_string_lossy();
        let source = if mount_point == "/" {
            "rootfs".to_string()
        } else {
            fs_type::name(fs_type).to_string()
        };
        out.push_str(&format!(
            "{} {} {} {} 0 0\n",
            escape(&source),
            escape(&mount_point),
            fs_type::name(fs_type),
            if read_only { "ro" } else { "rw" },
        ));
    }
    out.push_str("proc /proc proc ro 0 0\n");
    out
}

/// Linux's escaping of `/proc/mounts` fields: space, tab, newline and backslash
/// as octal.
fn escape(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    for c in field.chars() {
        match c {
            ' ' => out.push_str("\\040"),
            '\t' => out.push_str("\\011"),
            '\n' => out.push_str("\\012"),
            '\\' => out.push_str("\\134"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use virtual_fs::{FileSystem, TmpFileSystem};

    fn root_with_tmp() -> MountFileSystem {
        let root = MountFileSystem::new();
        root.mount(
            Path::new("/"),
            Arc::new(TmpFileSystem::new()) as Arc<dyn FileSystem + Send + Sync>,
        )
        .unwrap();
        root.mount(
            Path::new("/my dir"),
            Arc::new(TmpFileSystem::new()) as Arc<dyn FileSystem + Send + Sync>,
        )
        .unwrap();
        root
    }

    #[test]
    fn the_mount_table_lists_every_mount_in_linux_format() {
        let text = render_mounts(&root_with_tmp());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "rootfs / tmpfs rw 0 0");
        assert_eq!(lines[1], "tmpfs /my\\040dir tmpfs rw 0 0");
        assert_eq!(lines[2], "proc /proc proc ro 0 0");
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn proc_nodes_are_the_mount_files_and_their_dirs() {
        assert_eq!(proc_node(Path::new("/proc")), Some(ProcNode::Dir));
        assert_eq!(proc_node(Path::new("/proc/self")), Some(ProcNode::Dir));
        assert_eq!(proc_node(Path::new("/proc/mounts")), Some(ProcNode::Mounts));
        assert_eq!(
            proc_node(Path::new("/proc/self/mounts")),
            Some(ProcNode::Mounts)
        );
        assert_eq!(
            proc_node(Path::new("/proc/self/exe")),
            Some(ProcNode::SelfExe)
        );
        assert_eq!(proc_node(Path::new("/proc/exe")), None);
        assert_eq!(proc_node(Path::new("/proc/cpuinfo")), None);
        assert_eq!(proc_node(Path::new("/procx")), None);
        assert!(under_proc(Path::new("/proc/cpuinfo")));
        assert!(!under_proc(Path::new("/procx")));
    }

    #[test]
    fn the_mounts_file_size_matches_its_text() {
        let root = root_with_tmp();
        let md = proc_metadata(ProcNode::Mounts, &root);
        assert!(md.is_file());
        assert_eq!(md.len, render_mounts(&root).len() as u64);
    }
}

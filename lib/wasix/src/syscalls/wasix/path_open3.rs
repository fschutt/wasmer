use super::*;
use crate::syscalls::*;

/// ### `path_open3()`
/// `path_open2` with the permission bits of a file this call creates, as
/// `openat(fd, path, flags, mode)` takes them. The caller applies its umask
/// first. The file has `mode & 0o1777` from the moment it exists, and belongs
/// to the process's effective uid and gid. A file that already exists keeps
/// its mode; without `O_CREAT` the mode is ignored.
///
/// As on Linux, `O_CREAT` on an existing directory gives `EISDIR` unless
/// `O_DIRECTORY` is given too.
/// Inputs: as `path_open2`, and
/// - `u32 mode`
///     The permission bits of a file this call creates
/// Output:
/// - `Fd* fd`
///     The new file descriptor
#[instrument(level = "trace", skip_all, fields(%dirfd, path = field::Empty, follow_symlinks = field::Empty, mode, ret_fd = field::Empty), ret)]
pub fn path_open3<M: MemorySize>(
    ctx: FunctionEnvMut<'_, WasiEnv>,
    dirfd: WasiFd,
    dirflags: LookupFlags,
    path: WasmPtr<u8, M>,
    path_len: M::Offset,
    o_flags: Oflags,
    fs_rights_base: Rights,
    fs_rights_inheriting: Rights,
    fs_flags: Fdflags,
    fd_flags: Fdflagsext,
    mode: u32,
    fd: WasmPtr<WasiFd, M>,
) -> Result<Errno, WasiError> {
    // The journal records the open without the mode: a replay creates the
    // file with the file system's default mode.
    path_open_syscall(
        ctx,
        dirfd,
        dirflags,
        path,
        path_len,
        o_flags,
        fs_rights_base,
        fs_rights_inheriting,
        fs_flags,
        fd_flags,
        Some(mode),
        fd,
    )
}

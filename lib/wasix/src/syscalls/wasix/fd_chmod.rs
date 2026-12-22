use super::*;
use crate::syscalls::*;

/// ### `fd_chmod()`
/// Change the permission bits of an open file or directory, as `fchmod`
/// does. WASI has no such call, so a program that creates an executable (a
/// linker) could not mark it as one, and the libc could not give a new file
/// or directory the mode `open`/`mkdir` asked for.
///
/// As on Linux, no access right on `fd` is needed, only ownership: the call
/// succeeds when the file's owner, as `fd_filestat_get2` shows it, is the
/// process's effective user, or that user is root. Otherwise it is `EPERM`;
/// a host file of another owner (shown as 65534) cannot be changed.
/// Inputs:
/// - `Fd fd`
///     File descriptor of a file or directory
/// - `u32 mode`
///     The new permission bits, for example 0o755; only rwx for owner, group
///     and other (0o777) are applied
#[instrument(level = "trace", skip_all, fields(%fd, mode), ret)]
pub fn fd_chmod(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    mode: u32,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let env = ctx.data();
    let (_, state) = unsafe { env.get_memory_and_wasi_state(&ctx, 0) };
    let fd_entry = wasi_try_ok!(state.fs.get_fd(fd));
    let guard = fd_entry.inode.read();
    wasi_try_ok!(chmod_kind(state, guard.deref(), mode));
    Ok(Errno::Success)
}

/// ### `path_chmod()`
/// Change the permission bits of a file or directory by path, as `fchmodat`
/// does. `fd_chmod` needs an open fd, and a file whose mode lets nobody read
/// or write it (0o000) cannot be opened on the host, though Linux lets its
/// owner chmod it.
///
/// The same ownership rule as `fd_chmod` decides. `fd` needs only the right
/// to look up paths (`PATH_FILESTAT_GET`), as `fchmodat` needs only search
/// permission on the directories it walks.
/// Inputs:
/// - `Fd fd`
///     The directory that `path` is relative to
/// - `LookupFlags flags`
///     `SYMLINK_FOLLOW` changes the file a final symlink points to; without
///     it a final symlink gives `ENOTSUP`, as Linux has no symlink modes
/// - `const char *path`
///     String containing the path
/// - `u32 path_len`
///     The length of the `path` string
/// - `u32 mode`
///     The new permission bits; only 0o777 is applied
#[instrument(level = "trace", skip_all, fields(%fd, path = field::Empty, mode), ret)]
pub fn path_chmod<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    flags: LookupFlags,
    path: WasmPtr<u8, M>,
    path_len: M::Offset,
    mode: u32,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let env = ctx.data();
    let (memory, state, inodes) = unsafe { env.get_memory_and_wasi_state_and_inodes(&ctx, 0) };
    let path_string = unsafe { get_input_str_ok!(&memory, path, path_len) };
    let path_string = ctx.data().state.fs.path_from(fd, path_string);
    Span::current().record("path", path_string.as_str());

    let dir = wasi_try_ok!(state.fs.get_dir_fd(fd));
    let (inode, owner) = wasi_try_ok!(state.fs.get_owned_inode_at_path_from_inode(
        inodes,
        dir.inode.clone(),
        &path_string,
        flags & __WASI_LOOKUP_SYMLINK_FOLLOW != 0,
    ));
    wasi_try_ok!(
        state
            .fs
            .check_path_right(&dir, &owner, Rights::PATH_FILESTAT_GET)
    );
    let guard = inode.read();
    if matches!(guard.deref(), Kind::Symlink { .. }) {
        return Ok(Errno::Notsup);
    }
    wasi_try_ok!(chmod_kind(state, guard.deref(), mode));
    Ok(Errno::Success)
}

/// Applies `mode` to the file behind `kind`, if the instance may: its owner,
/// as the filestat shows it, is the effective user, or that user is root.
fn chmod_kind(state: &WasiState, kind: &Kind, mode: u32) -> Result<(), Errno> {
    let owner = state.fs.filestat_ext_for_kind(kind, state.instance_ids).uid;
    if !may_change_mode(owner, state.credentials().euid) {
        return Err(Errno::Perm);
    }
    let result = match kind {
        // An open handle first: it also reaches a file that was unlinked.
        Kind::File {
            handle: Some(handle),
            ..
        } => handle.write().unwrap().set_mode(mode),
        Kind::File { path, .. } | Kind::Dir { path, .. } => {
            state.fs.root_fs.set_mode(path.as_path(), mode)
        }
        Kind::Root { .. } => Err(FsError::PermissionDenied),
        _ => return Err(Errno::Badf),
    };
    result.map_err(fs_error_into_wasi_err)
}

/// Whether a process with effective user `euid` may change the mode of a
/// file whose owner shows as `owner`: its owner, or root.
pub(crate) fn may_change_mode(owner: u32, euid: u32) -> bool {
    euid == 0 || owner == euid
}

#[cfg(test)]
mod tests {
    use super::may_change_mode;

    #[test]
    fn only_the_owner_or_root_changes_a_mode() {
        assert!(may_change_mode(1000, 1000));
        assert!(may_change_mode(65534, 0));
        assert!(may_change_mode(1000, 0));
        assert!(!may_change_mode(65534, 1000));
        assert!(!may_change_mode(0, 1000));
    }
}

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

    let inode = fd_entry.inode;
    let guard = inode.read();
    let owner = state
        .fs
        .filestat_ext_for_kind(guard.deref(), &state.credentials)
        .uid;
    if !may_change_mode(owner, state.credentials.euid) {
        return Ok(Errno::Perm);
    }
    let result = match guard.deref() {
        // An open handle first: it also reaches a file that was unlinked.
        Kind::File {
            handle: Some(handle),
            ..
        } => handle.write().unwrap().set_mode(mode),
        Kind::File { path, .. } | Kind::Dir { path, .. } => {
            state.fs.root_fs.set_mode(path.as_path(), mode)
        }
        Kind::Root { .. } => Err(FsError::PermissionDenied),
        _ => return Ok(Errno::Badf),
    };
    wasi_try_ok!(result.map_err(fs_error_into_wasi_err));
    Ok(Errno::Success)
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

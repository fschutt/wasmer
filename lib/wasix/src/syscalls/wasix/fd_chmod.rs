use super::*;
use crate::syscalls::*;

/// ### `fd_chmod()`
/// Change the permission bits of an open file, as `fchmod` does. WASI has no
/// such call, so a program that creates an executable (a linker) could not
/// mark it as one.
/// Inputs:
/// - `Fd fd`
///     File descriptor of a file opened for writing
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
    if !fd_entry.inner.rights.contains(Rights::FD_WRITE) {
        return Ok(Errno::Access);
    }

    let inode = fd_entry.inode;
    let mut guard = inode.write();
    match guard.deref_mut() {
        Kind::File {
            handle: Some(handle),
            ..
        } => {
            let mut handle = handle.write().unwrap();
            wasi_try_ok!(handle.set_mode(mode).map_err(fs_error_into_wasi_err));
            Ok(Errno::Success)
        }
        Kind::File { handle: None, .. } => Ok(Errno::Badf),
        Kind::Dir { .. } | Kind::Root { .. } => Ok(Errno::Isdir),
        _ => Ok(Errno::Badf),
    }
}

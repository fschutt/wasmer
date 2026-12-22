use super::*;
use crate::syscalls::*;

/// ### `path_create_directory2()`
/// `path_create_directory` with the permission bits of the new directory, as
/// `mkdirat(fd, path, mode)` takes them: the directory has `mode & 0o1777`
/// from the moment it exists. The caller applies its umask first. The new
/// directory belongs to the process's effective uid and gid.
/// Inputs:
/// - `Fd fd`
///     The directory that the path is relative to
/// - `const char *path`
///     String containing path data
/// - `u32 path_len`
///     The length of `path`
/// - `u32 mode`
///     The permission bits of the new directory
/// Required Rights:
/// - Rights::PATH_CREATE_DIRECTORY
#[instrument(level = "trace", skip_all, fields(%fd, path = field::Empty, mode), ret)]
pub fn path_create_directory2<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    path: WasmPtr<u8, M>,
    path_len: M::Offset,
    mode: u32,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let memory = unsafe { ctx.data().memory_view(&ctx) };
    let path_string = unsafe { get_input_str_ok!(&memory, path, path_len) };
    let path_string = ctx.data().state.fs.path_from(fd, path_string);
    Span::current().record("path", path_string.as_str());

    wasi_try_ok!(path_create_directory_internal_mode(
        &mut ctx,
        fd,
        &path_string,
        Some(mode)
    ));

    // The journal has no event with a mode: a replay makes the directory
    // with the file system's default mode.
    #[cfg(feature = "journal")]
    if ctx.data().enable_journal {
        JournalEffector::save_path_create_directory(&mut ctx, fd, path_string).map_err(|err| {
            tracing::error!("failed to save create directory event - {}", err);
            WasiError::Exit(ExitCode::from(Errno::Fault))
        })?;
    }

    Ok(Errno::Success)
}

use super::*;
use crate::syscalls::*;

/// ### `fd_filestat_get2()`
/// `fd_filestat_get`, plus the permission bits of the file. WASI's filestat
/// has no mode, so `stat` could only guess one from the file type.
///
/// Input:
/// - `Fd fd`
///   The open file descriptor whose metadata will be read
///
/// Output:
/// - `Filestat *buf`
///   Where the metadata from `fd` will be written
/// - `u32 *mode`
///   Where the permission bits (`st_mode & 0o7777`) will be written, or 0
///   when the filesystem keeps no modes
#[instrument(level = "trace", skip_all, fields(%fd, mode = field::Empty), ret)]
pub fn fd_filestat_get2<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    buf: WasmPtr<Filestat, M>,
    mode: WasmPtr<u32, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let stat = wasi_try_ok!(fd_filestat_get_internal(&mut ctx, fd));

    let env = ctx.data();
    let (memory, state) = unsafe { env.get_memory_and_wasi_state(&ctx, 0) };
    let fd_entry = wasi_try_ok!(state.fs.get_fd(fd));
    let bits = {
        let guard = fd_entry.inode.read();
        state.fs.get_mode_for_kind(guard.deref())
    };
    Span::current().record("mode", bits);

    wasi_try_mem_ok!(buf.deref(&memory).write(stat));
    wasi_try_mem_ok!(mode.deref(&memory).write(bits));

    Ok(Errno::Success)
}

/// ### `path_filestat_get2()`
/// `path_filestat_get`, plus the permission bits of the file.
///
/// Inputs:
/// - `Fd fd`
///     The directory that `path` is relative to
/// - `LookupFlags flags`
///     Flags to control how `path` is understood
/// - `const char *path`
///     String containing the file path
/// - `u32 path_len`
///     The length of the `path` string
/// Output:
/// - `Filestat *buf`
///     The location where the metadata will be stored
/// - `u32 *mode`
///     Where the permission bits (`st_mode & 0o7777`) will be written, or 0
///     when the filesystem keeps no modes
#[instrument(level = "trace", skip_all, fields(%fd, path = field::Empty, mode = field::Empty), ret)]
pub fn path_filestat_get2<M: MemorySize>(
    ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    flags: LookupFlags,
    path: WasmPtr<u8, M>,
    path_len: M::Offset,
    buf: WasmPtr<Filestat, M>,
    mode: WasmPtr<u32, M>,
) -> Errno {
    let env = ctx.data();
    let (memory, state, inodes) = unsafe { env.get_memory_and_wasi_state_and_inodes(&ctx, 0) };

    let path_string = unsafe { get_input_str!(&memory, path, path_len) };
    Span::current().record("path", path_string.as_str());

    let (stat, bits) = wasi_try!(path_filestat_get2_internal(
        state,
        inodes,
        fd,
        flags,
        &path_string
    ));
    Span::current().record("mode", bits);

    wasi_try_mem!(buf.deref(&memory).write(stat));
    wasi_try_mem!(mode.deref(&memory).write(bits));

    Errno::Success
}

fn path_filestat_get2_internal(
    state: &WasiState,
    inodes: &crate::WasiInodes,
    fd: WasiFd,
    flags: LookupFlags,
    path_string: &str,
) -> Result<(Filestat, u32), Errno> {
    let root_dir = state.fs.get_fd(fd)?;
    let (file_inode, owner) = state.fs.get_owned_inode_at_path_from_inode(
        inodes,
        root_dir.inode.clone(),
        path_string,
        flags & __WASI_LOOKUP_SYMLINK_FOLLOW != 0,
    )?;
    state
        .fs
        .check_path_right(&root_dir, &owner, Rights::PATH_FILESTAT_GET)?;

    let st_ino = file_inode.ino().as_u64();
    let guard = file_inode.read();
    let mut stat = if file_inode.is_preopened {
        *file_inode.stat.read().unwrap().deref()
    } else {
        state.fs.get_stat_for_kind(guard.deref())?
    };
    stat.st_ino = st_ino;
    let bits = state.fs.get_mode_for_kind(guard.deref());
    Ok((stat, bits))
}

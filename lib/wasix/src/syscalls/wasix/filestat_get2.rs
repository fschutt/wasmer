use wasmer_wasix_types::wasi::Filestat2Ext;

use super::*;
use crate::syscalls::*;

/// ### `fd_filestat_get2()`
/// `fd_filestat_get`, plus what WASI's filestat lacks: the permission bits
/// and the owner of the file, as the instance sees them.
///
/// Input:
/// - `Fd fd`
///   The open file descriptor whose metadata will be read
///
/// Output:
/// - `Filestat *buf`
///   Where the metadata from `fd` will be written
/// - `Filestat2Ext *ext`
///   Where the mode, uid and gid will be written. A field counts only when
///   its bit is set in `ext.valid`: MODE is clear when the file system keeps
///   no modes; UID and GID are always set.
#[instrument(level = "trace", skip_all, fields(%fd, ext = field::Empty), ret)]
pub fn fd_filestat_get2<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    buf: WasmPtr<Filestat, M>,
    ext: WasmPtr<Filestat2Ext, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let env = ctx.data();
    let (memory, state) = unsafe { env.get_memory_and_wasi_state(&ctx, 0) };
    let (stat, extra) = wasi_try_ok!(stat2_of_fd(state, fd));
    Span::current().record("ext", field::debug(&extra));

    wasi_try_mem_ok!(buf.deref(&memory).write(stat));
    wasi_try_mem_ok!(ext.deref(&memory).write(extra));

    Ok(Errno::Success)
}

fn stat2_of_fd(state: &WasiState, fd: WasiFd) -> Result<(Filestat, Filestat2Ext), Errno> {
    let stat = stat_of_fd(state, fd)?;
    let entry = state.fs.get_fd(fd)?;
    let guard = entry.inode.read();
    let extra = state
        .fs
        .filestat_ext_for_kind(guard.deref(), state.instance_ids);
    Ok((stat, extra))
}

/// ### `path_filestat_get2()`
/// `path_filestat_get`, plus the permission bits and the owner of the file.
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
/// - `Filestat2Ext *ext`
///     Where the mode, uid and gid will be written; see `fd_filestat_get2`
#[instrument(level = "trace", skip_all, fields(%fd, path = field::Empty, ext = field::Empty), ret)]
pub fn path_filestat_get2<M: MemorySize>(
    ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    flags: LookupFlags,
    path: WasmPtr<u8, M>,
    path_len: M::Offset,
    buf: WasmPtr<Filestat, M>,
    ext: WasmPtr<Filestat2Ext, M>,
) -> Errno {
    let env = ctx.data();
    let (memory, state, inodes) = unsafe { env.get_memory_and_wasi_state_and_inodes(&ctx, 0) };

    let path_string = unsafe { get_input_str!(&memory, path, path_len) };
    let path_string = ctx.data().state.fs.path_from(fd, path_string);
    Span::current().record("path", path_string.as_str());

    let (stat, extra) = wasi_try!(path_filestat_get2_internal(
        state,
        inodes,
        fd,
        flags,
        &path_string
    ));
    Span::current().record("ext", field::debug(&extra));

    wasi_try_mem!(buf.deref(&memory).write(stat));
    wasi_try_mem!(ext.deref(&memory).write(extra));

    Errno::Success
}

fn path_filestat_get2_internal(
    state: &WasiState,
    inodes: &crate::WasiInodes,
    fd: WasiFd,
    flags: LookupFlags,
    path_string: &str,
) -> Result<(Filestat, Filestat2Ext), Errno> {
    if let Some(named) = state.fs.fd_named_by(fd, path_string) {
        return stat2_of_fd(state, named).map_err(no_such_fd);
    }
    let root_dir = state.fs.get_dir_fd(fd)?;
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
    // the root has no file system behind it that could answer
    let mut stat = if matches!(guard.deref(), Kind::Root { .. }) {
        *file_inode.stat.read().unwrap().deref()
    } else {
        state.fs.get_stat_for_kind(guard.deref())?
    };
    stat.st_ino = st_ino;
    let extra = state
        .fs
        .filestat_ext_for_kind(guard.deref(), state.instance_ids);
    Ok((stat, extra))
}

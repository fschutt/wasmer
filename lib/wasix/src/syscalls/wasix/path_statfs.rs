use wasmer_wasix_types::wasi::Fsstat;

use super::*;
use crate::syscalls::*;

/// ### `path_statfs()`
/// Statistics of the file system that holds a path (`statfs(2)`, `statvfs(3)`).
///
/// Inputs:
/// - `Fd fd`
///     The directory that `path` is relative to
/// - `LookupFlags flags`
///     `SYMLINK_FOLLOW` to report the file system of a symlink's target
/// - `const char *path`
///     The path
/// - `u32 path_len`
///     The length of `path`
/// Output:
/// - `Fsstat *buf`
///     Where the statistics will be written
#[instrument(level = "trace", skip_all, fields(%fd, path = field::Empty), ret)]
pub fn path_statfs<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    flags: LookupFlags,
    path: WasmPtr<u8, M>,
    path_len: M::Offset,
    buf: WasmPtr<Fsstat, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let env = ctx.data();
    let (memory, state, inodes) = unsafe { env.get_memory_and_wasi_state_and_inodes(&ctx, 0) };
    let path_string = unsafe { get_input_str_ok!(&memory, path, path_len) };
    let path_string = ctx.data().state.fs.path_from(fd, path_string);
    Span::current().record("path", path_string.as_str());

    let root_dir = wasi_try_ok!(state.fs.get_dir_fd(fd));
    let (inode, owner) = wasi_try_ok!(state.fs.get_owned_inode_at_path_from_inode(
        inodes,
        root_dir.inode.clone(),
        &path_string,
        flags & __WASI_LOOKUP_SYMLINK_FOLLOW != 0,
    ));
    // statfs needs no read right on the target, only the right to look it up.
    wasi_try_ok!(
        state
            .fs
            .check_path_right(&root_dir, &owner, Rights::PATH_FILESTAT_GET)
    );
    let stat = {
        let guard = inode.read();
        wasi_try_ok!(state.fs.get_statfs_for_kind(guard.deref()))
    };
    wasi_try_mem_ok!(buf.deref(&memory).write(stat));

    Ok(Errno::Success)
}

use super::*;
use crate::syscalls::*;
use crate::types::wasi::Snapshot0Filestat;

/// ### `fd_filestat_get()`
/// Get the metadata of an open file
///
/// Input:
/// - `Fd fd`
///   The open file descriptor whose metadata will be read
///
/// Output:
/// - `Filestat *buf`
///   Where the metadata from `fd` will be written
#[instrument(level = "trace", skip_all, fields(%fd, size = field::Empty, mtime = field::Empty), ret)]
pub fn fd_filestat_get<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    buf: WasmPtr<Filestat, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let stat = wasi_try_ok!(fd_filestat_get_internal(&mut ctx, fd));

    // These two values have proved to be helpful in multiple investigations
    Span::current().record("size", stat.st_size);
    Span::current().record("mtime", stat.st_mtim);

    let env = ctx.data();
    let (memory, _) = unsafe { env.get_memory_and_wasi_state(&ctx, 0) };
    let buf = buf.deref(&memory);
    wasi_try_mem_ok!(buf.write(stat));

    Ok(Errno::Success)
}

/// ### `fd_filestat_get()`
/// Get the metadata of an open file
///
/// Input:
/// - `__wasi_fd_t fd`
///   The open file descriptor whose metadata will be read
///
/// Output:
/// - `__wasi_filestat_t *buf`
///   Where the metadata from `fd` will be written
pub(crate) fn fd_filestat_get_internal(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
) -> Result<Filestat, Errno> {
    let state = ctx.data().get_wasi_state();
    let mut stat = stat_of_fd(state, fd)?;
    // WASI has no type for a pipe, and libuv takes a standard stream without one for
    // no handle: `echo 'process.exit(3)' | node -` read nothing and ended with 0. A
    // device is the other thing that is read once and has no size. Not for the other
    // descriptors: diff takes two devices without a number for the same one, and
    // `diff <(a) <(b)` found no difference. A newer libc gets S_IFIFO from
    // `fd_filestat_get2`.
    if fd <= __WASI_STDERR_FILENO
        && stat.st_filetype == Filetype::Unknown
        && matches!(
            state.fs.get_fd(fd)?.inode.read().deref(),
            Kind::PipeRx { .. } | Kind::PipeTx { .. } | Kind::DuplexPipe { .. }
        )
    {
        stat.st_filetype = Filetype::CharacterDevice;
    }
    Ok(stat)
}

/// The metadata of the open file `fd`.
pub(crate) fn stat_of_fd(state: &WasiState, fd: WasiFd) -> Result<Filestat, Errno> {
    let fd_entry = state.fs.get_fd(fd)?;
    if !fd_entry.inner.rights.contains(Rights::FD_FILESTAT_GET) {
        return Err(Errno::Access);
    }

    let mut stat = *fd_entry.inode.stat.read().unwrap().deref();
    // The open file knows its size and times: another descriptor, another process or
    // a program of the host may have changed them since they were noted here.
    let kind = fd_entry.inode.read();
    if !fd_entry.is_stdio
        && matches!(
            kind.deref(),
            Kind::File {
                handle: Some(_),
                ..
            }
        )
        && let Ok(now) = state.fs.stat_to_tell(&fd_entry.inode, kind.deref())
    {
        stat.st_nlink = now.st_nlink;
        stat.st_size = now.st_size;
        stat.st_atim = now.st_atim;
        stat.st_mtim = now.st_mtim;
        stat.st_ctim = now.st_ctim;
    }
    Ok(stat)
}

/// ### `fd_filestat_get_old()`
/// Get the metadata of an open file
///
/// Input:
/// - `Fd fd`
///   The open file descriptor whose metadata will be read
///
/// Output:
/// - `Snapshot0Filestat *buf`
///   Where the metadata from `fd` will be written
#[instrument(level = "trace", skip_all, fields(%fd), ret)]
pub fn fd_filestat_get_old<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    buf: WasmPtr<Snapshot0Filestat, M>,
) -> Errno {
    let stat = wasi_try!(fd_filestat_get_internal(&mut ctx, fd));

    let env = ctx.data();
    let (memory, _) = unsafe { env.get_memory_and_wasi_state(&ctx, 0) };
    let old_stat = Snapshot0Filestat {
        st_dev: stat.st_dev,
        st_ino: stat.st_ino,
        st_filetype: stat.st_filetype,
        st_nlink: stat.st_nlink as u32,
        st_size: stat.st_size,
        st_atim: stat.st_atim,
        st_mtim: stat.st_mtim,
        st_ctim: stat.st_ctim,
    };

    let buf = buf.deref(&memory);
    wasi_try_mem!(buf.write(old_stat));

    Errno::Success
}

use wasmer_wasix_types::wasi::Fsstat;

use super::*;
use crate::syscalls::*;

/// ### `fd_statfs()`
/// Statistics of the file system that holds an open file descriptor
/// (`fstatfs(2)`).
///
/// Inputs:
/// - `Fd fd`
///     Any open file descriptor; no rights are needed, as on Linux
/// Output:
/// - `Fsstat *buf`
///     Where the statistics will be written
#[instrument(level = "trace", skip_all, fields(%fd), ret)]
pub fn fd_statfs<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    buf: WasmPtr<Fsstat, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let env = ctx.data();
    let (memory, state) = unsafe { env.get_memory_and_wasi_state(&ctx, 0) };
    let fd_entry = wasi_try_ok!(state.fs.get_fd(fd));
    let stat = if fd_entry.is_stdio {
        // The standard streams are terminals or pipes of the host, not files of the guest.
        crate::fs::fsstat_from(virtual_fs::FsStats::memory(
            virtual_fs::fs_stats::fs_type::DEVPTS,
            0,
            0,
            virtual_fs::fs_stats::fs_type::DEVPTS,
        ))
    } else {
        let guard = fd_entry.inode.read();
        wasi_try_ok!(state.fs.get_statfs_for_kind(guard.deref()))
    };
    wasi_try_mem_ok!(buf.deref(&memory).write(stat));

    Ok(Errno::Success)
}

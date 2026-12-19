use super::*;
use crate::syscalls::*;

/// ### `fd_fdstat_get()`
/// Get metadata of a file descriptor
/// Input:
/// - `Fd fd`
///     The file descriptor whose metadata will be accessed
/// Output:
/// - `Fdstat *buf`
///     The location where the metadata will be written
#[instrument(level = "trace", skip_all, fields(%fd), ret)]
pub fn fd_fdstat_get<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    buf_ptr: WasmPtr<Fdstat, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let env = ctx.data();
    let (memory, mut state, inodes) = unsafe { env.get_memory_and_wasi_state_and_inodes(&ctx, 0) };
    let mut stat = wasi_try_ok!(state.fs.fdstat(fd));

    // fds 0 to 2 answer as character devices while they hold the stdio of the process, and
    // wasi-libc's isatty() takes a character device without seek rights for a terminal. When the
    // stdin, stdout or stderr of the host is a pipe or a file, the guest then saw a terminal and,
    // for one, printed colours into a file. The TTY bridge (the source of `tty_get`) knows which
    // of the three are terminals; the others answer as an unknown type, as a pipe does.
    if fd <= __WASI_STDERR_FILENO && stat.fs_filetype == Filetype::CharacterDevice {
        if let Some(tty) = env.tty() {
            let tty = tty.tty_get();
            let is_terminal = match fd {
                __WASI_STDIN_FILENO => tty.stdin_tty,
                __WASI_STDOUT_FILENO => tty.stdout_tty,
                _ => tty.stderr_tty,
            };
            if !is_terminal {
                stat.fs_filetype = Filetype::Unknown;
            }
        }
    }

    let buf = buf_ptr.deref(&memory);

    wasi_try_mem_ok!(buf.write(stat));

    Ok(Errno::Success)
}

use super::*;
use crate::os::task::file_locks::{LockRange, RangeKind};
use crate::syscalls::*;

/// `cmd` values of [`fd_lock_range`].
const GETLK: u32 = 0;
const SETLK: u32 = 1;
const SETLKW: u32 = 2;

/// `FileLock::l_type` values (Linux's F_RDLCK, F_WRLCK, F_UNLCK).
const RDLCK: u16 = 0;
const WRLCK: u16 = 1;
const UNLCK: u16 = 2;

/// `FileLock::pid` of a holder that is no process of this instance: -1, as
/// Linux says for a lock that no process owns.
const PID_ELSEWHERE: u32 = u32::MAX;

/// `FileLock::whence` values (WASI's Whence, Linux's SEEK_*).
const WHENCE_SET: u16 = 0;
const WHENCE_CUR: u16 = 1;
const WHENCE_END: u16 = 2;

/// ### `fd_lock_range()`
/// Tests, applies or removes an advisory record lock on a byte range
/// (POSIX fcntl F_GETLK, F_SETLK, F_SETLKW).
///
/// The owner is the process. Its own locks on a file merge and split; only
/// locks of other processes conflict. A process loses its locks on a file
/// when it closes any fd of that file, and all of them when it exits. Every
/// process of the runtime instance sees the locks; fork does not pass them
/// to the child. For a file of a host folder that is mounted writable they are
/// locks of the host as well (`F_OFD_SETLK`), so other instances and native
/// programs see them.
///
/// Inputs:
/// - `Fd fd`
///   The file to lock.
/// - `u32 cmd`
///   GETLK (0), SETLK (1) or SETLKW (2).
/// - `FileLock *lock`
///   The lock (32 bytes). GETLK writes the first conflicting lock back, or
///   sets only its type to UNLCK when there is none. The pid of a holder
///   outside of the instance is -1.
///
/// Errors: EBADF (fd not open, or RDLCK on an fd not open for reading,
/// WRLCK on one not open for writing), EINVAL (cmd, type, whence, reserved
/// fields, a range below 0 or past i64, a file with no identity), EAGAIN
/// (SETLK and a conflict), EDEADLK (SETLKW would close a cycle of waiting
/// processes of this instance), EINTR (a signal while waiting), ENOLCK (a
/// lock cap, or the host has no locks for the file).
#[instrument(level = "trace", skip_all, fields(%fd, cmd), ret)]
pub fn fd_lock_range<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    cmd: u32,
    lock: WasmPtr<FileLock, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    if !matches!(cmd, GETLK | SETLK | SETLKW) {
        return Ok(Errno::Inval);
    }

    let (table, tasks, fd_entry, key, host, pid, kind, range) = {
        let env = ctx.data();
        let memory = unsafe { env.memory_view(&ctx) };
        let request = wasi_try_mem_ok!(lock.read(&memory));
        if request.reserved0 != 0 || request.reserved1 != 0 {
            return Ok(Errno::Inval);
        }
        let kind = match request.l_type {
            RDLCK => Some(RangeKind::Read),
            WRLCK => Some(RangeKind::Write),
            UNLCK => None,
            _ => return Ok(Errno::Inval),
        };

        let fd_entry = wasi_try_ok!(env.state.fs.get_fd(fd));
        let LockTarget { key, size, host } = wasi_try_ok!(env.state.fs.lock_target(&fd_entry));
        let base = match request.whence {
            WHENCE_SET => 0,
            WHENCE_CUR => wasi_try_ok!(
                i64::try_from(fd_entry.inner.offset.load(Ordering::Acquire))
                    .map_err(|_| Errno::Inval)
            ),
            WHENCE_END => wasi_try_ok!(i64::try_from(size).map_err(|_| Errno::Inval)),
            _ => return Ok(Errno::Inval),
        };
        let range = wasi_try_ok!(LockRange::resolve(base, request.start, request.len));

        if cmd == GETLK {
            // GETLK asks about a lock that could be set: UNLCK makes no sense.
            let Some(kind) = kind else {
                return Ok(Errno::Inval);
            };
            let pid = env.pid().raw();
            let table = env.control_plane.file_locks();
            let held = match (table.range_conflict(&key, pid, kind, range), host) {
                (Some(lock), _) => Some((lock.kind, lock.range, lock.pid)),
                (None, Some(host)) => {
                    wasi_try_ok!(table.range_conflict_on_host(&key, kind, range, &host))
                        .map(|(kind, range)| (kind, range, PID_ELSEWHERE))
                }
                (None, None) => None,
            };
            let answer = match held {
                Some((kind, range, pid)) => {
                    let (start, len) = range.start_and_len();
                    FileLock {
                        l_type: match kind {
                            RangeKind::Read => RDLCK,
                            RangeKind::Write => WRLCK,
                        },
                        whence: WHENCE_SET,
                        reserved0: 0,
                        start,
                        len,
                        pid,
                        reserved1: 0,
                    }
                }
                None => FileLock {
                    l_type: UNLCK,
                    ..request
                },
            };
            wasi_try_mem_ok!(lock.write(&memory, answer));
            return Ok(Errno::Success);
        }

        // A read lock needs an fd open for reading, a write lock one open
        // for writing (Linux gives EBADF).
        let rights = fd_entry.inner.rights;
        match kind {
            Some(RangeKind::Read) if !rights.contains(Rights::FD_READ) => {
                return Ok(Errno::Badf);
            }
            Some(RangeKind::Write) if !rights.contains(Rights::FD_WRITE) => {
                return Ok(Errno::Badf);
            }
            _ => {}
        }

        let table = env.control_plane.file_locks().clone();
        let pid = env.pid().raw();
        // From now on a close of any fd of this file in this process
        // releases the process's locks on it.
        env.state.fs.bind_fcntl_lock_owner(&table, pid);
        let tasks = env.tasks().clone();
        (table, tasks, fd_entry, key, host, pid, kind, range)
    };

    let inode = Some(fd_entry.inode.ino().as_u64());
    match table.range_try(&key, pid, kind, range, inode, host.as_ref()) {
        Ok(()) => return Ok(Errno::Success),
        Err(Errno::Again) if cmd == SETLKW => {}
        Err(errno) => return Ok(errno),
    }
    // Unlocking never conflicts, so only a lock request gets here.
    let Some(kind) = kind else {
        return Ok(Errno::Success);
    };

    // Wait until the conflicting locks go away. The wait fails with EDEADLK
    // when the holder (or a process it waits for) waits for this process. A
    // signal ends it with EINTR and drops the request, which takes it out of
    // the wait-for graph.
    let res = __asyncify(
        &mut ctx,
        None,
        table.range_wait(&key, pid, kind, range, inode, host, tasks),
    )?;
    drop(fd_entry);
    Ok(match res {
        Ok(()) => Errno::Success,
        Err(errno) => errno,
    })
}

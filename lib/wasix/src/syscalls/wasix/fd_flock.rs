use super::*;
use crate::os::task::file_locks::FlockKind;
use crate::syscalls::*;

/// `op` bits of [`fd_flock`] (the Linux values).
const LOCK_SH: u32 = 1;
const LOCK_EX: u32 = 2;
const LOCK_NB: u32 = 4;
const LOCK_UN: u32 = 8;

/// ### `fd_flock()`
/// Applies or removes an advisory lock on the whole file (BSD flock).
///
/// The owner is the open file description: dup, dup2, F_DUPFD and fork
/// share it, while a second open() of the file makes a new one that
/// conflicts with the first. The lock is released by LOCK_UN and when the
/// last fd of the description closes, in whichever process that is.
/// Every process of the runtime instance sees the lock. For a file of a host
/// folder that is mounted writable it is a flock lock of the host as well, so
/// other instances and native programs see it. Locks on a directory, and on
/// files of a folder that is mounted read-only, stay in the instance.
///
/// Inputs:
/// - `Fd fd`
///   The file to lock.
/// - `u32 op`
///   Exactly one of LOCK_SH (1), LOCK_EX (2) or LOCK_UN (8), optionally
///   with LOCK_NB (4).
///
/// Errors: EBADF (fd not open), EINVAL (op, or a file with no identity:
/// pipes, sockets, stdio), EAGAIN (LOCK_NB and a conflict), EINTR (a signal
/// while waiting), ENOLCK (the lock table is full).
#[instrument(level = "trace", skip_all, fields(%fd, op), ret)]
pub fn fd_flock(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    op: u32,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let nonblocking = op & LOCK_NB != 0;
    let kind = match op & !LOCK_NB {
        LOCK_SH => Some(FlockKind::Shared),
        LOCK_EX => Some(FlockKind::Exclusive),
        LOCK_UN => None,
        _ => return Ok(Errno::Inval),
    };

    let (table, tasks, fd_entry, target) = {
        let env = ctx.data();
        let table = env.control_plane.file_locks().clone();
        let fd_entry = wasi_try_ok!(env.state.fs.get_fd(fd));
        let target = wasi_try_ok!(env.state.fs.lock_target(&fd_entry));
        (table, env.tasks().clone(), fd_entry, target)
    };
    let (key, host) = (target.key, target.host);
    // Holding `fd_entry` keeps the description alive while this call runs,
    // so a lock granted after a concurrent close is still released.
    let ofd = fd_entry.inner.ofd.clone();

    let Some(kind) = kind else {
        ofd.flock_unlock();
        return Ok(Errno::Success);
    };
    let owner = ofd.flock_owner(&table, &key);

    match table.flock_try(&key, owner, kind, host.as_ref()) {
        Ok(()) => return Ok(Errno::Success),
        Err(Errno::Again) if !nonblocking => {}
        Err(errno) => return Ok(errno),
    }

    // Wait until the conflicting locks go away. A signal ends the wait with
    // EINTR and drops the request, which takes it out of the table.
    let res = __asyncify(
        &mut ctx,
        None,
        table.flock_wait(&key, owner, kind, host, tasks),
    )?;
    drop(fd_entry);
    Ok(match res {
        Ok(()) => Errno::Success,
        Err(errno) => errno,
    })
}

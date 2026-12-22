use super::*;
use crate::syscalls::*;

/// ### `proc_exit_signal()`
/// End the process as if a signal had ended it, the way a POSIX default action
/// does: the parent's `waitpid` sees `WIFSIGNALED` with `sig`, and the host's
/// exit status is 128 + `sig`.
///
/// A libc calls it when a signal whose default action is to terminate (or to
/// dump core) reaches a disposition of `SIG_DFL`, and from `abort()` with
/// `SIGABRT`. In a vfork child it ends the child and returns to the parent, as
/// `proc_exit2` does.
///
/// Inputs:
/// - `Signal sig`
///   The signal that ends the process
///
/// Returns `EINVAL` (and does not exit) when `sig` is not a signal or its default
/// action does not end a process (SIGCHLD, SIGCONT, SIGWINCH, SIGURG, the stop
/// signals): no POSIX system reports such a signal as the cause of an exit.
#[instrument(level = "trace", skip(ctx))]
pub fn proc_exit_signal<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    sig: Signal,
) -> Result<Errno, WasiError> {
    // Signone and Sigwakeup are not terminating either.
    if !crate::os::task::signal::default_action_terminates(sig) {
        return Ok(Errno::Inval);
    }
    if ctx.data().vfork.is_some() {
        proc_exit2::<M>(ctx, ExitCode::signaled(sig))?;
        // An asyncify-based vfork returns here and unwinds to the parent.
        return Ok(Errno::Success);
    }

    WasiEnv::do_pending_operations(&mut ctx)?;
    let code = ctx.data().thread.set_or_get_exit_code_for_signal(sig);
    Err(WasiError::Exit(code))
}

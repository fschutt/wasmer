use super::*;
use crate::syscalls::*;

/// ### `proc_raise()`
/// Send a signal to the process of the calling thread.
/// Note: This is similar to `raise` in POSIX.
/// Inputs:
/// - `Signal`
///   Signal to be raised for this process
#[instrument(level = "trace", skip_all, fields(sig), ret)]
pub fn proc_raise(mut ctx: FunctionEnvMut<'_, WasiEnv>, sig: Signal) -> Result<Errno, WasiError> {
    let env = ctx.data();
    env.process.signal_own_threads(sig);

    WasiEnv::do_pending_operations(&mut ctx)?;

    Ok(Errno::Success)
}

/// ### `proc_raise_interval()`
/// Raise a signal in the process of the calling thread after every interval.
/// Note: wasix-libc's `setitimer` calls this.
/// Inputs:
/// - `Signal`
///   Signal to be raised for this process
/// - `Timestamp`
///   The interval in nanoseconds, like every WASI timestamp; 0 stops the
///   signal's timer
/// - `Bool`
///   Whether the signal is raised again after each interval
pub fn proc_raise_interval(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    sig: Signal,
    interval: Timestamp,
    repeat: Bool,
) -> Result<Errno, WasiError> {
    let env = ctx.data();
    let interval = match interval {
        0 => None,
        a => Some(Duration::from_nanos(a)),
    };
    let repeat = matches!(repeat, Bool::True);
    env.process.signal_interval(sig, interval, repeat, env.tasks());

    WasiEnv::do_pending_operations(&mut ctx)?;

    Ok(Errno::Success)
}

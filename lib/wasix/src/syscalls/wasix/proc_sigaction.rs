use super::*;
use crate::syscalls::*;
use wasmer_wasix_types::wasi::SigactionFlags;

/// ### `proc_sigaction()`
/// The libc reports the disposition of `sig` after sigaction() or signal() changed
/// it: whether a function handles it, and whether that handler has SA_RESTART. The
/// engine then follows Linux after a handler ran: waitpid, read on a pipe, socket or
/// terminal, accept and recv go on with SA_RESTART and end with EINTR without it;
/// poll, select, epoll_wait and nanosleep end with EINTR either way.
///
/// The table is process-wide; a fork copies it and an exec clears it. Until the first
/// call every signal counts as handled with SA_RESTART; from then on a signal that was
/// never reported has no handler.
///
/// Inputs:
/// - `Signal sig`
/// - `u32 flags`: `SigactionFlags` (HANDLER = 1, RESTART = 2)
///
/// Returns `EINVAL` for unknown flag bits, for a signal that is no guest signal, and
/// for a handler on SIGKILL or SIGSTOP.
#[instrument(level = "trace", skip(ctx), ret)]
pub fn proc_sigaction(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    sig: Signal,
    flags: u32,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let Some(flags) = SigactionFlags::from_bits(flags) else {
        return Ok(Errno::Inval);
    };
    if matches!(sig, Signal::Signone | Signal::Sigwakeup)
        || (flags.contains(SigactionFlags::HANDLER)
            && matches!(sig, Signal::Sigkill | Signal::Sigstop))
    {
        return Ok(Errno::Inval);
    }
    ctx.data().state.sigactions.lock().unwrap().set(sig, flags);
    Ok(Errno::Success)
}

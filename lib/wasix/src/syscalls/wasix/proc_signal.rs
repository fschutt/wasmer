use super::*;
use crate::os::task::process_group::{may_signal, signal_targets};
use crate::syscalls::*;

/// ### `proc_signal()`
/// Sends a signal, as `kill(2)`: `pid` is read as a signed number.
///
/// - `> 0`: that process.
/// - `0`: every process of the caller's process group.
/// - `-1`: every process the caller may signal, except itself and the
///   instance's first process (as Linux leaves out init).
/// - `< -1`: every process of group `-pid`.
///
/// The caller may signal a process when its effective uid is 0, or its real
/// or effective uid is the target's real or saved uid. ESRCH when `pid`
/// addresses no process; EPERM when it may signal none of them. Signal 0
/// only checks.
#[instrument(level = "trace", skip_all, fields(%pid, ?sig), ret)]
pub fn proc_signal(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    pid: Pid,
    sig: Signal,
) -> Result<Errno, WasiError> {
    let result = {
        let env = ctx.data();
        match signal_targets(&env.control_plane, &env.process, pid as i32) {
            Err(err) => err,
            Ok(targets) => {
                let sender = env.state.credentials();
                let permitted: Vec<_> = targets
                    .into_iter()
                    .filter(|t| may_signal(&sender, t.credentials().as_ref()))
                    .collect();
                if permitted.is_empty() {
                    Errno::Perm
                } else {
                    if sig != Signal::Signone {
                        for target in permitted {
                            target.signal_own_threads(sig);
                        }
                    }
                    Errno::Success
                }
            }
        }
    };

    WasiEnv::do_pending_operations(&mut ctx)?;

    Ok(result)
}

use std::task::Waker;

use serde::{Deserialize, Serialize};
use wasmer::FromToNativeWasmType;
use wasmer_wasix_types::wasi::{JoinFlags, JoinStatus, JoinStatusType, JoinStatusUnion, OptionPid};

use super::*;
use crate::syscalls::*;

#[derive(Serialize, Deserialize)]
enum JoinStatusResult {
    /// WNOHANG and no child has changed state: the pid reads as `Some(0)`, which waitpid
    /// returns as 0 with every libc (one that maps the status `Nothing` to 0, and one
    /// that returns the pid as it reads it).
    Running,
    Exited(WasiProcessId, ExitCode),
    Err(Errno),
}

/// ### `proc_join()`
/// Joins the child process, blocking this one until the other finishes
///
/// ## Parameters
///
/// * `pid` - Handle of the child process to wait on
//#[instrument(level = "trace", skip_all, fields(pid = ctx.data().process.pid().raw()), ret)]
pub fn proc_join<M: MemorySize + 'static>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    pid_ptr: WasmPtr<OptionPid, M>,
    flags: JoinFlags,
    status_ptr: WasmPtr<JoinStatus, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    proc_join_internal(ctx, pid_ptr, flags, status_ptr)
}

pub(super) fn proc_join_internal<M: MemorySize + 'static>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    pid_ptr: WasmPtr<OptionPid, M>,
    flags: JoinFlags,
    status_ptr: WasmPtr<JoinStatus, M>,
) -> Result<Errno, WasiError> {
    ctx = wasi_try_ok!(maybe_snapshot::<M>(ctx)?);

    // This lambda will look at what we wrote in the status variable
    // and use this to determine the return code sent back to the caller
    let ret_result = {
        move |mut ctx: FunctionEnvMut<'_, WasiEnv>, status: JoinStatusResult| {
            let mut ret = Errno::Success;

            let view = unsafe { ctx.data().memory_view(&ctx) };
            let status = match status {
                JoinStatusResult::Running => {
                    let option_pid = OptionPid {
                        tag: OptionTag::Some,
                        pid: 0,
                    };
                    pid_ptr.write(&view, option_pid).ok();
                    JoinStatus {
                        tag: JoinStatusType::Nothing,
                        u: JoinStatusUnion { nothing: 0 },
                    }
                }
                JoinStatusResult::Exited(pid, exit_code) => {
                    let option_pid = OptionPid {
                        tag: OptionTag::Some,
                        pid: pid.raw() as Pid,
                    };
                    pid_ptr.write(&view, option_pid).ok();

                    JoinStatus::exited(exit_code)
                }
                JoinStatusResult::Err(err) => {
                    ret = err;
                    JoinStatus {
                        tag: JoinStatusType::Nothing,
                        u: JoinStatusUnion { nothing: 0 },
                    }
                }
            };
            wasi_try_mem_ok!(status_ptr.write(&view, status));
            // What the child sent before it ended has arrived: the handler has run
            // when the program learns of the end, as on Linux.
            WasiEnv::process_signals_and_exit(&mut ctx)?;
            Ok(ret)
        }
    };

    // If we were just restored the stack then we were woken after a deep sleep
    // and the return values are already set
    if let Some(status) = unsafe { handle_rewind::<M, _>(&mut ctx) }? {
        let ret = ret_result(ctx, status);
        tracing::trace!("rewound join ret={:?}", ret);
        return ret;
    }

    let env = ctx.data();
    let memory = unsafe { env.memory_view(&ctx) };
    let option_pid = wasi_try_mem_ok!(pid_ptr.read(&memory));
    let option_pid = match option_pid.tag {
        OptionTag::None => None,
        OptionTag::Some => Some(option_pid.pid),
        _ => return Ok(Errno::Inval),
    };
    tracing::trace!("filter_pid = {:?}", option_pid);

    // Clear the existing values (in case something goes wrong)
    wasi_try_mem_ok!(pid_ptr.write(
        &memory,
        OptionPid {
            tag: OptionTag::None,
            pid: 0,
        }
    ));
    wasi_try_mem_ok!(status_ptr.write(
        &memory,
        JoinStatus {
            tag: JoinStatusType::Nothing,
            u: JoinStatusUnion { nothing: 0 },
        }
    ));

    // If the ID is maximum then it means wait for any of the children
    let pid = match option_pid {
        // `waitpid(-1, WNOHANG)`: a child that finished already, else
        // nothing at once, as on Linux.
        None if flags.contains(JoinFlags::NON_BLOCKING) => {
            let process = ctx.data().process.clone();
            return match process.try_join_any_child() {
                Ok(Some((pid, exit_code))) => {
                    tracing::trace!(%pid, %exit_code, "non-blocking child join");
                    ret_result(ctx, JoinStatusResult::Exited(pid, exit_code))
                }
                Ok(None) => ret_result(ctx, JoinStatusResult::Running),
                Err(errno) => ret_result(ctx, JoinStatusResult::Err(errno)),
            };
        }
        None => {
            let mut process = ctx.data_mut().process.clone();

            // We wait for any process to exit (if it takes too long
            // then we go into a deep sleep)
            let res = __asyncify_with_deep_sleep::<M, _, _>(
                ctx,
                AfterHandler::InterruptUnlessRestart,
                async move {
                    let child_exit = process.join_any_child().await;
                    match child_exit {
                        Ok(Some((pid, exit_code))) => {
                            tracing::trace!(%pid, %exit_code, "triggered child join");
                            trace!(ret_id = pid.raw(), exit_code = exit_code.raw());
                            JoinStatusResult::Exited(pid, exit_code)
                        }
                        Ok(None) => {
                            tracing::trace!("triggered child join (no child)");
                            JoinStatusResult::Err(Errno::Child)
                        }
                        Err(err) => {
                            tracing::trace!(%err, "error triggered on child join");
                            JoinStatusResult::Err(err)
                        }
                    }
                },
            )?;
            return match res {
                AsyncifyAction::Finish(ctx, result) => ret_result(ctx, result),
                // A signal handler ran first: waitpid gives EINTR, no child is reaped.
                AsyncifyAction::Interrupted(_) => Ok(Errno::Intr),
                AsyncifyAction::Unwind => Ok(Errno::Success),
            };
        }
        Some(pid) => pid,
    };

    // Otherwise we wait for the specific PID
    let pid: WasiProcessId = pid.into();

    // Only a child can be waited for. It stays one until its end is told:
    // another thread may wait for it too, and a signal may end this wait.
    let parent = ctx.data().process.clone();
    let child = parent
        .lock()
        .children
        .iter()
        .find(|c| c.pid == pid)
        .cloned();
    let Some(child) = child else {
        trace!(ret_id = pid.raw(), "not a child");
        return ret_result(ctx, JoinStatusResult::Err(Errno::Child));
    };
    let reap = move |result| match parent.reap(pid, result) {
        Ok(exit_code) => JoinStatusResult::Exited(pid, exit_code),
        Err(errno) => JoinStatusResult::Err(errno),
    };

    if flags.contains(JoinFlags::NON_BLOCKING) {
        let status = child.try_join().map_or(JoinStatusResult::Running, reap);
        return ret_result(ctx, status);
    }

    let res = __asyncify_with_deep_sleep::<M, _, _>(
        ctx,
        AfterHandler::InterruptUnlessRestart,
        async move {
            let result = child.join().await;
            tracing::trace!(?result, "triggered child join");
            reap(result)
        },
    )?;
    match res {
        AsyncifyAction::Finish(ctx, result) => ret_result(ctx, result),
        // A signal handler ran first: waitpid gives EINTR and reaps nothing.
        AsyncifyAction::Interrupted(_) => Ok(Errno::Intr),
        AsyncifyAction::Unwind => Ok(Errno::Success),
    }
}

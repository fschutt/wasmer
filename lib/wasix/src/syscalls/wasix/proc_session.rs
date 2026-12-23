use super::*;
use crate::os::task::process_group::{set_process_group, set_session};
use crate::syscalls::*;

/// ### `proc_setsid()`
/// Starts a new session and process group led by the caller, as `setsid`:
/// both get the caller's pid, which is written to `ret_sid`. EPERM when the
/// caller already leads a process group. There is no controlling terminal
/// to give up.
#[instrument(level = "trace", skip_all, ret)]
pub fn proc_setsid<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    ret_sid: WasmPtr<Pid, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let env = ctx.data();
    let sid = wasi_try_ok!(set_session(&env.control_plane, &env.process));
    let memory = unsafe { env.memory_view(&ctx) };
    wasi_try_mem_ok!(ret_sid.write(&memory, sid.raw() as Pid));
    Ok(Errno::Success)
}

/// ### `proc_getsid()`
/// The session of process `pid` (0: the caller), as `getsid`. ESRCH for an
/// unknown pid.
#[instrument(level = "trace", skip_all, fields(pid), ret)]
pub fn proc_getsid<M: MemorySize>(
    ctx: FunctionEnvMut<'_, WasiEnv>,
    pid: Pid,
    ret_sid: WasmPtr<Pid, M>,
) -> Errno {
    group_or_session_of(ctx, pid, ret_sid, |(_, sid)| sid)
}

/// ### `proc_getpgid()`
/// The process group of process `pid` (0: the caller), as `getpgid`. ESRCH
/// for an unknown pid.
#[instrument(level = "trace", skip_all, fields(pid), ret)]
pub fn proc_getpgid<M: MemorySize>(
    ctx: FunctionEnvMut<'_, WasiEnv>,
    pid: Pid,
    ret_pgid: WasmPtr<Pid, M>,
) -> Errno {
    group_or_session_of(ctx, pid, ret_pgid, |(pgid, _)| pgid)
}

fn group_or_session_of<M: MemorySize>(
    ctx: FunctionEnvMut<'_, WasiEnv>,
    pid: Pid,
    ret: WasmPtr<Pid, M>,
    pick: fn((WasiProcessId, WasiProcessId)) -> WasiProcessId,
) -> Errno {
    let env = ctx.data();
    let process = if pid == 0 {
        env.process.clone()
    } else {
        match env.control_plane.get_process(WasiProcessId::from(pid)) {
            Some(process) => process,
            None => return Errno::Srch,
        }
    };
    let id = pick(process.group_and_session());
    let memory = unsafe { env.memory_view(&ctx) };
    wasi_try_mem!(ret.write(&memory, id.raw() as Pid));
    Errno::Success
}

/// ### `proc_setpgid()`
/// Moves process `pid` (0: the caller) into process group `pgid` (0: a new
/// group with the id `pid`), as `setpgid`. The target is the caller or one of
/// its children in its session that has not exec'd yet (EACCES), and not a
/// session leader (EPERM); an existing group must be in the caller's session
/// (EPERM). EINVAL for a negative `pgid`, ESRCH for any other process.
#[instrument(level = "trace", skip_all, fields(pid, pgid), ret)]
pub fn proc_setpgid(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    pid: Pid,
    pgid: Pid,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let env = ctx.data();
    wasi_try_ok!(set_process_group(
        &env.control_plane,
        &env.process,
        pid,
        pgid
    ));
    Ok(Errno::Success)
}

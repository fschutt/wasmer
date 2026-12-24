use wasmer_wasix_types::wasi::ProcSpawnAttrs;

use super::*;
use crate::syscalls::*;

/// ### `proc_spawn4()`
/// `proc_spawn3`, plus `attrs`: what posix_spawn's attributes ask of the
/// child before its first instruction, so the parent need not race it.
/// `attrs` may be null (as `proc_spawn3`). A null `envs` inherits the
/// environment, and an empty list is an empty environment.
///
/// - `SETPGROUP`: the child joins process group `pgroup` (0: a new group
///   with the child's pid); an existing group must be in the caller's
///   session (EPERM).
/// - `SETSID`: the child leads a new session and group.
/// - `RESETIDS`: the child's effective ids become its real ids.
///
/// `SETPGROUP` with `SETSID`, unknown flag bits or a non-zero `reserved`:
/// EINVAL.
#[instrument(
    level = "trace",
    skip_all,
    fields(name = field::Empty, full_path = field::Empty, pid = field::Empty, tid = field::Empty, %args_len),
    ret)]
#[allow(clippy::too_many_arguments)]
pub fn proc_spawn4<M: MemorySize>(
    ctx: FunctionEnvMut<'_, WasiEnv>,
    name: WasmPtr<u8, M>,
    name_len: M::Offset,
    args: WasmPtr<WasmPtr<u8, M>, M>,
    args_len: M::Offset,
    envs: WasmPtr<WasmPtr<u8, M>, M>,
    envs_len: M::Offset,
    fd_ops: WasmPtr<ProcSpawnFdOp<M>, M>,
    fd_ops_len: M::Offset,
    signal_actions: WasmPtr<SignalDisposition, M>,
    signal_actions_len: M::Offset,
    search_path: Bool,
    path: WasmPtr<u8, M>,
    path_len: M::Offset,
    attrs: WasmPtr<ProcSpawnAttrs, M>,
    ret: WasmPtr<Pid, M>,
) -> Result<Errno, WasiError> {
    let attrs = if attrs.is_null() {
        None
    } else {
        let memory = unsafe { ctx.data().memory_view(&ctx) };
        Some(wasi_try_mem_ok!(attrs.read(&memory)))
    };
    proc_spawn_syscall(
        ctx,
        name,
        name_len,
        args,
        args_len,
        envs,
        envs_len,
        fd_ops,
        fd_ops_len,
        signal_actions,
        signal_actions_len,
        search_path,
        path,
        path_len,
        SpawnCall::Spawn4(attrs),
        ret,
    )
}

/// EINVAL for attributes that make no sense, EPERM for a group the child may
/// not join; checked before the child exists.
pub(crate) fn check_spawn_attrs(env: &WasiEnv, attrs: &ProcSpawnAttrs) -> Result<(), Errno> {
    let known = ProcSpawnAttrs::SETPGROUP | ProcSpawnAttrs::SETSID | ProcSpawnAttrs::RESETIDS;
    let both = ProcSpawnAttrs::SETPGROUP | ProcSpawnAttrs::SETSID;
    if attrs.flags & !known != 0 || attrs.reserved != 0 || attrs.flags & both == both {
        return Err(Errno::Inval);
    }
    if attrs.flags & ProcSpawnAttrs::SETPGROUP != 0 && attrs.pgroup != 0 {
        let (_, sid) = env.process.group_and_session();
        let group = WasiProcessId::from(attrs.pgroup);
        if !env
            .control_plane
            .group_members(group)
            .iter()
            .any(|p| p.group_and_session().1 == sid)
        {
            return Err(Errno::Perm);
        }
    }
    Ok(())
}

/// Puts a new child, not yet started, where `attrs` asks.
pub(crate) fn apply_spawn_attrs(child: &WasiEnv, attrs: &ProcSpawnAttrs) {
    let pid = child.process.pid();
    if attrs.flags & ProcSpawnAttrs::SETSID != 0 {
        let mut inner = child.process.lock();
        inner.pgid = pid;
        inner.sid = pid;
    }
    if attrs.flags & ProcSpawnAttrs::SETPGROUP != 0 {
        child.process.lock().pgid = if attrs.pgroup == 0 {
            pid
        } else {
            WasiProcessId::from(attrs.pgroup)
        };
    }
    if attrs.flags & ProcSpawnAttrs::RESETIDS != 0 {
        let mut creds = child.state.credentials.lock().unwrap();
        creds.euid = creds.uid;
        creds.egid = creds.gid;
    }
}

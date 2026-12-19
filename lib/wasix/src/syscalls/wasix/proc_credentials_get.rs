use wasmer_wasix_types::wasi::Credentials;

use super::*;
use crate::syscalls::*;

/// ### `proc_credentials_get()`
/// The user and group the process runs as: what `getresuid` and
/// `getresgid` answer. An instance runs as 1000:1000 unless it was started
/// as another user (0 only when asked for); children inherit the ids, and
/// `proc_credentials_set` changes them.
///
/// Output:
/// - `Credentials *ret`
///   Where uid, gid, euid, egid, suid and sgid will be written
#[instrument(level = "trace", skip_all, ret)]
pub fn proc_credentials_get<M: MemorySize>(
    ctx: FunctionEnvMut<'_, WasiEnv>,
    ret: WasmPtr<Credentials, M>,
) -> Errno {
    let env = ctx.data();
    let (memory, state) = unsafe { env.get_memory_and_wasi_state(&ctx, 0) };
    wasi_try_mem!(ret.deref(&memory).write(state.credentials()));
    Errno::Success
}

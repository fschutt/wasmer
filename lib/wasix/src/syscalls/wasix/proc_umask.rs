use super::*;
use crate::syscalls::*;

/// The bits that a mask can have.
const ALL_BITS: u32 = 0o777;

/// ### `proc_umask()`
/// Sets the file mode creation mask of the process and returns the one before. The
/// mask is of the process and not of its program: a fork copies it, and a program that
/// is started keeps it. The libc takes it from the modes that it asks for; the engine
/// only holds it.
///
/// Inputs:
/// - `u32 mask`: the new mask, or a number above 0o777 to ask for the mask only
///
/// Outputs:
/// - `u32 *old`
#[instrument(level = "trace", skip_all, fields(%mask, old = field::Empty), ret)]
pub fn proc_umask<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    mask: u32,
    ret_old: WasmPtr<u32, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let env = ctx.data();
    let old = if mask > ALL_BITS {
        env.state.umask.load(Ordering::SeqCst)
    } else {
        env.state.umask.swap(mask, Ordering::SeqCst)
    };
    Span::current().record("old", old);
    let memory = unsafe { env.memory_view(&ctx) };
    wasi_try_mem_ok!(ret_old.write(&memory, old));
    Ok(Errno::Success)
}

use super::*;
use crate::syscalls::*;

/// ### `thread_stack()`
/// The call stack of the calling thread: the bytes that are left and all of
/// them. This is the stack of the engine, which holds the calls and the
/// locals. The one in the memory of the program holds only what has an
/// address, so a recursion can end the first one with the second one empty,
/// and that is a trap. A program that wants to end a deep recursion itself
/// asks here.
///
/// ## Errors
/// `Notsup` where the engine does not know.
pub fn thread_stack<M: MemorySize>(
    ctx: FunctionEnvMut<'_, WasiEnv>,
    ret_left: WasmPtr<u64, M>,
    ret_size: WasmPtr<u64, M>,
) -> Errno {
    #[cfg(feature = "sys")]
    if let Some(stack) = wasmer::sys::vm::wasm_stack() {
        let memory = unsafe { ctx.data().memory_view(&ctx) };
        wasi_try_mem!(ret_left.write(&memory, stack.left as u64));
        wasi_try_mem!(ret_size.write(&memory, stack.size as u64));
        return Errno::Success;
    }
    let _ = (ctx, ret_left, ret_size);
    Errno::Notsup
}

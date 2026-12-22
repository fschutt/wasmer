/// ### `thread_stack_left()`
/// The bytes that are left of the call stack of the calling thread, or -1
/// where the engine does not know.
///
/// This is the stack of the engine, which holds the calls and the locals. The
/// one in the memory of the program holds only what has an address, so a
/// recursion can end the first one with the second one empty, and that is a
/// trap. A program that wants to end a deep recursion itself asks here, and it
/// asks often: the answer is the result, and nothing else happens.
pub fn thread_stack_left() -> i64 {
    #[cfg(feature = "sys")]
    if let Some(stack) = wasmer::sys::vm::wasm_stack() {
        return stack.left as i64;
    }
    -1
}

/// ### `thread_stack_size()`
/// All bytes of the call stack of the calling thread, or -1.
pub fn thread_stack_size() -> i64 {
    #[cfg(feature = "sys")]
    if let Some(stack) = wasmer::sys::vm::wasm_stack() {
        return stack.size as i64;
    }
    -1
}

//! How this program ends while guests may still run.

/// Ends the process with `code`, and nothing else happens in it.
///
/// `std::process::exit` runs the exit handlers and the destructors of C++ (V8, the tables of N-API) while the threads of guests
/// still use what these destroy: a double free, and an exit code of its own instead of the guest's. This process has nothing to
/// clean up that the system doesn't: what is written is written, and the caller flushes what it printed.
pub(crate) fn leave(code: i32) -> ! {
    // SAFETY: _exit(2) doesn't return and touches no memory of this process.
    #[cfg(unix)]
    unsafe {
        libc::_exit(code)
    }
    // Windows ends all other threads before it runs anything.
    #[cfg(not(unix))]
    std::process::exit(code)
}

#[cfg(all(test, unix))]
#[path = "leave_test.rs"]
mod tests;

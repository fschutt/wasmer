#[cfg(unix)]
use crate::engine::unwind::EXIT_CALLED;
#[cfg(unix)]
use std::sync::atomic::Ordering;

use super::frame_info::{FRAME_INFO, GlobalFrameInfo};
use backtrace::Backtrace;
use wasmer_types::{FrameInfo, TrapCode};
use wasmer_vm::Trap;

/// Given a `Trap`, this function returns the Wasm trace and the trap code.
pub fn get_trace_and_trapcode(trap: &Trap) -> (Vec<FrameInfo>, Option<TrapCode>) {
    #[cfg(unix)]
    // If the exit is called, we can't access the back-trace information any longer (#5877).
    // The trap code is kept where the trap carries it: a thread that the end of its process
    // interrupts (a libcall trap with `HostInterrupt`) must still read as interrupted, or the
    // caller reports it as a failed thread ("RuntimeError: lib").
    if EXIT_CALLED.load(Ordering::SeqCst) {
        return (Vec::new(), trap_code_without_frame_info(trap));
    }

    let info = FRAME_INFO.read().unwrap();
    match &trap {
        // A user error
        Trap::User(_err) => (wasm_trace(&info, None, &Backtrace::new_unresolved()), None),
        // A trap caused by the VM being Out of Memory
        Trap::OOM { backtrace } => (wasm_trace(&info, None, backtrace), None),
        // A trap caused by an error on the generated machine code for a Wasm function
        Trap::Wasm {
            pc,
            signal_trap,
            backtrace,
        } => {
            let trap_code = match signal_trap {
                // The host stopped the code. It may have been at an instruction that
                // can trap itself, and that is not what happened.
                Some(TrapCode::HostInterrupt) => TrapCode::HostInterrupt,
                _ => info
                    .lookup_trap_info(*pc)
                    .map_or(signal_trap.unwrap_or(TrapCode::StackOverflow), |info| {
                        info.trap_code
                    }),
            };

            (wasm_trace(&info, Some(*pc), backtrace), Some(trap_code))
        }
        // A trap triggered manually from the Wasmer runtime
        Trap::Lib {
            trap_code,
            backtrace,
        } => (wasm_trace(&info, None, backtrace), Some(*trap_code)),
        // An uncaught exception
        Trap::UncaughtException { backtrace, .. } => (
            wasm_trace(&info, None, backtrace),
            Some(TrapCode::UncaughtException),
        ),
    }
}

/// The trap code of a trap that carries one, read without the frame info (which may be gone
/// at exit). A Wasm trap at a code address needs the frame info and gives its signal trap only.
#[cfg(unix)]
fn trap_code_without_frame_info(trap: &Trap) -> Option<TrapCode> {
    match trap {
        Trap::Lib { trap_code, .. } => Some(*trap_code),
        Trap::UncaughtException { .. } => Some(TrapCode::UncaughtException),
        Trap::Wasm { signal_trap, .. } => *signal_trap,
        Trap::User(_) | Trap::OOM { .. } => None,
    }
}

/// Captures the current Wasm stack trace. Only useful when
/// there are active Wasm frames on the stack, such as in
/// libcalls or imported functions.
pub fn wasm_trace_from_current_stack() -> Vec<FrameInfo> {
    let info = FRAME_INFO.read().unwrap();
    let backtrace = Backtrace::new_unresolved();
    wasm_trace(&info, None, &backtrace)
}

fn wasm_trace(
    info: &GlobalFrameInfo,
    trap_pc: Option<usize>,
    backtrace: &Backtrace,
) -> Vec<FrameInfo> {
    // Let's construct the trace
    backtrace
        .frames()
        .iter()
        .filter_map(|frame| {
            let pc = frame.ip() as usize;
            if pc == 0 {
                None
            } else {
                // Note that we need to be careful about the pc we pass in here to
                // lookup frame information. This program counter is used to
                // translate back to an original source location in the origin wasm
                // module. If this pc is the exact pc that the trap happened at,
                // then we look up that pc precisely. Otherwise backtrace
                // information typically points at the pc *after* the call
                // instruction (because otherwise it's likely a call instruction on
                // the stack). In that case we want to lookup information for the
                // previous instruction (the call instruction) so we subtract one as
                // the lookup.
                let pc_to_lookup = if Some(pc) == trap_pc { pc } else { pc - 1 };
                Some(pc_to_lookup)
            }
        })
        .filter_map(|pc| info.lookup_frame_info(pc))
        .collect::<Vec<_>>()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// After exit() started, a libcall trap still gives its trap code, so a thread that the end
    /// of its process interrupts is not reported as a failure. The flag is global; the test sets
    /// it back.
    #[test]
    fn trap_code_survives_exit() {
        EXIT_CALLED.store(true, Ordering::SeqCst);
        let (trace, code) = get_trace_and_trapcode(&Trap::lib(TrapCode::HostInterrupt));
        let (_, unreachable) = get_trace_and_trapcode(&Trap::lib(TrapCode::UnreachableCodeReached));
        EXIT_CALLED.store(false, Ordering::SeqCst);
        assert!(trace.is_empty());
        assert_eq!(code, Some(TrapCode::HostInterrupt));
        assert_eq!(unreachable, Some(TrapCode::UnreachableCodeReached));
    }
}

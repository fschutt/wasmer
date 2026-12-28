use tracing::debug;
use wasmer::WasmRef;

use windows_sys::Win32::{
    Foundation::{FILETIME, HANDLE},
    System::{
        Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
        Threading::{GetCurrentProcess, GetCurrentThread, GetProcessTimes, GetThreadTimes},
    },
};

use crate::syscalls::types::wasi::{self, Timestamp};

fn ticks_in_a_second() -> i64 {
    let mut ticks = 0;
    // SAFETY: the pointer is to a local value.
    unsafe { QueryPerformanceFrequency(&raw mut ticks) };
    ticks
}

type Times = unsafe extern "system" fn(
    HANDLE,
    *mut FILETIME,
    *mut FILETIME,
    *mut FILETIME,
    *mut FILETIME,
) -> i32;

/// The nanoseconds that a process or a thread computed, in the kernel and outside of it.
///
/// # Safety
///
/// `whose` is a handle that `ask` takes.
unsafe fn computed(ask: Times, whose: HANDLE) -> Result<u64, wasi::Errno> {
    let [mut begun, mut ended, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the pointers are to local values.
    let told = unsafe {
        ask(
            whose,
            &raw mut begun,
            &raw mut ended,
            &raw mut kernel,
            &raw mut user,
        )
    };
    if told == 0 {
        return Err(wasi::Errno::Io);
    }
    let steps =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    Ok((steps(kernel) + steps(user)) * 100)
}

pub fn platform_clock_res_get(
    clock_id: wasi::Snapshot0Clockid,
    resolution: WasmRef<Timestamp>,
) -> Result<i64, wasi::Errno> {
    let resolution_val = match clock_id {
        wasi::Snapshot0Clockid::Monotonic => 1_000_000_000_i64 / ticks_in_a_second().max(1),
        // The clock of Windows counts in steps of 100 ns.
        wasi::Snapshot0Clockid::Realtime
        | wasi::Snapshot0Clockid::ProcessCputimeId
        | wasi::Snapshot0Clockid::ThreadCputimeId => 100,
        _ => return Err(wasi::Errno::Inval),
    };
    Ok(resolution_val)
}

pub fn platform_clock_time_get(
    clock_id: wasi::Snapshot0Clockid,
    precision: Timestamp,
) -> Result<i64, wasi::Errno> {
    let nanos = match clock_id {
        wasi::Snapshot0Clockid::Monotonic => {
            let mut ticks = 0;
            // SAFETY: the pointer is to a local value. The call does not fail on any Windows that
            // this runs on.
            unsafe { QueryPerformanceCounter(&raw mut ticks) };
            let nanos = i128::from(ticks) * 1_000_000_000 / i128::from(ticks_in_a_second().max(1));
            nanos as u64
        }
        wasi::Snapshot0Clockid::Realtime => {
            let duration = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| {
                    debug!("Error in wasi::platform_clock_time_get: {:?}", e);
                    wasi::Errno::Io
                })?;
            duration.as_nanos() as u64
        }
        // SAFETY: both handles always stand for the caller and need no closing.
        wasi::Snapshot0Clockid::ProcessCputimeId => unsafe {
            computed(GetProcessTimes, GetCurrentProcess())?
        },
        wasi::Snapshot0Clockid::ThreadCputimeId => unsafe {
            computed(GetThreadTimes, GetCurrentThread())?
        },
        _ => return Err(wasi::Errno::Inval),
    };
    Ok(nanos as i64)
}

//! The last filter of system calls, set by the engine itself.
//!
//! A runner locks the engine before it starts, and that lock has to allow what a start needs, for example the calls that
//! make the threads of the runtime. The engine reads the module of a stranger after its start. From then on it needs
//! fewer calls, so the runner hands over a second, narrower filter, and the engine sets it before it reads the first byte
//! of the module.

use std::{io, sync::Arc};

use super::handed::read_handed;

/// The size of one instruction (`struct sock_filter`), and how many the kernel takes at most (`BPF_MAXINSNS`).
const INSTRUCTION: usize = size_of::<libc::sock_filter>();
const MOST_INSTRUCTIONS: usize = 4096;

/// A program of the kernel's filter of system calls (seccomp): instructions of 8 bytes, in the byte order of this machine.
#[derive(Clone, Debug)]
pub struct LastFilter(Arc<[u8]>);

/// Why the filter does not stand for every thread of the engine.
#[derive(thiserror::Error, Debug)]
pub enum FilterNotSet {
    #[error("the kernel refused the filter")]
    Refused(#[source] io::Error),
    #[error("thread {0} has a filter of its own, so the filter was set for no thread")]
    ThreadLeftOut(libc::c_long),
}

impl LastFilter {
    /// Reads the filter from the handle with this number.
    pub fn from_handle(number: &str) -> Result<Self, String> {
        Self::from_bytes(&read_handed(number, MOST_INSTRUCTIONS * INSTRUCTION)?)
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.is_empty() {
            return Err("the filter is empty".to_owned());
        }
        if !bytes.len().is_multiple_of(INSTRUCTION) {
            let length = bytes.len();
            return Err(format!(
                "the filter is cut off: {length} bytes, and each instruction has {INSTRUCTION}"
            ));
        }
        Ok(Self(bytes.into()))
    }

    /// Sets the filter for all threads that there are; later ones get it from the thread that starts them.
    ///
    /// The process has to have the flag "no new privileges" already, as every process of a runner has.
    pub fn set(&self) -> Result<(), FilterNotSet> {
        let instructions: Vec<libc::sock_filter> = self
            .0
            .chunks_exact(INSTRUCTION)
            .map(|bytes| libc::sock_filter {
                code: u16::from_ne_bytes([bytes[0], bytes[1]]),
                jt: bytes[2],
                jf: bytes[3],
                k: u32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            })
            .collect();
        let program = libc::sock_fprog {
            len: instructions.len() as libc::c_ushort,
            filter: instructions.as_ptr().cast_mut(),
        };
        // SAFETY: the kernel only reads the program, and `instructions` lives until the call has returned.
        let answer = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER as libc::c_ulong,
                libc::SECCOMP_FILTER_FLAG_TSYNC,
                &program as *const libc::sock_fprog,
            )
        };
        // With the flag for all threads a failure can also be a positive number: the thread that could not take the filter.
        match answer {
            0 => Ok(()),
            thread @ 1.. => Err(FilterNotSet::ThreadLeftOut(thread)),
            _ => Err(FilterNotSet::Refused(io::Error::last_os_error())),
        }
    }
}

#[cfg(test)]
#[path = "last_filter_test.rs"]
mod tests;

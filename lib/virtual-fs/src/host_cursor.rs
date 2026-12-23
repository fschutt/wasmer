//! Where an open regular file of the host stands.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

/// Where a regular file stands: the byte at which its next read or write starts.
///
/// A descriptor of the host has such a place of its own, and to move it is a call of the
/// system. A file that is moved by nobody else keeps its place here instead and names it with
/// each read and write (`pread`, `pwrite`), so to seek is to change a number.
#[derive(Debug)]
pub(crate) enum Cursor {
    /// The file was opened here, and nobody else moves its descriptor.
    Own(u64),
    /// The descriptor was given to us. Others can hold and move it, so its place counts.
    Host,
}

impl Cursor {
    pub(crate) fn read(&mut self, mut file: &File, into: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Own(at) => {
                let count = retry_interrupted(|| read_at(file, into, *at))?;
                *at += count as u64;
                Ok(count)
            }
            Self::Host => retry_interrupted(|| file.read(into)),
        }
    }

    /// `appends` says that the host puts every write of `file` at the end of it.
    pub(crate) fn write(
        &mut self,
        mut file: &File,
        from: &[u8],
        appends: bool,
    ) -> io::Result<usize> {
        match self {
            Self::Own(at) if !appends => {
                let count = retry_interrupted(|| write_at(file, from, *at))?;
                *at += count as u64;
                Ok(count)
            }
            Self::Own(at) => {
                let count = retry_interrupted(|| file.write(from))?;
                // A write of nothing goes nowhere, and what is written is written.
                if count > 0 {
                    *at = file.stream_position().unwrap_or(*at + count as u64);
                }
                Ok(count)
            }
            Self::Host => retry_interrupted(|| file.write(from)),
        }
    }

    /// As [`Self::write`]. The slices go to the file in one write.
    pub(crate) fn write_vectored(
        &mut self,
        mut file: &File,
        from: &[io::IoSlice<'_>],
        appends: bool,
    ) -> io::Result<usize> {
        if let Self::Own(at) = self
            && !appends
        {
            file.seek(SeekFrom::Start(*at))?;
        }
        let count = retry_interrupted(|| file.write_vectored(from))?;
        if let Self::Own(at) = self
            && count > 0
        {
            *at = file.stream_position().unwrap_or(*at + count as u64);
        }
        Ok(count)
    }

    pub(crate) fn seek(&mut self, mut file: &File, to: SeekFrom) -> io::Result<()> {
        match self {
            Self::Own(at) => {
                let to = match to {
                    SeekFrom::Start(to) => Some(to),
                    SeekFrom::Current(by) => at.checked_add_signed(by),
                    SeekFrom::End(_) => Some(file.seek(to)?),
                };
                // The system counts the bytes of a file in 63 bits.
                *at = to
                    .filter(|to| i64::try_from(*to).is_ok())
                    .ok_or(io::ErrorKind::InvalidInput)?;
                Ok(())
            }
            Self::Host => file.seek(to).map(drop),
        }
    }

    pub(crate) fn position(&self, mut file: &File) -> io::Result<u64> {
        match self {
            Self::Own(at) => Ok(*at),
            Self::Host => file.stream_position(),
        }
    }
}

/// Runs `op` again while it is interrupted by a signal.
fn retry_interrupted<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match op() {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

#[cfg(unix)]
fn read_at(file: &File, into: &mut [u8], at: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, into, at)
}

#[cfg(windows)]
fn read_at(file: &File, into: &mut [u8], at: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, into, at)
}

#[cfg(unix)]
fn write_at(file: &File, from: &[u8], at: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, from, at)
}

#[cfg(windows)]
fn write_at(file: &File, from: &[u8], at: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, from, at)
}

#[cfg(test)]
#[path = "host_cursor_test.rs"]
mod tests;

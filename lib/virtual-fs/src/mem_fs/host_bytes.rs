//! The bytes of an in-memory file, held by the host.
//!
//! A file that a program maps shared (`mmap(MAP_SHARED)`, `shm_open`) has to
//! show its bytes in two places at once: in the memory of every program that
//! maps it, and to `read`, `write` and `ftruncate`. So at the first mapping
//! its bytes move into an object of the host that has no name: a memfd on
//! Linux, an unlinked temporary file elsewhere. Only this file system knows
//! it, and it goes with the file.
//!
//! A file with a long hole is there too: the object takes memory only for the
//! pages that were written.

use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;

use crate::limiter::DynFsMemoryLimiter;

/// Runs of zeros of this length are not written: the object stays sparse. Its
/// size is a multiple of it, as a program maps whole pages of 64 KiB.
const CHUNK: usize = 64 * 1024;

#[derive(Debug)]
pub(super) struct HostBytes {
    file: File,
    /// The bytes of the file.
    len: usize,
    /// The bytes of the object. They only grow: a page that a program has
    /// mapped is always there, so that a file cut short cannot make an access
    /// fault. What lies behind the end of the file is zero.
    size: usize,
    limiter: Option<DynFsMemoryLimiter>,
}

impl HostBytes {
    /// A new object with a copy of `bytes`.
    pub(super) fn new(bytes: &[u8], limiter: Option<DynFsMemoryLimiter>) -> io::Result<Self> {
        let mut host = Self {
            file: nameless_file()?,
            len: 0,
            size: 0,
            limiter,
        };
        host.set_len(bytes.len())?;
        for (at, chunk) in bytes.chunks(CHUNK).enumerate() {
            if chunk.iter().any(|&b| b != 0) {
                host.file.write_all_at(chunk, (at * CHUNK) as u64)?;
            }
        }
        Ok(host)
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    /// Resize the object; new bytes read as zero.
    pub(super) fn set_len(&mut self, len: usize) -> io::Result<()> {
        if len > self.len
            && let Some(limiter) = &self.limiter
        {
            limiter.on_grow(len - self.len).map_err(io::Error::from)?;
        }
        if let Err(err) = self.fit(len) {
            if len > self.len
                && let Some(limiter) = &self.limiter
            {
                limiter.on_shrink(len - self.len);
            }
            return Err(err);
        }
        if len < self.len
            && let Some(limiter) = &self.limiter
        {
            limiter.on_shrink(self.len - len);
        }
        self.len = len;
        Ok(())
    }

    /// Make room for `len` bytes, or make what lies behind them zero.
    fn fit(&mut self, len: usize) -> io::Result<()> {
        if len > self.size {
            let size = len
                .checked_next_multiple_of(CHUNK)
                .filter(|size| i64::try_from(*size).is_ok())
                .ok_or(io::ErrorKind::StorageFull)?;
            self.file.set_len(size as u64)?;
            self.size = size;
        } else if len < self.len {
            self.zero(len, self.len)?;
        }
        Ok(())
    }

    fn zero(&self, from: usize, to: usize) -> io::Result<()> {
        #[cfg(target_vendor = "apple")]
        {
            // Only whole blocks can be taken out of a file here.
            const BLOCK: usize = 4096;
            let (first, last) = (from.next_multiple_of(BLOCK), to / BLOCK * BLOCK);
            if first < last && self.punch(first, last) {
                self.write_zeros(from, first)?;
                return self.write_zeros(last, to);
            }
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: the call changes the bytes of the object only.
            let done = unsafe {
                libc::fallocate(
                    self.file.as_raw_fd(),
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    from as libc::off_t,
                    (to - from) as libc::off_t,
                )
            };
            if done == 0 {
                return Ok(());
            }
        }
        self.write_zeros(from, to)
    }

    /// Take whole blocks out of the file; they read as zero then.
    #[cfg(target_vendor = "apple")]
    fn punch(&self, from: usize, to: usize) -> bool {
        use std::os::fd::AsRawFd;
        let hole = libc::fpunchhole_t {
            fp_flags: 0,
            reserved: 0,
            fp_offset: from as libc::off_t,
            fp_length: (to - from) as libc::off_t,
        };
        // SAFETY: the call reads `hole` and changes the bytes of the object only.
        unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_PUNCHHOLE, &hole) == 0 }
    }

    fn write_zeros(&self, from: usize, to: usize) -> io::Result<()> {
        let zeros = vec![0u8; CHUNK.min(to - from)];
        let mut at = from;
        while at < to {
            let part = zeros.len().min(to - at);
            self.file.write_all_at(&zeros[..part], at as u64)?;
            at += part;
        }
        Ok(())
    }

    /// Read at `at`, at most to the end of the file.
    pub(super) fn read_at(&self, buf: &mut [u8], at: usize) -> io::Result<usize> {
        let want = self.len.saturating_sub(at).min(buf.len());
        self.file.read_exact_at(&mut buf[..want], at as u64)?;
        Ok(want)
    }

    /// Write all of `buf` at `at`; the file grows as needed.
    pub(super) fn write_at(&mut self, buf: &[u8], at: usize) -> io::Result<()> {
        let end = at
            .checked_add(buf.len())
            .ok_or(io::ErrorKind::InvalidInput)?;
        if end > self.len {
            self.set_len(end)?;
        }
        self.file.write_all_at(buf, at as u64)
    }

    /// Another descriptor of the object, to map it.
    pub(super) fn descriptor(&self) -> io::Result<OwnedFd> {
        self.file.try_clone().map(Into::into)
    }
}

impl Drop for HostBytes {
    fn drop(&mut self) {
        if let Some(limiter) = &self.limiter {
            limiter.on_shrink(self.len);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn nameless_file() -> io::Result<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: the name is a C string; a new descriptor belongs to nobody else.
    unsafe {
        match libc::memfd_create(c"wasmer-file".as_ptr(), libc::MFD_CLOEXEC) {
            fd if fd < 0 => Err(io::Error::last_os_error()),
            fd => Ok(File::from_raw_fd(fd)),
        }
    }
}

/// A shared memory object of macOS takes neither `pread` nor a second
/// `ftruncate`, so a temporary file without a name does it there.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn nameless_file() -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = std::env::temp_dir();
    for _ in 0..16 {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|err| io::Error::other(err.to_string()))?;
        let path = dir.join(format!(".wasmer-{:032x}", u128::from_ne_bytes(nonce)));
        let made = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        match made {
            Ok(file) => {
                std::fs::remove_file(&path)?;
                return Ok(file);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

#[cfg(test)]
#[path = "host_bytes_test.rs"]
mod tests;

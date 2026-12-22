//! Limits of this process.

/// Raise the limit of open files to what the system lets this process have.
///
/// All programs of a run are one process of the host, and each of them opens
/// files as if it had the limit for itself: the 1024 that a shell hands on
/// are gone with a database and a few of its clients.
pub(crate) fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the call writes into `limit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    let most = limit.rlim_max.min(system_limit());
    if most <= limit.rlim_cur {
        return;
    }
    limit.rlim_cur = most;
    // SAFETY: the call reads `limit`. When it fails the old limit stays.
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
}

/// macOS gives "unlimited" as the hard limit and refuses it as a soft one.
#[cfg(target_vendor = "apple")]
fn system_limit() -> libc::rlim_t {
    let mut most: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&most);
    // SAFETY: the name is a C string, and the call writes at most `size` bytes.
    let done = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut most).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    match libc::rlim_t::try_from(most) {
        Ok(most) if done == 0 && most > 0 => most,
        _ => 10240, // OPEN_MAX
    }
}

#[cfg(not(target_vendor = "apple"))]
fn system_limit() -> libc::rlim_t {
    libc::RLIM_INFINITY
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_limit_is_what_the_system_allows() {
        super::raise_open_file_limit();
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        assert_eq!(limit.rlim_cur, limit.rlim_max.min(super::system_limit()));
    }
}

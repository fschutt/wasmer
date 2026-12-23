//! Paths that are clean as they are, so that nobody has to copy them.

use std::path::Path;

/// `path` without the `/` it begins with, when only names stand in it: no `.` and no
/// `..`, no empty name and no `/` at the end. The engine itself makes no others, and
/// each file system on the way of a call looks at the path again.
#[cfg(unix)]
pub(crate) fn plain(path: &Path) -> Option<&Path> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let bytes = path.as_os_str().as_bytes();
    let bytes = bytes.strip_prefix(b"/").unwrap_or(bytes);
    let is_plain = bytes.is_empty()
        || bytes
            .split(|byte| *byte == b'/')
            .all(|name| !matches!(name, b"" | b"." | b".."));
    is_plain.then(|| Path::new(OsStr::from_bytes(bytes)))
}

/// Elsewhere a path can have a prefix and other separators.
#[cfg(not(unix))]
pub(crate) fn plain(_path: &Path) -> Option<&Path> {
    None
}

#[cfg(all(test, unix))]
#[path = "plain_path_test.rs"]
mod tests;

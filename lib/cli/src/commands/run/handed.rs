//! Handles that the program which starts this one has opened for it. An option names each by its number.
//!
//! Example: a runner opens the list of imports, starts the engine with this file as handle 7 and says `--imports=7`. The
//! engine reads the list and never needs its path.

use std::{
    fs::File,
    io::Read,
    os::fd::{BorrowedFd, OwnedFd, RawFd},
};

/// How an argument that is often a path says that it is an open handle: `handle:5`.
pub const WORD: &str = "handle:";

/// The handle with this number, as one of our own. The number itself stays open, so two options may name the same one.
pub fn handed(number: &str) -> Result<OwnedFd, String> {
    let number: RawFd = number
        .parse()
        .map_err(|_| "this is the number of an open handle, for example 3".to_owned())?;
    if number <= 2 {
        return Err("0, 1 and 2 are the input and the output of the guest".to_owned());
    }
    // SAFETY: the borrowed handle is only copied, and for a number that is not open the system answers with an error.
    unsafe { BorrowedFd::borrow_raw(number) }
        .try_clone_to_owned()
        .map_err(|why| format!("this program was started without such a handle ({why})"))
}

/// Everything that can be read from the handle with this number, `most` bytes or less.
pub fn read_handed(number: &str, most: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    File::from(handed(number)?)
        .take(most as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|why| format!("it cannot be read ({why})"))?;
    if bytes.len() > most {
        return Err(format!("it has more than {most} bytes"));
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "handed_test.rs"]
mod tests;

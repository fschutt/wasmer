//! The sockets of a job's loopback on Windows, which has Unix sockets since
//! Windows 10 and Windows Server 2019. The standard library and `mio` have no
//! type for them there: they are the sockets of `mio` for TCP around them.

use std::{
    fs, io,
    os::windows::io::{AsRawSocket, BorrowedSocket},
    path::Path,
};

use virtual_mio::HandlerGuardState;

pub(super) use mio::net::TcpStream as Stream;

use super::Now;
use crate::Readiness;

/// `accept` of `mio` wants an address of the internet. So this is a stream to
/// `mio`, which reports a connection that waits as something to read.
pub(super) type Listener = mio::net::TcpStream;

pub(super) fn stream(socket: socket2::Socket) -> Stream {
    Stream::from_std(socket.into())
}

pub(super) fn listener(socket: socket2::Socket) -> Listener {
    Listener::from_std(socket.into())
}

pub(super) fn accept(listener: &Listener) -> io::Result<Stream> {
    // so that `mio` tells of the next one when there is none now
    listener.try_io(|| {
        // SAFETY: the socket is open while `listener` lives.
        let socket = unsafe { BorrowedSocket::borrow_raw(listener.as_raw_socket()) };
        let (one, _) = socket2::SockRef::from(&socket).accept()?;
        one.set_nonblocking(true)?;
        Ok(stream(one))
    })
}

/// Whoever starts the guest closes the folder: a list of rights has no short
/// form that could be compared here.
pub(super) fn is_private(_: &Path, _: &fs::Metadata) -> bool {
    true
}

/// A socket is a file with a mark of its own there, which the standard library
/// does not name. A link is none.
pub(super) fn is_socket(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    !meta.is_dir()
        && !meta.is_symlink()
        && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Not known: a new registration tells it.
pub(super) fn readiness(_: &HandlerGuardState, _: &Stream, _: bool) -> Option<Readiness> {
    None
}

/// Whether the stream takes bytes now: what `mio` said last holds.
pub(super) fn now(_: &Stream) -> Now {
    Now::AsToldLast
}

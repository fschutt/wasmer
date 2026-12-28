//! The sockets of a job's loopback on Unix.

use std::{
    fs, io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::Path,
};

use virtual_mio::HandlerGuardState;

pub(super) use mio::net::{UnixListener as Listener, UnixStream as Stream};

use super::Now;
use crate::{
    Readiness,
    host::{poll_now, ready_with},
};

pub(super) fn stream(socket: socket2::Socket) -> Stream {
    Stream::from_std(socket.into())
}

pub(super) fn listener(socket: socket2::Socket) -> Listener {
    Listener::from_std(socket.into())
}

pub(super) fn accept(listener: &Listener) -> io::Result<Stream> {
    listener.accept().map(|(stream, _)| stream)
}

/// Whether the folder belongs to this user and is closed for every other one.
pub(super) fn is_private(_: &Path, meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid only reads the user of this process.
    let me = unsafe { libc::geteuid() };
    meta.uid() == me && meta.mode() & 0o077 == 0
}

pub(super) fn is_socket(meta: &fs::Metadata) -> bool {
    meta.file_type().is_socket()
}

pub(super) fn readiness(
    guard: &HandlerGuardState,
    source: &impl AsRawFd,
    taken: bool,
) -> Option<Readiness> {
    ready_with(guard, source.as_raw_fd(), taken)
}

/// Whether the stream takes bytes now.
pub(super) fn now(stream: &Stream) -> Now {
    match poll_now(stream.as_raw_fd(), libc::POLLOUT | libc::POLLHUP) {
        Some(now) if now & libc::POLLHUP != 0 => Now::Closed,
        Some(now) if now & libc::POLLOUT != 0 => Now::Writable,
        Some(_) | None => Now::Full,
    }
}

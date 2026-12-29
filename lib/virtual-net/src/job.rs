//! The loopback of a job: what several guests, each a program of its own on this machine, reach of each other on
//! `127.0.0.1` and `[::1]`.
//!
//! A port is a Unix socket in one folder, `FOLDER/5432`. A guest that listens on a port makes it, and a guest that connects
//! to the port takes it, so the guests of a folder see each other, and nobody else on the machine does: the folder has to
//! belong to this user and to be closed for every other one. Nothing of it is a port of the machine, and two jobs use the
//! same number side by side.
//!
//! It is a stream, as TCP is. The settings of a TCP socket that have no meaning here (`nodelay`, `keepalive`, the number of
//! hops) are kept and given back.

use std::{
    collections::VecDeque,
    fs,
    io::{self, Read, Write},
    mem::MaybeUninit,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Buf, BytesMut};
use mio::net::{UnixListener, UnixStream};
use virtual_mio::{
    HandlerGuardState, InterestGuard, InterestHandler, InterestType, Selector, state_as_waker_map,
};

use crate::{
    NetworkError, Readiness, Result, SocketStatus, VirtualConnectedSocket, VirtualIoSource, VirtualSocket,
    VirtualTcpBoundSocket, VirtualTcpListener, VirtualTcpSocket, host::{poll_now, ready_with},
    io_err_into_net_error,
};

/// The longest path of a folder: a Unix socket has a name of 104 bytes on a Mac and of 108 on Linux, and `/65535.6` is behind it.
const LONGEST_FOLDER: usize = 94;
/// The ports that a socket without one gets, and that a connection comes from.
const FIRST_FREE: u16 = 49_152;
const BACKLOG: i32 = 1024;
const PIECE: usize = 10_240;

/// The loopback in one folder.
#[derive(Debug, Clone)]
pub struct JobLoopback(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    folder: PathBuf,
    selector: Arc<Selector>,
    outgoing: Ports,
}

/// Gives the numbers of the ports from which connections come, one after the other.
#[derive(Debug, Default)]
pub(crate) struct Ports(AtomicU16);

impl Ports {
    pub(crate) fn next(&self) -> u16 {
        let step = self.0.fetch_add(1, Ordering::Relaxed);
        FIRST_FREE + (step.wrapping_add(std::process::id() as u16)) % (u16::MAX - FIRST_FREE)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.selector.shutdown();
    }
}

impl JobLoopback {
    /// `folder` is there already: it belongs to this user, and nobody else may look into it.
    pub fn new(folder: &Path) -> io::Result<JobLoopback> {
        let wrong = |why: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("{}: {why}", folder.display()));
        let meta = fs::symlink_metadata(folder)?;
        // SAFETY: geteuid only reads the user of this process.
        let me = unsafe { libc::geteuid() };
        if !folder.is_absolute() || !meta.is_dir() {
            return Err(wrong("it is no folder with its whole path"));
        }
        if meta.uid() != me || meta.mode() & 0o077 != 0 {
            return Err(wrong("another user may look into it"));
        }
        if folder.as_os_str().len() > LONGEST_FOLDER {
            return Err(wrong("the path is too long for a Unix socket in it"));
        }
        Ok(JobLoopback(Arc::new(Inner {
            folder: folder.to_path_buf(),
            selector: Selector::new(),
            outgoing: Ports::default(),
        })))
    }

    /// Whether an address is one of this loopback.
    pub fn has(ip: IpAddr) -> bool {
        let ip = plain(ip);
        ip.is_loopback() || ip.is_unspecified()
    }

    fn path(&self, ip: IpAddr, port: u16) -> PathBuf {
        let name = if ip.is_ipv4() { port.to_string() } else { format!("{port}.6") };
        self.0.folder.join(name)
    }

    fn free_port(&self) -> u16 {
        self.0.outgoing.next()
    }

    /// Takes a port, and one that is free for port 0.
    pub fn bind(&self, addr: SocketAddr) -> Result<JobBound> {
        let ip = plain(addr.ip());
        if !JobLoopback::has(ip) {
            return Err(NetworkError::AddressNotAvailable);
        }
        for _ in 0..(u16::MAX - FIRST_FREE) {
            let port = if addr.port() == 0 { self.free_port() } else { addr.port() };
            match Kept::bind(self.path(ip, port)) {
                Ok(socket) => {
                    return Ok(JobBound {
                        socket: Some(socket),
                        addr: SocketAddr::new(ip, port),
                        loopback: self.clone(),
                        ttl: 64,
                    });
                }
                Err(why) if why.kind() == io::ErrorKind::AddrInUse && addr.port() == 0 => {}
                Err(why) => return Err(io_err_into_net_error(why)),
            }
        }
        Err(NetworkError::AddressInUse)
    }

    /// Connects to a port. `WouldBlock`: so many wait there already that one more has no place.
    pub fn connect(&self, peer: SocketAddr) -> Result<JobStream> {
        let ip = plain(peer.ip());
        // a server that listens on all addresses of the other family takes this one too
        let other: IpAddr = if ip.is_ipv4() { Ipv6Addr::LOCALHOST.into() } else { Ipv4Addr::LOCALHOST.into() };
        let mut last = NetworkError::ConnectionRefused;
        for ip in [ip, other] {
            match connect_at(&self.path(ip, peer.port())) {
                Ok(stream) => {
                    let own = SocketAddr::new(local(peer.ip()), self.free_port());
                    return Ok(JobStream::new(self.0.selector.clone(), stream, own, SocketAddr::new(local(peer.ip()), peer.port())));
                }
                Err(why) if why.kind() == io::ErrorKind::WouldBlock => last = NetworkError::WouldBlock,
                // a Mac refuses when too many wait, where Linux says that one more has to wait
                Err(why)
                    if cfg!(target_os = "macos")
                        && why.kind() == io::ErrorKind::ConnectionRefused
                        && Kept::is_held(&self.path(ip, peer.port())) =>
                {
                    last = NetworkError::WouldBlock;
                }
                Err(why) if matches!(why.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {}
                Err(why) => return Err(io_err_into_net_error(why)),
            }
        }
        Err(last)
    }
}

/// `::ffff:127.0.0.1` is 127.0.0.1.
pub(crate) fn plain(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or(IpAddr::V6(ip), IpAddr::V4),
        ip => ip,
    }
}

/// The loopback address of the family of an address.
pub(crate) fn local(ip: IpAddr) -> IpAddr {
    if plain(ip).is_ipv4() { Ipv4Addr::LOCALHOST.into() } else { Ipv6Addr::LOCALHOST.into() }
}

fn unix_socket() -> io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

fn connect_at(path: &Path) -> io::Result<UnixStream> {
    let socket = unix_socket()?;
    socket.connect(&socket2::SockAddr::unix(path)?)?;
    Ok(UnixStream::from_std(socket.into()))
}

/// The place of a socket in the folder, held by a lock on a file beside it for as long as its owner lives.
#[derive(Debug)]
struct Kept {
    path: PathBuf,
    /// The lock ends with the program that has it, however it ends.
    lock: fs::File,
}

impl Kept {
    fn lock_of(path: &Path) -> PathBuf {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push("~");
        path.with_file_name(name)
    }

    /// Whether the guest that took the port is alive.
    fn is_held(path: &Path) -> bool {
        fs::OpenOptions::new()
            .write(true)
            .open(Kept::lock_of(path))
            .is_ok_and(|lock| matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)))
    }

    /// Makes a socket at the path. One that a guest left when it ended has no lock any more, and goes.
    fn bind(path: PathBuf) -> io::Result<(socket2::Socket, Kept)> {
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(Kept::lock_of(&path))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Err(io::ErrorKind::AddrInUse.into()),
            Err(fs::TryLockError::Error(why)) => return Err(why),
        }
        // a link here leads to a server of another folder, and that port is taken
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => return Err(io::ErrorKind::AddrInUse.into()),
            Err(_) => {}
        }
        let socket = unix_socket()?;
        socket.bind(&socket2::SockAddr::unix(&path)?)?;
        Ok((socket, Kept { path, lock }))
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = self.lock.unlock();
    }
}

/// A port that is taken and does not listen yet.
#[derive(Debug)]
pub struct JobBound {
    socket: Option<(socket2::Socket, Kept)>,
    addr: SocketAddr,
    loopback: JobLoopback,
    ttl: u32,
}

impl VirtualTcpBoundSocket for JobBound {
    fn addr_local(&self) -> Result<SocketAddr> {
        Ok(self.addr)
    }

    fn listen(&mut self) -> Result<Box<dyn VirtualTcpListener + Sync>> {
        let (socket, kept) = self.socket.take().ok_or(NetworkError::InvalidFd)?;
        socket.listen(BACKLOG).map_err(io_err_into_net_error)?;
        Ok(Box::new(JobListener {
            listener: UnixListener::from_std(socket.into()),
            _kept: kept,
            addr: self.addr,
            loopback: self.loopback.clone(),
            guard: HandlerGuardState::None,
            waiting: VecDeque::new(),
            ttl: 64,
        }))
    }

    fn connect(&mut self, peer: SocketAddr) -> Result<Box<dyn VirtualTcpSocket + Sync>> {
        if !JobLoopback::has(peer.ip()) {
            return Err(NetworkError::NetworkUnreachable);
        }
        let mut stream = self.loopback.connect(peer)?;
        self.socket = None;
        stream.own.set_port(self.addr.port());
        Ok(Box::new(stream))
    }

    fn set_ttl(&mut self, ttl: u32) -> Result<()> {
        self.ttl = ttl;
        Ok(())
    }

    fn ttl(&self) -> Result<u32> {
        Ok(self.ttl)
    }
}

/// A port that listens.
#[derive(Debug)]
pub struct JobListener {
    listener: UnixListener,
    _kept: Kept,
    addr: SocketAddr,
    loopback: JobLoopback,
    guard: HandlerGuardState,
    waiting: VecDeque<(Box<dyn VirtualTcpSocket + Sync>, SocketAddr)>,
    ttl: u8,
}

fn forget(guard: &mut HandlerGuardState, source: &mut dyn mio::event::Source) {
    match std::mem::replace(guard, HandlerGuardState::None) {
        HandlerGuardState::ExternalHandler(mut guard) | HandlerGuardState::WakerMap(mut guard, _) => {
            guard.unregister(source).ok();
        }
        HandlerGuardState::None => {}
    }
}

fn watch(
    guard: &mut HandlerGuardState,
    selector: &Arc<Selector>,
    source: &mut dyn mio::event::Source,
    mut handler: Box<dyn InterestHandler + Send + Sync>,
) -> Result<()> {
    if let HandlerGuardState::ExternalHandler(guard) = guard {
        match guard.replace_handler(handler) {
            Ok(()) => return Ok(()),
            Err(back) => handler = back,
        }
        guard.unregister(source).ok();
    }
    let both = mio::Interest::READABLE | mio::Interest::WRITABLE;
    let new = InterestGuard::new(selector, handler, source, both).map_err(io_err_into_net_error)?;
    *guard = HandlerGuardState::ExternalHandler(new);
    Ok(())
}

impl JobListener {
    fn take(&mut self) -> Result<(Box<dyn VirtualTcpSocket + Sync>, SocketAddr)> {
        match self.listener.accept() {
            Ok((stream, _)) => {
                let peer = SocketAddr::new(local(self.addr.ip()), self.loopback.free_port());
                let own = SocketAddr::new(local(self.addr.ip()), self.addr.port());
                Ok((Box::new(JobStream::new(self.loopback.0.selector.clone(), stream, own, peer)), peer))
            }
            Err(why) => {
                if let (io::ErrorKind::WouldBlock, HandlerGuardState::WakerMap(_, map)) = (why.kind(), &mut self.guard) {
                    map.pop(InterestType::Readable);
                    map.pop(InterestType::Writable);
                }
                Err(io_err_into_net_error(why))
            }
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>, interest: InterestType) -> Poll<Result<usize>> {
        if self.waiting.is_empty() {
            let map = state_as_waker_map(&mut self.guard, &self.loopback.0.selector, &mut self.listener).map_err(io_err_into_net_error)?;
            map.add(interest, cx.waker());
            match self.take() {
                Ok(one) => self.waiting.push_back(one),
                Err(_) => return Poll::Pending,
            }
        }
        Poll::Ready(Ok(self.waiting.len()))
    }
}

impl VirtualTcpListener for JobListener {
    fn try_accept(&mut self) -> Result<(Box<dyn VirtualTcpSocket + Sync>, SocketAddr)> {
        match self.waiting.pop_front() {
            Some(one) => Ok(one),
            None => self.take(),
        }
    }

    fn set_handler(&mut self, mut handler: Box<dyn InterestHandler + Send + Sync>) -> Result<()> {
        // the kernel does not tell again of what was taken from it already
        if !self.waiting.is_empty() {
            handler.push_interest(InterestType::Readable);
        }
        watch(&mut self.guard, &self.loopback.0.selector, &mut self.listener, handler)
    }

    fn addr_local(&self) -> Result<SocketAddr> {
        Ok(self.addr)
    }

    fn set_ttl(&mut self, ttl: u8) -> Result<()> {
        self.ttl = ttl;
        Ok(())
    }

    fn ttl(&self) -> Result<u8> {
        Ok(self.ttl)
    }
}

impl VirtualIoSource for JobListener {
    fn readiness(&mut self) -> Option<Readiness> {
        ready_with(&self.guard, self.listener.as_raw_fd(), !self.waiting.is_empty())
    }

    fn remove_handler(&mut self) {
        forget(&mut self.guard, &mut self.listener);
    }

    fn poll_read_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<usize>> {
        self.poll(cx, InterestType::Readable)
    }

    fn poll_write_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<usize>> {
        self.poll(cx, InterestType::Writable)
    }
}

/// A connection between two guests of the job, or one that the runner made (`line.rs`). It is a stream of either family: what is
/// called on it is the same for TCP.
#[derive(Debug)]
pub struct JobStream {
    stream: UnixStream,
    own: SocketAddr,
    peer: SocketAddr,
    selector: Arc<Selector>,
    guard: HandlerGuardState,
    /// What was read to know that there is something to read.
    read: BytesMut,
    said: Settings,
}

/// What a guest set, and reads again.
#[derive(Debug)]
struct Settings {
    ttl: u32,
    nodelay: bool,
    keepalive: bool,
    dontroute: bool,
    linger: Option<Duration>,
    sizes: (usize, usize),
}

impl JobStream {
    fn new(selector: Arc<Selector>, stream: UnixStream, own: SocketAddr, peer: SocketAddr) -> JobStream {
        let said = Settings { ttl: 64, nodelay: false, keepalive: false, dontroute: false, linger: None, sizes: (212_992, 212_992) };
        JobStream { stream, own, peer, selector, guard: HandlerGuardState::None, read: BytesMut::new(), said }
    }

    /// The connection of an open handle.
    pub(crate) fn of_handle(selector: Arc<Selector>, handle: OwnedFd, own: SocketAddr, peer: SocketAddr) -> io::Result<JobStream> {
        let stream = std::os::unix::net::UnixStream::from(handle);
        stream.set_nonblocking(true)?;
        Ok(JobStream::new(selector, UnixStream::from_std(stream), own, peer))
    }
}

impl VirtualTcpSocket for JobStream {
    fn set_recv_buf_size(&mut self, size: usize) -> Result<()> {
        self.said.sizes.0 = size;
        Ok(())
    }

    fn recv_buf_size(&self) -> Result<usize> {
        Ok(self.said.sizes.0)
    }

    fn set_send_buf_size(&mut self, size: usize) -> Result<()> {
        self.said.sizes.1 = size;
        Ok(())
    }

    fn send_buf_size(&self) -> Result<usize> {
        Ok(self.said.sizes.1)
    }

    fn set_nodelay(&mut self, nodelay: bool) -> Result<()> {
        self.said.nodelay = nodelay;
        Ok(())
    }

    fn nodelay(&self) -> Result<bool> {
        Ok(self.said.nodelay)
    }

    fn set_keepalive(&mut self, keepalive: bool) -> Result<()> {
        self.said.keepalive = keepalive;
        Ok(())
    }

    fn keepalive(&self) -> Result<bool> {
        Ok(self.said.keepalive)
    }

    fn set_dontroute(&mut self, dontroute: bool) -> Result<()> {
        self.said.dontroute = dontroute;
        Ok(())
    }

    fn dontroute(&self) -> Result<bool> {
        Ok(self.said.dontroute)
    }

    fn addr_peer(&self) -> Result<SocketAddr> {
        Ok(self.peer)
    }

    fn shutdown(&mut self, how: Shutdown) -> Result<()> {
        match self.stream.shutdown(how) {
            // the other side has gone already: a Mac says so, and TCP does not
            Err(why) if why.kind() == io::ErrorKind::NotConnected => Ok(()),
            done => done.map_err(io_err_into_net_error),
        }
    }

    fn is_closed(&self) -> bool {
        false
    }
}

impl VirtualConnectedSocket for JobStream {
    fn set_linger(&mut self, linger: Option<Duration>) -> Result<()> {
        self.said.linger = linger;
        Ok(())
    }

    fn linger(&self) -> Result<Option<Duration>> {
        Ok(self.said.linger)
    }

    fn try_send(&mut self, data: &[u8]) -> Result<usize> {
        let sent = self.stream.write(data).map_err(io_err_into_net_error);
        if let (Ok(0) | Err(NetworkError::WouldBlock), HandlerGuardState::WakerMap(_, map)) = (&sent, &mut self.guard) {
            map.pop(InterestType::Writable);
        }
        sent
    }

    fn try_flush(&mut self) -> Result<()> {
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        Ok(())
    }

    fn try_recv(&mut self, buf: &mut [MaybeUninit<u8>], peek: bool) -> Result<usize> {
        if self.read.is_empty() {
            let mut piece = vec![0u8; buf.len().clamp(1, 1 << 16)];
            let got = self.stream.read(&mut piece).map_err(io_err_into_net_error)?;
            self.read.extend_from_slice(&piece[..got]);
        }
        let count = buf.len().min(self.read.len());
        for (to, from) in buf.iter_mut().zip(&self.read[..count]) {
            to.write(*from);
        }
        if !peek {
            self.read.advance(count);
        }
        Ok(count)
    }
}

impl VirtualSocket for JobStream {
    fn set_ttl(&mut self, ttl: u32) -> Result<()> {
        self.said.ttl = ttl;
        Ok(())
    }

    fn ttl(&self) -> Result<u32> {
        Ok(self.said.ttl)
    }

    fn addr_local(&self) -> Result<SocketAddr> {
        Ok(self.own)
    }

    fn status(&self) -> Result<SocketStatus> {
        // a connection of this kind is there at once, or not at all
        Ok(SocketStatus::Opened)
    }

    fn set_handler(&mut self, mut handler: Box<dyn InterestHandler + Send + Sync>) -> Result<()> {
        if !self.read.is_empty() {
            handler.push_interest(InterestType::Readable);
        }
        watch(&mut self.guard, &self.selector, &mut self.stream, handler)
    }
}

impl VirtualIoSource for JobStream {
    fn readiness(&mut self) -> Option<Readiness> {
        ready_with(&self.guard, self.stream.as_raw_fd(), !self.read.is_empty())
    }

    fn remove_handler(&mut self) {
        forget(&mut self.guard, &mut self.stream);
    }

    fn poll_read_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<usize>> {
        if !self.read.is_empty() {
            return Poll::Ready(Ok(self.read.len()));
        }
        let map = state_as_waker_map(&mut self.guard, &self.selector, &mut self.stream).map_err(io_err_into_net_error)?;
        map.pop(InterestType::Readable);
        map.add(InterestType::Readable, cx.waker());
        let mut piece = [0u8; PIECE];
        match self.stream.read(&mut piece) {
            Ok(got) => {
                self.read.extend_from_slice(&piece[..got]);
                Poll::Ready(Ok(got))
            }
            Err(why) if matches!(why.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset) => Poll::Ready(Ok(0)),
            Err(why) if why.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
            Err(why) => Poll::Ready(Err(io_err_into_net_error(why))),
        }
    }

    fn poll_write_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<usize>> {
        let map = state_as_waker_map(&mut self.guard, &self.selector, &mut self.stream).map_err(io_err_into_net_error)?;
        map.pop(InterestType::Writable);
        map.add(InterestType::Writable, cx.waker());
        map.add(InterestType::Closed, cx.waker());
        if map.has_interest(InterestType::Closed) {
            return Poll::Ready(Ok(0));
        }
        match poll_now(self.stream.as_raw_fd(), libc::POLLOUT | libc::POLLHUP) {
            Some(now) if now & libc::POLLHUP != 0 => Poll::Ready(Ok(0)),
            Some(now) if now & libc::POLLOUT != 0 => Poll::Ready(Ok(PIECE)),
            _ => Poll::Pending,
        }
    }
}

#[cfg(test)]
#[path = "job_test.rs"]
mod tests;

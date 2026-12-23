#![allow(unused_variables)]
use crate::ruleset::{Direction, Ruleset};
#[allow(unused_imports)]
use crate::{
    IpCidr, IpRoute, MAX_SOCKET_PAYLOAD, NetworkError, Result, SocketStatus, StreamSecurity,
    VirtualConnectedSocket, VirtualConnectionlessSocket, VirtualIcmpSocket, VirtualNetworking,
    VirtualRawSocket, VirtualSocket, VirtualTcpBoundSocket, VirtualTcpListener, VirtualTcpSocket,
    VirtualUdpSocket,
};
use crate::{Readiness, VirtualIoSource, io_err_into_net_error};
use bytes::{Buf, BytesMut};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr};
#[cfg(not(target_os = "windows"))]
use std::os::fd::AsRawFd;
#[cfg(not(target_os = "windows"))]
use std::os::fd::RawFd;
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;

use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;
use tokio::runtime::Handle;
#[allow(unused_imports, dead_code)]
use tracing::{debug, error, info, trace, warn};
use virtual_mio::{
    HandlerGuardState, InterestGuard, InterestHandler, InterestType, Selector, state_as_waker_map,
};

/// Use the platform's maximum listen backlog where available so that
/// `LocalTcpBoundSocket::listen` preserves the same accept capacity as
/// the previous `std::net::TcpListener`-based implementation.
#[cfg(all(target_family = "unix", feature = "libc"))]
const LISTEN_BACKLOG: i32 = libc::SOMAXCONN;
#[cfg(not(all(target_family = "unix", feature = "libc")))]
const LISTEN_BACKLOG: i32 = 128;

/// The sizes of the buffers as the system has them, for a socket with a
/// `with_sock_ref`. What it answers need not be what was set: Linux keeps to
/// its limits, and counts its own bookkeeping, which doubles the number.
macro_rules! buffer_sizes_of_the_system {
    () => {
        fn set_recv_buf_size(&mut self, size: usize) -> Result<()> {
            self.with_sock_ref(|s| s.set_recv_buffer_size(size.min(i32::MAX as usize)))
                .map_err(io_err_into_net_error)
        }

        fn recv_buf_size(&self) -> Result<usize> {
            self.with_sock_ref(|s| s.recv_buffer_size())
                .map_err(io_err_into_net_error)
        }

        fn set_send_buf_size(&mut self, size: usize) -> Result<()> {
            self.with_sock_ref(|s| s.set_send_buffer_size(size.min(i32::MAX as usize)))
                .map_err(io_err_into_net_error)
        }

        fn send_buf_size(&self) -> Result<usize> {
            self.with_sock_ref(|s| s.send_buffer_size())
                .map_err(io_err_into_net_error)
        }
    };
}
#[cfg(unix)]
pub(crate) use buffer_sizes_of_the_system;

#[derive(Debug)]
pub struct LocalNetworking {
    selector: Arc<Selector>,
    handle: Handle,
    ruleset: Option<Ruleset>,
}

impl LocalNetworking {
    pub fn new() -> Self {
        Self {
            selector: Selector::new(),
            handle: Handle::current(),
            ruleset: None,
        }
    }

    pub fn with_ruleset(ruleset: Ruleset) -> Self {
        Self {
            selector: Selector::new(),
            handle: Handle::current(),
            ruleset: Some(ruleset),
        }
    }
}

impl Drop for LocalNetworking {
    fn drop(&mut self) {
        self.selector.shutdown();
    }
}

impl Default for LocalNetworking {
    fn default() -> Self {
        Self::new()
    }
}

fn sock_addr_into_socket_addr(addr: socket2::SockAddr) -> Result<SocketAddr> {
    addr.as_socket().ok_or(NetworkError::UnknownError)
}

fn tcp_socket_domain(addr: SocketAddr) -> socket2::Domain {
    if addr.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    }
}

#[allow(clippy::needless_bool)]
fn tcp_connect_in_progress(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    ) {
        true
    } else {
        #[cfg(all(target_family = "unix", feature = "libc"))]
        {
            matches!(
                err.raw_os_error(),
                Some(raw) if raw == libc::EINPROGRESS || raw == libc::EALREADY
            )
        }

        #[cfg(not(all(target_family = "unix", feature = "libc")))]
        {
            false
        }
    }
}

/// Number of leading one bits in a netmask, i.e. its CIDR prefix length.
#[cfg(all(target_family = "unix", feature = "libc"))]
pub(crate) fn netmask_prefix(mask: IpAddr) -> u8 {
    match mask {
        IpAddr::V4(m) => u32::from(m).leading_ones() as u8,
        IpAddr::V6(m) => u128::from(m).leading_ones() as u8,
    }
}

/// Reads an IPv4 or IPv6 address out of a `sockaddr`; other families give `None`.
///
/// # Safety
/// `sa` must be null or point at a valid `sockaddr` of the family it names.
#[cfg(all(target_family = "unix", feature = "libc"))]
unsafe fn sockaddr_ip(sa: *const libc::sockaddr) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `sa` points at a sockaddr of the family in sa_family.
    unsafe {
        match (*sa).sa_family as libc::c_int {
            libc::AF_INET => {
                let sin = &*(sa as *const libc::sockaddr_in);
                Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                    sin.sin_addr.s_addr,
                ))))
            }
            libc::AF_INET6 => {
                let sin6 = &*(sa as *const libc::sockaddr_in6);
                Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr)))
            }
            _ => None,
        }
    }
}

/// The IPv4 and IPv6 addresses of the host's interfaces, with their prefix lengths.
#[cfg(all(target_family = "unix", feature = "libc"))]
pub(crate) fn host_ip_list() -> Result<Vec<IpCidr>> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs writes a list head we free with freeifaddrs below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io_err_into_net_error(io::Error::last_os_error()));
    }
    let mut out = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the list getifaddrs returned, which stays valid until freeifaddrs.
        let ifa = unsafe { &*cur };
        // SAFETY: getifaddrs fills ifa_addr and ifa_netmask with sockaddrs of the family they name, or null.
        if let Some(ip) = unsafe { sockaddr_ip(ifa.ifa_addr) } {
            let prefix = unsafe { sockaddr_ip(ifa.ifa_netmask) }
                .map(netmask_prefix)
                .unwrap_or(if ip.is_ipv4() { 32 } else { 128 });
            let cidr = IpCidr { ip, prefix };
            if !out.contains(&cidr) {
                out.push(cidr);
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: `head` came from a successful getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(head) };
    Ok(out)
}

#[cfg(not(all(target_family = "unix", feature = "libc")))]
pub(crate) fn host_ip_list() -> Result<Vec<IpCidr>> {
    Err(NetworkError::Unsupported)
}

#[async_trait::async_trait]
#[allow(unused_variables)]
impl VirtualNetworking for LocalNetworking {
    /// The addresses of the host's interfaces: with host networking the guest shares them.
    async fn ip_list(&self) -> Result<Vec<IpCidr>> {
        host_ip_list()
    }

    async fn listen_tcp(
        &self,
        addr: SocketAddr,
        only_v6: bool,
        reuse_port: bool,
        reuse_addr: bool,
    ) -> Result<Box<dyn VirtualTcpListener + Sync>> {
        if let Some(ruleset) = self.ruleset.as_ref()
            && !ruleset.allows_socket(addr, Direction::Inbound)
        {
            tracing::warn!(%addr, "listen_tcp blocked by firewall rule");
            return Err(NetworkError::PermissionDenied);
        }

        self.bind_tcp(addr, only_v6, reuse_port, reuse_addr)
            .await?
            .listen()
    }

    async fn bind_tcp(
        &self,
        addr: SocketAddr,
        only_v6: bool,
        reuse_port: bool,
        reuse_addr: bool,
    ) -> Result<Box<dyn VirtualTcpBoundSocket + Sync>> {
        if let Some(ruleset) = self.ruleset.as_ref()
            && !ruleset.allows_socket(addr, Direction::Inbound)
        {
            tracing::warn!(%addr, "bind_tcp blocked by firewall rule");
            return Err(NetworkError::PermissionDenied);
        }

        let socket = socket2::Socket::new(tcp_socket_domain(addr), socket2::Type::STREAM, None)
            .map_err(io_err_into_net_error)?;
        socket
            .set_nonblocking(true)
            .map_err(io_err_into_net_error)?;
        if addr.is_ipv6() {
            socket.set_only_v6(only_v6).map_err(io_err_into_net_error)?;
        }
        socket
            .set_reuse_address(reuse_addr)
            .map_err(io_err_into_net_error)?;
        #[cfg(not(windows))]
        socket
            .set_reuse_port(reuse_port)
            .map_err(io_err_into_net_error)?;
        socket.bind(&addr.into()).map_err(io_err_into_net_error)?;

        Ok(Box::new(LocalTcpBoundSocket {
            socket: Some(socket),
            selector: self.selector.clone(),
            ruleset: self.ruleset.clone(),
        }))
    }

    async fn bind_udp(
        &self,
        addr: SocketAddr,
        reuse_port: bool,
        reuse_addr: bool,
    ) -> Result<Box<dyn VirtualUdpSocket + Sync>> {
        #[cfg(not(windows))]
        use socket2::{Domain, Socket, Type};

        if let Some(ruleset) = self.ruleset.as_ref()
            && !ruleset.allows_socket(addr, Direction::Inbound)
        {
            tracing::warn!(%addr, "bind_udp blocked by firewall rule");
            return Err(NetworkError::PermissionDenied);
        }

        #[cfg(not(windows))]
        let socket = {
            let domain = if addr.is_ipv4() {
                Domain::IPV4
            } else {
                Domain::IPV6
            };
            let std_sock = Socket::new(domain, Type::DGRAM, None).map_err(io_err_into_net_error)?;
            std_sock
                .set_nonblocking(true)
                .map_err(io_err_into_net_error)?;
            std_sock
                .set_reuse_address(reuse_addr)
                .map_err(io_err_into_net_error)?;
            std_sock
                .set_reuse_port(reuse_port)
                .map_err(io_err_into_net_error)?;
            std_sock.bind(&addr.into()).map_err(io_err_into_net_error)?;
            mio::net::UdpSocket::from_std(std_sock.into())
        };
        #[cfg(windows)]
        let socket = mio::net::UdpSocket::bind(addr).map_err(io_err_into_net_error)?;

        #[allow(unused_mut)]
        let mut ret = LocalUdpSocket {
            selector: self.selector.clone(),
            socket,
            addr,
            handler_guard: HandlerGuardState::None,
            backlog: Default::default(),
            ruleset: self.ruleset.clone(),
        };

        // In windows we can not poll the socket as it is not supported and hence
        // what we do is immediately set the writable flag and relay on `mio` to
        // refresh that flag when the state changes. In Linux what we do is actually
        // make a non-blocking `poll` call to determine this state
        #[cfg(target_os = "windows")]
        {
            let (state, selector, socket) = ret.split_borrow();
            let map = state_as_waker_map(state, selector, socket).map_err(io_err_into_net_error)?;
            map.push(InterestType::Writable);
        }

        Ok(Box::new(ret))
    }

    async fn connect_tcp(
        &self,
        _addr: SocketAddr,
        mut peer: SocketAddr,
    ) -> Result<Box<dyn VirtualTcpSocket + Sync>> {
        if let Some(ruleset) = self.ruleset.as_ref()
            && !ruleset.allows_socket(peer, Direction::Outbound)
        {
            tracing::warn!(%peer, "connect_tcp blocked by firewall rule");
            return Err(NetworkError::PermissionDenied);
        }

        let stream = mio::net::TcpStream::connect(peer).map_err(io_err_into_net_error)?;

        if let Ok(p) = stream.peer_addr() {
            peer = p;
        }
        let socket = Box::new(LocalTcpStream::new(self.selector.clone(), stream, peer));
        Ok(socket)
    }

    async fn resolve(
        &self,
        host: &str,
        port: Option<u16>,
        dns_server: Option<IpAddr>,
    ) -> Result<Vec<IpAddr>> {
        if let Some(ruleset) = self.ruleset.as_ref()
            && !ruleset.allows_domain(host)
        {
            tracing::warn!(%host, "dns resolve blocked by firewall rule");
            return Err(NetworkError::PermissionDenied);
        }

        let host_to_lookup = if host.contains(':') {
            host.to_string()
        } else {
            format!("{}:{}", host, port.unwrap_or(0))
        };
        let addrs = self
            .handle
            .spawn(tokio::net::lookup_host(host_to_lookup))
            .await
            .map_err(|_| NetworkError::IOError)?
            .map(|a| a.map(|a| a.ip()).collect::<Vec<_>>())
            .map_err(io_err_into_net_error)?;

        if let Some(ruleset) = self.ruleset.as_ref() {
            if let Err(e) = ruleset.expand_domain(host, &addrs) {
                tracing::debug!(err=%e, "ruleset expansion failed");
            } else {
                tracing::debug!(addrs=?addrs, domain = host, "ruleset expansion")
            }
        }

        Ok(addrs)
    }
}

#[derive(Debug)]
pub struct LocalTcpListener {
    stream: mio::net::TcpListener,
    selector: Arc<Selector>,
    handler_guard: HandlerGuardState,
    no_delay: Option<bool>,
    keep_alive: Option<bool>,
    backlog: VecDeque<(Box<dyn VirtualTcpSocket + Sync>, SocketAddr)>,
    ruleset: Option<Ruleset>,
}

impl LocalTcpListener {
    fn try_accept_internal(&mut self) -> Result<(Box<dyn VirtualTcpSocket + Sync>, SocketAddr)> {
        match self.stream.accept().map_err(io_err_into_net_error) {
            Ok((stream, addr)) => {
                if let Some(ruleset) = self.ruleset.as_ref()
                    && !ruleset.allows_socket(addr, Direction::Outbound)
                {
                    tracing::warn!(%addr, "try_accept blocked by firewall rule");
                    return Err(NetworkError::PermissionDenied);
                }

                let mut socket = LocalTcpStream::new(self.selector.clone(), stream, addr);
                if let Some(no_delay) = self.no_delay {
                    socket.set_nodelay(no_delay).ok();
                }
                if let Some(keep_alive) = self.keep_alive {
                    socket.set_keepalive(keep_alive).ok();
                }
                Ok((Box::new(socket), addr))
            }
            Err(NetworkError::WouldBlock) => {
                if let HandlerGuardState::WakerMap(_, map) = &mut self.handler_guard {
                    map.pop(InterestType::Readable);
                    map.pop(InterestType::Writable);
                }
                Err(NetworkError::WouldBlock)
            }
            Err(err) => Err(err),
        }
    }
}

impl VirtualTcpListener for LocalTcpListener {
    buffer_sizes_of_the_system!();

    fn try_accept(&mut self) -> Result<(Box<dyn VirtualTcpSocket + Sync>, SocketAddr)> {
        if let Some(child) = self.backlog.pop_front() {
            return Ok(child);
        }
        self.try_accept_internal()
    }

    fn set_handler(&mut self, mut handler: Box<dyn InterestHandler + Send + Sync>) -> Result<()> {
        // the kernel does not tell again of what was taken from it already
        if !self.backlog.is_empty() {
            handler.push_interest(InterestType::Readable);
        }
        if let HandlerGuardState::ExternalHandler(guard) = &mut self.handler_guard {
            match guard.replace_handler(handler) {
                Ok(()) => return Ok(()),
                Err(h) => handler = h,
            }

            // the handler could not be replaced so we need to build a new handler instead
            if let Err(err) = guard.unregister(&mut self.stream) {
                tracing::debug!("failed to unregister previous token - {}", err);
            }
        }

        let guard = InterestGuard::new(
            &self.selector,
            handler,
            &mut self.stream,
            mio::Interest::READABLE.add(mio::Interest::WRITABLE),
        )
        .map_err(io_err_into_net_error)?;

        self.handler_guard = HandlerGuardState::ExternalHandler(guard);

        Ok(())
    }

    fn addr_local(&self) -> Result<SocketAddr> {
        self.stream.local_addr().map_err(io_err_into_net_error)
    }

    fn set_ttl(&mut self, ttl: u8) -> Result<()> {
        self.stream
            .set_ttl(ttl as u32)
            .map_err(io_err_into_net_error)
    }

    fn ttl(&self) -> Result<u8> {
        self.stream
            .ttl()
            .map(|ttl| ttl as u8)
            .map_err(io_err_into_net_error)
    }
}

impl LocalTcpListener {
    fn with_sock_ref<F, R>(&self, f: F) -> R
    where
        for<'a> F: FnOnce(socket2::SockRef<'a>) -> R,
    {
        #[cfg(not(windows))]
        let r = socket2::SockRef::from(&self.stream);

        #[cfg(windows)]
        let b = unsafe {
            std::os::windows::io::BorrowedSocket::borrow_raw(self.stream.as_raw_socket())
        };
        #[cfg(windows)]
        let r = socket2::SockRef::from(&b);

        f(r)
    }

    fn split_borrow(
        &mut self,
    ) -> (
        &mut HandlerGuardState,
        &Arc<Selector>,
        &mut mio::net::TcpListener,
    ) {
        (&mut self.handler_guard, &self.selector, &mut self.stream)
    }
}

impl VirtualIoSource for LocalTcpListener {
    #[cfg(not(target_os = "windows"))]
    fn readiness(&mut self) -> Option<Readiness> {
        ready_with(
            &self.handler_guard,
            self.stream.as_raw_fd(),
            !self.backlog.is_empty(),
        )
    }

    fn remove_handler(&mut self) {
        let mut guard = HandlerGuardState::None;
        std::mem::swap(&mut guard, &mut self.handler_guard);
        match guard {
            HandlerGuardState::ExternalHandler(mut guard) => {
                guard.unregister(&mut self.stream).ok();
            }
            HandlerGuardState::WakerMap(mut guard, _) => {
                guard.unregister(&mut self.stream).ok();
            }
            HandlerGuardState::None => {}
        }
    }

    fn poll_read_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<usize>> {
        if !self.backlog.is_empty() {
            return Poll::Ready(Ok(self.backlog.len()));
        }

        let (state, selector, source) = self.split_borrow();
        let map = state_as_waker_map(state, selector, source).map_err(io_err_into_net_error)?;
        map.add(InterestType::Readable, cx.waker());

        if let Ok(child) = self.try_accept_internal() {
            self.backlog.push_back(child);
            return Poll::Ready(Ok(1));
        }
        Poll::Pending
    }

    fn poll_write_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<usize>> {
        if !self.backlog.is_empty() {
            return Poll::Ready(Ok(self.backlog.len()));
        }

        let (state, selector, source) = self.split_borrow();
        let map = state_as_waker_map(state, selector, source).map_err(io_err_into_net_error)?;
        map.add(InterestType::Writable, cx.waker());

        if let Ok(child) = self.try_accept_internal() {
            self.backlog.push_back(child);
            return Poll::Ready(Ok(1));
        }
        Poll::Pending
    }
}

#[derive(Debug)]
pub struct LocalTcpBoundSocket {
    socket: Option<socket2::Socket>,
    selector: Arc<Selector>,
    ruleset: Option<Ruleset>,
}

impl VirtualTcpBoundSocket for LocalTcpBoundSocket {
    fn addr_local(&self) -> Result<SocketAddr> {
        let socket = self.socket.as_ref().ok_or(NetworkError::InvalidFd)?;
        let addr = socket.local_addr().map_err(io_err_into_net_error)?;
        sock_addr_into_socket_addr(addr)
    }

    fn listen(&mut self) -> Result<Box<dyn VirtualTcpListener + Sync>> {
        let socket = self.socket.take().ok_or(NetworkError::InvalidFd)?;
        socket
            .listen(LISTEN_BACKLOG)
            .map_err(io_err_into_net_error)?;
        let listener = mio::net::TcpListener::from_std(socket.into());
        Ok(Box::new(LocalTcpListener {
            stream: listener,
            selector: self.selector.clone(),
            handler_guard: HandlerGuardState::None,
            no_delay: None,
            keep_alive: None,
            backlog: Default::default(),
            ruleset: self.ruleset.clone(),
        }))
    }

    fn connect(&mut self, mut peer: SocketAddr) -> Result<Box<dyn VirtualTcpSocket + Sync>> {
        if let Some(ruleset) = self.ruleset.as_ref()
            && !ruleset.allows_socket(peer, Direction::Outbound)
        {
            tracing::warn!(%peer, "bound connect_tcp blocked by firewall rule");
            return Err(NetworkError::PermissionDenied);
        }

        let socket = self.socket.take().ok_or(NetworkError::InvalidFd)?;
        if let Err(err) = socket.connect(&peer.into())
            && !tcp_connect_in_progress(&err)
        {
            return Err(io_err_into_net_error(err));
        }

        let stream = mio::net::TcpStream::from_std(socket.into());
        if let Ok(p) = stream.peer_addr() {
            peer = p;
        }
        Ok(Box::new(LocalTcpStream::new(
            self.selector.clone(),
            stream,
            peer,
        )))
    }

    fn set_ttl(&mut self, ttl: u32) -> Result<()> {
        let socket = self.socket.as_ref().ok_or(NetworkError::InvalidFd)?;
        match self.addr_local()?.ip() {
            IpAddr::V4(_) => socket.set_ttl_v4(ttl).map_err(io_err_into_net_error),
            IpAddr::V6(_) => socket
                .set_unicast_hops_v6(ttl)
                .map_err(io_err_into_net_error),
        }
    }

    fn ttl(&self) -> Result<u32> {
        let socket = self.socket.as_ref().ok_or(NetworkError::InvalidFd)?;
        match self.addr_local()?.ip() {
            IpAddr::V4(_) => socket.ttl_v4().map_err(io_err_into_net_error),
            IpAddr::V6(_) => socket.unicast_hops_v6().map_err(io_err_into_net_error),
        }
    }
}

#[derive(Debug)]
enum ConnectState {
    Unknown,
    Opened,
    Failed(NetworkError),
    Reset,
}

#[derive(Debug)]
pub struct LocalTcpStream {
    stream: mio::net::TcpStream,
    addr: SocketAddr,
    shutdown: Option<Shutdown>,
    selector: Arc<Selector>,
    handler_guard: HandlerGuardState,
    buffer: BytesMut,
    connect_state: Mutex<ConnectState>,
}

impl LocalTcpStream {
    fn new(selector: Arc<Selector>, stream: mio::net::TcpStream, addr: SocketAddr) -> Self {
        #[allow(unused_mut)]
        let mut ret = Self {
            stream,
            addr,
            shutdown: None,
            selector,
            handler_guard: HandlerGuardState::None,
            buffer: BytesMut::new(),
            connect_state: Mutex::new(ConnectState::Unknown),
        };

        // In windows we can not poll the socket as it is not supported and hence
        // what we do is immediately set the writable flag and relay on `mio` to
        // refresh that flag when the state changes. In Linux what we do is actually
        // make a non-blocking `poll` call to determine this state
        #[cfg(target_os = "windows")]
        {
            let (state, selector, socket, _) = ret.split_borrow();
            if let Ok(map) = state_as_waker_map(state, selector, socket) {
                map.push(InterestType::Writable);
            }
        }

        ret
    }

    fn with_sock_ref<F, R>(&self, f: F) -> R
    where
        for<'a> F: FnOnce(socket2::SockRef<'a>) -> R,
    {
        #[cfg(not(windows))]
        let r = socket2::SockRef::from(&self.stream);

        #[cfg(windows)]
        let b = unsafe {
            std::os::windows::io::BorrowedSocket::borrow_raw(self.stream.as_raw_socket())
        };
        #[cfg(windows)]
        let r = socket2::SockRef::from(&b);

        f(r)
    }
}

impl VirtualTcpSocket for LocalTcpStream {
    buffer_sizes_of_the_system!();

    fn set_nodelay(&mut self, nodelay: bool) -> Result<()> {
        self.stream
            .set_nodelay(nodelay)
            .map_err(io_err_into_net_error)
    }

    fn nodelay(&self) -> Result<bool> {
        self.stream.nodelay().map_err(io_err_into_net_error)
    }

    fn set_keepalive(&mut self, keepalive: bool) -> Result<()> {
        self.with_sock_ref(|s| s.set_keepalive(true))
            .map_err(io_err_into_net_error)?;
        Ok(())
    }

    fn keepalive(&self) -> Result<bool> {
        let ret = self
            .with_sock_ref(|s| s.keepalive())
            .map_err(io_err_into_net_error)?;
        Ok(ret)
    }

    #[cfg(not(target_os = "windows"))]
    fn set_dontroute(&mut self, val: bool) -> Result<()> {
        // TODO:
        // Don't route is being set by WASIX which breaks networking
        // Why this is being set is unknown but we need to disable
        // the functionality for now as it breaks everything

        let val = val as libc::c_int;
        let payload = &val as *const libc::c_int as *const libc::c_void;
        let err = unsafe {
            libc::setsockopt(
                self.stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_DONTROUTE,
                payload,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if err == -1 {
            return Err(io_err_into_net_error(std::io::Error::last_os_error()));
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    fn set_dontroute(&mut self, val: bool) -> Result<()> {
        Err(NetworkError::Unsupported)
    }

    #[cfg(not(target_os = "windows"))]
    fn dontroute(&self) -> Result<bool> {
        let mut payload: MaybeUninit<libc::c_int> = MaybeUninit::uninit();
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let err = unsafe {
            libc::getsockopt(
                self.stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_DONTROUTE,
                payload.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if err == -1 {
            return Err(io_err_into_net_error(std::io::Error::last_os_error()));
        }
        Ok(unsafe { payload.assume_init() != 0 })
    }
    #[cfg(target_os = "windows")]
    fn dontroute(&self) -> Result<bool> {
        Err(NetworkError::Unsupported)
    }

    fn addr_peer(&self) -> Result<SocketAddr> {
        Ok(self.addr)
    }

    fn shutdown(&mut self, how: Shutdown) -> Result<()> {
        self.stream.shutdown(how).map_err(io_err_into_net_error)?;
        self.shutdown = Some(how);
        Ok(())
    }

    fn is_closed(&self) -> bool {
        false
    }
}

impl VirtualConnectedSocket for LocalTcpStream {
    fn set_linger(&mut self, linger: Option<Duration>) -> Result<()> {
        self.with_sock_ref(|s| s.set_linger(linger))
            .map_err(io_err_into_net_error)?;
        Ok(())
    }

    fn linger(&self) -> Result<Option<Duration>> {
        self.with_sock_ref(|s| s.linger())
            .map_err(io_err_into_net_error)
    }

    fn try_send(&mut self, data: &[u8]) -> Result<usize> {
        let ret = self.stream.write(data).map_err(io_err_into_net_error);
        match &ret {
            Ok(0) | Err(NetworkError::WouldBlock) => {
                if let HandlerGuardState::WakerMap(_, map) = &mut self.handler_guard {
                    map.pop(InterestType::Writable);
                }
            }
            _ => {}
        }
        ret
    }

    fn try_flush(&mut self) -> Result<()> {
        self.stream.flush().map_err(io_err_into_net_error)
    }

    fn close(&mut self) -> Result<()> {
        Ok(())
    }

    fn try_recv(&mut self, buf: &mut [MaybeUninit<u8>], peek: bool) -> Result<usize> {
        let buf: &mut [u8] = unsafe { std::mem::transmute(buf) };
        if !self.buffer.is_empty() {
            let amt = buf.len().min(self.buffer.len());
            buf[..amt].copy_from_slice(&self.buffer[..amt]);
            if !peek {
                self.buffer.advance(amt);
            }
            return Ok(amt);
        }

        if peek {
            self.stream.peek(buf)
        } else {
            self.stream.read(buf)
        }
        .map_err(io_err_into_net_error)
    }
}

impl VirtualSocket for LocalTcpStream {
    fn set_ttl(&mut self, ttl: u32) -> Result<()> {
        self.stream.set_ttl(ttl).map_err(io_err_into_net_error)
    }

    fn ttl(&self) -> Result<u32> {
        self.stream.ttl().map_err(io_err_into_net_error)
    }

    fn addr_local(&self) -> Result<SocketAddr> {
        self.stream.local_addr().map_err(io_err_into_net_error)
    }

    fn status(&self) -> Result<SocketStatus> {
        // `take_error()` consumes the latched socket error, so once the
        // connect resolves we cache the terminal state to keep status() stable.
        let mut connect_state = self.connect_state.lock().unwrap();
        match *connect_state {
            ConnectState::Opened => return Ok(SocketStatus::Opened),
            ConnectState::Failed(_) | ConnectState::Reset => {
                return Ok(SocketStatus::Failed);
            }
            ConnectState::Unknown => {}
        }

        if let Some(err) = self
            .with_sock_ref(|sockref| sockref.take_error())
            .map_err(io_err_into_net_error)?
        {
            *connect_state = ConnectState::Failed(io_err_into_net_error(err));
            return Ok(SocketStatus::Failed); // connect error on the socket
        }
        match self.stream.peer_addr() {
            Ok(_) => {
                *connect_state = ConnectState::Opened;
                Ok(SocketStatus::Opened) // TCP handshake completed.
            }
            Err(err) => {
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotConnected | io::ErrorKind::WouldBlock
                ) {
                    Ok(SocketStatus::Opening) // The connect is still in progress
                } else {
                    *connect_state = ConnectState::Failed(io_err_into_net_error(err));
                    Ok(SocketStatus::Failed) // Any other error means the socket is unusable
                }
            }
        }
    }

    fn last_error(&self) -> Result<Option<NetworkError>> {
        let mut connect_state = self.connect_state.lock().unwrap();
        if let ConnectState::Failed(err) = *connect_state {
            *connect_state = ConnectState::Reset;
            return Ok(Some(err));
        }
        // Nobody asked for the status since: the system still has the error of
        // a connection that came to nothing, and forgets it when it is told.
        let err = self
            .with_sock_ref(|sockref| sockref.take_error())
            .map_err(io_err_into_net_error)?
            .map(io_err_into_net_error);
        if err.is_some() {
            *connect_state = ConnectState::Reset;
        }
        Ok(err)
    }

    fn set_handler(&mut self, mut handler: Box<dyn InterestHandler + Send + Sync>) -> Result<()> {
        // the kernel does not tell again of what was taken from it already
        if !self.buffer.is_empty() {
            handler.push_interest(InterestType::Readable);
        }
        if let HandlerGuardState::ExternalHandler(guard) = &mut self.handler_guard {
            match guard.replace_handler(handler) {
                Ok(()) => return Ok(()),
                Err(h) => handler = h,
            }

            // the handler could not be replaced so we need to build a new handler instead
            if let Err(err) = guard.unregister(&mut self.stream) {
                tracing::debug!("failed to unregister previous token - {}", err);
            }
        }

        let guard = InterestGuard::new(
            &self.selector,
            handler,
            &mut self.stream,
            mio::Interest::READABLE.add(mio::Interest::WRITABLE),
        )
        .map_err(io_err_into_net_error)?;

        self.handler_guard = HandlerGuardState::ExternalHandler(guard);

        Ok(())
    }
}

impl LocalTcpStream {
    fn split_borrow(
        &mut self,
    ) -> (
        &mut HandlerGuardState,
        &Arc<Selector>,
        &mut mio::net::TcpStream,
        &mut BytesMut,
    ) {
        (
            &mut self.handler_guard,
            &self.selector,
            &mut self.stream,
            &mut self.buffer,
        )
    }
}

impl VirtualIoSource for LocalTcpStream {
    #[cfg(not(target_os = "windows"))]
    fn readiness(&mut self) -> Option<Readiness> {
        ready_with(
            &self.handler_guard,
            self.stream.as_raw_fd(),
            !self.buffer.is_empty(),
        )
    }

    fn remove_handler(&mut self) {
        let mut guard = HandlerGuardState::None;
        std::mem::swap(&mut guard, &mut self.handler_guard);
        match guard {
            HandlerGuardState::ExternalHandler(mut guard) => {
                guard.unregister(&mut self.stream).ok();
            }
            HandlerGuardState::WakerMap(mut guard, _) => {
                guard.unregister(&mut self.stream).ok();
            }
            HandlerGuardState::None => {}
        }
    }

    fn poll_read_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<usize>> {
        if !self.buffer.is_empty() {
            return Poll::Ready(Ok(self.buffer.len()));
        }

        let (state, selector, stream, buffer) = self.split_borrow();
        let map = state_as_waker_map(state, selector, stream).map_err(io_err_into_net_error)?;
        map.pop(InterestType::Readable);
        map.add(InterestType::Readable, cx.waker());

        buffer.reserve(buffer.len() + 10240);
        let uninit: &mut [MaybeUninit<u8>] = buffer.spare_capacity_mut();
        let uninit_unsafe: &mut [u8] = unsafe { std::mem::transmute(uninit) };

        match stream.read(uninit_unsafe) {
            Ok(0) => Poll::Ready(Ok(0)),
            Ok(amt) => {
                unsafe {
                    buffer.set_len(buffer.len() + amt);
                }
                Poll::Ready(Ok(amt))
            }
            Err(err) if err.kind() == io::ErrorKind::ConnectionAborted => Poll::Ready(Ok(0)),
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => Poll::Ready(Ok(0)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
            Err(err) => Poll::Ready(Err(io_err_into_net_error(err))),
        }
    }

    fn poll_write_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<usize>> {
        let (state, selector, stream, _) = self.split_borrow();
        let map = state_as_waker_map(state, selector, stream).map_err(io_err_into_net_error)?;
        #[cfg(not(target_os = "windows"))]
        map.pop(InterestType::Writable);
        map.add(InterestType::Writable, cx.waker());
        map.add(InterestType::Closed, cx.waker());
        if map.has_interest(InterestType::Closed) {
            return Poll::Ready(Ok(0));
        }

        #[cfg(not(target_os = "windows"))]
        match poll_now(stream.as_raw_fd(), libc::POLLOUT | libc::POLLHUP) {
            Some(val) if (val & libc::POLLHUP) != 0 => {
                return Poll::Ready(Ok(0));
            }
            Some(val) if (val & libc::POLLOUT) != 0 => return Poll::Ready(Ok(10240)),
            _ => {}
        }

        // In windows we can not poll the socket as it is not supported and hence
        // what we do is immediately set the writable flag and relay on `mio` to
        // refresh that flag when the state changes. In Linux what we do is actually
        // make a non-blocking `poll` call to determine this state
        #[cfg(target_os = "windows")]
        if map.has_interest(InterestType::Writable) {
            return Poll::Ready(Ok(10240));
        }

        Poll::Pending
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn poll_now(fd: RawFd, events: libc::c_short) -> Option<libc::c_short> {
    let mut fds: [libc::pollfd; 1] = [libc::pollfd {
        fd,
        events,
        revents: 0,
    }];
    let fds_mut = &mut fds[..];
    let ret = unsafe { libc::poll(fds_mut.as_mut_ptr(), 1, 0) };
    match ret == 1 {
        true => Some(fds[0].revents),
        false => None,
    }
}

/// What the socket is ready for now, in the terms in which `mio` reports an
/// event of it. Where the system has no word for a half that was closed there is
/// no answer: a new registration tells it.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn ready_now(fd: RawFd) -> Option<Readiness> {
    let mut asked = libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLPRI | libc::POLLOUT | libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: one entry, which lives across the call
    if unsafe { libc::poll(&mut asked, 1, 0) } < 0 {
        return None;
    }
    let now = asked.revents;
    let is = |bits: libc::c_short| now & bits != 0;
    Some(Readiness {
        readable: is(libc::POLLIN | libc::POLLPRI),
        writable: is(libc::POLLOUT),
        closed: is(libc::POLLHUP)
            || (is(libc::POLLIN) && is(libc::POLLRDHUP))
            || (is(libc::POLLOUT) && is(libc::POLLERR))
            || now == libc::POLLERR,
        error: is(libc::POLLERR),
    })
}
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn ready_now<T>(_: T) -> Option<Readiness> {
    None
}

/// [`ready_now`] of a socket whose handler is in place. `taken`: it holds
/// something that the system gave away already.
#[cfg(not(target_os = "windows"))]
pub(crate) fn ready_with(guard: &HandlerGuardState, fd: RawFd, taken: bool) -> Option<Readiness> {
    if !matches!(guard, HandlerGuardState::ExternalHandler(_)) {
        return None;
    }
    let mut now = ready_now(fd)?;
    now.readable |= taken;
    Some(now)
}

#[derive(Debug)]
pub struct LocalUdpSocket {
    socket: mio::net::UdpSocket,
    #[allow(dead_code)]
    addr: SocketAddr,
    selector: Arc<Selector>,
    handler_guard: HandlerGuardState,
    backlog: VecDeque<(BytesMut, SocketAddr)>,
    ruleset: Option<Ruleset>,
}

impl LocalUdpSocket {
    fn with_sock_ref<F, R>(&self, f: F) -> R
    where
        for<'a> F: FnOnce(socket2::SockRef<'a>) -> R,
    {
        #[cfg(not(windows))]
        let r = socket2::SockRef::from(&self.socket);

        #[cfg(windows)]
        let b = unsafe {
            std::os::windows::io::BorrowedSocket::borrow_raw(self.socket.as_raw_socket())
        };
        #[cfg(windows)]
        let r = socket2::SockRef::from(&b);

        f(r)
    }
}

impl VirtualUdpSocket for LocalUdpSocket {
    buffer_sizes_of_the_system!();

    fn set_broadcast(&mut self, broadcast: bool) -> Result<()> {
        self.socket
            .set_broadcast(broadcast)
            .map_err(io_err_into_net_error)
    }

    fn broadcast(&self) -> Result<bool> {
        self.socket.broadcast().map_err(io_err_into_net_error)
    }

    fn set_multicast_loop_v4(&mut self, val: bool) -> Result<()> {
        self.socket
            .set_multicast_loop_v4(val)
            .map_err(io_err_into_net_error)
    }

    fn multicast_loop_v4(&self) -> Result<bool> {
        self.socket
            .multicast_loop_v4()
            .map_err(io_err_into_net_error)
    }

    fn set_multicast_loop_v6(&mut self, val: bool) -> Result<()> {
        self.socket
            .set_multicast_loop_v6(val)
            .map_err(io_err_into_net_error)
    }

    fn multicast_loop_v6(&self) -> Result<bool> {
        self.socket
            .multicast_loop_v6()
            .map_err(io_err_into_net_error)
    }

    fn set_multicast_ttl_v4(&mut self, ttl: u32) -> Result<()> {
        self.socket
            .set_multicast_ttl_v4(ttl)
            .map_err(io_err_into_net_error)
    }

    fn multicast_ttl_v4(&self) -> Result<u32> {
        self.socket
            .multicast_ttl_v4()
            .map_err(io_err_into_net_error)
    }

    fn join_multicast_v4(&mut self, multiaddr: Ipv4Addr, iface: Ipv4Addr) -> Result<()> {
        self.with_sock_ref(|s| s.join_multicast_v4(&multiaddr, &iface))
            .map_err(io_err_into_net_error)
    }

    fn leave_multicast_v4(&mut self, multiaddr: Ipv4Addr, iface: Ipv4Addr) -> Result<()> {
        self.with_sock_ref(|s| s.leave_multicast_v4(&multiaddr, &iface))
            .map_err(io_err_into_net_error)
    }

    fn join_multicast_v6(&mut self, multiaddr: Ipv6Addr, iface: u32) -> Result<()> {
        self.socket
            .join_multicast_v6(&multiaddr, iface)
            .map_err(io_err_into_net_error)
    }

    fn leave_multicast_v6(&mut self, multiaddr: Ipv6Addr, iface: u32) -> Result<()> {
        self.socket
            .leave_multicast_v6(&multiaddr, iface)
            .map_err(io_err_into_net_error)
    }

    fn addr_peer(&self) -> Result<Option<SocketAddr>> {
        self.socket
            .peer_addr()
            .map(Some)
            .map_err(io_err_into_net_error)
    }
}

impl VirtualConnectionlessSocket for LocalUdpSocket {
    fn try_send_to(&mut self, data: &[u8], addr: SocketAddr) -> Result<usize> {
        if let Some(ruleset) = self.ruleset.as_ref()
            && !ruleset.allows_socket(addr, Direction::Outbound)
        {
            tracing::warn!(%addr, "try_send blocked by firewall rule");
            return Err(NetworkError::PermissionDenied);
        }

        let ret = self
            .socket
            .send_to(data, addr)
            .map_err(io_err_into_net_error);
        match &ret {
            Ok(0) | Err(NetworkError::WouldBlock) => {
                if let HandlerGuardState::WakerMap(_, map) = &mut self.handler_guard {
                    map.pop(InterestType::Writable);
                }
            }
            _ => {}
        }
        ret
    }

    fn try_recv_from(
        &mut self,
        buf: &mut [MaybeUninit<u8>],
        peek: bool,
    ) -> Result<(usize, SocketAddr)> {
        if self.backlog.is_empty() {
            self.recv_into_backlog().map_err(io_err_into_net_error)?;
        }

        let buf: &mut [u8] = unsafe { std::mem::transmute(buf) };
        let Some((packet, addr)) = self.backlog.front() else {
            return Err(NetworkError::WouldBlock);
        };
        let amt = buf.len().min(packet.len());
        let addr = *addr;
        buf[..amt].copy_from_slice(&packet[..amt]);
        if !peek {
            self.backlog.pop_front();
        }
        Ok((amt, addr))
    }
}

impl VirtualSocket for LocalUdpSocket {
    fn set_ttl(&mut self, ttl: u32) -> Result<()> {
        self.socket.set_ttl(ttl).map_err(io_err_into_net_error)
    }

    fn ttl(&self) -> Result<u32> {
        self.socket.ttl().map_err(io_err_into_net_error)
    }

    fn addr_local(&self) -> Result<SocketAddr> {
        self.socket.local_addr().map_err(io_err_into_net_error)
    }

    fn status(&self) -> Result<SocketStatus> {
        Ok(SocketStatus::Opened)
    }

    fn set_handler(&mut self, mut handler: Box<dyn InterestHandler + Send + Sync>) -> Result<()> {
        if let HandlerGuardState::ExternalHandler(guard) = &mut self.handler_guard {
            match guard.replace_handler(handler) {
                Ok(()) => {
                    return Ok(());
                }
                Err(h) => handler = h,
            }

            // the handler could not be replaced so we need to build a new handler instead
            if let Err(err) = guard.unregister(&mut self.socket) {
                tracing::debug!("failed to unregister previous token - {}", err);
            }
        }

        let guard = InterestGuard::new(
            &self.selector,
            handler,
            &mut self.socket,
            mio::Interest::READABLE.add(mio::Interest::WRITABLE),
        )
        .map_err(io_err_into_net_error)?;

        self.handler_guard = HandlerGuardState::ExternalHandler(guard);

        Ok(())
    }
}

impl LocalUdpSocket {
    /// A queued zero-length UDP datagram is readable (Linux `POLLIN`), but
    /// wasix poll treats `nbytes == 0` as hangup, so report at least 1.
    fn backlog_read_ready_len(&self) -> usize {
        self.backlog
            .front()
            .map(|(packet, _)| packet.len().max(1))
            .unwrap_or_default()
    }

    fn recv_into_backlog(&mut self) -> io::Result<()> {
        let mut buffer = BytesMut::default();
        buffer.reserve(MAX_SOCKET_PAYLOAD);
        let uninit: &mut [MaybeUninit<u8>] = buffer.spare_capacity_mut();
        let uninit_unsafe: &mut [u8] = unsafe { std::mem::transmute(uninit) };

        let (amt, peer) = self.socket.recv_from(uninit_unsafe)?;
        unsafe {
            buffer.set_len(amt);
        }
        self.backlog.push_back((buffer, peer));
        Ok(())
    }

    fn split_borrow(
        &mut self,
    ) -> (
        &mut HandlerGuardState,
        &Arc<Selector>,
        &mut mio::net::UdpSocket,
    ) {
        (&mut self.handler_guard, &self.selector, &mut self.socket)
    }
}

impl VirtualIoSource for LocalUdpSocket {
    #[cfg(not(target_os = "windows"))]
    fn readiness(&mut self) -> Option<Readiness> {
        ready_with(
            &self.handler_guard,
            self.socket.as_raw_fd(),
            !self.backlog.is_empty(),
        )
    }

    fn remove_handler(&mut self) {
        let mut guard = HandlerGuardState::None;
        std::mem::swap(&mut guard, &mut self.handler_guard);
        match guard {
            HandlerGuardState::ExternalHandler(mut guard) => {
                guard.unregister(&mut self.socket).ok();
            }
            HandlerGuardState::WakerMap(mut guard, _) => {
                guard.unregister(&mut self.socket).ok();
            }
            HandlerGuardState::None => {}
        }
    }

    fn poll_read_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<usize>> {
        if !self.backlog.is_empty() {
            return Poll::Ready(Ok(self.backlog_read_ready_len()));
        }

        let (state, selector, socket) = self.split_borrow();
        let map = state_as_waker_map(state, selector, socket).map_err(io_err_into_net_error)?;
        map.pop(InterestType::Readable);
        map.add(InterestType::Readable, cx.waker());

        match self.recv_into_backlog() {
            Ok(()) => Poll::Ready(Ok(self.backlog_read_ready_len())),
            Err(err) if err.kind() == io::ErrorKind::ConnectionAborted => Poll::Ready(Ok(0)),
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => Poll::Ready(Ok(0)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
            Err(err) => Poll::Ready(Err(io_err_into_net_error(err))),
        }
    }

    fn poll_write_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<usize>> {
        let (state, selector, socket) = self.split_borrow();
        let map = state_as_waker_map(state, selector, socket).map_err(io_err_into_net_error)?;
        #[cfg(not(target_os = "windows"))]
        map.pop(InterestType::Writable);
        map.add(InterestType::Writable, cx.waker());

        #[cfg(not(target_os = "windows"))]
        match poll_now(socket.as_raw_fd(), libc::POLLOUT | libc::POLLHUP) {
            Some(val) if (val & libc::POLLHUP) != 0 => {
                return Poll::Ready(Ok(0));
            }
            Some(val) if (val & libc::POLLOUT) != 0 => return Poll::Ready(Ok(10240)),
            _ => {}
        }

        // In windows we can not poll the socket as it is not supported and hence
        // what we do is immediately set the writable flag and relay on `mio` to
        // refresh that flag when the state changes. In Linux what we do is actually
        // make a non-blocking `poll` call to determine this state
        #[cfg(target_os = "windows")]
        if map.has_interest(InterestType::Writable) {
            return Poll::Ready(Ok(10240));
        }

        Poll::Pending
    }
}

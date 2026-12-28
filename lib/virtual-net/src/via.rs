//! All connections of a guest through one place outside of it.
//!
//! [`ViaNetworking`] reaches a single address of this machine, the door. A name that the guest asks for is not looked up:
//! it gets a made-up address of 198.18.0.0/15 (RFC 2544, never routed), which is remembered. A connection to such an address,
//! or to any other one, goes to the door and introduces itself the way a program does at an HTTP proxy:
//!
//! ```text
//! CONNECT api.example.com:443 HTTP/1.1
//! Host: api.example.com:443
//! Proxy-Authorization: ...
//! ```
//!
//! When the door answers 200 the guest has its connection; anything else is a refused connection. The door decides what
//! the guest may reach, whatever program asks, with or without a setting for a proxy. Everything else is closed: UDP,
//! ICMP, raw sockets, and the loopback addresses of the machine. With the loopback of a job (`job.rs`) the guest listens
//! there and connects to it, and without one that is closed too.

use std::{
    collections::HashMap,
    fmt,
    future::Future,
    mem::MaybeUninit,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    str::FromStr,
    sync::Mutex,
    task::Poll,
    time::Duration,
};

use tokio::{runtime::Handle, task::JoinHandle};

use crate::{
    NetworkError, Result, VirtualIcmpSocket, VirtualNetworking, VirtualRawSocket,
    VirtualTcpBoundSocket, VirtualTcpListener, VirtualTcpSocket, VirtualUdpSocket,
    host::LocalNetworking, ruleset::Ruleset,
};

/// The first made-up address and how many of the range are given to names. A guest that asks for more names gets an error.
const FIRST: u32 = u32::from_be_bytes([198, 18, 0, 1]);
const MOST_NAMES: usize = 4096;
/// The range of the made-up addresses, 198.18.0.0/15.
const RANGE: (u32, u32) = (
    u32::from_be_bytes([198, 18, 0, 0]),
    u32::from_be_bytes([198, 19, 255, 255]),
);
/// The door answers within this time and with no more than this many bytes.
const LONGEST_WAIT: Duration = Duration::from_secs(20);
const LONGEST_ANSWER: usize = 8 * 1024;
const LONGEST_AUTH: usize = 4096;

/// The value of `Proxy-Authorization`. It is not in the text of any error or log.
#[derive(Clone)]
pub struct Auth(String);

impl Auth {
    /// `None` for a text that cannot stand in a header line.
    pub fn new(value: &str) -> Option<Auth> {
        let fits = !value.is_empty()
            && value.len() <= LONGEST_AUTH
            && value.bytes().all(|b| (0x20..0x7f).contains(&b));
        fits.then(|| Auth(value.to_string()))
    }
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Auth(..)")
    }
}

#[derive(Debug, Default)]
struct Names {
    by_name: HashMap<String, Ipv4Addr>,
    /// The name at place N has the address `FIRST + N`.
    in_order: Vec<String>,
}

impl Names {
    fn address_of(&mut self, name: String) -> Option<Ipv4Addr> {
        if let Some(address) = self.by_name.get(&name) {
            return Some(*address);
        }
        if self.in_order.len() >= MOST_NAMES {
            return None;
        }
        let address = Ipv4Addr::from(FIRST + self.in_order.len() as u32);
        self.in_order.push(name.clone());
        self.by_name.insert(name, address);
        Some(address)
    }

    fn name_of(&self, address: Ipv4Addr) -> Option<&str> {
        let place = u32::from(address).checked_sub(FIRST)? as usize;
        self.in_order.get(place).map(String::as_str)
    }
}

/// Networking in which every connection goes to one door.
#[derive(Debug)]
pub struct ViaNetworking {
    /// `None`: nothing outside is reached.
    door: Option<SocketAddr>,
    auth: Option<Auth>,
    /// Reaches the door and nothing else.
    inner: LocalNetworking,
    names: Mutex<Names>,
    handle: Handle,
    wait: Duration,
    #[cfg(any(unix, windows))]
    job: Option<crate::job::JobLoopback>,
}

impl ViaNetworking {
    /// The door has to be an address of this machine: what it is told is not encrypted. Has to be called inside of a tokio
    /// runtime.
    pub fn new(door: SocketAddr, auth: Option<Auth>) -> Result<ViaNetworking> {
        if !door.ip().is_loopback() || door.port() == 0 {
            return Err(NetworkError::InvalidInput);
        }
        let rule = match door {
            SocketAddr::V4(door) => format!("ipv4:allow={}:{}/out", door.ip(), door.port()),
            SocketAddr::V6(door) => format!("ipv6:allow=[{}]:{}/out", door.ip(), door.port()),
        };
        let rules = Ruleset::from_str(&rule).map_err(|_| NetworkError::InvalidInput)?;
        Ok(ViaNetworking::with(Some(door), auth, rules))
    }

    /// The loopback of a job and nothing else. Has to be called inside of a tokio runtime.
    #[cfg(any(unix, windows))]
    pub fn of_job(job: crate::job::JobLoopback) -> Result<ViaNetworking> {
        let nothing = Ruleset::from_str("ipv4:deny=*:*,ipv6:deny=*:*")
            .map_err(|_| NetworkError::InvalidInput)?;
        Ok(ViaNetworking::with(None, None, nothing).with_job(job))
    }

    fn with(door: Option<SocketAddr>, auth: Option<Auth>, rules: Ruleset) -> ViaNetworking {
        ViaNetworking {
            door,
            auth,
            inner: LocalNetworking::with_ruleset(rules),
            names: Mutex::new(Names::default()),
            handle: Handle::current(),
            wait: LONGEST_WAIT,
            #[cfg(any(unix, windows))]
            job: None,
        }
    }

    /// Gives the guest the loopback of its job.
    #[cfg(any(unix, windows))]
    pub fn with_job(mut self, job: crate::job::JobLoopback) -> ViaNetworking {
        self.job = Some(job);
        self
    }

    /// Connects on the loopback of the job. A server that is busy gets the time that the door has.
    #[cfg(any(unix, windows))]
    async fn connect_in_job(
        &self,
        job: &crate::job::JobLoopback,
        peer: SocketAddr,
    ) -> Result<Box<dyn VirtualTcpSocket + Sync>> {
        let began = std::time::Instant::now();
        loop {
            match job.connect(peer) {
                Ok(stream) => return Ok(Box::new(stream)),
                Err(NetworkError::WouldBlock) if began.elapsed() < self.wait => {
                    // made inside of the runtime: a thread of a guest is not in its context
                    let pause = async { tokio::time::sleep(Duration::from_millis(5)).await };
                    let _ = self.handle.spawn(pause).await;
                }
                Err(NetworkError::WouldBlock) => return Err(NetworkError::TimedOut),
                Err(why) => return Err(why),
            }
        }
    }

    /// What the guest wants to reach, as it stands behind `CONNECT`. `None`: nothing that the door is asked for.
    fn target_of(&self, peer: SocketAddr) -> Option<String> {
        let ip = match peer.ip() {
            // `::ffff:198.18.0.1` is the address of a name too
            IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or(IpAddr::V6(ip), IpAddr::V4),
            ip => ip,
        };
        if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || peer.port() == 0 {
            return None;
        }
        let port = peer.port();
        match ip {
            IpAddr::V4(ip) if (RANGE.0..=RANGE.1).contains(&u32::from(ip)) => {
                let names = self.names.lock().ok()?;
                names.name_of(ip).map(|name| format!("{name}:{port}"))
            }
            IpAddr::V4(ip) => Some(format!("{ip}:{port}")),
            IpAddr::V6(ip) => Some(format!("[{ip}]:{port}")),
        }
    }

    fn greeting(&self, target: &str) -> String {
        let auth = self.auth.as_ref().map_or(String::new(), |Auth(value)| {
            format!("Proxy-Authorization: {value}\r\n")
        });
        format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{auth}\r\n")
    }

    /// Introduces the connection to the door.
    async fn introduce(
        &self,
        socket: &mut Box<dyn VirtualTcpSocket + Sync>,
        target: &str,
    ) -> Result<()> {
        // made inside of the task: a thread of a guest is not in the context of the runtime
        let wait = self.wait;
        let mut limit = Limit(
            self.handle
                .spawn(async move { tokio::time::sleep(wait).await }),
        );
        let greeting = self.greeting(target);
        let mut rest = greeting.as_bytes();
        while !rest.is_empty() {
            limit.or(|cx| socket.poll_write_ready(cx)).await?;
            match socket.try_send(rest) {
                Ok(0) => return Err(NetworkError::ConnectionRefused),
                Ok(sent) => rest = &rest[sent..],
                Err(NetworkError::WouldBlock) => {}
                Err(_) => return Err(NetworkError::ConnectionRefused),
            }
        }
        // byte by byte: what comes behind the empty line belongs to the guest
        let mut answer: Vec<u8> = Vec::new();
        while !answer.ends_with(b"\r\n\r\n") {
            if answer.len() >= LONGEST_ANSWER {
                return Err(NetworkError::ConnectionRefused);
            }
            if limit.or(|cx| socket.poll_read_ready(cx)).await? == 0 {
                return Err(NetworkError::ConnectionRefused);
            }
            let mut byte = [MaybeUninit::new(0u8)];
            match socket.try_recv(&mut byte, false) {
                Ok(0) => return Err(NetworkError::ConnectionRefused),
                // SAFETY: the byte was initialised above, and a socket only writes to it.
                Ok(_) => answer.push(unsafe { byte[0].assume_init() }),
                Err(NetworkError::WouldBlock) => {}
                Err(_) => return Err(NetworkError::ConnectionRefused),
            }
        }
        if is_welcome(&answer) {
            Ok(())
        } else {
            Err(NetworkError::ConnectionRefused)
        }
    }
}

/// `HTTP/1.1 200 ...`
fn is_welcome(answer: &[u8]) -> bool {
    let line = answer.split(|b| *b == b'\r').next().unwrap_or_default();
    let mut words = line.split(|b| *b == b' ');
    matches!(words.next(), Some(b"HTTP/1.1" | b"HTTP/1.0")) && words.next() == Some(b"200")
}

/// The name of a host in small letters, without the dot of the root at its end. `None` for a text that is none: it would
/// stand in the line of `CONNECT`.
fn name_of_host(host: &str) -> Option<String> {
    let host = host.strip_suffix('.').unwrap_or(host);
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    (host.len() <= 253 && host.split('.').all(label)).then(|| host.to_ascii_lowercase())
}

/// The end of the time for one introduction.
struct Limit(JoinHandle<()>);

impl Limit {
    /// Waits for `ready`, no longer than the limit. A runtime without a clock counts as a limit that is over.
    async fn or<T>(
        &mut self,
        mut ready: impl FnMut(&mut std::task::Context<'_>) -> Poll<Result<T>>,
    ) -> Result<T> {
        std::future::poll_fn(|cx| {
            if let Poll::Ready(done) = ready(cx) {
                return Poll::Ready(done.map_err(|_| NetworkError::ConnectionRefused));
            }
            match Pin::new(&mut self.0).poll(cx) {
                Poll::Ready(_) => Poll::Ready(Err(NetworkError::TimedOut)),
                Poll::Pending => Poll::Pending,
            }
        })
        .await
    }
}

impl Drop for Limit {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[async_trait::async_trait]
impl VirtualNetworking for ViaNetworking {
    async fn resolve(
        &self,
        host: &str,
        _port: Option<u16>,
        _dns_server: Option<IpAddr>,
    ) -> Result<Vec<IpAddr>> {
        let literal = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
        if let Ok(ip) = literal.unwrap_or(host).parse::<IpAddr>() {
            return Ok(vec![ip]);
        }
        let Some(name) = name_of_host(host) else {
            tracing::warn!("a name that is no name of a host was asked for");
            return Err(NetworkError::InvalidInput);
        };
        if name == "localhost" || name.ends_with(".localhost") {
            return Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        }
        let mut names = self.names.lock().map_err(|_| NetworkError::Lock)?;
        match names.address_of(name) {
            Some(address) => Ok(vec![IpAddr::V4(address)]),
            None => {
                tracing::warn!(most = MOST_NAMES, "the guest asked for too many names");
                Err(NetworkError::InsufficientMemory)
            }
        }
    }

    async fn connect_tcp(
        &self,
        _addr: SocketAddr,
        peer: SocketAddr,
    ) -> Result<Box<dyn VirtualTcpSocket + Sync>> {
        #[cfg(any(unix, windows))]
        if let Some(job) = &self.job
            && crate::job::JobLoopback::has(peer.ip())
            && peer.port() != 0
        {
            return self.connect_in_job(job, peer).await;
        }
        let (Some(target), Some(door)) = (self.target_of(peer), self.door) else {
            tracing::warn!(%peer, "connect_tcp: no address for the door");
            return Err(NetworkError::ConnectionRefused);
        };
        let from: IpAddr = match door {
            SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        let mut socket = self
            .inner
            .connect_tcp(SocketAddr::new(from, 0), door)
            .await?;
        if let Err(why) = self.introduce(&mut socket, &target).await {
            tracing::warn!(%target, %why, "connect_tcp: the door did not open");
            return Err(why);
        }
        // whoever reads next registers anew
        socket.remove_handler();
        Ok(socket)
    }

    async fn listen_tcp(
        &self,
        addr: SocketAddr,
        _only_v6: bool,
        _reuse_port: bool,
        _reuse_addr: bool,
    ) -> Result<Box<dyn VirtualTcpListener + Sync>> {
        #[cfg(any(unix, windows))]
        if let Some(job) = &self.job {
            return job.bind(addr)?.listen();
        }
        tracing::warn!(%addr, "listen_tcp: closed");
        Err(NetworkError::PermissionDenied)
    }

    async fn bind_tcp(
        &self,
        addr: SocketAddr,
        _only_v6: bool,
        _reuse_port: bool,
        _reuse_addr: bool,
    ) -> Result<Box<dyn VirtualTcpBoundSocket + Sync>> {
        #[cfg(any(unix, windows))]
        if let Some(job) = &self.job {
            return Ok(Box::new(job.bind(addr)?));
        }
        tracing::warn!(%addr, "bind_tcp: closed");
        Err(NetworkError::PermissionDenied)
    }

    async fn bind_udp(
        &self,
        addr: SocketAddr,
        _reuse_port: bool,
        _reuse_addr: bool,
    ) -> Result<Box<dyn VirtualUdpSocket + Sync>> {
        tracing::warn!(%addr, "bind_udp: closed");
        Err(NetworkError::PermissionDenied)
    }

    async fn bind_icmp(&self, _addr: IpAddr) -> Result<Box<dyn VirtualIcmpSocket + Sync>> {
        Err(NetworkError::PermissionDenied)
    }

    async fn bind_raw(&self) -> Result<Box<dyn VirtualRawSocket + Sync>> {
        Err(NetworkError::PermissionDenied)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::mpsc,
    };

    use super::*;
    use crate::VirtualConnectedSocketExt;

    async fn give(socket: &mut Box<dyn VirtualTcpSocket + Sync>, mut data: &[u8]) {
        while !data.is_empty() {
            let sent = socket.send(data).await.unwrap();
            data = &data[sent..];
        }
    }

    async fn take(socket: &mut Box<dyn VirtualTcpSocket + Sync>, count: usize) -> Vec<u8> {
        let mut out = Vec::new();
        while out.len() < count {
            let mut piece = vec![MaybeUninit::new(0u8); count - out.len()];
            let got = socket.recv(&mut piece, false).await.unwrap();
            assert!(got > 0, "the other side is gone after {} bytes", out.len());
            // SAFETY: the bytes were initialised above.
            out.extend(piece[..got].iter().map(|b| unsafe { b.assume_init() }));
        }
        out
    }

    const ANY: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

    /// A door that answers every introduction with `answer` and then sends back what it gets. It tells what it was told.
    fn door(answer: &'static [u8]) -> (SocketAddr, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let (tell, told) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (mut stream, tell) = (stream.unwrap(), tell.clone());
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut byte = [0u8];
                    while !head.ends_with(b"\r\n\r\n") {
                        if stream.read(&mut byte).unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let _ = tell.send(String::from_utf8(head).unwrap());
                    // in two pieces: an answer does not come as a whole
                    let half = answer.len() / 2;
                    let _ = stream.write_all(&answer[..half]);
                    std::thread::sleep(Duration::from_millis(20));
                    let _ = stream.write_all(&answer[half..]);
                    let mut piece = [0u8; 4096];
                    while let Ok(got @ 1..) = stream.read(&mut piece) {
                        let _ = stream.write_all(&piece[..got]);
                    }
                });
            }
        });
        (at, told)
    }

    const OK: &[u8] = b"HTTP/1.1 200 Connection established\r\nX: y\r\n\r\n";

    fn via(door: SocketAddr) -> ViaNetworking {
        ViaNetworking::new(door, Auth::new("Bearer run-secret")).unwrap()
    }

    async fn first(net: &ViaNetworking, name: &str) -> IpAddr {
        net.resolve(name, Some(443), None).await.unwrap()[0]
    }

    #[tokio::test]
    async fn a_name_goes_to_the_door_and_the_connection_works_both_ways() {
        let (at, told) = door(OK);
        let net = via(at);
        let ip = first(&net, "API.example.com.").await;
        assert_eq!(ip.to_string(), "198.18.0.1");
        assert_eq!(
            first(&net, "api.example.com").await,
            ip,
            "one name, one address"
        );
        assert_eq!(first(&net, "other.example").await.to_string(), "198.18.0.2");
        let mut socket = net
            .connect_tcp(ANY, SocketAddr::new(ip, 443))
            .await
            .unwrap();
        assert_eq!(
            told.recv().unwrap(),
            "CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\nProxy-Authorization: Bearer run-secret\r\n\r\n"
        );
        let sent: Vec<u8> = (0..200_000u32).map(|n| n as u8).collect();
        give(&mut socket, b"hello").await;
        assert_eq!(take(&mut socket, 5).await, b"hello");
        for piece in sent.chunks(10_000) {
            give(&mut socket, piece).await;
            assert!(take(&mut socket, piece.len()).await == piece);
        }
    }

    /// The threads of a guest wait for these futures outside of the context of the runtime.
    #[test]
    fn a_thread_that_is_not_of_the_runtime_connects_too() {
        struct Unpark(std::thread::Thread);
        impl std::task::Wake for Unpark {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.unpark();
            }
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (at, told) = door(OK);
        let net = runtime.block_on(async { via(at) });
        let waker = std::sync::Arc::new(Unpark(std::thread::current())).into();
        let mut cx = std::task::Context::from_waker(&waker);
        let mut connect = Box::pin(async {
            let ip = first(&net, "a.example").await;
            net.connect_tcp(ANY, SocketAddr::new(ip, 443)).await
        });
        let socket = loop {
            match connect.as_mut().poll(&mut cx) {
                Poll::Ready(done) => break done,
                Poll::Pending => std::thread::park_timeout(Duration::from_secs(1)),
            }
        };
        assert!(socket.is_ok());
        assert!(told.recv().unwrap().starts_with("CONNECT a.example:443 "));
    }

    #[tokio::test]
    async fn what_the_other_side_says_at_once_reaches_the_guest() {
        let (at, _told) = door(b"HTTP/1.1 200 OK\r\n\r\nSSH-2.0-first\r\n");
        let net = via(at);
        let ip = first(&net, "git.example").await;
        let mut socket = net.connect_tcp(ANY, SocketAddr::new(ip, 22)).await.unwrap();
        assert_eq!(take(&mut socket, 15).await, b"SSH-2.0-first\r\n");
    }

    #[tokio::test]
    async fn plain_addresses_are_told_as_they_are_and_those_of_the_machine_never() {
        let (at, told) = door(OK);
        let net = via(at);
        for (peer, says) in [
            ("192.0.2.7:80", "CONNECT 192.0.2.7:80 HTTP/1.1"),
            ("[2001:db8::7]:443", "CONNECT [2001:db8::7]:443 HTTP/1.1"),
        ] {
            net.connect_tcp(ANY, peer.parse().unwrap()).await.unwrap();
            assert_eq!(told.recv().unwrap().lines().next(), Some(says));
        }
        first(&net, "a.example").await;
        net.connect_tcp(ANY, "[::ffff:198.18.0.1]:1".parse().unwrap())
            .await
            .unwrap();
        assert!(told.recv().unwrap().starts_with("CONNECT a.example:1 "));
        let door = at.to_string();
        for peer in [
            door.as_str(),
            "127.0.0.1:22",
            "[::1]:22",
            "[::ffff:127.0.0.1]:22",
            "0.0.0.0:22",
            "224.0.0.1:5353",
            "198.18.0.2:443",
            "198.19.255.255:443",
            "198.18.0.0:443",
            "192.0.2.7:0",
        ] {
            let refused = net
                .connect_tcp(ANY, peer.parse().unwrap())
                .await
                .unwrap_err();
            assert_eq!(refused, NetworkError::ConnectionRefused, "{peer}");
        }
        assert!(
            told.recv_timeout(Duration::from_millis(50)).is_err(),
            "the door was not asked"
        );
        assert_eq!(
            first(&net, "localhost").await,
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(first(&net, "192.0.2.7").await.to_string(), "192.0.2.7");
        assert_eq!(
            first(&net, "[2001:db8::7]").await.to_string(),
            "2001:db8::7"
        );
    }

    #[tokio::test]
    async fn a_text_that_is_no_name_reaches_nobody() {
        let (at, _told) = door(OK);
        let net = via(at);
        let label = "a".repeat(64);
        let long = format!("{}com", "abcdefg.".repeat(32));
        for bad in [
            "",
            ".",
            "a..b",
            "a b",
            "a\r\nX: y",
            "a\nb",
            "a\0b",
            "a:443",
            "a/b",
            "a@b",
            "ä.example",
            label.as_str(),
            long.as_str(),
        ] {
            assert_eq!(
                net.resolve(bad, None, None).await.unwrap_err(),
                NetworkError::InvalidInput,
                "{bad:?}"
            );
        }
        assert!(net.names.lock().unwrap().in_order.is_empty());
        for good in [
            "a",
            "xn--bcher-kva.example",
            "_dns.example",
            "a".repeat(63).as_str(),
        ] {
            net.resolve(good, None, None).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_guest_with_too_many_names_gets_an_error_and_keeps_those_it_has() {
        let (at, _told) = door(OK);
        let net = via(at);
        for n in 0..MOST_NAMES {
            net.resolve(&format!("n{n}.example"), None, None)
                .await
                .unwrap();
        }
        assert_eq!(
            net.resolve("more.example", None, None).await.unwrap_err(),
            NetworkError::InsufficientMemory
        );
        assert_eq!(
            first(&net, "n4095.example").await,
            IpAddr::V4(Ipv4Addr::from(FIRST + 4095))
        );
        let last = net.target_of(SocketAddr::new(first(&net, "n4095.example").await, 443));
        assert_eq!(last.as_deref(), Some("n4095.example:443"));
    }

    #[tokio::test]
    async fn every_other_answer_is_a_refused_connection() {
        for answer in [
            &b"HTTP/1.1 403 Forbidden\r\n\r\n"[..],
            b"HTTP/1.1 2000 OK\r\n\r\n",
            b"HTTP/2 200 OK\r\n\r\n",
            b"200 OK\r\n\r\n",
            b"\r\n\r\n",
        ] {
            let (at, _told) = door(answer);
            let net = via(at);
            let ip = first(&net, "a.example").await;
            let refused = net
                .connect_tcp(ANY, SocketAddr::new(ip, 443))
                .await
                .unwrap_err();
            assert_eq!(
                refused,
                NetworkError::ConnectionRefused,
                "{:?}",
                String::from_utf8_lossy(answer)
            );
        }
        // nobody is at the door
        let gone = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let net = via(gone);
        let ip = first(&net, "a.example").await;
        let refused = net
            .connect_tcp(ANY, SocketAddr::new(ip, 443))
            .await
            .unwrap_err();
        assert_eq!(refused, NetworkError::ConnectionRefused);
    }

    #[tokio::test]
    async fn an_answer_without_an_end_ends_at_a_size_and_at_a_time() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                std::thread::spawn(move || {
                    while stream
                        .as_ref()
                        .unwrap()
                        .write_all(b"HTTP/1.1 200 OK\r\nX: y")
                        .is_ok()
                    {}
                });
            }
        });
        let net = via(at);
        let ip = first(&net, "a.example").await;
        let refused = net
            .connect_tcp(ANY, SocketAddr::new(ip, 443))
            .await
            .unwrap_err();
        assert_eq!(refused, NetworkError::ConnectionRefused);
        // one that says the first half and nothing more
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                stream.write_all(b"HTTP/1.1 200 OK\r\n").unwrap();
                kept.push(stream);
            }
        });
        let mut net = via(at);
        net.wait = Duration::from_millis(200);
        let ip = first(&net, "a.example").await;
        let began = std::time::Instant::now();
        let refused = net
            .connect_tcp(ANY, SocketAddr::new(ip, 443))
            .await
            .unwrap_err();
        assert_eq!(refused, NetworkError::TimedOut);
        assert!(
            began.elapsed() >= Duration::from_millis(200)
                && began.elapsed() < Duration::from_secs(10)
        );
    }

    #[tokio::test]
    async fn everything_but_a_connection_is_closed() {
        let (at, _told) = door(OK);
        let net = via(at);
        for addr in ["127.0.0.1:0", "0.0.0.0:8080", "[::1]:0"] {
            let addr = addr.parse().unwrap();
            assert_eq!(
                net.listen_tcp(addr, false, false, false).await.unwrap_err(),
                NetworkError::PermissionDenied
            );
            assert_eq!(
                net.bind_tcp(addr, false, false, false).await.unwrap_err(),
                NetworkError::PermissionDenied
            );
            assert_eq!(
                net.bind_udp(addr, false, false).await.unwrap_err(),
                NetworkError::PermissionDenied
            );
        }
        assert_eq!(
            net.bind_icmp(Ipv4Addr::LOCALHOST.into()).await.unwrap_err(),
            NetworkError::PermissionDenied
        );
        assert_eq!(
            net.bind_raw().await.unwrap_err(),
            NetworkError::PermissionDenied
        );
    }

    #[tokio::test]
    async fn the_door_is_on_this_machine_and_the_secret_is_shown_nowhere() {
        for bad in [
            "192.0.2.1:80",
            "0.0.0.0:80",
            "127.0.0.1:0",
            "[2001:db8::1]:80",
        ] {
            assert_eq!(
                ViaNetworking::new(bad.parse().unwrap(), None).unwrap_err(),
                NetworkError::InvalidInput,
                "{bad}"
            );
        }
        assert!(ViaNetworking::new("[::1]:80".parse().unwrap(), None).is_ok());
        for bad in ["", "a\r\nX: y", "a\n", "ä", "a\0"] {
            assert!(Auth::new(bad).is_none(), "{bad:?}");
        }
        assert!(Auth::new(&"a".repeat(LONGEST_AUTH + 1)).is_none());
        let net = via("127.0.0.1:9".parse().unwrap());
        assert!(!format!("{net:?}").contains("run-secret"));
        assert!(net.greeting("a:1").contains("run-secret"));
        assert!(
            !ViaNetworking::new("127.0.0.1:9".parse().unwrap(), None)
                .unwrap()
                .greeting("a:1")
                .contains("Proxy")
        );
    }
}

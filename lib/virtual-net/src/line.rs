//! All connections of a guest over one line to the program that runs the engine, the runner.
//!
//! The line is a pair of joined stream sockets: the runner made it, kept one end and gave the other to the engine. The
//! engine asks for a connection or a port in a few words (`line_words.rs`), and the runner sends finished connections
//! back, as open handles. So the engine needs none of `socket`, `connect`, `bind`, `listen` and `accept`, and a lock
//! around it can refuse them all.
//!
//! ```text
//! guest: connect to 127.0.0.1:3306     engine: 17, connect, 127.0.0.1, 3306     runner: 17, here + a handle
//! guest: listen on 127.0.0.1:8080      engine: 18, take, 127.0.0.1, 8080        runner: 18, taken, 8080
//!                                      engine: 18, listens                      runner: 18, visit + a handle
//! ```
//!
//! The runner decides what the guest may reach, and it looks names up. A name gets a made-up address here, as with the
//! door of `via.rs`. The guest listens on `127.0.0.1` and `[::1]` only. UDP, ICMP and raw sockets are closed.

use std::{
    collections::HashMap,
    fmt,
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{Arc, Mutex, MutexGuard, mpsc},
    time::Duration,
};

use tokio::{
    runtime::Handle,
    sync::{Semaphore, oneshot},
};
use virtual_mio::Selector;

use crate::{
    NetworkError, Result, VirtualIcmpSocket, VirtualNetworking, VirtualRawSocket,
    VirtualTcpBoundSocket, VirtualTcpListener, VirtualTcpSocket, VirtualUdpSocket,
    job::{JobLoopback, JobStream, Ports, local, plain},
    line_words::{Answer, HELLO, No, Question, WORD},
    loopback::{KeepingListener, LoopbackTcpListener},
    via::{Limit, Names},
};

/// The runner answers within 20 seconds. After this time the guest hears that it took too long.
const LONGEST_WAIT: Duration = Duration::from_secs(25);
/// How many questions wait for an answer at most. The next one waits here.
const MOST_ASKED: usize = 64;
/// How many visitors of a port wait for `accept` at most. The next one is closed.
const MOST_VISITORS: usize = 128;

/// Why the line ended.
#[derive(Debug)]
pub enum End {
    /// The runner closed its end, or it is gone.
    Closed,
    /// The first bytes of the runner.
    OtherWords([u8; WORD]),
    NoWord([u8; WORD]),
    Broken(io::Error),
}

impl fmt::Display for End {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            End::Closed => f.write_str("the program that runs this engine closed the line"),
            End::OtherWords(said) if said[..6] == HELLO[..6] => {
                let version = |hello: &[u8; WORD]| u16::from_be_bytes([hello[6], hello[7]]);
                let (theirs, ours) = (version(said), version(&HELLO));
                write!(
                    f,
                    "the line has version {theirs}, and this engine speaks version {ours}"
                )
            }
            End::OtherWords(_) => f.write_str("what is at the other end is no line of a runner"),
            End::NoWord(said) => write!(
                f,
                "the runner said {said:02x?}, which is no word of the line"
            ),
            End::Broken(why) => write!(f, "the line broke: {why}"),
        }
    }
}

/// What the runner gave for a question.
enum Given {
    Connection(OwnedFd),
    Port(u16),
}

type Told = Box<dyn FnOnce(Result<Given>) + Send>;

#[derive(Default)]
struct State {
    /// The number of the last question.
    last: u32,
    asked: HashMap<u32, Told>,
    ports: HashMap<u32, LoopbackTcpListener>,
    is_over: bool,
}

struct Shared {
    stream: UnixStream,
    /// Held for the length of one question: two never mix.
    saying: Mutex<()>,
    state: Mutex<State>,
    places: Semaphore,
    selector: Arc<Selector>,
    outgoing: Ports,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Line({})", self.stream.as_raw_fd())
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|broken| broken.into_inner())
    }

    fn write(&self, bytes: &[u8]) -> Result<()> {
        let _whole = self.saying.lock();
        io::Write::write_all(&mut &self.stream, bytes).map_err(|_| NetworkError::ConnectionAborted)
    }

    /// Asks a question. `told` gets the answer, also when the line ends before there is one.
    fn ask(&self, question: impl FnOnce(u32) -> Question, told: Told) -> Result<u32> {
        let (number, bytes) = {
            let mut state = self.state();
            if state.is_over {
                return Err(NetworkError::ConnectionAborted);
            }
            // a number is not used again while its question or its port is there
            let mut number = state.last;
            loop {
                number = number.checked_add(1).unwrap_or(1);
                if !state.asked.contains_key(&number) && !state.ports.contains_key(&number) {
                    break;
                }
            }
            let bytes = question(number)
                .to_bytes()
                .ok_or(NetworkError::InvalidInput)?;
            state.last = number;
            state.asked.insert(number, told);
            (number, bytes)
        };
        if let Err(why) = self.write(&bytes) {
            self.state().asked.remove(&number);
            return Err(why);
        }
        Ok(number)
    }

    /// What one word of the runner does. A handle that belongs to nothing any more is closed.
    fn hear(&self, answer: Answer, handle: Option<OwnedFd>) {
        let mut state = self.state();
        let (number, given) = match answer {
            Answer::Visit { taken } => {
                let port = state.ports.get(&taken).cloned();
                drop(state);
                if let (Some(port), Some(handle)) = (port, handle) {
                    self.visit(&port, handle);
                }
                return;
            }
            // the system drops the handle of a process that has too many open
            Answer::Here { number } => (
                number,
                handle
                    .map(Given::Connection)
                    .ok_or(NetworkError::TooManyOpenFiles),
            ),
            Answer::Taken { number, port } => (number, Ok(Given::Port(port))),
            Answer::No { number, why } => (number, Err(error_of(why))),
        };
        let told = state.asked.remove(&number);
        drop(state);
        if let Some(told) = told {
            told(given);
        }
    }

    fn visit(&self, port: &LoopbackTcpListener, handle: OwnedFd) {
        use crate::VirtualTcpListener;
        let Ok(own) = port.addr_local() else { return };
        let peer = SocketAddr::new(local(own.ip()), self.outgoing.next());
        let own = SocketAddr::new(local(own.ip()), own.port());
        if let Ok(stream) = self.connection(handle, own, peer) {
            port.push(Box::new(stream), peer, MOST_VISITORS);
        }
    }

    fn connection(&self, handle: OwnedFd, own: SocketAddr, peer: SocketAddr) -> Result<JobStream> {
        JobStream::of_handle(self.selector.clone(), handle, own, peer)
            .map_err(crate::io_err_into_net_error)
    }

    /// Everybody who waits hears that the line is gone.
    fn end(&self) {
        let asked = {
            let mut state = self.state();
            state.is_over = true;
            state.ports.clear();
            std::mem::take(&mut state.asked)
        };
        for told in asked.into_values() {
            told(Err(NetworkError::ConnectionAborted));
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.selector.shutdown();
    }
}

fn error_of(why: No) -> NetworkError {
    match why {
        No::Refused | No::NameNotKnown => NetworkError::ConnectionRefused,
        No::PortInUse => NetworkError::AddressInUse,
        No::TimedOut => NetworkError::TimedOut,
        No::TooMany => NetworkError::InsufficientMemory,
    }
}

/// Networking in which every connection comes over the line.
#[derive(Debug)]
pub struct LineNetworking {
    shared: Arc<Shared>,
    names: Mutex<Names>,
    handle: Handle,
    wait: Duration,
}

impl LineNetworking {
    /// Has to be called inside of a tokio runtime. `ended` is called once when the line ends before this value goes: the
    /// runner is gone then, and nobody can reach the guest any more.
    pub fn new(line: OwnedFd, ended: impl FnOnce(End) + Send + 'static) -> io::Result<Self> {
        let stream = UnixStream::from(line);
        // `peer_addr`: this end is joined to another one
        stream.peer_addr()?;
        stream.set_nonblocking(false)?;
        let shared = Arc::new(Shared {
            stream,
            saying: Mutex::new(()),
            state: Mutex::default(),
            places: Semaphore::new(MOST_ASKED),
            selector: Selector::new(),
            outgoing: Ports::default(),
        });
        io::Write::write_all(&mut &shared.stream, &HELLO)?;
        let reader = shared.clone();
        std::thread::Builder::new()
            .name("line".to_string())
            .spawn(move || {
                let end = listen(&reader);
                let was_over = reader.state().is_over;
                reader.end();
                if !was_over {
                    ended(end);
                }
            })?;
        Ok(LineNetworking {
            shared,
            names: Mutex::default(),
            handle: Handle::current(),
            wait: LONGEST_WAIT,
        })
    }

    async fn ask(&self, question: impl FnOnce(u32) -> Question) -> Result<(u32, Given)> {
        let _place = self
            .shared
            .places
            .acquire()
            .await
            .map_err(|_| NetworkError::Lock)?;
        let (tell, mut told) = oneshot::channel();
        let number = self
            .shared
            .ask(question, Box::new(move |given| drop(tell.send(given))))?;
        let mut limit = Limit::after(&self.handle, self.wait);
        let given = limit.or(|cx| std::pin::Pin::new(&mut told).poll(cx)).await;
        match given {
            Some(given) => Ok((number, given.map_err(|_| NetworkError::ConnectionAborted)??)),
            None => {
                self.shared.state().asked.remove(&number);
                Err(NetworkError::TimedOut)
            }
        }
    }

    async fn take(&self, addr: SocketAddr) -> Result<LineBound> {
        let ip = plain(addr.ip());
        if !JobLoopback::has(ip) {
            return Err(NetworkError::AddressNotAvailable);
        }
        let (host, port) = (local(ip).to_string(), addr.port());
        match self
            .ask(|number| Question::Take { number, host, port })
            .await?
        {
            (number, Given::Port(port)) => Ok(LineBound {
                port: Some(TakenPort {
                    number,
                    shared: self.shared.clone(),
                }),
                addr: SocketAddr::new(ip, port),
                ttl: 64,
                wait: self.wait,
            }),
            (_, Given::Connection(_)) => Err(NetworkError::InvalidData),
        }
    }
}

impl Drop for LineNetworking {
    fn drop(&mut self) {
        self.shared.end();
        let _ = self.shared.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// The host and the port that a guest wants to reach, as the runner is asked for them.
fn asked_of(peer: SocketAddr, names: &Mutex<Names>) -> Option<(String, u16)> {
    if peer.port() == 0 {
        return None;
    }
    if JobLoopback::has(peer.ip()) {
        return Some((local(peer.ip()).to_string(), peer.port()));
    }
    let host = names.lock().ok()?.host_of(peer.ip())?;
    Some((host, peer.port()))
}

/// Reads the line until it ends.
fn listen(shared: &Shared) -> End {
    let (mut word, mut handle) = (HELLO, None);
    let mut is_first = true;
    loop {
        match read_word(&shared.stream, &mut word, &mut handle) {
            Ok(true) => {}
            Ok(false) => return End::Closed,
            Err(why) => return End::Broken(why),
        }
        if std::mem::take(&mut is_first) {
            if word != HELLO {
                return End::OtherWords(word);
            }
            continue;
        }
        let Some(answer) = Answer::from_bytes(word) else {
            return End::NoWord(word);
        };
        shared.hear(answer, handle.take());
    }
}

/// Reads one word, and the handle that came with it. `false`: the line ended.
fn read_word(
    stream: &UnixStream,
    word: &mut [u8; WORD],
    handle: &mut Option<OwnedFd>,
) -> io::Result<bool> {
    let mut have = 0;
    while have < WORD {
        match receive(stream, &mut word[have..], handle) {
            Ok(0) => return Ok(false),
            Ok(got) => have += got,
            Err(why) if why.kind() == io::ErrorKind::Interrupted => {}
            Err(why) => return Err(why),
        }
    }
    Ok(true)
}

/// Room for one handle beside the bytes, aligned as the system wants it.
#[repr(align(8))]
struct Room([u8; 32]);

/// `recvmsg` with room for one handle. A second one is closed by the system.
fn receive(
    stream: &UnixStream,
    bytes: &mut [u8],
    handle: &mut Option<OwnedFd>,
) -> io::Result<usize> {
    #[cfg(target_os = "linux")]
    const FLAGS: libc::c_int = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    const FLAGS: libc::c_int = 0;
    let mut room = Room([0; 32]);
    let mut part = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: the message is zero but for `part` and `room`, which outlive the call. The system fills in how much it wrote to
    // `room`, and CMSG_FIRSTHDR stays in it. The descriptor in a message of SCM_RIGHTS is new and belongs to nobody else.
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        message.msg_control = room.0.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_LEN(size_of::<libc::c_int>() as u32) as _;
        let got = libc::recvmsg(stream.as_raw_fd(), &mut message, FLAGS);
        if got < 0 {
            return Err(io::Error::last_os_error());
        }
        if let Some(header) = libc::CMSG_FIRSTHDR(&message).as_ref()
            && header.cmsg_level == libc::SOL_SOCKET
            && header.cmsg_type == libc::SCM_RIGHTS
        {
            let descriptor = libc::CMSG_DATA(header)
                .cast::<libc::c_int>()
                .read_unaligned();
            #[cfg(not(target_os = "linux"))]
            libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC);
            *handle = Some(OwnedFd::from_raw_fd(descriptor));
        }
        Ok(got as usize)
    }
}

/// A port that the runner gave to the guest, until this value goes.
#[derive(Debug)]
pub struct TakenPort {
    number: u32,
    shared: Arc<Shared>,
}

impl Drop for TakenPort {
    fn drop(&mut self) {
        self.shared.state().ports.remove(&self.number);
        // the line may be gone, and the port with it
        let _ = self.shared.write(
            &Question::Frees { taken: self.number }
                .to_bytes()
                .unwrap_or_default(),
        );
    }
}

/// A port of the guest that does not listen yet.
#[derive(Debug)]
pub struct LineBound {
    port: Option<TakenPort>,
    addr: SocketAddr,
    ttl: u32,
    wait: Duration,
}

impl VirtualTcpBoundSocket for LineBound {
    fn addr_local(&self) -> Result<SocketAddr> {
        Ok(self.addr)
    }

    fn listen(&mut self) -> Result<Box<dyn VirtualTcpListener + Sync>> {
        let port = self.port.take().ok_or(NetworkError::InvalidFd)?;
        let listener = LoopbackTcpListener::new(self.addr, self.ttl.min(255) as u8);
        let (number, shared) = (port.number, port.shared.clone());
        shared.state().ports.insert(number, listener.clone());
        let listens = Question::Listens { taken: number }
            .to_bytes()
            .unwrap_or_default();
        shared.write(&listens)?;
        Ok(Box::new(KeepingListener::new(listener, port)))
    }

    /// Waits for the runner: the trait has no place for a connection that is not there yet.
    fn connect(&mut self, peer: SocketAddr) -> Result<Box<dyn VirtualTcpSocket + Sync>> {
        // a name has an address only in `LineNetworking`, and a program that takes a port first connects to its own machine
        let (host, port) =
            asked_of(peer, &Mutex::default()).ok_or(NetworkError::ConnectionRefused)?;
        let shared = self
            .port
            .as_ref()
            .ok_or(NetworkError::InvalidFd)?
            .shared
            .clone();
        let (tell, told) = mpsc::channel();
        let number = shared.ask(
            |number| Question::Connect { number, host, port },
            Box::new(move |given| drop(tell.send(given))),
        )?;
        let given = told.recv_timeout(self.wait).map_err(|_| {
            shared.state().asked.remove(&number);
            NetworkError::TimedOut
        })??;
        let Given::Connection(handle) = given else {
            return Err(NetworkError::InvalidData);
        };
        let own = SocketAddr::new(local(self.addr.ip()), self.addr.port());
        self.port = None;
        Ok(Box::new(shared.connection(handle, own, peer)?))
    }

    fn set_ttl(&mut self, ttl: u32) -> Result<()> {
        self.ttl = ttl;
        Ok(())
    }

    fn ttl(&self) -> Result<u32> {
        Ok(self.ttl)
    }
}

#[async_trait::async_trait]
impl VirtualNetworking for LineNetworking {
    async fn resolve(
        &self,
        host: &str,
        _port: Option<u16>,
        _dns_server: Option<IpAddr>,
    ) -> Result<Vec<IpAddr>> {
        let mut names = self.names.lock().map_err(|_| NetworkError::Lock)?;
        names.resolve(host).map(|ip| vec![ip])
    }

    async fn connect_tcp(
        &self,
        _addr: SocketAddr,
        peer: SocketAddr,
    ) -> Result<Box<dyn VirtualTcpSocket + Sync>> {
        let (host, port) = asked_of(peer, &self.names).ok_or(NetworkError::ConnectionRefused)?;
        match self
            .ask(|number| Question::Connect { number, host, port })
            .await?
        {
            (_, Given::Connection(handle)) => {
                let own = SocketAddr::new(local(peer.ip()), self.shared.outgoing.next());
                Ok(Box::new(self.shared.connection(handle, own, peer)?))
            }
            (_, Given::Port(_)) => Err(NetworkError::InvalidData),
        }
    }

    async fn listen_tcp(
        &self,
        addr: SocketAddr,
        _only_v6: bool,
        _reuse_port: bool,
        _reuse_addr: bool,
    ) -> Result<Box<dyn VirtualTcpListener + Sync>> {
        self.take(addr).await?.listen()
    }

    async fn bind_tcp(
        &self,
        addr: SocketAddr,
        _only_v6: bool,
        _reuse_port: bool,
        _reuse_addr: bool,
    ) -> Result<Box<dyn VirtualTcpBoundSocket + Sync>> {
        Ok(Box::new(self.take(addr).await?))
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
#[path = "line_test.rs"]
mod tests;

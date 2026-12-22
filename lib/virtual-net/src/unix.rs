//! AF_UNIX stream sockets between the processes of one engine.
//!
//! A [`UnixSocketRegistry`] maps socket names (a guest path, or an abstract
//! name that starts with a NUL byte) to listeners. Connecting to a name queues
//! one half of an in-memory stream pair on the listener and returns the other.
//! The halves are the same [`TcpSocketHalf`] the loopback network uses, so
//! reads, writes, polling and accept behave as for any other stream socket.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};

use crate::loopback::LoopbackTcpListener;
use crate::tcp_pair::TcpSocketHalf;
use crate::{InterestHandler, NetworkError, VirtualIoSource, VirtualTcpListener, VirtualTcpSocket};

/// The IP address the in-memory halves carry; AF_UNIX sockets have none, and
/// the engine reports their paths instead.
pub const UNIX_PLACEHOLDER_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

/// The longest socket name, as `sun_path` holds it (108 bytes with its NUL).
pub const UNIX_PATH_MAX: usize = 107;

#[derive(Debug, Default)]
struct RegistryState {
    next_id: u64,
    listeners: HashMap<Vec<u8>, Listener>,
    /// The abstract names that a socket is bound to.
    bound: HashSet<Vec<u8>>,
}

#[derive(Debug)]
struct Listener {
    id: u64,
    /// The name as the program gave it to `bind`.
    shown: Vec<u8>,
    inner: LoopbackTcpListener,
}

/// The listening AF_UNIX sockets of one engine, by name.
#[derive(Debug, Default)]
pub struct UnixSocketRegistry {
    state: Mutex<RegistryState>,
}

impl UnixSocketRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Takes an abstract `name` for a socket that is bound to it, until the
    /// claim goes. (A path is taken by its node in the file system.)
    pub fn claim(self: &Arc<Self>, name: &[u8]) -> Result<NameClaim, NetworkError> {
        let mut state = self.state.lock().unwrap();
        if !state.bound.insert(name.to_vec()) {
            return Err(NetworkError::AddressInUse);
        }
        Ok(NameClaim {
            registry: Arc::downgrade(self),
            name: name.to_vec(),
        })
    }

    /// Listens on `name`, which the program wrote as `shown`. Fails with
    /// `AddressInUse` while another listener holds it.
    pub fn listen(
        self: &Arc<Self>,
        name: Vec<u8>,
        shown: Vec<u8>,
    ) -> Result<UnixListener, NetworkError> {
        let mut state = self.state.lock().unwrap();
        if state.listeners.contains_key(&name) {
            return Err(NetworkError::AddressInUse);
        }
        state.next_id += 1;
        let id = state.next_id;
        let inner = LoopbackTcpListener::new(UNIX_PLACEHOLDER_ADDR, 64);
        state.listeners.insert(
            name.clone(),
            Listener {
                id,
                shown,
                inner: inner.clone(),
            },
        );
        Ok(UnixListener {
            registry: Arc::downgrade(self),
            name,
            id,
            inner,
        })
    }

    /// Connects to the listener on `name`, and gives the name as the listener
    /// was given it. Fails with `ConnectionRefused` when nothing listens there.
    pub fn connect(&self, name: &[u8]) -> Result<(TcpSocketHalf, Vec<u8>), NetworkError> {
        let state = self.state.lock().unwrap();
        let listener = state
            .listeners
            .get(name)
            .ok_or(NetworkError::ConnectionRefused)?;
        let socket = listener.inner.connect_to(UNIX_PLACEHOLDER_ADDR);
        Ok((socket, listener.shown.clone()))
    }

    /// Whether a listener holds `name`.
    pub fn is_listening(&self, name: &[u8]) -> bool {
        self.state.lock().unwrap().listeners.contains_key(name)
    }

    fn release(&self, name: &[u8], id: u64) {
        let mut state = self.state.lock().unwrap();
        if state.listeners.get(name).map(|listener| listener.id) == Some(id) {
            state.listeners.remove(name);
        }
    }
}

/// An abstract name that a socket is bound to. Dropping it frees the name.
#[derive(Debug)]
pub struct NameClaim {
    registry: Weak<UnixSocketRegistry>,
    name: Vec<u8>,
}

impl Drop for NameClaim {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            registry.state.lock().unwrap().bound.remove(&self.name);
        }
    }
}

/// A listening AF_UNIX socket. Dropping it (closing the last fd) frees its name.
#[derive(Debug)]
pub struct UnixListener {
    registry: Weak<UnixSocketRegistry>,
    name: Vec<u8>,
    id: u64,
    inner: LoopbackTcpListener,
}

impl UnixListener {
    pub fn name(&self) -> &[u8] {
        &self.name
    }
}

impl Drop for UnixListener {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            registry.release(&self.name, self.id);
        }
    }
}

impl VirtualIoSource for UnixListener {
    fn remove_handler(&mut self) {
        self.inner.remove_handler()
    }

    fn poll_read_ready(&mut self, cx: &mut Context<'_>) -> Poll<crate::Result<usize>> {
        self.inner.poll_read_ready(cx)
    }

    fn poll_write_ready(&mut self, cx: &mut Context<'_>) -> Poll<crate::Result<usize>> {
        self.inner.poll_write_ready(cx)
    }
}

impl VirtualTcpListener for UnixListener {
    fn try_accept(&mut self) -> crate::Result<(Box<dyn VirtualTcpSocket + Sync>, SocketAddr)> {
        self.inner.try_accept()
    }

    fn set_handler(
        &mut self,
        handler: Box<dyn InterestHandler + Send + Sync>,
    ) -> crate::Result<()> {
        self.inner.set_handler(handler)
    }

    fn addr_local(&self) -> crate::Result<SocketAddr> {
        Ok(UNIX_PLACEHOLDER_ADDR)
    }

    fn set_ttl(&mut self, ttl: u8) -> crate::Result<()> {
        self.inner.set_ttl(ttl)
    }

    fn ttl(&self) -> crate::Result<u8> {
        self.inner.ttl()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VirtualConnectedSocket;

    #[test]
    fn a_name_has_one_listener_until_it_closes() {
        let reg = UnixSocketRegistry::new();
        let l = reg.listen(b"/run/a.sock".to_vec(), b"a.sock".to_vec()).unwrap();
        assert!(matches!(
            reg.listen(b"/run/a.sock".to_vec(), b"a.sock".to_vec()),
            Err(NetworkError::AddressInUse)
        ));
        assert!(reg.is_listening(b"/run/a.sock"));
        drop(l);
        assert!(!reg.is_listening(b"/run/a.sock"));
        reg.listen(b"/run/a.sock".to_vec(), b"a.sock".to_vec()).unwrap();
    }

    #[test]
    fn an_abstract_name_belongs_to_one_socket_until_it_closes() {
        let reg = UnixSocketRegistry::new();
        let bound = reg.claim(b"\0a").unwrap();
        assert!(matches!(
            reg.claim(b"\0a"),
            Err(NetworkError::AddressInUse)
        ));
        reg.claim(b"\0b").unwrap();
        drop(bound);
        reg.claim(b"\0a").unwrap();
    }

    #[test]
    fn connecting_without_a_listener_is_refused() {
        let reg = UnixSocketRegistry::new();
        assert!(matches!(
            reg.connect(b"/nowhere"),
            Err(NetworkError::ConnectionRefused)
        ));
    }

    #[test]
    fn a_connection_is_accepted_and_carries_bytes_both_ways() {
        let reg = UnixSocketRegistry::new();
        let mut l = reg.listen(b"\0abstract".to_vec(), b"\0abstract".to_vec()).unwrap();
        let (mut client, name) = reg.connect(b"\0abstract").unwrap();
        assert_eq!(name, b"\0abstract");
        let (mut server, _) = l.try_accept().unwrap();
        assert_eq!(client.try_send(b"ping").unwrap(), 4);
        let mut buf = [std::mem::MaybeUninit::new(0u8); 8];
        assert_eq!(server.try_recv(&mut buf, false).unwrap(), 4);
        assert_eq!(server.try_send(b"pong").unwrap(), 4);
        assert_eq!(client.try_recv(&mut buf, false).unwrap(), 4);
        assert!(matches!(l.try_accept(), Err(NetworkError::WouldBlock)));
    }
}

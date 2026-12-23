use std::{os::unix::fs::PermissionsExt, sync::mpsc};

use super::*;
use crate::{VirtualConnectedSocketExt, VirtualNetworking, VirtualTcpListenerExt, via::ViaNetworking};

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let path = std::env::temp_dir().join(format!("vn-job-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Folder(path.canonicalize().unwrap())
    }

    /// One more guest of the folder.
    fn guest(&self) -> JobLoopback {
        JobLoopback::new(&self.0).unwrap()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn at(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

async fn take(socket: &mut (dyn VirtualTcpSocket + Sync), count: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < count {
        let mut piece = vec![MaybeUninit::new(0u8); (count - out.len()).min(5_000)];
        let got = socket.recv(&mut piece, false).await.unwrap();
        if got == 0 {
            break;
        }
        // SAFETY: the bytes were initialised above.
        out.extend(piece[..got].iter().map(|b| unsafe { b.assume_init() }));
    }
    out
}

async fn give(socket: &mut (dyn VirtualTcpSocket + Sync), mut data: &[u8]) {
    while !data.is_empty() {
        let sent = socket.send(data).await.unwrap();
        data = &data[sent..];
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sizes_of_the_buffers_are_those_of_the_system() {
    let folder = Folder::new("sizes");
    let (server, client) = (folder.guest(), folder.guest());
    let mut listener = server.bind(at("127.0.0.1:5432")).unwrap().listen().unwrap();
    let connected: Box<dyn VirtualTcpSocket + Sync> = Box::new(client.connect(at("127.0.0.1:5432")).unwrap());
    let (accepted, _) = listener.accept().await.unwrap();
    let (plain, _other) = UnixStream::pair().unwrap();
    let plain = socket2::SockRef::from(&plain);
    for mut socket in [connected, accepted] {
        assert_eq!(socket.send_buf_size().unwrap(), plain.send_buffer_size().unwrap());
        assert_eq!(socket.recv_buf_size().unwrap(), plain.recv_buffer_size().unwrap());
        socket.set_send_buf_size(30_000).unwrap();
        socket.set_recv_buf_size(20_000).unwrap();
        // Linux doubles what is asked for
        assert!([30_000, 60_000].contains(&socket.send_buf_size().unwrap()));
        assert!([20_000, 40_000].contains(&socket.recv_buf_size().unwrap()));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_guests_talk_and_a_large_text_arrives_whole() {
    let folder = Folder::new("talk");
    let (server, client) = (folder.guest(), folder.guest());
    let mut listener = server.bind(at("0.0.0.0:5432")).unwrap().listen().unwrap();
    assert_eq!(listener.addr_local().unwrap(), at("0.0.0.0:5432"));
    let sent: Vec<u8> = (0..3_000_000u32).map(|n| (n % 251) as u8).collect();
    let expected = sent.clone();
    let serve = tokio::spawn(async move {
        let (mut socket, peer) = listener.accept().await.unwrap();
        assert!(peer.ip().is_loopback() && peer.port() != 0);
        assert_eq!(socket.addr_local().unwrap(), at("127.0.0.1:5432"));
        let got = take(socket.as_mut(), 3_000_000).await;
        assert!(got == expected);
        give(socket.as_mut(), b"thanks").await;
        socket.shutdown(Shutdown::Write).unwrap();
        // the other side has said all
        assert_eq!(take(socket.as_mut(), 1).await, b"");
    });
    let mut socket = client.connect(at("127.0.0.1:5432")).unwrap();
    assert_eq!((socket.addr_peer().unwrap(), socket.status().unwrap()), (at("127.0.0.1:5432"), SocketStatus::Opened));
    give(&mut socket, &sent).await;
    assert_eq!(take(&mut socket, 100).await, b"thanks");
    drop(socket);
    serve.await.unwrap();
    // the server is gone, and its port with it
    assert_eq!(client.connect(at("127.0.0.1:5432")).unwrap_err(), NetworkError::ConnectionRefused);
}

/// The present state is asked of the socket, and the handler stays in its place.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_watched_socket_says_what_it_is_ready_for() {
    #[derive(Debug)]
    struct Told(mpsc::Sender<InterestType>);
    impl InterestHandler for Told {
        fn push_interest(&mut self, interest: InterestType) {
            let _ = self.0.send(interest);
        }
        fn pop_interest(&mut self, _: InterestType) -> bool {
            false
        }
        fn has_interest(&self, _: InterestType) -> bool {
            false
        }
    }
    let folder = Folder::new("ready");
    let (server, client) = (folder.guest(), folder.guest());
    let mut listener = server.bind(at("127.0.0.1:81")).unwrap().listen().unwrap();
    let mut far = client.connect(at("127.0.0.1:81")).unwrap();
    let (mut near, _) = listener.accept().await.unwrap();
    assert_eq!(near.readiness(), None, "nobody watches it");
    let (tell, told) = mpsc::channel();
    near.set_handler(Box::new(Told(tell))).unwrap();
    let idle = Readiness { writable: true, ..Readiness::default() };
    assert_eq!(near.readiness(), Some(idle));
    for _ in 0..3 {
        while told.try_recv().is_ok() {}
        give(&mut far, b"ab").await;
        while told.recv_timeout(Duration::from_secs(5)).unwrap() != InterestType::Readable {}
        assert_eq!(near.readiness(), Some(Readiness { readable: true, ..idle }));
        let mut two = [MaybeUninit::new(0u8); 2];
        assert_eq!(near.try_recv(&mut two, false).unwrap(), 2);
        assert_eq!(near.readiness(), Some(idle));
    }
    // the thread that watches both ends can still hold this one for a moment
    drop(far);
    while told.recv_timeout(Duration::from_secs(5)).unwrap() != InterestType::Closed {}
    let end = near.readiness().unwrap();
    assert!(end.readable && end.closed, "{end:?}");
    near.remove_handler();
    assert_eq!(near.readiness(), None);
}

#[tokio::test]
async fn a_port_belongs_to_one_guest_until_it_ends() {
    let folder = Folder::new("port");
    let (one, two) = (folder.guest(), folder.guest());
    let bound = one.bind(at("127.0.0.1:80")).unwrap();
    // taken, and nobody listens yet
    let early = if cfg!(target_os = "macos") { NetworkError::WouldBlock } else { NetworkError::ConnectionRefused };
    assert_eq!(two.connect(at("127.0.0.1:80")).unwrap_err(), early);
    assert_eq!(two.bind(at("127.0.0.1:80")).unwrap_err(), NetworkError::AddressInUse);
    drop(bound);
    two.bind(at("127.0.0.1:80")).unwrap();
    // a guest that was killed leaves its socket, and no lock
    let left = folder.0.join("81");
    drop(std::os::unix::net::UnixListener::bind(&left).unwrap());
    assert!(left.exists());
    assert_eq!(two.connect(at("127.0.0.1:81")).unwrap_err(), NetworkError::ConnectionRefused);
    let listener = two.bind(at("127.0.0.1:81")).unwrap().listen().unwrap();
    assert!(one.connect(at("127.0.0.1:81")).is_ok());
    drop(listener);
    assert!(!left.exists());
    // port 0 is one that nobody has
    let some: Vec<JobBound> = (0..50).map(|n| if n % 2 == 0 { one.bind(at("127.0.0.1:0")).unwrap() } else { two.bind(at("127.0.0.1:0")).unwrap() }).collect();
    let mut ports: Vec<u16> = some.iter().map(|bound| bound.addr_local().unwrap().port()).collect();
    ports.sort_unstable();
    ports.dedup();
    assert_eq!(ports.len(), 50);
    assert!(ports[0] >= FIRST_FREE);
    assert_eq!(one.bind(at("192.0.2.1:80")).unwrap_err(), NetworkError::AddressNotAvailable);
}

#[tokio::test]
async fn a_link_leads_to_a_server_of_another_folder_and_nobody_takes_its_port() {
    let (job, service) = (Folder::new("job"), Folder::new("service"));
    let _listener = service.guest().bind(at("[::]:5432")).unwrap().listen().unwrap();
    std::os::unix::fs::symlink(service.0.join("5432.6"), job.0.join("15432")).unwrap();
    let guest = job.guest();
    assert!(guest.connect(at("127.0.0.1:15432")).is_ok());
    assert_eq!(guest.bind(at("127.0.0.1:15432")).unwrap_err(), NetworkError::AddressInUse);
    // both families of the server's own folder
    assert!(service.guest().connect(at("127.0.0.1:5432")).is_ok() && service.guest().connect(at("[::1]:5432")).is_ok());
    assert_eq!(guest.connect(at("127.0.0.1:5432")).unwrap_err(), NetworkError::ConnectionRefused);
}

#[tokio::test]
async fn a_folder_that_others_see_is_refused() {
    let folder = Folder::new("mode");
    fs::set_permissions(&folder.0, fs::Permissions::from_mode(0o750)).unwrap();
    assert!(JobLoopback::new(&folder.0).unwrap_err().to_string().contains("another user"));
    fs::set_permissions(&folder.0, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(JobLoopback::new(Path::new("relative")).is_err() && JobLoopback::new(&folder.0.join("gone")).is_err());
    let long = folder.0.join("a".repeat(LONGEST_FOLDER));
    fs::create_dir(&long).unwrap();
    fs::set_permissions(&long, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(JobLoopback::new(&long).unwrap_err().to_string().contains("too long"));
    let link = folder.0.join("link");
    std::os::unix::fs::symlink(&folder.0, &link).unwrap();
    assert!(JobLoopback::new(&link).is_err());
}

/// The network of `--net-via` with and without the loopback of a job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_loopback_stays_in_the_job_and_names_go_to_the_door() {
    let folder = Folder::new("via");
    let door = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let door_at = door.local_addr().unwrap();
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in door.incoming() {
            let mut stream = stream.unwrap();
            let mut head = vec![0u8; 300];
            let got = stream.read(&mut head).unwrap();
            let _ = tell.send(String::from_utf8_lossy(&head[..got]).into_owned());
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
        }
    });
    let any = at("0.0.0.0:0");
    let net = |job: bool| {
        let net = ViaNetworking::new(door_at, None).unwrap();
        if job { net.with_job(folder.guest()) } else { net }
    };
    let (server, client, stranger) = (net(true), net(true), net(false));
    let mut listener = server.listen_tcp(at("127.0.0.1:8080"), false, false, false).await.unwrap();
    let serve = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let got = take(socket.as_mut(), 4).await;
        give(socket.as_mut(), &got).await;
    });
    let home = client.resolve("localhost", None, None).await.unwrap()[0];
    let mut socket = client.connect_tcp(any, SocketAddr::new(home, 8080)).await.unwrap();
    give(socket.as_mut(), b"ping").await;
    assert_eq!(take(socket.as_mut(), 4).await, b"ping");
    serve.await.unwrap();
    // a port of the machine itself is no port of the job
    assert_eq!(client.connect_tcp(any, door_at).await.unwrap_err(), NetworkError::ConnectionRefused);
    assert_eq!(stranger.connect_tcp(any, at("127.0.0.1:8080")).await.unwrap_err(), NetworkError::ConnectionRefused);
    assert_eq!(stranger.listen_tcp(at("127.0.0.1:1"), false, false, false).await.unwrap_err(), NetworkError::PermissionDenied);
    assert!(told.try_recv().is_err());
    let name = client.resolve("postgres", None, None).await.unwrap()[0];
    client.connect_tcp(any, SocketAddr::new(name, 5432)).await.unwrap();
    assert!(told.recv().unwrap().starts_with("CONNECT postgres:5432 "));
    let bound = client.bind_tcp(at("127.0.0.1:0"), false, false, false).await.unwrap();
    assert_ne!(bound.addr_local().unwrap().port(), 0);
}

use std::{
    io::{Read, Write},
    mem::MaybeUninit,
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::fd::BorrowedFd,
};

use super::*;
use crate::{VirtualConnectedSocketExt, VirtualTcpListener};

/// The runner's end of a line. Its words are written by hand, as `line_words.txt` shows them.
struct Runner(UnixStream);

impl Runner {
    /// Reads one question: its number, its kind, its host and its port.
    fn hears(&mut self) -> (u32, u8, String, u16) {
        let mut head = [0; WORD];
        self.0.read_exact(&mut head).unwrap();
        let mut host = vec![0; usize::from(head[5])];
        self.0.read_exact(&mut host).unwrap();
        let number = u32::from_be_bytes(head[..4].try_into().unwrap());
        let port = u16::from_be_bytes(head[6..].try_into().unwrap());
        (number, head[4], String::from_utf8(host).unwrap(), port)
    }

    fn says(&mut self, number: u32, kind: u8, why: u8, port: u16) {
        let mut word = number.to_be_bytes().to_vec();
        word.extend([kind, why]);
        word.extend(port.to_be_bytes());
        self.0.write_all(&word).unwrap();
    }

    /// The same with a handle.
    fn gives(&mut self, number: u32, kind: u8, handle: BorrowedFd<'_>) {
        let mut word = number.to_be_bytes().to_vec();
        word.extend([kind, 0, 0, 0]);
        self.sends(&mut word, &[handle]);
    }

    fn sends(&mut self, word: &mut [u8], handles: &[BorrowedFd<'_>]) {
        let size = std::mem::size_of_val(handles) as u32;
        let mut room = Room([0; 32]);
        let mut part = libc::iovec {
            iov_base: word.as_mut_ptr().cast(),
            iov_len: word.len(),
        };
        // SAFETY: the pointers of the message lead to `part` and `room`, which outlive the call, and the one header fits.
        unsafe {
            let mut message: libc::msghdr = std::mem::zeroed();
            message.msg_iov = &mut part;
            message.msg_iovlen = 1;
            message.msg_control = room.0.as_mut_ptr().cast();
            message.msg_controllen = libc::CMSG_SPACE(size) as _;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size) as _;
            for (i, handle) in handles.iter().enumerate() {
                libc::CMSG_DATA(header)
                    .cast::<libc::c_int>()
                    .add(i)
                    .write_unaligned(handle.as_raw_fd());
            }
            assert_eq!(
                libc::sendmsg(self.0.as_raw_fd(), &message, 0),
                word.len() as isize
            );
        }
    }

    /// Gives a new connection and keeps its other end.
    fn connects(&mut self, number: u32, kind: u8) -> UnixStream {
        let (theirs, ours) = UnixStream::pair().unwrap();
        use std::os::fd::AsFd;
        self.gives(number, kind, theirs.as_fd());
        ours
    }
}

const HERE: u8 = 1;
const VISIT: u8 = 3;
const ANY: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

/// A line with a runner that has said `hello`, and what the engine is told when the line ends.
fn line_with(hello: &[u8]) -> (LineNetworking, Runner, mpsc::Receiver<End>) {
    let (theirs, mut ours) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    ours.write_all(hello).unwrap();
    let (tell, ended) = mpsc::channel();
    let net = LineNetworking::new(theirs.into(), move |end| tell.send(end).unwrap()).unwrap();
    let mut said = [0; WORD];
    ours.read_exact(&mut said).unwrap();
    assert_eq!(said, HELLO);
    (net, Runner(ours), ended)
}

fn line() -> (Arc<LineNetworking>, Runner, mpsc::Receiver<End>) {
    let (net, runner, ended) = line_with(&HELLO);
    (Arc::new(net), runner, ended)
}

type Socket = Box<dyn VirtualTcpSocket + Sync>;

fn connect(net: &Arc<LineNetworking>, peer: &str) -> tokio::task::JoinHandle<Result<Socket>> {
    let (net, peer) = (net.clone(), peer.parse().unwrap());
    tokio::spawn(async move { net.connect_tcp(ANY, peer).await })
}

async fn both_ways(socket: &mut Socket, other: &mut (impl Read + Write)) {
    assert_eq!(socket.send(b"ping").await.unwrap(), 4);
    let mut got = [0; 4];
    other.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");
    other.write_all(b"pong").unwrap();
    let mut got = [MaybeUninit::new(0u8); 8];
    assert_eq!(socket.recv(&mut got, false).await.unwrap(), 4);
}

/// Whether the other end of a connection is closed.
fn is_closed(end: &mut UnixStream) -> bool {
    end.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    matches!(end.read(&mut [0; 1]), Ok(0))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_goes_to_the_runner_and_its_connection_comes_back() {
    let (net, mut runner, _ended) = line();
    let ip = net
        .resolve("API.example.com", Some(443), None)
        .await
        .unwrap()[0];
    let asked = connect(&net, &format!("{ip}:443"));
    assert_eq!(runner.hears(), (1, 1, "api.example.com".to_string(), 443));
    let mut other = runner.connects(1, HERE);
    let mut socket = asked.await.unwrap().unwrap();
    assert_eq!(socket.addr_peer().unwrap().to_string(), format!("{ip}:443"));
    both_ways(&mut socket, &mut other).await;
    drop(socket);
    assert!(is_closed(&mut other));

    // addresses go as they are, and one of this machine is a question too
    for (peer, host) in [
        ("[2001:db8::7]:80", "2001:db8::7"),
        ("127.0.0.1:3306", "127.0.0.1"),
        ("[::1]:80", "::1"),
    ] {
        let asked = connect(&net, peer);
        let (number, kind, said, _) = runner.hears();
        assert_eq!((kind, said.as_str()), (1, host));
        runner.says(number, 4, 1, 0);
        assert_eq!(
            asked.await.unwrap().unwrap_err(),
            NetworkError::ConnectionRefused
        );
    }
}

/// A connection to the internet is TCP, one to a place of the runner is not. Both are used in the same way.
#[tokio::test(flavor = "multi_thread")]
async fn a_tcp_connection_can_come_over_the_line() {
    use std::os::fd::AsFd;
    let (net, mut runner, _ended) = line();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let theirs = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut other, _) = listener.accept().unwrap();
    let asked = connect(&net, "192.0.2.7:25");
    let (number, ..) = runner.hears();
    runner.gives(number, HERE, theirs.as_fd());
    drop(theirs);
    both_ways(&mut asked.await.unwrap().unwrap(), &mut other).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_without_a_host_is_no_question() {
    let (net, mut runner, _ended) = line();
    for peer in ["198.18.0.1:443", "224.0.0.1:5353", "192.0.2.7:0"] {
        let refused = connect(&net, peer).await.unwrap().unwrap_err();
        assert_eq!(refused, NetworkError::ConnectionRefused, "{peer}");
    }
    connect(&net, "192.0.2.7:1");
    assert_eq!(
        runner.hears(),
        (1, 1, "192.0.2.7".to_string(), 1),
        "the first question"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_no_of_the_runner_is_an_error_of_the_guest() {
    let (net, mut runner, _ended) = line();
    for (why, error) in [
        (1, NetworkError::ConnectionRefused),
        (2, NetworkError::AddressInUse),
        (3, NetworkError::TimedOut),
        (4, NetworkError::ConnectionRefused),
        (5, NetworkError::InsufficientMemory),
    ] {
        let asked = connect(&net, "192.0.2.7:80");
        let (number, ..) = runner.hears();
        runner.says(number, 4, why, 0);
        assert_eq!(asked.await.unwrap().unwrap_err(), error);
    }
    // the system could not open the handle for this process
    let asked = connect(&net, "192.0.2.7:80");
    let (number, ..) = runner.hears();
    net.shared.hear(Answer::Here { number }, None);
    assert_eq!(
        asked.await.unwrap().unwrap_err(),
        NetworkError::TooManyOpenFiles
    );
}

async fn listening(
    net: &Arc<LineNetworking>,
    runner: &mut Runner,
) -> (Box<dyn VirtualTcpListener + Sync>, u32) {
    let net = net.clone();
    let listen = tokio::spawn(async move {
        net.listen_tcp("0.0.0.0:0".parse().unwrap(), false, false, false)
            .await
    });
    let (number, kind, host, port) = runner.hears();
    assert_eq!((kind, host.as_str(), port), (2, "127.0.0.1", 0));
    runner.says(number, 2, 0, 50_001);
    let listener = listen.await.unwrap().unwrap();
    assert_eq!(runner.hears(), (number, 3, String::new(), 0));
    (listener, number)
}

#[tokio::test(flavor = "multi_thread")]
async fn visitors_come_over_the_line_to_the_port_that_the_guest_took() {
    let (net, mut runner, _ended) = line();
    let (mut listener, number) = listening(&net, &mut runner).await;
    assert_eq!(listener.addr_local().unwrap().to_string(), "0.0.0.0:50001");
    let mut other = runner.connects(number, VISIT);
    std::future::poll_fn(|cx| listener.poll_read_ready(cx))
        .await
        .unwrap();
    let (mut socket, peer) = listener.try_accept().unwrap();
    assert!(peer.ip().is_loopback());
    assert_eq!(socket.addr_local().unwrap().to_string(), "127.0.0.1:50001");
    both_ways(&mut socket, &mut other).await;

    // a port that nobody took
    assert!(is_closed(&mut runner.connects(number + 1, VISIT)));
    let mut waiting = runner.connects(number, VISIT);
    drop(listener);
    assert_eq!(runner.hears(), (number, 4, String::new(), 0));
    assert!(is_closed(&mut waiting));
    assert!(is_closed(&mut runner.connects(number, VISIT)));
    // the connection that the guest accepted lives on
    both_ways(&mut socket, &mut other).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_visitor_more_than_may_wait_is_closed() {
    let (net, mut runner, _ended) = line();
    let (mut listener, number) = listening(&net, &mut runner).await;
    let mut others: Vec<UnixStream> = (0..MOST_VISITORS)
        .map(|_| runner.connects(number, VISIT))
        .collect();
    assert!(is_closed(&mut runner.connects(number, VISIT)));
    let (mut first, _) = listener.try_accept().unwrap();
    both_ways(&mut first, &mut others[0]).await;
    let mut next = runner.connects(number, VISIT);
    for _ in 1..MOST_VISITORS {
        listener.try_accept().unwrap();
    }
    std::future::poll_fn(|cx| listener.poll_read_ready(cx))
        .await
        .unwrap();
    both_ways(&mut listener.try_accept().unwrap().0, &mut next).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_port_belongs_to_this_machine_and_can_be_the_start_of_a_connection() {
    let (net, mut runner, _ended) = line();
    let elsewhere = net
        .bind_tcp("192.0.2.7:80".parse().unwrap(), false, false, false)
        .await;
    assert_eq!(elsewhere.unwrap_err(), NetworkError::AddressNotAvailable);
    let bind = {
        let net = net.clone();
        tokio::spawn(async move {
            net.bind_tcp("[::1]:4000".parse().unwrap(), false, false, false)
                .await
        })
    };
    assert_eq!(runner.hears(), (1, 2, "::1".to_string(), 4000));
    runner.says(1, 2, 0, 4000);
    let mut bound = bind.await.unwrap().unwrap();
    let connect = std::thread::spawn(move || bound.connect("[::1]:5000".parse().unwrap()));
    assert_eq!(runner.hears(), (2, 1, "::1".to_string(), 5000));
    let mut other = runner.connects(2, HERE);
    let mut socket = connect.join().unwrap().unwrap();
    assert_eq!(socket.addr_local().unwrap().to_string(), "[::1]:4000");
    both_ways(&mut socket, &mut other).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_more_than_may_be_open_waits_in_the_engine() {
    let (net, mut runner, _ended) = line();
    let asked: Vec<_> = (0..=MOST_ASKED)
        .map(|_| connect(&net, "192.0.2.7:80"))
        .collect();
    let numbers: Vec<u32> = (0..MOST_ASKED).map(|_| runner.hears().0).collect();
    runner
        .0
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert!(
        runner.0.read(&mut [0; WORD]).is_err(),
        "one question too many was asked"
    );
    runner
        .0
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    runner.says(numbers[0], 4, 1, 0);
    let last = runner.hears().0;
    for number in numbers[1..].iter().copied().chain([last]) {
        runner.says(number, 4, 1, 0);
    }
    for one in asked {
        assert_eq!(
            one.await.unwrap().unwrap_err(),
            NetworkError::ConnectionRefused
        );
    }
}

/// The runner counts a question until it has answered, so a guest that gives up makes no room for one more.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_gives_up_keeps_its_place_until_the_answer() {
    let (net, mut runner, _ended) = line();
    let given_up: Vec<_> = (0..MOST_ASKED)
        .map(|_| connect(&net, "192.0.2.7:80"))
        .collect();
    let numbers: Vec<u32> = given_up.iter().map(|_| runner.hears().0).collect();
    for one in given_up {
        one.abort();
        assert!(one.await.is_err());
    }
    assert_eq!(net.shared.places.available_permits(), 0);

    let next = connect(&net, "192.0.2.7:81");
    runner.says(numbers[0], 4, 1, 0);
    let (number, _, _, port) = runner.hears();
    assert_eq!(port, 81);
    runner.says(number, 4, 1, 0);
    assert!(next.await.unwrap().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_comes_too_late_is_closed() {
    let (mut net, mut runner, _ended) = line_with(&HELLO);
    net.wait = Duration::from_millis(100);
    let late = net.connect_tcp(ANY, "192.0.2.7:80".parse().unwrap()).await;
    assert_eq!(late.unwrap_err(), NetworkError::TimedOut);
    let (number, ..) = runner.hears();
    assert!(is_closed(&mut runner.connects(number, HERE)));
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_waits_hears_that_the_runner_is_gone() {
    let (net, mut runner, ended) = line();
    let asked = connect(&net, "192.0.2.7:80");
    runner.hears();
    drop(runner);
    assert_eq!(
        asked.await.unwrap().unwrap_err(),
        NetworkError::ConnectionAborted
    );
    assert!(matches!(ended.recv().unwrap(), End::Closed));
    assert_eq!(
        connect(&net, "192.0.2.7:80").await.unwrap().unwrap_err(),
        NetworkError::ConnectionAborted
    );
}

/// The guest came to its end, and the engine closes the line itself.
#[tokio::test(flavor = "multi_thread")]
async fn an_engine_that_closes_the_line_is_not_told_so() {
    let (net, mut runner, ended) = line();
    drop(net);
    assert!(is_closed(&mut runner.0));
    assert!(ended.recv_timeout(Duration::from_secs(5)).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runner_with_other_words_is_named() {
    let (_net, _runner, ended) = line_with(b"AZLINE\x01\x02");
    let end = ended.recv().unwrap().to_string();
    assert_eq!(
        end,
        "the line has version 258, and this engine speaks version 1"
    );
    let (_net, _runner, ended) = line_with(b"HTTP/1.1");
    let end = ended.recv().unwrap().to_string();
    assert_eq!(end, "what is at the other end is no line of a runner");
    let (_net, mut runner, ended) = line_with(&HELLO);
    runner.says(1, 9, 0, 0);
    let end = ended.recv().unwrap().to_string();
    assert_eq!(
        end,
        "the runner said [00, 00, 00, 01, 09, 00, 00, 00], which is no word of the line"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_word_with_the_wrong_number_of_handles_ends_the_line() {
    use std::os::fd::AsFd;
    let (one, _other) = UnixStream::pair().unwrap();
    let here = [0, 0, 0, 1, HERE, 0, 0, 0];
    let no = [0, 0, 0, 1, 4, 1, 0, 0];
    let ends = |send: &dyn Fn(&mut Runner)| {
        let (_net, mut runner, ended) = line_with(&HELLO);
        send(&mut runner);
        let end = ended.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(end, End::OtherHandles(_)), "{end}");
    };
    ends(&|runner| runner.says(1, HERE, 0, 0));
    ends(&|runner| runner.sends(&mut no.clone(), &[one.as_fd()]));
    ends(&|runner| runner.sends(&mut here.clone(), &[one.as_fd(), one.as_fd()]));
    // the word in two pieces, each with a handle
    ends(&|runner| {
        runner.sends(&mut here.clone()[..4], &[one.as_fd()]);
        runner.sends(&mut here.clone()[4..], &[one.as_fd()]);
    });
}

/// The bytes of a word may come one by one, and the handle with the first.
#[tokio::test(flavor = "multi_thread")]
async fn a_word_can_come_in_pieces() {
    use std::os::fd::AsFd;
    let (net, mut runner, _ended) = line();
    let asked = connect(&net, "192.0.2.7:80");
    let (number, ..) = runner.hears();
    let mut word = [0, 0, 0, 0, HERE, 0, 0, 0];
    word[..4].copy_from_slice(&number.to_be_bytes());
    let (theirs, mut other) = UnixStream::pair().unwrap();
    runner.sends(&mut word[..1], &[theirs.as_fd()]);
    for byte in &word[1..] {
        std::thread::sleep(Duration::from_millis(5));
        runner.0.write_all(&[*byte]).unwrap();
    }
    both_ways(&mut asked.await.unwrap().unwrap(), &mut other).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_handle_that_is_no_end_of_a_pair_is_refused() {
    let file = std::fs::File::open("/dev/null").unwrap();
    assert!(LineNetworking::new(file.into(), |_| {}).is_err());
    let (net, _runner, _ended) = line();
    assert_eq!(
        net.bind_udp(ANY, false, false).await.unwrap_err(),
        NetworkError::PermissionDenied
    );
    assert_eq!(
        net.bind_raw().await.unwrap_err(),
        NetworkError::PermissionDenied
    );
}

use std::collections::VecDeque;
use std::io::{self, IoSlice, Read, Seek, SeekFrom};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use bytes::{Buf, Bytes};
use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};
use virtual_mio::{InterestHandler, InterestType};

use crate::{ArcFile, FsError, VirtualFile};

/// How many bytes a pipe holds on Linux.
pub const PIPE_CAPACITY: usize = 64 * 1024;

/// A write of at most this many bytes goes into a pipe in one piece, as on Linux.
/// A pipe with less room counts as full.
pub const PIPE_BUF: usize = 4096;

// Each pipe end is separately cloneable. The overall pipe
// remains open as long as at least one tx end and one rx
// end are still alive.
// As such, closing a pipe isn't a well-defined operation,
// since more references to the ends may still be alive.
#[derive(Debug, Clone)]
pub struct Pipe {
    /// Transmit side of the pipe
    send: PipeTx,
    /// Receive side of the pipe
    recv: PipeRx,
}

/// The write end of a pipe. In a pipe with a capacity
/// [`write`](std::io::Write::write) does not wait and gives `WouldBlock` without
/// room, and [`poll_write`](AsyncWrite::poll_write) waits for it.
#[derive(Debug)]
pub struct PipeTx {
    /// `None` once it is closed
    end: Option<PipeEnd>,
}

/// The read end of a pipe
#[derive(Debug)]
pub struct PipeRx {
    /// `None` once it is closed
    end: Option<PipeEnd>,
}

/// One handle of a pipe
#[derive(Debug)]
struct PipeEnd {
    pipe: Arc<Shared>,
    /// Tells the handles of a pipe apart
    id: u64,
}

/// What all handles of a pipe share
#[derive(Debug)]
struct Shared(Mutex<PipeState>);

impl Shared {
    /// Runs `work` on the state, then wakes the tasks it concerns, without the lock.
    fn with<R>(&self, work: impl FnOnce(&mut PipeState) -> R) -> R {
        // A second panic, in the drop of a handle, would end the whole engine.
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let result = work(&mut state);
        let woken = std::mem::take(&mut state.woken);
        drop(state);
        woken.into_iter().for_each(Waker::wake);
        result
    }
}

#[derive(Debug)]
struct PipeState {
    content: Content,
    readers: Side,
    writers: Side,
    next_id: u64,
    /// The tasks to wake when the lock is free again
    woken: Vec<Waker>,
}

/// The handles of one side of a pipe, and who wants to hear when that side can go on
#[derive(Debug, Default)]
struct Side {
    /// How many handles are open
    open: usize,
    /// The tasks that wait, each under the handle that it has polled
    waiting: Vec<(u64, Waker)>,
    /// The handlers of epoll, each under the key of its subscription
    handlers: Vec<(usize, Box<dyn InterestHandler>)>,
}

impl Side {
    /// `waker` waits in place of the one that polled the same handle before.
    fn wait(&mut self, id: u64, waker: &Waker) {
        match self.waiting.iter_mut().find(|(other, _)| *other == id) {
            Some((_, before)) => before.clone_from(waker),
            None => self.waiting.push((id, waker.clone())),
        }
    }

    fn tell(&mut self, interest: InterestType) {
        for (_, handler) in &mut self.handlers {
            handler.push_interest(interest);
        }
    }

    /// Takes back what the handlers were told and what is no longer so.
    fn take_back(&mut self, interest: InterestType) {
        for (_, handler) in &mut self.handlers {
            handler.pop_interest(interest);
        }
    }

    fn remove_handler(&mut self, key: usize) -> Option<Box<dyn InterestHandler>> {
        let index = self.handlers.iter().position(|(other, _)| *other == key)?;
        Some(self.handlers.swap_remove(index).1)
    }
}

/// The bytes on their way through a pipe
enum Content {
    /// Of a pipe that takes all that is written. A read gives bytes of one write only.
    Writes(VecDeque<Bytes>),
    /// Of a pipe that holds `capacity` bytes: one stream, whatever the writes were.
    Stream {
        bytes: VecDeque<u8>,
        capacity: usize,
    },
}

impl std::fmt::Debug for Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bytes, room for {}", self.len(), self.room())
    }
}

impl Content {
    fn len(&self) -> usize {
        match self {
            Content::Writes(writes) => writes.iter().map(Bytes::len).sum(),
            Content::Stream { bytes, .. } => bytes.len(),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Content::Writes(writes) => writes.is_empty(),
            Content::Stream { bytes, .. } => bytes.is_empty(),
        }
    }

    /// How many bytes the next read can give
    fn readable(&self) -> usize {
        match self {
            Content::Writes(writes) => writes.front().map_or(0, Bytes::len),
            Content::Stream { bytes, .. } => bytes.len(),
        }
    }

    fn room(&self) -> usize {
        match self {
            Content::Writes(_) => usize::MAX,
            Content::Stream { bytes, capacity } => capacity.saturating_sub(bytes.len()),
        }
    }

    fn is_full(&self) -> bool {
        self.room() < PIPE_BUF
    }

    /// How many of `len` bytes may go in now; none when the writer has to wait.
    fn accepts(&self, len: usize) -> usize {
        let room = self.room();
        if room < len.min(PIPE_BUF) {
            0
        } else {
            room.min(len)
        }
    }

    /// Adds all of `data`, whatever the room is.
    fn add(&mut self, data: &[u8]) {
        match self {
            Content::Writes(writes) => writes.push_back(Bytes::copy_from_slice(data)),
            Content::Stream { bytes, .. } => bytes.extend(data),
        }
    }

    fn take(&mut self, buf: &mut ReadBuf<'_>) {
        let count = self.readable().min(buf.remaining());
        match self {
            Content::Writes(writes) => {
                let Some(first) = writes.front_mut() else {
                    return;
                };
                buf.put_slice(&first[..count]);
                first.advance(count);
                if first.is_empty() {
                    writes.pop_front();
                }
            }
            Content::Stream { bytes, .. } => {
                let (front, back) = bytes.as_slices();
                let in_front = count.min(front.len());
                buf.put_slice(&front[..in_front]);
                buf.put_slice(&back[..count - in_front]);
                bytes.drain(..count);
            }
        }
    }

    fn clear(&mut self) {
        match self {
            Content::Writes(writes) => *writes = VecDeque::new(),
            Content::Stream { bytes, .. } => *bytes = VecDeque::new(),
        }
    }
}

impl PipeState {
    fn new(content: Content) -> Self {
        Self {
            content,
            readers: Side::default(),
            writers: Side::default(),
            next_id: 0,
            woken: Vec::new(),
        }
    }

    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn wake_readers(&mut self) {
        let waiting = self.readers.waiting.drain(..);
        self.woken.extend(waiting.map(|(_, waker)| waker));
    }

    fn wake_writers(&mut self) {
        let waiting = self.writers.waiting.drain(..);
        self.woken.extend(waiting.map(|(_, waker)| waker));
    }

    fn add(&mut self, data: &[u8]) {
        self.content.add(data);
        self.readers.tell(InterestType::Readable);
        if self.content.is_full() {
            self.writers.take_back(InterestType::Writable);
        }
        self.wake_readers();
    }

    /// Reads into `buf`. The writers hear of it once a full pipe has room again,
    /// and not at each read.
    fn take(&mut self, buf: &mut ReadBuf<'_>) {
        let was_full = self.content.is_full();
        self.content.take(buf);
        if self.content.is_empty() {
            self.readers.take_back(InterestType::Readable);
        }
        if was_full && !self.content.is_full() {
            self.writers.tell(InterestType::Writable);
            self.wake_writers();
        }
    }

    /// Writes what there is room for. `None` when the writer has to wait.
    fn try_write(&mut self, data: &[u8]) -> Option<io::Result<usize>> {
        if data.is_empty() {
            return Some(Ok(0));
        }
        if self.readers.open == 0 {
            return Some(Err(io::ErrorKind::BrokenPipe.into()));
        }
        match self.content.accepts(data.len()) {
            0 => None,
            count => {
                self.add(&data[..count]);
                Some(Ok(count))
            }
        }
    }

    fn close_reader(&mut self, id: u64) -> Vec<(usize, Box<dyn InterestHandler>)> {
        self.readers.waiting.retain(|(other, _)| *other != id);
        self.readers.open -= 1;
        if self.readers.open > 0 {
            return Vec::new();
        }
        self.content.clear();
        self.writers.tell(InterestType::Writable);
        self.writers.tell(InterestType::Error);
        self.wake_writers();
        std::mem::take(&mut self.readers.handlers)
    }

    fn close_writer(&mut self, id: u64) -> Vec<(usize, Box<dyn InterestHandler>)> {
        self.writers.waiting.retain(|(other, _)| *other != id);
        self.writers.open -= 1;
        if self.writers.open > 0 {
            return Vec::new();
        }
        self.readers.tell(InterestType::Closed);
        self.wake_readers();
        std::mem::take(&mut self.writers.handlers)
    }
}

fn closed(end: &str) -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, format!("{end} is closed"))
}

impl PipeRx {
    fn open(pipe: &Arc<Shared>) -> Self {
        let id = pipe.with(|state| {
            state.readers.open += 1;
            state.next_id()
        });
        let pipe = pipe.clone();
        Self {
            end: Some(PipeEnd { pipe, id }),
        }
    }

    pub fn close(&mut self) {
        if let Some(PipeEnd { pipe, id }) = self.end.take() {
            // what a handler holds may want the lock when it goes
            drop(pipe.with(|state| state.close_reader(id)));
        }
    }

    pub fn try_read(&mut self, buf: &mut [u8]) -> Option<usize> {
        let Some(end) = &self.end else {
            return Some(0);
        };
        end.pipe.with(|state| {
            if state.content.is_empty() {
                return (state.writers.open == 0).then_some(0);
            }
            let mut buf = ReadBuf::new(buf);
            state.take(&mut buf);
            Some(buf.filled().len())
        })
    }

    pub fn poll_read_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let Some(end) = &self.end else {
            return Poll::Ready(Err(closed("PipeRx")));
        };
        end.pipe.with(|state| {
            if state.content.is_empty() && state.writers.open > 0 {
                state.readers.wait(end.id, cx.waker());
                return Poll::Pending;
            }
            Poll::Ready(Ok(state.content.readable()))
        })
    }

    /// Adds a handler, in place of the one with the same `key`. It hears at once
    /// of data that is there already and of a pipe whose writers are gone, then of
    /// each change.
    pub fn set_interest_handler(&self, key: usize, mut handler: Box<dyn InterestHandler>) {
        let Some(end) = &self.end else {
            return;
        };
        let previous = end.pipe.with(|state| {
            if !state.content.is_empty() {
                handler.push_interest(InterestType::Readable);
            }
            if state.writers.open == 0 {
                handler.push_interest(InterestType::Closed);
            }
            let previous = state.readers.remove_handler(key);
            state.readers.handlers.push((key, handler));
            previous
        });
        // what a handler holds may want the lock when it goes
        drop(previous);
    }

    pub fn remove_interest_handler(&self, key: usize) -> Option<Box<dyn InterestHandler>> {
        let end = self.end.as_ref()?;
        end.pipe.with(|state| state.readers.remove_handler(key))
    }
}

impl Clone for PipeRx {
    fn clone(&self) -> Self {
        match &self.end {
            Some(end) => Self::open(&end.pipe),
            None => Self { end: None },
        }
    }
}

impl Drop for PipeRx {
    fn drop(&mut self) {
        self.close();
    }
}

impl Pipe {
    /// A pipe that takes all that is written, so that a writer never waits. A read
    /// gives bytes of one write only.
    pub fn new() -> Self {
        Self::with_content(Content::Writes(VecDeque::new()))
    }

    /// A pipe as Linux makes it for a program: it holds `capacity` bytes, at least
    /// [`PIPE_BUF`], and a writer waits for room.
    pub fn with_capacity(capacity: usize) -> Self {
        Self::with_content(Content::Stream {
            bytes: VecDeque::new(),
            capacity: capacity.max(PIPE_BUF),
        })
    }

    fn with_content(content: Content) -> Self {
        let pipe = Arc::new(Shared(Mutex::new(PipeState::new(content))));
        Pipe {
            send: PipeTx::open(&pipe),
            recv: PipeRx::open(&pipe),
        }
    }

    pub fn channel() -> (Pipe, Pipe) {
        Self::cross(Pipe::new(), Pipe::new())
    }

    /// [`Pipe::channel`] with [`Pipe::with_capacity`] for each direction
    pub fn channel_with_capacity(capacity: usize) -> (Pipe, Pipe) {
        Self::cross(Pipe::with_capacity(capacity), Pipe::with_capacity(capacity))
    }

    fn cross(there: Pipe, back: Pipe) -> (Pipe, Pipe) {
        let (tx1, rx1) = there.split();
        let (tx2, rx2) = back.split();

        let end1 = Pipe::combine(tx1, rx2);
        let end2 = Pipe::combine(tx2, rx1);
        (end1, end2)
    }

    pub fn split(self) -> (PipeTx, PipeRx) {
        (self.send, self.recv)
    }

    pub fn combine(tx: PipeTx, rx: PipeRx) -> Self {
        Self { send: tx, recv: rx }
    }

    /// The end that this side writes to
    pub fn tx(&self) -> &PipeTx {
        &self.send
    }

    /// The end that this side reads from
    pub fn rx(&self) -> &PipeRx {
        &self.recv
    }

    pub fn try_read(&mut self, buf: &mut [u8]) -> Option<usize> {
        self.recv.try_read(buf)
    }

    pub fn close(&mut self) {
        self.send.close();
        self.recv.close();
    }

    /// Whether nobody can read what is written (`EPIPE`).
    pub fn is_write_closed(&self) -> bool {
        self.send.is_write_closed()
    }
}

impl Default for Pipe {
    fn default() -> Self {
        Self::new()
    }
}

impl PipeTx {
    fn open(pipe: &Arc<Shared>) -> Self {
        let id = pipe.with(|state| {
            state.writers.open += 1;
            state.next_id()
        });
        let pipe = pipe.clone();
        Self {
            end: Some(PipeEnd { pipe, id }),
        }
    }

    pub fn close(&mut self) {
        if let Some(PipeEnd { pipe, id }) = self.end.take() {
            // what a handler holds may want the lock when it goes
            drop(pipe.with(|state| state.close_writer(id)));
        }
    }

    /// Whether nobody can read what is written (`EPIPE`).
    pub fn is_write_closed(&self) -> bool {
        self.end
            .as_ref()
            .is_none_or(|end| end.pipe.with(|state| state.readers.open == 0))
    }

    /// Writes all of `data`, also past the capacity: what a journal gives back goes
    /// in before its reader runs.
    pub fn restore(&self, data: &[u8]) -> io::Result<()> {
        let Some(end) = &self.end else {
            return Err(closed("PipeTx"));
        };
        end.pipe.with(|state| {
            if state.readers.open == 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if !data.is_empty() {
                state.add(data);
            }
            Ok(())
        })
    }

    /// Ready when a write of up to [`PIPE_BUF`] bytes does not have to wait, or when
    /// nobody can read any more (0).
    pub fn poll_write_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let Some(end) = &self.end else {
            return Poll::Ready(Err(closed("PipeTx")));
        };
        end.pipe.with(|state| {
            if state.readers.open == 0 {
                return Poll::Ready(Ok(0));
            }
            if state.content.is_full() {
                state.writers.wait(end.id, cx.waker());
                return Poll::Pending;
            }
            Poll::Ready(Ok(state.content.room().min(PIPE_CAPACITY)))
        })
    }

    /// Adds a handler, in place of the one with the same `key`. It hears at once
    /// whether there is room and whether the readers are gone, then of each change.
    pub fn set_interest_handler(&self, key: usize, mut handler: Box<dyn InterestHandler>) {
        let Some(end) = &self.end else {
            return;
        };
        let previous = end.pipe.with(|state| {
            if !state.content.is_full() {
                handler.push_interest(InterestType::Writable);
            }
            if state.readers.open == 0 {
                handler.push_interest(InterestType::Error);
            }
            let previous = state.writers.remove_handler(key);
            state.writers.handlers.push((key, handler));
            previous
        });
        // what a handler holds may want the lock when it goes
        drop(previous);
    }

    pub fn remove_interest_handler(&self, key: usize) -> Option<Box<dyn InterestHandler>> {
        let end = self.end.as_ref()?;
        end.pipe.with(|state| state.writers.remove_handler(key))
    }
}

impl Clone for PipeTx {
    fn clone(&self) -> Self {
        match &self.end {
            Some(end) => Self::open(&end.pipe),
            None => Self { end: None },
        }
    }
}

impl Drop for PipeTx {
    fn drop(&mut self) {
        self.close();
    }
}

impl Seek for Pipe {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.recv.seek(from)
    }
}

impl Seek for PipeRx {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Ok(0)
    }
}

impl Seek for PipeTx {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Ok(0)
    }
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.recv.read(buf)
    }
}

impl Read for PipeRx {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        virtual_mio::block_on(crate::AsyncReadExt::read(self, buf))
    }
}

impl std::io::Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.send.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.send.flush()
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.send.write_all(buf)
    }

    fn write_fmt(&mut self, fmt: std::fmt::Arguments<'_>) -> io::Result<()> {
        self.send.write_fmt(fmt)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.send.write_vectored(bufs)
    }
}

impl std::io::Write for PipeTx {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let Some(end) = &self.end else {
            return Err(closed("PipeTx"));
        };
        end.pipe
            .with(|state| state.try_write(buf))
            .unwrap_or_else(|| Err(io::ErrorKind::WouldBlock.into()))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl AsyncSeek for Pipe {
    fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        let this = Pin::new(&mut self.recv);
        this.start_seek(position)
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        let this = Pin::new(&mut self.recv);
        this.poll_complete(cx)
    }
}

impl AsyncSeek for PipeRx {
    fn start_seek(self: Pin<&mut Self>, _position: SeekFrom) -> io::Result<()> {
        Ok(())
    }
    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Ok(0))
    }
}

impl AsyncSeek for PipeTx {
    fn start_seek(self: Pin<&mut Self>, _position: SeekFrom) -> io::Result<()> {
        Ok(())
    }
    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Ok(0))
    }
}

impl AsyncWrite for Pipe {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = Pin::new(&mut self.send);
        this.poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        let this = Pin::new(&mut self.send);
        this.poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        let this = Pin::new(&mut self.send);
        this.poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<Result<usize, io::Error>> {
        let this = Pin::new(&mut self.send);
        this.poll_write_vectored(cx, bufs)
    }
}

impl AsyncWrite for PipeTx {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let Some(end) = &self.end else {
            return Poll::Ready(Err(closed("PipeTx")));
        };
        end.pipe.with(|state| match state.try_write(buf) {
            Some(result) => Poll::Ready(result),
            None => {
                state.writers.wait(end.id, cx.waker());
                Poll::Pending
            }
        })
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.close();
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for Pipe {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = Pin::new(&mut self.recv);
        this.poll_read(cx, buf)
    }
}

impl AsyncRead for PipeRx {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let Some(end) = &self.end else {
            return Poll::Ready(Err(closed("PipeRx")));
        };
        end.pipe.with(|state| {
            if state.content.is_empty() && state.writers.open > 0 {
                state.readers.wait(end.id, cx.waker());
                return Poll::Pending;
            }
            state.take(buf);
            Poll::Ready(Ok(()))
        })
    }
}

impl VirtualFile for Pipe {
    /// the last time the file was accessed in nanoseconds as a UNIX timestamp
    fn last_accessed(&self) -> u64 {
        0
    }

    /// the last time the file was modified in nanoseconds as a UNIX timestamp
    fn last_modified(&self) -> u64 {
        0
    }

    /// the time at which the file was created in nanoseconds as a UNIX timestamp
    fn created_time(&self) -> u64 {
        0
    }

    /// the size of the file in bytes
    fn size(&self) -> u64 {
        0
    }

    /// Change the size of the file, if the `new_size` is greater than the current size
    /// the extra bytes will be allocated and zeroed
    fn set_len(&mut self, _new_size: u64) -> crate::Result<()> {
        Ok(())
    }

    /// Request deletion of the file
    fn unlink(&mut self) -> Result<(), FsError> {
        Ok(())
    }

    /// Indicates if the file is opened or closed. This function must not block
    /// Defaults to a status of being constantly open
    fn is_open(&self) -> bool {
        !self.is_write_closed()
    }

    /// Polls the file for when there is data to be read
    fn poll_read_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.recv).poll_read_ready(cx)
    }

    /// Polls the file for when it is available for writing
    fn poll_write_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.send).poll_write_ready(cx)
    }
}

/// A pair of pipes that are connected together.
#[derive(Clone, Debug)]
pub struct DuplexPipe {
    front: Pipe,
    back: Pipe,
}

impl DuplexPipe {
    /// Get the sender pipe.
    pub fn front(&self) -> &Pipe {
        &self.front
    }

    /// Get the receiver pipe.
    pub fn back(&self) -> &Pipe {
        &self.back
    }

    /// Get the mutable sender pipe.
    pub fn front_mut(&mut self) -> &mut Pipe {
        &mut self.front
    }

    /// Get the receiver pipe.
    pub fn back_mut(&mut self) -> &mut Pipe {
        &mut self.back
    }

    /// Split into two pipes that are connected to each other
    pub fn split(self) -> (Pipe, Pipe) {
        (self.front, self.back)
    }

    /// Combines two ends of a duplex pipe back together again
    pub fn combine(front: Pipe, back: Pipe) -> Self {
        Self { front, back }
    }

    pub fn reverse(self) -> Self {
        let (front, back) = self.split();
        Self::combine(back, front)
    }
}

impl Default for DuplexPipe {
    fn default() -> Self {
        Self::new()
    }
}

impl DuplexPipe {
    pub fn new() -> DuplexPipe {
        let (end1, end2) = Pipe::channel();
        Self {
            front: end1,
            back: end2,
        }
    }
}

/// Shared version of BidiPipe for situations where you need
/// to emulate the old behaviour of `Pipe` (both send and recv on one channel).
pub type WasiBidirectionalSharedPipePair = ArcFile<DuplexPipe>;

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    use super::*;

    /// Counts how often a task that waits is woken.
    #[derive(Default)]
    struct Woken(AtomicUsize);

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Woken {
        fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    fn poll_write(tx: &mut PipeTx, woken: &Arc<Woken>, data: &[u8]) -> Poll<io::Result<usize>> {
        let waker = Waker::from(woken.clone());
        Pin::new(tx).poll_write(&mut Context::from_waker(&waker), data)
    }

    fn poll_read(rx: &mut PipeRx, woken: &Arc<Woken>) -> Poll<io::Result<Vec<u8>>> {
        let waker = Waker::from(woken.clone());
        let mut buf = [0; 64];
        let mut buf = ReadBuf::new(&mut buf);
        Pin::new(rx)
            .poll_read(&mut Context::from_waker(&waker), &mut buf)
            .map_ok(|()| buf.filled().to_vec())
    }

    fn is_writable(tx: &mut PipeTx, woken: &Arc<Woken>) -> bool {
        let waker = Waker::from(woken.clone());
        Pin::new(tx)
            .poll_write_ready(&mut Context::from_waker(&waker))
            .is_ready()
    }

    fn would_block(result: io::Result<usize>) -> bool {
        result.is_err_and(|err| err.kind() == io::ErrorKind::WouldBlock)
    }

    /// A pipe of a program with all but `room` bytes full
    fn pipe_with_room(room: usize) -> (PipeTx, PipeRx) {
        let (mut tx, rx) = Pipe::with_capacity(PIPE_CAPACITY).split();
        let full = vec![b'-'; PIPE_CAPACITY - room];
        assert_eq!(tx.write(&full).unwrap(), full.len());
        (tx, rx)
    }

    #[test]
    fn a_short_write_goes_in_whole_and_a_long_one_as_far_as_there_is_room() {
        let (mut tx, mut rx) = pipe_with_room(PIPE_BUF - 1);
        assert!(would_block(tx.write(&[1; PIPE_BUF])));
        // less room than a piece of PIPE_BUF bytes is none for a long write
        assert!(would_block(tx.write(&[1; 3 * PIPE_BUF])));
        assert_eq!(tx.write(&[1; PIPE_BUF - 1]).unwrap(), PIPE_BUF - 1);
        assert!(would_block(tx.write(&[1])));

        assert_eq!(rx.try_read(&mut [0; 2 * PIPE_BUF]), Some(2 * PIPE_BUF));
        assert_eq!(tx.write(&[1; 3 * PIPE_BUF]).unwrap(), 2 * PIPE_BUF);
        assert!(would_block(tx.write(&[1; 3 * PIPE_BUF])));
        assert_eq!(tx.write(&[]).unwrap(), 0);
    }

    #[test]
    fn a_full_pipe_wakes_its_writers_once_it_has_room() {
        let (mut tx, mut rx) = pipe_with_room(0);
        let (writer, poller) = (Arc::<Woken>::default(), Arc::<Woken>::default());
        assert!(poll_write(&mut tx, &writer, b"abc").is_pending());
        // the same handle waits once, another one beside it
        assert!(poll_write(&mut tx, &writer, b"abc").is_pending());
        let mut other = tx.clone();
        assert!(!is_writable(&mut other, &poller));

        assert_eq!(rx.try_read(&mut [0; PIPE_BUF - 1]), Some(PIPE_BUF - 1));
        assert_eq!((writer.count(), poller.count()), (0, 0));
        assert_eq!(rx.try_read(&mut [0; 1]), Some(1));
        assert_eq!((writer.count(), poller.count()), (1, 1));
        assert!(is_writable(&mut other, &poller));
        assert!(matches!(
            poll_write(&mut tx, &writer, b"abc"),
            Poll::Ready(Ok(3))
        ));
        // a pipe with room wakes nobody
        assert_eq!(rx.try_read(&mut [0; PIPE_BUF]), Some(PIPE_BUF));
        assert_eq!((writer.count(), poller.count()), (1, 1));
    }

    #[test]
    fn the_last_reader_ends_a_writer_that_waits() {
        let (mut tx, rx) = pipe_with_room(0);
        let writer = Arc::<Woken>::default();
        assert!(poll_write(&mut tx, &writer, b"abc").is_pending());
        let second = rx.clone();
        drop(rx);
        assert_eq!(writer.count(), 0);
        assert!(!tx.is_write_closed());
        drop(second);
        assert_eq!(writer.count(), 1);
        assert!(tx.is_write_closed());
        let Poll::Ready(Err(err)) = poll_write(&mut tx, &writer, b"abc") else {
            panic!("the write goes on without a reader");
        };
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn each_reader_that_waits_hears_of_data_and_of_the_end() {
        for pipe in [Pipe::new(), Pipe::with_capacity(PIPE_CAPACITY)] {
            let (mut tx, mut rx) = pipe.split();
            let mut other = rx.clone();
            let (first, second) = (Arc::<Woken>::default(), Arc::<Woken>::default());
            assert!(poll_read(&mut rx, &first).is_pending());
            assert!(poll_read(&mut other, &second).is_pending());
            assert_eq!(rx.try_read(&mut [0; 8]), None);
            tx.write_all(b"abc").unwrap();
            assert_eq!((first.count(), second.count()), (1, 1));
            assert!(matches!(poll_read(&mut rx, &first), Poll::Ready(Ok(got)) if got == b"abc"));

            assert!(poll_read(&mut other, &second).is_pending());
            let mut last = tx.clone();
            drop(tx);
            assert_eq!(second.count(), 1);
            last.write_all(b"d").unwrap();
            drop(last);
            assert!(matches!(poll_read(&mut other, &second), Poll::Ready(Ok(got)) if got == b"d"));
            assert!(
                matches!(poll_read(&mut other, &second), Poll::Ready(Ok(got)) if got.is_empty())
            );
            assert_eq!(rx.try_read(&mut [0; 8]), Some(0));
        }
    }

    #[test]
    fn a_pipe_without_a_capacity_takes_all_and_keeps_each_write_apart() {
        let read = |pipe: Pipe| {
            let (mut tx, mut rx) = pipe.split();
            tx.write_all(b"ab").unwrap();
            tx.write_all(b"cd").unwrap();
            let mut buf = [0; 8];
            let count = rx.try_read(&mut buf).unwrap();
            buf[..count].to_vec()
        };
        assert_eq!(read(Pipe::new()), b"ab");
        assert_eq!(read(Pipe::with_capacity(PIPE_CAPACITY)), b"abcd");

        let (mut tx, _rx) = Pipe::new().split();
        let much = vec![0; 3 * PIPE_CAPACITY];
        assert_eq!(tx.write(&much).unwrap(), much.len());
        assert!(is_writable(&mut tx, &Arc::default()));
    }

    #[test]
    fn a_journal_goes_past_the_capacity() {
        let (tx, mut rx) = pipe_with_room(1);
        tx.restore(b"abc").unwrap();
        let mut all = vec![0; 2 * PIPE_CAPACITY];
        assert_eq!(rx.try_read(&mut all), Some(PIPE_CAPACITY + 2));
        assert!(all.starts_with(b"-") && all[PIPE_CAPACITY - 1..].starts_with(b"abc"));
    }

    /// What a handler of epoll was told
    #[derive(Debug, Clone, Default)]
    struct Told(Arc<Mutex<Vec<InterestType>>>);

    impl InterestHandler for Told {
        fn push_interest(&mut self, interest: InterestType) {
            self.0.lock().unwrap().push(interest);
        }

        fn pop_interest(&mut self, interest: InterestType) -> bool {
            let mut told = self.0.lock().unwrap();
            let before = told.len();
            told.retain(|other| *other != interest);
            told.len() < before
        }

        fn has_interest(&self, interest: InterestType) -> bool {
            self.0.lock().unwrap().contains(&interest)
        }
    }

    impl Told {
        fn take(&self) -> Vec<InterestType> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    #[test]
    fn each_handler_of_the_write_end_hears_of_room_and_of_the_last_reader() {
        use InterestType::{Error, Writable};
        let (mut tx, mut rx) = Pipe::with_capacity(PIPE_CAPACITY).split();
        let (first, second) = (Told::default(), Told::default());
        tx.set_interest_handler(1, Box::new(first.clone()));
        tx.set_interest_handler(2, Box::new(second.clone()));
        assert_eq!(second.take(), [Writable]);

        // what was told is taken back when it is no longer so
        assert_eq!(tx.write(&[0; PIPE_CAPACITY]).unwrap(), PIPE_CAPACITY);
        assert!(first.take().is_empty());
        assert_eq!(rx.try_read(&mut [0; 1]), Some(1));
        assert!(first.take().is_empty());
        assert_eq!(rx.try_read(&mut [0; PIPE_BUF]), Some(PIPE_BUF));
        assert_eq!(first.take(), [Writable]);
        assert_eq!(second.take(), [Writable]);
        // an edge, not a level
        assert_eq!(rx.try_read(&mut [0; PIPE_BUF]), Some(PIPE_BUF));
        assert!(first.take().is_empty());

        assert!(tx.remove_interest_handler(2).is_some());
        assert!(tx.remove_interest_handler(2).is_none());
        drop(rx);
        assert_eq!(first.take(), [Writable, Error]);
        assert!(second.take().is_empty());
    }

    #[test]
    fn blocks_of_many_writers_arrive_whole_and_in_the_order_of_each() {
        const WRITERS: u8 = 4;
        const BLOCKS: u8 = 200;
        let (tx, mut rx) = Pipe::with_capacity(PIPE_CAPACITY).split();
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let mut tx = tx.clone();
                std::thread::spawn(move || {
                    for number in 0..BLOCKS {
                        let mut block = [writer; PIPE_BUF];
                        block[1] = number;
                        virtual_mio::block_on(crate::AsyncWriteExt::write_all(&mut tx, &block))
                            .unwrap();
                    }
                })
            })
            .collect();
        drop(tx);

        let mut all = Vec::new();
        rx.read_to_end(&mut all).unwrap();
        writers.into_iter().for_each(|w| w.join().unwrap());
        assert_eq!(
            all.len(),
            PIPE_BUF * usize::from(WRITERS) * usize::from(BLOCKS)
        );
        let mut next = [0; WRITERS as usize];
        for block in all.chunks(PIPE_BUF) {
            let writer = block[0];
            assert!(block[2..].iter().all(|byte| *byte == writer));
            assert_eq!(block[1], next[usize::from(writer)]);
            next[usize::from(writer)] += 1;
        }
    }
}

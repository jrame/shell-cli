//! Bounded JSON framing, the owner's connection threads and authenticated
//! loopback owner requests.
use super::{
    fault, io_fault, local, screen_wait_mode, storage::stopped_owner, Action, Entry, ErrorCode,
    Fault, Reply, Request, MAX_FRAME,
};
use crate::cli::expected_id;
use serde::Serialize;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// Read and write timeout of one owner connection.
pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// Synchronous screen waits parked at once.
pub(super) const MAX_PENDING: usize = 32;
/// Connection threads at once: 64 reading or replying plus the parked waits.
const MAX_CONNECTIONS: usize = 64 + MAX_PENDING;

/// Returns one request's reply to the connection thread that read it.
pub(super) struct Responder {
    reply: mpsc::SyncSender<Reply>,
    written: mpsc::Receiver<()>,
}

impl Responder {
    /// Hand over the reply without waiting for the client. The receiver
    /// signals when the connection thread has finished writing it.
    pub(super) fn send(self, reply: Reply) -> mpsc::Receiver<()> {
        let _ = self.reply.send(reply);
        self.written
    }
}

pub(super) type Incoming = Result<(Request, Responder), Fault>;

/// Counting semaphore bounding connection threads.
#[derive(Default)]
struct Slots {
    used: Mutex<usize>,
    freed: Condvar,
}

struct Slot(Arc<Slots>);

impl Slots {
    fn acquire(self: &Arc<Self>) -> Slot {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while *used >= MAX_CONNECTIONS {
            used = self.freed.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += 1;
        Slot(self.clone())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        *self.0.used.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        self.0.freed.notify_one();
    }
}

/// Stops the accept thread when dropped, closing the listener.
pub(super) struct Acceptor {
    stop: Arc<AtomicBool>,
    port: u16,
}

impl Drop for Acceptor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept; the process exits soon in any case.
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)),
            Duration::from_millis(200),
        );
    }
}

/// Accept owner connections on background threads. Each connection thread
/// reads one bounded frame (so a slow or idle client delays only itself),
/// forwards it with a `Responder`, then writes the reply it is handed.
pub(super) fn accept_requests(
    listener: TcpListener,
) -> Result<(Acceptor, mpsc::Receiver<Incoming>), Fault> {
    listener.set_nonblocking(false).map_err(local)?;
    let port = listener.local_addr().map_err(local)?.port();
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let slots = Arc::new(Slots::default());
    thread::Builder::new()
        .name("accept".into())
        .spawn(move || loop {
            // Wait for a free slot first: excess clients queue in the backlog.
            let slot = slots.acquire();
            let accepted = listener.accept();
            if stopped.load(Ordering::SeqCst) {
                break;
            }
            match accepted {
                Ok((stream, _)) => {
                    let tx = tx.clone();
                    // A failed spawn drops (resets) only this connection.
                    let _ = thread::Builder::new()
                        .name("connection".into())
                        .spawn(move || connection(stream, tx, slot));
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => {
                    let _ = tx.send(Err(local(e)));
                    break;
                }
            }
        })
        .map_err(local)?;
    Ok((Acceptor { stop, port }, rx))
}

fn connection(stream: TcpStream, requests: mpsc::Sender<Incoming>, _slot: Slot) {
    // Winsock sockets can inherit nonblocking mode from their listener. The
    // reader must wait for the complete frame; otherwise a valid client can be
    // reset before its first byte arrives (especially the polling viewer).
    if stream.set_nonblocking(false).is_err()
        || stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
    {
        return;
    }
    // Malformed, slow or unauthenticated clients cannot stop the session owner.
    let Ok(request) = read_frame::<Request>(&stream) else {
        return;
    };
    let (reply, replies) = mpsc::sync_channel(1);
    let (written, done) = mpsc::channel();
    let responder = Responder {
        reply,
        written: done,
    };
    if requests.send(Ok((request, responder))).is_err() {
        return;
    }
    // The owner drops a responder without replying only while exiting.
    if let Ok(reply) = replies.recv() {
        let mut stream = stream;
        // A disconnected caller never causes input to be replayed or SSH killed.
        let _ = write_frame(&mut stream, &reply);
    }
    let _ = written.send(());
}

pub(super) fn write_frame(writer: &mut impl Write, value: &impl Serialize) -> Result<(), Fault> {
    let mut bytes = serde_json::to_vec(value).map_err(local)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).map_err(io_fault)
}

pub(super) fn read_frame<T: serde::de::DeserializeOwned>(reader: impl Read) -> Result<T, Fault> {
    let mut line = Vec::new();
    BufReader::new(reader.take(MAX_FRAME + 1))
        .read_until(b'\n', &mut line)
        .map_err(io_fault)?;
    if line.len() as u64 > MAX_FRAME || line.last() != Some(&b'\n') {
        return Err(local("incomplete or oversized local protocol frame"));
    }
    serde_json::from_slice(&line).map_err(local)
}

pub(super) fn request(entry: &Entry, action: Action, timeout: u64) -> Result<Reply, Fault> {
    request_until(entry, action, timeout, None)
}

pub(super) fn deadline_error() -> Fault {
    fault(
        ErrorCode::Timeout,
        "transfer deadline exceeded before SFTP started",
    )
}
pub(super) fn remaining(deadline: Instant) -> Result<Duration, Fault> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|t| !t.is_zero())
        .ok_or_else(deadline_error)
}

/// Apply the same deadline to each blocking operation, including partial reads.
struct DeadlineStream {
    stream: TcpStream,
    deadline: Option<Instant>,
}
impl DeadlineStream {
    fn budget(&self) -> std::io::Result<Option<Duration>> {
        self.deadline
            .map(remaining)
            .transpose()
            .map_err(|_| std::io::ErrorKind::TimedOut.into())
    }
}
impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(t) = self.budget()? {
            self.stream.set_read_timeout(Some(t))?;
        }
        self.stream.read(buf)
    }
}
impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(t) = self.budget()? {
            self.stream.set_write_timeout(Some(t))?;
        }
        self.stream.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}
pub(super) fn request_until(
    entry: &Entry,
    action: Action,
    timeout: u64,
    deadline: Option<Instant>,
) -> Result<Reply, Fault> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, entry.port));
    let stream = TcpStream::connect_timeout(
        &addr,
        deadline
            .map(remaining)
            .transpose()?
            .unwrap_or(Duration::from_secs(timeout)),
    )
    .map_err(|e| {
        if e.kind() == std::io::ErrorKind::ConnectionRefused {
            stopped_owner()
        } else {
            io_fault(e)
        }
    })?;
    // The owner needs its entire wait budget, plus time to serialize and return
    // the final screen. A transport deadline at the same instant loses that reply.
    let wait_mode = screen_wait_mode(&action);
    let response_timeout = timeout
        + if matches!(wait_mode, Some((false, _))) {
            2
        } else {
            0
        };
    stream
        .set_read_timeout(Some(Duration::from_secs(response_timeout)))
        .map_err(local)?;
    stream
        .set_write_timeout(Some(Duration::from_secs(timeout)))
        .map_err(local)?;
    let mutation = matches!(
        action,
        Action::Send { .. } | Action::Keys { .. } | Action::Resize { .. } | Action::Close { .. }
    ) || expected_id(&action).is_some();
    let mut stream = DeadlineStream { stream, deadline };
    let result = (|| {
        write_frame(
            &mut stream,
            &Request {
                token: entry.token.clone(),
                action,
                timeout,
            },
        )?;
        read_frame(stream)
    })();
    result.map_err(|mut e: Fault| {
        e.unknown = mutation;
        e.message = format!(
            "local session request failed; inspect status before retrying: {}",
            e.message
        );
        e
    })
}

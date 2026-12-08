use std::fmt;
use std::io::{self, BufReader};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::PROTOCOL_VERSION;
use crate::frame::Frame;
use crate::message::{
    ClientMessage, DaemonMessage, Incoming, Outcome, read_incoming, write_message,
};

/// How long `request` and `get_tree` wait for their `result`.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// What the daemon said in its `hello`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonHello {
    pub protocol: u32,
    pub version: String,
    pub pid: u32,
}

#[derive(Debug)]
pub enum ClientError {
    /// Nothing accepted a connection on the path.
    NoDaemon {
        path: PathBuf,
        source: io::Error,
    },
    Io(io::Error),
    /// The daemon answered, but not with a `hello` this client can speak to,
    /// or not with the `result` of a request in time.
    Protocol(String),
    /// The daemon answered with a `result` error.
    Daemon(String),
    /// The daemon answered `hello` with `refused`; holds its reason.
    Refused(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::NoDaemon { path, .. } => {
                write!(f, "no gisd answering on {}", path.display())
            }
            ClientError::Io(err) => write!(f, "gisd connection failed: {err}"),
            ClientError::Protocol(reason) | ClientError::Daemon(reason) => f.write_str(reason),
            ClientError::Refused(reason) => write!(f, "gisd refused this connection: {reason}"),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ClientError::NoDaemon { source, .. } | ClientError::Io(source) => Some(source),
            ClientError::Protocol(_) | ClientError::Daemon(_) | ClientError::Refused(_) => None,
        }
    }
}

impl From<io::Error> for ClientError {
    fn from(err: io::Error) -> ClientError {
        ClientError::Io(err)
    }
}

/// One connection to `gisd`, past the `hello` exchange.
pub struct Client {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    hello: DaemonHello,
    next_id: u64,
    reply_timeout: Duration,
}

impl Client {
    /// Connects to `path` and exchanges `hello`, naming this client `client`.
    pub fn connect(path: &Path, client: &str) -> Result<Client, ClientError> {
        let stream = UnixStream::connect(path).map_err(|source| ClientError::NoDaemon {
            path: path.to_path_buf(),
            source,
        })?;
        let mut reader = BufReader::new(stream.try_clone()?);
        write_message(
            &mut &stream,
            &ClientMessage::Hello {
                protocol: PROTOCOL_VERSION,
                client: client.to_owned(),
            },
        )?;

        let answer = read_incoming::<DaemonMessage>(&mut reader)?;
        let hello = match answer {
            Some(Incoming::Message(DaemonMessage::Hello {
                protocol,
                version,
                pid,
            })) => DaemonHello {
                protocol,
                version,
                pid,
            },
            Some(Incoming::Message(DaemonMessage::Refused { reason })) => {
                return Err(ClientError::Refused(reason));
            }
            None => {
                return Err(ClientError::Protocol(format!(
                    "gisd on {} closed the connection before hello",
                    path.display()
                )));
            }
            Some(other) => {
                return Err(ClientError::Protocol(format!(
                    "gisd on {} answered hello with {other:?}",
                    path.display()
                )));
            }
        };
        if hello.protocol != PROTOCOL_VERSION {
            return Err(ClientError::Protocol(format!(
                "gisd on {} speaks protocol {}, this client {PROTOCOL_VERSION}",
                path.display(),
                hello.protocol
            )));
        }
        Ok(Client {
            stream,
            reader,
            hello,
            next_id: 1,
            reply_timeout: REPLY_TIMEOUT,
        })
    }

    pub fn hello(&self) -> &DaemonHello {
        &self.hello
    }

    /// A second `Client` on the same connection, to write with while this
    /// one reads. Bytes this one has already read stay with it, so only this
    /// one reads.
    pub fn try_clone(&self) -> io::Result<Client> {
        let stream = self.stream.try_clone()?;
        Ok(Client {
            reader: BufReader::new(stream.try_clone()?),
            stream,
            hello: self.hello.clone(),
            next_id: self.next_id,
            reply_timeout: self.reply_timeout,
        })
    }

    /// Ends the connection for this `Client` and every clone of it: a read
    /// blocked in another thread returns end of file, and the daemon reads
    /// end of file.
    pub fn shutdown(&self) -> io::Result<()> {
        match self.stream.shutdown(Shutdown::Both) {
            // macOS answers a socket the daemon has already closed this way.
            Err(err) if err.kind() == io::ErrorKind::NotConnected => Ok(()),
            done => done,
        }
    }

    /// Makes `send` and `send_frame` fail with `WouldBlock` once a write has
    /// waited `timeout` for a daemon that reads nothing; none waits for ever.
    /// It holds for every clone of this connection. A write that failed may
    /// have sent part of a message, so the connection is no use after it.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_write_timeout(timeout)
    }

    /// Writes one message and reads nothing.
    pub fn send(&self, message: &ClientMessage) -> io::Result<()> {
        write_message(&mut &self.stream, message)
    }

    pub fn send_frame(&self, frame: &Frame) -> io::Result<()> {
        frame.write_to(&mut &self.stream)
    }

    /// The next message or frame from the daemon; `None` once it closed the connection.
    pub fn read(&mut self) -> io::Result<Option<Incoming<DaemonMessage>>> {
        read_incoming(&mut self.reader)
    }

    /// Runs `action` and returns the `ok` value of its `result`.
    pub fn request(
        &mut self,
        action: &str,
        args: Map<String, Value>,
    ) -> Result<Value, ClientError> {
        let id = self.next_id();
        self.call(
            id,
            &ClientMessage::Request {
                id,
                action: action.to_owned(),
                args,
            },
        )
    }

    /// The daemon's tree, as the `ok` value of its `result`.
    pub fn get_tree(&mut self) -> Result<Value, ClientError> {
        let id = self.next_id();
        self.call(id, &ClientMessage::GetTree { id })
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Sends `message` and reads until the `result` for `id`, skipping other
    /// messages and frames, for at most `reply_timeout`.
    fn call(&mut self, id: u64, message: &ClientMessage) -> Result<Value, ClientError> {
        self.send(message)?;
        let deadline = Instant::now() + self.reply_timeout;
        let answer = self.read_result(id, deadline);
        // macOS refuses to set a timeout on a socket the daemon has closed,
        // and a closed socket never blocks a read.
        let _ = self.stream.set_read_timeout(None);
        match answer? {
            Outcome::Ok(value) => Ok(value),
            Outcome::Error(error) => Err(ClientError::Daemon(error)),
        }
    }

    fn read_result(&mut self, id: u64, deadline: Instant) -> Result<Outcome, ClientError> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(no_answer(id, self.reply_timeout));
            }
            let _ = self.stream.set_read_timeout(Some(left));
            match self.read() {
                Ok(Some(Incoming::Message(DaemonMessage::Result { id: got, outcome }))) => {
                    if got == id {
                        return Ok(outcome);
                    }
                    return Err(ClientError::Protocol(format!(
                        "gisd answered request {id} with the result of {got}"
                    )));
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err(ClientError::Protocol(format!(
                        "gisd closed the connection before answering request {id}"
                    )));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(no_answer(id, self.reply_timeout));
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
}

fn no_answer(id: u64, timeout: Duration) -> ClientError {
    ClientError::Protocol(format!(
        "gisd did not answer request {id} within {} s",
        timeout.as_secs_f32()
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::thread;

    use serde_json::json;

    use super::*;

    /// A daemon on a socket in a temporary folder, removed once connected,
    /// that answers `hello`, then hands the connection to `then`.
    fn with_daemon(
        name: &str,
        then: impl FnOnce(&UnixStream, &mut BufReader<UnixStream>) + Send + 'static,
    ) -> (Client, thread::JoinHandle<()>) {
        let dir = std::env::temp_dir().join(format!("gis-client-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("gisd.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let daemon = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            read_incoming::<ClientMessage>(&mut reader).unwrap();
            let hello = DaemonMessage::Hello {
                protocol: PROTOCOL_VERSION,
                version: "0".into(),
                pid: 1,
            };
            write_message(&mut &stream, &hello).unwrap();
            then(&stream, &mut reader);
        });
        let client = Client::connect(&socket, "test");
        std::fs::remove_dir_all(&dir).unwrap();
        let mut client = client.unwrap();
        client.reply_timeout = Duration::from_millis(300);
        (client, daemon)
    }

    fn next_request_id(reader: &mut BufReader<UnixStream>) -> u64 {
        match read_incoming::<ClientMessage>(reader).unwrap() {
            Some(Incoming::Message(
                ClientMessage::Request { id, .. } | ClientMessage::GetTree { id },
            )) => id,
            other => panic!("expected a request, got {other:?}"),
        }
    }

    fn answer(stream: &UnixStream, id: u64, outcome: Outcome) {
        write_message(&mut &*stream, &DaemonMessage::Result { id, outcome }).unwrap();
    }

    #[test]
    fn a_result_after_other_messages_answers_its_request() {
        let (mut client, daemon) = with_daemon("ok", |stream, reader| {
            let id = next_request_id(reader);
            write_message(
                &mut &*stream,
                &DaemonMessage::Exited {
                    tab: 3,
                    status: None,
                },
            )
            .unwrap();
            answer(stream, id, Outcome::Ok(json!({"tab": 4})));
            let id = next_request_id(reader);
            answer(stream, id, Outcome::Error("no tab 99".into()));
        });
        assert_eq!(
            client.request("tab.new-terminal", Map::new()).unwrap(),
            json!({"tab": 4})
        );
        let err = client.get_tree().unwrap_err();
        assert!(
            matches!(&err, ClientError::Daemon(e) if e == "no tab 99"),
            "{err:?}"
        );
        daemon.join().unwrap();
    }

    #[test]
    fn a_daemon_that_never_answers_ends_in_an_error() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (mut client, daemon) = with_daemon("silent", move |_, reader| {
            next_request_id(reader);
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        let started = Instant::now();
        let err = client.get_tree().unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(err.to_string().contains("did not answer"), "{err}");
        tx.send(()).unwrap();
        daemon.join().unwrap();
    }

    #[test]
    fn a_result_for_another_id_is_an_error() {
        let (mut client, daemon) = with_daemon("other-id", |stream, reader| {
            let id = next_request_id(reader);
            answer(stream, id + 7, Outcome::Ok(json!({})));
        });
        let err = client.request("workspace.new", Map::new()).unwrap_err();
        assert!(matches!(err, ClientError::Protocol(_)), "{err:?}");
        daemon.join().unwrap();
    }

    #[test]
    fn a_close_mid_message_is_an_error() {
        let (mut client, daemon) = with_daemon("mid-message", |stream, reader| {
            next_request_id(reader);
            (&*stream)
                .write_all(br#"{"type":"result","id":1,"ok""#)
                .unwrap();
        });
        assert!(client.get_tree().is_err());
        daemon.join().unwrap();
    }

    #[test]
    fn a_close_before_the_answer_is_an_error() {
        let (mut client, daemon) = with_daemon("closed", |_, reader| {
            next_request_id(reader);
        });
        let err = client.get_tree().unwrap_err();
        assert!(err.to_string().contains("closed"), "{err}");
        daemon.join().unwrap();
    }

    #[test]
    fn writes_to_a_daemon_that_reads_nothing_fail_after_the_write_timeout() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (client, daemon) = with_daemon("full", move |_, _| {
            rx.recv_timeout(Duration::from_secs(20)).unwrap();
        });
        let timeout = Duration::from_millis(300);
        client.set_write_timeout(Some(timeout)).unwrap();
        let key = Frame {
            tab: 3,
            bytes: vec![b'a'],
        };
        let started = Instant::now();
        let mut sent = 0;
        let err = loop {
            match client.send_frame(&key) {
                Ok(()) => sent += 1,
                Err(err) => break err,
            }
            assert!(sent < 1_000_000, "a socket buffer that never fills");
        };
        let waited = started.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err}");
        assert!(sent > 0, "no frame went out");
        assert!(
            waited >= timeout && waited < Duration::from_secs(5),
            "the write failed after {waited:?}"
        );

        let started = Instant::now();
        let err = client.send(&ClientMessage::Subscribe).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err}");
        assert!(started.elapsed() >= timeout);

        client.shutdown().unwrap();
        let started = Instant::now();
        let err = client.send_frame(&key).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
        assert!(started.elapsed() < timeout, "a write after shutdown waited");
        tx.send(()).unwrap();
        daemon.join().unwrap();
    }

    #[test]
    fn a_clone_writes_while_the_original_reads_until_shutdown() {
        let (mut client, daemon) = with_daemon("clone", |stream, reader| {
            assert_eq!(
                read_incoming::<ClientMessage>(reader).unwrap(),
                Some(Incoming::Message(ClientMessage::Subscribe))
            );
            write_message(
                &mut &*stream,
                &DaemonMessage::Exited {
                    tab: 5,
                    status: None,
                },
            )
            .unwrap();
            assert_eq!(read_incoming::<ClientMessage>(reader).unwrap(), None);
        });
        let writer = client.try_clone().unwrap();
        writer.send(&ClientMessage::Subscribe).unwrap();
        let reading = thread::spawn(move || {
            let first = client.read().unwrap();
            let second = client.read().unwrap();
            (first, second)
        });
        thread::sleep(Duration::from_millis(50));
        writer.shutdown().unwrap();
        let (first, second) = reading.join().unwrap();
        daemon.join().unwrap();
        assert_eq!(
            first,
            Some(Incoming::Message(DaemonMessage::Exited {
                tab: 5,
                status: None
            }))
        );
        assert_eq!(second, None);
    }
}

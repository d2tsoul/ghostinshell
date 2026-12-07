use std::fmt;
use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use crate::PROTOCOL_VERSION;
use crate::frame::Frame;
use crate::message::{ClientMessage, DaemonMessage, Incoming, read_incoming, write_message};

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
    /// The daemon answered, but not with a `hello` this client can speak to.
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::NoDaemon { path, .. } => {
                write!(f, "no gisd answering on {}", path.display())
            }
            ClientError::Io(err) => write!(f, "gisd connection failed: {err}"),
            ClientError::Protocol(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ClientError::NoDaemon { source, .. } | ClientError::Io(source) => Some(source),
            ClientError::Protocol(_) => None,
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
        })
    }

    pub fn hello(&self) -> &DaemonHello {
        &self.hello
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
}

use std::io::{self, BufReader};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::thread;

use gis_proto::{
    ClientMessage, DaemonMessage, Incoming, Outcome, PROTOCOL_VERSION, read_incoming, write_message,
};

use crate::daemon::Daemon;

/// Accepts connections forever, one thread each, all sharing one `Daemon`.
pub fn run(listener: UnixListener, daemon: Arc<Daemon>) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let daemon = Arc::clone(&daemon);
                thread::spawn(move || {
                    if let Err(err) = serve(&stream, &daemon) {
                        eprintln!("gisd: connection closed: {err}");
                    }
                });
            }
            Err(err) => eprintln!("gisd: accept failed: {err}"),
        }
    }
}

/// Reads until the client leaves or sends what does not parse; either closes the connection.
fn serve(stream: &UnixStream, daemon: &Daemon) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    while let Some(incoming) = read_incoming::<ClientMessage>(&mut reader)? {
        match incoming {
            Incoming::Message(ClientMessage::Hello { .. }) => {
                write_message(&mut &*stream, &hello())?;
            }
            Incoming::Message(ClientMessage::Request { id, action, args }) => {
                let outcome = match daemon.request(&action, &args) {
                    Ok(ok) => Outcome::Ok(ok),
                    Err(error) => Outcome::Error(error),
                };
                write_message(&mut &*stream, &DaemonMessage::Result { id, outcome })?;
            }
            Incoming::Message(ClientMessage::GetTree { id }) => {
                let outcome = Outcome::Ok(daemon.tree());
                write_message(&mut &*stream, &DaemonMessage::Result { id, outcome })?;
            }
            Incoming::Message(_) | Incoming::Frame(_) => {}
        }
    }
    Ok(())
}

fn hello() -> DaemonMessage {
    DaemonMessage::Hello {
        protocol: PROTOCOL_VERSION,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: std::process::id(),
    }
}

use std::io::{self, BufReader};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::thread;

use gis_proto::{ClientMessage, DaemonMessage, Incoming, Outcome, PROTOCOL_VERSION, read_incoming};

use crate::daemon::{Daemon, Subscription};

#[path = "attach.rs"]
mod attach;

use attach::Connection;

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

/// Serves the client until it leaves or sends what does not parse, then
/// shuts the socket, which ends a write still waiting on the client, and
/// detaches every tab and ends the subscription.
fn serve(stream: &UnixStream, daemon: &Daemon) -> io::Result<()> {
    let mut connection = Connection::new(stream.try_clone()?);
    let mut subscription = None;
    let served = read_until_closed(stream, &mut connection, &mut subscription, daemon);
    let _ = stream.shutdown(Shutdown::Both);
    drop(subscription);
    drop(connection);
    served
}

fn read_until_closed(
    stream: &UnixStream,
    connection: &mut Connection,
    subscription: &mut Option<Subscription>,
    daemon: &Daemon,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    while let Some(incoming) = read_incoming::<ClientMessage>(&mut reader)? {
        let message = match incoming {
            Incoming::Message(message) => message,
            Incoming::Frame(frame) => {
                connection.input(daemon, frame.tab, &frame.bytes)?;
                continue;
            }
        };
        match message {
            ClientMessage::Hello { .. } => connection.reply(&hello())?,
            ClientMessage::Request { id, action, args } => {
                let outcome = match daemon.request(&action, &args) {
                    Ok(ok) => Outcome::Ok(ok),
                    Err(error) => Outcome::Error(error),
                };
                connection.reply(&DaemonMessage::Result { id, outcome })?;
            }
            ClientMessage::GetTree { id } => {
                let outcome = Outcome::Ok(daemon.tree());
                connection.reply(&DaemonMessage::Result { id, outcome })?;
            }
            ClientMessage::Attach { tab, cols, rows } => {
                connection.attach(daemon, tab, cols, rows)?;
            }
            ClientMessage::Detach { tab } => connection.detach(daemon, tab)?,
            ClientMessage::Resize { tab, cols, rows } => {
                connection.resize(daemon, tab, cols, rows)?;
            }
            ClientMessage::Rows {
                id,
                tab,
                from,
                count,
            } => connection.rows(daemon, id, tab, from, count)?,
            ClientMessage::Subscribe => match subscription {
                Some(subscription) => daemon.resend(subscription),
                None => *subscription = Some(daemon.subscribe(connection.whole_writer())?),
            },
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

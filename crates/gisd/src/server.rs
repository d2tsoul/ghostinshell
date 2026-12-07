use std::io::{self, BufReader};
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;

use gis_proto::{
    ClientMessage, DaemonMessage, Incoming, PROTOCOL_VERSION, read_incoming, write_message,
};

/// Accepts connections forever, one thread each.
pub fn run(listener: UnixListener) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                thread::spawn(move || {
                    if let Err(err) = serve(&stream) {
                        eprintln!("gisd: connection closed: {err}");
                    }
                });
            }
            Err(err) => eprintln!("gisd: accept failed: {err}"),
        }
    }
}

/// Reads until the client leaves or sends what does not parse; either closes the connection.
fn serve(stream: &UnixStream) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    while let Some(incoming) = read_incoming::<ClientMessage>(&mut reader)? {
        match incoming {
            Incoming::Message(ClientMessage::Hello { .. }) => {
                write_message(&mut &*stream, &hello())?;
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

use std::fs;
use std::io::BufReader;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::thread;

use gis_proto::{
    ClientMessage, DaemonMessage, Incoming, PROTOCOL_VERSION, read_incoming, write_message,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gis-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), "[socket]\naccess = \"user\"\n").unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn gis_ping(dir: &TempDir, socket: &PathBuf) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_gis"))
        .arg("ping")
        .env("GIS_SOCKET", socket)
        .env("GIS_CONFIG", dir.0.join("config.toml"))
        .output()
        .unwrap()
}

#[test]
fn ping_prints_the_daemons_hello() {
    let dir = TempDir::new("ping");
    let socket = dir.0.join("gisd.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let daemon = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        match read_incoming::<ClientMessage>(&mut reader).unwrap() {
            Some(Incoming::Message(ClientMessage::Hello { protocol, .. })) => {
                assert_eq!(protocol, PROTOCOL_VERSION)
            }
            other => panic!("expected hello, got {other:?}"),
        }
        let hello = DaemonMessage::Hello {
            protocol: PROTOCOL_VERSION,
            version: "9.9.9".into(),
            pid: 42,
        };
        write_message(&mut &stream, &hello).unwrap();
    });

    let output = gis_ping(&dir, &socket);
    daemon.join().unwrap();

    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "gisd 9.9.9 pid 42 protocol 1\n"
    );
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn ping_with_no_daemon_exits_1() {
    let dir = TempDir::new("nodaemon");
    let socket = dir.0.join("gisd.sock");

    let output = gis_ping(&dir, &socket);

    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!("no gisd answering on {}\n", socket.display())
    );
    assert!(output.stdout.is_empty());
    assert_eq!(output.status.code(), Some(1));
}

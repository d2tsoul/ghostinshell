use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;

use gis_proto::{DaemonMessage, write_message};

const REASON: &str = "socket.access is off";

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gis-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn gis(socket: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gis"))
        .args(args)
        .env("GIS_SOCKET", socket)
        .output()
        .unwrap()
}

#[test]
fn criterion_7_gis_exits_2_when_refused_and_1_otherwise() {
    let dir = TempDir::new("refused");
    let socket = dir.0.join("gisd.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let commands = [["ping"], ["tree"]];
    let daemon = thread::spawn(move || {
        for _ in 0..commands.len() {
            let (stream, _) = listener.accept().unwrap();
            let mut hello = String::new();
            BufReader::new(&stream).read_line(&mut hello).unwrap();
            assert!(hello.contains("\"hello\""), "{hello}");
            let refused = DaemonMessage::Refused {
                reason: REASON.into(),
            };
            write_message(&mut &stream, &refused).unwrap();
        }
    });

    for args in commands {
        let output = gis(&socket, &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "gis {args:?}: {stderr}");
        assert!(stderr.contains(REASON), "gis {args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "gis {args:?}");
    }
    daemon.join().unwrap();

    let nowhere = dir.0.join("none.sock");
    let output = gis(&nowhere, &["ping"]);
    assert_eq!(output.status.code(), Some(1), "no daemon");
    let output = gis(&nowhere, &["bogus"]);
    assert_eq!(output.status.code(), Some(1), "usage error");
    assert_eq!(gis(&nowhere, &["--version"]).status.code(), Some(0));
}

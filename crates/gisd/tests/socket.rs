use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use gis_proto::{Client, PROTOCOL_VERSION};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gisd-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), "[socket]\naccess = \"user\"\n").unwrap();
        TempDir(dir)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("run").join("gisd.sock")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn gisd(dir: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gisd"));
    command
        .env("GIS_SOCKET", dir.socket())
        .env("GIS_CONFIG", dir.0.join("config.toml"))
        .stdin(Stdio::null());
    command
}

fn start(dir: &TempDir) -> Daemon {
    let daemon = Daemon(gisd(dir).stderr(Stdio::null()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    while Client::connect(&dir.socket(), "test").is_err() {
        assert!(
            Instant::now() < deadline,
            "gisd never answered on {:?}",
            dir.socket()
        );
        thread::sleep(Duration::from_millis(20));
    }
    daemon
}

fn assert_hello(path: &Path, daemon: &Daemon) {
    let client = Client::connect(path, "test").unwrap();
    let hello = client.hello();
    assert_eq!(hello.protocol, PROTOCOL_VERSION);
    assert_eq!(hello.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(hello.pid, daemon.0.id());
}

#[test]
fn nonsense_is_disconnected_and_two_clients_get_hello() {
    let dir = TempDir::new("hello");
    let daemon = start(&dir);

    let mut nonsense = UnixStream::connect(dir.socket()).unwrap();
    nonsense.write_all(b"nonsense\n").unwrap();
    nonsense
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut rest = Vec::new();
    assert_eq!(nonsense.read_to_end(&mut rest).unwrap(), 0, "disconnected");

    let barrier = Arc::new(Barrier::new(2));
    let clients: Vec<_> = (0..2)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let path = dir.socket();
            thread::spawn(move || {
                barrier.wait();
                Client::connect(&path, "test").unwrap().hello().clone()
            })
        })
        .collect();
    for client in clients {
        let hello = client.join().unwrap();
        assert_eq!(hello.protocol, PROTOCOL_VERSION);
        assert_eq!(hello.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(hello.pid, daemon.0.id());
    }
}

#[test]
fn a_second_daemon_on_the_same_path_is_refused() {
    let dir = TempDir::new("second");
    let first = start(&dir);

    let second = gisd(&dir).output().unwrap();
    assert!(!second.status.success());
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains(dir.socket().to_str().unwrap()),
        "stderr names the path: {stderr}"
    );

    assert_hello(&dir.socket(), &first);
}

#[test]
fn a_stale_socket_is_replaced_with_private_modes() {
    let dir = TempDir::new("stale");
    let socket = dir.socket();
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    fs::set_permissions(socket.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
    drop(UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());

    let daemon = start(&dir);

    assert_hello(&socket, &daemon);
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&socket), 0o600);
    assert_eq!(mode(socket.parent().unwrap()), 0o700);
}

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use gis_proto::{Client, ClientError};

const WAIT: Duration = Duration::from_secs(10);

/// A new folder holding `config.toml` with `contents` and an empty `home`;
/// removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str, contents: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gisd-config-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("home")).unwrap();
        fs::write(dir.join("config.toml"), contents).unwrap();
        TempDir(dir)
    }

    fn config(&self) -> PathBuf {
        self.0.join("config.toml")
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

/// A `gisd` of the test's own with its stderr read line by line; killed by
/// its pid on drop, also when an assertion fails. Drops before its folder.
struct Gisd {
    process: Child,
    stderr: Receiver<String>,
    dir: TempDir,
}

impl Gisd {
    fn start(name: &str, config: &str) -> Gisd {
        let dir = TempDir::new(name, config);
        let home = dir.0.join("home");
        let mut process = Command::new(env!("CARGO_BIN_EXE_gisd"))
            .env("GIS_SOCKET", dir.socket())
            .env("GIS_CONFIG", dir.config())
            .env("HOME", &home)
            .env("ZDOTDIR", &home)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let reader = BufReader::new(process.stderr.take().unwrap());
        let (lines, stderr) = mpsc::channel();
        thread::spawn(move || {
            for line in reader.lines().map_while(Result::ok) {
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        Gisd {
            process,
            stderr,
            dir,
        }
    }

    /// Every line `gisd` wrote to stderr up to and including its
    /// `socket.access` line.
    fn stderr_through_socket_access(&self) -> Vec<String> {
        let deadline = Instant::now() + WAIT;
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.stderr.recv_timeout(left) {
                Ok(line) => {
                    let done = line.starts_with("socket.access ");
                    seen.push(line);
                    if done {
                        return seen;
                    }
                }
                Err(_) => panic!("gisd wrote no socket.access line within {WAIT:?}: {seen:?}"),
            }
        }
    }

    /// Whether `gisd` answers `hello` within `WAIT`, with `hello` or, when
    /// its `socket.access` does not let the test in, with `refused`.
    fn answers(&self, socket: &Path) -> bool {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Ok(_) | Err(ClientError::Refused(_)) = Client::connect(socket, "test") {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Gisd {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn criterion_6_gisd_reads_socket_access_and_runs_on_the_defaults_past_a_bad_file() {
    let user = Gisd::start("user", "[socket]\naccess = \"user\"\n");
    let stderr = user.stderr_through_socket_access();
    assert_eq!(stderr, ["socket.access user"]);
    assert!(user.answers(&user.dir.socket()), "gisd never answered");

    let mut bad = Gisd::start("bad", "background-opacity = 2\n");
    let stderr = bad.stderr_through_socket_access().join("\n");
    let path = bad.dir.config();
    assert!(
        stderr.contains(&format!("{}:1:", path.display())),
        "stderr names {path:?} and line 1: {stderr}"
    );
    assert!(stderr.ends_with("socket.access panes"), "{stderr}");
    thread::sleep(Duration::from_secs(1));
    assert!(
        bad.process.try_wait().unwrap().is_none(),
        "gisd stopped after a bad config"
    );
    assert!(bad.answers(&bad.dir.socket()), "gisd never answered");
}

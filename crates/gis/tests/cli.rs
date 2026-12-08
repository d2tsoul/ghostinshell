use std::fs;
use std::io::{BufReader, ErrorKind};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use gis_proto::{
    ClientMessage, DaemonMessage, Incoming, Outcome, PROTOCOL_VERSION, read_incoming, write_message,
};
use serde_json::{Map, Value, json};

const DEADLINE: Duration = Duration::from_secs(10);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gis-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), "[socket]\naccess = \"user\"\n").unwrap();
        TempDir(dir)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("gisd.sock")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs `gis` on the folder's socket and kills it if it outlives `DEADLINE`.
fn gis(dir: &TempDir, args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_gis"))
        .args(args)
        .env("GIS_SOCKET", dir.socket())
        .env("GIS_CONFIG", dir.0.join("config.toml"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > DEADLINE {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("gis {args:?} still ran after {DEADLINE:?}");
        }
        thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

/// A daemon on the folder's socket that answers `hello`, answers each
/// `request` and `get-tree` with `answer`, and records every message after
/// `hello` until it is stopped.
struct FakeDaemon {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<Vec<ClientMessage>>,
}

impl FakeDaemon {
    fn start(dir: &TempDir, answer: fn(&ClientMessage) -> Outcome) -> FakeDaemon {
        let listener = UnixListener::bind(dir.socket()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::spawn(move || {
            let started = Instant::now();
            let mut seen = Vec::new();
            while !stopped.load(Ordering::Relaxed) {
                assert!(started.elapsed() < DEADLINE, "the fake daemon ran too long");
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(err) => panic!("{err}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(DEADLINE)).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                while let Some(incoming) = read_incoming::<ClientMessage>(&mut reader).unwrap() {
                    let Incoming::Message(message) = incoming else {
                        panic!("gis sent a frame");
                    };
                    let reply = match &message {
                        ClientMessage::Hello { .. } => DaemonMessage::Hello {
                            protocol: PROTOCOL_VERSION,
                            version: "9.9.9".into(),
                            pid: 42,
                        },
                        ClientMessage::Request { id, .. } | ClientMessage::GetTree { id } => {
                            DaemonMessage::Result {
                                id: *id,
                                outcome: answer(&message),
                            }
                        }
                        other => panic!("gis sent {other:?}"),
                    };
                    if !matches!(message, ClientMessage::Hello { .. }) {
                        seen.push(message);
                    }
                    write_message(&mut &stream, &reply).unwrap();
                }
            }
            seen
        });
        FakeDaemon { stop, thread }
    }

    /// Stops the daemon and returns every message it was sent after `hello`.
    fn stop(self) -> Vec<ClientMessage> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.join().unwrap()
    }
}

fn tree() -> Value {
    json!({
        "window": {
            "id": 1,
            "workspaces": [{
                "id": 2,
                "title": "Workspace 1",
                "directory": null,
                "branch": null,
                "root": {"pane": 3},
                "panes": [{
                    "id": 3,
                    "tabs": [{"id": 4, "title": "zsh", "kind": {"terminal": {"pid": 4242}}}],
                    "active_tab": 4
                }],
                "focused_pane": 3,
                "zoomed_pane": null
            }],
            "selected_workspace": 2
        }
    })
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn tree_prints_the_daemons_tree() {
    let dir = TempDir::new("tree");
    let daemon = FakeDaemon::start(&dir, |_| Outcome::Ok(tree()));

    let output = gis(&dir, &["tree"]);
    let seen = daemon.stop();

    assert!(
        matches!(seen[..], [ClientMessage::GetTree { .. }]),
        "{seen:?}"
    );
    let printed: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(printed, tree());
    assert_eq!(
        printed["window"]["workspaces"][0]["panes"][0]["tabs"][0]["kind"]["terminal"]["pid"],
        4242
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn action_sends_one_request_and_prints_its_result() {
    let dir = TempDir::new("action");
    let daemon = FakeDaemon::start(&dir, |_| Outcome::Ok(json!({"tab": 5})));

    let output = gis(&dir, &["action", "tab.new-terminal"]);
    let seen = daemon.stop();

    match &seen[..] {
        [ClientMessage::Request { action, args, .. }] => {
            assert_eq!(action, "tab.new-terminal");
            assert_eq!(args, &Map::new());
        }
        other => panic!("expected one request, got {other:?}"),
    }
    assert_eq!(
        serde_json::from_str::<Value>(&stdout(&output)).unwrap(),
        json!({"tab": 5})
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn an_error_result_goes_to_stderr_with_exit_1() {
    let dir = TempDir::new("error");
    let daemon = FakeDaemon::start(&dir, |_| Outcome::Error("no tab 99".into()));

    let output = gis(&dir, &["action", "tab.close", "tab=99"]);
    let seen = daemon.stop();

    match &seen[..] {
        [ClientMessage::Request { action, args, .. }] => {
            assert_eq!(action, "tab.close");
            assert_eq!(Value::Object(args.clone()), json!({"tab": 99}));
        }
        other => panic!("expected one request, got {other:?}"),
    }
    assert_eq!(stderr(&output), "no tab 99\n");
    assert!(output.stdout.is_empty());
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn with_no_daemon_tree_and_action_print_what_ping_prints() {
    let dir = TempDir::new("nodaemon");
    let ping = gis(&dir, &["ping"]);
    assert_eq!(
        stderr(&ping),
        format!("no gisd answering on {}\n", dir.socket().display())
    );

    for args in [&["tree"][..], &["action", "workspace.new"]] {
        let output = gis(&dir, args);
        assert_eq!(stderr(&output), stderr(&ping), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
    }
}

#[test]
fn an_unknown_action_or_arg_sends_no_request() {
    for (args, named) in [
        (&["action", "workspace.rename", "colour=red"][..], "colour"),
        (&["action", "foo.bar"], "foo.bar"),
    ] {
        let dir = TempDir::new("unknown");
        let daemon = FakeDaemon::start(&dir, |_| Outcome::Ok(json!({})));

        let output = gis(&dir, args);
        let seen = daemon.stop();

        assert!(seen.is_empty(), "{args:?}: the daemon received {seen:?}");
        assert!(
            stderr(&output).contains(named),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
    }
}

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use gis_proto::{
    Client, ClientMessage, DaemonMessage, Frame, Incoming, PROTOCOL_VERSION, read_incoming,
    write_message,
};
use serde_json::Map;

const WAIT: Duration = Duration::from_secs(10);

/// A folder of the test's own: `bin` holds copies of `gisd` and of this
/// test's executable as `ghostinshell`, `link` points at `bin`, and the
/// config is empty, so `socket.access` is the default `panes`. Removed on drop.
struct Bundle(PathBuf);

impl Bundle {
    fn new(name: &str) -> Bundle {
        let dir = std::env::temp_dir().join(format!("gisd-access-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::create_dir_all(dir.join("home")).unwrap();
        symlink("bin", dir.join("link")).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_gisd"), dir.join("bin/gisd")).unwrap();
        fs::copy(
            std::env::current_exe().unwrap(),
            dir.join("bin/ghostinshell"),
        )
        .unwrap();
        fs::write(dir.join("config.toml"), "").unwrap();
        Bundle(dir)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("run/gisd.sock")
    }
}

/// A tab's shell may still be writing its history into `home` as it ends,
/// after `gisd` is killed, so the removal is tried again until `WAIT`.
impl Drop for Bundle {
    fn drop(&mut self) {
        let deadline = Instant::now() + WAIT;
        while fs::remove_dir_all(&self.0).is_err_and(|err| err.kind() != io::ErrorKind::NotFound)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The copied `gisd`, started as `<dir>/link/../bin/gisd`; killed by its pid
/// on drop, before its folder goes.
struct Gisd {
    process: Child,
    bundle: Bundle,
}

impl Gisd {
    fn start(name: &str) -> Gisd {
        let bundle = Bundle::new(name);
        let home = bundle.0.join("home");
        let process = Command::new(bundle.0.join("link/../bin/gisd"))
            .env("GIS_SOCKET", bundle.socket())
            .env("GIS_CONFIG", bundle.0.join("config.toml"))
            .env("HOME", &home)
            .env("ZDOTDIR", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Gisd { process, bundle }
    }

    /// A connection, once `gisd` listens.
    fn connect(&self) -> UnixStream {
        let deadline = Instant::now() + WAIT;
        loop {
            match UnixStream::connect(self.bundle.socket()) {
                Ok(stream) => return stream,
                Err(err) if Instant::now() > deadline => {
                    panic!("gisd did not listen within {WAIT:?}: {err}")
                }
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// Runs the `ghostinshell` beside `gisd` as the probe, with `env`, and
    /// gives what it wrote.
    fn run_app(&self, env: &[(&str, &OsStr)]) -> String {
        let out = self.bundle.0.join("app.out");
        let mut app = Command::new(self.bundle.0.join("link/ghostinshell"));
        app.args(["probe", "--exact", "--ignored"])
            .env("GIS_ACCESS_PROBE", "app")
            .env("GIS_ACCESS_OUT", &out)
            .env("GIS_SOCKET", self.bundle.socket())
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut app = app.spawn().unwrap();
        let deadline = Instant::now() + WAIT;
        while app.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = app.kill();
                let _ = app.wait();
                panic!("the app's probe did not end within {WAIT:?}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        fs::read_to_string(out).unwrap()
    }
}

impl Drop for Gisd {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Every message `gisd` sends until it closes the connection, failing past `WAIT`.
fn read_to_end(stream: &UnixStream) -> Vec<DaemonMessage> {
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut reader = io::BufReader::new(stream);
    let mut messages = Vec::new();
    while let Some(incoming) = read_incoming(&mut reader).unwrap() {
        match incoming {
            Incoming::Message(message) => messages.push(message),
            Incoming::Frame(frame) => panic!("a frame for tab {}", frame.tab),
        }
    }
    messages
}

fn reason(messages: &[DaemonMessage]) -> &str {
    match messages {
        [DaemonMessage::Refused { reason }] => reason,
        other => panic!("expected one refused, got {other:?}"),
    }
}

#[test]
fn criterion_5_a_stranger_is_refused_and_the_app_beside_gisd_let_in() {
    let gisd = Gisd::start("beside");
    let stranger = gisd.connect();
    let hello = ClientMessage::Hello {
        protocol: PROTOCOL_VERSION,
        client: "stranger".into(),
    };
    write_message(&mut &stranger, &hello).unwrap();
    let answer = read_to_end(&stranger);
    assert!(reason(&answer).contains("panes"), "{answer:?}");

    let silent = gisd.connect();
    assert_eq!(gisd.run_app(&[]), "hello");
    silent.set_nonblocking(true).unwrap();
    let still_open = (&silent).read(&mut [0; 1]);
    assert_eq!(
        still_open.map_err(|err| err.kind()).unwrap_err(),
        io::ErrorKind::WouldBlock,
        "the silent connection was answered before the app's hello"
    );
    silent.set_nonblocking(false).unwrap();
    let started = Instant::now();
    let answer = read_to_end(&silent);
    assert!(reason(&answer).contains("panes"), "{answer:?}");
    assert!(started.elapsed() < WAIT);
}

#[test]
fn criterion_6_a_program_started_in_a_tab_is_let_in() {
    let gisd = Gisd::start("tab");
    drop(gisd.connect());
    let out = gisd.bundle.0.join("tab.out");
    let line = format!(
        "GIS_ACCESS_PROBE=client GIS_ACCESS_OUT='{}' '{}' probe --exact --ignored; exit\r",
        out.display(),
        std::env::current_exe().unwrap().display()
    );
    assert_eq!(gisd.run_app(&[("GIS_ACCESS_LINE", line.as_ref())]), "hello");

    let deadline = Instant::now() + WAIT;
    let outcome = loop {
        match fs::read_to_string(&out) {
            Ok(outcome) if !outcome.is_empty() => break outcome,
            _ if Instant::now() > deadline => {
                panic!("the tab's program wrote nothing within {WAIT:?}")
            }
            _ => thread::sleep(Duration::from_millis(20)),
        }
    };
    assert_eq!(outcome, "hello");
}

/// Does nothing unless `GIS_ACCESS_PROBE` is set, which only the tests
/// above do: run as the app, or as a program a tab's shell starts, it
/// connects and writes `hello`, or the error, to `GIS_ACCESS_OUT`. Given
/// `GIS_ACCESS_LINE`, it also opens a workspace and types the line into its tab.
#[test]
#[ignore = "run by the tests above"]
fn probe() {
    if std::env::var_os("GIS_ACCESS_PROBE").is_none() {
        return;
    }
    let out = std::env::var_os("GIS_ACCESS_OUT").expect("GIS_ACCESS_OUT");
    let outcome = match Client::connect(&gis_proto::socket_path(), "probe") {
        Ok(mut client) => match std::env::var("GIS_ACCESS_LINE") {
            Ok(line) => type_in_a_new_tab(&mut client, line)
                .map_or_else(|err| format!("error: {err}"), |()| "hello".to_owned()),
            Err(_) => "hello".to_owned(),
        },
        Err(err) => format!("error: {err}"),
    };
    fs::write(Path::new(&out), outcome).unwrap();
}

fn type_in_a_new_tab(client: &mut Client, line: String) -> Result<(), String> {
    let made = client
        .request("workspace.new", Map::new())
        .map_err(|err| err.to_string())?;
    let tab = made["tab"].as_u64().ok_or(format!("no tab in {made}"))?;
    client
        .send_frame(&Frame {
            tab,
            bytes: line.into_bytes(),
        })
        .map_err(|err| err.to_string())
}

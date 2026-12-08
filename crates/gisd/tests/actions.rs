use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use gis_core::tree::{TabKind, Tree};
use gis_proto::{Client, ClientMessage, DaemonMessage, Incoming, Outcome};
use serde_json::{Value, json};

/// How long one test may talk to its `gisd` before the watchdog kills it,
/// which ends every read still waiting.
const DEADLINE: Duration = Duration::from_secs(60);

/// A new folder holding a config with `access = "user"` and an empty `home`
/// that is each shell's `HOME` and `ZDOTDIR`; removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gisd-actions-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("home")).unwrap();
        fs::write(dir.join("config.toml"), "[socket]\naccess = \"user\"\n").unwrap();
        TempDir(dir)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("run").join("gisd.sock")
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A started `gisd` process, killed and reaped on drop.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A `gisd` of the test's own. On drop it stops `gisd`, so it reaps no
/// shell and each pid it was seen to run is still its child, kills those
/// shells, then `gisd`, then removes its folder.
struct Gisd {
    process: Process,
    shells: Vec<u32>,
    watchdog: Option<Sender<()>>,
    client: Client,
    next_id: u64,
    _dir: TempDir,
}

impl Gisd {
    fn start(dir: TempDir) -> Gisd {
        let home = dir.home();
        let process = Process(
            Command::new(env!("CARGO_BIN_EXE_gisd"))
                .env("GIS_SOCKET", dir.socket())
                .env("GIS_CONFIG", dir.0.join("config.toml"))
                .env("HOME", &home)
                .env("ZDOTDIR", &home)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = process.0.id();
        let (watchdog, stopped) = mpsc::channel::<()>();
        thread::spawn(move || {
            if stopped.recv_timeout(DEADLINE) == Err(RecvTimeoutError::Timeout) {
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let client = loop {
            match Client::connect(&dir.socket(), "test") {
                Ok(client) => break client,
                Err(err) => assert!(Instant::now() < deadline, "gisd never answered: {err}"),
            }
            thread::sleep(Duration::from_millis(20));
        };
        Gisd {
            process,
            shells: Vec::new(),
            watchdog: Some(watchdog),
            client,
            next_id: 1,
            _dir: dir,
        }
    }

    fn ask(&mut self, message: impl FnOnce(u64) -> ClientMessage) -> Outcome {
        let id = self.next_id;
        self.next_id += 1;
        self.client.send(&message(id)).unwrap();
        loop {
            match self.client.read().unwrap() {
                Some(Incoming::Message(DaemonMessage::Result { id: got, outcome }))
                    if got == id =>
                {
                    return outcome;
                }
                Some(_) => {}
                None => panic!("gisd closed the connection, or the watchdog killed it"),
            }
        }
    }

    /// Runs `action`, noting the shell of any tab it opened.
    fn request(&mut self, action: &str, args: Value) -> Outcome {
        let Value::Object(args) = args else {
            panic!("args are an object")
        };
        let outcome = self.ask(|id| ClientMessage::Request {
            id,
            action: action.to_owned(),
            args,
        });
        if matches!(&outcome, Outcome::Ok(ok) if ok.get("tab").is_some()) {
            self.tree();
        }
        outcome
    }

    /// The tree, noting each shell it names.
    fn tree(&mut self) -> Tree {
        let Outcome::Ok(tree) = self.ask(|id| ClientMessage::GetTree { id }) else {
            panic!("get-tree failed")
        };
        let tree: Tree = serde_json::from_value(tree).unwrap();
        for workspace in &tree.window.workspaces {
            for tab in workspace.panes.iter().flat_map(|pane| &pane.tabs) {
                let TabKind::Terminal { pid: Some(pid) } = tab.kind else {
                    continue;
                };
                if !self.shells.contains(&pid) {
                    self.shells.push(pid);
                }
            }
        }
        tree
    }
}

impl Drop for Gisd {
    fn drop(&mut self) {
        drop(self.watchdog.take());
        unsafe { libc::kill(self.process.0.id() as libc::pid_t, libc::SIGSTOP) };
        for &pid in &self.shells {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

fn running(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[test]
fn workspace_new_opens_one_workspace_whose_shell_runs() {
    let mut gisd = Gisd::start(TempDir::new("new"));

    let Outcome::Ok(ok) = gisd.request("workspace.new", json!({})) else {
        panic!("workspace.new failed")
    };
    let tree = gisd.tree();

    let [workspace] = &tree.window.workspaces[..] else {
        panic!("one workspace: {tree:?}")
    };
    assert_eq!(tree.window.selected_workspace, Some(workspace.id));
    assert_eq!(workspace.title, "Workspace 1");
    let [pane] = &workspace.panes[..] else {
        panic!("one pane: {workspace:?}")
    };
    let [tab] = &pane.tabs[..] else {
        panic!("one tab: {pane:?}")
    };
    assert_eq!(
        ok,
        json!({"workspace": workspace.id.0, "pane": pane.id.0, "tab": tab.id.0})
    );
    let TabKind::Terminal { pid: Some(pid) } = tab.kind else {
        panic!("the tab has a pid: {tab:?}")
    };
    assert!(running(pid), "shell {pid} runs");
}

/// `gisd`'s resident memory, in KB.
fn rss_kb(pid: u32) -> u64 {
    let ps = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&ps.stdout).trim().parse().unwrap()
}

#[test]
fn gisd_reads_a_shells_output_as_it_comes() {
    let dir = TempDir::new("output");
    let (filled, go, done) = (
        dir.home().join("filled"),
        dir.home().join("go"),
        dir.home().join("done"),
    );
    fs::write(
        dir.home().join(".zshrc"),
        "yes 0123456789012345678901234567890123456789012345678 | head -c 1048576\n\
         touch \"$ZDOTDIR/filled\"\n\
         while [ ! -e \"$ZDOTDIR/go\" ]; do sleep 0.01; done\n\
         yes 0123456789012345678901234567890123456789012345678 | head -c 2097152\n\
         touch \"$ZDOTDIR/done\"\n",
    )
    .unwrap();
    let mut gisd = Gisd::start(dir);
    let pid = gisd.process.0.id();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(15);
    let wait_for = |file: &PathBuf, what: &str| {
        while !file.exists() {
            assert!(
                Instant::now() < deadline,
                "{what} after {:?}",
                started.elapsed()
            );
            thread::sleep(Duration::from_millis(10));
        }
    };

    assert!(matches!(
        gisd.request("workspace.new", json!({})),
        Outcome::Ok(_)
    ));
    wait_for(&filled, "the first 1 MB never ended");
    let before = rss_kb(pid);
    fs::write(&go, "").unwrap();
    wait_for(&done, "the next 2 MB never ended");
    let after = rss_kb(pid);
    assert!(
        after < before + 1024,
        "gisd grew from {before} KB to {after} KB over 2 MB of output past a full scrollback"
    );
}

#[test]
fn an_unknown_action_and_an_app_action_are_errors() {
    let mut gisd = Gisd::start(TempDir::new("errors"));

    let Outcome::Error(unknown) = gisd.request("no.such-action", json!({})) else {
        panic!("no.such-action gave ok")
    };
    assert!(unknown.contains("no.such-action"), "{unknown}");
    let Outcome::Error(app) = gisd.request("palette.open", json!({})) else {
        panic!("palette.open gave ok")
    };
    assert!(
        app.contains("palette.open") && app.contains("runs in the app"),
        "{app}"
    );

    assert!(gisd.tree().window.workspaces.is_empty());
}

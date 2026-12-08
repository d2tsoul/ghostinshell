//! Closing a workspace and the trees a subscriber gets for layout actions,
//! against the built `gisd`. Each test starts a `gisd` of its own, with its
//! stderr in a file.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gis_core::tree::{TabKind, Tree, WorkspaceId};
use gis_proto::{
    ClientMessage, DaemonMessage, Incoming, Outcome, PROTOCOL_VERSION, read_incoming, write_message,
};
use serde_json::{Value, json};

/// How long one test may talk to its `gisd` before the watchdog kills it,
/// which ends every read still waiting.
const DEADLINE: Duration = Duration::from_secs(150);

/// Room for a slow runner wherever a criterion names no time.
const WAIT: Duration = Duration::from_secs(10);

/// How long criterion 5's tab may take to print past 100000: under 0.86 s
/// for the whole test on GitHub's runner, 0.19 s on a Mac alone and 2.5 s
/// beside one busy loop per core.
const PRINTED_WITHIN: Duration = Duration::from_secs(15);

/// What criteria 3 and 5 allow for shells to be gone after a close.
const GONE_WITHIN: Duration = Duration::from_secs(2);

/// A new folder holding a config with `access = "user"` and an empty `home`
/// that is each shell's `HOME` and `ZDOTDIR`; removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gisd-layout-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("home")).unwrap();
        fs::write(dir.join("config.toml"), "[socket]\naccess = \"user\"\n").unwrap();
        TempDir(dir)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("run").join("gisd.sock")
    }

    fn stderr(&self) -> PathBuf {
        self.0.join("stderr")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A `gisd` of the test's own and every shell a tree has shown. On drop it
/// stops `gisd`, so no shell is reaped and each pid stays its own, kills the
/// shells, then `gisd`, then removes its folder.
struct Gisd {
    process: Child,
    shells: BTreeSet<u32>,
    watchdog: Option<Sender<()>>,
    dir: TempDir,
}

impl Gisd {
    /// Starts `gisd`; each shell runs `zshrc` as it starts.
    fn start(name: &str, zshrc: &str) -> Gisd {
        let dir = TempDir::new(name);
        let home = dir.0.join("home");
        fs::write(home.join(".zshrc"), zshrc).unwrap();
        let process = Command::new(env!("CARGO_BIN_EXE_gisd"))
            .env("GIS_SOCKET", dir.socket())
            .env("GIS_CONFIG", dir.0.join("config.toml"))
            .env("HOME", &home)
            .env("ZDOTDIR", &home)
            .stdin(Stdio::null())
            .stderr(fs::File::create(dir.stderr()).unwrap())
            .spawn()
            .unwrap();
        let pid = process.id();
        let (watchdog, stopped) = mpsc::channel::<()>();
        thread::spawn(move || {
            if stopped.recv_timeout(DEADLINE) == Err(RecvTimeoutError::Timeout) {
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
        });
        let gisd = Gisd {
            process,
            shells: BTreeSet::new(),
            watchdog: Some(watchdog),
            dir,
        };
        let deadline = Instant::now() + WAIT;
        while UnixStream::connect(gisd.dir.socket()).is_err() {
            assert!(Instant::now() < deadline, "gisd never answered");
            thread::sleep(Duration::from_millis(20));
        }
        gisd
    }

    fn connect(&self) -> Conn {
        Conn::connect(&self.dir.socket(), true)
    }

    /// A client that reads nothing until `resume`.
    fn connect_paused(&self) -> Conn {
        Conn::connect(&self.dir.socket(), false)
    }

    /// Runs an action that must succeed, then notes every shell in the tree.
    fn ok(&mut self, conn: &mut Conn, action: &str, args: Value) -> Value {
        let ok = conn.ok(action, args);
        self.shells.extend(pids(&conn.get_tree()));
        ok
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.dir.stderr()).unwrap()
    }

    /// A file in the shells' `ZDOTDIR`.
    fn file(&self, name: &str) -> PathBuf {
        self.dir.0.join("home").join(name)
    }

    /// Waits until a shell has created each file.
    fn wait_for_files(&self, names: &[String]) {
        let deadline = Instant::now() + WAIT;
        while !names.iter().all(|name| self.file(name).exists()) {
            assert!(Instant::now() < deadline, "{names:?} not made in {WAIT:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Gisd {
    fn drop(&mut self) {
        drop(self.watchdog.take());
        unsafe { libc::kill(self.process.id() as libc::pid_t, libc::SIGSTOP) };
        for &pid in &self.shells {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// The shell of each tab of the tree, by tab.
fn shells(tree: &Tree) -> HashMap<u64, u32> {
    tree.window
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.panes)
        .flat_map(|pane| &pane.tabs)
        .filter_map(|tab| match tab.kind {
            TabKind::Terminal { pid } => pid.map(|pid| (tab.id.0, pid)),
        })
        .collect()
}

fn pids(tree: &Tree) -> Vec<u32> {
    shells(tree).into_values().collect()
}

fn running(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// Waits until none of `pids` runs, failing after `within` of `since`.
fn all_gone(pids: &[u32], since: Instant, within: Duration, what: &str) {
    while pids.iter().any(|&pid| running(pid)) {
        assert!(
            since.elapsed() < within,
            "{what}: shells {:?} still run after {within:?}",
            pids.iter().filter(|&&pid| running(pid)).collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// `gisd`'s threads and descriptors.
fn counts(pid: u32) -> (i32, usize) {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    assert_eq!(written, size, "gisd runs");
    let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(4096);
    let fd_size = std::mem::size_of::<libc::proc_fdinfo>();
    let listed = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            (fds.capacity() * fd_size) as libc::c_int,
        )
    };
    assert!(listed > 0, "proc_pidinfo");
    (info.pti_threadnum, listed as usize / fd_size)
}

type Read = io::Result<Incoming<DaemonMessage>>;

/// A connection past `hello`. A thread of its own reads every message and
/// frame into a channel, and a read that does not parse as its last item,
/// so each wait has a deadline.
struct Conn {
    stream: UnixStream,
    incoming: Receiver<Read>,
    gate: Option<Sender<()>>,
    reader: Option<JoinHandle<()>>,
    next_id: u64,
}

impl Conn {
    fn connect(socket: &Path, reading: bool) -> Conn {
        let stream = UnixStream::connect(socket).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let hello = ClientMessage::Hello {
            protocol: PROTOCOL_VERSION,
            client: "test".into(),
        };
        write_message(&mut &stream, &hello).unwrap();
        let answer = read_incoming::<DaemonMessage>(&mut reader).unwrap();
        assert!(
            matches!(answer, Some(Incoming::Message(DaemonMessage::Hello { .. }))),
            "{answer:?}"
        );
        let (sender, incoming) = mpsc::channel();
        let (gate, opened) = mpsc::channel();
        let reader = thread::spawn(move || {
            if opened.recv().is_err() {
                return;
            }
            loop {
                match read_incoming(&mut reader) {
                    Ok(Some(next)) => {
                        if sender.send(Ok(next)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(err) => {
                        let _ = sender.send(Err(err));
                        return;
                    }
                }
            }
        });
        let mut conn = Conn {
            stream,
            incoming,
            gate: Some(gate),
            reader: Some(reader),
            next_id: 1,
        };
        if reading {
            conn.resume();
        }
        conn
    }

    fn resume(&mut self) {
        if let Some(gate) = self.gate.take() {
            gate.send(()).unwrap();
        }
    }

    fn send(&self, message: ClientMessage) {
        write_message(&mut &self.stream, &message).unwrap();
    }

    fn attach(&self, tab: u64) {
        self.send(ClientMessage::Attach {
            tab,
            cols: 80,
            rows: 24,
        });
    }

    /// The next message or frame; fails the test if none comes in time or
    /// what came does not parse.
    fn next(&self, within: Duration, what: &str) -> Incoming<DaemonMessage> {
        match self.incoming.recv_timeout(within) {
            Ok(Ok(next)) => next,
            Ok(Err(err)) => panic!("{what}: what gisd sent does not parse: {err}"),
            Err(err) => panic!("{what}: {err} within {within:?}"),
        }
    }

    fn ask(&mut self, message: impl FnOnce(u64) -> ClientMessage) -> Outcome {
        let id = self.next_id;
        self.next_id += 1;
        self.send(message(id));
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Incoming::Message(DaemonMessage::Result { id: got, outcome }) =
                self.next(left, "a result")
                && got == id
            {
                return outcome;
            }
        }
    }

    fn request(&mut self, action: &str, args: Value) -> Outcome {
        let Value::Object(args) = args else {
            panic!("args are an object")
        };
        self.ask(|id| ClientMessage::Request {
            id,
            action: action.into(),
            args,
        })
    }

    fn ok(&mut self, action: &str, args: Value) -> Value {
        match self.request(action, args.clone()) {
            Outcome::Ok(ok) => ok,
            Outcome::Error(err) => panic!("{action} {args}: {err}"),
        }
    }

    fn get_tree(&mut self) -> Tree {
        match self.ask(|id| ClientMessage::GetTree { id }) {
            Outcome::Ok(tree) => serde_json::from_value(tree).unwrap(),
            Outcome::Error(err) => panic!("get-tree: {err}"),
        }
    }

    /// The next `tree`, skipping whatever else comes first.
    fn next_tree(&self, within: Duration, what: &str) -> Tree {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Incoming::Message(DaemonMessage::Tree { tree }) = self.next(left, what) {
                return tree;
            }
        }
    }

    /// Fails if a `tree` comes within `within`.
    fn no_tree(&self, within: Duration, after: &str) {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.incoming.recv_timeout(left) {
                Ok(Ok(Incoming::Message(DaemonMessage::Tree { tree }))) => {
                    panic!("a tree came {after}: {tree:?}")
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => panic!("what gisd sent does not parse: {err}"),
                Err(_) => return,
            }
        }
    }

    /// Feeds everything that comes for `tab` to a copy of its screen, kept as
    /// the app keeps it, until the copy shows a number of at least `least`.
    /// A `screen`, sent in place of the output a lagging client missed,
    /// starts the copy anew.
    fn wait_for_number(&self, tab: u64, least: u64) {
        let deadline = Instant::now() + PRINTED_WITHIN;
        let mut mirror = gis_term::Terminal::new(80, 24, 0).unwrap();
        let shows = |mirror: &gis_term::Terminal| {
            String::from_utf8_lossy(&mirror.screen_bytes().unwrap())
                .split(|c: char| !c.is_ascii_digit())
                .any(|number| number.parse::<u64>().is_ok_and(|n| n >= least))
        };
        while !shows(&mirror) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.next(left, &format!("a number of at least {least}")) {
                Incoming::Message(DaemonMessage::Screen { tab: of }) if of == tab => {
                    mirror = gis_term::Terminal::new(80, 24, 0).unwrap();
                }
                Incoming::Frame(frame) if frame.tab == tab => mirror.write(&frame.bytes),
                _ => {}
            }
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        drop(self.gate.take());
        let _ = self.stream.shutdown(Shutdown::Both);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Writes a line into the FIFO at `path` once a shell reads it.
fn send_line(path: &Path) {
    let deadline = Instant::now() + WAIT;
    loop {
        match fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        {
            Ok(mut fifo) => return fifo.write_all(b"\n").unwrap(),
            Err(err) if err.raw_os_error() == Some(libc::ENXIO) => {
                assert!(
                    Instant::now() < deadline,
                    "no shell read {path:?} in {WAIT:?}"
                );
                thread::sleep(Duration::from_millis(1));
            }
            Err(err) => panic!("{path:?}: {err}"),
        }
    }
}

/// Opens a workspace split in two and gives its id, its tabs and their
/// shells, once each shell has made its file `ready-<tab>`.
fn two_ready_shells(gisd: &mut Gisd, control: &mut Conn) -> (u64, Vec<u64>, Vec<u32>) {
    let workspace = gisd.ok(control, "workspace.new", json!({}))["workspace"]
        .as_u64()
        .unwrap();
    gisd.ok(control, "pane.split-right", json!({}));
    let tree = control.get_tree();
    let all = shells(&tree);
    let tabs: Vec<u64> = tree
        .workspace(WorkspaceId(workspace))
        .unwrap()
        .panes
        .iter()
        .flat_map(|pane| &pane.tabs)
        .map(|tab| tab.id.0)
        .collect();
    assert_eq!(tabs.len(), 2, "{tree:?}");
    gisd.wait_for_files(
        &tabs
            .iter()
            .map(|tab| format!("ready-{tab}"))
            .collect::<Vec<_>>(),
    );
    let pids = tabs.iter().map(|tab| all[tab]).collect();
    (workspace, tabs, pids)
}

#[test]
fn criterion_3_shells_that_exit_as_their_workspace_closes_leave_nothing() {
    let mut gisd = Gisd::start(
        "exiting",
        "mkfifo \"$ZDOTDIR/exit-$GIS_TAB_ID\"\n\
         touch \"$ZDOTDIR/ready-$GIS_TAB_ID\"\n\
         read -r < \"$ZDOTDIR/exit-$GIS_TAB_ID\"\n\
         exit\n",
    );
    let mut control = gisd.connect();
    thread::sleep(Duration::from_millis(300));
    let before = counts(gisd.process.id());
    for round in 0..20 {
        let (workspace, tabs, pids) = two_ready_shells(&mut gisd, &mut control);
        for tab in tabs {
            send_line(&gisd.file(&format!("exit-{tab}")));
        }
        let closed = Instant::now();
        match control.request("workspace.close", json!({"workspace": workspace})) {
            Outcome::Ok(ok) => assert_eq!(ok, json!({}), "round {round}"),
            Outcome::Error(err) => {
                assert_eq!(err, format!("no workspace {workspace}"), "round {round}")
            }
        }
        all_gone(&pids, closed, GONE_WITHIN, &format!("round {round}"));
        loop {
            let tree = control.get_tree();
            if tree.window.workspaces.is_empty() {
                break;
            }
            assert!(
                closed.elapsed() < GONE_WITHIN,
                "round {round}: a workspace is left after {GONE_WITHIN:?}: {tree:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    let stderr = gisd.stderr();
    assert!(!stderr.contains("panicked"), "gisd's stderr: {stderr}");
    let deadline = Instant::now() + WAIT;
    loop {
        let now = counts(gisd.process.id());
        if now.0 <= before.0 && now.1 <= before.1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "gisd keeps threads and descriptors {now:?} after 20 closed workspaces, {before:?} before"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn criterion_3_a_closing_workspace_holds_no_lock_while_its_shells_end() {
    let mut gisd = Gisd::start(
        "hangup",
        "trap '' HUP\ntouch \"$ZDOTDIR/ready-$GIS_TAB_ID\"\n",
    );
    let mut control = gisd.connect();
    let (workspace, _, pids) = two_ready_shells(&mut gisd, &mut control);

    let mut closer = gisd.connect();
    let closing = thread::spawn(move || {
        let asked = Instant::now();
        let outcome = closer.request("workspace.close", json!({"workspace": workspace}));
        (outcome, asked.elapsed())
    });
    thread::sleep(Duration::from_millis(200));
    let asked = Instant::now();
    let tree = control.get_tree();
    let took = asked.elapsed();
    let (outcome, close_took) = closing.join().unwrap();

    assert!(
        took < Duration::from_millis(200),
        "get-tree answered in {took:?} during a close of {close_took:?}"
    );
    assert!(tree.window.workspaces.is_empty(), "{tree:?}");
    assert!(
        matches!(&outcome, Outcome::Ok(ok) if *ok == json!({})),
        "{outcome:?}"
    );
    assert!(
        close_took > Duration::from_millis(400),
        "the close took {close_took:?}: the shells did not wait out their grace period"
    );
    all_gone(&pids, Instant::now(), GONE_WITHIN, "after the close");
}

#[test]
fn criterion_5_closing_a_workspace_ends_its_shells_past_a_client_that_reads_nothing() {
    let mut gisd = Gisd::start(
        "stuck",
        "while [ ! -e \"$ZDOTDIR/print\" ]; do sleep 0.01; done\nseq 1 200000\n",
    );
    let mut control = gisd.connect();
    let w1 = gisd.ok(&mut control, "workspace.new", json!({}));
    let (w1, printing) = (
        w1["workspace"].as_u64().unwrap(),
        w1["tab"].as_u64().unwrap(),
    );
    gisd.ok(&mut control, "pane.split-right", json!({}));
    let w2 = gisd.ok(&mut control, "workspace.new", json!({}))["workspace"]
        .as_u64()
        .unwrap();
    let tree = control.get_tree();
    let w1_pids: Vec<u32> = tree
        .workspace(WorkspaceId(w1))
        .unwrap()
        .panes
        .iter()
        .flat_map(|pane| &pane.tabs)
        .map(|tab| shells(&tree)[&tab.id.0])
        .collect();
    assert_eq!(w1_pids.len(), 2);

    let mut stuck = gisd.connect_paused();
    stuck.attach(printing);
    control.attach(printing);
    fs::write(gisd.file("print"), "").unwrap();
    control.wait_for_number(printing, 100000);

    let mut closer = gisd.connect();
    let closed = Instant::now();
    assert_eq!(
        closer.ok("workspace.close", json!({"workspace": w1})),
        json!({})
    );
    let tree = closer.get_tree();
    let left: Vec<u64> = tree.window.workspaces.iter().map(|w| w.id.0).collect();
    assert_eq!(left, [w2]);
    assert_eq!(tree.window.selected_workspace, Some(WorkspaceId(w2)));
    all_gone(&w1_pids, closed, GONE_WITHIN, "W1's shells");

    stuck.resume();
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Incoming::Message(DaemonMessage::Exited { tab, status }) =
            stuck.next(left, "the stuck client's exited")
        {
            assert_eq!(tab, printing);
            assert!(status.is_some(), "exited with no status");
            break;
        }
    }
}

#[test]
fn criterion_7_a_subscriber_gets_a_tree_per_change_and_none_for_an_error() {
    let mut gisd = Gisd::start("trees", "");
    let mut control = gisd.connect();
    gisd.ok(&mut control, "workspace.new", json!({}));
    let subscriber = gisd.connect();
    subscriber.send(ClientMessage::Subscribe);
    subscriber.next_tree(WAIT, "the tree at once");

    gisd.ok(&mut control, "pane.split-right", json!({}));
    let split = subscriber.next_tree(WAIT, "the tree of pane.split-right");
    assert_eq!(split.window.workspaces[0].panes.len(), 2, "{split:?}");
    control.ok("workspace.rename", json!({"title": "api"}));
    let renamed = subscriber.next_tree(WAIT, "the tree of workspace.rename");
    assert_eq!(renamed.window.workspaces[0].title, "api");
    let Outcome::Error(err) = control.request("pane.focus", json!({"pane": 999})) else {
        panic!("pane.focus 999 gave ok")
    };
    assert_eq!(err, "no pane 999");

    control.ok("workspace.close", json!({}));
    let closed = subscriber.next_tree(WAIT, "the tree of workspace.close");
    assert!(
        closed.window.workspaces.is_empty(),
        "the tree after the error is not workspace.close's: {closed:?}"
    );
    subscriber.no_tree(Duration::from_secs(2), "after workspace.close's");
}

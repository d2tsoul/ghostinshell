//! `subscribe` and the `tree` message, and a shell that exits closing its
//! tab, against the built `gisd`. Each test starts a `gisd` of its own.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gis_core::tree::{TabId, TabKind, Tree};
use gis_proto::{
    ClientMessage, DaemonMessage, Frame, Incoming, Outcome, PROTOCOL_VERSION, read_incoming,
    write_message,
};
use serde_json::{Value, json};

/// How long one test may talk to its `gisd` before the watchdog kills it,
/// which ends every read still waiting.
const DEADLINE: Duration = Duration::from_secs(150);

/// Room for a slow runner wherever a criterion names no time.
const WAIT: Duration = Duration::from_secs(10);

/// A new folder holding a config with `access = "user"` and an empty `home`
/// that is each shell's `HOME` and `ZDOTDIR`; removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir =
            std::env::temp_dir().join(format!("gisd-subscribe-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("home")).unwrap();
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
    fn start(name: &str) -> Gisd {
        let dir = TempDir::new(name);
        let home = dir.0.join("home");
        let process = Command::new(env!("CARGO_BIN_EXE_gisd"))
            .env("GIS_SOCKET", dir.socket())
            .env("GIS_CONFIG", dir.0.join("config.toml"))
            .env("HOME", &home)
            .env("ZDOTDIR", &home)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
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
        self.record(&conn.get_tree());
        ok
    }

    /// Opens a tab with `action` and gives its id.
    fn tab(&mut self, conn: &mut Conn, action: &str) -> u64 {
        self.ok(conn, action, json!({}))["tab"].as_u64().unwrap()
    }

    fn record(&mut self, tree: &Tree) {
        self.shells.extend(pids(tree));
    }

    fn pid(&self) -> u32 {
        self.process.id()
    }

    fn counts(&self) -> (i32, usize) {
        (threads(self.pid()), descriptors(self.pid()))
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

fn pids(tree: &Tree) -> Vec<u32> {
    tree.window
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.panes)
        .flat_map(|pane| &pane.tabs)
        .filter_map(|tab| match tab.kind {
            TabKind::Terminal { pid } => pid,
        })
        .collect()
}

/// Every tab of the tree, workspace by workspace, pane by pane.
fn tabs(tree: &Tree) -> Vec<u64> {
    tree.window
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.panes)
        .flat_map(|pane| &pane.tabs)
        .map(|tab| tab.id.0)
        .collect()
}

/// The kernel's figures for process `pid`.
fn task_info(pid: u32) -> libc::proc_taskinfo {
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
    info
}

fn threads(pid: u32) -> i32 {
    task_info(pid).pti_threadnum
}

fn descriptors(pid: u32) -> usize {
    let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(4096);
    let size = std::mem::size_of::<libc::proc_fdinfo>();
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            (fds.capacity() * size) as libc::c_int,
        )
    };
    assert!(written > 0, "proc_pidinfo");
    written as usize / size
}

/// Waits up to `within` for `gisd`'s threads and descriptors to be back at
/// `before` or under.
fn counts_return_to(gisd: &Gisd, before: (i32, usize), within: Duration, what: &str) {
    let deadline = Instant::now() + within;
    loop {
        let now = gisd.counts();
        if now.0 <= before.0 && now.1 <= before.1 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "threads and descriptors {now:?}, {before:?} before {what}, after {within:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Lets `gisd`'s threads settle, then reads its threads and descriptors.
fn settled_counts(gisd: &Gisd) -> (i32, usize) {
    thread::sleep(Duration::from_millis(300));
    gisd.counts()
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

    fn subscribe(&self) {
        self.send(ClientMessage::Subscribe);
    }

    fn attach(&self, tab: u64) {
        self.send(ClientMessage::Attach {
            tab,
            cols: 80,
            rows: 24,
        });
    }

    fn type_in(&self, tab: u64, text: &str) {
        let frame = Frame {
            tab,
            bytes: text.as_bytes().to_vec(),
        };
        frame.write_to(&mut &self.stream).unwrap();
        (&self.stream).flush().unwrap();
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

    /// Every `tree` that comes until none has come for `quiet`.
    fn trees_until_quiet(&self, quiet: Duration) -> Vec<Tree> {
        let deadline = Instant::now() + WAIT;
        let mut trees = Vec::new();
        loop {
            match self.incoming.recv_timeout(quiet) {
                Ok(Ok(Incoming::Message(DaemonMessage::Tree { tree }))) => trees.push(tree),
                Ok(Ok(_)) => {}
                Ok(Err(err)) => panic!("what gisd sent does not parse: {err}"),
                Err(RecvTimeoutError::Timeout) => return trees,
                Err(err) => panic!("the connection ended: {err}"),
            }
            assert!(Instant::now() < deadline, "trees kept coming for {WAIT:?}");
        }
    }

    /// Fails if a `tree` comes within `within`.
    fn no_tree(&self, within: Duration, after: &str) {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.incoming.recv_timeout(left) {
                Ok(Ok(Incoming::Message(DaemonMessage::Tree { tree }))) => {
                    panic!("a tree came {after}: {:?}", tabs(&tree))
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => panic!("what gisd sent does not parse: {err}"),
                Err(_) => return,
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

#[test]
fn a_subscriber_gets_the_tree_at_once_and_after_each_change() {
    let mut gisd = Gisd::start("each");
    let a = gisd.connect();
    let mut b = gisd.connect();
    a.subscribe();
    let first = a.next_tree(WAIT, "the tree at once");
    assert!(first.window.workspaces.is_empty(), "{first:?}");

    let tab = gisd.tab(&mut b, "workspace.new");
    assert_eq!(tabs(&a.next_tree(WAIT, "workspace.new")), [tab]);
    let new = gisd.tab(&mut b, "tab.new-terminal");
    assert_eq!(tabs(&a.next_tree(WAIT, "tab.new-terminal")), [tab, new]);
    let unknown = b.request("tab.close", json!({"tab": 999}));
    assert!(matches!(unknown, Outcome::Error(_)), "{unknown:?}");
    b.ok("tab.close", json!({"tab": new}));
    let last = a.next_tree(WAIT, "tab.close");
    assert_eq!(tabs(&last), [tab], "the fourth tree has one tab");
    assert_eq!(last, b.get_tree());
    a.no_tree(Duration::from_secs(1), "after the fourth");
}

#[test]
fn a_subscriber_that_reads_nothing_stalls_no_action() {
    let mut gisd = Gisd::start("stalled");
    let mut b = gisd.connect();
    gisd.tab(&mut b, "workspace.new");
    let before = settled_counts(&gisd);

    let mut a = gisd.connect_paused();
    a.subscribe();
    let timed = |b: &mut Conn, action: &str, args: Value| {
        let asked = Instant::now();
        let ok = b.ok(action, args);
        let took = asked.elapsed();
        assert!(
            took < Duration::from_secs(2),
            "{action} answered in {took:?}"
        );
        ok
    };
    let mut opened = Vec::new();
    for _ in 0..20 {
        opened.push(
            timed(&mut b, "tab.new-terminal", json!({}))["tab"]
                .as_u64()
                .unwrap(),
        );
        gisd.record(&b.get_tree());
    }
    for tab in opened {
        timed(&mut b, "tab.close", json!({"tab": tab}));
    }

    a.resume();
    let trees = a.trees_until_quiet(Duration::from_secs(1));
    assert!(trees.len() < 41, "A got {} trees of 41", trees.len());
    assert_eq!(
        trees.last(),
        Some(&b.get_tree()),
        "the last tree is the current one"
    );

    drop(a);
    counts_return_to(&gisd, before, Duration::from_secs(3), "A connected");
}

#[test]
fn a_repeated_subscribe_keeps_one_subscription_and_leaves_nothing_behind() {
    let mut gisd = Gisd::start("repeat");
    let mut b = gisd.connect();
    gisd.tab(&mut b, "workspace.new");
    let c = gisd.connect();
    c.subscribe();
    c.next_tree(WAIT, "C's tree at once");
    let before = settled_counts(&gisd);

    let mut a = gisd.connect_paused();
    let connected = settled_counts(&gisd);
    for _ in 0..300 {
        a.subscribe();
    }
    thread::sleep(Duration::from_secs(1));
    let threads = gisd.counts().0;
    assert!(
        threads <= connected.0 + 1,
        "{threads} threads after 300 subscribes, {} before",
        connected.0
    );

    let tab = gisd.tab(&mut b, "tab.new-terminal");
    b.ok("tab.close", json!({"tab": tab}));
    a.resume();
    let trees = a.trees_until_quiet(Duration::from_secs(1));
    assert_eq!(
        trees.last(),
        Some(&b.get_tree()),
        "A's last tree of {} is the current one",
        trees.len()
    );

    drop(a);
    counts_return_to(&gisd, before, Duration::from_secs(3), "A connected");
    gisd.ok(&mut b, "workspace.new", json!({}));
    let deadline = Instant::now() + WAIT;
    let tree = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let tree = c.next_tree(left, "C's tree of workspace.new");
        if tree.window.workspaces.len() == 2 {
            break tree;
        }
    };
    assert_eq!(tree, b.get_tree());
}

#[test]
fn trees_never_break_a_screen_or_a_frame() {
    let mut gisd = Gisd::start("shared");
    let mut control = gisd.connect();
    let tab = gisd.tab(&mut control, "workspace.new");
    let reader = gisd.connect();
    reader.attach(tab);
    reader.subscribe();
    control.type_in(
        tab,
        "echo go-$((1+1)); yes 0123456789012345678901234567890123456789012345678 \
         | head -c 31457280; echo mark-$((6*7))-er\r",
    );

    let socket = gisd.dir.socket();
    let mut changes = Conn::connect(&socket, true);
    let mut seen_go = false;
    let mut seen_mark = false;
    let mut screens = 0;
    let mut tail = Vec::new();
    let mut mirror = gis_term::Terminal::new(80, 24, 0).unwrap();
    let shows_mark = |mirror: &gis_term::Terminal| {
        String::from_utf8_lossy(&mirror.screen_bytes().unwrap()).contains("mark-42-er")
    };
    let mut latest = None;
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut read_one = |latest: &mut Option<Tree>| {
        let left = deadline.saturating_duration_since(Instant::now());
        match reader.next(left, "the 30 MB and the trees") {
            Incoming::Message(DaemonMessage::Screen { tab: of }) => {
                screens += 1;
                match reader.next(left, "the screen's frame") {
                    Incoming::Frame(frame) if frame.tab == of => {
                        mirror = gis_term::Terminal::new(80, 24, 0).unwrap();
                        mirror.write(&frame.bytes);
                        seen_mark |= shows_mark(&mirror);
                    }
                    other => panic!("screen {of} is followed by {other:?}, not its frame"),
                }
            }
            Incoming::Message(DaemonMessage::Tree { tree }) => *latest = Some(tree),
            Incoming::Frame(frame) if frame.tab == tab => {
                mirror.write(&frame.bytes);
                // `yes` prints only digits and line ends, so only a frame
                // with another byte can finish the mark on the mirror.
                if frame
                    .bytes
                    .iter()
                    .any(|byte| !b"0123456789\r\n".contains(byte))
                {
                    seen_mark |= shows_mark(&mirror);
                }
                tail.drain(..tail.len().saturating_sub(16));
                tail.extend(frame.bytes);
                seen_go |= String::from_utf8_lossy(&tail).contains("go-2");
            }
            _ => {}
        }
        // A `screen` in place of missed output may have scrolled `go-2` away.
        seen_go |= seen_mark;
        (seen_go, seen_mark)
    };
    while !read_one(&mut latest).0 {}

    let opener = thread::spawn(move || {
        let mut pids = Vec::new();
        for _ in 0..15 {
            let new = changes.ok("tab.new-terminal", json!({}))["tab"]
                .as_u64()
                .unwrap();
            pids.extend(pids_of(&changes.get_tree(), new));
            changes.ok("tab.close", json!({"tab": new}));
        }
        (pids, changes.get_tree())
    });
    while !read_one(&mut latest).1 {}
    let (pids, last) = opener.join().unwrap();
    gisd.shells.extend(pids);
    while latest.as_ref() != Some(&last) {
        read_one(&mut latest);
    }
    assert!(screens > 0, "no screen came");
}

fn pids_of(tree: &Tree, tab: u64) -> Option<u32> {
    tree.window
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.panes)
        .flat_map(|pane| &pane.tabs)
        .find(|each| each.id == TabId(tab))
        .and_then(|each| match each.kind {
            TabKind::Terminal { pid } => pid,
        })
}

/// Every `exited` the client gets until none has come for `quiet`, and the
/// bytes of the frames it got before then.
fn exits_until_quiet(conn: &Conn, quiet: Duration) -> (Vec<(u64, Option<i32>)>, usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut exits = Vec::new();
    let mut frame_bytes = 0;
    loop {
        match conn.incoming.recv_timeout(quiet) {
            Ok(Ok(Incoming::Message(DaemonMessage::Exited { tab, status }))) => {
                exits.push((tab, status));
            }
            Ok(Ok(Incoming::Frame(frame))) => frame_bytes += frame.bytes.len(),
            Ok(Ok(_)) => {}
            Ok(Err(err)) => panic!("what gisd sent does not parse: {err}"),
            Err(RecvTimeoutError::Timeout) if !exits.is_empty() => return (exits, frame_bytes),
            Err(err) => panic!("no exited: {err}"),
        }
        assert!(Instant::now() < deadline, "messages kept coming for 60 s");
    }
}

#[test]
fn a_shell_that_exits_closes_its_tab() {
    let mut gisd = Gisd::start("exit3");
    let mut control = gisd.connect();
    let first = gisd.tab(&mut control, "workspace.new");
    let second = gisd.tab(&mut control, "tab.new-terminal");
    let attached = gisd.connect();
    attached.attach(second);
    let mut lagging = gisd.connect_paused();
    lagging.attach(second);
    let subscriber = gisd.connect();
    subscriber.subscribe();
    subscriber.next_tree(WAIT, "the tree at once");

    control.type_in(
        second,
        "yes 0123456789012345678901234567890123456789012345678 | head -c 1000000; exit 3\r",
    );
    let typed = Instant::now();
    let deadline = typed + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Incoming::Message(DaemonMessage::Exited { tab, status }) =
            attached.next(left, "exited")
        {
            assert_eq!((tab, status), (second, Some(3)));
            break;
        }
    }
    let tree = subscriber.next_tree(WAIT, "the tree without the tab");
    assert_eq!(tabs(&tree), [first]);
    let pane = &tree.window.workspaces[0].panes[0];
    assert_eq!(pane.active_tab, TabId(first), "the first tab is active");
    assert_eq!(tree, control.get_tree());

    thread::sleep(Duration::from_secs(3).saturating_sub(typed.elapsed()));
    lagging.resume();
    let (exits, frame_bytes) = exits_until_quiet(&lagging, Duration::from_secs(2));
    assert!(
        frame_bytes < 1_000_000,
        "the lagging client got {frame_bytes} frame bytes, as many as a client that keeps up"
    );
    assert_eq!(exits, [(second, Some(3))], "the lagging client's exits");
}

#[test]
fn the_last_shell_that_exits_closes_its_workspace_and_leaves_nothing_behind() {
    let mut gisd = Gisd::start("last");
    let mut control = gisd.connect();
    let before = settled_counts(&gisd);
    let tab = gisd.tab(&mut control, "workspace.new");
    control.attach(tab);
    control.type_in(tab, "echo ready-$((1+1))\r");
    let deadline = Instant::now() + WAIT;
    let mut tail = Vec::new();
    while !String::from_utf8_lossy(&tail).contains("ready-2") {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Incoming::Frame(frame) = control.next(left, "ready-2") {
            tail.extend(frame.bytes);
        }
    }

    control.type_in(tab, "exit\r");
    let exited = Instant::now();
    let within = Duration::from_secs(2);
    loop {
        let tree = control.get_tree();
        if tree.window.workspaces.is_empty() {
            break;
        }
        assert!(
            exited.elapsed() < within,
            "the workspace is still there {within:?} after exit: {tree:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    counts_return_to(
        &gisd,
        before,
        within.saturating_sub(exited.elapsed()),
        "workspace.new",
    );
    let again = control.request("workspace.new", json!({}));
    gisd.record(&control.get_tree());
    assert!(matches!(again, Outcome::Ok(_)), "{again:?}");
}

#[test]
fn a_closed_tab_sends_one_tree() {
    let mut gisd = Gisd::start("once");
    let mut control = gisd.connect();
    let first = gisd.tab(&mut control, "workspace.new");
    let second = gisd.tab(&mut control, "tab.new-terminal");
    let subscriber = gisd.connect();
    subscriber.subscribe();
    subscriber.next_tree(WAIT, "the tree at once");

    control.ok("tab.close", json!({"tab": first}));
    let closed = subscriber.next_tree(WAIT, "the tree of tab.close");
    assert_eq!(tabs(&closed), [second]);
    thread::sleep(Duration::from_secs(2));
    let third = gisd.tab(&mut control, "tab.new-terminal");
    let next = subscriber.next_tree(WAIT, "the tree of tab.new-terminal");
    assert_eq!(tabs(&next), [second, third]);
    assert_eq!(next, control.get_tree());
}

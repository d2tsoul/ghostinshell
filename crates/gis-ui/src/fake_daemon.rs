//! A stand-in for `gisd` in view tests: one connection on a socket in a
//! temporary folder of its own. It answers `hello`, `get-tree` and
//! `subscribe` with its tree and every `request` with its `ok`, and `rows`
//! from the terminal a test gives it, records all it reads, and sends what a
//! test gives it. Dropping it ends its thread and
//! removes the folder.

use std::io::{self, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gis_proto::{
    Client, ClientMessage, DaemonMessage, Frame, Incoming, Outcome, PROTOCOL_VERSION,
    read_incoming, write_message,
};
use gis_term::Terminal;
use serde_json::{Value, json};

/// How long a test waits for the app, with room for a slow runner.
pub const DEADLINE: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq)]
pub enum Received {
    Message(ClientMessage),
    Frame(Frame),
}

pub struct FakeDaemon {
    dir: PathBuf,
    socket: PathBuf,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

struct Shared {
    tree: Value,
    ok: Value,
    /// The connection, once a client is accepted; written under this lock
    /// so a message and its frame stay together.
    stream: Mutex<Option<UnixStream>>,
    /// The terminal `rows` is answered from; with none, `rows` is never
    /// answered.
    scrollback: Mutex<Option<Terminal>>,
    seen: Mutex<Seen>,
    changed: Condvar,
}

#[derive(Default)]
struct Seen {
    received: Vec<Received>,
    end_of_file: Option<Instant>,
    stop: bool,
}

impl FakeDaemon {
    /// `name` keeps the folders of tests running at once apart.
    pub fn start(name: &str, tree: Value, ok: Value) -> FakeDaemon {
        let dir = std::env::temp_dir().join(format!("gis-ui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("d.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let shared = Arc::new(Shared {
            tree,
            ok,
            stream: Mutex::new(None),
            scrollback: Mutex::new(None),
            seen: Mutex::new(Seen::default()),
            changed: Condvar::new(),
        });
        let serving = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name(format!("fake-gisd-{name}"))
            .spawn(move || serving.serve(&listener))
            .unwrap();
        FakeDaemon {
            dir,
            socket,
            shared,
            thread: Some(thread),
        }
    }

    pub fn connect(&self) -> Client {
        Client::connect(&self.socket, "test").unwrap()
    }

    pub fn received(&self) -> Vec<Received> {
        lock(&self.shared.seen).received.clone()
    }

    /// Waits until what was received satisfies `done`, and returns it.
    pub fn wait_for(&self, what: &str, done: impl Fn(&[Received]) -> bool) -> Vec<Received> {
        let deadline = Instant::now() + DEADLINE;
        let mut seen = lock(&self.shared.seen);
        while !done(&seen.received) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no {what} in {:?}", seen.received);
            seen = self
                .shared
                .changed
                .wait_timeout(seen, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        seen.received.clone()
    }

    /// Whether the client closed its end within `within`.
    pub fn end_of_file_within(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        let mut seen = lock(&self.shared.seen);
        loop {
            if seen.end_of_file.is_some() {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            seen = self
                .shared
                .changed
                .wait_timeout(seen, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    pub fn send(&self, message: &DaemonMessage) {
        self.shared
            .write(|stream| write_message(stream, message))
            .unwrap();
    }

    pub fn send_frame(&self, frame: &Frame) {
        self.shared.write(|stream| frame.write_to(stream)).unwrap();
    }

    /// Sends `screen` for `tab`, then its frame.
    pub fn send_screen(&self, tab: u64, bytes: &[u8]) {
        self.send(&DaemonMessage::Screen { tab });
        self.send_frame(&Frame {
            tab,
            bytes: bytes.to_vec(),
        });
    }

    /// Answers each `rows` from now on from `terminal`'s scrollback, as
    /// `gisd` does.
    pub fn serve_rows(&self, terminal: Terminal) {
        *lock(&self.shared.scrollback) = Some(terminal);
    }

    /// Closes the connection, as a `gisd` that goes away does.
    pub fn close(&self) {
        if let Some(stream) = lock(&self.shared.stream).as_ref() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        lock(&self.shared.seen).stop = true;
        self.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Shared {
    fn serve(&self, listener: &UnixListener) {
        let deadline = Instant::now() + DEADLINE;
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if lock(&self.seen).stop || Instant::now() > deadline {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("fake gisd cannot accept: {err}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_write_timeout(Some(DEADLINE)).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        *lock(&self.stream) = Some(stream);
        loop {
            let received = match read_incoming::<ClientMessage>(&mut reader) {
                Ok(Some(Incoming::Message(message))) => Received::Message(message),
                Ok(Some(Incoming::Frame(frame))) => Received::Frame(frame),
                Ok(None) | Err(_) => {
                    lock(&self.seen).end_of_file = Some(Instant::now());
                    self.changed.notify_all();
                    return;
                }
            };
            lock(&self.seen).received.push(received.clone());
            self.changed.notify_all();
            if let Received::Message(message) = received {
                let _ = self.answer(&message);
            }
        }
    }

    fn answer(&self, message: &ClientMessage) -> io::Result<()> {
        self.write(|stream| match message {
            ClientMessage::Hello { .. } => write_message(
                stream,
                &DaemonMessage::Hello {
                    protocol: PROTOCOL_VERSION,
                    version: "0.0.0-fake".into(),
                    pid: std::process::id(),
                },
            ),
            ClientMessage::GetTree { id } => write_message(
                stream,
                &DaemonMessage::Result {
                    id: *id,
                    outcome: Outcome::Ok(self.tree.clone()),
                },
            ),
            ClientMessage::Request { id, .. } => write_message(
                stream,
                &DaemonMessage::Result {
                    id: *id,
                    outcome: Outcome::Ok(self.ok.clone()),
                },
            ),
            ClientMessage::Subscribe => {
                write_message(stream, &json!({"type": "tree", "tree": self.tree}))
            }
            &ClientMessage::Rows {
                id,
                tab,
                from,
                count,
            } => {
                let scrollback = lock(&self.scrollback);
                let Some(terminal) = scrollback.as_ref() else {
                    return Ok(());
                };
                let history = terminal.history_len().unwrap();
                let start = usize::try_from(from).unwrap_or(usize::MAX);
                let count = usize::try_from(count)
                    .unwrap_or(usize::MAX)
                    .min(history.saturating_sub(start));
                let bytes = terminal.history_rows(start, count).unwrap();
                write_message(
                    stream,
                    &DaemonMessage::Rows {
                        id,
                        tab,
                        from,
                        count: count as u64,
                        history: history as u64,
                    },
                )?;
                Frame { tab, bytes }.write_to(stream)
            }
            _ => Ok(()),
        })
    }

    fn write(&self, write: impl FnOnce(&mut UnixStream) -> io::Result<()>) -> io::Result<()> {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let mut stream = lock(&self.stream);
            if let Some(stream) = stream.as_mut() {
                write(stream)?;
                return stream.flush();
            }
            drop(stream);
            if Instant::now() > deadline {
                return Err(io::ErrorKind::NotConnected.into());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A tree as `gisd` sends it: no workspace.
pub fn empty_tree() -> Value {
    serde_json::to_value(gis_core::tree::Tree::new()).unwrap()
}

/// A tree as `gisd` sends it: workspace 1, selected, with pane 2 holding
/// terminal tab `tab` alone.
pub fn tree_on(tab: u64) -> Value {
    use gis_core::tree::{
        Pane, PaneId, SplitTree, Tab, TabId, TabKind, Tree, Workspace, WorkspaceId,
    };
    let mut tree = Tree::new();
    tree.window.workspaces.push(Workspace {
        id: WorkspaceId(1),
        title: "Workspace 1".into(),
        directory: None,
        branch: None,
        root: SplitTree::Leaf(PaneId(2)),
        panes: vec![Pane {
            id: PaneId(2),
            tabs: vec![Tab {
                id: TabId(tab),
                title: "zsh".into(),
                kind: TabKind::Terminal { pid: None },
            }],
            active_tab: TabId(tab),
        }],
        focused_pane: PaneId(2),
        zoomed_pane: None,
    });
    tree.window.selected_workspace = Some(WorkspaceId(1));
    serde_json::to_value(tree).unwrap()
}

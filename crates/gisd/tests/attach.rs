use std::fs;
use std::io::{BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gis_core::tree::{TabKind, Tree};
use gis_proto::{
    ClientMessage, DaemonMessage, Frame, Incoming, Outcome, PROTOCOL_VERSION, read_incoming,
    write_message,
};
use serde_json::{Value, json};

/// How long one test may talk to its `gisd` before the watchdog kills it,
/// which ends every read still waiting.
const DEADLINE: Duration = Duration::from_secs(60);

/// How long a test waits for one thing a shell does.
const WAIT: Duration = Duration::from_secs(10);

/// A new folder holding a config with `access = "user"` and an empty `home`
/// that is each shell's `HOME` and `ZDOTDIR`; removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gisd-attach-{name}-{}", std::process::id()));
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

/// A `gisd` of the test's own. On drop it stops `gisd`, so it reaps no
/// shell and each shell pid noted is still its child, kills those shells,
/// then `gisd`, then removes its folder.
struct Gisd {
    process: Child,
    shells: Vec<u32>,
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
            shells: Vec::new(),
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

    /// Runs `action` on `conn` and notes the shell of any tab it opened.
    fn request(&mut self, conn: &mut Conn, action: &str, args: Value) -> Value {
        let Value::Object(args) = args else {
            panic!("args are an object")
        };
        let action = action.to_owned();
        let outcome = conn.ask(|id| ClientMessage::Request { id, action, args });
        let Outcome::Ok(ok) = outcome else {
            panic!("request failed: {outcome:?}")
        };
        if ok.get("tab").is_some() {
            self.tree(conn);
        }
        ok
    }

    /// A new workspace's tab.
    fn new_tab(&mut self, conn: &mut Conn) -> u64 {
        self.request(conn, "workspace.new", json!({}))["tab"]
            .as_u64()
            .unwrap()
    }

    /// The tree, noting each shell it names.
    fn tree(&mut self, conn: &mut Conn) -> Tree {
        let Outcome::Ok(tree) = conn.ask(|id| ClientMessage::GetTree { id }) else {
            panic!("get-tree failed")
        };
        let tree: Tree = serde_json::from_value(tree).unwrap();
        for (_, pid) in tab_pids(&tree) {
            if !self.shells.contains(&pid) {
                self.shells.push(pid);
            }
        }
        tree
    }

    /// Forgets a shell `gisd` has reaped, whose pid may be reused.
    fn reaped(&mut self, pid: u32) {
        self.shells.retain(|&each| each != pid);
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

fn tab_pids(tree: &Tree) -> Vec<(u64, u32)> {
    let tabs = tree
        .window
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.panes)
        .flat_map(|pane| &pane.tabs);
    tabs.filter_map(|tab| match tab.kind {
        TabKind::Terminal { pid: Some(pid) } => Some((tab.id.0, pid)),
        _ => None,
    })
    .collect()
}

fn pid_of(tree: &Tree, tab: u64) -> u32 {
    tab_pids(tree)
        .into_iter()
        .find_map(|(id, pid)| (id == tab).then_some(pid))
        .unwrap_or_else(|| panic!("no tab {tab} in {tree:?}"))
}

/// A connection past `hello`. A thread of its own reads every message and
/// frame into a channel, so each wait has a deadline.
struct Conn {
    stream: UnixStream,
    incoming: Receiver<Incoming<DaemonMessage>>,
    gate: Option<Sender<()>>,
    reader: Option<JoinHandle<()>>,
    next_id: u64,
}

impl Conn {
    fn connect(socket: &std::path::Path, reading: bool) -> Conn {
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
            while let Ok(Some(next)) = read_incoming(&mut reader) {
                if sender.send(next).is_err() {
                    return;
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

    fn type_in(&self, tab: u64, text: &str) {
        let frame = Frame {
            tab,
            bytes: text.as_bytes().to_vec(),
        };
        frame.write_to(&mut &self.stream).unwrap();
        (&self.stream).flush().unwrap();
    }

    fn next(&self, within: Duration, what: &str) -> Incoming<DaemonMessage> {
        match self.incoming.recv_timeout(within) {
            Ok(next) => next,
            Err(err) => panic!("{what}: {err} within {within:?}"),
        }
    }

    /// Sends a message with a new id and waits for its `result`.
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

    /// The bytes of the `screen` frame that follows `screen {tab}`.
    fn screen(&self, tab: u64) -> Vec<u8> {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Incoming::Message(DaemonMessage::Screen { tab: got }) =
                self.next(left, "a screen")
            {
                assert_eq!(got, tab);
                break;
            }
        }
        match self.next(WAIT, "the screen's frame") {
            Incoming::Frame(frame) if frame.tab == tab => frame.bytes,
            other => panic!("screen {{tab: {tab}}} is followed by {other:?}"),
        }
    }

    /// Sends `rows` with a new id and returns its answer's `count`,
    /// `history` and frame.
    fn rows(&mut self, tab: u64, from: u64, count: u64) -> (u64, u64, Vec<u8>) {
        let id = self.next_id;
        self.next_id += 1;
        self.send(ClientMessage::Rows {
            id,
            tab,
            from,
            count,
        });
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Incoming::Message(DaemonMessage::Rows {
                id: got,
                tab: of,
                from: at,
                count,
                history,
            }) = self.next(left, "rows")
                && got == id
            {
                assert_eq!((of, at), (tab, from));
                let Incoming::Frame(frame) = self.next(WAIT, "the rows' frame") else {
                    panic!("rows is not followed by a frame")
                };
                assert_eq!(frame.tab, tab);
                return (count, history, frame.bytes);
            }
        }
    }

    /// Reads the tab's output frames until their text holds `needle`.
    fn output_until(&self, tab: u64, needle: &str) -> String {
        let deadline = Instant::now() + WAIT;
        let mut output = Vec::new();
        loop {
            let text = String::from_utf8_lossy(&output);
            if text.contains(needle) {
                return text.into_owned();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if let Incoming::Frame(frame) = self.next(left, &format!("{needle:?} in {text:?}"))
                && frame.tab == tab
            {
                output.extend(frame.bytes);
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

/// The text of each row VT bytes draw, without escape sequences.
fn lines(bytes: &[u8]) -> Vec<String> {
    let mut text = Vec::new();
    let mut chars = bytes.iter().copied();
    while let Some(byte) = chars.next() {
        if byte != 0x1b {
            text.push(byte);
            continue;
        }
        match chars.next() {
            Some(b'[') => {
                for byte in chars.by_ref() {
                    if (0x40..=0x7e).contains(&byte) {
                        break;
                    }
                }
            }
            Some(b']') => {
                while let Some(byte) = chars.next() {
                    if byte == 0x07 || (byte == 0x1b && chars.next() == Some(b'\\')) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    String::from_utf8_lossy(&text)
        .split('\n')
        .map(|line| line.trim_end_matches(['\r', ' ']).to_owned())
        .collect()
}

/// The rows a client's mirror shows after `screen` bytes, in a new
/// `Terminal` of that size.
fn mirror(screen: &[u8], cols: u16, rows: u16) -> Vec<String> {
    let mut terminal = gis_term::Terminal::new(cols, rows, 0).unwrap();
    terminal.write(screen);
    lines(&terminal.screen_bytes().unwrap())
}

/// A tab whose shell has printed `seq 1 200`, and the client attached to it.
fn tab_after_seq(gisd: &mut Gisd) -> (Conn, u64) {
    let mut conn = gisd.connect();
    let tab = gisd.new_tab(&mut conn);
    conn.send(ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    });
    conn.screen(tab);
    conn.type_in(tab, "seq 1 200\r");
    conn.output_until(tab, "\n200\r\n");
    (conn, tab)
}

#[test]
fn attach_gives_the_screen_then_live_output() {
    let mut gisd = Gisd::start("screen");
    let (_first, tab) = tab_after_seq(&mut gisd);

    let second = gisd.connect();
    second.send(ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    });
    let shown = mirror(&second.screen(tab), 80, 24);
    assert!(
        shown.iter().any(|line| line == "200"),
        "the screen shows 200: {shown:?}"
    );

    second.type_in(tab, "echo $((40+2))-live\r");
    second.output_until(tab, "42-live");
}

#[test]
fn input_to_a_tab_that_reads_none_stalls_nothing_else() {
    let mut gisd = Gisd::start("stall");
    let mut conn = gisd.connect();
    let stuck = gisd.new_tab(&mut conn);
    let other = gisd.request(&mut conn, "tab.new-terminal", json!({}))["tab"]
        .as_u64()
        .unwrap();
    for tab in [stuck, other] {
        conn.send(ClientMessage::Attach {
            tab,
            cols: 80,
            rows: 24,
        });
    }
    conn.type_in(
        stuck,
        "stty raw -echo; echo raw-$((1+1)); sleep 2; printf '\\033[6n'; echo after-$((2+3)); sleep 30\r",
    );
    conn.output_until(stuck, "raw-2");

    let started = Instant::now();
    let within = Duration::from_secs(3);
    conn.type_in(stuck, &"x".repeat(4096));
    conn.send(ClientMessage::Resize {
        tab: other,
        cols: 100,
        rows: 30,
    });
    conn.type_in(other, "stty size\r");
    let mut another = gisd.connect();
    gisd.request(&mut another, "tab.new-terminal", json!({}));
    let answered = started.elapsed();
    assert!(answered < within, "tab.new-terminal took {answered:?}");

    let (mut size, mut after) = (Vec::new(), Vec::new());
    while !(String::from_utf8_lossy(&size).contains("30 100")
        && String::from_utf8_lossy(&after).contains("after-5"))
    {
        let left = within.saturating_sub(started.elapsed());
        match conn.next(left, "30 100 and after-5 within 3 s") {
            Incoming::Frame(frame) if frame.tab == other => size.extend(frame.bytes),
            Incoming::Frame(frame) if frame.tab == stuck => after.extend(frame.bytes),
            _ => {}
        }
    }
}

#[test]
fn closing_a_tab_ends_its_shell_while_a_client_reads_nothing() {
    let mut gisd = Gisd::start("close-unread");
    let mut closer = gisd.connect();
    let tab = gisd.new_tab(&mut closer);
    let pid = pid_of(&gisd.tree(&mut closer), tab);
    let mut stalled = gisd.connect_paused();
    for conn in [&stalled, &closer] {
        conn.send(ClientMessage::Attach {
            tab,
            cols: 80,
            rows: 24,
        });
    }
    stalled.type_in(tab, "seq 1 200000; echo seq-$((1+1))-done\r");
    let deadline = Instant::now() + WAIT;
    let mut tail = Vec::new();
    while !String::from_utf8_lossy(&tail).contains("seq-2-done") {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Incoming::Frame(frame) = closer.next(left, "seq-2-done")
            && frame.tab == tab
        {
            tail.drain(..tail.len().saturating_sub(16));
            tail.extend(frame.bytes);
        }
    }
    closer.send(ClientMessage::Detach { tab });
    stalled.send(ClientMessage::Rows {
        id: 1,
        tab,
        from: 0,
        count: 100_000,
    });
    // Time for gisd to take the request and block writing its answer.
    thread::sleep(Duration::from_millis(300));

    let closing = Instant::now();
    gisd.request(&mut closer, "tab.close", json!({"tab": tab}));
    while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        assert!(
            closing.elapsed() < Duration::from_secs(2),
            "shell {pid} runs 2 s after tab.close while a client reads nothing"
        );
        thread::sleep(Duration::from_millis(20));
    }
    gisd.reaped(pid);

    stalled.resume();
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Incoming::Message(DaemonMessage::Exited { tab: got, .. }) =
            stalled.next(left, "exited once the client reads again")
            && got == tab
        {
            break;
        }
    }
}

#[test]
fn closing_a_tab_whose_input_is_stuck_ends_its_shell() {
    let mut gisd = Gisd::start("stuck-close");
    let mut conn = gisd.connect();
    let tab = gisd.new_tab(&mut conn);
    let pid = pid_of(&gisd.tree(&mut conn), tab);
    conn.send(ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    });
    conn.type_in(tab, "stty raw -echo; echo raw-$((1+1)); sleep 30\r");
    conn.output_until(tab, "raw-2");
    conn.type_in(tab, &"x".repeat(4096));

    gisd.request(&mut conn, "tab.close", json!({"tab": tab}));
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        assert!(
            Instant::now() < deadline,
            "shell {pid} runs 2 s after tab.close"
        );
        thread::sleep(Duration::from_millis(20));
    }
    gisd.reaped(pid);
}

/// Runs `step`, failing unless it returned within 2 s.
fn within_2_seconds<T>(what: &str, step: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let done = step();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{what} took {:?}",
        started.elapsed()
    );
    done
}

#[test]
fn a_query_behind_stuck_input_stalls_nothing() {
    let mut gisd = Gisd::start("query");
    let mut conn = gisd.connect();
    let tab = gisd.new_tab(&mut conn);
    let pid = pid_of(&gisd.tree(&mut conn), tab);
    conn.send(ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    });
    conn.type_in(
        tab,
        "stty raw -echo; echo raw-$((1+1)); sleep 2; printf '\\033[6n'; echo after-$((2+3)); sleep 30\r",
    );
    conn.output_until(tab, "raw-2");
    conn.type_in(tab, &"x".repeat(4096));

    let typed = Instant::now();
    let printed = Duration::from_secs(2);
    let mut output = Vec::new();
    while !String::from_utf8_lossy(&output).contains("after-5") {
        let left = (printed + Duration::from_secs(2)).saturating_sub(typed.elapsed());
        if let Incoming::Frame(frame) = conn.next(left, "after-5 within 2 s of its printing")
            && frame.tab == tab
        {
            output.extend(frame.bytes);
        }
    }

    let second = gisd.connect();
    within_2_seconds("a second attach's screen", || {
        second.send(ClientMessage::Attach {
            tab,
            cols: 80,
            rows: 24,
        });
        second.screen(tab)
    });
    let asked = Instant::now();
    second.send(ClientMessage::Rows {
        id: 5,
        tab,
        from: 0,
        count: 10,
    });
    loop {
        let left = Duration::from_secs(2).saturating_sub(asked.elapsed());
        match second.next(left, "rows within 2 s") {
            Incoming::Message(DaemonMessage::Rows { id: 5, .. }) => break,
            Incoming::Message(DaemonMessage::Result { id: 5, outcome }) => {
                panic!("rows failed: {outcome:?}")
            }
            _ => {}
        }
    }
    let mut third = gisd.connect();
    within_2_seconds("another client's tab.new-terminal", || {
        gisd.request(&mut third, "tab.new-terminal", json!({}))
    });

    gisd.request(&mut third, "tab.close", json!({"tab": tab}));
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        assert!(
            Instant::now() < deadline,
            "shell {pid} runs 2 s after tab.close"
        );
        thread::sleep(Duration::from_millis(20));
    }
    gisd.reaped(pid);
}

#[test]
fn rows_gives_scrollback_and_stops_at_its_end() {
    let mut gisd = Gisd::start("rows");
    let (mut conn, tab) = tab_after_seq(&mut gisd);

    let mut rows = |from, count| {
        let (count, _, bytes) = conn.rows(tab, from, count);
        (count, lines(&bytes))
    };

    let (count, first) = rows(0, 10);
    assert_eq!(count, 10);
    let numbers: Vec<&str> = first
        .iter()
        .map(String::as_str)
        .filter(|line| ["1", "2", "3", "4", "5"].contains(line))
        .collect();
    assert_eq!(numbers, ["1", "2", "3", "4", "5"], "{first:?}");

    let (held, _) = rows(0, 100_000);
    assert!(held > 150, "{held} rows of scrollback");
    let (count, _) = rows(held - 3, 10);
    assert_eq!(count, 3);
}

#[test]
fn criterion_1_a_count_of_0_gives_history_and_an_empty_frame() {
    let mut gisd = Gisd::start("rows-history");
    let (mut conn, tab) = tab_after_seq(&mut gisd);

    let (count, history, bytes) = conn.rows(tab, 0, 0);
    assert_eq!(count, 0);
    assert!(history > 150, "{history} rows of scrollback");
    assert!(bytes.is_empty(), "{bytes:?}");

    let (count, at_end, bytes) = conn.rows(tab, history, 10);
    assert_eq!((count, at_end), (0, history));
    assert!(bytes.is_empty(), "{bytes:?}");

    let (count, _, bytes) = conn.rows(tab, u64::MAX, u64::MAX);
    assert_eq!(count, 0);
    assert!(bytes.is_empty(), "{bytes:?}");
}

#[test]
fn a_tab_runs_on_after_its_client_leaves() {
    let mut gisd = Gisd::start("leave");
    let (mut first, tab) = tab_after_seq(&mut gisd);
    let pid = pid_of(&gisd.tree(&mut first), tab);
    drop(first);

    let mut second = gisd.connect();
    second.send(ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    });
    let shown = mirror(&second.screen(tab), 80, 24);
    assert!(
        shown.iter().any(|line| line == "200"),
        "the screen shows 200: {shown:?}"
    );
    assert_eq!(pid_of(&gisd.tree(&mut second), tab), pid);

    let id = 7;
    second.send(ClientMessage::Rows {
        id,
        tab,
        from: 0,
        count: 10,
    });
    let deadline = Instant::now() + WAIT;
    let bytes = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Incoming::Message(DaemonMessage::Rows { id: got, .. }) = second.next(left, "rows")
            && got == id
        {
            let Incoming::Frame(frame) = second.next(WAIT, "the rows' frame") else {
                panic!("rows is not followed by a frame")
            };
            break frame.bytes;
        }
    };
    let rows = lines(&bytes);
    let at = |n: &str| rows.iter().position(|line| line == n);
    assert!(
        matches!((at("1"), at("2")), (Some(one), Some(two)) if one < two),
        "{rows:?}"
    );
}

#[test]
fn exit_and_unknown_tabs_are_reported_as_exited() {
    let mut gisd = Gisd::start("exited");
    let mut conn = gisd.connect();
    let tab = gisd.new_tab(&mut conn);
    let pid = pid_of(&gisd.tree(&mut conn), tab);
    conn.send(ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    });
    conn.screen(tab);
    conn.type_in(tab, "exit 3\r");
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Incoming::Message(DaemonMessage::Exited { tab: got, status }) =
            conn.next(left, "exited")
        {
            assert_eq!((got, status), (tab, Some(3)));
            break;
        }
    }
    gisd.reaped(pid);

    let gone = 999;
    let exited = |conn: &Conn, what: &str| match conn.next(WAIT, what) {
        Incoming::Message(DaemonMessage::Exited { tab, status }) => {
            assert_eq!((tab, status), (gone, None), "{what}");
        }
        other => panic!("{what} gave {other:?}"),
    };
    conn.send(ClientMessage::Attach {
        tab: gone,
        cols: 80,
        rows: 24,
    });
    exited(&conn, "attach");
    conn.send(ClientMessage::Detach { tab: gone });
    exited(&conn, "detach");
    conn.send(ClientMessage::Resize {
        tab: gone,
        cols: 80,
        rows: 24,
    });
    exited(&conn, "resize");
    conn.type_in(gone, "ls\r");
    exited(&conn, "input");
    let rows = conn.ask(|id| ClientMessage::Rows {
        id,
        tab: gone,
        from: 0,
        count: 1,
    });
    assert!(
        matches!(&rows, Outcome::Error(error) if error.contains("tab 999")),
        "{rows:?}"
    );
}

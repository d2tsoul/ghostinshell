use std::fs;
use std::io::{BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gis_core::tree::{Axis, SplitTree, TabKind, Tree};
use gis_proto::{
    ClientMessage, DaemonMessage, Frame, Incoming, Outcome, PROTOCOL_VERSION, read_incoming,
    write_message,
};
use serde_json::{Value, json};

/// How long one test may talk to its `gisd` before the watchdog kills it,
/// which ends every read still waiting. Past the lagging-client test's
/// `LAGGING_WITHIN`, so that limit is the one that fires.
const DEADLINE: Duration = Duration::from_secs(150);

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

/// A new connection past `hello`, and a reader of what `gisd` sends on it.
fn hello(socket: &std::path::Path) -> (UnixStream, BufReader<UnixStream>) {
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
    (stream, reader)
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
        let (stream, mut reader) = hello(socket);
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

    /// Closes this client's side and waits for `gisd` to close its own, which
    /// it does once it has read the close and stopped serving the client.
    fn leave(mut self) {
        self.stream.shutdown(Shutdown::Write).unwrap();
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.incoming.recv_timeout(left) {
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    panic!(
                        "gisd has not closed a client's connection within {WAIT:?} of its leaving"
                    )
                }
            }
        }
        drop(self.gate.take());
        if let Some(reader) = self.reader.take() {
            reader.join().unwrap();
        }
    }

    /// Sends `rows` with a new id and waits for its answer, feeding `mirror`
    /// everything that comes meanwhile and the answer, for at most `WAIT`.
    /// Gives the answer's frame.
    fn rows_fed(&mut self, mirror: &mut Mirror, from: u64, count: u64) -> Vec<u8> {
        let (id, tab) = (self.next_id, mirror.tab);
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
            let next = self.next(left, "rows");
            mirror.take(&next);
            if let Incoming::Message(DaemonMessage::Rows { id: got, .. }) = next
                && got == id
            {
                let frame = self.next(WAIT, "the rows' frame");
                mirror.take(&frame);
                match frame {
                    Incoming::Frame(frame) if frame.tab == tab => return frame.bytes,
                    other => panic!("rows is followed by {other:?}"),
                }
            }
        }
    }

    /// Feeds everything that comes to `mirror` until one of its rows holds
    /// `text`, for at most `WAIT`.
    fn shows(&self, mirror: &mut Mirror, text: &str) {
        self.shows_row(mirror, text, |row| row.contains(text));
    }

    /// Feeds everything that comes to `mirror` until `row` holds for one of
    /// its rows, for at most `WAIT`.
    fn shows_row(&self, mirror: &mut Mirror, what: &str, row: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !mirror.rows().iter().any(|each| row(each)) {
            let left = deadline.saturating_duration_since(Instant::now());
            let rows = mirror.rows();
            mirror.take(&self.next(left, &format!("{what:?} in {rows:?}")));
        }
    }
}

/// A client's copy of one tab's screen, kept as the app keeps it: fed each
/// output frame of the tab, and started anew by each `screen`, which may
/// come at any time, as `gisd` sends one to a client it dropped for lagging.
struct Mirror {
    tab: u64,
    cols: u16,
    rows: u16,
    terminal: gis_term::Terminal,
    /// The next frame of the tab is a `rows` answer's, not output.
    answer_next: bool,
}

impl Mirror {
    fn new(tab: u64) -> Mirror {
        Mirror {
            tab,
            cols: 80,
            rows: 24,
            terminal: gis_term::Terminal::new(80, 24, 0).unwrap(),
            answer_next: false,
        }
    }

    /// Takes what `gisd` sent, if it is this tab's screen or output.
    fn take(&mut self, incoming: &Incoming<DaemonMessage>) {
        match incoming {
            Incoming::Message(DaemonMessage::Screen { tab }) if *tab == self.tab => {
                self.terminal = gis_term::Terminal::new(self.cols, self.rows, 0).unwrap();
            }
            Incoming::Message(DaemonMessage::Rows { tab, .. }) if *tab == self.tab => {
                self.answer_next = true;
            }
            Incoming::Frame(frame) if frame.tab == self.tab && self.answer_next => {
                self.answer_next = false;
            }
            Incoming::Frame(frame) if frame.tab == self.tab => self.terminal.write(&frame.bytes),
            _ => {}
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        (self.cols, self.rows) = (cols, rows);
        self.terminal.resize(cols, rows).unwrap();
    }

    fn rows(&self) -> Vec<String> {
        lines(&self.terminal.screen_bytes().unwrap())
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
    let mut mirror = Mirror::new(tab);
    conn.send(ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    });
    conn.type_in(tab, "seq 1 200\r");
    conn.shows_row(&mut mirror, "200", |row| row == "200");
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
    let screen = second.screen(tab);
    let shown = mirror(&screen, 80, 24);
    assert!(
        shown.iter().any(|line| line == "200"),
        "the screen shows 200: {shown:?}"
    );

    let mut live = Mirror::new(tab);
    live.terminal.write(&screen);
    second.type_in(tab, "echo $((40+2))-live\r");
    second.shows(&mut live, "42-live");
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
    let (mut stuck_shows, mut other_shows) = (Mirror::new(stuck), Mirror::new(other));
    conn.type_in(
        stuck,
        "stty raw -echo; echo raw-$((1+1)); sleep 2; printf '\\033[6n'; echo after-$((2+3)); sleep 30\r",
    );
    while !stuck_shows.rows().iter().any(|row| row.contains("raw-2")) {
        let next = conn.next(WAIT, "raw-2");
        stuck_shows.take(&next);
        other_shows.take(&next);
    }

    let started = Instant::now();
    let within = Duration::from_secs(3);
    conn.type_in(stuck, &"x".repeat(4096));
    conn.send(ClientMessage::Resize {
        tab: other,
        cols: 100,
        rows: 30,
    });
    other_shows.resize(100, 30);
    conn.type_in(other, "stty size\r");
    let mut another = gisd.connect();
    gisd.request(&mut another, "tab.new-terminal", json!({}));
    let answered = started.elapsed();
    assert!(answered < within, "tab.new-terminal took {answered:?}");

    let shows = |mirror: &Mirror, text: &str| mirror.rows().iter().any(|row| row.contains(text));
    while !(shows(&other_shows, "30 100") && shows(&stuck_shows, "after-5")) {
        let left = within.saturating_sub(started.elapsed());
        let next = conn.next(left, "30 100 and after-5 within 3 s");
        stuck_shows.take(&next);
        other_shows.take(&next);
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
    closer.shows(&mut Mirror::new(tab), "seq-2-done");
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
    conn.shows(&mut Mirror::new(tab), "raw-2");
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
    let mut mirror = Mirror::new(tab);
    conn.shows(&mut mirror, "raw-2");
    conn.type_in(tab, &"x".repeat(4096));

    let typed = Instant::now();
    let printed = Duration::from_secs(2);
    while !mirror.rows().iter().any(|row| row.contains("after-5")) {
        let left = (printed + Duration::from_secs(2)).saturating_sub(typed.elapsed());
        mirror.take(&conn.next(left, "after-5 within 2 s of its printing"));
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

/// Numbered lines, one write each, unpaused; `ESC[3J` every 500 lines keeps
/// each `rows` answer small. It ends on the first failed print, when the tab
/// closes.
const NUMBERED_LINES: &str =
    "perl -e '$|=1; for($i=1;;$i++){print \"$i\\n\" or exit; print \"\\e[3J\" if $i%500==0}'\r";

/// The most frames a client dropped for lagging reads before its new
/// `screen`: the 64 chunks queued before the drop, and the one the forward
/// thread holds.
const LAG_FRAMES: usize = 65;

/// The number on `mirror`'s top row.
fn top(mirror: &Mirror) -> Option<u64> {
    mirror
        .rows()
        .first()
        .and_then(|row| row.parse::<u64>().ok())
}

/// Criterion 8. While a shell prints numbered lines as fast as it can, each
/// `rows` answer comes after exactly the output its rows were read with:
/// its last row is the line just above the top row of a mirror fed every
/// frame before it.
#[test]
fn a_rows_answer_comes_in_order_with_the_output() {
    let mut gisd = Gisd::start("order");
    let mut conn = gisd.connect();
    let tab = gisd.new_tab(&mut conn);
    let mut mirror = Mirror::new(tab);
    conn.send(ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    });
    conn.type_in(tab, NUMBERED_LINES);
    let started = Instant::now();
    let within = Duration::from_secs(30);
    let (mut checked, mut asked, mut wrong) = (0, None, Vec::new());
    // Answers out of order, each with the output frames since it. One can
    // only be an answer written at once to a client dropped for lagging:
    // `gisd` sends it a `screen` once the at most 64 chunks queued before
    // the drop, and the one the forward thread holds, are written, and the
    // app goes live on that screen.
    let (mut lagged, mut excused) = (Vec::<(i64, usize)>::new(), 0);
    while checked < 3000 || !lagged.is_empty() {
        assert!(started.elapsed() < within, "{checked} answers in 30 s");
        if checked < 3000 && asked.is_none() && top(&mirror).is_some_and(|n| n > 1) {
            let id = conn.next_id;
            conn.next_id += 1;
            conn.send(ClientMessage::Rows {
                id,
                tab,
                from: 0,
                count: 1000,
            });
            asked = Some(id);
        }
        let next = conn.next(WAIT, "output");
        let Incoming::Message(DaemonMessage::Rows { id, count, .. }) = next else {
            match &next {
                Incoming::Message(DaemonMessage::Screen { .. }) => {
                    excused += lagged.len();
                    lagged.clear();
                }
                Incoming::Frame(_) => {
                    for (_, frames) in &mut lagged {
                        *frames += 1;
                    }
                    let (late, waiting) = lagged
                        .into_iter()
                        .partition(|&(_, frames)| frames > LAG_FRAMES);
                    lagged = waiting;
                    wrong.extend(late.into_iter().map(|(off, _): (i64, usize)| off));
                }
                Incoming::Message(_) => {}
            }
            mirror.take(&next);
            continue;
        };
        let Incoming::Frame(frame) = conn.next(WAIT, "the rows' frame") else {
            panic!("rows is not followed by a frame")
        };
        assert_eq!(Some(id), asked);
        asked = None;
        let last = lines(&frame.bytes)
            .iter()
            .rev()
            .find_map(|row| row.parse::<u64>().ok());
        if count > 0
            && let Some(last) = last
        {
            checked += 1;
            let top = top(&mirror).unwrap();
            if top != last + 1 {
                lagged.push((top as i64 - (last as i64 + 1), 0));
            }
        }
    }
    eprintln!(
        "criterion 8: {checked} answers in {:?}, {excused} written to a lagging client",
        started.elapsed()
    );
    assert!(
        wrong.is_empty(),
        "{} of {checked} answers out of order with the output, by rows {wrong:?}",
        wrong.len()
    );
}

/// A client that stops reading until `gisd` drops it for lagging, asks for
/// rows, then reads again, round after round. No answer it gets is older
/// than the output before it, which a `screen` before the answer would leave
/// on view; one newer is followed by the lag's `screen` within `LAG_FRAMES`
/// frames.
#[test]
fn a_rows_answer_to_a_client_dropped_for_lagging_is_never_older_than_its_screen() {
    const ROUNDS: u64 = 250;
    /// Over five times the rounds' time on GitHub's runner, 16.5 to 18.7 s;
    /// here they take 3.6 s idle or under one `yes` loop per core, 3.5 s of
    /// it their own sleeps.
    const LAGGING_WITHIN: Duration = Duration::from_secs(120);
    let mut gisd = Gisd::start("lagging");
    let mut conn = gisd.connect();
    let tab = gisd.new_tab(&mut conn);
    let (stream, mut reader) = hello(&gisd.dir.socket());
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut next = || {
        read_incoming::<DaemonMessage>(&mut reader)
            .unwrap()
            .expect("gisd hung up")
    };
    let attach = ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    };
    write_message(&mut &stream, &attach).unwrap();
    conn.type_in(tab, NUMBERED_LINES);
    let mut mirror = Mirror::new(tab);
    while !top(&mirror).is_some_and(|n| n > 1) {
        mirror.take(&next());
    }
    let started = Instant::now();
    let (mut lagged, mut newer, mut wrong) = (0, 0, Vec::new());
    for id in 1..=ROUNDS {
        assert!(
            started.elapsed() < LAGGING_WITHIN,
            "{id} rounds in {LAGGING_WITHIN:?}"
        );
        thread::sleep(Duration::from_millis(10));
        let rows = ClientMessage::Rows {
            id,
            tab,
            from: 0,
            count: 1000,
        };
        write_message(&mut &stream, &rows).unwrap();
        thread::sleep(Duration::from_millis(2));
        let mut screened = false;
        let count = loop {
            let incoming = next();
            match incoming {
                Incoming::Message(DaemonMessage::Rows { id: got, count, .. }) => {
                    assert_eq!(got, id);
                    break count;
                }
                Incoming::Message(DaemonMessage::Screen { .. }) => screened = true,
                _ => {}
            }
            mirror.take(&incoming);
        };
        let Incoming::Frame(frame) = next() else {
            panic!("rows is not followed by a frame")
        };
        lagged += u64::from(screened);
        let last = lines(&frame.bytes)
            .iter()
            .rev()
            .find_map(|row| row.parse::<u64>().ok());
        let (Some(last), Some(top), true) = (last, top(&mirror), count > 0) else {
            continue;
        };
        let behind = top as i64 - (last as i64 + 1);
        if behind > 0 {
            wrong.push(behind);
        } else if behind < 0 {
            newer += 1;
            let mut frames = 0;
            loop {
                let incoming = next();
                mirror.take(&incoming);
                match incoming {
                    Incoming::Message(DaemonMessage::Screen { .. }) => break,
                    Incoming::Frame(_) if frames == LAG_FRAMES => {
                        wrong.push(behind);
                        break;
                    }
                    Incoming::Frame(_) => frames += 1,
                    Incoming::Message(_) => {}
                }
            }
        }
    }
    eprintln!(
        "lagging client: {ROUNDS} answers in {:?}, {lagged} after a screen of their round, {newer} newer than the output before them",
        started.elapsed()
    );
    assert!(
        wrong.is_empty(),
        "{} of {ROUNDS} answers older than the output before them, or newer and no screen within {LAG_FRAMES} frames, by rows {wrong:?}",
        wrong.len()
    );
}

/// The kernel's count of `pid`'s threads.
fn threads(pid: u32) -> i32 {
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
    assert_eq!(written, size, "proc_pidinfo");
    info.pti_threadnum
}

/// Waits up to 3 s for `gisd` to run no more threads than `before`.
fn threads_back_to(gisd: &Gisd, before: i32, after: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let now = threads(gisd.process.id());
        if now <= before {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{now} threads, {before} before, 3 s after {after}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// A client attached at 80x24 that reads nothing, its socket full of the
/// tab's output and its queue not, then `rows` from it: its answer waits on
/// the queue, behind output the client has not read.
fn stuck_behind_unread_output(gisd: &mut Gisd, closer: &mut Conn, tab: u64) -> Conn {
    let stalled = gisd.connect_paused();
    let mut mirror = Mirror::new(tab);
    for conn in [&stalled, &*closer] {
        conn.send(ClientMessage::Attach {
            tab,
            cols: 80,
            rows: 24,
        });
    }
    // 30,000 bytes fill the client's socket; at about 1 KB a read from the
    // PTY they stay under the queue's 64 chunks.
    closer.type_in(
        tab,
        "head -c 30000 /dev/zero | tr '\\0' x; echo filled-$((1+1))\r",
    );
    closer.shows(&mut mirror, "filled-2");
    closer.send(ClientMessage::Detach { tab });
    stalled.send(ClientMessage::Rows {
        id: 1,
        tab,
        from: 0,
        count: 1000,
    });
    // Time for gisd to queue the answer and wait for it to be written.
    thread::sleep(Duration::from_millis(300));
    stalled
}

/// Criterion 9.
#[test]
fn a_rows_answer_behind_a_client_that_reads_nothing_stalls_no_one() {
    let mut gisd = Gisd::start("stuck-rows");
    let mut closer = gisd.connect();
    let before = threads(gisd.process.id());
    let tab = gisd.new_tab(&mut closer);
    let pid = pid_of(&gisd.tree(&mut closer), tab);
    let mut stalled = stuck_behind_unread_output(&mut gisd, &mut closer, tab);

    let mut third = gisd.connect();
    let asked = Instant::now();
    let rows = within_2_seconds("a third client's attach and rows", || {
        third.send(ClientMessage::Attach {
            tab,
            cols: 80,
            rows: 24,
        });
        third.screen(tab);
        third.rows(tab, 0, 10).0
    });
    assert_eq!(rows, 10);
    eprintln!(
        "criterion 9: a third client's attach and rows took {:?}",
        asked.elapsed()
    );

    let closing = Instant::now();
    gisd.request(&mut closer, "tab.close", json!({"tab": tab}));
    while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        assert!(
            closing.elapsed() < Duration::from_secs(2),
            "shell {pid} runs 2 s after tab.close while a client reads nothing"
        );
        thread::sleep(Duration::from_millis(20));
    }
    eprintln!(
        "criterion 9: shell gone {:?} after tab.close",
        closing.elapsed()
    );
    gisd.reaped(pid);

    stalled.resume();
    let (mut screens, mut frames, mut mirror) = (0, 0, Mirror::new(tab));
    loop {
        let next = stalled.next(WAIT, "the answer, then exited, once the client reads");
        mirror.take(&next);
        match next {
            Incoming::Message(DaemonMessage::Screen { .. }) => screens += 1,
            Incoming::Frame(_) => frames += 1,
            Incoming::Message(DaemonMessage::Rows { id: 1, count, .. }) => {
                assert_eq!(
                    screens, 1,
                    "screens before the answer, among {frames} frames: the 30,000 bytes came in over 64 chunks"
                );
                assert!(count > 0, "{count} rows");
                let rows = mirror.rows();
                assert!(
                    rows.iter().any(|row| row.contains("filled-2")),
                    "the answer came before the output it was read after: {rows:?}"
                );
                break;
            }
            Incoming::Message(DaemonMessage::Exited { .. }) => panic!("exited before the answer"),
            _ => {}
        }
    }
    loop {
        match stalled.next(WAIT, "exited after the answer") {
            Incoming::Message(DaemonMessage::Exited { tab: got, .. }) if got == tab => break,
            Incoming::Message(DaemonMessage::Screen { .. }) => panic!("a screen after the answer"),
            _ => {}
        }
    }
    drop((stalled, third));
    threads_back_to(&gisd, before, "the tab closed and its clients left");
}

/// A client that leaves while its `rows` answer waits on the queue frees
/// the threads that served it, and the tab runs on.
#[test]
fn a_client_that_leaves_with_its_rows_answer_queued_leaves_no_thread() {
    let mut gisd = Gisd::start("stuck-leave");
    let mut closer = gisd.connect();
    let tab = gisd.new_tab(&mut closer);
    let before = threads(gisd.process.id());
    let stalled = stuck_behind_unread_output(&mut gisd, &mut closer, tab);
    assert!(
        threads(gisd.process.id()) > before,
        "no thread serves the stalled client"
    );

    drop(stalled);
    threads_back_to(&gisd, before, "the client left");
    let (count, _, _) = within_2_seconds("rows once the client left", || closer.rows(tab, 0, 10));
    assert_eq!(count, 10);
}

/// The parent of `pid` while it runs; `None` when no process has that pid
/// or it has ended and waits to be reaped.
fn parent_of(pid: u32) -> Option<u32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    (written == size && info.pbi_status != libc::SZOMB).then_some(info.pbi_ppid)
}

/// GHO-26, criterion 1. The tree and every shell outlive the client that
/// made them: a new client's `subscribe` gets the same tree, each pid in
/// it is still `gisd`'s child, and the new pane's screen and scrollback
/// are the ones the old client saw.
#[test]
fn a_new_client_finds_the_tree_and_shells_a_client_left() {
    let mut gisd = Gisd::start("reopen");
    let mut first = gisd.connect();
    gisd.new_tab(&mut first);
    gisd.new_tab(&mut first);
    let tab = gisd.request(&mut first, "pane.split-right", json!({}))["tab"]
        .as_u64()
        .unwrap();
    first.send(ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    });
    first.type_in(tab, "seq 1 300\r");
    first.shows_row(&mut Mirror::new(tab), "300", |row| row == "300");
    let before = gisd.tree(&mut first);

    let window = &before.window;
    assert_eq!(window.workspaces.len(), 2, "{before:?}");
    let second = &window.workspaces[1];
    assert_eq!(window.selected_workspace, Some(second.id), "{before:?}");
    assert!(
        matches!(
            &second.root,
            SplitTree::Split {
                axis: Axis::Right,
                ..
            }
        ),
        "{before:?}"
    );
    let new_pane = second
        .panes
        .iter()
        .find(|pane| pane.active_tab.0 == tab)
        .unwrap_or_else(|| panic!("no pane shows tab {tab}: {before:?}"));
    assert_eq!(second.focused_pane, new_pane.id, "{before:?}");
    let pids = tab_pids(&before);
    assert_eq!(pids.len(), 3, "{before:?}");

    first.leave();

    let mut next = gisd.connect();
    next.send(ClientMessage::Subscribe);
    let after = match next.next(WAIT, "the tree that answers subscribe") {
        Incoming::Message(DaemonMessage::Tree { tree }) => tree,
        other => panic!("subscribe is answered by {other:?}"),
    };
    assert_eq!(after, before, "the tree after the client left");
    for (tab, pid) in pids {
        assert_eq!(
            parent_of(pid),
            Some(gisd.process.id()),
            "tab {tab}'s shell {pid} runs as gisd's child"
        );
    }

    next.send(ClientMessage::Attach {
        tab,
        cols: 80,
        rows: 24,
    });
    let mut mirror = Mirror::new(tab);
    let deadline = Instant::now() + WAIT;
    let mut screened = false;
    while !(screened && mirror.rows().iter().any(|row| row == "300")) {
        let left = deadline.saturating_duration_since(Instant::now());
        let rows = mirror.rows();
        let incoming = next.next(left, &format!("a screen holding 300, in {rows:?}"));
        screened |=
            matches!(incoming, Incoming::Message(DaemonMessage::Screen { tab: got }) if got == tab);
        mirror.take(&incoming);
    }

    let rows = lines(&next.rows_fed(&mut mirror, 0, 10));
    let at = |n: &str| rows.iter().position(|line| line == n);
    assert!(
        matches!((at("1"), at("2")), (Some(one), Some(two)) if one < two),
        "rows from 0: {rows:?}"
    );
}

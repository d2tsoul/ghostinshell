//! Criteria that read the whole `gisd` process: its resident memory, threads
//! and descriptors. Each test starts a `gisd` of its own.

use std::fs;
use std::io::{BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gis_core::tree::{TabKind, Tree};
use gis_proto::{
    ClientMessage, DaemonMessage, Frame, Incoming, Outcome, PROTOCOL_VERSION, read_incoming,
    write_message,
};
use serde_json::Map;

/// How long one test may talk to its `gisd` before the watchdog kills it,
/// which ends every read still waiting. 100 MB through a debug build on a
/// slow runner takes a while.
const DEADLINE: Duration = Duration::from_secs(150);

const WAIT: Duration = Duration::from_secs(10);

/// A new folder holding a config with `access = "user"` and an empty `home`
/// that is each shell's `HOME` and `ZDOTDIR`; removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("gisd-limits-{name}-{}", std::process::id()));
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

/// A `gisd` of the test's own and the shell of the one tab it opens. On
/// drop it stops `gisd`, so the shell is not reaped and its pid stays its
/// own, kills the shell, then `gisd`, then removes its folder.
struct Gisd {
    process: Child,
    shell: Option<u32>,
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
            shell: None,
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

    /// Opens a workspace on `conn` and notes its shell.
    fn new_tab(&mut self, conn: &mut Conn) -> u64 {
        let outcome = conn.ask(|id| ClientMessage::Request {
            id,
            action: "workspace.new".into(),
            args: Map::new(),
        });
        let Outcome::Ok(ok) = outcome else {
            panic!("workspace.new failed: {outcome:?}")
        };
        let tab = ok["tab"].as_u64().unwrap();
        let Outcome::Ok(tree) = conn.ask(|id| ClientMessage::GetTree { id }) else {
            panic!("get-tree failed")
        };
        let tree: Tree = serde_json::from_value(tree).unwrap();
        let pane = &tree.window.workspaces[0].panes[0];
        let TabKind::Terminal { pid: Some(pid) } = pane.tabs[0].kind else {
            panic!("the tab has a pid: {tree:?}")
        };
        self.shell = Some(pid);
        tab
    }

    fn pid(&self) -> u32 {
        self.process.id()
    }
}

/// The kernel's figures for process `pid`, none once it is gone.
fn task_info(pid: u32) -> Option<libc::proc_taskinfo> {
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
    (written == size).then_some(info)
}

fn resident_bytes(pid: u32) -> Option<u64> {
    task_info(pid).map(|info| info.pti_resident_size)
}

fn threads(pid: u32) -> i32 {
    task_info(pid).expect("gisd runs").pti_threadnum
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

impl Drop for Gisd {
    fn drop(&mut self) {
        drop(self.watchdog.take());
        unsafe { libc::kill(self.process.id() as libc::pid_t, libc::SIGSTOP) };
        if let Some(pid) = self.shell {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// A connection past `hello`. A thread of its own reads every message and
/// frame into a channel with the time it came, so each wait has a deadline.
struct Conn {
    stream: UnixStream,
    incoming: Receiver<(Instant, Incoming<DaemonMessage>)>,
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
            while let Ok(Some(next)) = read_incoming(&mut reader) {
                if sender.send((Instant::now(), next)).is_err() {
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

    fn next(&self, within: Duration, what: &str) -> (Instant, Incoming<DaemonMessage>) {
        match self.incoming.recv_timeout(within) {
            Ok(next) => next,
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
            if let (_, Incoming::Message(DaemonMessage::Result { id: got, outcome })) =
                self.next(left, "a result")
                && got == id
            {
                return outcome;
            }
        }
    }

    /// Reads the tab's frames, output and screens alike, until their text
    /// holds `needle`, keeping only the end of it.
    fn frames_until(&self, tab: u64, needle: &str, within: Duration) {
        let deadline = Instant::now() + within;
        let mut tail = Vec::new();
        while !String::from_utf8_lossy(&tail).contains(needle) {
            let left = deadline.saturating_duration_since(Instant::now());
            if let (_, Incoming::Frame(frame)) = self.next(left, needle)
                && frame.tab == tab
            {
                tail.drain(..tail.len().saturating_sub(needle.len()));
                tail.extend(frame.bytes);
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
fn detached_and_closed_clients_leave_nothing_behind() {
    let mut gisd = Gisd::start("clients");
    let mut control = gisd.connect();
    let tab = gisd.new_tab(&mut control);
    control.type_in(tab, "while :; do echo tick-$((1+1)); sleep 0.05; done\r");
    let watcher = gisd.connect();
    watcher.attach(tab);
    watcher.frames_until(tab, "tick-2", WAIT);
    drop(watcher);
    thread::sleep(Duration::from_millis(300));
    let before = (threads(gisd.pid()), descriptors(gisd.pid()));

    let clients: Vec<Conn> = (0..20).map(|_| gisd.connect()).collect();
    for client in &clients {
        client.attach(tab);
        client.frames_until(tab, "tick-2", WAIT);
    }
    let detached_at: Vec<Instant> = clients[..10]
        .iter()
        .map(|client| {
            client.send(ClientMessage::Detach { tab });
            Instant::now()
        })
        .collect();
    thread::sleep(Duration::from_millis(1500));
    for (client, detached) in clients[..10].iter().zip(&detached_at) {
        for (at, incoming) in client.incoming.try_iter() {
            if let Incoming::Frame(frame) = incoming {
                assert!(
                    frame.tab != tab || at < *detached + Duration::from_millis(500),
                    "a frame came {:?} after detach",
                    at - *detached
                );
            }
        }
    }
    for client in &clients[10..] {
        client.frames_until(tab, "tick-2", WAIT);
    }

    drop(clients);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let now = (threads(gisd.pid()), descriptors(gisd.pid()));
        if now.0 <= before.0 && now.1 <= before.1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "threads and descriptors {now:?}, {before:?} before the clients, 3 s after they closed"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_client_that_reads_nothing_does_not_grow_gisd() {
    let mut gisd = Gisd::start("memory");
    let mut control = gisd.connect();
    let tab = gisd.new_tab(&mut control);
    let mut stalled = gisd.connect_paused();
    stalled.attach(tab);
    let reading = gisd.connect();
    reading.attach(tab);
    control.type_in(tab, "echo ready-$((1+1))\r");
    reading.frames_until(tab, "ready-2", WAIT);

    let pid = gisd.pid();
    let before = resident_bytes(pid).unwrap();
    let peak = Arc::new(AtomicU64::new(before));
    let done = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, done) = (Arc::clone(&peak), Arc::clone(&done));
        thread::spawn(move || {
            while !done.load(Ordering::Relaxed)
                && let Some(bytes) = resident_bytes(pid)
            {
                peak.fetch_max(bytes, Ordering::Relaxed);
                thread::sleep(Duration::from_millis(10));
            }
        })
    };
    control.type_in(
        tab,
        "yes 0123456789012345678901234567890123456789012345678 | head -c 104857600; \
         echo mark-$((6*7))-er\r",
    );
    reading.frames_until(tab, "mark-42-er", Duration::from_secs(120));
    done.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    let grew = peak.load(Ordering::Relaxed).saturating_sub(before);
    assert!(
        grew < 32 << 20,
        "gisd grew {} MB while a client read nothing",
        grew >> 20
    );

    stalled.resume();
    let next = |what| stalled.next(Duration::from_secs(30), what).1;
    let mut screens = 0;
    let mut output_between = 0;
    while screens < 2 {
        match next("a second screen") {
            Incoming::Message(DaemonMessage::Screen { tab: of }) if of == tab => {
                screens += 1;
                assert!(
                    matches!(next("the screen's frame"), Incoming::Frame(frame) if frame.tab == tab),
                    "screen is followed by its frame"
                );
            }
            Incoming::Frame(frame) if frame.tab == tab && screens == 1 => output_between += 1,
            _ => {}
        }
    }
    assert!(output_between > 0, "no output came between the two screens");
}

/// Waits up to 3 s for `gisd`'s threads and descriptors to be back at
/// `before` or under.
fn counts_return_to(pid: u32, before: (i32, usize)) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let now = (threads(pid), descriptors(pid));
        if now.0 <= before.0 && now.1 <= before.1 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "threads and descriptors {now:?}, {before:?} before the clients, 3 s after they closed"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn input_a_tab_does_not_read_does_not_grow_gisd() {
    let mut gisd = Gisd::start("typed");
    let mut conn = gisd.connect();
    let tab = gisd.new_tab(&mut conn);
    conn.attach(tab);
    conn.type_in(tab, "stty raw -echo; echo raw-$((1+1)); sleep 60\r");
    conn.frames_until(tab, "raw-2", WAIT);

    let pid = gisd.pid();
    let before = resident_bytes(pid).unwrap();
    let frame = Frame {
        tab,
        bytes: vec![b'x'; 1 << 20],
    };
    let mut peak = before;
    for _ in 0..200 {
        frame.write_to(&mut &conn.stream).unwrap();
        peak = peak.max(resident_bytes(pid).unwrap());
    }
    let answered = conn.ask(|id| ClientMessage::GetTree { id });
    assert!(matches!(answered, Outcome::Ok(_)), "{answered:?}");
    peak = peak.max(resident_bytes(pid).unwrap());
    let grew = peak.saturating_sub(before);
    assert!(
        grew < 32 << 20,
        "gisd grew {} MB while 200 MB was typed into a tab that reads nothing",
        grew >> 20
    );
}

#[test]
fn a_query_behind_stuck_input_leaves_nothing_behind() {
    let mut gisd = Gisd::start("stuck");
    let mut control = gisd.connect();
    let tab = gisd.new_tab(&mut control);
    let warm = gisd.connect();
    warm.attach(tab);
    warm.type_in(tab, "echo warm-$((1+1))\r");
    warm.frames_until(tab, "warm-2", WAIT);
    drop(warm);
    thread::sleep(Duration::from_millis(300));
    let before = (threads(gisd.pid()), descriptors(gisd.pid()));

    let clients: Vec<Conn> = (0..3).map(|_| gisd.connect()).collect();
    for client in &clients {
        client.attach(tab);
    }
    clients[0].type_in(
        tab,
        "stty raw -echo; echo raw-$((1+1)); sleep 1; printf '\\033[6n'; echo after-$((2+3)); sleep 30\r",
    );
    clients[0].frames_until(tab, "raw-2", WAIT);
    for client in &clients {
        client.type_in(tab, &"x".repeat(4096));
    }
    // The shell prints the query 1 s after raw-2.
    thread::sleep(Duration::from_secs(2));

    drop(clients);
    counts_return_to(gisd.pid(), before);
}

#[test]
fn criterion_2_sizes_and_rows_are_held_to_1000() {
    // Past this `gisd` is stopped at once: unbounded, it takes gigabytes.
    const LIMIT: u64 = 64 << 20;
    let mut gisd = Gisd::start("bounds");
    let mut conn = gisd.connect();
    let tab = gisd.new_tab(&mut conn);
    conn.attach(tab);
    conn.type_in(tab, "seq 1 1100; echo seq-$((1+1))-done\r");
    conn.frames_until(tab, "seq-2-done", WAIT);

    let pid = gisd.pid();
    let before = resident_bytes(pid).unwrap();
    let peak = Arc::new(AtomicU64::new(before));
    let done = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, done) = (Arc::clone(&peak), Arc::clone(&done));
        thread::spawn(move || {
            while !done.load(Ordering::Relaxed)
                && let Some(bytes) = resident_bytes(pid)
            {
                peak.fetch_max(bytes, Ordering::Relaxed);
                if bytes.saturating_sub(before) >= LIMIT {
                    eprintln!("gisd grew {} MB; stopping it", (bytes - before) >> 20);
                    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
        })
    };

    conn.send(ClientMessage::Rows {
        id: 900,
        tab,
        from: 0,
        count: u64::MAX,
    });
    let deadline = Instant::now() + WAIT;
    let (count, history) = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let (
            _,
            Incoming::Message(DaemonMessage::Rows {
                id: 900,
                count,
                history,
                ..
            }),
        ) = conn.next(left, "rows")
        {
            break (count, history);
        }
    };
    assert_eq!(count, 1000, "history {history}");

    for (asked, size) in [(u16::MAX, "1000x1000"), (0, "1x1"), (u16::MAX, "1000x1000")] {
        conn.send(ClientMessage::Attach {
            tab,
            cols: asked,
            rows: asked,
        });
        conn.send(ClientMessage::Resize {
            tab,
            cols: asked,
            rows: asked,
        });
        conn.type_in(tab, "echo s-$(stty size | tr ' ' x)-e\r");
        conn.frames_until(tab, &format!("s-{size}-e"), WAIT);
    }

    done.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    let grew = peak.load(Ordering::Relaxed).saturating_sub(before);
    assert!(
        grew < LIMIT,
        "gisd grew {} MB at 65,535 by 65,535",
        grew >> 20
    );
}

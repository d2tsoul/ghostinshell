use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};

use crate::Terminal;
use crate::process_cwd::process_cwd;
use crate::pty::{self, Pty};

/// What a session's reader thread sends: every `Output`, then `Exited` once.
/// A subscriber's queue also holds each `Read` that `Session::read_in_order`
/// put on it, among the output.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Output(Vec<u8>),
    Exited(u32),
    /// A read of the terminal for one subscriber: `head`, then `body` when
    /// there is one, kept apart so a large body is not copied into one
    /// buffer while the terminal is locked.
    Read {
        head: Vec<u8>,
        body: Option<Vec<u8>>,
    },
}

/// What `Session::read_in_order` reads: the `head` and `body` of a `Read`.
pub type Readout = (Vec<u8>, Option<Vec<u8>>);

/// One program on a PTY, the `Terminal` it draws into, and the one thread
/// that reads the PTY. `end` ends the program, reaps it and joins the
/// thread, whoever else holds the session; dropping it also closes both
/// PTY descriptors.
pub struct Session {
    pty: Arc<Mutex<Pty>>,
    terminal: Arc<Mutex<Terminal>>,
    input: PtyInput,
    /// Taken by the one `end` that runs, and held while it runs.
    reader: Mutex<Option<JoinHandle<()>>>,
    /// Dropped to stop the reader, which polls the other end; a byte
    /// written to it wakes the reader to write waiting input.
    stop: Mutex<Option<UnixStream>>,
    pid: u32,
    /// The file name of the program, the title until it sets one.
    program: String,
    subscribers: Arc<Mutex<Subscribers>>,
    status: Arc<OnceLock<u32>>,
}

/// How many output chunks, each at most 64 KB, a subscriber's queue holds
/// before the subscriber is dropped: at most 4 MB.
const QUEUE: usize = 64;

/// How many typed bytes wait for a program that reads no input. Bytes typed
/// while that many wait are dropped: the program gets the bytes typed first,
/// in order, and loses the later ones.
const INPUT_LIMIT: usize = 4 << 20;

/// A subscription's id, the screen, the queue after it and the exit status.
pub type Subscribed = (u64, Vec<u8>, Receiver<SessionEvent>, Arc<OnceLock<u32>>);

/// The queues of everyone subscribed to a session's output.
#[derive(Default)]
struct Subscribers {
    next: u64,
    senders: Vec<(u64, SyncSender<SessionEvent>)>,
    /// Set when the reader has ended: the exit status, if the program was reaped.
    ended: Option<Option<u32>>,
}

impl Session {
    pub fn spawn(
        program: impl AsRef<OsStr>,
        args: &[impl AsRef<OsStr>],
        cwd: &Path,
        env: &[(impl AsRef<OsStr>, impl AsRef<OsStr>)],
        cols: u16,
        rows: u16,
        scrollback_limit: usize,
    ) -> io::Result<(Self, Receiver<SessionEvent>)> {
        let name = Path::new(program.as_ref())
            .file_name()
            .unwrap_or(program.as_ref())
            .to_string_lossy()
            .into_owned();
        let mut terminal = Terminal::new(cols, rows, scrollback_limit).map_err(io::Error::other)?;
        let pty = Pty::spawn(program, args, cwd, env, cols, rows)?;
        let pid = pty.pid();
        let input = PtyInput(Arc::new(Mutex::new(Input {
            writer: pty.writer()?,
            waiting: VecDeque::new(),
        })));
        terminal
            .set_pty_writer(input.clone())
            .map_err(io::Error::other)?;
        let output = pty.reader()?;
        let master = pty.master_fd()?;
        set_nonblocking(master)?;
        let (stop, stopped) = UnixStream::pair()?;
        stop.set_nonblocking(true)?;
        stopped.set_nonblocking(true)?;

        let pty = Arc::new(Mutex::new(pty));
        let terminal = Arc::new(Mutex::new(terminal));
        let (events, receiver) = channel();
        let subscribers = Arc::new(Mutex::new(Subscribers::default()));
        let status = Arc::new(OnceLock::new());
        let reader = {
            let shared = Shared {
                terminal: Arc::clone(&terminal),
                pty: Arc::clone(&pty),
                subscribers: Arc::clone(&subscribers),
                status: Arc::clone(&status),
                input: input.clone(),
            };
            thread::Builder::new()
                .name(format!("gis-term-reader-{pid}"))
                .spawn(move || read_until_exit(output, master, &stopped, pid, &shared, &events))?
        };
        let session = Self {
            pty,
            terminal,
            input,
            reader: Mutex::new(Some(reader)),
            stop: Mutex::new(Some(stop)),
            pid,
            program: name,
            subscribers,
            status,
        };
        Ok((session, receiver))
    }

    /// Writes typed input without waiting for the program to read it. What
    /// the PTY has no room for waits, up to `INPUT_LIMIT` bytes, and the
    /// reader thread writes it as the program reads; the rest is dropped,
    /// as is all input once the program has ended.
    pub fn write_input(&self, bytes: &[u8]) -> io::Result<()> {
        if lock(&self.subscribers).ended.is_some() {
            return Ok(());
        }
        let mut input = lock(&self.input.0);
        let idle = input.waiting.is_empty();
        let written = if idle {
            write_now(&mut input.writer, bytes)?
        } else {
            0
        };
        let room = INPUT_LIMIT.saturating_sub(input.waiting.len());
        let rest = &bytes[written..];
        input.waiting.extend(&rest[..rest.len().min(room)]);
        let wake = idle && !input.waiting.is_empty();
        drop(input);
        if wake && let Some(mut stop) = lock(&self.stop).as_ref() {
            // Full only when a wake is already pending.
            let _ = stop.write(&[0]);
        }
        Ok(())
    }

    /// The visible screen as bytes and a queue of every later `Output`,
    /// then `Exited`: taken under the terminal's lock, so the queue starts
    /// exactly where the screen ends. A subscriber whose queue is full is
    /// dropped and its queue hangs up; it subscribes again for a new screen.
    /// Also the exit status, set once the program is reaped and before any
    /// subscriber is told; it outlives the session and holds no descriptor,
    /// so a subscriber dropped for lagging learns the status after the
    /// session is gone. Fails once the reader has ended without reaping the
    /// program.
    pub fn subscribe(&self) -> io::Result<Subscribed> {
        let terminal = lock(&self.terminal);
        let screen = terminal.screen_bytes().map_err(io::Error::other)?;
        let (sender, events) = sync_channel(QUEUE);
        let mut subscribers = lock(&self.subscribers);
        subscribers.next += 1;
        let id = subscribers.next;
        match subscribers.ended {
            None => subscribers.senders.push((id, sender)),
            Some(Some(status)) => {
                let _ = sender.try_send(SessionEvent::Exited(status));
            }
            Some(None) => return Err(io::Error::other("the program ended unreaped")),
        }
        Ok((id, screen, events, Arc::clone(&self.status)))
    }

    pub fn unsubscribe(&self, id: u64) {
        lock(&self.subscribers)
            .senders
            .retain(|(each, _)| *each != id);
    }

    /// Runs `read` on the terminal under its lock and puts what it gives on
    /// subscriber `id`'s queue, after every `Output` the terminal took before
    /// it and before any it takes after. Gives the readout back when `id` is
    /// not subscribed or its queue is full; a full queue drops the
    /// subscriber, as output does.
    pub fn read_in_order(
        &self,
        id: u64,
        read: impl FnOnce(&Terminal) -> Readout,
    ) -> Result<(), Readout> {
        let terminal = lock(&self.terminal);
        let (head, body) = read(&terminal);
        let mut subscribers = lock(&self.subscribers);
        let Some(at) = subscribers.senders.iter().position(|(each, _)| *each == id) else {
            return Err((head, body));
        };
        match subscribers.senders[at]
            .1
            .try_send(SessionEvent::Read { head, body })
        {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(event) | TrySendError::Disconnected(event)) => {
                subscribers.senders.remove(at);
                match event {
                    SessionEvent::Read { head, body } => Err((head, body)),
                    _ => unreachable!("the event sent is a read"),
                }
            }
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        lock(&self.terminal)
            .resize(cols, rows)
            .map_err(io::Error::other)?;
        lock(&self.pty).resize(cols, rows)
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The working directory: the shell's last OSC 7, else that of the job
    /// in the foreground, else the shell's own. Read by pid only under the
    /// PTY's lock while the shell is unreaped, so its pid is still its own.
    pub fn cwd(&self) -> Option<PathBuf> {
        if let Some(path) = lock(&self.terminal).pwd() {
            return Some(path);
        }
        let pty = lock(&self.pty);
        if pty.exit_status().is_some() {
            return None;
        }
        pty.foreground_pid()
            .and_then(process_cwd)
            .or_else(|| process_cwd(self.pid))
    }

    /// The title the program last set, else the program's file name.
    pub fn title(&self) -> String {
        lock(&self.terminal)
            .title()
            .unwrap_or_else(|| self.program.clone())
    }

    /// The program's exit code once it has exited and been reaped.
    pub fn exit_status(&self) -> Option<u32> {
        lock(&self.pty).exit_status()
    }

    /// The terminal, locked: the reader thread waits while it is held.
    pub fn terminal(&self) -> MutexGuard<'_, Terminal> {
        lock(&self.terminal)
    }

    /// Ends the program within its grace period, reaps it and joins the
    /// reader, however many others hold this session. It runs once: a call
    /// racing it returns when it has. Afterwards `subscribe` gives `Exited`
    /// at once, input is dropped, and the screen and scrollback stay. It
    /// deadlocks if the caller holds `terminal()`: the reader it joins
    /// waits for that lock.
    pub fn end(&self) {
        let mut reader = lock(&self.reader);
        let Some(running) = reader.take() else {
            return;
        };
        pty::end(self.pid, |signal| lock(&self.pty).signal(signal));
        // The child has exited or been killed, but a process it started can
        // still hold the PTY open, so the reader may never see the end of
        // its output. Waking it ends its read; it then reaps the child.
        drop(lock(&self.stop).take());
        let _ = running.join();
    }

    pub fn close(self) {}
}

impl Drop for Session {
    fn drop(&mut self) {
        self.end();
    }
}

/// The PTY's input, shared by `write_input`, the reader thread and the
/// terminal's answers to queries. The master is non-blocking, so no write
/// here waits for the program, and the lock is held only while writing what
/// the PTY takes at once.
#[derive(Clone)]
struct PtyInput(Arc<Mutex<Input>>);

struct Input {
    writer: Box<dyn Write + Send>,
    /// Typed bytes the PTY had no room for yet, at most `INPUT_LIMIT`.
    waiting: VecDeque<u8>,
}

impl Input {
    /// Writes the waiting input the PTY has room for. Input for a program
    /// whose PTY fails is dropped.
    fn write_waiting(&mut self) {
        loop {
            let (front, _) = self.waiting.as_slices();
            match write_now(&mut self.writer, front) {
                Ok(0) => break,
                Ok(n) => drop(self.waiting.drain(..n)),
                Err(_) => self.waiting.clear(),
            }
        }
        if self.waiting.is_empty() {
            self.waiting = VecDeque::new();
        }
    }
}

/// The terminal's answers to queries, written while the reader thread holds
/// the terminal, so they never wait: they go ahead of typed input that
/// waits, and what of an answer the PTY has no room for is dropped. A
/// program that leaves its input unread while it asks gets no answer.
impl Write for PtyInput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        write_now(&mut lock(&self.0).writer, bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What the reader thread shares with its `Session`.
struct Shared {
    terminal: Arc<Mutex<Terminal>>,
    pty: Arc<Mutex<Pty>>,
    subscribers: Arc<Mutex<Subscribers>>,
    status: Arc<OnceLock<u32>>,
    input: PtyInput,
}

/// Reads `output` into the terminal and to every subscriber, and writes
/// waiting input as the PTY has room, until the output ends or `stop`'s
/// other end is dropped; then reaps the child.
fn read_until_exit(
    mut output: Box<dyn Read + Send>,
    master: RawFd,
    stop: &UnixStream,
    pid: u32,
    shared: &Shared,
    events: &Sender<SessionEvent>,
) {
    let mut buffer = vec![0; 65_536];
    let mut fds = [master, stop.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        let waiting = !lock(&shared.input.0).waiting.is_empty();
        fds[0].events = if waiting {
            libc::POLLIN | libc::POLLOUT
        } else {
            libc::POLLIN
        };
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[1].revents != 0 && !woken(stop) {
            break;
        }
        if fds[0].revents & libc::POLLOUT != 0 {
            lock(&shared.input.0).write_waiting();
        }
        if fds[0].revents & !libc::POLLOUT == 0 {
            continue;
        }
        match output.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                let bytes = &buffer[..n];
                let mut terminal = lock(&shared.terminal);
                terminal.write(bytes);
                lock(&shared.subscribers).senders.retain(|(_, sender)| {
                    sender
                        .try_send(SessionEvent::Output(bytes.to_vec()))
                        .is_ok()
                });
                drop(terminal);
                let _ = events.send(SessionEvent::Output(bytes.to_vec()));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(_) => break,
        }
    }
    pty::wait_for_exit(pid);
    let status = lock(&shared.pty).reap().ok();
    if let Some(status) = status {
        let _ = shared.status.set(status);
    }
    let mut subscribers = lock(&shared.subscribers);
    subscribers.ended = Some(status);
    for (_, sender) in subscribers.senders.drain(..) {
        if let Some(status) = status {
            let _ = sender.try_send(SessionEvent::Exited(status));
        }
    }
    drop(subscribers);
    if let Some(status) = status {
        let _ = events.send(SessionEvent::Exited(status));
    }
}

/// Writes as much of `bytes` as the PTY takes now and says how much.
fn write_now(writer: &mut impl Write, bytes: &[u8]) -> io::Result<usize> {
    let mut written = 0;
    while written < bytes.len() {
        match writer.write(&bytes[written..]) {
            Ok(0) => break,
            Ok(n) => written += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    Ok(written)
}

/// Reads the wake bytes on `stop`: true when woken, false when its other
/// end is gone.
fn woken(mut stop: &UnixStream) -> bool {
    let mut bytes = [0; 64];
    loop {
        match stop.read(&mut bytes) {
            Ok(0) => return false,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return true,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// Sets `O_NONBLOCK` on `fd`'s open file, which the PTY's reader and writer
/// share: portable-pty duplicates them from the master.
fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: F_GETFL reads the flags of `fd`, which the `Pty` keeps open
    // while the session lives, and touches no memory of ours.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: F_SETFL on that same open descriptor sets its status flags
    // only; it takes an int and touches no memory of ours.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{Session, SessionEvent};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{Receiver, TryRecvError, channel};
    use std::time::{Duration, Instant};

    const LIMIT: usize = 10_485_760;

    /// A new empty folder for a shell's `ZDOTDIR` and `HOME`, removed on drop.
    struct Home(PathBuf);

    impl Home {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "gis-term-session-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn login_shell(
        home: &Home,
        extra: &[(&str, &str)],
        cols: u16,
        rows: u16,
    ) -> (Session, Receiver<SessionEvent>) {
        let dir = home.0.to_str().unwrap();
        let mut env = vec![("ZDOTDIR", dir), ("HOME", dir)];
        env.extend_from_slice(extra);
        Session::spawn("/bin/zsh", &["-l"], &home.0, &env, cols, rows, LIMIT).unwrap()
    }

    /// Output until `done` holds for all of it, for at most 10 seconds.
    fn read_until(events: &Receiver<SessionEvent>, done: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut output = Vec::new();
        loop {
            let text = String::from_utf8_lossy(&output).into_owned();
            if done(&text) {
                return text;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(left) {
                Ok(SessionEvent::Output(bytes)) => output.extend(bytes),
                Ok(SessionEvent::Read { .. }) => {}
                Ok(SessionEvent::Exited(status)) => panic!("exited with {status}: {text:?}"),
                Err(error) => panic!("{error} after 10 s: {text:?}"),
            }
        }
    }

    fn read_until_contains(events: &Receiver<SessionEvent>, needle: &str) -> String {
        read_until(events, |text| text.contains(needle))
    }

    /// The number printed right after `marker`, once a line ends after it.
    fn number_after(text: &str, marker: &str) -> Option<i32> {
        text.match_indices(marker).find_map(|(at, _)| {
            let rest = &text[at + marker.len()..];
            let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            rest[digits..]
                .starts_with('\r')
                .then(|| rest[..digits].parse().ok())?
        })
    }

    /// Polls `cwd` until it is `expected`, for at most 5 seconds, and returns
    /// the output read meanwhile.
    fn wait_for_cwd(session: &Session, events: &Receiver<SessionEvent>, expected: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        loop {
            while let Ok(event) = events.try_recv() {
                match event {
                    SessionEvent::Output(bytes) => output.extend(bytes),
                    SessionEvent::Read { .. } => {}
                    SessionEvent::Exited(status) => panic!("exited with {status}"),
                }
            }
            let cwd = session.cwd();
            if cwd.as_deref() == Some(Path::new(expected)) {
                return String::from_utf8_lossy(&output).into_owned();
            }
            assert!(
                Instant::now() < deadline,
                "cwd is {cwd:?}, not {expected:?}, after 5 s: {:?}",
                String::from_utf8_lossy(&output)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn cwd_is_the_path_of_the_last_osc_7() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session
            .write_input(b"printf '\\e]7;file://localhost/tmp/gis%%20osc\\a'\r")
            .unwrap();
        wait_for_cwd(&session, &events, "/tmp/gis osc");
    }

    #[test]
    fn cwd_without_osc_7_is_the_shells_directory() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session.write_input(b"cd /usr\r").unwrap();
        wait_for_cwd(&session, &events, "/usr");
        assert_eq!(session.terminal().pwd(), None, "the shell sent an OSC 7");
    }

    #[test]
    fn cwd_is_the_foreground_jobs_directory_while_it_runs() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session.write_input(b"cd /usr\r").unwrap();
        wait_for_cwd(&session, &events, "/usr");

        session
            .write_input(b"(cd /usr/bin && exec sleep 3); echo $((1+2))-ended\r")
            .unwrap();
        let output = wait_for_cwd(&session, &events, "/usr/bin");
        assert!(!output.contains("3-ended"), "{output:?}");
        read_until_contains(&events, "3-ended");
        assert_eq!(session.cwd().as_deref(), Some(Path::new("/usr")));
    }

    #[test]
    fn cwd_after_an_empty_osc_7_is_the_shells_directory() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session
            .write_input(b"printf '\\e]7;file://localhost/tmp\\a'\r")
            .unwrap();
        wait_for_cwd(&session, &events, "/tmp");
        session
            .write_input(b"cd /usr; printf '\\e]7;\\a'\r")
            .unwrap();
        wait_for_cwd(&session, &events, "/usr");
    }

    #[test]
    fn login_shell_sees_the_tab_and_terminal_variables() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[("GIS_TAB_ID", "7")], 80, 24);
        session
            .write_input(b"echo $GIS_TAB_ID $TERM $COLORTERM $TERM_PROGRAM; [[ -o login ]] && echo $((40+2))-login\r")
            .unwrap();
        let output = read_until(&events, |text| {
            text.contains("7 xterm-256color truecolor ghostinshell") && text.contains("42-login")
        });
        assert!(output.contains("42-login"));

        let screen = session.terminal().screen_bytes().unwrap();
        let screen = String::from_utf8_lossy(&screen);
        assert!(
            screen.contains("7 xterm-256color truecolor ghostinshell"),
            "{screen:?}"
        );
        assert!(screen.contains("42-login"), "{screen:?}");
    }

    #[test]
    fn title_is_the_programs_file_name_until_it_sets_one() {
        let home = Home::new();
        let (session, _events) = login_shell(&home, &[], 80, 24);
        assert_eq!(session.title(), "zsh");
    }

    #[test]
    fn pid_is_the_shells() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session.write_input(b"echo $$\r").unwrap();
        read_until_contains(&events, &format!("\n{}\r", session.pid()));
    }

    #[test]
    fn resize_reaches_the_shell() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session.resize(100, 30).unwrap();
        session.write_input(b"stty size\r").unwrap();
        read_until_contains(&events, "30 100");
    }

    #[test]
    fn terminal_answers_the_cursor_query_through_the_pty() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session
            .write_input(b"printf '\\e[6n'; read -s -t 2 -d R && echo $((40+3))-answered\r")
            .unwrap();
        read_until_contains(&events, "43-answered");
    }

    #[test]
    fn exit_status_arrives_as_the_last_event() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session.write_input(b"exit 3\r").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(left) {
                Ok(SessionEvent::Output(_) | SessionEvent::Read { .. }) => {}
                Ok(SessionEvent::Exited(status)) => break status,
                Err(error) => panic!("no exit within 5 s: {error}"),
            }
        };
        assert_eq!(status, 3);
        assert_eq!(session.exit_status(), Some(3));
    }

    #[test]
    fn close_ends_a_shell_running_a_job_and_frees_its_thread() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session
            .write_input(b"nohup sleep 60 &\recho bg=$!\r")
            .unwrap();
        let output = read_until(&events, |text| number_after(text, "bg=").is_some());
        let _background = KillOnDrop(number_after(&output, "bg=").unwrap());
        session
            .write_input(b"echo $((1+1))-sleeping; sleep 60\r")
            .unwrap();
        read_until_contains(&events, "2-sleeping");
        std::thread::sleep(Duration::from_millis(200));

        close_within_2_seconds(session, &events);
    }

    #[test]
    fn close_kills_a_shell_that_ignores_sighup() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        // The foreground `sleep 60` inherits the ignored SIGHUP and outlives
        // the shell, so it is killed by the pid it prints.
        session
            .write_input(b"trap '' HUP; sh -c 'echo fg=$$; exec sleep 60'\r")
            .unwrap();
        let output = read_until(&events, |text| number_after(text, "fg=").is_some());
        let _sleep = KillOnDrop(number_after(&output, "fg=").unwrap());
        std::thread::sleep(Duration::from_millis(200));

        close_within_2_seconds(session, &events);
    }

    #[test]
    fn a_subscriber_gets_the_screen_then_the_output_after_it() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session.write_input(b"echo $((20+1))-before\r").unwrap();
        read_until_contains(&events, "21-before");
        let (_, screen, subscribed, _) = session.subscribe().unwrap();
        assert!(String::from_utf8_lossy(&screen).contains("21-before"));

        session.write_input(b"echo $((20+2))-after\r").unwrap();
        let after = read_until_contains(&subscribed, "22-after");
        assert!(!after.contains("21-before"), "{after:?}");
    }

    #[test]
    fn a_full_subscriber_is_dropped_and_the_shell_runs_on() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        let (_, _, stalled, _) = session.subscribe().unwrap();
        session
            .write_input(b"yes 0123456789012345678901234567890123456789012345678 | head -c 8388608; echo $((40+4))-done\r")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut tail = Vec::new();
        while !String::from_utf8_lossy(&tail).contains("44-done") {
            let left = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(left) {
                Ok(SessionEvent::Output(bytes)) => {
                    tail.drain(..tail.len().saturating_sub(64));
                    tail.extend(bytes);
                }
                other => panic!("no 44-done within 30 s: {other:?}"),
            }
        }

        let queued = stalled.try_iter().count();
        assert!(queued <= super::QUEUE, "{queued} chunks queued");
        assert_eq!(stalled.try_recv(), Err(TryRecvError::Disconnected));
    }

    #[test]
    fn a_subscriber_after_the_exit_gets_the_status() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session.write_input(b"exit 4\r").unwrap();
        while let Ok(event) = events.recv_timeout(Duration::from_secs(5)) {
            if let SessionEvent::Exited(status) = event {
                assert_eq!(status, 4);
                break;
            }
        }
        let (_, _, subscribed, _) = session.subscribe().unwrap();
        assert_eq!(subscribed.try_recv(), Ok(SessionEvent::Exited(4)));
        assert_eq!(subscribed.try_recv(), Err(TryRecvError::Disconnected));
    }

    #[test]
    fn the_exit_status_is_set_before_exited_and_outlives_the_session() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        let (_, _, subscribed, status) = session.subscribe().unwrap();
        assert_eq!(status.get(), None, "set while the shell runs");
        session.write_input(b"exit 5\r").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match subscribed.recv_timeout(left) {
                Ok(SessionEvent::Output(_) | SessionEvent::Read { .. }) => {}
                Ok(SessionEvent::Exited(exited)) => {
                    assert_eq!((exited, status.get()), (5, Some(&5)));
                    break;
                }
                Err(error) => panic!("no exit within 10 s: {error}"),
            }
        }
        drop((session, events, subscribed));
        assert_eq!(status.get(), Some(&5));
        assert_eq!(
            Arc::strong_count(&status),
            1,
            "only the subscriber holds it"
        );
    }

    /// Each read, the screen, is the screen of a terminal fed the screen
    /// subscribed with and every `Output` queued before it. A subscriber
    /// dropped for lagging subscribes again, as `gisd` does.
    #[test]
    fn a_read_in_order_comes_after_exactly_the_output_it_read() {
        let home = Home::new();
        let (session, _events) = login_shell(&home, &[], 80, 24);
        let screen = |terminal: &crate::Terminal| (terminal.screen_bytes().unwrap(), None);
        let mirror = |screen: &[u8]| {
            let mut mirror = crate::Terminal::new(80, 24, 0).unwrap();
            mirror.write(screen);
            mirror
        };
        let (mut id, shown, mut subscribed, _) = session.subscribe().unwrap();
        let mut shown = mirror(&shown);
        session
            .write_input(b"seq 1 30000; echo $((50+5))-done\r")
            .unwrap();
        let (deadline, mut reads) = (Instant::now() + Duration::from_secs(10), 0);
        while !String::from_utf8_lossy(&shown.screen_bytes().unwrap()).contains("55-done") {
            if session.read_in_order(id, screen).is_err() {
                let (again, screen, queue, _) = session.subscribe().unwrap();
                (id, shown, subscribed) = (again, mirror(&screen), queue);
                continue;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            loop {
                match subscribed.recv_timeout(left) {
                    Ok(SessionEvent::Output(bytes)) => shown.write(&bytes),
                    Ok(SessionEvent::Read { head, body }) => {
                        let read = mirror(&head).screen_bytes().unwrap();
                        let expected = shown.screen_bytes().unwrap();
                        assert_eq!(
                            (String::from_utf8_lossy(&read), body),
                            (String::from_utf8_lossy(&expected), None)
                        );
                        reads += 1;
                        break;
                    }
                    other => panic!("no read within 10 s: {other:?}"),
                }
            }
        }
        assert!(reads > 1, "{reads} reads");
    }

    #[test]
    fn a_read_for_no_subscriber_or_a_full_one_is_given_back() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        let read = |_: &crate::Terminal| (b"head".to_vec(), Some(b"body".to_vec()));
        let given_back = Err((b"head".to_vec(), Some(b"body".to_vec())));
        assert_eq!(session.read_in_order(7, read), given_back);

        session.write_input(b"echo $((60+6))-idle\r").unwrap();
        read_until_contains(&events, "66-idle");
        let (id, _, stalled, _) = session.subscribe().unwrap();
        let queued = (0..=super::QUEUE)
            .take_while(|_| session.read_in_order(id, read).is_ok())
            .count();
        assert!(queued <= super::QUEUE, "{queued} reads queued");
        assert_eq!(stalled.try_iter().count(), super::QUEUE);
        assert_eq!(stalled.try_recv(), Err(TryRecvError::Disconnected));
        assert_eq!(session.read_in_order(id, read), given_back);
    }

    #[test]
    fn end_ends_the_shell_whoever_else_holds_the_session() {
        let home = Home::new();
        let (session, events) = login_shell(&home, &[], 80, 24);
        session.write_input(b"echo $((30+3))-ready\r").unwrap();
        read_until_contains(&events, "33-ready");
        let session = Arc::new(session);
        let (_, _, attached, _) = session.subscribe().unwrap();
        let pid = session.pid() as libc::pid_t;

        let started = Instant::now();
        let (ended, done) = channel();
        for _ in 0..3 {
            let (session, ended) = (Arc::clone(&session), ended.clone());
            std::thread::spawn(move || {
                session.end();
                let _ = ended.send(());
            });
        }
        for _ in 0..3 {
            let left = Duration::from_secs(2).saturating_sub(started.elapsed());
            assert_eq!(
                done.recv_timeout(left),
                Ok(()),
                "end did not return within 2 s while others held the session"
            );
        }
        let alive = unsafe { libc::kill(pid, 0) };
        let error = std::io::Error::last_os_error().raw_os_error();
        assert_eq!(
            (alive, error),
            (-1, Some(libc::ESRCH)),
            "shell {pid} not reaped"
        );

        let exited = attached
            .try_iter()
            .find(|event| matches!(event, SessionEvent::Exited(_)));
        assert!(exited.is_some(), "the attached subscriber got no Exited");
        let (_, _, later, _) = session.subscribe().unwrap();
        assert!(matches!(later.try_recv(), Ok(SessionEvent::Exited(_))));
        session.write_input(b"echo gone\r").unwrap();
        let _ = session.resize(100, 30);
        let _ = session.cwd();
        let screen = session.terminal().screen_bytes().unwrap();
        assert!(String::from_utf8_lossy(&screen).contains("33-ready"));
    }

    /// Writes `bytes` as input on a thread of its own and checks that
    /// `write_input` returned within 1 second.
    fn write_input_within_1_second(session: &Arc<Session>, bytes: Vec<u8>) {
        let (written, done) = channel();
        let writer = Arc::clone(session);
        std::thread::spawn(move || {
            let _ = written.send(writer.write_input(&bytes).is_ok());
        });
        assert_eq!(
            done.recv_timeout(Duration::from_secs(1)),
            Ok(true),
            "write_input to a program that reads nothing did not return within 1 s"
        );
    }

    /// A shell in raw mode, without echo, that reads no input until `then`.
    fn not_reading(home: &Home, then: &str) -> (Arc<Session>, Receiver<SessionEvent>) {
        let (session, events) = login_shell(home, &[], 80, 24);
        session
            .write_input(format!("stty raw -echo; echo raw-$((1+1)); {then}\r").as_bytes())
            .unwrap();
        read_until_contains(&events, "raw-2");
        (Arc::new(session), events)
    }

    #[test]
    fn a_query_while_typed_input_waits_stalls_no_output() {
        let home = Home::new();
        let (session, events) = not_reading(
            &home,
            "sleep 2; printf '\\033[6n'; echo after-$((2+3)); sleep 30",
        );
        write_input_within_1_second(&session, vec![b'x'; 65_536]);
        read_until_contains(&events, "after-5");
        assert!(
            session.subscribe().is_ok(),
            "the terminal's lock is free again"
        );
    }

    #[test]
    fn typed_input_waits_and_arrives_in_order() {
        const READ: usize = 1 << 20;
        let home = Home::new();
        let typed = home.0.join("typed");
        let (session, events) = not_reading(
            &home,
            &format!(
                "sleep 2; head -c {READ} > {}; echo got-$((3+4))",
                typed.display()
            ),
        );
        let bytes: Vec<u8> = (b'a'..=b'z').cycle().take(8 << 20).collect();
        write_input_within_1_second(&session, bytes.clone());

        read_until_contains(&events, "got-7");
        let read = std::fs::read(&typed).unwrap();
        assert!(
            read == bytes[..READ],
            "the program read {} bytes, not the first {READ} typed",
            read.len()
        );
    }

    /// Kills a process the shell left behind when the test ends.
    struct KillOnDrop(libc::pid_t);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    /// Closes `session` on a helper thread and checks that `close` returned
    /// within 2 seconds, the shell was reaped and the reader thread ended.
    fn close_within_2_seconds(session: Session, events: &Receiver<SessionEvent>) {
        let pid = session.pid() as libc::pid_t;
        let started = Instant::now();
        let (closed, done) = channel();
        std::thread::spawn(move || {
            session.close();
            let _ = closed.send(());
        });
        let returned = done.recv_timeout(Duration::from_secs(2));
        let took = started.elapsed();
        assert_eq!(returned, Ok(()), "close took over 2 s");

        let alive = unsafe { libc::kill(pid, 0) };
        let error = std::io::Error::last_os_error().raw_os_error();
        assert_eq!(
            (alive, error),
            (-1, Some(libc::ESRCH)),
            "shell {pid} not reaped"
        );

        while events.try_recv().is_ok() {}
        assert_eq!(
            events.try_recv(),
            Err(TryRecvError::Disconnected),
            "the reader thread still holds its sender after close ({took:?})"
        );
    }
}

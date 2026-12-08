use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use crate::Terminal;
use crate::process_cwd::process_cwd;
use crate::pty::{self, Pty};

/// What a session's reader thread sends: every `Output`, then `Exited` once.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Output(Vec<u8>),
    Exited(u32),
}

/// One program on a PTY, the `Terminal` it draws into, and the one thread
/// that reads the PTY. Closing or dropping it ends the program, reaps it,
/// joins the thread and closes both PTY descriptors.
pub struct Session {
    pty: Arc<Mutex<Pty>>,
    terminal: Arc<Mutex<Terminal>>,
    input: PtyInput,
    reader: Option<JoinHandle<()>>,
    /// Dropped to stop the reader, which polls the other end.
    stop: Option<UnixStream>,
    pid: u32,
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
        let mut terminal = Terminal::new(cols, rows, scrollback_limit).map_err(io::Error::other)?;
        let pty = Pty::spawn(program, args, cwd, env, cols, rows)?;
        let pid = pty.pid();
        let input = PtyInput(Arc::new(Mutex::new(pty.writer()?)));
        terminal
            .set_pty_writer(input.clone())
            .map_err(io::Error::other)?;
        let output = pty.reader()?;
        let master = pty.master_fd()?;
        let (stop, stopped) = UnixStream::pair()?;

        let pty = Arc::new(Mutex::new(pty));
        let terminal = Arc::new(Mutex::new(terminal));
        let (events, receiver) = channel();
        let reader = {
            let pty = Arc::clone(&pty);
            let terminal = Arc::clone(&terminal);
            thread::Builder::new()
                .name(format!("gis-term-reader-{pid}"))
                .spawn(move || {
                    read_until_exit(output, master, &stopped, pid, &terminal, &pty, &events)
                })?
        };
        let session = Self {
            pty,
            terminal,
            input,
            reader: Some(reader),
            stop: Some(stop),
            pid,
        };
        Ok((session, receiver))
    }

    pub fn write_input(&self, bytes: &[u8]) -> io::Result<()> {
        lock(&self.input.0).write_all(bytes)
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
    /// in the foreground, else the shell's own.
    pub fn cwd(&self) -> Option<PathBuf> {
        if let Some(path) = lock(&self.terminal).pwd() {
            return Some(path);
        }
        let foreground = lock(&self.pty).foreground_pid();
        foreground
            .and_then(process_cwd)
            .or_else(|| process_cwd(self.pid))
    }

    /// The program's exit code once it has exited and been reaped.
    pub fn exit_status(&self) -> Option<u32> {
        lock(&self.pty).exit_status()
    }

    /// The terminal, locked: the reader thread waits while it is held.
    pub fn terminal(&self) -> MutexGuard<'_, Terminal> {
        lock(&self.terminal)
    }

    pub fn close(self) {}
}

impl Drop for Session {
    fn drop(&mut self) {
        pty::end(self.pid, |signal| lock(&self.pty).signal(signal));
        // The child has exited or been killed, but a process it started can
        // still hold the PTY open, so the reader may never see the end of
        // its output. Waking it ends its read; it then reaps the child.
        drop(self.stop.take());
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// The PTY's input, shared by `write_input` and the terminal's answers to
/// queries.
#[derive(Clone)]
struct PtyInput(Arc<Mutex<Box<dyn Write + Send>>>);

impl Write for PtyInput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        lock(&self.0).write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        lock(&self.0).flush()
    }
}

/// Reads `output` into the terminal until it ends or `stop`'s other end is
/// dropped, then reaps the child.
fn read_until_exit(
    mut output: Box<dyn Read + Send>,
    master: RawFd,
    stop: &UnixStream,
    pid: u32,
    terminal: &Mutex<Terminal>,
    pty: &Mutex<Pty>,
    events: &Sender<SessionEvent>,
) {
    let mut buffer = vec![0; 65_536];
    let mut fds = [master, stop.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[1].revents != 0 {
            break;
        }
        match output.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                lock(terminal).write(&buffer[..n]);
                let _ = events.send(SessionEvent::Output(buffer[..n].to_vec()));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    pty::wait_for_exit(pid);
    if let Ok(status) = lock(pty).reap() {
        let _ = events.send(SessionEvent::Exited(status));
    }
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{Session, SessionEvent};
    use std::path::{Path, PathBuf};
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
                Ok(SessionEvent::Output(_)) => {}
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

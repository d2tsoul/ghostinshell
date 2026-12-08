use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::path::Path;
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

/// macOS can give one PTY number to two opens of `/dev/ptmx` at the same
/// moment; the loser's open is retried ten times in the kernel and then
/// fails with errno -6 (EREDRIVEOPEN). This process opens one PTY at a time.
static OPENPTY: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// One program running on a PTY: the master side and the child.
pub struct Pty {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    pid: u32,
    exit_status: Option<u32>,
}

impl Pty {
    /// Starts `program` with `args` in `cwd`, with this process's variables,
    /// then `env`, then the terminal's own.
    pub fn spawn(
        program: impl AsRef<OsStr>,
        args: &[impl AsRef<OsStr>],
        cwd: &Path,
        env: &[(impl AsRef<OsStr>, impl AsRef<OsStr>)],
        cols: u16,
        rows: u16,
    ) -> io::Result<Self> {
        let pair = {
            let _one_at_a_time = OPENPTY.lock().unwrap_or_else(|e| e.into_inner());
            native_pty_system().openpty(size(cols, rows))
        }
        .map_err(io::Error::other)?;
        let mut command = CommandBuilder::new(program);
        command.args(args);
        command.cwd(cwd);
        for (key, value) in env {
            command.env(key, value);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "ghostinshell");
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(io::Error::other)?;
        let pid = child
            .process_id()
            .ok_or_else(|| io::Error::other("the child has no pid"))?;
        Ok(Self {
            master: pair.master,
            child,
            pid,
            exit_status: None,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The leader of the terminal's foreground process group: the shell at
    /// its prompt, else the job it is running.
    pub fn foreground_pid(&self) -> Option<u32> {
        let pid = self.master.process_group_leader()?;
        u32::try_from(pid).ok()
    }

    /// The master's descriptor, for `poll`; valid while this `Pty` lives.
    pub fn master_fd(&self) -> io::Result<RawFd> {
        self.master
            .as_raw_fd()
            .ok_or_else(|| io::Error::other("the master has no descriptor"))
    }

    pub fn reader(&self) -> io::Result<Box<dyn Read + Send>> {
        self.master.try_clone_reader().map_err(io::Error::other)
    }

    /// The PTY's input. There is one; a second call fails.
    pub fn writer(&self) -> io::Result<Box<dyn Write + Send>> {
        self.master.take_writer().map_err(io::Error::other)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.master
            .resize(size(cols, rows))
            .map_err(io::Error::other)
    }

    pub fn exit_status(&self) -> Option<u32> {
        self.exit_status
    }

    /// Sends `signal` to the child unless it has been reaped, so the pid is
    /// still the child's: reaping happens only under the lock that holds
    /// this `Pty`.
    pub fn signal(&self, signal: libc::c_int) {
        if self.exit_status.is_none() {
            unsafe { libc::kill(self.pid as libc::pid_t, signal) };
        }
    }

    /// Reaps the child, blocking until it exits, and keeps its status.
    pub fn reap(&mut self) -> io::Result<u32> {
        let status = self.child.wait()?.exit_code();
        self.exit_status = Some(status);
        Ok(status)
    }
}

/// A `Pty` dropped before its child was reaped, as when `Session::spawn`
/// fails after starting it, ends the child and reaps it.
impl Drop for Pty {
    fn drop(&mut self) {
        if self.exit_status.is_none() {
            end(self.pid, |signal| self.signal(signal));
            let _ = self.child.wait();
        }
    }
}

/// How long a program has to end itself after SIGHUP before SIGKILL.
const GRACE: Duration = Duration::from_millis(500);

/// Ends child `pid` within `GRACE` and a little, leaving it to be reaped.
/// SIGHUP first, so a shell can hang up its jobs and save its history; a
/// program can ignore SIGHUP but not SIGKILL. `signal` sends one signal
/// while the pid is still the child's.
pub(crate) fn end(pid: u32, signal: impl Fn(libc::c_int)) {
    signal(libc::SIGHUP);
    if !exited_within(pid, GRACE) {
        signal(libc::SIGKILL);
    }
}

/// Whether child `pid` exits within `limit`, leaving it to be reaped. A
/// child already reaped counts as exited.
fn exited_within(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        let exited = match result {
            0 => (unsafe { info.si_pid() }) != 0,
            _ => io::Error::last_os_error().kind() != io::ErrorKind::Interrupted,
        };
        if exited {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Blocks until child `pid` has exited, leaving it to be reaped.
pub(crate) fn wait_for_exit(pid: u32) {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

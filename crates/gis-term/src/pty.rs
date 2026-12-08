use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::Path;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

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
        let pair = native_pty_system()
            .openpty(size(cols, rows))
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

    /// Sends SIGHUP to the child unless it has been reaped, so the pid is
    /// still the child's.
    pub fn hang_up(&self) {
        if self.exit_status.is_none() {
            unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGHUP) };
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
/// fails after starting it, hangs up on the child and reaps it.
impl Drop for Pty {
    fn drop(&mut self) {
        if self.exit_status.is_none() {
            self.hang_up();
            let _ = self.child.wait();
        }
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

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use gis_core::tree::{TabKind, Tree};
use gis_proto::Client;
use serde_json::Map;

/// The budgets of `docs/ARCHITECTURE.md`, in MB of 1,048,576 bytes.
const BUDGETS: [(&str, f64); 3] = [
    ("app-idle", 150.0),
    ("gisd-idle", 30.0),
    ("terminal-full", 18.0),
];

const FULL_TERMINALS: usize = 10;
const OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
const SETTLED_MB: f64 = 1.0;
const SETTLE_INTERVAL: Duration = Duration::from_millis(500);

/// The size `gisd` makes a tab with, before any client attaches.
const MADE: (u16, u16) = (80, 24);

const ANSWERING: Duration = Duration::from_secs(10);
const WORKSPACE: Duration = Duration::from_secs(30);
const ATTACH: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(5);
const OUTPUT: Duration = Duration::from_secs(120);
const SETTLE: Duration = Duration::from_secs(30);

/// For a hang no deadline catches, such as a request `gisd` never answers:
/// the watchdog stops everything the soak started once every wait has had
/// its whole deadline, with a minute to spare for the requests and `ps`.
const WATCHDOG: Duration = Duration::from_secs(
    ANSWERING.as_secs()
        + WORKSPACE.as_secs()
        + ATTACH.as_secs()
        + IDLE.as_secs()
        + OUTPUT.as_secs()
        + SETTLE.as_secs()
        + 60,
);

/// The pids the soak started: `gisd` and the app, which are its children,
/// and the shells under its `gisd`. `stopped` is set once `stop` has run.
#[derive(Default)]
struct Started {
    gisd: Option<u32>,
    children: Vec<Child>,
    shells: Vec<u32>,
    stopped: bool,
}

/// Stops each recorded pid once, whoever calls first. It holds the record
/// until it is done, so a caller that finds `stopped`, or calls second,
/// goes on only once everything is stopped.
///
/// `gisd` is stopped first and stays unreaped, so its pid is not reused and
/// it reaps none of its children. A shell is killed only while its parent
/// is that `gisd`: such a pid is still the soak's shell, alive or a zombie,
/// and stays so until the kill, because only its stopped parent could reap
/// it. A shell that has already left `gisd`, reaped earlier or orphaned when
/// `gisd` died and so hung up by its closed PTY, is not signalled. Then the
/// children are killed and reaped.
fn stop(started: &Mutex<Started>) {
    let mut started = started.lock().unwrap_or_else(PoisonError::into_inner);
    let Started {
        gisd,
        children,
        shells,
        ..
    } = std::mem::take(&mut *started);
    started.stopped = true;
    for child in &children {
        signal(child.id(), libc::SIGSTOP);
    }
    for &pid in &shells {
        if gisd.is_some() && parent(pid) == gisd {
            signal(pid, libc::SIGKILL);
        }
    }
    for mut child in children {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// The parent pid of `pid`, as `ps -o ppid=` reads it, if `pid` exists.
fn parent(pid: u32) -> Option<u32> {
    let ps = Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&ps.stdout).trim().parse().ok()
}

fn signal(pid: u32, signal: libc::c_int) {
    unsafe { libc::kill(pid as libc::pid_t, signal) };
}

/// The soak's temporary folder and everything it started, all stopped and
/// removed on drop, so also when a step fails or panics.
struct Soak {
    dir: PathBuf,
    started: Arc<Mutex<Started>>,
    watchdog: Option<Sender<()>>,
}

impl Soak {
    fn new() -> Soak {
        let dir = std::env::temp_dir().join(format!("gis-soak-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("home")).unwrap();
        fs::write(dir.join("config.toml"), "[socket]\naccess = \"user\"\n").unwrap();
        let line = "0123456789".repeat(8)[..79].to_owned();
        fs::write(
            dir.join("home/.zshrc"),
            format!(
                "if [[ -e $ZDOTDIR/go ]]; then\n\
                 yes {line} | head -c {OUTPUT_BYTES}\n\
                 touch \"$ZDOTDIR/done-$GIS_TAB_ID\"\n\
                 fi\n"
            ),
        )
        .unwrap();

        let started = Arc::new(Mutex::new(Started::default()));
        let (watchdog, finished) = mpsc::channel::<()>();
        let record = Arc::clone(&started);
        thread::spawn(move || {
            if finished.recv_timeout(WATCHDOG) == Err(RecvTimeoutError::Timeout) {
                eprintln!("soak: the watchdog stops everything after {WATCHDOG:?}");
                stop(&record);
            }
        });
        Soak {
            dir,
            started,
            watchdog: Some(watchdog),
        }
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("run/gisd.sock")
    }

    fn home(&self) -> PathBuf {
        self.dir.join("home")
    }

    /// Starts `program` on the soak's socket, config and home, and records its pid.
    fn start(&self, program: &Path) -> u32 {
        let mut started = self.started.lock().unwrap();
        let child = Command::new(program)
            .env("GIS_SOCKET", self.socket())
            .env("GIS_CONFIG", self.dir.join("config.toml"))
            .env("HOME", self.home())
            .env("ZDOTDIR", self.home())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap_or_else(|err| panic!("cannot start {}: {err}", program.display()));
        let pid = child.id();
        started.children.push(child);
        pid
    }

    /// Starts `gisd` as `start` does, and records it as the parent of the
    /// soak's shells.
    fn start_gisd(&self, program: &Path) -> u32 {
        let pid = self.start(program);
        self.started.lock().unwrap().gisd = Some(pid);
        pid
    }

    /// Polls `ready` every 50 ms until it gives a value, for at most
    /// `limit`, or until the watchdog has stopped the run.
    fn wait_for<T>(&self, what: &str, limit: Duration, mut ready: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + limit;
        loop {
            assert!(
                !self.started.lock().unwrap().stopped,
                "the watchdog stopped the run after {WATCHDOG:?}, waiting for {what}"
            );
            if let Some(value) = ready() {
                return value;
            }
            assert!(Instant::now() < deadline, "{what} took over {limit:?}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// The tree, recording each shell it names.
    fn tree(&self, client: &mut Client) -> Tree {
        let tree: Tree = serde_json::from_value(client.get_tree().unwrap()).unwrap();
        let mut started = self.started.lock().unwrap();
        for tab in tree
            .window
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.panes)
            .flat_map(|pane| &pane.tabs)
        {
            if let TabKind::Terminal { pid: Some(pid) } = tab.kind
                && !started.shells.contains(&pid)
            {
                started.shells.push(pid);
            }
        }
        tree
    }
}

impl Drop for Soak {
    fn drop(&mut self) {
        drop(self.watchdog.take());
        stop(&self.started);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The terminal `pid` runs on, as `ps -o tty=` names it.
fn tty_of(pid: u32) -> Option<PathBuf> {
    let ps = Command::new("ps")
        .args(["-o", "tty=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let name = String::from_utf8_lossy(&ps.stdout).trim().to_owned();
    name.starts_with("tty")
        .then(|| Path::new("/dev").join(name))
}

/// The columns and rows of the terminal at `tty`. Opening it neither makes
/// it the soak's controlling terminal nor sends the shell anything.
fn tty_size(tty: &Path) -> Option<(u16, u16)> {
    let path = std::ffi::CString::new(tty.as_os_str().as_bytes()).ok()?;
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_NOCTTY | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return None;
    }
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let read = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) };
    unsafe { libc::close(fd) };
    (read == 0).then_some((size.ws_col, size.ws_row))
}

/// Resident memory of `pid` in MB, as `ps -o rss=` reads it.
fn resident_mb(pid: u32) -> f64 {
    let ps = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let kb: f64 = String::from_utf8_lossy(&ps.stdout)
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("process {pid} is not running"));
    kb / 1024.0
}

/// Run by `make soak`. A `kill -9` of this test leaves its `gisd`, its app
/// with the window open, the shells and the temporary folder: nothing runs
/// to stop them. A Ctrl-C of `make soak` reaches `gisd` and the app through
/// the terminal's process group, and the shells end when `gisd`'s PTYs
/// close, but the temporary folder stays.
#[test]
#[ignore = "run by `make soak`, which builds the bundle first"]
fn soak() {
    let bundle =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/Ghostinshell.app/Contents/MacOS");
    assert!(
        bundle.join("gisd").is_file() && bundle.join("ghostinshell").is_file(),
        "no bundle at {}; run `make app`",
        bundle.display()
    );
    let soak = Soak::new();

    let gisd = soak.start_gisd(&bundle.join("gisd"));
    let mut client = soak.wait_for("gisd answering", ANSWERING, || {
        Client::connect(&soak.socket(), "soak").ok()
    });
    let app = soak.start(&bundle.join("ghostinshell"));
    eprintln!("soak: gisd {gisd}, app {app}");

    let tty = soak.wait_for("the app's workspace", WORKSPACE, || {
        let tree = soak.tree(&mut client);
        match tree
            .window
            .workspaces
            .first()?
            .panes
            .first()?
            .tabs
            .as_slice()
        {
            [tab] => match tab.kind {
                TabKind::Terminal { pid: Some(shell) } => tty_of(shell),
                _ => None,
            },
            _ => None,
        }
    });
    // The app's terminal view sends `attach` with the size its window fits,
    // and `gisd` resizes the tab's PTY to it; the soak only reads that size.
    let (cols, rows) = soak.wait_for(
        "the app's terminal view to attach and resize its tab from 80x24",
        ATTACH,
        || tty_size(&tty).filter(|&size| size != MADE),
    );
    eprintln!("soak: the app attached at {cols}x{rows}");
    thread::sleep(IDLE);
    let app_idle = resident_mb(app);
    let gisd_idle = resident_mb(gisd);

    fs::write(soak.home().join("go"), "").unwrap();
    for _ in 0..FULL_TERMINALS {
        client.request("tab.new-terminal", Map::new()).unwrap();
        soak.tree(&mut client);
    }
    eprintln!(
        "soak: shells {:?}",
        soak.started.lock().unwrap().shells.clone()
    );
    let done = |home: &Path| {
        fs::read_dir(home)
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with("done-")
            })
            .count()
    };
    soak.wait_for("the shells' output", OUTPUT, || {
        (done(&soak.home()) == FULL_TERMINALS).then_some(())
    });
    let mut previous = resident_mb(app) + resident_mb(gisd);
    let full = soak.wait_for("resident memory to settle", SETTLE, || {
        thread::sleep(SETTLE_INTERVAL);
        let now = resident_mb(app) + resident_mb(gisd);
        let settled = (now - previous).abs() <= SETTLED_MB;
        previous = now;
        settled.then_some(now)
    });
    let terminal_full = (full - app_idle - gisd_idle) / FULL_TERMINALS as f64;

    let mut over = Vec::new();
    for ((name, budget), measure) in BUDGETS
        .into_iter()
        .zip([app_idle, gisd_idle, terminal_full])
    {
        let verdict = if measure <= budget { "ok" } else { "FAIL" };
        println!("{name} {measure:.1} MB budget {budget} MB {verdict}");
        if measure > budget {
            over.push(name);
        }
    }
    assert!(over.is_empty(), "over budget: {over:?}");
}

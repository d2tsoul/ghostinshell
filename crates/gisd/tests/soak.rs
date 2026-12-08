#![allow(dead_code, unused_variables)]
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
use serde_json::{Map, json};

/// The budgets of `docs/ARCHITECTURE.md`, in MB of 1,048,576 bytes.
const BUDGETS: [(&str, f64); 5] = [
    ("app-idle", 150.0),
    ("gisd-idle", 30.0),
    ("terminal-full", 18.0),
    ("output-2gb", 5.0),
    ("tabs-1000", 5.0),
];

const FULL_TERMINALS: usize = 10;
const OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
const SETTLED_MB: f64 = 1.0;
const SETTLE_INTERVAL: Duration = Duration::from_millis(500);
const MORE_OUTPUT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const WARM_UP_TABS: usize = 10;
const MANY_TABS: usize = 1000;
const READINGS: usize = 30;
const READING_INTERVAL: Duration = Duration::from_secs(1);
const FOOTPRINT: &str = "/usr/bin/footprint";

/// The size `gisd` makes a tab with, before any client attaches.
const MADE: (u16, u16) = (80, 24);

const ANSWERING: Duration = Duration::from_secs(10);
const WORKSPACE: Duration = Duration::from_secs(30);
const ATTACH: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(5);
const OUTPUT: Duration = Duration::from_secs(120);
const SETTLE: Duration = Duration::from_secs(30);
const FILL: Duration = Duration::from_secs(120);
const MORE_OUTPUT: Duration = Duration::from_secs(750);
const FLOOR: Duration = Duration::from_secs(75);
const FLOORS: u64 = 4;
const WARM_UP: Duration = Duration::from_secs(30);
const TABS: Duration = Duration::from_secs(360);
/// How long `stop` waits for `gisd` to read as stopped after `SIGSTOP`.
const STOPPED: Duration = Duration::from_secs(5);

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
        + FILL.as_secs()
        + MORE_OUTPUT.as_secs()
        + FLOORS * FLOOR.as_secs()
        + WARM_UP.as_secs()
        + TABS.as_secs()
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
/// `gisd` is stopped first and stays unreaped, so its pid is not reused,
/// and once `ps` reads it as stopped (`T`) it reaps none of its children.
/// Only then is a shell killed, and only while its parent is that `gisd`:
/// such a pid is still the soak's shell, alive or a zombie, and stays so
/// until the kill, because only its stopped parent could reap it. A shell
/// that has already left `gisd`, reaped earlier or orphaned when `gisd` died
/// and so hung up by its closed PTY, is not signalled, nor is any shell if
/// `gisd` never reads as stopped. Then the children are killed and reaped.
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
    let stopped = gisd.is_some_and(|gisd| {
        let deadline = Instant::now() + STOPPED;
        while !state(gisd).starts_with('T') {
            if Instant::now() >= deadline {
                eprintln!(
                    "soak: gisd {gisd} did not read as stopped (T) within {STOPPED:?}, \
                     so no shell is signalled; each ends when its PTY hangs up"
                );
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    });
    for &pid in &shells {
        if stopped && parent(pid) == gisd {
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

/// The state of `pid`, as `ps -o state=` reads it, or "" if it is gone.
fn state(pid: u32) -> String {
    Command::new("ps")
        .args(["-o", "state=", "-p", &pid.to_string()])
        .output()
        .map(|ps| String::from_utf8_lossy(&ps.stdout).trim().to_owned())
        .unwrap_or_default()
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
                 fi\n\
                 TRAPUSR1() {{\n\
                 local bytes=$(<$ZDOTDIR/bytes)\n\
                 yes {line} | head -c $bytes\n\
                 touch \"$ZDOTDIR/printed-$bytes\"\n\
                 }}\n\
                 precmd() {{ touch \"$ZDOTDIR/prompt-$GIS_TAB_ID\"; }}\n"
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

    /// `program` on the soak's socket, config and home.
    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env("GIS_SOCKET", self.socket())
            .env("GIS_CONFIG", self.dir.join("config.toml"))
            .env("HOME", self.home())
            .env("ZDOTDIR", self.home());
        command
    }

    /// Starts `program` on the soak's socket, config and home, and records its pid.
    fn start(&self, program: &Path) -> u32 {
        let mut started = self.started.lock().unwrap();
        let child = self
            .command(program)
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
    fn wait_for<T>(&self, what: &str, limit: Duration, ready: impl FnMut() -> Option<T>) -> T {
        self.wait_until(what, limit, Instant::now() + limit, ready)
    }

    /// `wait_for` with a deadline several waits share, `limit` after the first.
    fn wait_until<T>(
        &self,
        what: &str,
        limit: Duration,
        deadline: Instant,
        mut ready: impl FnMut() -> Option<T>,
    ) -> T {
        loop {
            self.going(what);
            if let Some(value) = ready() {
                return value;
            }
            assert!(Instant::now() < deadline, "{what} took over {limit:?}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn going(&self, what: &str) {
        assert!(
            !self.started.lock().unwrap().stopped,
            "the watchdog stopped the run after {WATCHDOG:?}, waiting for {what}"
        );
    }

    /// Sends `sig` to `shell`, a pid in the soak's record, only while `ps`
    /// reads its parent as the soak's `gisd`. The record stays locked, so
    /// `stop` cannot run in between.
    fn signal_shell(&self, shell: u32, sig: libc::c_int) {
        let started = self.started.lock().unwrap();
        assert!(
            started.shells.contains(&shell) && started.gisd.is_some(),
            "shell {shell} is not in the soak's record"
        );
        assert_eq!(
            parent(shell),
            started.gisd,
            "shell {shell}'s parent is not the soak's gisd"
        );
        signal(shell, sig);
    }

    /// Makes `shell` print `bytes` of 80-column lines through its `TRAPUSR1`,
    /// and waits until it has.
    fn print(&self, shell: u32, bytes: u64, limit: Duration) {
        fs::write(self.home().join("bytes"), bytes.to_string()).unwrap();
        self.signal_shell(shell, libc::SIGUSR1);
        let printed = self.home().join(format!("printed-{bytes}"));
        self.wait_for(
            &format!("shell {shell} to print {bytes} bytes"),
            limit,
            || printed.exists().then_some(()),
        );
    }

    /// The least of `READINGS` readings 1 s apart of the app's footprint
    /// less its `IOSurface` bytes, plus the least of `gisd`'s footprint.
    fn floor(&self, what: &str, app: u32, gisd: u32) -> (f64, f64) {
        let label = what.replace(' ', "_");
        let what = format!("{READINGS} readings {what}");
        let deadline = Instant::now() + FLOOR;
        let start = Instant::now();
        let (mut app_least, mut gisd_least) = (f64::INFINITY, f64::INFINITY);
        let mut outside_malloc_least = f64::INFINITY;
        let mut surfaces_mb = 0.0;
        let mut first_app = String::new();
        let mut last_app = String::new();
        let mut last_gisd = String::new();
        for reading in 0..READINGS {
            if reading > 0 {
                thread::sleep(READING_INTERVAL);
            }
            self.going(&what);
            assert!(Instant::now() < deadline, "{what} took over {FLOOR:?}");
            let app_footprint = footprint(app);
            let surfaces = iosurface_bytes(&app_footprint).unwrap_or_else(|| {
                panic!("{FOOTPRINT} printed no IOSurface row for the app {app}:\n{app_footprint}")
            });
            app_least = app_least.min(mb(phys_footprint(&app_footprint, app)) - mb(surfaces));
            outside_malloc_least = outside_malloc_least.min(
                mb(phys_footprint(&app_footprint, app))
                    - mb(surfaces)
                    - mb(malloc_dirty(&app_footprint)),
            );
            let gisd_footprint = footprint(gisd);
            gisd_least = gisd_least.min(mb(phys_footprint(&gisd_footprint, gisd)));
            surfaces_mb = mb(surfaces);
            eprintln!(
                "INV R {label} {reading} t={:.1} app {} || gisd phys={:.2}",
                start.elapsed().as_secs_f64(),
                compact(&app_footprint, app),
                mb(phys_footprint(&gisd_footprint, gisd))
            );
            if reading == 0 {
                first_app = app_footprint.clone();
            }
            last_app = app_footprint;
            last_gisd = gisd_footprint;
        }
        eprintln!("INV FULL {label} app first reading:\n{first_app}");
        eprintln!("INV FULL {label} app last reading:\n{last_app}");
        eprintln!("INV FULL {label} gisd last reading:\n{last_gisd}");
        let vmmap = run("/usr/bin/vmmap", &["-summary", &app.to_string()]);
        eprintln!("INV VMMAP {label}:\n{vmmap}");
        let allocated = malloc_allocated(&vmmap).unwrap_or_else(|| {
            panic!("vmmap printed no MALLOC ZONE TOTAL for the app {app}:\n{vmmap}")
        });
        eprintln!(
            "soak: {what}: app {app_least:.2} MB less IOSurface ({surfaces_mb:.2} MB last), \
             gisd {gisd_least:.2} MB"
        );
        eprintln!(
            "INV MEASURE {label}: old {:.2} | app outside malloc {outside_malloc_least:.2} + \
             malloc allocated {allocated:.2} + gisd {gisd_least:.2} = {:.2}",
            app_least + gisd_least,
            outside_malloc_least + allocated + gisd_least
        );
        (
            app_least + gisd_least,
            outside_malloc_least + allocated + gisd_least,
        )
    }

    /// `print`, logging the app's categories every 5 s while it waits.
    fn print_logged(&self, shell: u32, bytes: u64, limit: Duration, label: &str, app: u32) {
        fs::write(self.home().join("bytes"), bytes.to_string()).unwrap();
        let printed = self.home().join(format!("printed-{bytes}"));
        let _ = fs::remove_file(&printed);
        self.signal_shell(shell, libc::SIGUSR1);
        let start = Instant::now();
        let mut next = Instant::now();
        self.wait_for(
            &format!("shell {shell} to print {bytes} bytes"),
            limit,
            || {
                if Instant::now() >= next {
                    next = Instant::now() + Duration::from_secs(5);
                    eprintln!(
                        "INV P {label} t={:.1} app {}",
                        start.elapsed().as_secs_f64(),
                        compact(&footprint(app), app)
                    );
                }
                printed.exists().then_some(())
            },
        );
        eprintln!(
            "INV printed {label} in {:.1} s",
            start.elapsed().as_secs_f64()
        );
    }

    /// Opens `count` terminal tabs one after another, each closed once its
    /// shell has run the soak's `.zshrc` and is about to print its prompt,
    /// all within `limit`. A closed tab's shell has been reaped by `gisd`,
    /// so it leaves the soak's record.
    fn open_and_close(&self, client: &mut Client, count: usize, limit: Duration) {
        let deadline = Instant::now() + limit;
        for _ in 0..count {
            let opened = client.request("tab.new-terminal", Map::new()).unwrap();
            let tab = opened["tab"]
                .as_u64()
                .expect("tab.new-terminal gives the tab");
            let shell = shell_of(&self.tree(client), tab)
                .unwrap_or_else(|| panic!("tab {tab} has no shell in the tree"));
            let prompt = self.home().join(format!("prompt-{tab}"));
            self.wait_until(
                &format!("tab {tab}'s shell to reach its prompt, of {count} tabs"),
                limit,
                deadline,
                || prompt.exists().then_some(()),
            );
            let close = json!({"tab": tab}).as_object().unwrap().clone();
            client.request("tab.close", close).unwrap();
            assert!(
                Instant::now() < deadline,
                "closing tab {tab}, of {count} tabs, ended after {limit:?}"
            );
            self.started
                .lock()
                .unwrap()
                .shells
                .retain(|&pid| pid != shell);
        }
    }

    /// The window `gis tree` prints, on the soak's socket and config, and
    /// what `pgrep -P` with `gisd`'s pid prints. The tree's id counter is
    /// left out: every tab opened moves it.
    fn tabs_and_shells(&self, gis: &Path, gisd: u32) -> (serde_json::Value, String) {
        let tree = self.command(gis).arg("tree").output().unwrap();
        assert!(tree.status.success(), "gis tree failed: {tree:?}");
        let tree: serde_json::Value = serde_json::from_slice(&tree.stdout).unwrap();
        let pgrep = Command::new("pgrep")
            .args(["-P", &gisd.to_string()])
            .output()
            .unwrap();
        let mut shells: Vec<_> = String::from_utf8_lossy(&pgrep.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        shells.sort();
        (tree["window"].clone(), shells.join(" "))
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

/// The shell of tab `tab` in `tree`.
fn shell_of(tree: &Tree, tab: u64) -> Option<u32> {
    tree.window
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.panes)
        .flat_map(|pane| &pane.tabs)
        .find(|each| each.id.0 == tab)
        .and_then(|each| match each.kind {
            TabKind::Terminal { pid } => pid,
        })
}

/// What `footprint -f bytes -p <pid>` prints.
fn footprint(pid: u32) -> String {
    let out = Command::new(FOOTPRINT)
        .args(["-f", "bytes", "-p", &pid.to_string()])
        .output()
        .unwrap_or_else(|err| panic!("cannot run {FOOTPRINT}: {err}"));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{FOOTPRINT} -f bytes -p {pid} failed ({}):\n{stdout}{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

/// The `phys_footprint: <n> B` that `footprint` prints under "Auxiliary data".
fn phys_footprint(footprint: &str, pid: u32) -> u64 {
    footprint
        .lines()
        .find_map(|line| line.trim().strip_prefix("phys_footprint:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or_else(|| panic!("{FOOTPRINT} printed no phys_footprint for {pid}:\n{footprint}"))
}

/// The dirty bytes of the row `<n> B <n> B <n> B <regions> IOSurface`.
fn iosurface_bytes(footprint: &str) -> Option<u64> {
    footprint.lines().find_map(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            [dirty, "B", _, "B", _, "B", _, "IOSurface"] => dirty.parse().ok(),
            _ => None,
        }
    })
}

/// Each category row of `footprint`: (category, dirty, clean, reclaimable).
fn rows(footprint: &str) -> Vec<(String, u64, u64, u64)> {
    footprint
        .lines()
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            if words.len() >= 8 && words[1] == "B" && words[3] == "B" && words[5] == "B" {
                Some((
                    words[7..].join(" "),
                    words[0].parse().ok()?,
                    words[2].parse().ok()?,
                    words[4].parse().ok()?,
                ))
            } else {
                None
            }
        })
        .collect()
}

/// One line: phys_footprint, then every category with dirty or reclaimable
/// bytes, in MB.
fn compact(footprint: &str, pid: u32) -> String {
    let mut line = format!("phys={:.2}", mb(phys_footprint(footprint, pid)));
    for (category, dirty, _, reclaimable) in rows(footprint) {
        if category == "TOTAL" || (dirty < 10_000 && reclaimable == 0) {
            continue;
        }
        line.push_str(&format!(" | {category}={:.2}", mb(dirty)));
        if reclaimable > 0 {
            line.push_str(&format!("/r{:.2}", mb(reclaimable)));
        }
    }
    line
}

/// What `program args` prints, both streams, or why it could not run.
fn run(program: &str, args: &[&str]) -> String {
    match Command::new(program).args(args).output() {
        Ok(out) => format!(
            "{}{}[{}]",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
            out.status
        ),
        Err(err) => format!("cannot run {program}: {err}"),
    }
}

/// The dirty bytes of every category whose name has `malloc` in it.
fn malloc_dirty(footprint: &str) -> u64 {
    rows(footprint)
        .into_iter()
        .filter(|(category, ..)| category.to_lowercase().contains("malloc"))
        .map(|(_, dirty, ..)| dirty)
        .sum()
}

/// BYTES ALLOCATED of the TOTAL row of `vmmap -summary`'s MALLOC ZONE table, in MB.
fn malloc_allocated(vmmap: &str) -> Option<f64> {
    let table = &vmmap[vmmap.find("MALLOC ZONE")?..];
    let total = table
        .lines()
        .find(|line| line.trim_start().starts_with("TOTAL"))?;
    let words: Vec<&str> = total.split_whitespace().collect();
    let value = words.get(6)?;
    let (number, unit) = match value.char_indices().last()? {
        (at, 'K') => (&value[..at], 1.0 / 1024.0),
        (at, 'M') => (&value[..at], 1.0),
        (at, 'G') => (&value[..at], 1024.0),
        _ => (&value[..], 1.0 / 1048576.0),
    };
    Some(number.parse::<f64>().ok()? * unit)
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1024.0 / 1024.0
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
    machine();

    let gisd = soak.start_gisd(&bundle.join("gisd"));
    let mut client = soak.wait_for("gisd answering", ANSWERING, || {
        Client::connect(&soak.socket(), "soak").ok()
    });
    let app = soak.start(&bundle.join("ghostinshell"));
    eprintln!("soak: gisd {gisd}, app {app}");

    let (shell, tty) = soak.wait_for("the app's workspace", WORKSPACE, || {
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
                TabKind::Terminal { pid: Some(shell) } => Some((shell, tty_of(shell)?)),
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
    eprintln!("soak: the app attached at {cols}x{rows} to shell {shell}");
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

    fs::remove_file(soak.home().join("go")).unwrap();
    soak.print_logged(shell, OUTPUT_BYTES, FILL, "fill", app);
    let filled = soak.floor("F0 after 64 MB", app, gisd);
    let mut previous = filled;
    for round in 1..=ROUNDS {
        soak.print_logged(
            shell,
            MORE_OUTPUT_BYTES,
            MORE_OUTPUT,
            &format!("2g-{round}"),
            app,
        );
        let now = soak.floor(&format!("F{round} after 2 GiB round {round}"), app, gisd);
        eprintln!(
            "INV DELTA round {round}: old {:+.2}, new {:+.2} MB since the previous floor",
            now.0 - previous.0,
            now.1 - previous.1
        );
        previous = now;
    }

    let gis = bundle.join("gis");
    let before = soak.tabs_and_shells(&gis, gisd);
    soak.open_and_close(&mut client, WARM_UP_TABS, WARM_UP);
    let warm = soak.floor("W after the warm-up tabs", app, gisd);
    soak.open_and_close(&mut client, MANY_TABS, TABS);
    let tabs = soak.floor("T after 1,000 tabs", app, gisd);
    eprintln!(
        "INV DELTA tabs-1000: old {:+.2}, new {:+.2} MB",
        tabs.0 - warm.0,
        tabs.1 - warm.1
    );
    let after = soak.tabs_and_shells(&gis, gisd);
    for ((name, budget), measure) in BUDGETS
        .into_iter()
        .zip([app_idle, gisd_idle, terminal_full])
    {
        println!("{name} {measure:.1} MB budget {budget} MB");
    }
    assert_eq!(after, before);
}

const ROUNDS: usize = 3;

/// The machine, for the log.
fn machine() {
    eprintln!(
        "INV MACHINE {}",
        run(
            "/usr/sbin/sysctl",
            &[
                "hw.memsize",
                "hw.ncpu",
                "hw.model",
                "kern.memorystatus_level",
                "kern.osproductversion"
            ]
        )
    );
    eprintln!(
        "INV GPU {}",
        run("/usr/sbin/system_profiler", &["SPDisplaysDataType"])
    );
    eprintln!("INV VMSTAT {}", run("/usr/bin/vm_stat", &[]));
}

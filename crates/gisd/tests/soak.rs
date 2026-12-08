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
const BUDGETS: [(&str, f64, Bound); 5] = [
    ("app-idle", 150.0, Bound::AtMost),
    ("gisd-idle", 30.0, Bound::AtMost),
    ("terminal-full", 18.0, Bound::AtMost),
    ("output-2gb", 5.0, Bound::Within),
    ("tabs-1000", 5.0, Bound::Within),
];

/// How a measure meets its budget.
#[derive(Clone, Copy)]
enum Bound {
    AtMost,
    /// For a growth in halves: a drop in one half lowers the measure by
    /// twice the drop, so a measure below −budget may hide a leak.
    Within,
}

/// The line `make soak` prints for one measure, and whether it meets its budget.
fn summary(name: &str, measure: f64, budget: f64, bound: Bound) -> (String, bool) {
    let ok = match bound {
        Bound::AtMost => measure <= budget,
        Bound::Within => (-budget..=budget).contains(&measure),
    };
    let verdict = if ok { "ok" } else { "FAIL" };
    (
        format!("{name} {measure:.1} MB budget {budget} MB {verdict}"),
        ok,
    )
}

/// A workload's growth in halves, in MB: the floor after each half less
/// the floor before it.
struct Growth {
    first: f64,
    second: f64,
}

impl Growth {
    fn new([before, between, after]: [f64; 3]) -> Growth {
        Growth {
            first: between - before,
            second: after - between,
        }
    }

    /// Twice the lesser half. A steady leak shows in both halves; a
    /// one-time step, such as the GPU's second frame set, shows in one.
    fn measure(&self) -> f64 {
        2.0 * self.first.min(self.second)
    }

    fn log(&self, name: &str) {
        eprintln!(
            "soak: {name} (MB): first half {:.2}, second half {:.2}, whole {:.2}, \
             twice the lesser {:.2}",
            self.first,
            self.second,
            self.first + self.second,
            self.measure(),
        );
    }
}

const FULL_TERMINALS: usize = 10;
const OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
const SETTLED_MB: f64 = 1.0;
const SETTLE_INTERVAL: Duration = Duration::from_millis(500);
const HALF_OUTPUT_BYTES: u64 = 1024 * 1024 * 1024;
const WARM_UP_TABS: usize = 10;
const HALF_TABS: usize = 500;
const READINGS: usize = 30;
const READING_INTERVAL: Duration = Duration::from_secs(1);
const FOOTPRINT: &str = "/usr/bin/footprint";
const VMMAP: &str = "/usr/bin/vmmap";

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
/// One `vmmap -summary` after each floor's readings: 2 to 3.5 s on GitHub's runner.
const HEAP: Duration = Duration::from_secs(10);
const FLOORS: u64 = 6;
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
        + FLOORS * (FLOOR.as_secs() + HEAP.as_secs())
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
    /// waits until it has, and gives the time it took.
    fn print(&self, shell: u32, bytes: u64, limit: Duration) -> Duration {
        let start = Instant::now();
        let printed = self.home().join(format!("printed-{bytes}"));
        if printed.exists() {
            fs::remove_file(&printed).unwrap();
        }
        fs::write(self.home().join("bytes"), bytes.to_string()).unwrap();
        self.signal_shell(shell, libc::SIGUSR1);
        self.wait_for(
            &format!("shell {shell} to print {bytes} bytes"),
            limit,
            || printed.exists().then_some(()),
        );
        start.elapsed()
    }

    /// The measure at one floor: the app's figure plus `gisd`'s least
    /// `phys_footprint` of `READINGS` readings 1 s apart. The app's figure
    /// is its least reading outside `IOSurface` and malloc, plus the bytes
    /// its malloc zones hold allocated, read by one `vmmap` after the readings.
    fn floor(&self, what: &str, app: u32, gisd: u32) -> f64 {
        let readings = format!("{READINGS} readings {what}");
        let deadline = Instant::now() + FLOOR;
        let mut app_least: Option<AppReading> = None;
        let mut gisd_least = u64::MAX;
        for reading in 0..READINGS {
            if reading > 0 {
                thread::sleep(READING_INTERVAL);
            }
            self.going(&readings);
            assert!(Instant::now() < deadline, "{readings} took over {FLOOR:?}");
            let args = ["-f", "bytes", "-p", &app.to_string()];
            let out = self.tool(FOOTPRINT, &args, FLOOR, deadline);
            let reading = AppReading::parse(&out)
                .unwrap_or_else(|err| panic!("{FOOTPRINT} {} {err}:\n{out}", args.join(" ")));
            if app_least
                .as_ref()
                .is_none_or(|least| reading.outside_mb() < least.outside_mb())
            {
                app_least = Some(reading);
            }
            let args = ["-f", "bytes", "-p", &gisd.to_string()];
            let out = self.tool(FOOTPRINT, &args, FLOOR, deadline);
            let footprint = phys_footprint(&out)
                .unwrap_or_else(|err| panic!("{FOOTPRINT} {} {err}:\n{out}", args.join(" ")));
            gisd_least = gisd_least.min(footprint);
        }
        let least = app_least.expect("at least one reading");
        let args = ["-summary", &app.to_string()];
        let out = self.tool(VMMAP, &args, HEAP, Instant::now() + HEAP);
        let heap = Heap::parse(&out)
            .unwrap_or_else(|err| panic!("{VMMAP} {} {err}:\n{out}", args.join(" ")));
        let figure = least.outside_mb() + mb(heap.allocated);
        eprintln!(
            "soak: floor {what} (MB): app phys_footprint {:.2}, IOSurface {:.2}, \
             malloc dirty {:.2}, (graphics) {:.2}, least reading {:.2}, \
             BYTES ALLOCATED {:.2}, FRAG SIZE {:.2}, app's figure {figure:.2}, gisd least {:.2}",
            mb(least.phys_footprint),
            mb(least.iosurface),
            mb(least.malloc),
            mb(least.graphics),
            least.outside_mb(),
            mb(heap.allocated),
            mb(heap.frag),
            mb(gisd_least),
        );
        figure + mb(gisd_least)
    }

    /// What `tool` prints, run as the soak's child on the soak's own app or
    /// `gisd`. A tool that cannot start, is not done by `deadline` (`limit`
    /// after its step began), or exits non-zero fails the step with its
    /// output; one past the deadline is killed and reaped first.
    fn tool(&self, tool: &str, args: &[&str], limit: Duration, deadline: Instant) -> String {
        let (stdout, stderr) = (self.dir.join("tool.out"), self.dir.join("tool.err"));
        let child = Command::new(tool)
            .args(args)
            .stdin(Stdio::null())
            .stdout(fs::File::create(&stdout).unwrap())
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap_or_else(|err| panic!("cannot run {tool}: {err}"));
        let mut child = Running(child);
        let command = format!("{tool} {}", args.join(" "));
        let printed = || {
            let read = |path: &Path| {
                String::from_utf8_lossy(&fs::read(path).unwrap_or_default()).into_owned()
            };
            (read(&stdout), read(&stderr))
        };
        let status = loop {
            let status = child
                .0
                .try_wait()
                .unwrap_or_else(|err| panic!("cannot wait for {command}: {err}"));
            if let Some(status) = status {
                break status;
            }
            if Instant::now() >= deadline {
                drop(child);
                let (out, err) = printed();
                panic!("{command} took over {limit:?} and was killed:\n{out}{err}");
            }
            thread::sleep(Duration::from_millis(10));
        };
        let (out, err) = printed();
        assert!(status.success(), "{command} failed ({status}):\n{out}{err}");
        out
    }

    /// Opens `count` terminal tabs one after another, each closed once its
    /// shell has run the soak's `.zshrc` and is about to print its prompt,
    /// all within `limit`, and gives the time they took. A closed tab's
    /// shell has been reaped by `gisd`, so it leaves the soak's record.
    fn open_and_close(&self, client: &mut Client, count: usize, limit: Duration) -> Duration {
        let start = Instant::now();
        let deadline = start + limit;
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
        start.elapsed()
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

/// A tool the soak started, killed and reaped if the step ends before it does.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One `footprint -f bytes` reading of the app, in bytes.
#[derive(Debug, PartialEq)]
struct AppReading {
    phys_footprint: u64,
    /// The Dirty column of the `IOSurface` row: the window's drawables.
    iosurface: u64,
    /// The Dirty columns of every row whose category names malloc, in any case.
    malloc: u64,
    /// The Dirty columns of every row whose category ends in "(graphics)",
    /// printed for information only.
    graphics: u64,
}

impl AppReading {
    fn parse(footprint: &str) -> Result<AppReading, String> {
        let (mut iosurface, mut malloc, mut graphics) = (None, None, 0);
        for (dirty, category) in footprint.lines().filter_map(category_row) {
            if category.ends_with("(graphics)") {
                graphics += dirty;
            }
            if category == "IOSurface" {
                iosurface = Some(dirty);
            }
            if category.to_lowercase().contains("malloc") {
                *malloc.get_or_insert(0) += dirty;
            }
        }
        Ok(AppReading {
            phys_footprint: phys_footprint(footprint)?,
            iosurface: iosurface.ok_or("printed no IOSurface row")?,
            malloc: malloc.ok_or("printed no malloc row")?,
            graphics,
        })
    }

    fn outside_mb(&self) -> f64 {
        mb(self.phys_footprint) - mb(self.iosurface) - mb(self.malloc)
    }
}

/// The Dirty column and the category of a row of `footprint -f bytes`:
/// `<dirty> B <clean> B <reclaimable> B <regions> <category>`.
fn category_row(line: &str) -> Option<(u64, String)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    match words.as_slice() {
        [dirty, "B", _, "B", _, "B", _, category @ ..] if !category.is_empty() => {
            Some((dirty.parse().ok()?, category.join(" ")))
        }
        _ => None,
    }
}

/// The `phys_footprint: <n> B` that `footprint` prints under "Auxiliary data".
fn phys_footprint(footprint: &str) -> Result<u64, String> {
    footprint
        .lines()
        .find_map(|line| line.trim().strip_prefix("phys_footprint:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .ok_or_else(|| "printed no phys_footprint".to_owned())
}

/// The `TOTAL` row of the MALLOC ZONE table of `vmmap -summary`, in bytes.
#[derive(Debug, PartialEq)]
struct Heap {
    allocated: u64,
    frag: u64,
}

impl Heap {
    /// The region list before the table has rows that end in "see MALLOC
    /// ZONE table below" and a `TOTAL` row of its own; the table starts at
    /// the line that begins with `MALLOC ZONE`.
    fn parse(vmmap: &str) -> Result<Heap, String> {
        let total: Vec<&str> = vmmap
            .lines()
            .map(str::trim_start)
            .skip_while(|line| !line.starts_with("MALLOC ZONE"))
            .find(|line| line.starts_with("TOTAL"))
            .ok_or("printed no TOTAL row after a line beginning with MALLOC ZONE")?
            .split_whitespace()
            .collect();
        let size = |word: usize, name: &str| {
            total.get(word).and_then(|size| bytes(size)).ok_or_else(|| {
                format!("printed no {name} as word {word} of the MALLOC ZONE TOTAL row")
            })
        };
        Ok(Heap {
            allocated: size(6, "BYTES ALLOCATED")?,
            frag: size(7, "FRAG SIZE")?,
        })
    }
}

/// A size as `vmmap` writes it: bytes, or a `K`, `M` or `G` suffix in units of 1,024.
fn bytes(size: &str) -> Option<u64> {
    let (number, unit) = [("K", 1u64 << 10), ("M", 1 << 20), ("G", 1 << 30)]
        .into_iter()
        .find_map(|(suffix, unit)| Some((size.strip_suffix(suffix)?, unit)))
        .unwrap_or((size, 1));
    let number: f64 = number.parse().ok()?;
    Some((number * unit as f64).round() as u64)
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
    let mut shown = None;
    for _ in 0..FULL_TERMINALS {
        let opened = client.request("tab.new-terminal", Map::new()).unwrap();
        let tab = opened["tab"]
            .as_u64()
            .expect("tab.new-terminal gives the tab");
        shown = shell_of(&soak.tree(&mut client), tab);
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
    // The app shows only its pane's active tab: the last tab opened.
    let shell = shown.expect("the last tab opened has a shell in the tree");
    soak.print(shell, OUTPUT_BYTES, FILL);
    let filled = soak.floor("after the first 64 MB", app, gisd);
    let took = soak.print(shell, HALF_OUTPUT_BYTES, MORE_OUTPUT);
    let half = soak.floor("after 1 GiB more", app, gisd);
    soak.print(shell, HALF_OUTPUT_BYTES, MORE_OUTPUT.saturating_sub(took));
    let output_2gb = Growth::new([filled, half, soak.floor("after 2 GiB more", app, gisd)]);
    output_2gb.log("output-2gb");

    let gis = bundle.join("gis");
    let before = soak.tabs_and_shells(&gis, gisd);
    soak.open_and_close(&mut client, WARM_UP_TABS, WARM_UP);
    let warm = soak.floor("after the warm-up tabs", app, gisd);
    let took = soak.open_and_close(&mut client, HALF_TABS, TABS);
    let half = soak.floor("after 500 tabs", app, gisd);
    soak.open_and_close(&mut client, HALF_TABS, TABS.saturating_sub(took));
    let tabs_1000 = Growth::new([warm, half, soak.floor("after 1,000 tabs", app, gisd)]);
    tabs_1000.log("tabs-1000");
    let after = soak.tabs_and_shells(&gis, gisd);

    let mut over = Vec::new();
    for ((name, budget, bound), measure) in BUDGETS.into_iter().zip([
        app_idle,
        gisd_idle,
        terminal_full,
        output_2gb.measure(),
        tabs_1000.measure(),
    ]) {
        let (line, ok) = summary(name, measure, budget, bound);
        println!("{line}");
        if !ok {
            over.push(name);
        }
    }
    assert!(over.is_empty(), "over budget: {over:?}");
    assert_eq!(
        after, before,
        "gis tree and pgrep -P {gisd} after the 1,000 tabs differ from before the warm-up"
    );
}

/// `footprint -f bytes` on the app, as GitHub's runner printed it (macOS 26.7.2).
const RUNNER_FOOTPRINT: &str = r#"
======================================================================
ghostinshell [21970]: 64-bit    Footprint: 44435712 B (16384 bytes per page)
======================================================================

      Dirty         Clean   Reclaimable    Regions    Category
        ---           ---           ---        ---    ---
 21905408 B           0 B      278528 B         13    MALLOC_SMALL
  8044544 B           0 B           0 B          7    IOSurface
  6356992 B           0 B      524288 B         12    IOAccelerator (graphics)
  1810438 B           0 B           0 B        868    __DATA_DIRTY
  1064960 B           0 B           0 B       1018    __DATA_CONST
  1039299 B           0 B           0 B        962    __DATA
   608512 B           0 B           0 B          1    page table
   606208 B           0 B           0 B         12    MALLOC metadata
   442368 B           0 B           0 B         35    untagged (VM_ALLOCATE)
   334121 B           0 B           0 B        627    __AUTH
   311296 B    15253504 B           0 B         37    mapped file
   289606 B           0 B           0 B       2506    unused dyld shared cache area
   262144 B           0 B           0 B          1    MALLOC_TINY
   245760 B           0 B           0 B         10    stack
   180224 B           0 B           0 B         12    CoreAnimation
   147456 B           0 B           0 B          2    CoreUI image data
   131072 B           0 B           0 B          3    IOAccelerator
   131072 B           0 B           0 B          1    Accelerate image backing stores
   131072 B           0 B           0 B          5    IOKit
   114632 B           0 B           0 B          2    __TPRO_CONST
    81920 B           0 B           0 B          1    CG image
    49152 B           0 B           0 B          4    app-specific tag 1
    32768 B           0 B           0 B          1    Activity Tracing
    32768 B           0 B           0 B          2    CoreGraphics
    16384 B           0 B           0 B          1    MALLOC_NANO
    16384 B           0 B           0 B          1    tag 22
    16384 B           0 B           0 B          1    Foundation
    16384 B           0 B           0 B          1    os_alloc_once
    16384 B           0 B           0 B          1    ColorSync
        0 B     7979008 B           0 B       1041    __TEXT
        0 B       81920 B           0 B          5    __LINKEDIT
        0 B           0 B           0 B          1    __FONT_DATA
        0 B           0 B           0 B          1    __CTF
        0 B           0 B           0 B       1010    __AUTH_CONST
        ---           ---           ---        ---    ---
 44435712 B    23314432 B      802816 B       8207    TOTAL

Auxiliary data:
    phys_footprint: 44468480 B
    phys_footprint_peak: 44976448 B
"#;

/// `footprint -f bytes` on a `sleep`, as this Mac printed it (macOS 27.0).
const MAC_FOOTPRINT: &str = r#"
======================================================================
sleep [79347]: 64-bit    Footprint: 1294576 B (16384 bytes per page)
======================================================================

      Dirty         Clean   Reclaimable    Regions    Category
        ---           ---           ---        ---    ---
   622592 B           0 B           0 B          9    Malloc Metadata
   180464 B           0 B           0 B          1    page table
   117168 B           0 B           0 B         34    __DATA_DIRTY
    65436 B           0 B           0 B         68    __DATA
    60284 B           0 B           0 B        174    unused dyld shared cache area
    49152 B           0 B           0 B          3    Malloc Small
    32768 B           0 B           0 B          1    Malloc Tiny
    32768 B           0 B           0 B          5    Untagged
    32768 B           0 B           0 B          2    Stack
    31616 B           0 B           0 B          1    __OBJC_RW
    20408 B           0 B           0 B          4    __TPRO_CONST
    16384 B           0 B           0 B          1    Deferred Reclaim
    16384 B           0 B           0 B          1    Malloc Nano
    16384 B           0 B           0 B          1    OS Alloc Once
        0 B       16384 B           0 B         82    __TEXT
        0 B       16384 B           0 B         39    __DATA_CONST
        0 B       16384 B           0 B          2    __LINKEDIT
        0 B           0 B           0 B         40    __AUTH_CONST
        0 B           0 B           0 B          1    __OBJC_RO
        0 B           0 B           0 B         12    __AUTH
        0 B           0 B           0 B          1    Dyld Private Memory
        0 B           0 B           0 B          1    mapped file
        ---           ---           ---        ---    ---
  1294576 B       49152 B           0 B        485    TOTAL

Auxiliary data:
    phys_footprint: 1294576 B
    phys_footprint_peak: 1327344 B
"#;

/// `vmmap -summary` on the app, as GitHub's runner printed it, from `Physical footprint`.
const RUNNER_VMMAP: &str = r#"
Physical footprint:         42.4M
Physical footprint (peak):  42.9M
Idle exit:                  untracked
----

ReadOnly portion of Libraries: Total=1.8G resident=345.9M(19%) swapped_out_or_unallocated=1.4G(81%)
Writable regions: Total=200.5M written=21.3M(11%) resident=37.1M(18%) swapped_out=0K(0%) unallocated=163.5M(82%)

                                VIRTUAL RESIDENT    DIRTY  SWAPPED VOLATILE   NONVOL    EMPTY   REGION 
REGION TYPE                        SIZE     SIZE     SIZE     SIZE     SIZE     SIZE     SIZE    COUNT (non-coalesced) 
===========                     ======= ========    =====  ======= ========   ======    =====  ======= 
Accelerate framework               128K     128K     128K       0K       0K     128K       0K        1 
Activity Tracing                   256K      32K      32K       0K       0K      32K       0K        1 
CG image                            80K      80K      80K       0K       0K       0K       0K        1 
ColorSync                           16K      16K      16K       0K       0K       0K       0K        1 
CoreAnimation                      192K     176K     176K       0K       0K      16K       0K       12 
CoreGraphics                        32K      32K      32K       0K       0K       0K       0K        2 
CoreUI image data                  144K     144K     144K       0K       0K       0K       0K        2 
Foundation                          16K      16K      16K       0K       0K       0K       0K        1 
IOAccelerator                      128K     128K     128K       0K       0K       0K       0K        2 
IOAccelerator (graphics)          6720K    6208K    6208K       0K       0K    6208K       0K       12 
IOKit                              128K     128K     128K       0K       0K       0K       0K        5 
IOSurface                         7904K    7856K    7856K       0K       0K    7856K       0K        7 
Kernel Alloc Once                   32K      16K      16K       0K       0K       0K       0K        1 
MALLOC                            1024K      48K      48K       0K       0K       0K       0K        1 
MALLOC guard page                 4064K       0K       0K       0K       0K       0K       0K        4 
MALLOC metadata                    960K     592K     592K       0K       0K       0K       0K        8 
MALLOC_NANO metadata                32K      16K      16K       0K       0K       0K       0K        1         see MALLOC ZONE table below
MALLOC_SMALL                      31.9M    16.1M    16.1M       0K       0K       0K       0K       63         see MALLOC ZONE table below
MALLOC_SMALL (empty)              12.1M    5136K    4928K       0K       0K       0K       0K        9         see MALLOC ZONE table below
MALLOC_TINY                       4096K     256K     256K       0K       0K       0K       0K        1         see MALLOC ZONE table below
Memory Tag 22                     64.0M      16K      16K       0K       0K       0K       0K        1 
Memory Tag 240                     400K      48K      48K       0K       0K       0K       0K        1 
Memory Tag 240 (reserved)         1200K       0K       0K       0K       0K       0K       0K        1         reserved VM address space (unallocated)
STACK GUARD                         64K       0K       0K       0K       0K       0K       0K        4 
Stack                             69.1M     240K     240K       0K       0K       0K       0K        5 
Stack Guard                         16K       0K       0K       0K       0K       0K       0K        1 
VM_ALLOCATE                         96K      32K      32K       0K       0K       0K       0K        6 
VM_ALLOCATE (reserved)             384K       0K       0K       0K       0K       0K       0K        3         reserved VM address space (unallocated)
__AUTH                            5948K    1985K     326K       0K       0K       0K       0K      627 
__AUTH_CONST                      88.6M    26.5M       0K       0K       0K       0K       0K     1010 
__CTF                               824      824       0K       0K       0K       0K       0K        1 
__DATA                            34.2M    8831K    1015K       0K       0K       0K       0K      960 
__DATA_CONST                      35.3M    18.3M    1040K       0K       0K       0K       0K     1018 
__DATA_DIRTY                      8305K    3105K    1768K       0K       0K       0K       0K      868 
__FONT_DATA                        2352     2352       0K       0K       0K       0K       0K        1 
__LINKEDIT                       578.5M    17.4M       0K       0K       0K       0K       0K        4 
__OBJC_RO                         79.2M    56.7M       0K       0K       0K       0K       0K        1 
__OBJC_RW                         2600K    2072K      40K       0K       0K       0K       0K        1 
__TEXT                             1.2G   328.5M       0K       0K       0K       0K       0K     1041 
__TPRO_CONST                       128K     112K     112K       0K       0K       0K       0K        2 
mapped file                      243.9M    14.8M     304K       0K       0K       0K       0K       34 
page table in kernel               594K     594K     594K       0K       0K       0K       0K        1 
shared memory                      992K     352K     352K       0K       0K       0K       0K       21 
unused but dirty shlib __DATA      291K     291K     291K       0K       0K       0K       0K      251 
===========                     ======= ========    =====  ======= ========   ======    =====  ======= 
TOTAL                              2.5G   516.1M    42.4M       0K       0K    13.9M       0K     5998 
TOTAL, minus reserved VM space     2.5G   516.1M    42.4M       0K       0K    13.9M       0K     5998 

                                          VIRTUAL   RESIDENT      DIRTY    SWAPPED ALLOCATION      BYTES DIRTY+SWAP          REGION
MALLOC ZONE                                  SIZE       SIZE       SIZE       SIZE      COUNT  ALLOCATED  FRAG SIZE  % FRAG   COUNT
===========                               =======  =========  =========  =========  =========  =========  =========  ======  ======
DefaultMallocZone_0x10285c000               47.8M      20.9M      20.7M         0K      40488      13.0M      7878K     38%      45
AttributeGraph_0x89edcd500                  1024K        48K        48K         0K       1061        36K        12K     25%       1
QuartzCore_0x102910000                       752K       640K       640K         0K       1754       111K       529K     83%      25
DefaultPurgeableMallocZone_0x10b754000        80K         0K         0K         0K          1        80K         0K      0%       1
AttributeGraph graph data_0x10b734000         48K        48K        48K         0K         16       4000        44K     92%       3
LSBindingEvaluator_0x10293c000                48K        48K        48K         0K          0         0K        48K    100%       2
===========                               =======  =========  =========  =========  =========  =========  =========  ======  ======
TOTAL                                       49.7M      21.7M      21.5M         0K      43320      13.3M      8431K     39%      77
"#;

/// `vmmap -summary` on a `sleep`, as this Mac printed it, from `Physical footprint`.
const MAC_VMMAP: &str = r#"
Analysis Tool:   /usr/bin/vmmap

Physical footprint:         1264K
Physical footprint (peak):  1296K
Idle exit:                  untracked
----

ReadOnly portion of Libraries: Total=1.6G resident=25.8M(2%) swapped_out_or_unallocated=1.5G(98%)
Writable regions: Total=89.8M written=928K(1%) resident=928K(1%) swapped_out=0K(0%) unallocated=88.9M(99%)

                                VIRTUAL RESIDENT    DIRTY  SWAPPED VOLATILE   NONVOL    EMPTY   REGION 
REGION TYPE                        SIZE     SIZE     SIZE     SIZE     SIZE     SIZE     SIZE    COUNT (non-coalesced) 
===========                     ======= ========    =====  ======= ========   ======    =====  ======= 
Deferred Reclaim                  64.0M      16K      16K       0K       0K       0K       0K        1 
Dyld Private Memory                172K      12K      12K       0K       0K       0K       0K        5 
Guard                            385.0G       0K       0K       0K       0K       0K       0K        1 
Malloc Guard Page                 3856K       0K       0K       0K       0K       0K       0K        4         see MALLOC ZONE table below
Malloc Metadata                    272K     256K     256K       0K       0K       0K       0K        3         see MALLOC ZONE table below
Malloc Metadata metadata          1296K     352K     352K       0K       0K       0K       0K        2         see MALLOC ZONE table below
Malloc Nano metadata                32K      16K      16K       0K       0K       0K       0K        1         see MALLOC ZONE table below
Malloc Small                      4128K      48K      48K       0K       0K       0K       0K        3         see MALLOC ZONE table below
Malloc Small (empty)              8160K       0K       0K       0K       0K       0K       0K        2         see MALLOC ZONE table below
Malloc Tiny                       4096K      32K      32K       0K       0K       0K       0K        1         see MALLOC ZONE table below
OS Alloc Once                       32K      16K      16K       0K       0K       0K       0K        1 
Stack                             8176K      32K      32K       0K       0K       0K       0K        1 
Stack Guard                       56.0M       0K       0K       0K       0K       0K       0K        1 
Untagged                           528K       0K       0K       0K       0K       0K       0K        2 
__AUTH                              35K      35K       0K       0K       0K       0K       0K       12 
__AUTH_CONST                       221K     187K       0K       0K       0K       0K       0K       40 
__DATA                             207K     141K      64K       0K       0K       0K       0K       68 
__DATA_CONST                       109K     109K       0K       0K       0K       0K       0K       39 
__DATA_DIRTY                       136K     136K     114K       0K       0K       0K       0K       34 
__LINKEDIT                         1.6G    20.0M       0K       0K       0K       0K       0K        2 
__OBJC_RO                        118.0M    39.5M       0K       0K       0K       0K       0K        1 
__OBJC_RW                         2735K    1775K      31K       0K       0K       0K       0K        1 
__TEXT                            6392K    5848K       0K       0K       0K       0K       0K       82 
__TPRO_CONST                       132K      20K      20K       0K       0K       0K       0K        4 
page table in kernel               176K     176K     176K       0K       0K       0K       0K        1 
shared memory                       32K      32K      32K       0K       0K       0K       0K        1 
unused but dirty shlib __DATA       63K      63K      63K       0K       0K       0K       0K       14 
===========                     ======= ========    =====  ======= ========   ======    =====  ======= 
TOTAL                            386.8G    68.7M    1280K       0K       0K       0K       0K      327 

                                 VIRTUAL   RESIDENT      DIRTY    SWAPPED ALLOCATION      BYTES DIRTY+SWAP          REGION
MALLOC ZONE                         SIZE       SIZE       SIZE       SIZE      COUNT  ALLOCATED  FRAG SIZE  % FRAG   COUNT
===========                      =======  =========  =========  =========  =========  =========  =========  ======  ======
DefaultMallocZone_0x104c0c000      17.3M       416K       416K         0K         47         7K       409K     99%       7
objc-class_rw_t_0x1092b0000          32K        32K        32K         0K        136       3264        29K     91%       2
===========                      =======  =========  =========  =========  =========  =========  =========  ======  ======
TOTAL                              17.3M       448K       448K         0K        183        10K       438K     98%       9
"#;

#[test]
fn a_reading_leaves_out_iosurface_and_every_malloc_row_in_any_case() {
    assert_eq!(
        AppReading::parse(RUNNER_FOOTPRINT),
        Ok(AppReading {
            phys_footprint: 44_468_480,
            iosurface: 8_044_544,
            malloc: 21_905_408 + 606_208 + 262_144 + 16_384,
            graphics: 6_356_992,
        })
    );
    let no_graphics = RUNNER_FOOTPRINT.replace("(graphics)", "");
    assert_eq!(AppReading::parse(&no_graphics).unwrap().graphics, 0);
    assert_eq!(phys_footprint(MAC_FOOTPRINT), Ok(1_294_576));
    let malloc: u64 = MAC_FOOTPRINT
        .lines()
        .filter_map(category_row)
        .filter(|(_, category)| category.to_lowercase().contains("malloc"))
        .map(|(dirty, _)| dirty)
        .sum();
    assert_eq!(malloc, 622_592 + 49_152 + 32_768 + 16_384);
}

#[test]
fn a_reading_without_its_rows_is_an_error_not_a_zero() {
    assert_eq!(
        AppReading::parse(MAC_FOOTPRINT),
        Err("printed no IOSurface row".to_owned())
    );
    let no_malloc: String = RUNNER_FOOTPRINT
        .lines()
        .filter(|line| !line.to_lowercase().contains("malloc"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(
        AppReading::parse(&no_malloc),
        Err("printed no malloc row".to_owned())
    );
    let no_footprint = RUNNER_FOOTPRINT.replace("phys_footprint:", "footprint:");
    assert_eq!(
        AppReading::parse(&no_footprint),
        Err("printed no phys_footprint".to_owned())
    );
}

#[test]
fn the_heap_is_the_total_row_of_the_malloc_zone_table() {
    assert_eq!(
        Heap::parse(RUNNER_VMMAP),
        Ok(Heap {
            allocated: (13.3 * 1_048_576.0_f64).round() as u64,
            frag: 8431 * 1024,
        })
    );
    assert_eq!(
        Heap::parse(MAC_VMMAP),
        Ok(Heap {
            allocated: 10 * 1024,
            frag: 438 * 1024,
        })
    );
}

#[test]
fn a_vmmap_without_the_malloc_zone_table_is_an_error_not_the_region_total() {
    for vmmap in [RUNNER_VMMAP, MAC_VMMAP] {
        let (regions, _) = vmmap.split_once("\nMALLOC ZONE").unwrap();
        assert!(regions.contains("see MALLOC ZONE table below") && regions.contains("\nTOTAL"));
        assert_eq!(
            Heap::parse(regions),
            Err("printed no TOTAL row after a line beginning with MALLOC ZONE".to_owned())
        );
    }
}

#[test]
fn sizes_read_as_vmmap_writes_them() {
    assert_eq!(bytes("676K"), Some(692_224));
    assert_eq!(bytes("13.3M"), Some(13_946_061));
    assert_eq!(bytes("1.5G"), Some(1_610_612_736));
    assert_eq!(bytes("3264"), Some(3264));
    assert_eq!(bytes("ALLOCATED"), None);
}

#[test]
fn growth_in_halves_is_twice_the_lesser_and_ok_only_within_the_budget() {
    for (floors, line, ok) in [
        (
            [90.0, 96.36, 96.36],
            "output-2gb 0.0 MB budget 5 MB ok",
            true,
        ),
        (
            [90.0, 98.23, 106.33],
            "output-2gb 16.2 MB budget 5 MB FAIL",
            false,
        ),
        (
            [90.0, 87.0, 95.0],
            "output-2gb -6.0 MB budget 5 MB FAIL",
            false,
        ),
    ] {
        let measure = Growth::new(floors).measure();
        assert_eq!(
            summary("output-2gb", measure, 5.0, Bound::Within),
            (line.to_owned(), ok)
        );
    }
}

#[test]
fn gho_25_lines_are_ok_at_or_under_the_budget_at_any_drop() {
    assert_eq!(
        summary("gisd-idle", -40.0, 30.0, Bound::AtMost),
        ("gisd-idle -40.0 MB budget 30 MB ok".to_owned(), true)
    );
    assert_eq!(
        summary("gisd-idle", 30.04, 30.0, Bound::AtMost),
        ("gisd-idle 30.0 MB budget 30 MB FAIL".to_owned(), false)
    );
}

use std::fs;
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
const IDLE: Duration = Duration::from_secs(5);
const SETTLED_MB: f64 = 1.0;
const SETTLE_INTERVAL: Duration = Duration::from_millis(500);

/// For a hang no deadline catches: after this long the watchdog stops
/// everything the soak started.
const WATCHDOG: Duration = Duration::from_secs(180);

/// The pids the soak started: `gisd` and the app, which are its children,
/// and the shells under its `gisd`.
#[derive(Default)]
struct Started {
    children: Vec<Child>,
    shells: Vec<u32>,
}

/// Stops each recorded pid once, whoever calls first. The children are
/// stopped first, so `gisd` reaps no shell and no shell's pid is reused
/// before it is killed; then the children are killed and reaped.
fn stop(started: &Mutex<Started>) {
    let Started { children, shells } =
        std::mem::take(&mut *started.lock().unwrap_or_else(PoisonError::into_inner));
    for child in &children {
        signal(child.id(), libc::SIGSTOP);
    }
    for &pid in &shells {
        signal(pid, libc::SIGKILL);
    }
    for mut child in children {
        let _ = child.kill();
        let _ = child.wait();
    }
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

/// Polls `ready` every 50 ms until it gives a value, for at most `limit`.
fn wait_for<T>(what: &str, limit: Duration, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(Instant::now() < deadline, "{what} took over {limit:?}");
        thread::sleep(Duration::from_millis(50));
    }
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

    let gisd = soak.start(&bundle.join("gisd"));
    let mut client = wait_for("gisd answering", Duration::from_secs(10), || {
        Client::connect(&soak.socket(), "soak").ok()
    });
    let app = soak.start(&bundle.join("ghostinshell"));
    eprintln!("soak: gisd {gisd}, app {app}");

    wait_for("the app's workspace", Duration::from_secs(30), || {
        let tree = soak.tree(&mut client);
        let tabs = tree.window.workspaces.first()?.panes.first()?.tabs.len();
        (tabs == 1).then_some(())
    });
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
    wait_for("the shells' output", Duration::from_secs(120), || {
        (done(&soak.home()) == FULL_TERMINALS).then_some(())
    });
    let mut previous = resident_mb(app) + resident_mb(gisd);
    let full = wait_for("resident memory to settle", Duration::from_secs(30), || {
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

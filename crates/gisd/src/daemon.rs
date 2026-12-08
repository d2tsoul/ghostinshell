use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;

use gis_config::Config;
use gis_core::actions::{self, ActionSpec, ArgKind, RunsIn};
use gis_core::tree::{PaneId, TabId, Tree, TreeError, WorkspaceId};
use gis_proto::{DaemonMessage, write_message};
use gis_term::{Session, SessionEvent};
use serde_json::{Map, Value, json};

/// The size a shell starts at, until a client attaches and resizes it.
const COLS: u16 = 80;
const ROWS: u16 = 24;

/// The live tree and one `Session` per terminal tab, shared by every connection.
/// Sessions are handed out shared, so no call into one holds the lock, and
/// nothing writes to a client while it is held.
pub struct Daemon {
    config: Config,
    /// Where a tab starts when no focused terminal names a directory.
    home: PathBuf,
    /// Variables every shell gets on top of gisd's own and its tab's ids.
    env: Vec<(OsString, OsString)>,
    /// Also held by each tab's drain thread, weakly.
    state: Arc<Mutex<State>>,
}

struct State {
    tree: Tree,
    sessions: HashMap<TabId, Arc<Session>>,
    /// One per subscriber; a closed one leaves at the next change.
    subscribers: Vec<Arc<Mailbox>>,
}

impl Daemon {
    pub fn new(socket: &Path, config: Config) -> Daemon {
        Daemon {
            config,
            home: std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from),
            env: vec![("GIS_SOCKET".into(), socket.into())],
            state: Arc::new(Mutex::new(State {
                tree: Tree::new(),
                sessions: HashMap::new(),
                subscribers: Vec::new(),
            })),
        }
    }

    pub fn tree(&self) -> Value {
        serde_json::to_value(&self.state().tree).expect("a tree has only string keys")
    }

    /// Runs one action of the catalog and gives its `ok`, or an error that
    /// names the bad action, arg or tab.
    pub fn request(&self, action: &str, args: &Map<String, Value>) -> Result<Value, String> {
        let spec = actions::find(action).ok_or_else(|| format!("no action {action}"))?;
        if spec.runs_in == RunsIn::App {
            return Err(format!("{action} runs in the app, not in gisd"));
        }
        let args = Args::parse(spec, args)?;
        match spec.name {
            "workspace.new" => self.workspace_new(),
            "tab.new-terminal" => self.tab_new_terminal(),
            "tab.close" => self.tab_close(args.id("tab").map(TabId)),
            _ => Err(format!("gisd cannot run {action} yet")),
        }
    }

    /// Sends `writer` the tree now and after every change, each a `tree`
    /// line written whole, from a thread of its own that writes outside
    /// every lock. A subscriber that falls behind gets only the newest tree
    /// it has not been sent. The thread ends when a write fails or the
    /// handle is dropped; one stuck in a write ends when that write fails.
    pub fn subscribe(&self, mut writer: impl Write + Send + 'static) -> io::Result<Subscription> {
        let mailbox = Arc::new(Mailbox::default());
        {
            let mut state = self.state();
            mailbox.put(&state.tree_line());
            state.subscribers.retain(|each| !each.is_closed());
            state.subscribers.push(Arc::clone(&mailbox));
        }
        let subscription = Subscription(Arc::clone(&mailbox));
        thread::Builder::new()
            .name("gisd-subscriber".into())
            .spawn(move || {
                while let Some(line) = mailbox.take() {
                    if writer
                        .write_all(&line)
                        .and_then(|()| writer.flush())
                        .is_err()
                    {
                        break;
                    }
                }
                mailbox.close();
            })?;
        Ok(subscription)
    }

    /// Puts the current tree in the subscription's mailbox, as a repeated
    /// `subscribe` asks: no new thread, and no tree older than one sent.
    pub fn resend(&self, subscription: &Subscription) {
        let state = self.state();
        subscription.0.put(&state.tree_line());
    }

    /// Gives every subscriber's thread the tree of `state`. It never waits
    /// and writes to no client. A change calls it under the lock it changed
    /// the tree under, so each change sends its own tree, in order.
    fn tree_changed(state: &mut State) {
        let line = state.tree_line();
        state.subscribers.retain(|mailbox| mailbox.put(&line));
    }

    /// The session of a terminal tab.
    pub fn session(&self, tab: TabId) -> Option<Arc<Session>> {
        self.state().sessions.get(&tab).cloned()
    }

    fn workspace_new(&self) -> Result<Value, String> {
        let mut state = self.state();
        let (workspace, pane, tab) = state.tree.workspace_new();
        self.start_shell(&mut state, (workspace, pane, tab), &self.home)?;
        Daemon::tree_changed(&mut state);
        Ok(json!({"workspace": workspace.0, "pane": pane.0, "tab": tab.0}))
    }

    fn tab_new_terminal(&self) -> Result<Value, String> {
        let active = focused(&self.state().tree).map(|(_, _, tab)| tab);
        let cwd = active
            .and_then(|tab| self.session(tab))
            .and_then(|session| session.cwd())
            .unwrap_or_else(|| self.home.clone());
        let mut state = self.state();
        let (workspace, pane, _) =
            focused(&state.tree).ok_or_else(|| tree_error(TreeError::NoWorkspace))?;
        let tab = state.tree.tab_new_terminal().map_err(tree_error)?;
        self.start_shell(&mut state, (workspace, pane, tab), &cwd)?;
        Daemon::tree_changed(&mut state);
        Ok(json!({"tab": tab.0}))
    }

    /// Closes the tab, and its pane and workspace when last. Their sessions
    /// end after the lock is released, whoever else still holds them: a
    /// closing shell has a grace period, and only this request waits for it.
    fn tab_close(&self, tab: Option<TabId>) -> Result<Value, String> {
        let closed = {
            let mut state = self.state();
            let closed = state.close(tab).map_err(tree_error)?;
            Daemon::tree_changed(&mut state);
            closed
        };
        end(closed);
        Ok(json!({}))
    }

    /// Starts the shell of a tab just added to the tree, or takes the tab out again.
    fn start_shell(
        &self,
        state: &mut State,
        (workspace, pane, tab): (WorkspaceId, PaneId, TabId),
        cwd: &Path,
    ) -> Result<(), String> {
        let ids = [
            ("GIS_WORKSPACE_ID", workspace.0),
            ("GIS_PANE_ID", pane.0),
            ("GIS_TAB_ID", tab.0),
        ]
        .map(|(name, id)| (OsString::from(name), OsString::from(id.to_string())));
        let env: Vec<_> = self.env.iter().cloned().chain(ids).collect();
        let config = &self.config;
        let started = Session::spawn(
            &config.shell,
            &config.shell_args,
            cwd,
            &env,
            COLS,
            ROWS,
            config.scrollback_limit,
        )
        .and_then(|(session, events)| {
            drain(tab, events, Arc::downgrade(&self.state)).map(|()| session)
        });
        match started {
            Ok(session) => {
                state
                    .tree
                    .set_pid(tab, session.pid())
                    .expect("the tab was just added");
                state.sessions.insert(tab, Arc::new(session));
                Ok(())
            }
            Err(err) => {
                let _ = state.tree.tab_close(Some(tab));
                Err(format!("cannot start {}: {err}", config.shell))
            }
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }
}

impl State {
    /// Takes the tab, and its pane and workspace when last, out of the tree,
    /// and gives their sessions, to end once the lock is released.
    fn close(&mut self, tab: Option<TabId>) -> Result<Vec<Arc<Session>>, TreeError> {
        let tabs = self.tree.tab_close(tab)?;
        Ok(tabs
            .iter()
            .filter_map(|tab| self.sessions.remove(tab))
            .collect())
    }

    fn tree_line(&self) -> Arc<[u8]> {
        let mut line = Vec::new();
        let tree = DaemonMessage::Tree {
            tree: self.tree.clone(),
        };
        write_message(&mut line, &tree).expect("a tree has only string keys");
        line.into()
    }
}

/// Ends each session, whoever else still holds it: a closing shell has a
/// grace period, and only the caller waits for it.
fn end(sessions: Vec<Arc<Session>>) {
    for session in sessions {
        session.end();
    }
}

/// Ends its subscriber's thread when dropped.
pub struct Subscription(Arc<Mailbox>);

impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// The newest tree a subscriber's thread has not written yet.
#[derive(Default)]
struct Mailbox {
    slot: Mutex<Slot>,
    filled: Condvar,
}

#[derive(Default)]
enum Slot {
    #[default]
    Waiting,
    Ready(Arc<[u8]>),
    Closed,
}

impl Mailbox {
    /// Replaces any tree not yet taken; false once closed.
    fn put(&self, line: &Arc<[u8]>) -> bool {
        let mut slot = lock(&self.slot);
        if matches!(*slot, Slot::Closed) {
            return false;
        }
        *slot = Slot::Ready(Arc::clone(line));
        self.filled.notify_one();
        true
    }

    /// Waits for the next tree; `None` once closed.
    fn take(&self) -> Option<Arc<[u8]>> {
        let mut slot = lock(&self.slot);
        loop {
            match std::mem::take(&mut *slot) {
                Slot::Waiting => {
                    slot = self
                        .filled
                        .wait(slot)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                Slot::Ready(line) => return Some(line),
                Slot::Closed => {
                    *slot = Slot::Closed;
                    return None;
                }
            }
        }
    }

    fn close(&self) {
        *lock(&self.slot) = Slot::Closed;
        self.filled.notify_one();
    }

    fn is_closed(&self) -> bool {
        matches!(*lock(&self.slot), Slot::Closed)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The selected workspace, its focused pane and that pane's active tab.
fn focused(tree: &Tree) -> Option<(WorkspaceId, PaneId, TabId)> {
    let workspace = tree.workspace(tree.window.selected_workspace?)?;
    let pane = workspace.pane(workspace.focused_pane)?;
    Some((workspace.id, pane.id, pane.active_tab))
}

fn tree_error(err: TreeError) -> String {
    err.to_string()
}

/// Reads every event of a session as it comes, so no output queues in gisd.
/// When the session's reader hangs up, after `Exited` or with the program
/// unreaped, the thread closes the tab as `tab.close` does, unless it is
/// closed already, and ends.
fn drain(tab: TabId, events: Receiver<SessionEvent>, state: Weak<Mutex<State>>) -> io::Result<()> {
    thread::Builder::new()
        .name(format!("gisd-tab-{}", tab.0))
        .spawn(move || {
            for _ in events {}
            let Some(state) = state.upgrade() else {
                return;
            };
            let closed = {
                let mut state = lock(&state);
                if !state.sessions.contains_key(&tab) {
                    return;
                }
                let closed = state
                    .close(Some(tab))
                    .expect("a tab with a session is in the tree");
                Daemon::tree_changed(&mut state);
                closed
            };
            drop(state);
            end(closed);
        })
        .map(drop)
}

/// An action's `args`, checked against its `ArgSpec`s: each name is one of
/// them, each required one is there, ids are whole numbers and text is a string.
struct Args<'a>(&'a Map<String, Value>);

impl<'a> Args<'a> {
    fn parse(spec: &ActionSpec, args: &'a Map<String, Value>) -> Result<Args<'a>, String> {
        let action = spec.name;
        for (name, value) in args {
            let arg = spec
                .args
                .iter()
                .find(|arg| arg.name == name)
                .ok_or_else(|| format!("{action} has no arg {name}"))?;
            let (fits, kind) = match arg.kind {
                ArgKind::Id => (value.is_u64(), "an id, a whole number"),
                ArgKind::Text => (value.is_string(), "text, a string"),
            };
            if !fits {
                return Err(format!("arg {name} of {action} is {kind}, not {value}"));
            }
        }
        match spec
            .args
            .iter()
            .find(|arg| arg.required && !args.contains_key(arg.name))
        {
            Some(arg) => Err(format!("{action} needs arg {}", arg.name)),
            None => Ok(Args(args)),
        }
    }

    fn id(&self, name: &str) -> Option<u64> {
        self.0.get(name).and_then(Value::as_u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// A new empty folder, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "gisd-daemon-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A daemon whose shells start in an empty folder that is also their
    /// `HOME` and `ZDOTDIR`. Fields drop in order: the shells end first.
    struct Test {
        daemon: Daemon,
        dir: TempDir,
    }

    impl Test {
        fn new() -> Test {
            let dir = TempDir::new();
            let mut daemon = Daemon::new(&dir.0.join("gisd.sock"), Config::default());
            daemon.home = dir.0.clone();
            for name in ["HOME", "ZDOTDIR"] {
                daemon.env.push((name.into(), dir.0.clone().into()));
            }
            Test { daemon, dir }
        }

        fn ok(&self, action: &str, args: Value) -> Value {
            self.daemon
                .request(action, args.as_object().unwrap())
                .unwrap_or_else(|err| panic!("{action} {args}: {err}"))
        }

        fn error(&self, action: &str, args: Value) -> String {
            match self.daemon.request(action, args.as_object().unwrap()) {
                Ok(ok) => panic!("{action} {args} gave ok {ok}"),
                Err(err) => err,
            }
        }

        fn tab(&self, action: &str) -> TabId {
            TabId(self.ok(action, json!({}))["tab"].as_u64().unwrap())
        }

        fn pid(&self, tab: TabId) -> u32 {
            self.daemon.state().sessions[&tab].pid()
        }

        fn cwd(&self, tab: TabId) -> Option<PathBuf> {
            self.daemon.state().sessions[&tab].cwd()
        }
    }

    fn running(pid: u32) -> bool {
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    fn wait_for(within: Duration, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + within;
        while !done() {
            assert!(Instant::now() < deadline, "{what}: not after {within:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_shell_holds_its_tabs_ids_and_the_socket() {
        let test = Test::new();
        test.ok("workspace.new", json!({}));
        let state = test.daemon.state();
        let workspace = &state.tree.window.workspaces[0];
        let pane = &workspace.panes[0];
        let tab = pane.tabs[0].id;
        let expected = format!(
            "{} {} {} {}",
            workspace.id.0,
            pane.id.0,
            tab.0,
            test.dir.0.join("gisd.sock").display()
        );

        let session = &state.sessions[&tab];
        // Wide enough that the temporary socket path does not wrap.
        session.resize(240, 24).unwrap();
        session
            .write_input(b"echo $GIS_WORKSPACE_ID $GIS_PANE_ID $GIS_TAB_ID $GIS_SOCKET\r")
            .unwrap();
        let screen =
            || String::from_utf8_lossy(&session.terminal().screen_bytes().unwrap()).into_owned();
        wait_for(
            Duration::from_secs(10),
            &format!("the screen shows {expected:?}"),
            || screen().contains(&expected),
        );
    }

    #[test]
    fn a_new_tab_starts_in_the_focused_terminals_directory() {
        let test = Test::new();
        let first = test.tab("workspace.new");
        test.daemon.state().sessions[&first]
            .write_input(b"cd /private/tmp\r")
            .unwrap();
        let tmp = Some(PathBuf::from("/private/tmp"));
        wait_for(
            Duration::from_secs(10),
            "the first shell is in /private/tmp",
            || test.cwd(first) == tmp,
        );

        let second = test.tab("tab.new-terminal");
        let tree = test.daemon.state().tree.clone();
        let workspace = &tree.window.workspaces[0];
        let pane = workspace.pane(workspace.focused_pane).unwrap();
        let tabs: Vec<_> = pane.tabs.iter().map(|tab| tab.id).collect();
        assert_eq!(tabs, [first, second]);
        assert_eq!(pane.active_tab, second);
        let pid = test.pid(second);
        assert_ne!(pid, test.pid(first));
        assert!(running(pid), "the second shell runs");
        assert_eq!(
            pane.tabs[1].kind,
            gis_core::tree::TabKind::Terminal { pid: Some(pid) }
        );
        wait_for(
            Duration::from_secs(10),
            "the second shell is in /private/tmp",
            || test.cwd(second) == tmp,
        );
    }

    #[test]
    fn closing_a_tab_ends_its_shell() {
        let test = Test::new();
        let first = test.tab("workspace.new");
        let second = test.tab("tab.new-terminal");
        let (first_pid, second_pid) = (test.pid(first), test.pid(second));

        assert_eq!(test.ok("tab.close", json!({"tab": first.0})), json!({}));
        let tabs: Vec<_> = {
            let state = test.daemon.state();
            let workspaces = &state.tree.window.workspaces;
            assert_eq!(workspaces.len(), 1);
            assert_eq!(workspaces[0].panes.len(), 1);
            workspaces[0].panes[0]
                .tabs
                .iter()
                .map(|tab| tab.id)
                .collect()
        };
        assert_eq!(tabs, [second]);
        wait_for(Duration::from_secs(2), "the first shell exits", || {
            !running(first_pid)
        });
        assert!(running(second_pid), "the second shell still runs");

        assert_eq!(test.ok("tab.close", json!({})), json!({}));
        assert!(test.daemon.state().tree.window.workspaces.is_empty());
        wait_for(Duration::from_secs(2), "the second shell exits", || {
            !running(second_pid)
        });
    }

    #[test]
    fn closing_a_tab_ends_its_shell_while_another_holds_its_session() {
        let test = Test::new();
        let tab = test.tab("workspace.new");
        let pid = test.pid(tab);
        let held = test.daemon.session(tab).unwrap();

        test.ok("tab.close", json!({"tab": tab.0}));
        wait_for(Duration::from_secs(2), "the shell exits", || !running(pid));
        assert!(held.subscribe().is_ok(), "the held session still answers");
    }

    #[test]
    fn a_bad_tab_close_names_what_is_wrong_and_changes_nothing() {
        let test = Test::new();
        let tab = test.tab("workspace.new");
        let pid = test.pid(tab);
        let before = test.daemon.tree();

        let unknown = test.error("tab.close", json!({"tab": 999}));
        assert!(unknown.contains("tab 999"), "{unknown}");
        let kind = test.error("tab.close", json!({"tab": "1"}));
        assert!(
            kind.contains("arg tab") && kind.contains("an id") && kind.contains("\"1\""),
            "{kind}"
        );
        let extra = test.error("tab.close", json!({"pane": 1}));
        assert!(extra.contains("no arg pane"), "{extra}");

        assert_eq!(test.daemon.tree(), before);
        assert_eq!(test.daemon.state().sessions.len(), 1);
        assert!(running(pid), "the shell still runs");
    }
}

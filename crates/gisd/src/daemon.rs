use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::Duration;

use gis_config::Config;
use gis_core::actions::{self, ActionSpec, ArgKind, RunsIn};
use gis_core::tree::{PaneId, TabId, Tree, TreeError, WorkspaceId};
use gis_proto::{DaemonMessage, write_message};
use gis_term::{Session, SessionEvent};
use serde_json::{Map, Value, json};

/// The size a shell starts at, until a client attaches and resizes it.
const COLS: u16 = 80;
const ROWS: u16 = 24;

/// How long a tab's output stays quiet before its title, directory and
/// branch are read again.
const QUIET: Duration = Duration::from_millis(200);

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
    /// The last ticket a refresh took.
    refreshes: u64,
    /// The ticket of the last refresh that set each tab's values; a tab
    /// leaves with its session.
    refreshed: HashMap<TabId, u64>,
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
                refreshes: 0,
                refreshed: HashMap::new(),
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
            "workspace.new" => self
                .open(&self.home, |tree| {
                    tree.workspace_new();
                    Ok(())
                })
                .map(|(workspace, pane, tab)| {
                    json!({"workspace": workspace.0, "pane": pane.0, "tab": tab.0})
                }),
            "workspace.close" => {
                self.close(|tree| tree.workspace_close(args.id("workspace").map(WorkspaceId)))
            }
            "pane.split-right" => self.split(Tree::pane_split_right),
            "pane.split-down" => self.split(Tree::pane_split_down),
            "tab.new-terminal" => self
                .open(&self.focused_cwd(), |tree| tree.tab_new_terminal().map(drop))
                .map(|(_, _, tab)| json!({"tab": tab.0})),
            "tab.close" => self.close(|tree| tree.tab_close(args.id("tab").map(TabId))),
            name => self.change(name, &args),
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

    /// The pid of every terminal tab's shell, read under the lock and
    /// nothing else.
    pub fn shell_pids(&self) -> Vec<u32> {
        self.state()
            .sessions
            .values()
            .map(|session| session.pid())
            .collect()
    }

    /// The session of a terminal tab.
    pub fn session(&self, tab: TabId) -> Option<Arc<Session>> {
        self.state().sessions.get(&tab).cloned()
    }

    fn split(
        &self,
        split: fn(&mut Tree) -> Result<(PaneId, TabId), TreeError>,
    ) -> Result<Value, String> {
        let (_, pane, tab) = self.open(&self.focused_cwd(), |tree| split(tree).map(drop))?;
        Ok(json!({"pane": pane.0, "tab": tab.0}))
    }

    /// The focused terminal's directory, else home. Read before the state's
    /// lock is taken, because it locks the session.
    fn focused_cwd(&self) -> PathBuf {
        let tab = focused(&self.state().tree).map(|(_, _, tab)| tab);
        tab.and_then(|tab| self.session(tab))
            .and_then(|session| session.cwd())
            .unwrap_or_else(|| self.home.clone())
    }

    /// Adds a terminal tab with `add`, which focuses it, and starts its shell
    /// in `cwd`, with the shell's name as its title and `cwd` and its branch
    /// as its workspace's, all in the one tree the change sends. A shell
    /// that cannot start puts the window back as it was, so only the ids it
    /// spent show the attempt.
    fn open(
        &self,
        cwd: &Path,
        add: impl FnOnce(&mut Tree) -> Result<(), TreeError>,
    ) -> Result<(WorkspaceId, PaneId, TabId), String> {
        let title = program_name(&self.config.shell);
        let (directory, branch) = place(cwd);
        let mut state = self.state();
        let before = state.tree.window.clone();
        add(&mut state.tree).map_err(tree_error)?;
        let ids = focused(&state.tree).expect("an added tab is focused");
        match self.spawn(ids, cwd) {
            Ok(session) => {
                state
                    .tree
                    .set_pid(ids.2, session.pid())
                    .expect("the tab was just added");
                state
                    .tree
                    .set_tab_title(ids.2, &title)
                    .expect("the tab was just added");
                state
                    .tree
                    .set_directory(ids.0, Some(directory), branch)
                    .expect("the tab's workspace is in the tree");
                state.sessions.insert(ids.2, Arc::new(session));
                Daemon::tree_changed(&mut state);
                Ok(ids)
            }
            Err(err) => {
                state.tree.window = before;
                Err(format!("cannot start {}: {err}", self.config.shell))
            }
        }
    }

    fn close(
        &self,
        close: impl FnOnce(&mut Tree) -> Result<Vec<TabId>, TreeError>,
    ) -> Result<Value, String> {
        Daemon::close_tabs(&self.state, close).map_err(tree_error)?;
        Ok(json!({}))
    }

    /// Takes tabs out of the tree with `close`, and their sessions out of
    /// the state under the same lock, as a tab's drain thread relies on.
    /// The sessions end after the lock is released, whoever else still
    /// holds them: a closing shell has a grace period, and only the caller
    /// waits for it. Then each tab the close focused is refreshed.
    fn close_tabs(
        state: &Mutex<State>,
        close: impl FnOnce(&mut Tree) -> Result<Vec<TabId>, TreeError>,
    ) -> Result<(), TreeError> {
        let (closed, moved) = {
            let mut state = lock(state);
            let focus_before = focus(&state.tree);
            let closed = state.close(close)?;
            Daemon::tree_changed(&mut state);
            (closed, focus_moved(&focus_before, &focus(&state.tree)))
        };
        end(closed);
        Daemon::refresh_each(state, moved);
        Ok(())
    }

    fn change(&self, action: &str, args: &Args) -> Result<Value, String> {
        let moved = {
            let mut state = self.state();
            let focus_before = focus(&state.tree);
            change_layout(&mut state.tree, action, args)
                .ok_or_else(|| format!("gisd cannot run {action} yet"))?
                .map_err(tree_error)?;
            Daemon::tree_changed(&mut state);
            focus_moved(&focus_before, &focus(&state.tree))
        };
        Daemon::refresh_each(&self.state, moved);
        Ok(json!({}))
    }

    fn refresh_each(state: &Mutex<State>, tabs: Vec<TabId>) {
        for tab in tabs {
            Daemon::refresh(state, tab);
        }
    }

    /// Sets `tab`'s title and, when it is its workspace's focused tab, the
    /// workspace's directory and branch, and sends a tree when one of them
    /// changed. It reads the session and runs `git` with no lock held, and
    /// takes the state's lock only to take a ticket and to set the values.
    /// A tab closed meanwhile is left alone. Of two refreshes of one tab,
    /// the one that took its ticket later wins; the other sets nothing.
    fn refresh(state: &Mutex<State>, tab: TabId) {
        let (session, was_focused, ticket) = {
            let mut state = lock(state);
            let Some(session) = state.sessions.get(&tab).cloned() else {
                return;
            };
            state.refreshes += 1;
            let was_focused = focusing(&state.tree, tab).is_some();
            (session, was_focused, state.refreshes)
        };
        let title = session.title();
        let directory = was_focused.then(|| match session.cwd() {
            Some(cwd) => {
                let (directory, branch) = place(&cwd);
                (Some(directory), branch)
            }
            None => (None, None),
        });
        // Whoever closed the tab has ended its session, so this drop ends
        // and joins nothing.
        drop(session);

        let mut state = lock(state);
        let state = &mut *state;
        if !state.sessions.contains_key(&tab) {
            return;
        }
        let last = state.refreshed.entry(tab).or_default();
        if ticket < *last {
            return;
        }
        *last = ticket;
        let mut changed = state
            .tree
            .set_tab_title(tab, &title)
            .expect("a tab with a session is in the tree");
        if let Some((directory, branch)) = directory
            && let Some(workspace) = focusing(&state.tree, tab)
        {
            changed |= state
                .tree
                .set_directory(workspace, directory, branch)
                .expect("the workspace was just found");
        }
        if changed {
            Daemon::tree_changed(state);
        }
    }

    fn spawn(
        &self,
        (workspace, pane, tab): (WorkspaceId, PaneId, TabId),
        cwd: &Path,
    ) -> io::Result<Session> {
        let ids = [
            ("GIS_WORKSPACE_ID", workspace.0),
            ("GIS_PANE_ID", pane.0),
            ("GIS_TAB_ID", tab.0),
        ]
        .map(|(name, id)| (OsString::from(name), OsString::from(id.to_string())));
        let env: Vec<_> = self.env.iter().cloned().chain(ids).collect();
        let config = &self.config;
        let (session, events) = Session::spawn(
            &config.shell,
            &config.shell_args,
            cwd,
            &env,
            COLS,
            ROWS,
            config.scrollback_limit,
        )?;
        drain(tab, events, Arc::downgrade(&self.state))?;
        Ok(session)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }
}

impl State {
    /// Takes tabs out of the tree with `close`, and gives their sessions,
    /// to end once the lock is released.
    fn close(
        &mut self,
        close: impl FnOnce(&mut Tree) -> Result<Vec<TabId>, TreeError>,
    ) -> Result<Vec<Arc<Session>>, TreeError> {
        let tabs = close(&mut self.tree)?;
        for tab in &tabs {
            self.refreshed.remove(tab);
        }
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

/// `cwd` as the tree shows it, symbolic links resolved, and its branch.
fn place(cwd: &Path) -> (String, Option<String>) {
    let directory = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
    let branch = gis_git::branch(&directory);
    (directory.to_string_lossy().into_owned(), branch)
}

/// A program's file name, a terminal's title until the program sets one,
/// as `Session::title` gives it.
fn program_name(program: &str) -> String {
    let path = Path::new(program);
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// The workspace whose focused tab is `tab`.
fn focusing(tree: &Tree, tab: TabId) -> Option<WorkspaceId> {
    tree.window
        .workspaces
        .iter()
        .find(|workspace| {
            workspace
                .pane(workspace.focused_pane)
                .is_some_and(|pane| pane.active_tab == tab)
        })
        .map(|workspace| workspace.id)
}

/// The selected workspace's focused tab, and every workspace's.
fn focus(tree: &Tree) -> (Option<TabId>, Vec<TabId>) {
    let each = tree
        .window
        .workspaces
        .iter()
        .filter_map(|workspace| Some(workspace.pane(workspace.focused_pane)?.active_tab))
        .collect();
    (focused(tree).map(|(_, _, tab)| tab), each)
}

/// The tabs an action focused: each workspace's focused tab that was not
/// one before, and the selected workspace's when the action changed it.
fn focus_moved(
    (selected_before, before): &(Option<TabId>, Vec<TabId>),
    (selected, after): &(Option<TabId>, Vec<TabId>),
) -> Vec<TabId> {
    let mut tabs: Vec<TabId> = after
        .iter()
        .filter(|tab| !before.contains(tab))
        .copied()
        .collect();
    if let Some(tab) = *selected
        && *selected_before != Some(tab)
        && !tabs.contains(&tab)
    {
        tabs.push(tab);
    }
    tabs
}

/// Runs an action that changes only the tree's selection, focus, zoom,
/// ratios or titles; `None` for any other.
fn change_layout(tree: &mut Tree, action: &str, args: &Args) -> Option<Result<(), TreeError>> {
    Some(match action {
        "workspace.rename" => tree.workspace_rename(args.text("title")),
        "workspace.select" => tree.workspace_select(WorkspaceId(args.required_id("workspace"))),
        "workspace.next" => tree.workspace_next(),
        "workspace.previous" => tree.workspace_previous(),
        "pane.focus" => tree.pane_focus(PaneId(args.required_id("pane"))),
        "pane.focus-next" => tree.pane_focus_next(),
        "pane.focus-previous" => tree.pane_focus_previous(),
        "pane.zoom" => tree.pane_zoom(),
        "pane.equalize" => tree.pane_equalize(),
        "tab.select" => tree.tab_select(TabId(args.required_id("tab"))),
        "tab.next" => tree.tab_next(),
        "tab.previous" => tree.tab_previous(),
        _ => return None,
    })
}

fn tree_error(err: TreeError) -> String {
    err.to_string()
}

/// Reads every event of a session as it comes, so no output queues in gisd
/// longer than one refresh, and refreshes the tab once its output has been
/// quiet for `QUIET`. When the session's reader hangs up, after `Exited` or
/// with the program unreaped, the thread closes the tab as `tab.close`
/// does, unless it is closed already, and ends.
fn drain(tab: TabId, events: Receiver<SessionEvent>, state: Weak<Mutex<State>>) -> io::Result<()> {
    thread::Builder::new()
        .name(format!("gisd-tab-{}", tab.0))
        .spawn(move || {
            let mut heard = false;
            loop {
                let event = if heard {
                    events.recv_timeout(QUIET)
                } else {
                    events.recv().map_err(|_| RecvTimeoutError::Disconnected)
                };
                match event {
                    Ok(_) => heard = true,
                    Err(RecvTimeoutError::Timeout) => {
                        heard = false;
                        let Some(state) = state.upgrade() else {
                            return;
                        };
                        Daemon::refresh(&state, tab);
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            let Some(state) = state.upgrade() else {
                return;
            };
            // An error names the tab: it is closed already.
            let _ = Daemon::close_tabs(&state, |tree| tree.tab_close(Some(tab)));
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

    fn required_id(&self, name: &str) -> u64 {
        self.id(name).expect("parse checks each required arg")
    }

    fn text(&self, name: &str) -> &'a str {
        self.0
            .get(name)
            .and_then(Value::as_str)
            .expect("parse checks each required arg")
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

    use gis_core::tree::{Axis, SplitTree, Workspace};
    use std::collections::HashSet;

    fn split(axis: Axis, ratio: f32, a: SplitTree, b: SplitTree) -> SplitTree {
        SplitTree::Split {
            axis,
            ratio,
            children: Box::new([a, b]),
        }
    }

    fn leaf(pane: PaneId) -> SplitTree {
        SplitTree::Leaf(pane)
    }

    fn selected(tree: &Tree) -> &Workspace {
        tree.workspace(tree.window.selected_workspace.unwrap())
            .unwrap()
    }

    impl Test {
        fn tree(&self) -> Tree {
            self.daemon.state().tree.clone()
        }

        /// A subscriber with no thread: each tree sent stays in its slot.
        fn mailbox(&self) -> Arc<Mailbox> {
            let mailbox = Arc::new(Mailbox::default());
            self.daemon.state().subscribers.push(Arc::clone(&mailbox));
            mailbox
        }

        /// Panes A, B and C: the root split right into A and a split down
        /// of B and C, C focused. A's shell ran `cd /private/tmp` first.
        fn three_panes(&self) -> ([PaneId; 3], [TabId; 3], [Value; 2]) {
            let a_tab = self.tab("workspace.new");
            self.daemon.state().sessions[&a_tab]
                .write_input(b"cd /private/tmp\r")
                .unwrap();
            wait_for(
                Duration::from_secs(10),
                "the first shell is in /private/tmp",
                || self.cwd(a_tab) == Some(PathBuf::from("/private/tmp")),
            );
            let a = selected(&self.tree()).focused_pane;
            let right = self.ok("pane.split-right", json!({}));
            let down = self.ok("pane.split-down", json!({}));
            let id = |ok: &Value, key: &str| ok[key].as_u64().unwrap();
            (
                [a, PaneId(id(&right, "pane")), PaneId(id(&down, "pane"))],
                [a_tab, TabId(id(&right, "tab")), TabId(id(&down, "tab"))],
                [right, down],
            )
        }
    }

    /// The tree a subscriber was sent since the last call, if any.
    fn sent(mailbox: &Mailbox) -> Option<Tree> {
        match std::mem::take(&mut *lock(&mailbox.slot)) {
            Slot::Ready(line) => match serde_json::from_slice(&line).unwrap() {
                DaemonMessage::Tree { tree } => Some(tree),
                other => panic!("a subscriber was sent {other:?}"),
            },
            Slot::Waiting => None,
            Slot::Closed => panic!("the mailbox is closed"),
        }
    }

    #[test]
    fn criterion_1_splits_start_their_shells_in_the_focused_terminals_directory() {
        let test = Test::new();
        let mailbox = test.mailbox();
        let ([a, b, c], [_, b_tab, c_tab], [right, down]) = test.three_panes();

        assert_eq!(right, json!({"pane": b.0, "tab": b_tab.0}));
        assert_eq!(down, json!({"pane": c.0, "tab": c_tab.0}));
        let tree = test.tree();
        let workspace = selected(&tree);
        assert_eq!(
            workspace.root,
            split(
                Axis::Right,
                0.5,
                leaf(a),
                split(Axis::Down, 0.5, leaf(b), leaf(c))
            )
        );
        assert_eq!(workspace.focused_pane, c);
        assert_eq!(sent(&mailbox), Some(tree.clone()), "the last split's tree");
        for (pane, tab) in [(b, b_tab), (c, c_tab)] {
            let pane = workspace.pane(pane).unwrap();
            assert_eq!(pane.active_tab, tab);
            let pid = test.pid(tab);
            assert!(running(pid), "the shell of tab {} runs", tab.0);
            assert_eq!(
                pane.tabs[0].kind,
                gis_core::tree::TabKind::Terminal { pid: Some(pid) }
            );
            wait_for(
                Duration::from_secs(10),
                &format!("tab {}'s shell is in /private/tmp", tab.0),
                || test.cwd(tab) == Some(PathBuf::from("/private/tmp")),
            );
        }
    }

    #[test]
    fn criterion_2_focus_zoom_and_equalize() {
        let test = Test::new();
        let ([a, b, c], ..) = test.three_panes();
        let focused = || selected(&test.tree()).focused_pane;
        let zoomed = || selected(&test.tree()).zoomed_pane;

        assert_eq!(test.ok("pane.focus-next", json!({})), json!({}));
        assert_eq!(focused(), a);
        assert_eq!(test.ok("pane.focus-previous", json!({})), json!({}));
        assert_eq!(focused(), c);
        assert_eq!(test.ok("pane.focus", json!({"pane": b.0})), json!({}));
        assert_eq!(focused(), b);
        assert_eq!(test.ok("pane.zoom", json!({})), json!({}));
        assert_eq!(zoomed(), Some(b));
        assert_eq!(test.ok("pane.zoom", json!({})), json!({}));
        assert_eq!(zoomed(), None);

        test.daemon.state().tree.window.workspaces[0].root = split(
            Axis::Right,
            0.3,
            leaf(a),
            split(Axis::Down, 0.3, leaf(b), leaf(c)),
        );
        assert_eq!(test.ok("pane.equalize", json!({})), json!({}));
        assert_eq!(
            selected(&test.tree()).root,
            split(
                Axis::Right,
                0.5,
                leaf(a),
                split(Axis::Down, 0.5, leaf(b), leaf(c))
            )
        );
    }

    #[test]
    fn criterion_4_workspaces_step_select_rename_and_close() {
        let test = Test::new();
        let w1_tab = test.tab("workspace.new");
        test.tab("workspace.new");
        let tree = test.tree();
        let [w1, w2] = [0, 1].map(|i| tree.window.workspaces[i].id);
        let w1_pid = test.pid(w1_tab);
        let selected_id = || test.tree().window.selected_workspace;
        assert_eq!(selected_id(), Some(w2));

        assert_eq!(test.ok("workspace.next", json!({})), json!({}));
        assert_eq!(selected_id(), Some(w1));
        assert_eq!(test.ok("workspace.previous", json!({})), json!({}));
        assert_eq!(selected_id(), Some(w2));
        let select = json!({"workspace": w1.0});
        assert_eq!(test.ok("workspace.select", select), json!({}));
        assert_eq!(selected_id(), Some(w1));
        assert_eq!(
            test.ok("workspace.rename", json!({"title": "api"})),
            json!({})
        );
        assert_eq!(test.tree().workspace(w1).unwrap().title, "api");
        assert_eq!(test.tree().workspace(w2).unwrap().title, "Workspace 2");

        assert_eq!(test.ok("workspace.close", json!({})), json!({}));
        let tree = test.tree();
        let ids: Vec<_> = tree.window.workspaces.iter().map(|w| w.id).collect();
        assert_eq!(ids, [w2]);
        assert_eq!(tree.window.selected_workspace, Some(w2));
        assert!(!test.daemon.state().sessions.contains_key(&w1_tab));
        assert_eq!(test.daemon.state().sessions.len(), 1);
        assert!(
            !running(w1_pid),
            "W1's shell has ended when the close answers"
        );
    }

    #[test]
    fn criterion_6_tabs_step_and_select() {
        let test = Test::new();
        let first = test.tab("workspace.new");
        let second = test.tab("tab.new-terminal");
        let active = || {
            let tree = test.tree();
            let workspace = selected(&tree);
            workspace.pane(workspace.focused_pane).unwrap().active_tab
        };
        assert_eq!(active(), second);

        assert_eq!(test.ok("tab.next", json!({})), json!({}));
        assert_eq!(active(), first);
        assert_eq!(test.ok("tab.previous", json!({})), json!({}));
        assert_eq!(active(), second);
        assert_eq!(test.ok("tab.select", json!({"tab": first.0})), json!({}));
        assert_eq!(active(), first);
    }

    /// The fifteen actions of this issue, each with args of the right
    /// shape, and the errors they give on a tree with no workspace.
    const ON_NO_WORKSPACE: [(&str, &str, &str); 17] = [
        ("pane.split-right", "{}", "no workspace is selected"),
        ("pane.split-down", "{}", "no workspace is selected"),
        ("pane.focus", r#"{"pane": 999}"#, "no pane 999"),
        ("pane.focus-next", "{}", "no workspace is selected"),
        ("pane.focus-previous", "{}", "no workspace is selected"),
        ("pane.zoom", "{}", "no workspace is selected"),
        ("pane.equalize", "{}", "no workspace is selected"),
        ("workspace.close", "{}", "no workspace is selected"),
        (
            "workspace.close",
            r#"{"workspace": 999}"#,
            "no workspace 999",
        ),
        (
            "workspace.rename",
            r#"{"title": "api"}"#,
            "no workspace is selected",
        ),
        (
            "workspace.select",
            r#"{"workspace": 999}"#,
            "no workspace 999",
        ),
        ("workspace.next", "{}", "no workspace is selected"),
        ("workspace.previous", "{}", "no workspace is selected"),
        ("tab.select", r#"{"tab": 999}"#, "no tab 999"),
        ("tab.next", "{}", "no workspace is selected"),
        ("tab.previous", "{}", "no workspace is selected"),
        ("tab.close", "{}", "no workspace is selected"),
    ];

    /// Bad args, whatever the tree holds.
    const BAD_ARGS: [(&str, &str, &str); 13] = [
        ("pane.focus", "{}", "pane.focus needs arg pane"),
        (
            "workspace.select",
            "{}",
            "workspace.select needs arg workspace",
        ),
        ("tab.select", "{}", "tab.select needs arg tab"),
        ("workspace.rename", "{}", "workspace.rename needs arg title"),
        (
            "pane.focus",
            r#"{"pane": "1"}"#,
            r#"arg pane of pane.focus is an id, a whole number, not "1""#,
        ),
        (
            "workspace.select",
            r#"{"workspace": -1}"#,
            "arg workspace of workspace.select is an id, a whole number, not -1",
        ),
        (
            "tab.select",
            r#"{"tab": 1.5}"#,
            "arg tab of tab.select is an id, a whole number, not 1.5",
        ),
        (
            "workspace.close",
            r#"{"workspace": null}"#,
            "arg workspace of workspace.close is an id, a whole number, not null",
        ),
        (
            "workspace.rename",
            r#"{"title": 3}"#,
            "arg title of workspace.rename is text, a string, not 3",
        ),
        ("pane.zoom", r#"{"pane": 1}"#, "pane.zoom has no arg pane"),
        (
            "pane.split-right",
            r#"{"cwd": "/"}"#,
            "pane.split-right has no arg cwd",
        ),
        ("tab.next", r#"{"tab": 1}"#, "tab.next has no arg tab"),
        (
            "workspace.next",
            r#"{"workspace": 1}"#,
            "workspace.next has no arg workspace",
        ),
    ];

    /// Runs each request, which must fail with its error and leave the
    /// tree, the sessions and every subscriber as they were.
    fn each_fails(test: &Test, mailbox: &Mailbox, cases: &[(&str, &str, &str)]) {
        let before = test.daemon.tree();
        let sessions = test.daemon.state().sessions.len();
        for &(action, args, expected) in cases {
            let args: Value = serde_json::from_str(args).unwrap();
            assert_eq!(
                test.error(action, args.clone()),
                expected,
                "{action} {args}"
            );
            assert_eq!(
                test.daemon.tree(),
                before,
                "{action} {args} changed the tree"
            );
            assert_eq!(sent(mailbox), None, "{action} {args} sent a tree");
            assert_eq!(test.daemon.state().sessions.len(), sessions);
        }
    }

    #[test]
    fn a_bad_request_names_what_is_wrong_changes_nothing_and_sends_no_tree() {
        let test = Test::new();
        let mailbox = test.mailbox();
        each_fails(&test, &mailbox, &ON_NO_WORKSPACE);
        each_fails(&test, &mailbox, &BAD_ARGS);

        let tab = test.tab("workspace.new");
        test.ok("pane.split-right", json!({}));
        let tree = test.tree();
        let workspace = selected(&tree);
        let (w, pane) = (workspace.id.0, workspace.focused_pane.0);
        assert!(sent(&mailbox).is_some());
        let unknown = [
            ("pane.focus", json!({"pane": 999}), "no pane 999".to_owned()),
            (
                "pane.focus",
                json!({"pane": tab.0}),
                format!("no pane {}", tab.0),
            ),
            ("pane.focus", json!({"pane": w}), format!("no pane {w}")),
            ("tab.select", json!({"tab": 999}), "no tab 999".to_owned()),
            ("tab.select", json!({"tab": pane}), format!("no tab {pane}")),
            ("tab.close", json!({"tab": 999}), "no tab 999".to_owned()),
            (
                "workspace.select",
                json!({"workspace": 999}),
                "no workspace 999".to_owned(),
            ),
            (
                "workspace.select",
                json!({"workspace": pane}),
                format!("no workspace {pane}"),
            ),
            (
                "workspace.close",
                json!({"workspace": 999}),
                "no workspace 999".to_owned(),
            ),
            (
                "workspace.close",
                json!({"workspace": tab.0}),
                format!("no workspace {}", tab.0),
            ),
        ];
        let unknown: Vec<_> = unknown
            .iter()
            .map(|(action, args, error)| (*action, args.to_string(), error.clone()))
            .collect();
        let unknown: Vec<_> = unknown
            .iter()
            .map(|(action, args, error)| (*action, args.as_str(), error.as_str()))
            .collect();
        each_fails(&test, &mailbox, &unknown);
        each_fails(&test, &mailbox, &BAD_ARGS);
    }

    #[test]
    fn a_shell_that_cannot_start_leaves_the_window_as_it_was() {
        let mut test = Test::new();
        test.tab("workspace.new");
        test.tab("workspace.new");
        test.ok("workspace.previous", json!({}));
        test.ok("pane.zoom", json!({}));
        let mailbox = test.mailbox();
        let before = test.tree();
        test.daemon.config.shell = test.dir.0.join("no-shell").display().to_string();

        for action in [
            "pane.split-right",
            "pane.split-down",
            "tab.new-terminal",
            "workspace.new",
        ] {
            let err = test.error(action, json!({}));
            assert!(err.starts_with("cannot start "), "{action}: {err}");
            assert!(err.contains("no-shell"), "{action}: {err}");
            assert_eq!(
                test.tree().window,
                before.window,
                "{action} changed the window"
            );
            assert_eq!(sent(&mailbox), None, "{action} sent a tree");
            assert_eq!(test.daemon.state().sessions.len(), 2);
        }

        test.daemon.config.shell = Config::default().shell;
        let ok = test.ok("pane.split-right", json!({}));
        let tree = test.tree();
        let pane = ok["pane"].as_u64().unwrap();
        assert!(
            pane > before
                .window
                .workspaces
                .iter()
                .map(|w| w.id.0)
                .max()
                .unwrap(),
            "ids spent by the failed opens are not reused"
        );
        assert_eq!(selected(&tree).focused_pane, PaneId(pane));
        assert_eq!(selected(&tree).zoomed_pane, None);
    }

    /// A small fixed-seed generator: the same seed gives the same run.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    fn ids(tree: &Tree) -> Vec<u64> {
        let mut ids = vec![tree.window.id.0];
        for workspace in &tree.window.workspaces {
            ids.push(workspace.id.0);
            for pane in &workspace.panes {
                ids.push(pane.id.0);
                ids.extend(pane.tabs.iter().map(|tab| tab.id.0));
            }
        }
        ids
    }

    fn ratios(root: &SplitTree, out: &mut Vec<f32>) {
        if let SplitTree::Split {
            ratio, children, ..
        } = root
        {
            out.push(*ratio);
            children.iter().for_each(|child| ratios(child, out));
        }
    }

    /// What every tree must hold, whatever ran before.
    fn assert_whole(tree: &Tree, step: &str) {
        let window = &tree.window;
        match window.selected_workspace {
            None => assert!(window.workspaces.is_empty(), "{step}: none selected"),
            Some(id) => assert!(tree.workspace(id).is_some(), "{step}: selects {id:?}"),
        }
        let all = ids(tree);
        let unique: HashSet<_> = all.iter().collect();
        assert_eq!(unique.len(), all.len(), "{step}: an id twice in {all:?}");
        for workspace in &window.workspaces {
            let mut leaves = workspace.root.panes();
            let mut panes: Vec<_> = workspace.panes.iter().map(|p| p.id).collect();
            leaves.sort();
            panes.sort();
            assert!(!panes.is_empty(), "{step}: a workspace with no pane");
            assert_eq!(
                leaves, panes,
                "{step}: the split tree's leaves are its panes"
            );
            assert!(
                workspace.pane(workspace.focused_pane).is_some(),
                "{step}: focus"
            );
            assert!(
                workspace.zoomed_pane.is_none()
                    || workspace.zoomed_pane == Some(workspace.focused_pane),
                "{step}: zoomed {:?}, focused {:?}",
                workspace.zoomed_pane,
                workspace.focused_pane
            );
            for pane in &workspace.panes {
                assert!(!pane.tabs.is_empty(), "{step}: pane {:?} empty", pane.id);
                assert!(pane.tabs.iter().any(|tab| tab.id == pane.active_tab));
            }
            let mut found = Vec::new();
            ratios(&workspace.root, &mut found);
            assert_eq!(found.len() + 1, workspace.panes.len(), "{step}: splits");
            assert!(found.iter().all(|&r| r == 0.5), "{step}: ratios {found:?}");
        }
    }

    /// Runs `action` on a bare tree as `Daemon::request` does, with the
    /// `Tree` method in place of starting or ending a shell.
    fn run_on(tree: &mut Tree, action: &str, args: &Map<String, Value>) -> Result<(), String> {
        let spec = actions::find(action).unwrap();
        let args = Args::parse(spec, args)?;
        let done = match action {
            "workspace.new" => {
                tree.workspace_new();
                Ok(())
            }
            "workspace.close" => tree
                .workspace_close(args.id("workspace").map(WorkspaceId))
                .map(drop),
            "pane.split-right" => tree.pane_split_right().map(drop),
            "pane.split-down" => tree.pane_split_down().map(drop),
            "tab.new-terminal" => tree.tab_new_terminal().map(drop),
            "tab.close" => tree.tab_close(args.id("tab").map(TabId)).map(drop),
            _ => change_layout(tree, action, &args).expect(action),
        };
        done.map_err(tree_error)
    }

    #[test]
    fn any_sequence_of_actions_keeps_the_layout_whole() {
        let daemon_actions: Vec<_> = actions::CATALOG
            .iter()
            .filter(|spec| spec.runs_in == RunsIn::Daemon)
            .collect();
        for seed in 1..=300u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut tree = Tree::new();
            let mut ever: HashSet<u64> = ids(&tree).into_iter().collect();
            for step in 0..200 {
                let spec = daemon_actions[rng.below(daemon_actions.len())];
                if spec.name == "workspace.new" && tree.window.workspaces.len() > 3 {
                    continue;
                }
                let mut args = Map::new();
                for arg in spec.args {
                    if rng.below(4) == 0 {
                        continue;
                    }
                    let value = match arg.kind {
                        ArgKind::Text => json!(format!("title {step}")),
                        ArgKind::Id => {
                            let mut known: Vec<_> = ever.iter().copied().collect();
                            known.sort();
                            known.push(999);
                            json!(known[rng.below(known.len())])
                        }
                    };
                    args.insert(arg.name.to_owned(), value);
                }
                let what = format!("seed {seed} step {step}: {} {args:?}", spec.name);
                let before = tree.clone();
                let outcome = run_on(&mut tree, spec.name, &args);
                if outcome.is_err() {
                    assert_eq!(tree, before, "{what} failed and changed the tree");
                }
                assert_whole(&tree, &what);

                let before_ids: HashSet<_> = ids(&before).into_iter().collect();
                for id in ids(&tree) {
                    assert!(
                        before_ids.contains(&id) || !ever.contains(&id),
                        "{what}: id {id} is used again"
                    );
                    ever.insert(id);
                }
                if outcome.is_ok()
                    && let Some(id) = before.window.selected_workspace
                    && let (Some(was), Some(now)) = (before.workspace(id), tree.workspace(id))
                {
                    let zoom = match spec.name {
                        "pane.zoom" => Some(was.zoomed_pane.xor(Some(was.focused_pane))),
                        "pane.split-right" | "pane.split-down" => Some(None),
                        "pane.equalize" | "tab.next" | "tab.previous" | "tab.new-terminal"
                        | "workspace.rename" => Some(was.zoomed_pane),
                        _ => None,
                    };
                    if let Some(zoom) = zoom {
                        assert_eq!(now.zoomed_pane, zoom, "{what}: the zoom");
                    }
                }
            }
        }
    }

    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;

    /// The trees a subscriber on one end of a socket pair is sent.
    struct Trees {
        reader: BufReader<UnixStream>,
        line: Vec<u8>,
        _subscription: Subscription,
    }

    impl Trees {
        /// The next tree, if one arrives within `within`.
        fn next(&mut self, within: Duration) -> Option<Tree> {
            self.reader
                .get_ref()
                .set_read_timeout(Some(within.max(Duration::from_millis(1))))
                .unwrap();
            match self.reader.read_until(b'\n', &mut self.line) {
                Ok(0) => panic!("the subscriber's socket closed"),
                Ok(_) => {
                    let message = serde_json::from_slice(&self.line).unwrap();
                    self.line.clear();
                    match message {
                        DaemonMessage::Tree { tree } => Some(tree),
                        other => panic!("a subscriber was sent {other:?}"),
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => None,
                Err(err) => panic!("reading trees: {err}"),
            }
        }

        /// The first tree within `within` that `wanted` accepts.
        fn until(&mut self, within: Duration, what: &str, wanted: impl Fn(&Tree) -> bool) -> Tree {
            let deadline = Instant::now() + within;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "no tree where {what} within {within:?}");
                if let Some(tree) = self.next(left)
                    && wanted(&tree)
                {
                    return tree;
                }
            }
        }

        /// How many trees arrive before none has for `quiet`.
        fn count_until_quiet(&mut self, quiet: Duration) -> usize {
            std::iter::from_fn(|| self.next(quiet)).count()
        }
    }

    impl Test {
        fn trees(&self) -> Trees {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let subscription = self.daemon.subscribe(theirs).unwrap();
            let mut trees = Trees {
                reader: BufReader::new(ours),
                line: Vec::new(),
                _subscription: subscription,
            };
            trees.next(Duration::from_secs(10)).expect("the tree now");
            trees
        }

        /// Waits for the shell's prompt, then types `line` and a return.
        fn type_line(&self, tab: TabId, line: &str) {
            let session = self.daemon.session(tab).unwrap();
            wait_for(Duration::from_secs(10), "the shell's prompt", || {
                String::from_utf8_lossy(&session.terminal().screen_bytes().unwrap()).contains("% ")
            });
            session.write_input(format!("{line}\r").as_bytes()).unwrap();
        }
    }

    /// A folder where `git init -b gis-test` ran, with git's config and
    /// home of its own, by its canonical path.
    fn repository(dir: &TempDir) -> String {
        let repo = dir.0.join("repo");
        std::fs::create_dir(&repo).unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q", "-b", "gis-test"])
            .current_dir(&repo)
            .env("HOME", &dir.0)
            .env("GIT_CONFIG_GLOBAL", dir.0.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success());
        repo.canonicalize().unwrap().display().to_string()
    }

    fn workspace_shows(tree: &Tree, directory: &str, branch: Option<&str>) -> bool {
        let workspace = &tree.window.workspaces[0];
        workspace.directory.as_deref() == Some(directory) && workspace.branch.as_deref() == branch
    }

    fn title(tree: &Tree, tab: TabId) -> Option<&str> {
        let tabs = tree
            .window
            .workspaces
            .iter()
            .flat_map(|w| &w.panes)
            .flat_map(|p| &p.tabs);
        tabs.into_iter()
            .find(|t| t.id == tab)
            .map(|t| t.title.as_str())
    }

    /// Criterion 4's daemon: a subscriber, and the `workspace.new` shell in
    /// a repository on branch `gis-test`, shown in a tree within 2 s.
    fn in_repository() -> (Test, TempDir, String, Trees, TabId) {
        let test = Test::new();
        let dir = TempDir::new();
        let repo = repository(&dir);
        let mut trees = test.trees();
        let tab = test.tab("workspace.new");
        test.type_line(tab, &format!("cd '{repo}'"));
        trees.until(
            Duration::from_secs(2),
            &format!("the workspace is in {repo} on gis-test and the tab is zsh"),
            |tree| {
                workspace_shows(tree, &repo, Some("gis-test")) && title(tree, tab) == Some("zsh")
            },
        );
        (test, dir, repo, trees, tab)
    }

    #[test]
    fn refresh_criterion_4_a_workspace_shows_its_shells_directory_branch_and_title() {
        in_repository();
    }

    #[test]
    fn refresh_criterion_5_titles_arrive_once_output_is_quiet() {
        let (test, _dir, _repo, mut trees, tab) = in_repository();
        test.type_line(tab, r"printf '\e]2;gis title\a'");
        trees.until(Duration::from_secs(2), "the title is gis title", |tree| {
            title(tree, tab) == Some("gis title")
        });

        test.type_line(tab, "true");
        assert_eq!(
            trees.next(Duration::from_secs(1)),
            None,
            "a tree after true"
        );

        test.type_line(
            tab,
            r"for i in {1..100}; do printf '\e]2;t%d\a' $i; sleep 0.01; done",
        );
        let started = Instant::now();
        let mut count = 0;
        loop {
            let left = Duration::from_secs(10).saturating_sub(started.elapsed());
            let tree = trees.next(left).expect("t100 within 10 s");
            count += 1;
            if title(&tree, tab) == Some("t100") {
                break;
            }
        }
        count += trees.count_until_quiet(Duration::from_secs(1));
        assert!(count <= 3, "{count} trees for 100 titles");
    }

    /// Criterion 6's set-up: a second tab, focused, whose shell is in `/usr`.
    fn second_tab_in_usr() -> (Test, TempDir, String, Trees, TabId, TabId) {
        let (test, dir, repo, mut trees, first) = in_repository();
        let second = test.tab("tab.new-terminal");
        test.type_line(second, "cd /usr");
        trees.until(
            Duration::from_secs(2),
            "the workspace is in /usr, no branch",
            |tree| workspace_shows(tree, "/usr", None),
        );
        (test, dir, repo, trees, first, second)
    }

    #[test]
    fn refresh_criterion_6_the_workspace_follows_its_focused_tab() {
        let (test, _dir, repo, mut trees, first, _second) = second_tab_in_usr();
        test.ok("tab.select", json!({"tab": first.0}));
        trees.until(
            Duration::from_secs(2),
            "the workspace is back on gis-test",
            |tree| workspace_shows(tree, &repo, Some("gis-test")),
        );
    }

    #[test]
    fn a_focused_shell_that_exits_hands_the_workspace_to_the_tab_now_focused() {
        let (test, _dir, repo, mut trees, _first, second) = second_tab_in_usr();
        test.type_line(second, "exit");
        trees.until(
            Duration::from_secs(2),
            "the second tab is gone and the workspace is back on gis-test",
            |tree| title(tree, second).is_none() && workspace_shows(tree, &repo, Some("gis-test")),
        );
    }

    #[test]
    fn refresh_criterion_7_a_stuck_subscriber_holds_up_no_close() {
        let test = Arc::new(Test::new());
        let mut trees = test.trees();
        let (_stuck, theirs) = UnixStream::pair().unwrap();
        let _stuck_subscription = test.daemon.subscribe(theirs).unwrap();
        let tab = test.tab("workspace.new");
        let pid = test.pid(tab);

        test.type_line(
            tab,
            r"for i in {11..26}; do printf '\e]2;%d%s\a' $i ${(l:998::x:)}; sleep 0.25; done",
        );
        let last = format!("26{}", "x".repeat(998));
        trees.until(Duration::from_secs(30), "the last long title", |tree| {
            title(tree, tab) == Some(last.as_str())
        });

        let closing = Arc::clone(&test);
        let closed = thread::spawn(move || closing.ok("tab.close", json!({"tab": tab.0})));
        wait_for(Duration::from_secs(2), "the shell exits", || !running(pid));
        assert_eq!(closed.join().unwrap(), json!({}));
        let tree = trees
            .next(Duration::from_secs(2))
            .expect("a tree after the close");
        assert_eq!(title(&tree, tab), None, "the closed tab is in {tree:?}");
    }

    #[test]
    fn a_refresh_sets_nothing_for_a_closed_tab_or_after_a_later_refresh() {
        let test = Test::new();
        let first = test.tab("workspace.new");
        let second = test.tab("tab.new-terminal");
        test.ok("tab.close", json!({"tab": first.0}));
        let mailbox = test.mailbox();
        Daemon::refresh(&test.daemon.state, first);
        assert_eq!(sent(&mailbox), None, "a tree for a closed tab");
        assert!(!test.daemon.state().refreshed.contains_key(&first));

        {
            let mut state = test.daemon.state();
            state.tree.set_tab_title(second, "older").unwrap();
            state.refreshed.insert(second, u64::MAX);
        }
        Daemon::refresh(&test.daemon.state, second);
        assert_eq!(title(&test.tree(), second), Some("older"));
        assert_eq!(sent(&mailbox), None, "a tree from a refresh that lost");

        test.daemon.state().refreshed.insert(second, 0);
        Daemon::refresh(&test.daemon.state, second);
        assert_eq!(title(&test.tree(), second), Some("zsh"));
        assert_eq!(
            sent(&mailbox).map(|tree| title(&tree, second).map(str::to_owned)),
            Some(Some("zsh".to_owned()))
        );

        test.ok("tab.close", json!({}));
        assert!(test.daemon.state().refreshed.is_empty());
    }
}

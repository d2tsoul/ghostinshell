use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::mem;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::task::Poll;
use std::thread;

use gis_config::{Config, Keymap};
use gis_core::actions::{ActionSpec, RunsIn, find};
use gis_core::tree::{Pane, PaneId, TabId, TabKind, Tree, Workspace};
use gis_proto::{Client, ClientMessage, DaemonMessage, Frame, Outcome};
use gpui_kit::{
    App, Context, Entity, FocusHandle, IntoElement, KeyDownEvent, MouseDownEvent, Render,
    SharedString, StyledText, Subscription, Task, TextLayout, Window, canvas, div, prelude::*,
};
use serde_json::{Map, Value};

use crate::action::RunAction;
use crate::background_image::BackgroundImage;
use crate::chrome::ChromeColors;
use crate::command_palette::{CommandPalette, PaletteEvent};
use crate::hotkeys::{Route, catalog_keymap, route, stroke_text};
use crate::pane_view::PaneView;
use crate::reader::{DaemonInbox, FromDaemon};
use crate::sidebar::{Sidebar, home_folder, sidebar_rows};
use crate::terminal_element::hsla;
use crate::terminal_view::{Feed, TerminalView, WRITE_TIMEOUT};
use crate::workspace_view::{WorkspaceView, panes_on_screen};

/// Requests and `rows` sent and not yet answered that the connection keeps
/// the purpose of, to name it in an error. *First value.*
const SENT_LIMIT: usize = 64;

/// The window's root: while connected, the sidebar of the tree's workspaces
/// on the left and right of it the selected workspace, the tab it was made
/// with until the first tree, or that there is none; otherwise why there is
/// no connection.
pub struct RootView {
    config: Config,
    chrome: ChromeColors,
    connection: Option<Connection>,
    /// Why there is no terminal, or why the connection ended.
    message: Option<SharedString>,
    /// Drawn while the tree holds no workspace: the key that makes one.
    no_workspace: SharedString,
    drawn: TextLayout,
    /// The catalog's keys and the chord the last key began, if any. A chord
    /// ends at the next key down that is not a modifier, whatever it is,
    /// or at a mouse button pressed in the window; it has no timeout.
    keymap: Keymap,
    /// The last key down as text, reused for every key.
    stroke: String,
    /// Whether the last key down that was not a repeat was taken from the
    /// terminal; its repeats then are too.
    took_last: bool,
    /// The command palette, while it is open.
    palette: Option<Entity<CommandPalette>>,
    /// Holds focus when no terminal on screen does, so keys still reach the
    /// hotkeys. Made on the first draw.
    focus: Option<FocusHandle>,
    /// Focus moves at the next draw the palette is closed for: to the view
    /// of the tree's focused tab, or with none on screen to `RootView`.
    refocus: bool,
    #[cfg(test)]
    reported: Vec<String>,
}

struct Connection {
    link: Rc<Link>,
    /// The latest tree; none until the first.
    tree: Option<Tree>,
    /// One view per terminal tab on screen, by tab id; before the first
    /// tree, the tab `RootView` was made with, alone in a pane with an
    /// empty tab bar.
    views: Vec<(TabId, Entity<TerminalView>)>,
    /// The tab focus belongs to: the focused pane's active tab, while it
    /// has a view.
    focused: Option<TabId>,
    workspace: Entity<WorkspaceView>,
    sidebar: Entity<Sidebar>,
    /// The home folder, from `HOME` when the view was made.
    home: Option<PathBuf>,
    /// The actions the workspace view and the sidebar ask for, taken from
    /// the first draw on, when there is a window to run them in.
    actions: Option<[Subscription; 2]>,
    _reading: Task<()>,
}

/// The app's connection to `gisd` as its views share it: the client they
/// write to, and the one counter every `request` and every `rows` takes its
/// id from. The last holder to drop it ends the connection, which ends the
/// reader blocked reading a clone of it.
pub struct Link {
    client: Client,
    sent: RefCell<Sent>,
}

/// What an unanswered id asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Asked {
    Action(&'static str),
    Rows(TabId),
}

/// The last id taken, and the purpose of each id not yet answered, oldest
/// first. Past `SENT_LIMIT` the oldest is forgotten: an error answering it
/// later is written with its id alone.
#[derive(Default)]
struct Sent {
    last_id: u64,
    unanswered: VecDeque<(u64, Asked)>,
}

impl RootView {
    /// Shows `tab` with `config` over `client`, the connection the app
    /// writes to, fed by `inbox`, the reader of a clone of it, and
    /// subscribes to the tree; each tree then decides what is shown.
    pub fn new(
        config: Config,
        client: Client,
        tab: TabId,
        inbox: DaemonInbox,
        cx: &mut Context<Self>,
    ) -> RootView {
        BackgroundImage::install(&config, cx);
        let link = Rc::new(Link::new(client));
        let terminal = match TerminalView::new(tab, Rc::clone(&link), config.clone(), cx) {
            Ok(terminal) => cx.new(|_| terminal),
            Err(err) => return RootView::failed(config, format!("cannot make a terminal: {err}")),
        };
        link.send(&ClientMessage::Subscribe);
        let alone = Pane {
            id: PaneId(0),
            tabs: Vec::new(),
            active_tab: tab,
        };
        let alone = PaneView::new(&alone, true, Some(terminal.clone()));
        let workspace = cx.new(|cx| {
            let mut workspace = WorkspaceView::new(config.theme.clone());
            workspace.show_pane(alone, cx);
            workspace
        });
        let sidebar = cx.new(|_| Sidebar::new(config.theme.clone()));
        let reading = cx.spawn(async move |this, cx| {
            while let Some(batch) = inbox.next_batch().await {
                let shown = this.update(cx, |root, cx| {
                    for item in batch {
                        root.receive(item, cx);
                    }
                });
                if shown.is_err() {
                    break;
                }
                yield_now().await;
            }
        });
        let connection = Connection {
            link,
            tree: None,
            views: vec![(tab, terminal)],
            focused: Some(tab),
            workspace,
            sidebar,
            home: home_folder(std::env::var_os("HOME")),
            actions: None,
            _reading: reading,
        };
        let root = RootView::with(config, Some(connection), None);
        cx.set_global(root.chrome);
        root
    }

    /// Shows `error`: why the app has no connection to `gisd`.
    pub fn failed(config: Config, error: String) -> RootView {
        RootView::with(config, None, Some(error.into()))
    }

    fn with(
        config: Config,
        connection: Option<Connection>,
        message: Option<SharedString>,
    ) -> RootView {
        let key = find("workspace.new").and_then(|action| action.key);
        RootView {
            chrome: ChromeColors::new(&config.theme, &config),
            config,
            connection,
            message,
            no_workspace: format!(
                "No workspace: {} opens one.",
                key.unwrap_or("workspace.new")
            )
            .into(),
            drawn: TextLayout::default(),
            keymap: catalog_keymap(),
            stroke: String::new(),
            took_last: false,
            palette: None,
            focus: None,
            refocus: false,
            #[cfg(test)]
            reported: Vec::new(),
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Runs `action` with `args`: the one way a view runs an action. An
    /// action of `gisd` goes as a `request`, its `result` awaited by no one;
    /// with no connection, or once it ended, it is dropped. While the
    /// palette is open only `app.quit` runs. `terminal.copy` and
    /// `terminal.paste` act on the focused terminal, and with none do
    /// nothing.
    pub fn run_action(
        &mut self,
        action: &'static ActionSpec,
        args: Map<String, Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.is_some() && action.name != "app.quit" {
            return;
        }
        match (action.runs_in, action.name) {
            (RunsIn::Daemon, _) => {
                if let (Some(connection), None) = (&self.connection, &self.message) {
                    connection.link.request(action.name, args);
                }
            }
            (RunsIn::App, "app.quit") => cx.quit(),
            (RunsIn::App, "terminal.copy") => {
                if let Some(terminal) = self.focused_terminal(window, cx) {
                    terminal.update(cx, |terminal, cx| terminal.copy(cx));
                }
            }
            (RunsIn::App, "terminal.paste") => {
                if let Some(terminal) = self.focused_terminal(window, cx) {
                    terminal.update(cx, |terminal, cx| terminal.paste(cx));
                }
            }
            (RunsIn::App, "palette.open") => {
                let palette = cx.new(|cx| CommandPalette::new(self.config.theme.clone(), cx));
                cx.subscribe_in(
                    &palette,
                    window,
                    |root, _, event: &PaletteEvent, window, cx| {
                        root.palette = None;
                        cx.notify();
                        if let PaletteEvent::Run { action, args } = event {
                            root.run_action(action, args.clone(), window, cx);
                        }
                    },
                )
                .detach();
                self.palette = Some(palette);
                cx.notify();
            }
            (RunsIn::App, _) => {}
        }
    }

    /// The terminal `terminal.copy` and `terminal.paste` act on: the view
    /// of the tree's focused tab, while it holds the window's focus. None
    /// while the palette, `RootView` or nothing has focus.
    fn focused_terminal(&self, window: &Window, cx: &App) -> Option<Entity<TerminalView>> {
        let connection = self
            .connection
            .as_ref()
            .filter(|_| self.message.is_none())?;
        let view = connection.view(connection.focused?.0)?;
        let focus = view.read(cx).focus_handle()?;
        focus.is_focused(window).then(|| view.clone())
    }

    /// Routes a key down before the terminal sees it, and stops each key it
    /// takes, so that neither the terminal nor the input method gets it. A
    /// modifier alone is left to the terminal and leaves a chord pending. A
    /// repeat runs nothing: one press of a held `cmd+t` opens one tab.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.is_modifier_key() {
            return;
        }
        if event.is_held {
            if self.took_last {
                cx.stop_propagation();
            }
            return;
        }
        stroke_text(&event.keystroke, &mut self.stroke);
        let route = route(&mut self.keymap, &self.stroke);
        self.took_last = route != Route::Terminal;
        match route {
            Route::Terminal => {}
            Route::Held => cx.stop_propagation(),
            Route::Daemon(action) | Route::App(action) => {
                cx.stop_propagation();
                self.run_action(action, Map::new(), window, cx);
            }
        }
    }

    /// Takes one thing the reader handed over. A `screen`, `output`, `rows`
    /// or `lagged` goes to the view of its tab, and is dropped for a tab not
    /// on screen.
    pub fn receive(&mut self, item: FromDaemon, cx: &mut Context<Self>) {
        let Some(connection) = &mut self.connection else {
            return;
        };
        match item {
            FromDaemon::Screen { tab, bytes } => {
                if let Some(view) = connection.view(tab) {
                    view.update(cx, |view, cx| view.feed(Feed::Screen(&bytes), cx));
                }
            }
            FromDaemon::Output(frame) => {
                if let Some(view) = connection.view(frame.tab) {
                    view.update(cx, |view, cx| view.feed(Feed::Output(&frame.bytes), cx));
                }
            }
            FromDaemon::Rows {
                id,
                tab,
                from,
                count,
                history,
                bytes,
            } => {
                connection.link.sent.borrow_mut().forget(id);
                if let Some(view) = connection.view(tab) {
                    view.update(cx, |view, cx| {
                        let rows = Feed::Rows {
                            id,
                            from,
                            count,
                            history,
                            bytes: &bytes,
                        };
                        view.feed(rows, cx)
                    });
                }
            }
            FromDaemon::Lagged { tab } => {
                if let Some(view) = connection.view(tab) {
                    view.update(cx, |view, _| view.attach_again());
                }
            }
            FromDaemon::Message(DaemonMessage::Tree { tree }) => self.set_tree(tree, cx),
            FromDaemon::Message(DaemonMessage::Result { id, outcome }) => {
                let answer = connection.link.sent.borrow_mut().answered(id, &outcome);
                if let Some((asked, error)) = answer {
                    if let Some(Asked::Rows(tab)) = asked
                        && let Some(view) = connection.view(tab.0)
                    {
                        view.update(cx, |view, cx| view.rows_refused(id, cx));
                    }
                    self.report(error);
                }
            }
            FromDaemon::Ended(why) => {
                connection.show(None, Vec::new(), cx);
                self.message = Some(why.into());
                self.refocus = true;
                cx.notify();
            }
            FromDaemon::Message(_) => {}
        }
    }

    /// Shows `tree`'s selected workspace: keeps the view of each terminal
    /// tab on screen by its tab id, makes the missing ones and drops the
    /// rest, each sending `detach`. A tree equal to the last one changes
    /// nothing. Focus moves at the next draw when the focused tab changes.
    pub fn set_tree(&mut self, tree: Tree, cx: &mut Context<Self>) {
        let (Some(connection), None) = (&mut self.connection, &self.message) else {
            return;
        };
        if connection.tree.as_ref() == Some(&tree) {
            return;
        }
        let mut kept = mem::take(&mut connection.views);
        let mut panes = Vec::new();
        let mut focused = None;
        let workspace = selected(&tree);
        for pane in workspace.map(panes_on_screen).unwrap_or_default() {
            let tab = pane.tabs.iter().find(|tab| tab.id == pane.active_tab);
            let view = match tab.map(|tab| &tab.kind) {
                Some(TabKind::Terminal { .. }) => {
                    let id = pane.active_tab;
                    let view = match kept.iter().position(|(tab, _)| *tab == id) {
                        Some(at) => Some(kept.swap_remove(at).1),
                        None => connection.make_view(id, &self.config, cx),
                    };
                    if let Some(view) = &view {
                        connection.views.push((id, view.clone()));
                    }
                    view
                }
                None => None,
            };
            let is_focused = workspace.is_some_and(|w| w.focused_pane == pane.id);
            if is_focused && view.is_some() {
                focused = Some(pane.active_tab);
            }
            panes.push(PaneView::new(pane, is_focused, view));
        }
        connection.show(workspace, panes, cx);
        drop(kept);
        let rows = sidebar_rows(&tree, connection.home.as_deref());
        connection
            .sidebar
            .update(cx, |sidebar, cx| sidebar.show(rows, cx));
        if connection.focused != focused {
            connection.focused = focused;
            self.refocus = true;
        }
        connection.tree = Some(tree);
        cx.notify();
    }

    /// Writes an error line of the connection.
    fn report(&mut self, line: String) {
        eprintln!("{line}");
        #[cfg(test)]
        self.reported.push(line);
    }

    #[cfg(test)]
    pub(crate) fn terminal(&self) -> Option<&Entity<TerminalView>> {
        let connection = self.connection.as_ref()?;
        connection.view(connection.focused?.0)
    }
}

/// The workspace a tree shows: the selected one, or with none the first.
pub(crate) fn selected(tree: &Tree) -> Option<&Workspace> {
    let window = &tree.window;
    window
        .selected_workspace
        .and_then(|id| tree.workspace(id))
        .or(window.workspaces.first())
}

impl Connection {
    fn view(&self, tab: u64) -> Option<&Entity<TerminalView>> {
        self.views
            .iter()
            .find(|(id, _)| id.0 == tab)
            .map(|(_, view)| view)
    }

    fn make_view(
        &self,
        tab: TabId,
        config: &Config,
        cx: &mut Context<RootView>,
    ) -> Option<Entity<TerminalView>> {
        match TerminalView::new(tab, Rc::clone(&self.link), config.clone(), cx) {
            Ok(view) => Some(cx.new(|_| view)),
            Err(err) => {
                eprintln!(
                    "ghostinshell: cannot make a terminal for tab {}: {err}",
                    tab.0
                );
                None
            }
        }
    }

    /// Gives the workspace view `workspace` with `panes`; with none it
    /// shows nothing and every view not in `panes` is let go.
    fn show(
        &mut self,
        workspace: Option<&Workspace>,
        panes: Vec<PaneView>,
        cx: &mut Context<RootView>,
    ) {
        if workspace.is_none() {
            self.views.clear();
            self.focused = None;
        }
        self.workspace
            .update(cx, |view, cx| view.show(workspace, panes, cx));
    }
}

impl Link {
    /// Writes to `client` with `WRITE_TIMEOUT`.
    pub fn new(client: Client) -> Link {
        // macOS refuses a timeout on a connection `gisd` has already closed,
        // and a write to one fails at once.
        let _ = client.set_write_timeout(Some(WRITE_TIMEOUT));
        Link {
            client,
            sent: RefCell::default(),
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The next id on the connection, kept with what it asks.
    pub(crate) fn next_id(&self, asked: Asked) -> u64 {
        self.sent.borrow_mut().take(asked)
    }

    pub(crate) fn send(&self, message: &ClientMessage) {
        self.written(self.client.send(message));
    }

    pub(crate) fn send_frame(&self, frame: &Frame) {
        self.written(self.client.send_frame(frame));
    }

    /// Sends a frame that may be larger than the socket takes at once,
    /// such as a paste. The write timeout bounds each write, and a write
    /// that sent part of the frame starts the next one's afresh, so here a
    /// watch of its own shuts the connection once the whole frame has
    /// waited `WRITE_TIMEOUT`, which ends the write.
    pub(crate) fn send_large_frame(&self, frame: &Frame) {
        let (sent, sending) = mpsc::channel::<()>();
        let client = &self.client;
        let (result, gave_up) = thread::scope(|scope| {
            let watch = scope.spawn(move || {
                let gave_up = sending.recv_timeout(WRITE_TIMEOUT) == Err(RecvTimeoutError::Timeout);
                if gave_up {
                    let _ = client.shutdown();
                }
                gave_up
            });
            let result = self.client.send_frame(frame);
            drop(sent);
            (result, watch.join().unwrap_or(true))
        });
        if gave_up {
            eprintln!(
                "ghostinshell: gisd took no frame of {} bytes within {} s; closing the connection",
                frame.bytes.len(),
                WRITE_TIMEOUT.as_secs()
            );
        }
        self.written(result);
    }

    /// A write that failed may have sent part of a message or a frame, so
    /// the connection ends: the reader sees it end and the window says so,
    /// and every later write fails at once, dropped.
    fn written(&self, result: io::Result<()>) {
        let Err(err) = result else {
            return;
        };
        if err.kind() == io::ErrorKind::WouldBlock {
            eprintln!(
                "ghostinshell: gisd took nothing for {} s; closing the connection",
                WRITE_TIMEOUT.as_secs()
            );
        }
        let _ = self.client.shutdown();
    }

    /// Sends a `request` for `action`.
    fn request(&self, action: &'static str, args: Map<String, Value>) {
        let id = self.next_id(Asked::Action(action));
        self.send(&ClientMessage::Request {
            id,
            action: action.to_owned(),
            args,
        });
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.client.shutdown();
    }
}

impl Sent {
    fn take(&mut self, asked: Asked) -> u64 {
        self.last_id += 1;
        if self.unanswered.len() == SENT_LIMIT {
            self.unanswered.pop_front();
        }
        self.unanswered.push_back((self.last_id, asked));
        self.last_id
    }

    /// Forgets `id`, and returns what it was for.
    fn forget(&mut self, id: u64) -> Option<Asked> {
        let at = self.unanswered.iter().position(|(sent, _)| *sent == id)?;
        self.unanswered.remove(at).map(|(_, asked)| asked)
    }

    /// Forgets `id`; when `outcome` is an error, returns what `id` was for,
    /// if still kept, and the line to write.
    fn answered(&mut self, id: u64, outcome: &Outcome) -> Option<(Option<Asked>, String)> {
        let asked = self.forget(id);
        let Outcome::Error(error) = outcome else {
            return None;
        };
        let line = match asked {
            Some(Asked::Action(action)) => {
                format!("ghostinshell: gisd cannot run {action}: {error}")
            }
            Some(Asked::Rows(tab)) => {
                format!(
                    "ghostinshell: gisd cannot give rows of tab {}: {error}",
                    tab.0
                )
            }
            None => format!("ghostinshell: gisd answered request {id}: {error}"),
        };
        Some((asked, line))
    }
}

impl Render for RootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle()).clone();
        if let Some(connection) = &mut self.connection
            && connection.actions.is_none()
        {
            connection.actions = Some([
                cx.subscribe_in(
                    &connection.workspace,
                    window,
                    |root, _, event: &RunAction, window, cx| {
                        root.run_action(event.action, event.args.clone(), window, cx)
                    },
                ),
                cx.subscribe_in(
                    &connection.sidebar,
                    window,
                    |root, _, event: &RunAction, window, cx| {
                        root.run_action(event.action, event.args.clone(), window, cx)
                    },
                ),
            ]);
        }
        if self.palette.is_none() && (self.refocus || window.focused(cx).is_none()) {
            self.refocus = false;
            let terminal = self
                .connection
                .as_ref()
                .filter(|_| self.message.is_none())
                .and_then(|connection| connection.view(connection.focused?.0));
            let target = match terminal.and_then(|terminal| terminal.read(cx).focus_handle()) {
                Some(terminal) => terminal.clone(),
                None => focus.clone(),
            };
            window.focus(&target, cx);
        }
        let root = div()
            .relative()
            .size_full()
            .track_focus(&focus)
            .capture_key_down(cx.listener(Self::key_down))
            .capture_any_mouse_down(cx.listener(|root, _: &MouseDownEvent, window, _| {
                root.keymap.cancel();
                // Focus follows the tree: a click moves none itself.
                window.prevent_default();
            }));
        let text = match (&self.message, &self.connection) {
            (None, Some(connection)) => match &connection.tree {
                Some(tree) if selected(tree).is_none() => Some(self.no_workspace.clone()),
                _ => None,
            },
            (message, _) => Some(message.clone().unwrap_or_default()),
        };
        let text = text.map(|text| {
            let text = StyledText::new(text);
            self.drawn = text.layout().clone();
            div()
                .p_4()
                .when_some(self.chrome.floor, |text, floor| {
                    text.size_full()
                        .bg(floor)
                        .text_color(hsla(self.config.theme.foreground))
                })
                .child(text)
        });
        let root = match (&self.message, &self.connection) {
            (None, Some(connection)) => root.flex().child(connection.sidebar.clone()).child(
                div()
                    .debug_selector(|| "pane-area".to_owned())
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .map(|area| match text {
                        Some(text) => area.child(text),
                        None => area
                            .when(cx.has_global::<BackgroundImage>(), |area| {
                                // Ahead of the workspace: the area's bounds
                                // are taken before any terminal paints.
                                area.child(
                                    canvas(BackgroundImage::lay_out, |_, _, _, _| {})
                                        .absolute()
                                        .size_full(),
                                )
                            })
                            .child(connection.workspace.clone()),
                    }),
            ),
            _ => root.children(text),
        };
        root.children(self.palette.clone())
    }
}

/// Lets the window draw between batches of a busy connection.
async fn yield_now() {
    let mut yielded = false;
    poll_fn(|task| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        task.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use gis_config::{Config, Rgb, Theme};
    use gis_core::actions::find;
    use gis_core::tree::{
        Axis, Pane, PaneId, SplitTree, Tab, TabId, TabKind, Tree, Workspace, WorkspaceId,
    };
    use gis_proto::{Client, ClientMessage, DaemonMessage, Frame, Outcome};
    use gpui_kit::test::{TestInput, TestWindowExt};
    use gpui_kit::{
        AnyWindowHandle, AppContext, Background, Bounds, ClipboardItem, DevicePixels,
        ElementInputHandler, Entity, Hsla, KeyDownEvent, Keystroke, Modifiers, MouseButton,
        MouseDownEvent, Pixels, PlatformInput, Point, Quad, RenderImage, ScaledPixels, ScrollDelta,
        ScrollEvent, Size, TestAppContext, VisualTestContext, WindowHandle, font, point, px, size,
    };
    use serde_json::{Map, json};

    use super::{Asked, RootView, SENT_LIMIT, Sent};
    use crate::background_image::BackgroundImage;
    use crate::background_image::tests::{Folder, thirds};
    use crate::chrome::ChromeColors;
    use crate::chrome::tests::owners_config;
    use crate::command_palette::tests::mouse_down;
    use crate::fake_daemon::{DEADLINE, FakeDaemon, Received, tree_on};
    use crate::reader::{ReaderWatch, read_daemon};
    use crate::sidebar::{SIDEBAR_WIDTH, Sidebar};
    use crate::startup::tests::app_window;
    use crate::startup::{open_app_window, terminal_tab};
    use crate::tab_bar::TAB_BAR_HEIGHT;
    use crate::terminal_element::{cell_size, hsla};
    use crate::terminal_view::tests::{draw, pane_window_size, run_until};
    use crate::terminal_view::{PASTE_LIMIT, TerminalView, WRITE_TIMEOUT};

    /// A `RootView` with `config` on tab 3 of `daemon`, in a window sized for
    /// 80 by 24 cells of the default font, attached, its reader blocked
    /// reading; and a clone of its connection for the test to write on.
    fn attached(
        daemon: &FakeDaemon,
        config: Config,
        cx: &mut TestAppContext,
    ) -> (WindowHandle<RootView>, ReaderWatch, Client) {
        cx.executor().allow_parking();
        let client = daemon.connect();
        let writer = client.try_clone().unwrap();
        let test_writer = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let watch = inbox.watch();
        let window = cx.open_window(pane_window_size(80, 24, cx), |_, cx| {
            RootView::new(config, writer, TabId(3), inbox, cx)
        });
        draw(window, cx);
        daemon.wait_for("attach", |received| {
            received
                .iter()
                .any(|received| matches!(received, Received::Message(ClientMessage::Attach { .. })))
        });
        (window, watch, test_writer)
    }

    /// Everything `daemon` received once a `detach` for `marker`, a tab the
    /// view does not show, written after it on `client` arrived. Each read
    /// of a test takes a marker of its own.
    fn received_by(daemon: &FakeDaemon, client: &Client, marker: u64) -> Vec<Received> {
        let detach = Received::Message(ClientMessage::Detach { tab: marker });
        client.send(&ClientMessage::Detach { tab: marker }).unwrap();
        daemon.wait_for("the marker", |received| received.contains(&detach))
    }

    /// The action and arguments of each `request`, in the order they arrived.
    fn requests(received: &[Received]) -> Vec<(String, Map<String, serde_json::Value>)> {
        received
            .iter()
            .filter_map(|received| match received {
                Received::Message(ClientMessage::Request { action, args, .. }) => {
                    Some((action.clone(), args.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// The bytes of each input frame for tab 3.
    fn inputs(received: &[Received]) -> Vec<Vec<u8>> {
        received
            .iter()
            .filter_map(|received| match received {
                Received::Frame(frame) if frame.tab == 3 => Some(frame.bytes.clone()),
                _ => None,
            })
            .collect()
    }

    fn dispatch(window: WindowHandle<RootView>, event: PlatformInput, cx: &mut TestAppContext) {
        cx.update_window(window.into(), |_, window, cx| {
            window.dispatch_event(event, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn repeat(window: WindowHandle<RootView>, keystroke: &str, cx: &mut TestAppContext) {
        let keystroke = Keystroke::parse_with_os(keystroke, gpui_kit::OperatingSystem::Mac)
            .unwrap()
            .with_simulated_ime();
        let event = KeyDownEvent {
            keystroke,
            is_held: true,
            prefer_character_input: false,
        };
        dispatch(window, PlatformInput::KeyDown(event), cx);
    }

    fn ask(action: &str) -> (String, Map<String, serde_json::Value>) {
        (action.to_owned(), Map::new())
    }

    #[gpui_kit::test]
    fn criterion_6_a_key_and_a_chord_send_requests_and_no_input(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-hotkeys", tree_on(3), json!({}));
        let (window, _, client) = attached(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window.into(), "cmd-t cmd-k z");
        let received = received_by(&daemon, &client, 1001);
        assert_eq!(
            requests(&received),
            [ask("tab.new-terminal"), ask("pane.zoom")]
        );
        assert_eq!(inputs(&received), Vec::<Vec<u8>>::new());
    }

    #[gpui_kit::test]
    fn criterion_7_a_cancelled_chord_and_a_held_key_send_nothing(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-held", tree_on(3), json!({}));
        let (window, _, client) = attached(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window.into(), "cmd-k x cmd-c");
        let received = received_by(&daemon, &client, 1001);
        assert_eq!(requests(&received), []);
        assert_eq!(inputs(&received), Vec::<Vec<u8>>::new());

        cx.simulate_keystrokes(window.into(), "a");
        let received = received_by(&daemon, &client, 1002);
        assert_eq!(requests(&received), []);
        assert_eq!(inputs(&received), [b"a".to_vec()]);
    }

    #[gpui_kit::test]
    fn a_modifier_alone_keeps_a_chord_and_a_click_ends_it(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-chord-end", tree_on(3), json!({}));
        let (window, _, client) = attached(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window.into(), "cmd-k shift z");
        let received = received_by(&daemon, &client, 1001);
        assert_eq!(requests(&received), [ask("pane.zoom")]);
        assert_eq!(inputs(&received), Vec::<Vec<u8>>::new());

        cx.simulate_keystrokes(window.into(), "cmd-k");
        let click = MouseDownEvent {
            button: MouseButton::Left,
            position: point(px(SIDEBAR_WIDTH + 10.), px(40.)),
            modifiers: Modifiers::none(),
            click_count: 1,
            first_mouse: false,
        };
        dispatch(window, PlatformInput::MouseDown(click), cx);
        cx.simulate_keystrokes(window.into(), "z");
        let received = received_by(&daemon, &client, 1002);
        assert_eq!(requests(&received), [ask("pane.zoom")]);
        assert_eq!(inputs(&received), [b"z".to_vec()]);
    }

    #[gpui_kit::test]
    fn a_held_key_runs_its_action_once_and_types_nothing(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-repeat", tree_on(3), json!({}));
        let (window, _, client) = attached(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window.into(), "cmd-t");
        repeat(window, "cmd-t", cx);
        repeat(window, "cmd-t", cx);
        cx.simulate_keystrokes(window.into(), "cmd-k");
        repeat(window, "cmd-k", cx);
        cx.simulate_keystrokes(window.into(), "z");
        repeat(window, "z", cx);
        cx.simulate_keystrokes(window.into(), "a");
        repeat(window, "a", cx);
        let received = received_by(&daemon, &client, 1001);
        assert_eq!(
            requests(&received),
            [ask("tab.new-terminal"), ask("pane.zoom")]
        );
        assert_eq!(inputs(&received), [b"a".to_vec(), b"a".to_vec()]);
    }

    #[gpui_kit::test]
    fn actions_after_gisd_went_away_are_dropped(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-actions-closed", tree_on(3), json!({}));
        let (window, watch, _) = attached(&daemon, Config::default(), cx);
        daemon.close();
        run_until(window, cx, "the reader's end", |_| watch.ended());
        cx.simulate_keystrokes(window.into(), &["cmd-t cmd-k z"; 100].join(" "));
        window
            .read_with(cx, |root, _| assert!(root.message.is_some()))
            .unwrap();
    }

    #[gpui_kit::test]
    fn results_are_taken_and_an_error_names_its_action(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-results", tree_on(3), json!({}));
        let (window, _, client) = attached(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window.into(), "cmd-t");
        received_by(&daemon, &client, 1001);
        run_until(window, cx, "the ok result taken", |cx| {
            window
                .read_with(cx, |root, _| {
                    root.connection
                        .as_ref()
                        .unwrap()
                        .link
                        .sent
                        .borrow()
                        .unanswered
                        .is_empty()
                })
                .unwrap()
        });
        daemon.send(&DaemonMessage::Result {
            id: 777,
            outcome: Outcome::Error("no such request".into()),
        });
        daemon.send(&DaemonMessage::Result {
            id: 778,
            outcome: Outcome::Ok(json!(null)),
        });
        cx.simulate_keystrokes(window.into(), "a");
        received_by(&daemon, &client, 1002);
        cx.run_until_parked();
        window
            .read_with(cx, |root, _| assert!(root.message.is_none()))
            .unwrap();
    }

    #[test]
    fn an_error_result_is_one_line_with_what_its_id_asked() {
        let mut sent = Sent::default();
        assert_eq!(sent.take(Asked::Action("pane.zoom")), 1);
        assert_eq!(sent.take(Asked::Rows(TabId(21))), 2);
        assert_eq!(sent.take(Asked::Action("tab.new-terminal")), 3);
        let line = |answer: Option<(Option<Asked>, String)>| answer.map(|(_, line)| line);
        let error = Outcome::Error("not yet".into());
        assert_eq!(
            line(sent.answered(1, &error)).as_deref(),
            Some("ghostinshell: gisd cannot run pane.zoom: not yet")
        );
        assert_eq!(
            line(sent.answered(1, &error)).as_deref(),
            Some("ghostinshell: gisd answered request 1: not yet")
        );
        assert_eq!(
            sent.answered(2, &error),
            Some((
                Some(Asked::Rows(TabId(21))),
                "ghostinshell: gisd cannot give rows of tab 21: not yet".into()
            ))
        );
        assert_eq!(sent.answered(3, &Outcome::Ok(json!({}))), None);
        assert!(sent.unanswered.is_empty());

        for _ in 0..SENT_LIMIT * 2 {
            sent.take(Asked::Action("tab.close"));
        }
        assert_eq!(sent.unanswered.len(), SENT_LIMIT);
        assert_eq!(sent.unanswered[0].0, 3 + SENT_LIMIT as u64 + 1);
        assert_eq!(
            line(sent.answered(4, &error)).as_deref(),
            Some("ghostinshell: gisd answered request 4: not yet"),
            "the oldest, dropped when the list was full, is named by its id"
        );
    }

    #[gpui_kit::test]
    fn closing_the_window_ends_the_connection_and_the_reader(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-close", tree_on(3), json!({}));
        let (window, watch, _) = attached(&daemon, Config::default(), cx);
        assert!(!watch.ended());

        cx.update_window(window.into(), |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(
            daemon.end_of_file_within(Duration::from_secs(1)),
            "gisd read no end of file within 1 s"
        );
        let deadline = Instant::now() + DEADLINE;
        while !watch.ended() {
            assert!(Instant::now() < deadline, "the reader is still running");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[gpui_kit::test]
    fn a_daemon_that_goes_away_is_named(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-gone", tree_on(3), json!({}));
        let (window, _, _) = attached(&daemon, Config::default(), cx);
        daemon.close();
        run_until(window, cx, "the closed connection named", |cx| {
            window
                .read_with(cx, |root, _| {
                    root.message.is_some()
                        && root.drawn.text().contains("gisd closed the connection")
                })
                .unwrap()
        });
    }

    #[gpui_kit::test]
    fn criterion_7_a_larger_font_size_attaches_with_fewer_cols(cx: &mut TestAppContext) {
        let mut cols = Vec::new();
        for (name, font_size) in [("root-font-13", 13.0), ("root-font-26", 26.0)] {
            let daemon = FakeDaemon::start(name, tree_on(3), json!({}));
            let config = Config {
                font_size,
                ..Config::default()
            };
            let (window, _, _) = attached(&daemon, config, cx);
            let attach = daemon
                .received()
                .into_iter()
                .find_map(|received| match received {
                    Received::Message(ClientMessage::Attach { cols, .. }) => Some(cols),
                    _ => None,
                });
            cols.push(attach.unwrap());
            cx.update_window(window.into(), |_, window, _| window.remove_window())
                .unwrap();
            cx.run_until_parked();
        }
        assert!(cols[1] < cols[0], "attached with cols {cols:?}");
    }

    /// The palette in `root` and whether it has focus, or `None`; and
    /// whether the terminal view has focus.
    fn focus(
        window: AnyWindowHandle,
        root: &Entity<RootView>,
        cx: &mut TestAppContext,
    ) -> (Option<bool>, bool) {
        cx.update_window(window, |_, window, cx| {
            let focused = window.focused(cx);
            let root = root.read(cx);
            let palette = root
                .palette
                .as_ref()
                .map(|palette| Some(palette.read(cx).focus_handle()) == focused.as_ref());
            let terminal = root.terminal().unwrap().read(cx).focus_handle();
            (palette, focused.is_some() && terminal == focused.as_ref())
        })
        .unwrap()
    }

    fn query(root: &Entity<RootView>, cx: &TestAppContext) -> String {
        root.read_with(cx, |root, cx| {
            root.palette.as_ref().unwrap().read(cx).input().to_owned()
        })
    }

    #[gpui_kit::test]
    fn criterion_6_the_palette_takes_what_is_typed_and_gives_focus_back(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-palette-focus", tree_on(3), json!({}));
        let (window, root, client) = app_window(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window, "cmd-shift-p");
        cx.simulate_input(window, "abc");
        assert_eq!(focus(window, &root, cx), (Some(true), false));
        assert_eq!(query(&root, cx), "abc");
        let received = received_by(&daemon, &client, 1001);
        assert_eq!(requests(&received), []);
        assert_eq!(inputs(&received), Vec::<Vec<u8>>::new());

        cx.simulate_keystrokes(window, "escape");
        assert_eq!(focus(window, &root, cx), (None, true));
        cx.simulate_keystrokes(window, "a tab");
        let received = received_by(&daemon, &client, 1002);
        assert_eq!(requests(&received), []);
        assert_eq!(inputs(&received), [b"a".to_vec(), b"\t".to_vec()]);
    }

    #[gpui_kit::test]
    fn criterion_7_keys_run_nothing_while_the_palette_is_open_and_its_action_runs(
        cx: &mut TestAppContext,
    ) {
        let daemon = FakeDaemon::start("root-palette-keys", tree_on(3), json!({}));
        let (window, root, client) = app_window(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window, "cmd-shift-p");
        draw(window, cx);
        let opened = root.read_with(cx, |root, _| root.palette.clone().unwrap());
        cx.update_window(window, |_, window, cx| {
            let stack = window.context_stack();
            for key in ["tab", "shift-tab", "cmd-c"] {
                let stroke = Keystroke::parse(key).unwrap();
                let (bindings, _) = cx
                    .key_bindings()
                    .borrow()
                    .bindings_for_input(&[stroke], &stack);
                let actions: Vec<&str> = bindings.iter().map(|b| b.action().name()).collect();
                assert_eq!(actions, Vec::<&str>::new(), "{key} is bound in {stack:?}");
            }
        })
        .unwrap();
        cx.simulate_keystrokes(
            window,
            "tab shift-tab cmd-c cmd-t cmd-k z cmd-shift-p cmd-v",
        );
        assert_eq!(focus(window, &root, cx), (Some(true), false));
        assert_eq!(query(&root, cx), "");
        let again = root.read_with(cx, |root, _| root.palette.clone().unwrap());
        assert_eq!(again, opened, "cmd-shift-p opened a second palette");
        let received = received_by(&daemon, &client, 1001);
        assert_eq!(requests(&received), []);
        assert_eq!(inputs(&received), Vec::<Vec<u8>>::new());
        assert_eq!(cx.update(|cx| cx.read_from_clipboard()), None);

        cx.simulate_input(window, "split right");
        cx.simulate_keystrokes(window, "enter");
        assert_eq!(focus(window, &root, cx), (None, true));
        let received = received_by(&daemon, &client, 1002);
        assert_eq!(requests(&received), [ask("pane.split-right")]);
        assert_eq!(inputs(&received), Vec::<Vec<u8>>::new());
    }

    /// A mouse-down on the backdrop closes the palette and reaches nothing
    /// under it; one inside the palette closes nothing.
    #[gpui_kit::test]
    fn a_mouse_down_on_the_backdrop_closes_the_palette(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-palette-click", tree_on(3), json!({}));
        let (window, root, client) = app_window(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window, "cmd-shift-p");
        draw(window, cx);
        mouse_down(window, 320., 60., cx);
        assert_eq!(focus(window, &root, cx), (Some(true), false));
        mouse_down(window, 3., 3., cx);
        assert_eq!(focus(window, &root, cx), (None, true));
        let received = received_by(&daemon, &client, 1001);
        assert_eq!(requests(&received), []);
        assert_eq!(inputs(&received), Vec::<Vec<u8>>::new());
    }

    /// On the page that says why there is no connection nothing has focus;
    /// a palette opened there draws and closes without a panic.
    #[gpui_kit::test]
    fn the_palette_over_the_error_page_does_not_panic(cx: &mut TestAppContext) {
        let opening = cx.update(|cx| {
            open_app_window(None, &Config::default(), cx, |_, cx| {
                cx.new(|_| RootView::failed(Config::default(), "no gisd".into()))
            })
        });
        let (window, root) = cx.foreground_executor().block_test(opening).unwrap();
        cx.update_window(window, |_, window, cx| {
            root.update(cx, |root, cx| {
                root.run_action(find("palette.open").unwrap(), Map::new(), window, cx)
            })
        })
        .unwrap();
        draw(window, cx);
        cx.simulate_keystrokes(window, "x escape");
        mouse_down(window, 3., 3., cx);
        draw(window, cx);
        assert!(root.read_with(cx, |root, _| root.palette.is_none()));
    }

    #[gpui_kit::test]
    fn draws_the_error(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| {
            RootView::failed(Config::default(), "no gisd at /nowhere/gisd".into())
        });
        cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
        let text = window.read_with(cx, |view, _| view.drawn.text()).unwrap();
        assert!(text.contains("/nowhere/gisd"), "drew {text:?}");
    }

    const A: u64 = 10;
    const B: u64 = 20;
    const C: u64 = 30;
    const ZSH: u64 = 11;
    const VIM: u64 = 12;
    const B_TAB: u64 = 21;
    const C_TAB: u64 = 31;

    fn pane(id: u64, tabs: &[(u64, &str)], active: u64) -> Pane {
        Pane {
            id: PaneId(id),
            tabs: tabs
                .iter()
                .map(|&(id, title)| Tab {
                    id: TabId(id),
                    title: title.into(),
                    kind: TabKind::Terminal { pid: None },
                })
                .collect(),
            active_tab: TabId(active),
        }
    }

    fn leaf(id: u64) -> SplitTree {
        SplitTree::Leaf(PaneId(id))
    }

    fn split(axis: Axis, ratio: f32, first: SplitTree, second: SplitTree) -> SplitTree {
        SplitTree::Split {
            axis,
            ratio,
            children: Box::new([first, second]),
        }
    }

    fn workspace(id: u64, root: SplitTree, panes: Vec<Pane>, focused: u64) -> Workspace {
        Workspace {
            id: WorkspaceId(id),
            title: format!("Workspace {id}"),
            directory: None,
            branch: None,
            root,
            panes,
            focused_pane: PaneId(focused),
            zoomed_pane: None,
        }
    }

    /// A tree of `workspaces`, the first selected.
    fn tree_of(workspaces: Vec<Workspace>) -> Tree {
        let mut tree = Tree::new();
        tree.window.selected_workspace = workspaces.first().map(|w| w.id);
        tree.window.workspaces = workspaces;
        tree
    }

    /// Criterion 1's workspace: A, focused, with `zsh` and `vim`, `vim`
    /// active, beside B over C.
    fn three_panes() -> Tree {
        let root = split(
            Axis::Right,
            0.3,
            leaf(A),
            split(Axis::Down, 0.5, leaf(B), leaf(C)),
        );
        let panes = vec![
            pane(A, &[(ZSH, "zsh"), (VIM, "vim")], VIM),
            pane(B, &[(B_TAB, "b")], B_TAB),
            pane(C, &[(C_TAB, "c")], C_TAB),
        ];
        tree_of(vec![workspace(1, root, panes, A)])
    }

    /// `tree` with its first workspace changed by `change`.
    fn changed(tree: &Tree, change: impl FnOnce(&mut Workspace)) -> Tree {
        let mut tree = tree.clone();
        change(&mut tree.window.workspaces[0]);
        tree
    }

    /// A `RootView` on a `FakeDaemon` in a window from `open_app_window`,
    /// and what the test reads and writes through.
    struct Panes {
        daemon: FakeDaemon,
        window: AnyWindowHandle,
        root: Entity<RootView>,
        client: Client,
        /// How many things `daemon` had received at the last `news`.
        seen: usize,
        marker: u64,
        syncs: u64,
    }

    /// Runs the UI without drawing until `done`.
    fn settle(
        cx: &mut TestAppContext,
        what: &str,
        mut done: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        let deadline = Instant::now() + DEADLINE;
        loop {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            assert!(Instant::now() < deadline, "no {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    impl Panes {
        /// A `RootView` made on `tab` of a `FakeDaemon` serving `tree`, in a
        /// 1200 by 600 window, its workspace 1000 by 600 right of the
        /// sidebar, given the first tree before its first draw, then drawn.
        fn open(name: &str, tree: &Tree, tab: u64, cx: &mut TestAppContext) -> Panes {
            Panes::open_with(name, tree, tab, Config::default(), cx)
        }

        fn open_with(
            name: &str,
            tree: &Tree,
            tab: u64,
            config: Config,
            cx: &mut TestAppContext,
        ) -> Panes {
            cx.executor().allow_parking();
            let daemon = FakeDaemon::start(name, serde_json::to_value(tree).unwrap(), json!({}));
            let client = daemon.connect();
            let writer = client.try_clone().unwrap();
            let test_writer = client.try_clone().unwrap();
            let inbox = read_daemon(client).unwrap();
            let opening = cx.update(|cx| {
                open_app_window(
                    Some(size(px(1200.), px(600.))),
                    &config.clone(),
                    cx,
                    move |_, cx| cx.new(|cx| RootView::new(config, writer, TabId(tab), inbox, cx)),
                )
            });
            let (window, root) = cx.foreground_executor().block_test(opening).unwrap();
            settle(cx, "the first tree", |cx| {
                root.read_with(cx, |root, _| {
                    root.connection.as_ref().is_some_and(|c| c.tree.is_some())
                })
            });
            draw(window, cx);
            cx.run_until_parked();
            Panes {
                daemon,
                window,
                root,
                client: test_writer,
                seen: 0,
                marker: 1000,
                syncs: 0,
            }
        }

        /// Sends `tree` and runs until the view took it.
        fn tree(&mut self, tree: &Tree, cx: &mut TestAppContext) {
            self.daemon
                .send(&DaemonMessage::Tree { tree: tree.clone() });
            self.sync(cx);
        }

        /// Runs until the view took everything the daemon sent before.
        fn sync(&mut self, cx: &mut TestAppContext) {
            self.syncs += 1;
            let line = format!("sync {}", self.syncs);
            self.daemon.send(&DaemonMessage::Result {
                id: 1_000_000 + self.syncs,
                outcome: Outcome::Error(line.clone()),
            });
            let root = self.root.clone();
            run_until(self.window, cx, &line, |cx| {
                root.read_with(cx, |root, _| {
                    root.reported
                        .last()
                        .is_some_and(|last| last.ends_with(&line))
                })
            });
            cx.run_until_parked();
        }

        /// The messages `daemon` received since the last call, markers left out.
        fn news(&mut self) -> Vec<ClientMessage> {
            self.marker += 1;
            let received = received_by(&self.daemon, &self.client, self.marker);
            let news = received[self.seen..]
                .iter()
                .filter_map(|received| match received {
                    Received::Message(ClientMessage::Detach { tab }) if *tab >= 1000 => None,
                    Received::Message(ClientMessage::Hello { .. }) => None,
                    Received::Message(message) => Some(message.clone()),
                    Received::Frame(_) => None,
                })
                .collect();
            self.seen = received.len();
            news
        }

        /// The input frames `daemon` received since the last `news`, which
        /// this call is.
        fn frames(&mut self) -> Vec<(u64, Vec<u8>)> {
            self.marker += 1;
            let received = received_by(&self.daemon, &self.client, self.marker);
            let frames = received[self.seen..]
                .iter()
                .filter_map(|received| match received {
                    Received::Frame(frame) => Some((frame.tab, frame.bytes.clone())),
                    Received::Message(_) => None,
                })
                .collect();
            self.seen = received.len();
            frames
        }

        fn bounds(&self, selector: &'static str, cx: &mut TestAppContext) -> Bounds<Pixels> {
            VisualTestContext::from_window(self.window, cx)
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("nothing drawn as {selector}"))
        }

        /// The tabs with a view, in layout order.
        fn views(&self, cx: &TestAppContext) -> Vec<u64> {
            self.root.read_with(cx, |root, _| {
                let connection = root.connection.as_ref().unwrap();
                connection.views.iter().map(|(tab, _)| tab.0).collect()
            })
        }

        fn view(&self, tab: u64, cx: &TestAppContext) -> Entity<TerminalView> {
            self.root.read_with(cx, |root, _| {
                root.connection.as_ref().unwrap().view(tab).unwrap().clone()
            })
        }

        /// What has focus: `root`, `palette`, `tab <id>` or `nothing`.
        fn focus(&self, cx: &mut TestAppContext) -> String {
            let root = self.root.clone();
            cx.update_window(self.window, |_, window, cx| {
                let Some(focused) = window.focused(cx) else {
                    return "nothing".to_owned();
                };
                let root = root.read(cx);
                if root.focus.as_ref() == Some(&focused) {
                    return "root".to_owned();
                }
                if let Some(palette) = &root.palette
                    && palette.read(cx).focus_handle() == &focused
                {
                    return "palette".to_owned();
                }
                let connection = root.connection.as_ref().unwrap();
                for (tab, view) in &connection.views {
                    if view.read(cx).focus_handle() == Some(&focused) {
                        return format!("tab {}", tab.0);
                    }
                }
                "elsewhere".to_owned()
            })
            .unwrap()
        }

        fn draw(&self, cx: &mut TestAppContext) {
            draw(self.window, cx);
            cx.run_until_parked();
        }

        fn row_0(&self, tab: u64, cx: &TestAppContext) -> String {
            let view = self.view(tab, cx);
            view.read_with(cx, |view, _| view.grid().row_text(0).trim_end().to_owned())
        }

        fn sidebar(&self, cx: &TestAppContext) -> Entity<Sidebar> {
            self.root.read_with(cx, |root, _| {
                root.connection.as_ref().unwrap().sidebar.clone()
            })
        }

        /// The lines each row on screen laid out at the last draw, by
        /// workspace id.
        fn rows_drawn(&self, cx: &TestAppContext) -> Vec<(u64, Vec<String>)> {
            self.sidebar(cx).read_with(cx, |sidebar, _| sidebar.drawn())
        }

        /// Every line the sidebar laid out at the last draw.
        fn sidebar_text(&self, cx: &TestAppContext) -> Vec<String> {
            self.rows_drawn(cx)
                .into_iter()
                .flat_map(|(_, lines)| lines)
                .collect()
        }

        /// The bounds of workspace `id`'s row, if drawn.
        fn row(&self, id: u64, cx: &mut TestAppContext) -> Option<Bounds<Pixels>> {
            let selector: &'static str = Box::leak(format!("workspace-{id}").into_boxed_str());
            VisualTestContext::from_window(self.window, cx).debug_bounds(selector)
        }
    }

    /// Bounds as whole pixels: x, y, width, height.
    fn whole(bounds: Bounds<Pixels>) -> (i32, i32, i32, i32) {
        let round = |pixels: Pixels| f32::from(pixels).round() as i32;
        (
            round(bounds.origin.x),
            round(bounds.origin.y),
            round(bounds.size.width),
            round(bounds.size.height),
        )
    }

    /// The cells a pane of `bounds` gives its terminal, below its tab bar
    /// and inside its 1 px border.
    fn cells(bounds: Bounds<Pixels>, cx: &TestAppContext) -> (u16, u16) {
        let config = Config::default();
        let cell = cell_size(
            cx.text_system(),
            &font(config.font_family),
            px(config.font_size),
        );
        let width = bounds.size.width - px(2.);
        let height = bounds.size.height - px(2. + TAB_BAR_HEIGHT);
        (
            (width / cell.width).floor() as u16,
            (height / cell.height).floor() as u16,
        )
    }

    fn attach(tab: u64, (cols, rows): (u16, u16)) -> ClientMessage {
        ClientMessage::Attach { tab, cols, rows }
    }

    fn resize(tab: u64, (cols, rows): (u16, u16)) -> ClientMessage {
        ClientMessage::Resize { tab, cols, rows }
    }

    fn detach(tab: u64) -> ClientMessage {
        ClientMessage::Detach { tab }
    }

    /// Grouped by tab, each tab's messages in the order they were sent, so
    /// that only the order views are made and dropped in does not matter.
    fn by_tab(mut messages: Vec<ClientMessage>) -> Vec<ClientMessage> {
        let key = |message: &ClientMessage| match message {
            ClientMessage::Attach { tab, .. }
            | ClientMessage::Resize { tab, .. }
            | ClientMessage::Detach { tab } => *tab,
            _ => u64::MAX,
        };
        messages.sort_by_key(key);
        messages
    }

    /// The cells of the pane `RootView` shows its tab in until the first
    /// tree: the whole 1000 by 600 right of the sidebar.
    fn window_cells(cx: &TestAppContext) -> (u16, u16) {
        cells(
            Bounds::new(point(px(SIDEBAR_WIDTH), px(0.)), size(px(1000.), px(600.))),
            cx,
        )
    }

    fn center(bounds: Bounds<Pixels>) -> Point<Pixels> {
        bounds.center()
    }

    fn click(window: AnyWindowHandle, at: Point<Pixels>, cx: &mut TestAppContext) {
        VisualTestContext::from_window(window, cx).simulate_click(at, Modifiers::none());
        cx.run_until_parked();
    }

    fn quads(window: AnyWindowHandle, cx: &mut TestAppContext) -> (Vec<Quad>, f32) {
        cx.update_window(window, |_, window, _| {
            (window.painted_quads(), window.scale_factor())
        })
        .unwrap()
    }

    fn request(action: &str, arg: &str, id: u64) -> ClientMessage {
        let mut args = Map::new();
        args.insert(arg.to_owned(), id.into());
        ClientMessage::Request {
            id: 0,
            action: action.to_owned(),
            args,
        }
    }

    /// The `request`s among `messages`, their ids set to 0.
    fn asked(messages: &[ClientMessage]) -> Vec<ClientMessage> {
        messages
            .iter()
            .filter_map(|message| match message {
                ClientMessage::Request { action, args, .. } => Some(ClientMessage::Request {
                    id: 0,
                    action: action.clone(),
                    args: args.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    #[gpui_kit::test]
    fn criterion_1_panes_are_drawn_at_their_ratios(cx: &mut TestAppContext) {
        let panes = Panes::open("panes-ratios", &three_panes(), VIM, cx);
        assert_eq!(whole(panes.bounds("pane-10", cx)), (200, 0, 300, 600));
        assert_eq!(whole(panes.bounds("pane-20", cx)), (500, 0, 700, 300));
        assert_eq!(whole(panes.bounds("pane-30", cx)), (500, 300, 700, 300));
    }

    #[gpui_kit::test]
    fn criterion_2_each_pane_attaches_its_tab_and_a_zoom_detaches_and_resizes(
        cx: &mut TestAppContext,
    ) {
        let tree = three_panes();
        let mut panes = Panes::open("panes-attach", &tree, VIM, cx);
        let size_of = |selector, panes: &Panes, cx: &mut TestAppContext| {
            cells(panes.bounds(selector, cx), cx)
        };
        let (a, b, c) = (
            size_of("pane-10", &panes, cx),
            size_of("pane-20", &panes, cx),
            size_of("pane-30", &panes, cx),
        );
        assert_eq!(
            by_tab(panes.news()),
            [
                attach(VIM, window_cells(cx)),
                resize(VIM, a),
                attach(B_TAB, b),
                attach(C_TAB, c),
                ClientMessage::Subscribe,
            ]
        );
        for _ in 0..5 {
            panes.draw(cx);
        }
        assert_eq!(panes.news(), []);

        let zoomed = changed(&tree, |w| {
            w.zoomed_pane = Some(PaneId(B));
            w.focused_pane = PaneId(B);
        });
        panes.tree(&zoomed, cx);
        panes.draw(cx);
        assert_eq!(whole(panes.bounds("pane-20", cx)), (200, 0, 1000, 600));
        let full = size_of("pane-20", &panes, cx);
        assert_eq!(
            by_tab(panes.news()),
            [detach(VIM), resize(B_TAB, full), detach(C_TAB)]
        );
        assert_eq!(panes.views(cx), [B_TAB]);

        panes.tree(&zoomed, cx);
        for _ in 0..5 {
            panes.draw(cx);
        }
        assert_eq!(panes.news(), []);
    }

    #[gpui_kit::test]
    fn criterion_3_tab_bars_and_borders_show_the_tree_and_clicks_send_actions(
        cx: &mut TestAppContext,
    ) {
        let tree = tree_of(vec![workspace(
            1,
            split(Axis::Right, 0.5, leaf(A), leaf(B)),
            vec![
                pane(A, &[(ZSH, "zsh"), (VIM, "vim")], VIM),
                pane(B, &[(B_TAB, "b")], B_TAB),
            ],
            A,
        )]);
        let mut panes = Panes::open("panes-bars", &tree, VIM, cx);
        let titles = panes.root.read_with(cx, |root, cx| {
            let workspace = root.connection.as_ref().unwrap().workspace.read(cx);
            let titles: Vec<String> = workspace.panes()[0]
                .tab_bar()
                .titles()
                .into_iter()
                .map(str::to_owned)
                .collect();
            titles
        });
        assert_eq!(titles, ["zsh", "vim"]);
        let (zsh, vim) = (panes.bounds("tab-11", cx), panes.bounds("tab-12", cx));
        assert!(
            zsh.right() <= vim.left() && zsh.top() == vim.top(),
            "{zsh:?} {vim:?}"
        );

        let theme = Config::default().theme;
        let (quads, scale) = quads(panes.window, cx);
        // A 1 px border is painted as quads at the pane's bounds filled
        // with its colour, one an edge.
        let border = |bounds: Bounds<Pixels>| {
            let bounds = bounds.scale(scale);
            let mut colours: Vec<Background> = Vec::new();
            for quad in quads.iter().filter(|quad| quad.bounds == bounds) {
                if !colours.contains(&quad.background) {
                    colours.push(quad.background);
                }
            }
            colours
        };
        let filled = |bounds: Bounds<Pixels>, colour: Rgb| {
            let bounds = bounds.scale(scale);
            let colour: Background = hsla(colour).into();
            quads
                .iter()
                .any(|quad| quad.bounds == bounds && quad.background == colour)
        };
        assert_eq!(
            border(panes.bounds("pane-10", cx)),
            [hsla(theme.pane_border_focused).into()]
        );
        assert_eq!(
            border(panes.bounds("pane-20", cx)),
            [hsla(theme.pane_border).into()]
        );
        assert!(filled(vim, theme.tab_active));
        assert!(!filled(zsh, theme.tab_active));
        let window = Bounds::new(point(px(0.), px(0.)), size(px(1200.), px(600.))).scale(scale);
        let full: Vec<_> = quads.iter().filter(|quad| quad.bounds == window).collect();
        assert_eq!(
            full.len(),
            1,
            "only gpui-kit's Root fills the window: {full:?}"
        );

        click(panes.window, center(zsh), cx);
        let on_b = center(panes.bounds("pane-20", cx));
        let down = MouseDownEvent {
            button: MouseButton::Left,
            position: on_b,
            modifiers: Modifiers::none(),
            click_count: 1,
            first_mouse: false,
        };
        let went_on = cx
            .update_window(panes.window, |_, window, cx| {
                window.dispatch_event(PlatformInput::MouseDown(down), cx)
            })
            .unwrap();
        assert!(
            went_on.propagate,
            "the mouse down on B's terminal was stopped"
        );
        cx.run_until_parked();
        assert_eq!(
            asked(&panes.news()),
            [
                request("tab.select", "tab", ZSH),
                request("pane.focus", "pane", B)
            ]
        );
    }

    #[gpui_kit::test]
    fn criterion_4_unzoomed_panes_attach_again_and_output_reaches_its_tab_only(
        cx: &mut TestAppContext,
    ) {
        let tree = three_panes();
        let mut panes = Panes::open("panes-unzoom", &tree, VIM, cx);
        let zoomed = changed(&tree, |w| w.zoomed_pane = Some(PaneId(B)));
        panes.tree(&zoomed, cx);
        panes.draw(cx);
        panes.news();

        panes.tree(&tree, cx);
        panes.draw(cx);
        let size_of = |selector, panes: &Panes, cx: &mut TestAppContext| {
            cells(panes.bounds(selector, cx), cx)
        };
        let (a, b, c) = (
            size_of("pane-10", &panes, cx),
            size_of("pane-20", &panes, cx),
            size_of("pane-30", &panes, cx),
        );
        assert_eq!(
            by_tab(panes.news()),
            [attach(VIM, a), resize(B_TAB, b), attach(C_TAB, c)]
        );
        assert_eq!(whole(panes.bounds("pane-10", cx)), (200, 0, 300, 600));
        assert_eq!(whole(panes.bounds("pane-20", cx)), (500, 0, 700, 300));
        assert_eq!(whole(panes.bounds("pane-30", cx)), (500, 300, 700, 300));

        for (tab, bytes) in [(99, &b"nowhere"[..]), (C_TAB, b"c only")] {
            panes.daemon.send_frame(&Frame {
                tab,
                bytes: bytes.to_vec(),
            });
        }
        run_until(panes.window, cx, "c only in C", |cx| {
            panes.row_0(C_TAB, cx) == "c only"
        });
        assert_eq!(panes.row_0(VIM, cx), "");
        assert_eq!(panes.row_0(B_TAB, cx), "");
        assert_eq!(panes.views(cx), [VIM, B_TAB, C_TAB]);
    }

    fn wheel_over(window: AnyWindowHandle, at: Point<Pixels>, cx: &mut TestAppContext) {
        VisualTestContext::from_window(window, cx).simulate_event(ScrollEvent {
            position: at,
            delta: ScrollDelta::Lines(point(0., 10.)),
            ..Default::default()
        });
        cx.run_until_parked();
    }

    fn rows_ids(messages: &[ClientMessage]) -> Vec<(u64, u64)> {
        messages
            .iter()
            .filter_map(|message| match message {
                ClientMessage::Rows { id, tab, .. } => Some((*id, *tab)),
                _ => None,
            })
            .collect()
    }

    #[gpui_kit::test]
    fn criterion_5_rows_and_requests_take_ids_from_one_counter(cx: &mut TestAppContext) {
        let mut panes = Panes::open("panes-ids", &three_panes(), VIM, cx);
        panes.news();
        wheel_over(panes.window, center(panes.bounds("pane-20", cx)), cx);
        cx.simulate_keystrokes(panes.window, "cmd-t");
        let news = panes.news();
        let rows = rows_ids(&news);
        let request = news.iter().find_map(|message| match message {
            ClientMessage::Request { id, action, .. } if action == "tab.new-terminal" => Some(*id),
            _ => None,
        });
        let (Some(request), [(rows, B_TAB)]) = (request, rows.as_slice()) else {
            panic!("no request and one rows of B's tab in {news:?}");
        };
        assert_ne!(*rows, request);

        panes.daemon.send(&DaemonMessage::Result {
            id: *rows,
            outcome: Outcome::Error("no rows today".into()),
        });
        panes.sync(cx);
        let reported = panes.root.read_with(cx, |root, _| root.reported.clone());
        assert_eq!(
            reported[0],
            format!("ghostinshell: gisd cannot give rows of tab {B_TAB}: no rows today")
        );
        assert!(
            !reported
                .iter()
                .any(|line| line.contains("tab.new-terminal"))
        );
        let live = panes
            .view(B_TAB, cx)
            .read_with(cx, |view, _| view.asked().is_none());
        assert!(live, "B's view still waits for the rows gisd refused");
    }

    #[gpui_kit::test]
    fn criterion_6_with_no_workspace_root_holds_focus_and_names_cmd_n(cx: &mut TestAppContext) {
        let mut panes = Panes::open("panes-none", &Tree::new(), 3, cx);
        let news = panes.news();
        let subscribes = news
            .iter()
            .filter(|message| **message == ClientMessage::Subscribe)
            .count();
        assert_eq!(subscribes, 1, "{news:?}");
        assert!(
            !news
                .iter()
                .any(|message| matches!(message, ClientMessage::GetTree { .. }))
        );
        let text = panes
            .root
            .read_with(cx, |root, _| root.drawn.text().to_string());
        assert!(text.contains("cmd+n"), "drew {text:?}");
        assert_eq!(panes.focus(cx), "root");
        assert_eq!(panes.views(cx), Vec::<u64>::new());

        cx.simulate_keystrokes(panes.window, "cmd-n");
        assert_eq!(
            asked(&panes.news()),
            [ClientMessage::Request {
                id: 0,
                action: "workspace.new".into(),
                args: Map::new(),
            }]
        );

        panes.tree(&serde_json::from_value(tree_on(5)).unwrap(), cx);
        panes.draw(cx);
        assert_eq!(panes.focus(cx), "tab 5");
    }

    #[gpui_kit::test]
    fn criterion_7_focus_follows_the_tree_but_never_leaves_the_palette(cx: &mut TestAppContext) {
        let tree = three_panes();
        let mut panes = Panes::open("panes-focus", &tree, VIM, cx);
        assert_eq!(panes.focus(cx), "tab 12");
        let a = panes.view(VIM, cx);
        let a_bounds = panes.bounds("pane-10", cx);
        let underlines = cx
            .update_window(panes.window, |_, window, cx| {
                let mut input =
                    TestInput::new(ElementInputHandler::new(a_bounds, a.clone()), window);
                input.compose_text(None, "に", None, cx);
                window.painted_underlines().len()
            })
            .unwrap();
        assert_eq!(underlines, 1, "nothing composed in A");

        let on_b = changed(&tree, |w| w.focused_pane = PaneId(B));
        panes.tree(&on_b, cx);
        panes.draw(cx);
        cx.simulate_keystrokes(panes.window, "x");
        assert_eq!(panes.frames(), [(B_TAB, b"x".to_vec())]);
        let underlines = cx
            .update_window(panes.window, |_, window, _| {
                window.painted_underlines().len()
            })
            .unwrap();
        assert_eq!(
            underlines, 0,
            "A's marked text is still drawn without focus"
        );
        assert!(a.read_with(cx, |a, _| a.marked().is_empty()));

        cx.simulate_keystrokes(panes.window, "cmd-shift-p");
        panes.draw(cx);
        assert_eq!(panes.focus(cx), "palette");
        let renamed = changed(&on_b, |w| w.panes[1].tabs[0].title = "renamed".into());
        panes.tree(&renamed, cx);
        panes.draw(cx);
        assert_eq!(panes.focus(cx), "palette");
        cx.simulate_keystrokes(panes.window, "escape");
        panes.draw(cx);
        assert_eq!(panes.focus(cx), "tab 21");

        let b_closed = changed(&renamed, |w| {
            w.root = split(Axis::Right, 0.3, leaf(A), leaf(C));
            w.panes.remove(1);
            w.focused_pane = PaneId(C);
        });
        panes.tree(&b_closed, cx);
        panes.draw(cx);
        assert_eq!(panes.focus(cx), "tab 31");
        cx.simulate_keystrokes(panes.window, "y");
        assert_eq!(panes.frames(), [(C_TAB, b"y".to_vec())]);

        panes.daemon.close();
        let root = panes.root.clone();
        run_until(panes.window, cx, "the closed connection", |cx| {
            root.read_with(cx, |root, _| root.message.is_some())
        });
        assert_eq!(panes.focus(cx), "root");
    }

    /// The palette took focus from C's view; a tree drops that view and
    /// focuses A while the palette is open: it keeps focus, and once it
    /// closes, A's view has it.
    #[gpui_kit::test]
    fn a_palette_closing_onto_a_dropped_view_gives_focus_to_the_trees(cx: &mut TestAppContext) {
        let tree = changed(&three_panes(), |w| w.focused_pane = PaneId(C));
        let mut panes = Panes::open("panes-palette-drop", &tree, C_TAB, cx);
        assert_eq!(panes.focus(cx), "tab 31");
        cx.simulate_keystrokes(panes.window, "cmd-shift-p");
        panes.draw(cx);
        let c_closed = changed(&tree, |w| {
            w.root = split(Axis::Right, 0.3, leaf(A), leaf(B));
            w.panes.remove(2);
            w.focused_pane = PaneId(A);
        });
        panes.tree(&c_closed, cx);
        panes.draw(cx);
        assert_eq!(panes.focus(cx), "palette");
        cx.simulate_keystrokes(panes.window, "escape");
        panes.draw(cx);
        assert_eq!(panes.focus(cx), "tab 12");
        cx.simulate_keystrokes(panes.window, "z");
        assert_eq!(panes.frames(), [(VIM, b"z".to_vec())]);
    }

    #[gpui_kit::test]
    fn a_focused_tab_off_screen_leaves_focus_on_root_and_another_workspace_swaps_views(
        cx: &mut TestAppContext,
    ) {
        let tree = three_panes();
        let mut panes = Panes::open("panes-hidden-focus", &tree, VIM, cx);
        panes.news();
        let zoomed_elsewhere = changed(&tree, |w| w.zoomed_pane = Some(PaneId(B)));
        panes.tree(&zoomed_elsewhere, cx);
        panes.draw(cx);
        assert_eq!(panes.views(cx), [B_TAB]);
        assert_eq!(panes.focus(cx), "root");
        cx.simulate_keystrokes(panes.window, "x cmd-t");
        let news = panes.news();
        assert_eq!(
            asked(&news),
            [ClientMessage::Request {
                id: 0,
                action: "tab.new-terminal".into(),
                args: Map::new(),
            }]
        );

        let mut two = tree.clone();
        two.window.workspaces.push(workspace(
            2,
            leaf(40),
            vec![pane(40, &[(41, "w2")], 41)],
            40,
        ));
        two.window.selected_workspace = Some(WorkspaceId(2));
        panes.tree(&two, cx);
        panes.draw(cx);
        let full = cells(panes.bounds("pane-40", cx), cx);
        assert_eq!(by_tab(panes.news()), [detach(B_TAB), attach(41, full)]);
        assert_eq!(panes.views(cx), [41]);
        assert_eq!(panes.focus(cx), "tab 41");
        assert_eq!(panes.frames(), []);
    }

    #[gpui_kit::test]
    fn a_pane_with_no_tabs_draws_its_bar_and_no_view(cx: &mut TestAppContext) {
        let tree = tree_of(vec![workspace(
            1,
            split(Axis::Right, 0.5, leaf(A), leaf(B)),
            vec![pane(A, &[(VIM, "vim")], VIM), pane(B, &[], 99)],
            B,
        )]);
        let mut panes = Panes::open("panes-empty-pane", &tree, VIM, cx);
        assert_eq!(whole(panes.bounds("pane-20", cx)), (700, 0, 500, 600));
        assert_eq!(panes.views(cx), [VIM]);
        assert_eq!(panes.focus(cx), "root");
        let a = cells(panes.bounds("pane-10", cx), cx);
        assert_eq!(
            by_tab(panes.news()),
            [
                attach(VIM, window_cells(cx)),
                resize(VIM, a),
                ClientMessage::Subscribe,
            ]
        );
    }

    #[gpui_kit::test]
    fn rows_and_a_screen_for_a_tab_hidden_while_in_flight_are_dropped(cx: &mut TestAppContext) {
        let tree = three_panes();
        let mut panes = Panes::open("panes-in-flight", &tree, VIM, cx);
        panes.news();
        wheel_over(panes.window, center(panes.bounds("pane-10", cx)), cx);
        let [(rows, VIM)] = rows_ids(&panes.news())[..] else {
            panic!("no rows for A's tab");
        };
        let zoomed = changed(&tree, |w| {
            w.zoomed_pane = Some(PaneId(B));
            w.focused_pane = PaneId(B);
        });
        panes.tree(&zoomed, cx);
        panes.draw(cx);
        panes.daemon.send(&DaemonMessage::Rows {
            id: rows,
            tab: VIM,
            from: 0,
            count: 0,
            history: 40,
        });
        panes.daemon.send_frame(&Frame {
            tab: VIM,
            bytes: Vec::new(),
        });
        panes.daemon.send_screen(VIM, b"hidden");
        panes.daemon.send_screen(C_TAB, b"hidden too");
        panes.sync(cx);
        panes.draw(cx);
        assert_eq!(panes.views(cx), [B_TAB]);
        let kept = panes.root.read_with(cx, |root, _| {
            let sent = root.connection.as_ref().unwrap().link.sent.borrow();
            sent.unanswered.iter().any(|(id, _)| *id == rows)
        });
        assert!(!kept, "the answered rows id is still kept");
        let news = panes.news();
        assert!(
            !news
                .iter()
                .any(|message| matches!(message, ClientMessage::Attach { .. })),
            "{news:?}"
        );
    }

    #[gpui_kit::test]
    fn a_tab_moving_to_another_pane_keeps_its_view(cx: &mut TestAppContext) {
        let tree = three_panes();
        let mut panes = Panes::open("panes-move", &tree, VIM, cx);
        panes.news();
        let before = panes.view(C_TAB, cx).entity_id();
        let moved = changed(&tree, |w| {
            w.root = split(Axis::Right, 0.3, leaf(A), leaf(B));
            let c = w.panes.remove(2);
            w.panes[0].tabs.extend(c.tabs);
            w.panes[0].active_tab = TabId(C_TAB);
        });
        panes.tree(&moved, cx);
        panes.draw(cx);
        let (a, b) = (
            cells(panes.bounds("pane-10", cx), cx),
            cells(panes.bounds("pane-20", cx), cx),
        );
        assert_eq!(
            by_tab(panes.news()),
            [detach(VIM), resize(B_TAB, b), resize(C_TAB, a)]
        );
        assert_eq!(panes.view(C_TAB, cx).entity_id(), before);
        assert_eq!(panes.views(cx), [C_TAB, B_TAB]);
    }

    #[gpui_kit::test]
    fn fifty_tabs_in_eight_panes_hold_eight_views_and_a_resize_sizes_only_those(
        cx: &mut TestAppContext,
    ) {
        let quarter = |first: u64| {
            split(
                Axis::Down,
                0.5,
                split(Axis::Right, 0.5, leaf(first), leaf(first + 1)),
                split(Axis::Right, 0.5, leaf(first + 2), leaf(first + 3)),
            )
        };
        let root = split(Axis::Right, 0.5, quarter(1), quarter(5));
        let mut next = 100;
        let panes_of: Vec<Pane> = (1..=8)
            .map(|id| {
                let count = if id <= 2 { 7 } else { 6 };
                let tabs: Vec<(u64, String)> = (0..count)
                    .map(|_| {
                        next += 1;
                        (next, format!("t{next}"))
                    })
                    .collect();
                let refs: Vec<(u64, &str)> = tabs
                    .iter()
                    .map(|(id, title)| (*id, title.as_str()))
                    .collect();
                pane(id, &refs, tabs.last().unwrap().0)
            })
            .collect();
        assert_eq!(panes_of.iter().map(|p| p.tabs.len()).sum::<usize>(), 50);
        let active: Vec<u64> = panes_of.iter().map(|p| p.active_tab.0).collect();
        let tree = tree_of(vec![workspace(1, root, panes_of, 1)]);
        let mut panes = Panes::open("panes-fifty", &tree, active[0], cx);
        assert_eq!(panes.views(cx), active);
        let attached: Vec<u64> = panes
            .news()
            .iter()
            .filter_map(|message| match message {
                ClientMessage::Attach { tab, .. } => Some(*tab),
                _ => None,
            })
            .collect();
        assert_eq!(attached.len(), 8);
        assert!(attached.iter().all(|tab| active.contains(tab)));

        cx.simulate_window_resize(panes.window, size(px(800.), px(500.)));
        panes.draw(cx);
        let news = panes.news();
        let mut resized: Vec<u64> = news
            .iter()
            .filter_map(|message| match message {
                ClientMessage::Resize { tab, .. } => Some(*tab),
                _ => None,
            })
            .collect();
        resized.sort();
        let mut expected = active.clone();
        expected.sort();
        assert_eq!(resized, expected, "{news:?}");
        assert_eq!(news.len(), 8, "{news:?}");
    }

    #[gpui_kit::test]
    fn clicks_send_actions_and_change_nothing_until_the_tree_comes(cx: &mut TestAppContext) {
        let tree = three_panes();
        let mut panes = Panes::open("panes-clicks", &tree, VIM, cx);
        panes.news();
        let zsh = center(panes.bounds("tab-11", cx));
        click(panes.window, zsh, cx);
        click(panes.window, zsh, cx);
        panes.draw(cx);
        assert_eq!(
            asked(&panes.news()),
            [
                request("tab.select", "tab", ZSH),
                request("tab.select", "tab", ZSH)
            ]
        );
        assert_eq!(panes.views(cx), [VIM, B_TAB, C_TAB]);
        assert_eq!(panes.focus(cx), "tab 12");
        let theme = Config::default().theme;
        let vim = panes.bounds("tab-12", cx);
        let (quads, scale) = quads(panes.window, cx);
        let active: Background = hsla(theme.tab_active).into();
        assert!(
            quads
                .iter()
                .any(|quad| quad.bounds == vim.scale(scale) && quad.background == active)
        );
    }

    #[gpui_kit::test]
    fn gisd_going_away_stops_every_view_and_later_input_sends_nothing(cx: &mut TestAppContext) {
        let panes = Panes::open("panes-gone", &three_panes(), VIM, cx);
        let (b, zsh) = (
            center(panes.bounds("pane-20", cx)),
            center(panes.bounds("tab-11", cx)),
        );
        panes.daemon.close();
        let root = panes.root.clone();
        let started = Instant::now();
        run_until(panes.window, cx, "the closed connection named", |cx| {
            root.read_with(cx, |root, _| {
                root.message.is_some() && root.drawn.text().contains("gisd closed the connection")
            })
        });
        assert_eq!(panes.views(cx), Vec::<u64>::new());
        let workspace_panes = root.read_with(cx, |root, cx| {
            let workspace = root.connection.as_ref().unwrap().workspace.read(cx);
            workspace.panes().len()
        });
        assert_eq!(workspace_panes, 0);
        let last_id = |cx: &TestAppContext| {
            root.read_with(cx, |root, _| {
                root.connection.as_ref().unwrap().link.sent.borrow().last_id
            })
        };
        let before = last_id(cx);
        cx.simulate_keystrokes(panes.window, "cmd-t x cmd-k z");
        click(panes.window, zsh, cx);
        click(panes.window, b, cx);
        panes.draw(cx);
        assert_eq!(last_id(cx), before);
        assert!(started.elapsed() < WRITE_TIMEOUT, "{:?}", started.elapsed());
        assert_eq!(panes.focus(cx), "root");
    }

    #[gpui_kit::test]
    fn closing_the_window_detaches_each_tab_once_then_ends_the_connection(cx: &mut TestAppContext) {
        let mut panes = Panes::open("panes-close", &three_panes(), VIM, cx);
        panes.news();
        drop(panes.root);
        cx.update_window(panes.window, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(panes.daemon.end_of_file_within(DEADLINE), "no end of file");
        let after: Vec<ClientMessage> = panes.daemon.received()[panes.seen..]
            .iter()
            .filter_map(|received| match received {
                Received::Message(message) => Some(message.clone()),
                Received::Frame(_) => None,
            })
            .collect();
        assert_eq!(by_tab(after), [detach(VIM), detach(B_TAB), detach(C_TAB)]);
    }

    /// The app's window from `open_app_window` on a `FakeDaemon` serving
    /// one pane with tab 3, its terminal showing one line, for criteria 4
    /// to 7.
    struct Shell {
        daemon: FakeDaemon,
        window: AnyWindowHandle,
        root: Entity<RootView>,
        client: Client,
        marker: u64,
        seen: usize,
        syncs: u64,
    }

    impl Shell {
        fn open(name: &str, line: &str, cx: &mut TestAppContext) -> Shell {
            let daemon = FakeDaemon::start(name, tree_on(3), json!({}));
            let (window, root, client) = app_window(&daemon, Config::default(), cx);
            daemon.send_screen(3, line.as_bytes());
            let mut shell = Shell {
                daemon,
                window,
                root,
                client,
                marker: 1000,
                seen: 0,
                syncs: 0,
            };
            run_until(window, cx, line, |cx| shell.row_0(cx) == line);
            shell.news();
            shell
        }

        fn view(&self, cx: &TestAppContext) -> Entity<TerminalView> {
            self.root
                .read_with(cx, |root, _| root.terminal().unwrap().clone())
        }

        fn row_0(&self, cx: &TestAppContext) -> String {
            let view = self.view(cx);
            view.read_with(cx, |view, _| view.grid().row_text(0).trim_end().to_owned())
        }

        fn at(&self, col: u16, row: u16, cx: &TestAppContext) -> Point<Pixels> {
            let view = self.view(cx);
            view.read_with(cx, |view, _| view.cell_centre(col, row))
        }

        fn selection(&self, cx: &TestAppContext) -> Option<String> {
            let view = self.view(cx);
            view.read_with(cx, |view, _| {
                let mirror = view.mirror();
                mirror
                    .has_selection()
                    .then(|| mirror.selection_text().unwrap())
            })
        }

        fn tracking(&self, cx: &TestAppContext) -> bool {
            let view = self.view(cx);
            view.read_with(cx, |view, _| view.mirror().mouse_tracking())
        }

        /// Sends `bytes` as output and runs until the view took them.
        fn output(&mut self, bytes: &[u8], cx: &mut TestAppContext) {
            self.daemon.send_frame(&Frame {
                tab: 3,
                bytes: bytes.to_vec(),
            });
            self.syncs += 1;
            let line = format!("sync {}", self.syncs);
            self.daemon.send(&DaemonMessage::Result {
                id: 1_000_000 + self.syncs,
                outcome: Outcome::Error(line.clone()),
            });
            let root = self.root.clone();
            run_until(self.window, cx, &line, |cx| {
                root.read_with(cx, |root, _| {
                    root.reported
                        .last()
                        .is_some_and(|last| last.ends_with(&line))
                })
            });
        }

        /// What `daemon` received since the last call, markers and the
        /// greeting left out.
        fn news(&mut self) -> Vec<Received> {
            self.marker += 1;
            let received = received_by(&self.daemon, &self.client, self.marker);
            let news = received[self.seen..]
                .iter()
                .filter(|received| {
                    !matches!(
                        received,
                        Received::Message(ClientMessage::Detach { tab: 1000.. })
                            | Received::Message(ClientMessage::Hello { .. })
                    )
                })
                .cloned()
                .collect();
            self.seen = received.len();
            news
        }

        fn frames(&mut self) -> Vec<Vec<u8>> {
            inputs(&self.news())
        }

        fn mouse(&self, cx: &mut TestAppContext) -> VisualTestContext {
            VisualTestContext::from_window(self.window, cx)
        }

        /// A left drag from one cell to another, each column then row.
        fn drag(
            &self,
            from: (u16, u16),
            to: (u16, u16),
            modifiers: Modifiers,
            cx: &mut TestAppContext,
        ) {
            let (from, to) = (self.at(from.0, from.1, cx), self.at(to.0, to.1, cx));
            let mut mouse = self.mouse(cx);
            mouse.simulate_mouse_down(from, MouseButton::Left, modifiers);
            mouse.simulate_mouse_move(to, MouseButton::Left, modifiers);
            mouse.simulate_mouse_up(to, MouseButton::Left, modifiers);
        }

        fn clipboard(&self, cx: &TestAppContext) -> Option<String> {
            cx.read_from_clipboard().and_then(|item| item.text())
        }
    }

    /// The width of each quad painted on the terminal in the theme's
    /// selection colour, in scaled pixels, and the scale. The tab bar's
    /// active entry has that colour too, above the terminal.
    fn selection_quads(shell: &Shell, cx: &mut TestAppContext) -> (Vec<f32>, f32) {
        draw(shell.window, cx);
        let colour = hsla(Config::default().theme.selection);
        let top = shell.at(0, 0, cx).y - px(TAB_BAR_HEIGHT / 2.);
        let (quads, scale) = quads(shell.window, cx);
        let widths = quads
            .iter()
            .filter(|quad| {
                quad.background.as_solid() == Some(colour)
                    && quad.bounds.origin.y.0 >= top.scale(scale).0
            })
            .map(|quad| quad.bounds.size.width.0)
            .collect();
        (widths, scale)
    }

    #[gpui_kit::test]
    fn criterion_4_a_drag_selects_cmd_c_copies_it_and_cmd_v_pastes_it(cx: &mut TestAppContext) {
        let mut shell = Shell::open("mouse-copy", "hello world", cx);
        shell.drag((0, 0), (4, 0), Modifiers::none(), cx);
        cx.simulate_keystrokes(shell.window, "cmd-c");
        assert_eq!(shell.clipboard(cx).as_deref(), Some("hello"));
        assert_eq!(
            shell.selection(cx).as_deref(),
            Some("hello"),
            "copy keeps it"
        );

        let (quads, scale) = selection_quads(&shell, cx);
        let cell = cell_size(
            cx.text_system(),
            &font(Config::default().font_family),
            px(Config::default().font_size),
        );
        assert_eq!(quads.len(), 1, "{quads:?}");
        let five = (cell.width * 5.).scale(scale).0;
        assert!(
            (quads[0] - five).abs() <= 1.,
            "the selection is {} wide, five cells {five}",
            quads[0]
        );

        cx.simulate_keystrokes(shell.window, "cmd-v");
        assert_eq!(shell.frames(), [b"hello".to_vec()]);
        assert_eq!(shell.selection(cx), None, "a paste clears it");
    }

    #[gpui_kit::test]
    fn criterion_5_output_and_typing_clear_the_selection_and_cmd_c_then_sends_nothing(
        cx: &mut TestAppContext,
    ) {
        let mut shell = Shell::open("mouse-clear", "hello world", cx);
        shell.drag((0, 0), (4, 0), Modifiers::none(), cx);
        assert_eq!(shell.selection(cx).as_deref(), Some("hello"));
        shell.output(b"!", cx);
        assert_eq!(shell.row_0(cx), "hello world!");
        assert_eq!(shell.selection(cx), None);
        assert!(selection_quads(&shell, cx).0.is_empty());

        shell.drag((0, 0), (4, 0), Modifiers::none(), cx);
        assert_eq!(shell.selection(cx).as_deref(), Some("hello"));
        cx.simulate_keystrokes(shell.window, "a");
        assert_eq!(shell.selection(cx), None);

        cx.write_to_clipboard(ClipboardItem::new_string("kept".into()));
        cx.simulate_keystrokes(shell.window, "cmd-c");
        assert_eq!(shell.clipboard(cx).as_deref(), Some("kept"));
        assert_eq!(shell.frames(), [b"a".to_vec()], "cmd-c sent nothing");
    }

    /// How long a paste of `PASTE_LIMIT` bytes may take to reach `gisd`.
    const PASTE_DEADLINE: Duration = Duration::from_secs(1);

    #[gpui_kit::test]
    fn criterion_6_a_paste_over_the_limit_sends_nothing_and_one_at_it_one_frame(
        cx: &mut TestAppContext,
    ) {
        let mut shell = Shell::open("mouse-paste", "hello world", cx);
        let window = shell.window;
        let paste = |text: String, cx: &mut TestAppContext| {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            cx.simulate_keystrokes(window, "cmd-v");
        };
        paste("x".repeat(PASTE_LIMIT + 1), cx);
        assert_eq!(shell.frames(), [] as [Vec<u8>; 0]);

        let started = Instant::now();
        paste("x".repeat(PASTE_LIMIT), cx);
        shell
            .daemon
            .wait_for("the paste", |received| !inputs(received).is_empty());
        let took = started.elapsed();
        assert!(took < PASTE_DEADLINE, "the paste took {took:?}");
        let frames = shell.frames();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].len() == PASTE_LIMIT && frames[0].iter().all(|&b| b == b'x'));

        shell.output(b"\x1b[?2004h", cx);
        paste("ls".into(), cx);
        assert_eq!(shell.frames(), [b"\x1b[200~ls\x1b[201~".to_vec()]);
    }

    #[gpui_kit::test]
    fn criterion_7_with_tracking_on_clicks_and_the_wheel_go_to_the_program(
        cx: &mut TestAppContext,
    ) {
        let mut shell = Shell::open("mouse-tracking", "hello world", cx);
        shell.output(b"\x1b[?1000h\x1b[?1006h", cx);
        assert!(shell.tracking(cx));
        let at = shell.at(4, 2, cx);
        shell.mouse(cx).simulate_click(at, Modifiers::none());
        assert_eq!(
            shell.frames(),
            [b"\x1b[<0;5;3M".to_vec(), b"\x1b[<0;5;3m".to_vec()]
        );
        assert_eq!(shell.selection(cx), None);

        let first = shell.at(0, 0, cx);
        shell.mouse(cx).simulate_event(ScrollEvent {
            position: first,
            delta: ScrollDelta::Lines(point(0., 3.)),
            ..Default::default()
        });
        let news = shell.news();
        assert_eq!(inputs(&news), [b"\x1b[<64;1;1M".repeat(3)]);
        assert!(
            !news
                .iter()
                .any(|received| matches!(received, Received::Message(ClientMessage::Rows { .. }))),
            "{news:?}"
        );

        shell.drag((0, 0), (4, 0), Modifiers::shift(), cx);
        assert_eq!(shell.frames(), [] as [Vec<u8>; 0]);
        assert_eq!(shell.selection(cx).as_deref(), Some("hello"));
    }

    #[gpui_kit::test]
    fn copy_and_paste_act_only_on_the_terminal_holding_focus(cx: &mut TestAppContext) {
        let mut shell = Shell::open("mouse-focus", "hello world", cx);
        shell.drag((0, 0), (4, 0), Modifiers::none(), cx);
        cx.write_to_clipboard(ClipboardItem::new_string("ls".into()));
        let (root, window) = (shell.root.clone(), shell.window);
        let run = |name: &str, cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                root.update(cx, |root, cx| {
                    root.run_action(find(name).unwrap(), Map::new(), window, cx)
                })
            })
            .unwrap();
        };
        let root_focus = root.read_with(cx, |root, _| root.focus.clone().unwrap());
        cx.update_window(shell.window, |_, window, cx| window.focus(&root_focus, cx))
            .unwrap();
        run("terminal.copy", cx);
        run("terminal.paste", cx);
        assert_eq!(shell.clipboard(cx).as_deref(), Some("ls"));
        assert_eq!(shell.frames(), [] as [Vec<u8>; 0]);

        draw(shell.window, cx);
        run("terminal.copy", cx);
        assert_eq!(
            shell.clipboard(cx).as_deref(),
            Some("ls"),
            "focus came back at the draw"
        );
        let terminal = shell.view(cx);
        let terminal_focus = terminal.read_with(cx, |view, _| view.focus_handle().unwrap().clone());
        cx.update_window(shell.window, |_, window, cx| {
            window.focus(&terminal_focus, cx)
        })
        .unwrap();
        run("terminal.copy", cx);
        assert_eq!(shell.clipboard(cx).as_deref(), Some("hello"));
    }

    #[gpui_kit::test]
    fn an_empty_or_missing_clipboard_and_control_characters_paste_safely(cx: &mut TestAppContext) {
        let mut shell = Shell::open("mouse-paste-edges", "hello world", cx);
        cx.simulate_keystrokes(shell.window, "cmd-v");
        cx.write_to_clipboard(ClipboardItem::new_string(String::new()));
        cx.simulate_keystrokes(shell.window, "cmd-v");
        assert_eq!(shell.frames(), [] as [Vec<u8>; 0]);

        let typed = "rm -rf ~\x03\x04\x1b[A\x1a\x7f\r\nok\t";
        cx.write_to_clipboard(ClipboardItem::new_string(typed.into()));
        cx.simulate_keystrokes(shell.window, "cmd-v");
        assert_eq!(shell.frames(), [b"rm -rf ~   [A  \r\rok\t".to_vec()]);
    }

    /// The tree of `three_panes` with every pane's terminal tracking the
    /// mouse, on `name`'s daemon.
    fn tracking_panes(name: &str, modes: &[u8], cx: &mut TestAppContext) -> Panes {
        let mut panes = Panes::open(name, &three_panes(), VIM, cx);
        panes.draw(cx);
        for tab in [VIM, B_TAB, C_TAB] {
            panes.daemon.send_frame(&Frame {
                tab,
                bytes: modes.to_vec(),
            });
        }
        panes.sync(cx);
        panes.news();
        panes
    }

    #[gpui_kit::test]
    fn a_click_reports_to_the_pane_under_it_and_still_focuses_that_pane(cx: &mut TestAppContext) {
        let mut panes = tracking_panes("mouse-panes-click", b"\x1b[?1000h\x1b[?1006h", cx);
        let b = panes.view(B_TAB, cx);
        let at = b.read_with(cx, |view, _| view.cell_centre(1, 0));
        click(panes.window, at, cx);
        panes.marker += 1;
        let received = received_by(&panes.daemon, &panes.client, panes.marker);
        let mut asked_for = Vec::new();
        let mut frames = Vec::new();
        for received in &received[panes.seen..] {
            match received {
                Received::Message(message @ ClientMessage::Request { .. }) => {
                    asked_for.push(message.clone())
                }
                Received::Frame(frame) => frames.push((frame.tab, frame.bytes.clone())),
                Received::Message(_) => {}
            }
        }
        assert_eq!(asked(&asked_for), [request("pane.focus", "pane", B)]);
        assert_eq!(
            frames,
            [
                (B_TAB, b"\x1b[<0;2;1M".to_vec()),
                (B_TAB, b"\x1b[<0;2;1m".to_vec())
            ]
        );
    }

    #[gpui_kit::test]
    fn a_drag_stays_in_the_pane_it_began_in(cx: &mut TestAppContext) {
        let mut panes = tracking_panes("mouse-panes-drag", b"\x1b[?1003h\x1b[?1006h", cx);
        let (b, c) = (panes.view(B_TAB, cx), panes.view(C_TAB, cx));
        let on_b = b.read_with(cx, |view, _| view.cell_centre(2, 1));
        let on_c = c.read_with(cx, |view, _| view.cell_centre(3, 1));
        let mut mouse = VisualTestContext::from_window(panes.window, cx);
        mouse.simulate_mouse_move(on_c, None, Modifiers::none());
        mouse.simulate_mouse_down(on_b, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_move(on_c, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_up(on_c, MouseButton::Left, Modifiers::none());
        let rows = c.read_with(cx, |view, _| view.grid().rows());
        assert_eq!(
            panes.frames(),
            [
                (C_TAB, b"\x1b[<35;4;2M".to_vec()),
                (B_TAB, b"\x1b[<0;3;2M".to_vec()),
                (B_TAB, format!("\x1b[<32;4;{rows}M").into_bytes()),
                (B_TAB, format!("\x1b[<0;4;{rows}m").into_bytes()),
            ],
            "C reports the hover over it, B the drag, held to its last row"
        );

        for tab in [B_TAB, C_TAB] {
            panes.daemon.send_frame(&Frame {
                tab,
                bytes: b"\x1b[?1003lhello world".to_vec(),
            });
        }
        panes.sync(cx);
        let mut mouse = VisualTestContext::from_window(panes.window, cx);
        mouse.simulate_mouse_down(on_b, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_move(on_c, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_up(on_c, MouseButton::Left, Modifiers::none());
        let selected = |view: &Entity<TerminalView>, cx: &TestAppContext| {
            view.read_with(cx, |view, _| view.mirror().has_selection())
        };
        assert!(selected(&b, cx), "B selects to its last row");
        assert!(!selected(&c, cx), "C selects nothing");
        assert_eq!(panes.frames(), []);
    }

    #[gpui_kit::test]
    fn copy_and_paste_chosen_in_the_palette_act_on_the_terminal(cx: &mut TestAppContext) {
        let mut shell = Shell::open("mouse-palette", "hello world", cx);
        shell.drag((0, 0), (4, 0), Modifiers::none(), cx);
        for (query, action) in [("copy", "terminal.copy"), ("paste", "terminal.paste")] {
            cx.simulate_keystrokes(shell.window, "cmd-shift-p");
            draw(shell.window, cx);
            cx.simulate_input(shell.window, query);
            let chosen = shell.root.read_with(cx, |root, cx| {
                root.palette
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .selected()
                    .map(|a| a.name)
            });
            assert_eq!(chosen, Some(action));
            cx.simulate_keystrokes(shell.window, "enter");
        }
        assert_eq!(shell.clipboard(cx).as_deref(), Some("hello"));
        assert_eq!(shell.frames(), [b"hello".to_vec()]);
    }

    const W1_TAB: u64 = 11;
    const W2_TAB: u64 = 21;

    /// The test's home folder, as `RootView` reads it.
    fn home() -> String {
        std::env::var("HOME").expect("the sidebar tests need HOME")
    }

    /// Criterion 1's tree: W1 `api` in `~/code/api` on `main`, its pane 10
    /// on tab 11; W2 `Workspace 2`, no directory or branch, its pane 20 on
    /// tab 21; W2 selected.
    fn two_workspaces() -> Tree {
        let mut w1 = workspace(1, leaf(10), vec![pane(10, &[(W1_TAB, "zsh")], W1_TAB)], 10);
        w1.title = "api".into();
        w1.directory = Some(format!("{}/code/api", home()));
        w1.branch = Some("main".into());
        let w2 = workspace(2, leaf(20), vec![pane(20, &[(W2_TAB, "zsh")], W2_TAB)], 20);
        let mut tree = tree_of(vec![w1, w2]);
        tree.window.selected_workspace = Some(WorkspaceId(2));
        tree
    }

    fn selecting(tree: &Tree, id: u64) -> Tree {
        let mut tree = tree.clone();
        tree.window.selected_workspace = Some(WorkspaceId(id));
        tree
    }

    fn holds(lines: &[String], line: &str) -> bool {
        lines.iter().any(|drawn| drawn == line)
    }

    #[gpui_kit::test]
    fn criterion_3_the_sidebar_is_left_of_the_workspace_from_the_first_attach(
        cx: &mut TestAppContext,
    ) {
        let mut panes = Panes::open("sidebar-layout", &two_workspaces(), W2_TAB, cx);
        assert_eq!(whole(panes.bounds("sidebar", cx)), (0, 0, 200, 600));
        let pane = panes.bounds("pane-20", cx);
        assert_eq!(whole(pane), (200, 0, 1000, 600));
        assert_eq!(
            panes.news(),
            [ClientMessage::Subscribe, attach(W2_TAB, cells(pane, cx))]
        );
    }

    #[gpui_kit::test]
    fn criterion_4_rows_draw_their_text_on_the_configs_sidebar_colours(cx: &mut TestAppContext) {
        let mut config = Config::default();
        config.theme.sidebar_background = Rgb::hex(0x102030);
        config.theme.sidebar_selected = Rgb::hex(0x405060);
        let theme = config.theme.clone();
        let panes = Panes::open_with("sidebar-colours", &two_workspaces(), W2_TAB, config, cx);
        let text = panes.sidebar_text(cx);
        for line in ["api", "~/code/api", "main", "Workspace 2"] {
            assert!(holds(&text, line), "{line:?} not in {text:?}");
        }

        let (quads, scale) = quads(panes.window, cx);
        let at = |bounds: Bounds<Pixels>| -> Vec<Background> {
            let bounds = bounds.scale(scale);
            quads
                .iter()
                .filter(|quad| quad.bounds == bounds)
                .map(|quad| quad.background)
                .collect()
        };
        let sidebar = panes.bounds("sidebar", cx);
        let (w1, w2) = (panes.row(1, cx).unwrap(), panes.row(2, cx).unwrap());
        assert_eq!(at(sidebar), [hsla(theme.sidebar_background).into()]);
        assert_eq!(at(w2), [hsla(theme.sidebar_selected).into()]);
        assert_eq!(at(w1), []);
        let window = Bounds::new(point(px(0.), px(0.)), size(px(1200.), px(600.)));
        assert_eq!(at(window).len(), 1, "only gpui-kit's Root fills the window");
    }

    #[gpui_kit::test]
    fn criterion_5_a_click_on_a_row_sends_workspace_select_and_nothing_else(
        cx: &mut TestAppContext,
    ) {
        let tree = two_workspaces();
        let mut panes = Panes::open("sidebar-click", &tree, W2_TAB, cx);
        panes.news();
        let pane = cells(panes.bounds("pane-20", cx), cx);
        click(panes.window, center(panes.row(1, cx).unwrap()), cx);
        let news = panes.news();
        assert_eq!(news.len(), 1, "{news:?}");
        assert_eq!(asked(&news), [request("workspace.select", "workspace", 1)]);
        assert_eq!(panes.focus(cx), "tab 21");
        let marks = |panes: &Panes, cx: &TestAppContext| {
            panes.sidebar(cx).read_with(cx, |sidebar, _| {
                let marks: Vec<bool> = sidebar.rows().iter().map(|row| row.selected).collect();
                marks
            })
        };
        assert_eq!(
            marks(&panes, cx),
            [false, true],
            "the click changed the rows"
        );
        assert_eq!(panes.views(cx), [W2_TAB]);

        panes.tree(&selecting(&tree, 1), cx);
        panes.draw(cx);
        assert_eq!(by_tab(panes.news()), [attach(W1_TAB, pane), detach(W2_TAB)]);
        assert_eq!(marks(&panes, cx), [true, false]);

        click(panes.window, center(panes.row(1, cx).unwrap()), cx);
        assert_eq!(
            asked(&panes.news()),
            [request("workspace.select", "workspace", 1)],
            "a click on the selected row asks too"
        );
    }

    #[gpui_kit::test]
    fn criterion_6_the_sidebar_follows_each_tree_and_sends_nothing(cx: &mut TestAppContext) {
        let tree = selecting(&two_workspaces(), 1);
        let mut panes = Panes::open("sidebar-follows", &two_workspaces(), W2_TAB, cx);
        click(panes.window, center(panes.row(1, cx).unwrap()), cx);
        panes.tree(&tree, cx);
        panes.draw(cx);
        panes.news();

        let mut renamed = tree.clone();
        renamed.window.workspaces[0].title = "web".into();
        renamed.window.workspaces.remove(1);
        renamed.window.workspaces.push(workspace(
            3,
            leaf(30),
            vec![pane(30, &[(31, "zsh")], 31)],
            30,
        ));
        panes.tree(&renamed, cx);
        panes.draw(cx);
        let text = panes.sidebar_text(cx);
        assert!(
            holds(&text, "web") && holds(&text, "Workspace 3"),
            "{text:?}"
        );
        assert!(
            !holds(&text, "api") && !holds(&text, "Workspace 2"),
            "{text:?}"
        );
        assert_eq!(panes.news(), []);

        panes.tree(&Tree::new(), cx);
        panes.draw(cx);
        assert_eq!(whole(panes.bounds("sidebar", cx)), (0, 0, 200, 600));
        assert_eq!(panes.rows_drawn(cx), []);
        assert_eq!((panes.row(1, cx), panes.row(3, cx)), (None, None));
    }

    #[gpui_kit::test]
    fn criterion_7_two_hundred_workspaces_lay_out_the_rows_on_screen_and_cut_long_text(
        cx: &mut TestAppContext,
    ) {
        let workspaces: Vec<Workspace> = (1..=200)
            .map(|id| {
                workspace(
                    id,
                    leaf(200 + id),
                    vec![pane(200 + id, &[(400 + id, "zsh")], 400 + id)],
                    200 + id,
                )
            })
            .collect();
        let mut tree = tree_of(workspaces);
        let folders: Vec<String> = (1..60).map(|n| format!("folder-{n}")).collect();
        let long = &mut tree.window.workspaces[1];
        long.title = "t".repeat(300);
        long.directory = Some(format!("{}/{}/last-folder", home(), folders.join("/")));
        long.branch = Some("b".repeat(300));
        tree.window.workspaces[2].title = "a\nb\u{202E}c\u{1b}[31md".into();
        let mut panes = Panes::open("sidebar-200", &tree, 401, cx);

        let drawn: Vec<u64> = (1..=200)
            .filter(|id| panes.row(*id, cx).is_some())
            .collect();
        assert_eq!(drawn, (1..=10).collect::<Vec<u64>>());
        assert_eq!(whole(panes.bounds("sidebar", cx)), (0, 0, 200, 600));
        assert_eq!(whole(panes.row(2, cx).unwrap()), (0, 60, 200, 60));
        let rows = panes.rows_drawn(cx);
        let lines = |id: u64| rows.iter().find(|(row, _)| *row == id).unwrap().1.clone();
        let [title, directory, branch] = &lines(2)[..] else {
            panic!("W2 drew {:?}", lines(2));
        };
        assert!(
            title.starts_with("ttt") && title.ends_with('…') && title.chars().count() < 300,
            "{title:?}"
        );
        assert!(
            directory.starts_with('…') && directory.ends_with("/last-folder"),
            "{directory:?}"
        );
        assert!(
            branch.starts_with("bbb") && branch.ends_with('…') && branch.chars().count() < 300,
            "{branch:?}"
        );
        assert_eq!(lines(3), ["a\u{FFFD}b\u{FFFD}c\u{FFFD}[31md"]);
        assert_eq!(whole(panes.row(3, cx).unwrap()), (0, 120, 200, 60));

        panes.tree(&selecting(&tree, 200), cx);
        panes.draw(cx);
        assert_eq!(whole(panes.row(200, cx).unwrap()), (0, 540, 200, 60));
        assert_eq!(panes.row(1, cx), None);
    }

    /// Rows are made from a tree that differs from the last, and kept, the
    /// same strings, while the next ones are equal: across draws and a
    /// tree that changes only a tab.
    #[gpui_kit::test]
    fn rows_are_kept_across_draws_and_a_tree_that_changes_no_row(cx: &mut TestAppContext) {
        let tree = two_workspaces();
        let mut panes = Panes::open("sidebar-kept", &tree, W2_TAB, cx);
        let title = |panes: &Panes, cx: &TestAppContext| {
            panes
                .sidebar(cx)
                .read_with(cx, |sidebar, _| sidebar.rows()[0].title.as_ptr())
        };
        let made = title(&panes, cx);
        for _ in 0..5 {
            panes.draw(cx);
        }
        panes.tree(&tree, cx);
        let renamed_tab = changed(&tree, |w| w.panes[0].tabs[0].title = "vim".into());
        panes.tree(&renamed_tab, cx);
        panes.draw(cx);
        assert_eq!(title(&panes, cx), made, "the rows were made again");
        panes.news();

        let renamed = changed(&tree, |w| w.title = "web".into());
        panes.tree(&renamed, cx);
        panes.draw(cx);
        assert!(holds(&panes.sidebar_text(cx), "web"));
        assert_eq!(panes.news(), []);
    }

    /// A press on a row dragged over a terminal and released there selects
    /// nothing and reports nothing; with the palette open a click on a row
    /// only closes the palette.
    #[gpui_kit::test]
    fn a_drag_from_a_row_and_a_click_under_the_palette_reach_no_terminal(cx: &mut TestAppContext) {
        let mut panes = tracking_panes("sidebar-drag", b"\x1b[?1002h\x1b[?1006h", cx);
        let b = panes.view(B_TAB, cx);
        let (row, on_b) = (
            center(panes.row(1, cx).unwrap()),
            b.read_with(cx, |view, _| view.cell_centre(2, 1)),
        );
        let drag = |panes: &Panes, cx: &mut TestAppContext| {
            let mut mouse = VisualTestContext::from_window(panes.window, cx);
            mouse.simulate_mouse_down(row, MouseButton::Left, Modifiers::none());
            mouse.simulate_mouse_move(on_b, MouseButton::Left, Modifiers::none());
            mouse.simulate_mouse_up(on_b, MouseButton::Left, Modifiers::none());
            cx.run_until_parked();
        };
        // The requests and the input frames since the last read.
        let sent = |panes: &mut Panes| {
            panes.marker += 1;
            let received = received_by(&panes.daemon, &panes.client, panes.marker);
            let news = received[panes.seen..].to_vec();
            panes.seen = received.len();
            let frames: Vec<u64> = news
                .iter()
                .filter_map(|received| match received {
                    Received::Frame(frame) => Some(frame.tab),
                    Received::Message(_) => None,
                })
                .collect();
            (requests(&news), frames)
        };
        let select = || {
            let mut args = Map::new();
            args.insert("workspace".into(), 1.into());
            vec![("workspace.select".to_owned(), args)]
        };
        drag(&panes, cx);
        assert_eq!(sent(&mut panes), (select(), vec![]));
        for tab in [VIM, B_TAB, C_TAB] {
            panes.daemon.send_frame(&Frame {
                tab,
                bytes: b"\x1b[?1002lhello world".to_vec(),
            });
        }
        panes.sync(cx);
        panes.news();
        drag(&panes, cx);
        let selected = b.read_with(cx, |view, _| view.mirror().has_selection());
        assert!(!selected, "B selected from a press on the sidebar");
        assert_eq!(sent(&mut panes), (select(), vec![]));
        assert_eq!(panes.focus(cx), "tab 12");

        cx.simulate_keystrokes(panes.window, "cmd-shift-p");
        panes.draw(cx);
        assert_eq!(panes.focus(cx), "palette");
        click(panes.window, row, cx);
        panes.draw(cx);
        assert_eq!(panes.focus(cx), "tab 12");
        assert_eq!(
            sent(&mut panes),
            (vec![], vec![]),
            "the click under the palette"
        );
    }

    /// A drag in a terminal that ends over the sidebar holds to the
    /// terminal's first column, selecting and reporting as any drag.
    #[gpui_kit::test]
    fn a_terminal_drag_ending_over_the_sidebar_holds_to_the_edge_cell(cx: &mut TestAppContext) {
        let mut shell = Shell::open("sidebar-edge", "hello world", cx);
        let from = shell.at(4, 0, cx);
        let over_sidebar = point(px(SIDEBAR_WIDTH / 2.), from.y);
        let drag = |shell: &Shell, cx: &mut TestAppContext| {
            let mut mouse = shell.mouse(cx);
            mouse.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
            mouse.simulate_mouse_move(over_sidebar, MouseButton::Left, Modifiers::none());
            mouse.simulate_mouse_up(over_sidebar, MouseButton::Left, Modifiers::none());
        };
        drag(&shell, cx);
        assert_eq!(shell.selection(cx).as_deref(), Some("hello"));

        shell.output(b"\x1b[?1002h\x1b[?1006h", cx);
        drag(&shell, cx);
        let news = shell.news();
        assert_eq!(
            inputs(&news),
            [
                b"\x1b[<0;5;1M".to_vec(),
                b"\x1b[<32;1;1M".to_vec(),
                b"\x1b[<0;1;1m".to_vec()
            ]
        );
        assert_eq!(requests(&news), []);
    }

    /// A `Config` naming `picture` as `background-image`.
    fn with_picture(picture: PathBuf) -> Config {
        Config {
            background_image: Some(picture),
            ..Config::default()
        }
    }

    /// The picture held and how many decodes began.
    fn background(cx: &TestAppContext) -> (Option<Arc<RenderImage>>, usize) {
        cx.read(|cx| {
            let background = cx.global::<BackgroundImage>();
            (background.picture().cloned(), background.decodes())
        })
    }

    /// The terminals' shares painted in the last frame: the part of each
    /// terminal's bounds painted, and the bounds the picture was laid over.
    fn shares(cx: &TestAppContext) -> Vec<(Bounds<Pixels>, Bounds<Pixels>)> {
        cx.read(|cx| cx.global::<BackgroundImage>().shares().to_vec())
    }

    fn in_atlas(window: AnyWindowHandle, picture: &RenderImage, cx: &mut TestAppContext) -> bool {
        cx.update_window(window, |_, window, _| window.has_image_atlas_entry(picture))
            .unwrap()
    }

    /// The pane area's size in device pixels.
    fn area_size(panes: &Panes, cx: &mut TestAppContext) -> Size<DevicePixels> {
        let area = panes.bounds("pane-area", cx);
        let scale = quads(panes.window, cx).1;
        area.size.to_device_pixels(scale)
    }

    /// The bounds a pane of `bounds` gives its terminal.
    fn terminal_in(pane: Bounds<Pixels>) -> Bounds<Pixels> {
        Bounds::new(
            pane.origin + point(px(1.), px(1. + TAB_BAR_HEIGHT)),
            size(
                pane.size.width - px(2.),
                pane.size.height - px(2. + TAB_BAR_HEIGHT),
            ),
        )
    }

    #[gpui_kit::test]
    fn criterion_4_one_picture_the_size_of_the_pane_area_is_decoded_and_painted(
        cx: &mut TestAppContext,
    ) {
        let folder = Folder::new("bg-c4");
        let path = folder.0.join("thirds.png");
        thirds(&path);
        let panes = Panes::open_with("picture-once", &three_panes(), VIM, with_picture(path), cx);
        let (picture, decodes) = background(cx);
        let picture = picture.expect("a picture is held");
        assert_eq!(decodes, 1);
        assert_eq!(picture.size(0), area_size(&panes, cx));
        assert!(in_atlas(panes.window, &picture, cx));

        let (quads, _) = quads(panes.window, cx);
        let background: Background = hsla(Config::default().theme.background).into();
        assert!(
            quads.iter().all(|quad| quad.background != background),
            "the terminals paint the picture in place of the theme's background"
        );
    }

    #[gpui_kit::test]
    fn each_terminal_paints_its_share_of_one_picture_laid_over_the_pane_area(
        cx: &mut TestAppContext,
    ) {
        let folder = Folder::new("bg-shares");
        let path = folder.0.join("thirds.png");
        thirds(&path);
        let tree = three_panes();
        let mut panes = Panes::open_with("picture-shares", &tree, VIM, with_picture(path), cx);
        let area = panes.bounds("pane-area", cx);
        assert_eq!(
            area.origin.x,
            px(SIDEBAR_WIDTH),
            "the sidebar is outside it"
        );
        let shown = |panes: &Panes, ids: &[u64], cx: &mut TestAppContext| {
            let shares = shares(cx);
            assert_eq!(shares.len(), ids.len(), "{shares:?}");
            for id in ids {
                let terminal = terminal_in(panes.bounds(format!("pane-{id}").leak(), cx));
                assert!(
                    shares.contains(&(terminal, area)),
                    "pane {id}'s terminal {terminal:?} is not painted over {area:?}: {shares:?}"
                );
            }
        };
        shown(&panes, &[A, B, C], cx);

        let zoomed = changed(&tree, |w| {
            w.zoomed_pane = Some(PaneId(B));
            w.focused_pane = PaneId(B);
        });
        panes.tree(&zoomed, cx);
        panes.draw(cx);
        shown(&panes, &[B], cx);

        let closed = changed(&tree, |w| {
            w.root = split(Axis::Right, 0.3, leaf(A), leaf(B));
            w.panes.retain(|pane| pane.id != PaneId(C));
        });
        panes.tree(&closed, cx);
        panes.draw(cx);
        shown(&panes, &[A, B], cx);

        panes.tree(&tree, cx);
        panes.draw(cx);
        shown(&panes, &[A, B, C], cx);
        assert_eq!(background(cx).1, 1, "the pane area never changed size");
    }

    #[gpui_kit::test]
    fn criterion_5_a_decode_runs_once_per_size_one_at_a_time_ending_on_the_last(
        cx: &mut TestAppContext,
    ) {
        let folder = Folder::new("bg-c5");
        let path = folder.0.join("thirds.png");
        thirds(&path);
        let panes = Panes::open_with("picture-sizes", &three_panes(), VIM, with_picture(path), cx);
        for _ in 0..3 {
            panes.draw(cx);
        }
        assert_eq!(background(cx).1, 1);

        let first = background(cx).0.unwrap();
        cx.simulate_window_resize(panes.window, size(px(900.), px(500.)));
        panes.draw(cx);
        let (picture, decodes) = background(cx);
        let picture = picture.unwrap();
        assert_eq!(decodes, 2);
        assert_eq!(picture.size(0), area_size(&panes, cx));
        assert!(in_atlas(panes.window, &picture, cx));
        assert!(
            !in_atlas(panes.window, &first, cx),
            "the old picture left the atlas"
        );

        for width in [1000., 1100., 700.] {
            cx.simulate_window_resize(panes.window, size(px(width), px(400.)));
            draw(panes.window, cx);
        }
        cx.run_until_parked();
        let (picture, decodes) = background(cx);
        assert_eq!(decodes, 4);
        assert_eq!(picture.unwrap().size(0), area_size(&panes, cx));
    }

    #[gpui_kit::test]
    fn a_pane_area_with_no_width_asks_no_decode_and_a_new_scale_asks_one(cx: &mut TestAppContext) {
        let folder = Folder::new("bg-scale");
        let path = folder.0.join("thirds.png");
        thirds(&path);
        let panes = Panes::open_with("picture-scale", &three_panes(), VIM, with_picture(path), cx);
        cx.simulate_window_resize(panes.window, size(px(SIDEBAR_WIDTH), px(400.)));
        panes.draw(cx);
        assert_eq!(panes.bounds("pane-area", cx).size.width, px(0.));
        assert_eq!(background(cx).1, 1);

        cx.simulate_window_resize(panes.window, size(px(1200.), px(600.)));
        panes.draw(cx);
        assert_eq!(background(cx).1, 1, "the picture still fits");
        cx.update_window(panes.window, |_, window, _| window.set_scale_factor(1.))
            .unwrap();
        panes.draw(cx);
        let (picture, decodes) = background(cx);
        assert_eq!(decodes, 2);
        assert_eq!(picture.unwrap().size(0), area_size(&panes, cx));
    }

    #[gpui_kit::test]
    fn criterion_6_a_picture_that_cannot_be_read_is_tried_once_and_the_background_painted(
        cx: &mut TestAppContext,
    ) {
        let folder = Folder::new("bg-c6");
        let config = with_picture(folder.0.join("missing.png"));
        let panes = Panes::open_with("picture-missing", &three_panes(), VIM, config, cx);
        cx.simulate_window_resize(panes.window, size(px(900.), px(500.)));
        panes.draw(cx);
        let (picture, decodes) = background(cx);
        assert!(picture.is_none());
        assert_eq!(decodes, 1);

        let terminal = terminal_in(panes.bounds("pane-10", cx));
        let (quads, scale) = quads(panes.window, cx);
        let background: Background = hsla(Config::default().theme.background).into();
        assert!(
            quads
                .iter()
                .any(|quad| quad.bounds == terminal.scale(scale) && quad.background == background),
            "no quad of the theme's background covers {terminal:?}"
        );
    }

    /// The tree a reopened app finds in `gisd`: workspace 1 (pane C with
    /// `C_TAB`) and workspace 2, selected, split right into pane A (tabs 1
    /// and 2, 2 active) and pane B (tab 3), B focused.
    fn reopened_tree() -> Tree {
        let first = workspace(1, leaf(C), vec![pane(C, &[(C_TAB, "zsh")], C_TAB)], C);
        let panes = vec![
            pane(A, &[(1, "zsh"), (2, "zsh")], 2),
            pane(B, &[(3, "zsh")], 3),
        ];
        let second = workspace(2, split(Axis::Right, 0.5, leaf(A), leaf(B)), panes, B);
        let mut tree = tree_of(vec![first, second]);
        tree.window.selected_workspace = Some(WorkspaceId(2));
        tree
    }

    /// The rows of tab `tab`'s view, top to bottom, as drawn.
    fn shown(panes: &Panes, tab: u64, cx: &TestAppContext) -> Vec<String> {
        panes.view(tab, cx).read_with(cx, |view, _| {
            let shown = view.shown();
            (0..shown.rows())
                .map(|row| shown.row_text(row).trim_end().to_owned())
                .collect()
        })
    }

    /// GHO-26, criteria 2 to 5. The app started as `main` starts it, on a
    /// `gisd` that kept the tree of an earlier run, shows that tree, attaches
    /// only the tabs on screen, and sends keys and the wheel's `rows` to the
    /// focused pane's tab.
    #[gpui_kit::test]
    fn reopening_draws_the_kept_tree_and_reattaches_each_tab_on_screen(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let daemon = FakeDaemon::start(
            "reopen-story",
            serde_json::to_value(reopened_tree()).unwrap(),
            json!({}),
        );
        let config = Config::default();
        let mut client = daemon.connect();
        let tab = terminal_tab(&mut client).unwrap();
        let writer = client.try_clone().unwrap();
        let test_writer = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let opening = cx.update(|cx| {
            open_app_window(None, &config.clone(), cx, move |_, cx| {
                cx.new(|cx| RootView::new(config, writer, tab, inbox, cx))
            })
        });
        let (window, root) = cx.foreground_executor().block_test(opening).unwrap();
        assert_eq!(tab, TabId(3));
        let viewport = cx
            .update_window(window, |_, window, _| window.viewport_size())
            .unwrap();
        settle(cx, "the first tree", |cx| {
            root.read_with(cx, |root, _| {
                root.connection.as_ref().is_some_and(|c| c.tree.is_some())
            })
        });
        draw(window, cx);
        cx.run_until_parked();
        let mut panes = Panes {
            daemon,
            window,
            root,
            client: test_writer,
            seen: 0,
            marker: 1000,
            syncs: 0,
        };

        let area = Bounds::new(
            point(px(SIDEBAR_WIDTH), px(0.)),
            size(viewport.width - px(SIDEBAR_WIDTH), viewport.height),
        );
        let (a, b) = (
            cells(panes.bounds("pane-10", cx), cx),
            cells(panes.bounds("pane-20", cx), cx),
        );
        assert_eq!(
            panes.news(),
            [
                ClientMessage::GetTree { id: 1 },
                ClientMessage::Subscribe,
                attach(3, cells(area, cx)),
                attach(2, a),
                resize(3, b),
            ],
            "criterion 2"
        );

        for tab in 1..=3 {
            panes
                .daemon
                .send_screen(tab, format!("screen-{tab}").as_bytes());
        }
        panes.sync(cx);
        panes.draw(cx);
        assert_eq!(panes.views(cx), [2, 3], "criterion 3");
        assert_eq!(panes.row_0(2, cx), "screen-2", "criterion 3");
        assert_eq!(panes.row_0(3, cx), "screen-3", "criterion 3");
        let sidebar = panes.sidebar_text(cx);
        for title in ["Workspace 1", "Workspace 2"] {
            assert!(
                holds(&sidebar, title),
                "criterion 3: {title} in {sidebar:?}"
            );
        }
        assert_eq!(panes.news(), [], "criterion 3");

        assert_eq!(panes.focus(cx), "tab 3", "criterion 4");
        cx.simulate_keystrokes(panes.window, "x tab");
        panes.daemon.send_frame(&Frame {
            tab: 3,
            bytes: b"\x1b[?1h".to_vec(),
        });
        panes.sync(cx);
        cx.simulate_keystrokes(panes.window, "up");
        assert_eq!(
            panes.frames(),
            [
                (3, b"x".to_vec()),
                (3, b"\t".to_vec()),
                (3, b"\x1bOA".to_vec())
            ],
            "criterion 4"
        );

        let mut printed = gis_term::Terminal::new(80, 24, 1 << 20).unwrap();
        for n in 1..=100 {
            printed.write(format!("n{n}\r\n").as_bytes());
        }
        panes.daemon.serve_rows(printed);
        wheel_over(panes.window, center(panes.bounds("pane-20", cx)), cx);
        let view = panes.view(3, cx);
        run_until(panes.window, cx, "n68 on top of tab 3", |cx| {
            view.read_with(cx, |view, _| view.asked().is_none())
                && shown(&panes, 3, cx).first().map(String::as_str) == Some("n68")
        });
        let rows: Vec<(u64, u64, u64)> = panes
            .news()
            .iter()
            .map(|message| match message {
                ClientMessage::Rows {
                    tab, from, count, ..
                } => (*tab, *from, *count),
                other => panic!("criterion 5: {other:?} sent with the wheel"),
            })
            .collect();
        assert_eq!(rows, [(3, 0, 0), (3, 67, 10)], "criterion 5");
        let rows_shown = shown(&panes, 3, cx);
        let expected: Vec<String> = (68..=77).map(|n| format!("n{n}")).collect();
        assert_eq!(rows_shown[..10], expected, "criterion 5");
        assert!(rows_shown.iter().any(|row| row == "n70"), "criterion 5");
    }

    /// GHO-118: workspace 1, selected, split right into pane A (`zsh` and
    /// `vim`, `vim` active) and pane B with no tabs; workspace 2 beside it.
    fn see_through_tree() -> Tree {
        let w1 = workspace(
            1,
            split(Axis::Right, 0.5, leaf(A), leaf(B)),
            vec![
                pane(A, &[(ZSH, "zsh"), (VIM, "vim")], VIM),
                pane(B, &[], 99),
            ],
            A,
        );
        let w2 = workspace(2, leaf(C), vec![pane(C, &[(C_TAB, "c")], C_TAB)], C);
        tree_of(vec![w1, w2])
    }

    fn at(colour: Rgb, alpha: f32) -> Hsla {
        Hsla {
            a: alpha,
            ..hsla(colour)
        }
    }

    const BLACK: Rgb = Rgb(0, 0, 0);
    const WHITE: Rgb = Rgb(0xff, 0xff, 0xff);

    /// What a frame painted: each quad's colour and its bounds cut to its
    /// content mask, in the window's pixels.
    struct Painted(Vec<(Hsla, Bounds<Pixels>)>);

    impl Painted {
        fn of(window: AnyWindowHandle, cx: &mut TestAppContext) -> Painted {
            let (quads, scale) = quads(window, cx);
            let logical = |bounds: Bounds<ScaledPixels>| {
                Bounds::new(
                    point(px(bounds.origin.x.0 / scale), px(bounds.origin.y.0 / scale)),
                    size(
                        px(bounds.size.width.0 / scale),
                        px(bounds.size.height.0 / scale),
                    ),
                )
            };
            Painted(
                quads
                    .iter()
                    .map(|quad| {
                        let shown = quad.bounds.intersect(&quad.content_mask.bounds);
                        (quad.background.as_solid().unwrap(), logical(shown))
                    })
                    .collect(),
            )
        }

        /// The colours of the quads that cover all of `area`.
        fn covering(&self, area: Bounds<Pixels>) -> Vec<Hsla> {
            self.0
                .iter()
                .filter(|(_, shown)| {
                    shown.origin.x <= area.origin.x
                        && shown.origin.y <= area.origin.y
                        && shown.bottom_right().x >= area.bottom_right().x
                        && shown.bottom_right().y >= area.bottom_right().y
                })
                .map(|(colour, _)| *colour)
                .collect()
        }

        /// The colours of the quads painted on some of `area`.
        fn inside(&self, area: Bounds<Pixels>) -> Vec<Hsla> {
            self.0
                .iter()
                .filter(|(_, shown)| !shown.intersect(&area).is_empty())
                .map(|(colour, _)| *colour)
                .collect()
        }

        /// The colours of the quads at exactly `bounds`.
        fn at(&self, bounds: Bounds<Pixels>) -> Vec<Hsla> {
            self.0
                .iter()
                .filter(|(_, shown)| *shown == bounds)
                .map(|(colour, _)| *colour)
                .collect()
        }
    }

    fn whole_window() -> Bounds<Pixels> {
        Bounds::new(point(px(0.), px(0.)), size(px(1200.), px(600.)))
    }

    fn sidebar_column() -> Bounds<Pixels> {
        Bounds::new(point(px(0.), px(0.)), size(px(SIDEBAR_WIDTH), px(600.)))
    }

    /// A pane's tab strip and the area below it, inside its 1 px border.
    fn strip_and_below(pane: Bounds<Pixels>) -> (Bounds<Pixels>, Bounds<Pixels>) {
        let inner = Bounds::new(
            pane.origin + point(px(1.), px(1.)),
            size(pane.size.width - px(2.), pane.size.height - px(2.)),
        );
        let strip = Bounds::new(inner.origin, size(inner.size.width, px(TAB_BAR_HEIGHT)));
        let below = Bounds::new(
            inner.origin + point(px(0.), px(TAB_BAR_HEIGHT)),
            size(inner.size.width, inner.size.height - px(TAB_BAR_HEIGHT)),
        );
        (strip, below)
    }

    /// Criterion 3 in one frame of the owner's config.
    fn assert_sidebar_see_through(frame: &str, painted: &Painted) {
        assert_eq!(
            painted.covering(whole_window()),
            [],
            "{frame}: a quad covers the window"
        );
        assert!(
            painted.covering(sidebar_column()).contains(&at(BLACK, 0.7)),
            "{frame}: no tint over the sidebar"
        );
        let opaque: Vec<Hsla> = painted
            .inside(sidebar_column())
            .into_iter()
            .filter(|colour| colour.a > 0.7)
            .collect();
        assert_eq!(opaque, [], "{frame}: quads in the sidebar above 0.7");
    }

    /// Criterion 4 in one frame of the owner's config, for the pane at
    /// `pane`.
    fn assert_bar_see_through(frame: &str, painted: &Painted, pane: Bounds<Pixels>) {
        let theme = Theme::twilight();
        let (strip, below) = strip_and_below(pane);
        assert!(
            painted
                .covering(strip)
                .contains(&at(theme.tab_bar_background, 0.7)),
            "{frame}: no strip at 0.7 over {strip:?}"
        );
        let opaque: Vec<Hsla> = painted
            .inside(strip)
            .into_iter()
            .filter(|colour| colour.a > 0.7)
            .collect();
        assert_eq!(opaque, [], "{frame}: quads in the strip above 0.7");
        assert!(
            painted.covering(below).contains(&at(theme.background, 1.)),
            "{frame}: no opaque floor under the bar of {pane:?}"
        );
    }

    /// A `RootView` with `config` in a 1200 by 600 window from
    /// `open_app_window`, writing to `written` and reading from `feed`,
    /// which sends nothing until the test does, so its first frames come
    /// before any tree; and the frame painted as the window opened.
    fn open_before_the_tree(
        written: &FakeDaemon,
        feed: &FakeDaemon,
        config: Config,
        cx: &mut TestAppContext,
    ) -> (AnyWindowHandle, Entity<RootView>, Painted) {
        cx.executor().allow_parking();
        let writer = written.connect();
        let inbox = read_daemon(feed.connect()).unwrap();
        let opening = cx.update(|cx| {
            open_app_window(
                Some(size(px(1200.), px(600.))),
                &config.clone(),
                cx,
                move |_, cx| cx.new(|cx| RootView::new(config, writer, TabId(VIM), inbox, cx)),
            )
        });
        let (window, root) = cx.foreground_executor().block_test(opening).unwrap();
        let at_open = Painted::of(window, cx);
        (window, root, at_open)
    }

    /// Gives the view of `open_before_the_tree` `tree` and draws it.
    fn feed_tree(
        feed: &FakeDaemon,
        window: AnyWindowHandle,
        root: &Entity<RootView>,
        tree: &Tree,
        cx: &mut TestAppContext,
    ) {
        feed.send(&DaemonMessage::Tree { tree: tree.clone() });
        let root = root.clone();
        run_until(window, cx, "the tree", |cx| {
            root.read_with(cx, |root, _| {
                root.connection.as_ref().unwrap().tree.as_ref() == Some(tree)
            })
        });
        draw(window, cx);
    }

    fn has_tree(root: &Entity<RootView>, cx: &TestAppContext) -> bool {
        root.read_with(cx, |root, _| {
            root.connection.as_ref().unwrap().tree.is_some()
        })
    }

    /// GHO-118, criteria 3 and 4: with the owner's config no frame, from
    /// the one drawn as the window opens to the one of the tree, holds a
    /// quad over the whole window; the sidebar and each strip are at 0.7
    /// under the tint, and each pane is opaque below its bar.
    #[gpui_kit::test]
    fn criteria_3_and_4_the_sidebar_and_tab_bars_let_the_desktop_through(cx: &mut TestAppContext) {
        let written = FakeDaemon::start("chrome-written", tree_on(VIM), json!({}));
        let feed = FakeDaemon::start("chrome-feed", tree_on(VIM), json!({}));
        let (window, root, at_open) = open_before_the_tree(&written, &feed, owners_config(), cx);
        assert!(!has_tree(&root, cx), "a tree came before the first frame");
        let alone = Bounds::new(point(px(SIDEBAR_WIDTH), px(0.)), size(px(1000.), px(600.)));
        assert_sidebar_see_through("at open", &at_open);
        assert_bar_see_through("at open", &at_open, alone);

        draw(window, cx);
        assert!(!has_tree(&root, cx), "a tree came before the second frame");
        let before = Painted::of(window, cx);
        assert_sidebar_see_through("before the tree", &before);
        assert_bar_see_through("before the tree", &before, alone);

        feed_tree(&feed, window, &root, &see_through_tree(), cx);
        let mut visual = VisualTestContext::from_window(window, cx);
        let mut bounds = |selector| visual.debug_bounds(selector).unwrap();
        let (a, b, selected) = (bounds("pane-10"), bounds("pane-20"), bounds("workspace-1"));
        let drawn = Painted::of(window, cx);
        assert_sidebar_see_through("with the tree", &drawn);
        assert_eq!(
            drawn.at(selected),
            [at(Theme::twilight().sidebar_selected, 0.7)]
        );
        assert_bar_see_through("pane A", &drawn, a);
        assert_bar_see_through("pane B, no tabs", &drawn, b);

        cx.update_window(window, |_, window, cx| {
            root.update(cx, |root, cx| {
                root.run_action(find("palette.open").unwrap(), Map::new(), window, cx)
            })
        })
        .unwrap();
        draw(window, cx);
        let palette = Painted::of(window, cx);
        let panel = (at(Theme::twilight().sidebar_background, 1.), px(480.));
        assert!(
            palette
                .0
                .iter()
                .any(|(colour, shown)| (*colour, shown.size.width) == panel),
            "the palette's panel is not opaque"
        );
        assert_eq!(
            palette.covering(whole_window()),
            [],
            "the palette's backdrop paints nothing"
        );
    }

    /// GHO-118, criterion 5: with the defaults the window is drawn as before
    /// GHO-118: `Root`'s white under everything, the chrome opaque, no tint.
    #[gpui_kit::test]
    fn criterion_5_the_defaults_draw_an_opaque_window(cx: &mut TestAppContext) {
        let theme = Theme::twilight();
        let white = [at(WHITE, 1.)];
        let written = FakeDaemon::start("defaults-written", tree_on(VIM), json!({}));
        let feed = FakeDaemon::start("defaults-feed", tree_on(VIM), json!({}));
        let (window, root, at_open) = open_before_the_tree(&written, &feed, Config::default(), cx);
        assert_eq!(at_open.covering(whole_window()), white, "at open");

        feed_tree(&feed, window, &root, &see_through_tree(), cx);
        let mut visual = VisualTestContext::from_window(window, cx);
        let mut bounds = |selector| visual.debug_bounds(selector).unwrap();
        let (a, b, vim) = (bounds("pane-10"), bounds("pane-20"), bounds("tab-12"));
        let selected = bounds("workspace-1");
        let drawn = Painted::of(window, cx);
        assert_eq!(drawn.covering(whole_window()), white);
        assert_eq!(
            drawn.inside(sidebar_column()),
            [
                at(WHITE, 1.),
                at(theme.sidebar_background, 1.),
                at(theme.sidebar_selected, 1.)
            ],
            "the column and the selected row, and no tint"
        );
        assert_eq!(drawn.at(selected), [at(theme.sidebar_selected, 1.)]);
        for pane in [a, b] {
            let (strip, _) = strip_and_below(pane);
            assert_eq!(drawn.at(strip), [at(theme.tab_bar_background, 1.)]);
        }
        assert_eq!(
            drawn.at(strip_and_below(b).1),
            [],
            "the pane with no tabs is filled at the defaults"
        );
        assert_eq!(drawn.at(vim), [at(theme.tab_active, 1.)]);

        let empty = Panes::open("defaults-empty", &Tree::new(), 3, cx);
        assert_eq!(
            Painted::of(empty.window, cx).covering(whole_window()),
            white
        );
        let (failed, _) = open_failed(Config::default(), cx);
        assert_eq!(Painted::of(failed, cx).covering(whole_window()), white);
    }

    /// A window from `open_app_window` showing `RootView::failed`, drawn.
    fn open_failed(config: Config, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<RootView>) {
        let opening = cx.update(|cx| {
            open_app_window(None, &config.clone(), cx, |_, cx| {
                cx.new(|_| RootView::failed(config, "no gisd at /nowhere/gisd".into()))
            })
        });
        let (window, root) = cx.foreground_executor().block_test(opening).unwrap();
        draw(window, cx);
        (window, root)
    }

    /// GHO-118, criterion 6: below opacity 1 the empty view's text and the
    /// error lie on the theme's background, opaque, in its foreground.
    #[gpui_kit::test]
    fn criterion_6_text_lies_on_an_opaque_fill(cx: &mut TestAppContext) {
        let floor = at(Theme::twilight().background, 1.);
        let empty = Panes::open_with("chrome-empty", &Tree::new(), 3, owners_config(), cx);
        let (failed, error) = open_failed(owners_config(), cx);
        for (what, window, root, line) in [
            ("the empty view", empty.window, &empty.root, "cmd+n"),
            ("the error", failed, &error, "/nowhere/gisd"),
        ] {
            let (text, bounds) =
                root.read_with(cx, |root, _| (root.drawn.text(), root.drawn.bounds()));
            assert!(text.contains(line), "{what} drew {text:?}");
            let painted = Painted::of(window, cx);
            assert!(
                painted.covering(bounds).contains(&floor),
                "{what}: no opaque fill under {bounds:?}"
            );
            assert!(
                !painted.inside(whole_window()).contains(&at(WHITE, 1.)),
                "{what}: Root's white is painted"
            );
        }
    }

    /// GHO-118: `ChromeColors` is set by each `RootView::new`, so a second
    /// view with another config draws that config's colours.
    #[gpui_kit::test]
    fn a_second_root_view_draws_its_own_configs_chrome(cx: &mut TestAppContext) {
        let theme = Theme::twilight();
        let _first = Panes::open("chrome-first", &see_through_tree(), VIM, cx);
        let global = |cx: &TestAppContext| cx.read(|cx| *cx.global::<ChromeColors>());
        assert_eq!(global(cx), ChromeColors::new(&theme, &Config::default()));
        let second = Panes::open_with(
            "chrome-second",
            &see_through_tree(),
            VIM,
            owners_config(),
            cx,
        );
        assert_eq!(global(cx), ChromeColors::new(&theme, &owners_config()));
        let painted = Painted::of(second.window, cx);
        assert_eq!(
            painted.at(sidebar_column()),
            [at(theme.sidebar_background, 0.7), at(BLACK, 0.7)]
        );
    }
}

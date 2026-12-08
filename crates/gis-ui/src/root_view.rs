use std::future::poll_fn;
use std::io;
use std::rc::Rc;
use std::task::Poll;

use gis_config::{Config, Keymap};
use gis_core::actions::{ActionSpec, RunsIn};
use gis_core::tree::TabId;
use gis_proto::{Client, ClientMessage, DaemonMessage, Outcome};
use gpui_kit::{
    Context, Entity, IntoElement, KeyDownEvent, MouseDownEvent, Render, SharedString, StyledText,
    Task, TextLayout, Window, div, prelude::*,
};
use serde_json::{Map, Value};

use crate::command_palette::{CommandPalette, PaletteEvent};
use crate::hotkeys::{Route, catalog_keymap, route, stroke_text};
use crate::reader::{DaemonInbox, FromDaemon};
use crate::terminal_view::{Feed, TerminalView};

/// Requests sent and not yet answered that `RootView` keeps the action of,
/// to name it in an error. *First value.*
const SENT_LIMIT: usize = 64;

/// The window's root: the tab it was started on, or why there is none.
pub struct RootView {
    config: Config,
    connection: Option<Connection>,
    /// Why there is no terminal, or why the connection ended.
    message: Option<SharedString>,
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
}

struct Connection {
    client: Rc<Client>,
    tab: TabId,
    terminal: Entity<TerminalView>,
    requests: Requests,
    _reading: Task<()>,
}

/// The ids of requests sent, and the action of each not yet answered.
#[derive(Default)]
struct Requests {
    last_id: u64,
    unanswered: Vec<(u64, &'static str)>,
}

impl RootView {
    /// Shows `tab` with `config` over `client`, the connection the app
    /// writes to, fed by `inbox`, the reader of a clone of it.
    pub fn new(
        config: Config,
        client: Client,
        tab: TabId,
        inbox: DaemonInbox,
        cx: &mut Context<Self>,
    ) -> RootView {
        let client = Rc::new(client);
        let terminal = match TerminalView::new(tab, Rc::clone(&client), config.clone()) {
            Ok(terminal) => cx.new(|_| terminal),
            Err(err) => {
                let _ = client.shutdown();
                return RootView::failed(config, format!("cannot make a terminal: {err}"));
            }
        };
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
        RootView {
            config,
            connection: Some(Connection {
                client,
                tab,
                terminal,
                requests: Requests::default(),
                _reading: reading,
            }),
            message: None,
            drawn: TextLayout::default(),
            keymap: catalog_keymap(),
            stroke: String::new(),
            took_last: false,
            palette: None,
        }
    }

    /// Shows `error`: why the app has no connection to `gisd`.
    pub fn failed(config: Config, error: String) -> RootView {
        RootView {
            config,
            connection: None,
            message: Some(error.into()),
            drawn: TextLayout::default(),
            keymap: catalog_keymap(),
            stroke: String::new(),
            took_last: false,
            palette: None,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Runs `action` with `args`: the one way a view runs an action. An
    /// action of `gisd` goes as a `request`, its `result` awaited by no one;
    /// with no connection it is dropped. While the palette is open only
    /// `app.quit` runs. `terminal.copy` and `terminal.paste` come with
    /// `GHO-21`; until then they run nothing.
    pub fn run_action(
        &mut self,
        action: &'static ActionSpec,
        args: Map<String, Value>,
        cx: &mut Context<Self>,
    ) {
        if self.palette.is_some() && action.name != "app.quit" {
            return;
        }
        match (action.runs_in, action.name) {
            (RunsIn::Daemon, _) => {
                if let Some(connection) = &mut self.connection {
                    connection.request(action.name, args);
                }
            }
            (RunsIn::App, "app.quit") => cx.quit(),
            (RunsIn::App, "palette.open") => {
                let palette = cx.new(|cx| CommandPalette::new(self.config.theme.clone(), cx));
                cx.subscribe(&palette, |root, _, event: &PaletteEvent, cx| {
                    root.palette = None;
                    cx.notify();
                    if let PaletteEvent::Run { action, args } = event {
                        root.run_action(action, args.clone(), cx);
                    }
                })
                .detach();
                self.palette = Some(palette);
                cx.notify();
            }
            (RunsIn::App, _) => {}
        }
    }

    /// Routes a key down before the terminal sees it, and stops each key it
    /// takes, so that neither the terminal nor the input method gets it. A
    /// modifier alone is left to the terminal and leaves a chord pending. A
    /// repeat runs nothing: one press of a held `cmd+t` opens one tab.
    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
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
                self.run_action(action, Map::new(), cx);
            }
        }
    }

    /// Takes one thing the reader handed over.
    pub fn receive(&mut self, item: FromDaemon, cx: &mut Context<Self>) {
        let Some(connection) = &mut self.connection else {
            return;
        };
        let shown = connection.tab.0;
        match item {
            FromDaemon::Screen { tab, bytes } if tab == shown => connection
                .terminal
                .update(cx, |view, cx| view.feed(Feed::Screen(&bytes), cx)),
            FromDaemon::Output(frame) if frame.tab == shown => connection
                .terminal
                .update(cx, |view, cx| view.feed(Feed::Output(&frame.bytes), cx)),
            FromDaemon::Rows {
                id,
                tab,
                from,
                count,
                history,
                bytes,
            } if tab == shown => connection.terminal.update(cx, |view, cx| {
                view.feed(
                    Feed::Rows {
                        id,
                        from,
                        count,
                        history,
                        bytes: &bytes,
                    },
                    cx,
                )
            }),
            FromDaemon::Lagged { tab } if tab == shown => {
                connection
                    .terminal
                    .update(cx, |view, _| view.attach_again());
            }
            FromDaemon::Message(DaemonMessage::Result { id, outcome }) => {
                if let Some(error) = connection.requests.answered(id, &outcome) {
                    eprintln!("{error}");
                }
            }
            FromDaemon::Ended(why) => {
                self.message = Some(why.into());
                cx.notify();
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn terminal(&self) -> Option<&Entity<TerminalView>> {
        self.connection
            .as_ref()
            .map(|connection| &connection.terminal)
    }
}

impl Connection {
    /// Sends a `request` for `action`. A write that failed may have sent
    /// part of it, so the connection ends, as after a key that failed.
    fn request(&mut self, action: &'static str, args: Map<String, Value>) {
        let id = self.requests.last_id + 1;
        self.requests.last_id = id;
        let message = ClientMessage::Request {
            id,
            action: action.to_owned(),
            args,
        };
        match self.client.send(&message) {
            Ok(()) => self.requests.sent(id, action),
            Err(err) => {
                if err.kind() == io::ErrorKind::WouldBlock {
                    eprintln!(
                        "ghostinshell: gisd took no {action} request; closing the connection"
                    );
                }
                let _ = self.client.shutdown();
            }
        }
    }
}

impl Requests {
    fn sent(&mut self, id: u64, action: &'static str) {
        if self.unanswered.len() == SENT_LIMIT {
            self.unanswered.remove(0);
        }
        self.unanswered.push((id, action));
    }

    /// Forgets request `id`, and returns the line to write when `outcome`
    /// is an error.
    fn answered(&mut self, id: u64, outcome: &Outcome) -> Option<String> {
        let action = self
            .unanswered
            .iter()
            .position(|(sent, _)| *sent == id)
            .map(|at| self.unanswered.remove(at).1);
        let Outcome::Error(error) = outcome else {
            return None;
        };
        Some(match action {
            Some(action) => format!("ghostinshell: gisd cannot run {action}: {error}"),
            None => format!("ghostinshell: gisd answered request {id}: {error}"),
        })
    }
}

impl Drop for RootView {
    /// Ends the connection, which ends the reader blocked reading it.
    fn drop(&mut self) {
        if let Some(connection) = &self.connection {
            let _ = connection.client.shutdown();
        }
    }
}

impl Render for RootView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = div()
            .relative()
            .size_full()
            .capture_key_down(cx.listener(Self::key_down))
            .capture_any_mouse_down(cx.listener(|root, _: &MouseDownEvent, _, _| {
                root.keymap.cancel();
            }));
        let root = match (&self.message, &self.connection) {
            (None, Some(connection)) => root.child(connection.terminal.clone()),
            (message, _) => {
                let text = StyledText::new(message.clone().unwrap_or_default());
                self.drawn = text.layout().clone();
                root.p_4().child(text)
            }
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
    use std::time::{Duration, Instant};

    use gis_config::Config;
    use gis_core::actions::find;
    use gis_core::tree::TabId;
    use gis_proto::{Client, ClientMessage, DaemonMessage, Outcome};
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{
        AnyWindowHandle, AppContext, Entity, KeyDownEvent, Keystroke, Modifiers, MouseButton,
        MouseDownEvent, PlatformInput, TestAppContext, WindowHandle, point, px,
    };
    use serde_json::{Map, json};

    use super::{Requests, RootView, SENT_LIMIT};
    use crate::command_palette::tests::mouse_down;
    use crate::fake_daemon::{DEADLINE, FakeDaemon, Received, empty_tree};
    use crate::reader::{ReaderWatch, read_daemon};
    use crate::startup::open_app_window;
    use crate::startup::tests::app_window;
    use crate::terminal_view::tests::{draw, run_until, window_size};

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
        let window = cx.open_window(window_size(80, 24, cx), |_, cx| {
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
        let daemon = FakeDaemon::start("root-hotkeys", empty_tree(), json!({}));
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
        let daemon = FakeDaemon::start("root-held", empty_tree(), json!({}));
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
        let daemon = FakeDaemon::start("root-chord-end", empty_tree(), json!({}));
        let (window, _, client) = attached(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window.into(), "cmd-k shift z");
        let received = received_by(&daemon, &client, 1001);
        assert_eq!(requests(&received), [ask("pane.zoom")]);
        assert_eq!(inputs(&received), Vec::<Vec<u8>>::new());

        cx.simulate_keystrokes(window.into(), "cmd-k");
        let click = MouseDownEvent {
            button: MouseButton::Left,
            position: point(px(10.), px(10.)),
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
        let daemon = FakeDaemon::start("root-repeat", empty_tree(), json!({}));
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
        let daemon = FakeDaemon::start("root-actions-closed", empty_tree(), json!({}));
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
        let daemon = FakeDaemon::start("root-results", empty_tree(), json!({}));
        let (window, _, client) = attached(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window.into(), "cmd-t");
        received_by(&daemon, &client, 1001);
        run_until(window, cx, "the ok result taken", |cx| {
            window
                .read_with(cx, |root, _| {
                    root.connection
                        .as_ref()
                        .unwrap()
                        .requests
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
    fn an_error_result_is_one_line_with_its_action() {
        let mut requests = Requests::default();
        requests.sent(1, "pane.zoom");
        requests.sent(2, "tab.new-terminal");
        let error = Outcome::Error("gisd cannot run pane.zoom yet".into());
        assert_eq!(
            requests.answered(1, &error).as_deref(),
            Some("ghostinshell: gisd cannot run pane.zoom: gisd cannot run pane.zoom yet")
        );
        assert_eq!(
            requests.answered(1, &error).as_deref(),
            Some("ghostinshell: gisd answered request 1: gisd cannot run pane.zoom yet")
        );
        assert_eq!(requests.answered(2, &Outcome::Ok(json!({}))), None);
        assert!(requests.unanswered.is_empty());

        for id in 0..SENT_LIMIT as u64 * 2 {
            requests.sent(id, "tab.close");
        }
        assert_eq!(requests.unanswered.len(), SENT_LIMIT);
        assert_eq!(requests.unanswered[0].0, SENT_LIMIT as u64);
    }

    #[gpui_kit::test]
    fn closing_the_window_ends_the_connection_and_the_reader(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-close", empty_tree(), json!({}));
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
        let daemon = FakeDaemon::start("root-gone", empty_tree(), json!({}));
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
            let daemon = FakeDaemon::start(name, empty_tree(), json!({}));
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
        let daemon = FakeDaemon::start("root-palette-focus", empty_tree(), json!({}));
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
        let daemon = FakeDaemon::start("root-palette-keys", empty_tree(), json!({}));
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
        let daemon = FakeDaemon::start("root-palette-click", empty_tree(), json!({}));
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
            open_app_window(None, cx, |_, cx| {
                cx.new(|_| RootView::failed(Config::default(), "no gisd".into()))
            })
        });
        let (window, root) = cx.foreground_executor().block_test(opening).unwrap();
        root.update(cx, |root, cx| {
            root.run_action(find("palette.open").unwrap(), Map::new(), cx)
        });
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
}

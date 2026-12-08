use std::cell::RefCell;
use std::rc::Rc;

use gis_config::{Config, config_dir, load_config};
use gis_core::tree::{TabId, Tree};
use gis_proto::{Client, ClientError};
use gpui_kit::base::Root;
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, Entity, Global, KeyBinding, NoAction, Pixels, Render,
    Size, Styled, Task, Window, WindowBackgroundAppearance, WindowBounds, WindowOptions,
    transparent_black,
};
use serde_json::{Map, Value};

use crate::chrome::window_background;
use crate::{command_palette, terminal_view};

/// The config the app runs on: the file read once at start, or on an error
/// written to stderr, `Config::default()`.
pub fn startup_config() -> Config {
    load_config(&config_dir()).unwrap_or_else(|err| {
        eprintln!("ghostinshell: {err}");
        Config::default()
    })
}

/// Marks an `App` whose keys `open_app_window` has set up.
struct AppKeys;

impl Global for AppKeys {}

/// Opens a window as the app does, for the app and its tests: gpui-kit's
/// window, whose `Root` gives the theme, the rem size, the border and the
/// host for dialogs and toasts, around the view `build` makes, sized `size`
/// or as GPUI chooses, on `config`'s `window_background`. The first call in an `App` initializes gpui-kit and
/// gives a focused terminal the keys `Root` binds: tab and shift-tab, which
/// move focus, and the copy key, which copies `Root`'s text selection. In
/// the command palette no binding takes them. Elsewhere `Root` keeps them.
pub fn open_app_window<V: Render>(
    size: Option<Size<Pixels>>,
    config: &Config,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
) -> Task<gpui_kit::Result<(AnyWindowHandle, Entity<V>)>> {
    if !cx.has_global::<AppKeys>() {
        gpui_kit::init(cx);
        for context in [terminal_view::KEY_CONTEXT, command_palette::KEY_CONTEXT] {
            cx.bind_keys(
                ["tab", "shift-tab", copy_key()]
                    .map(|key| KeyBinding::new(key, NoAction, Some(context))),
            );
        }
        cx.set_global(AppKeys);
    }
    let options = WindowOptions {
        window_bounds: size.map(|size| {
            WindowBounds::Windowed(Bounds {
                origin: Default::default(),
                size,
            })
        }),
        window_background: window_background(config),
        ..WindowOptions::default()
    };
    let clear = options.window_background != WindowBackgroundAppearance::Opaque;
    // `gpui_kit::open_window`, with `Root` built clear when the desktop
    // shows through: its surface is otherwise filled with gpui-component's
    // theme background, and the window draws its first frame as it opens.
    let built = Rc::new(RefCell::new(None));
    let opening = cx.open_window(options, {
        let built = Rc::clone(&built);
        move |window, cx| {
            let view = build(window, cx);
            *built.borrow_mut() = Some(view.clone());
            cx.new(|cx| {
                let root = Root::new(view, window, cx);
                match clear {
                    true => root.bg(transparent_black()),
                    false => root,
                }
            })
        }
    });
    cx.spawn(async move |_| {
        let window = opening.await?;
        let view = built.borrow_mut().take().expect("open_window ran build");
        Ok((window.into(), view))
    })
}

/// The key gpui-base's `Root` copies with on this platform.
fn copy_key() -> &'static str {
    if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    }
}

/// The tab the window shows at start: the active tab of the selected
/// workspace's focused pane. A daemon holding no workspace is asked for one
/// with `workspace.new`, and its new tab is shown.
pub fn terminal_tab(client: &mut Client) -> Result<TabId, ClientError> {
    let tree: Tree = serde_json::from_value(client.get_tree()?).map_err(|err| {
        ClientError::Protocol(format!("gisd sent a tree this app cannot read: {err}"))
    })?;
    let window = &tree.window;
    let workspace = window
        .selected_workspace
        .and_then(|id| tree.workspace(id))
        .or(window.workspaces.first());
    let Some(workspace) = workspace else {
        let made = client.request("workspace.new", Map::new())?;
        return made
            .get("tab")
            .and_then(Value::as_u64)
            .map(TabId)
            .ok_or_else(|| {
                ClientError::Protocol(format!("gisd answered workspace.new with {made}"))
            });
    };
    workspace
        .pane(workspace.focused_pane)
        .map(|pane| pane.active_tab)
        .ok_or_else(|| {
            ClientError::Protocol(format!(
                "gisd's workspace {} has no focused pane {}",
                workspace.id.0, workspace.focused_pane.0
            ))
        })
}

#[cfg(test)]
pub(crate) mod tests {
    use gis_config::Config;
    use gis_core::tree::TabId;
    use gis_proto::{Client, ClientMessage, Frame};
    use gpui_kit::test::TestInput;
    use gpui_kit::{
        AnyWindowHandle, AppContext, Bounds, ElementInputHandler, Entity, Keystroke,
        TestAppContext, point, px,
    };
    use serde_json::json;

    use super::{copy_key, open_app_window, terminal_tab};
    use crate::fake_daemon::{FakeDaemon, Received, empty_tree, tree_on};
    use crate::reader::read_daemon;
    use crate::root_view::RootView;
    use crate::terminal_view::tests::{draw, pane_window_size, run_until};

    /// A `RootView` with `config` on tab 3 of `daemon`, in a window from
    /// `open_app_window` sized for 80 by 24 cells of the default font, drawn
    /// and attached, its reader blocked reading; and a clone of its
    /// connection for the test to write on.
    pub(crate) fn app_window(
        daemon: &FakeDaemon,
        config: Config,
        cx: &mut TestAppContext,
    ) -> (AnyWindowHandle, Entity<RootView>, Client) {
        cx.executor().allow_parking();
        let client = daemon.connect();
        let writer = client.try_clone().unwrap();
        let test_writer = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let size = pane_window_size(80, 24, cx);
        let opening = cx.update(|cx| {
            open_app_window(Some(size), &config.clone(), cx, move |_, cx| {
                cx.new(|cx| RootView::new(config, writer, TabId(3), inbox, cx))
            })
        });
        let (window, root) = cx.foreground_executor().block_test(opening).unwrap();
        draw(window, cx);
        daemon.wait_for("attach", |received| attach(received).is_some());
        (window, root, test_writer)
    }

    fn attach(received: &[Received]) -> Option<&ClientMessage> {
        received.iter().find_map(|received| match received {
            Received::Message(message @ ClientMessage::Attach { .. }) => Some(message),
            _ => None,
        })
    }

    /// Everything `daemon` received once a `detach` for `marker`, a tab the
    /// view does not show, written after it on `client` arrived.
    fn received_by(daemon: &FakeDaemon, client: &Client, marker: u64) -> Vec<Received> {
        let detach = Received::Message(ClientMessage::Detach { tab: marker });
        client.send(&ClientMessage::Detach { tab: marker }).unwrap();
        daemon.wait_for("the marker", |received| received.contains(&detach))
    }

    /// The bytes of each input frame for tab 3, in the order they arrived.
    fn inputs(received: &[Received]) -> Vec<Vec<u8>> {
        received
            .iter()
            .filter_map(|received| match received {
                Received::Frame(frame) if frame.tab == 3 => Some(frame.bytes.clone()),
                _ => None,
            })
            .collect()
    }

    fn asked(received: &[Received]) -> Vec<&str> {
        received
            .iter()
            .filter_map(|received| match received {
                Received::Message(ClientMessage::Request { action, .. }) => Some(action.as_str()),
                _ => None,
            })
            .collect()
    }

    #[gpui_kit::test]
    fn criterion_8_the_apps_window_gives_tab_shift_tab_and_the_copy_key_to_the_terminal(
        cx: &mut TestAppContext,
    ) {
        let daemon = FakeDaemon::start("startup-app-keys", tree_on(3), json!({}));
        let (window, root, client) = app_window(&daemon, Config::default(), cx);
        cx.update_window(window, |_, window, cx| {
            let terminal = root.read(cx).terminal().unwrap().clone();
            assert_eq!(
                window.focused(cx).as_ref(),
                terminal.read(cx).focus_handle()
            );
            let stack = window.context_stack();
            for key in ["tab", "shift-tab", copy_key()] {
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
        cx.simulate_keystrokes(window, "tab shift-tab cmd-c shift-f10 escape enter cmd-t");
        let received = received_by(&daemon, &client, 1001);
        let expected: [&[u8]; 5] = [b"\t", b"\x1b[Z", b"\x1b[21;2~", b"\x1b", b"\r"];
        assert_eq!(inputs(&received), expected);
        assert_eq!(asked(&received), ["tab.new-terminal"]);
    }

    /// The keys and chords the hotkey and key tests type in a bare window
    /// do the same in the app's window. `cmd-k cmd-c z` sends `z`: the
    /// hotkey listener saw `cmd-c`, which ended the chord.
    #[gpui_kit::test]
    fn keys_and_chords_in_the_apps_window_work_as_in_a_bare_window(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("startup-app-chords", tree_on(3), json!({}));
        let (window, _, client) = app_window(&daemon, Config::default(), cx);
        cx.simulate_keystrokes(window, "cmd-k x cmd-c a cmd-k cmd-c z cmd-k z");
        cx.simulate_keystrokes(window, "e c h o space h i enter ctrl-c");
        let received = received_by(&daemon, &client, 1001);
        assert_eq!(
            attach(&received),
            Some(&ClientMessage::Attach {
                tab: 3,
                cols: 80,
                rows: 24
            })
        );
        assert_eq!(asked(&received), ["pane.zoom"]);
        let inputs = inputs(&received);
        assert_eq!(inputs.concat(), b"azecho hi\r\x03");
        assert_eq!(inputs.len(), 11, "one frame a key: {inputs:?}");
    }

    /// shift-tab is the encoder's: `ESC[Z` in cursor key application
    /// mode, a Kitty sequence once the shell asks for one.
    #[gpui_kit::test]
    fn shift_tab_in_the_apps_window_follows_the_terminals_modes(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("startup-app-modes", tree_on(3), json!({}));
        let (window, root, client) = app_window(&daemon, Config::default(), cx);
        daemon.send_screen(3, b"$ ");
        let output = |bytes: &[u8], row: &str, cx: &mut TestAppContext| {
            daemon.send_frame(&Frame {
                tab: 3,
                bytes: bytes.to_vec(),
            });
            run_until(window, cx, row, |cx| {
                root.read_with(cx, |root, cx| {
                    let terminal = root.terminal().unwrap().read(cx);
                    terminal.grid().row_text(0).trim_end() == row
                })
            });
        };
        output(b"\x1b[?1hcursor", "$ cursor", cx);
        cx.simulate_keystrokes(window, "shift-tab up");
        output(b"\x1b[>1u kitty", "$ cursor kitty", cx);
        cx.simulate_keystrokes(window, "shift-tab");
        let expected: [&[u8]; 3] = [b"\x1b[Z", b"\x1bOA", b"\x1b[9;2u"];
        assert_eq!(inputs(&received_by(&daemon, &client, 1001)), expected);
    }

    /// The input method composes at the terminal and commits once in the
    /// app's window.
    #[gpui_kit::test]
    fn the_input_method_composes_and_commits_in_the_apps_window(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("startup-app-compose", tree_on(3), json!({}));
        let (window, root, client) = app_window(&daemon, Config::default(), cx);
        let input_method = |input: &dyn Fn(&mut TestInput, &mut gpui_kit::App),
                            cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                let terminal = root.read(cx).terminal().unwrap().clone();
                let bounds = Bounds::new(point(px(0.), px(0.)), window.viewport_size());
                input(
                    &mut TestInput::new(ElementInputHandler::new(bounds, terminal), window),
                    cx,
                );
                window.painted_underlines().len()
            })
            .unwrap()
        };
        assert_eq!(
            input_method(&|input, cx| input.compose_text(None, "に", None, cx), cx),
            1
        );
        assert_eq!(
            inputs(&received_by(&daemon, &client, 1001)),
            Vec::<Vec<u8>>::new()
        );
        assert_eq!(
            input_method(&|input, cx| input.commit_text("日本", cx), cx),
            0
        );
        let expected: [&[u8]; 1] = ["日本".as_bytes()];
        assert_eq!(inputs(&received_by(&daemon, &client, 1002)), expected);
    }

    /// `gpui_kit::init` and the terminal's bindings happen once, however
    /// many windows open; a window that shows an error opens the same way.
    #[gpui_kit::test]
    fn a_second_window_binds_nothing_again(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("startup-app-twice", tree_on(3), json!({}));
        app_window(&daemon, Config::default(), cx);
        let bindings =
            |cx: &mut TestAppContext| cx.update(|cx| cx.key_bindings().borrow().bindings().len());
        let once = bindings(cx);
        let opening = cx.update(|cx| {
            open_app_window(None, &Config::default(), cx, |_, cx| {
                cx.new(|_| RootView::failed(Config::default(), "no gisd".into()))
            })
        });
        cx.foreground_executor().block_test(opening).unwrap();
        assert_eq!(bindings(cx), once);
    }

    fn requests(daemon: &FakeDaemon) -> Vec<String> {
        daemon
            .received()
            .into_iter()
            .filter_map(|received| match received {
                Received::Message(ClientMessage::Request { action, .. }) => Some(action),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_daemon_with_no_workspace_is_asked_for_one() {
        let daemon = FakeDaemon::start(
            "startup-empty",
            empty_tree(),
            json!({"workspace": 1, "pane": 2, "tab": 3}),
        );
        let mut client = daemon.connect();
        assert_eq!(terminal_tab(&mut client).unwrap(), TabId(3));
        assert_eq!(requests(&daemon), ["workspace.new"]);
    }

    #[test]
    fn the_focused_panes_active_tab_is_shown_and_nothing_is_asked() {
        let tab = |id: u64| json!({"id": id, "title": "zsh", "kind": {"terminal": {"pid": null}}});
        let tree = json!({
            "window": {
                "id": 1,
                "workspaces": [{
                    "id": 5,
                    "title": "Workspace 1",
                    "directory": null,
                    "branch": null,
                    "root": {"leaf": 6},
                    "panes": [{"id": 6, "tabs": [tab(7), tab(8)], "active_tab": 8}],
                    "focused_pane": 6,
                    "zoomed_pane": null
                }],
                "selected_workspace": 5
            },
            "last_id": 8,
            "workspaces_made": 1
        });
        let daemon = FakeDaemon::start("startup-tabs", tree, json!({}));
        let mut client = daemon.connect();
        assert_eq!(terminal_tab(&mut client).unwrap(), TabId(8));
        assert_eq!(requests(&daemon), Vec::<String>::new());
    }
}

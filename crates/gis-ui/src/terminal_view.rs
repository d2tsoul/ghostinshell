use std::io;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gis_config::Config;
use gis_core::tree::TabId;
use gis_proto::{Client, ClientMessage, Frame};
use gis_term::{KeyEncoder, KeyPress, Terminal};
use gpui_kit::{
    Bounds, Context, EntityInputHandler, FocusHandle, Font, IntoElement, KeyDownEvent, Pixels,
    Point, Render, SharedString, UTF16Selection, Window, div, font, point, prelude::*, px,
};

use crate::terminal_element::{PaintBuffers, TerminalElement, cell_size};
use crate::terminal_grid::TerminalGrid;

/// The most cells the view asks `gisd` for, each way. *First value.*
pub const MAX_CELLS: u16 = 1000;

/// How long a write to `gisd` may wait on the UI thread before the view
/// gives up on the connection. *First value.*
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// The mirror's size until the view is laid out; nothing is sent at it.
const UNSIZED: (u16, u16) = (80, 24);

/// Bytes for the mirror, from the reader.
pub enum Feed<'a> {
    /// The tab's whole visible screen: the mirror starts afresh from it.
    Screen(&'a [u8]),
    Output(&'a [u8]),
}

/// One terminal tab of `gisd`, mirrored: the visible screen and no
/// scrollback, at the size the view was laid out at. It sends `attach` once
/// it knows its size, `resize` when the size changes, and each key and each
/// text the input method commits as one input frame, encoded in the
/// mirror's modes.
pub struct TerminalView {
    tab: TabId,
    client: Rc<Client>,
    config: Config,
    font: Font,
    mirror: Terminal,
    grid: TerminalGrid,
    /// The size last sent to `gisd`; none before the first layout.
    sent: Option<(u16, u16)>,
    paint: PaintBuffers,
    /// Made on the first draw, which takes focus when nothing has it.
    focus: Option<FocusHandle>,
    encoder: KeyEncoder,
    /// The input frame, reused for every key and commit.
    input: Frame,
    /// What the input method is composing, drawn at the cursor and sent
    /// only once committed; empty when it composes nothing.
    marked: SharedString,
}

impl TerminalView {
    /// `client` is the connection the view writes to; it reads nothing from it.
    pub fn new(
        tab: TabId,
        client: Rc<Client>,
        config: Config,
    ) -> Result<TerminalView, gis_term::Error> {
        // macOS refuses a timeout on a connection `gisd` has already closed,
        // and a write to one fails at once.
        let _ = client.set_write_timeout(Some(WRITE_TIMEOUT));
        Ok(TerminalView {
            tab,
            client,
            font: font(config.font_family.clone()),
            mirror: Terminal::new(UNSIZED.0, UNSIZED.1, 0)?,
            grid: TerminalGrid::new()?,
            config,
            sent: None,
            paint: PaintBuffers::default(),
            focus: None,
            encoder: KeyEncoder::new()?,
            input: Frame {
                tab: tab.0,
                bytes: Vec::new(),
            },
            marked: SharedString::default(),
        })
    }

    pub fn tab(&self) -> TabId {
        self.tab
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn grid(&self) -> &TerminalGrid {
        &self.grid
    }

    /// Rows of scrollback the mirror holds: always 0.
    pub fn history_len(&self) -> Result<usize, gis_term::Error> {
        self.mirror.history_len()
    }

    pub fn feed(&mut self, feed: Feed<'_>, cx: &mut Context<Self>) {
        match feed {
            Feed::Screen(bytes) => {
                let (cols, rows) = self.sent.unwrap_or(UNSIZED);
                match Terminal::new(cols, rows, 0) {
                    Ok(mirror) => {
                        self.mirror = mirror;
                        self.grid.redraw_all();
                    }
                    Err(err) => eprintln!("ghostinshell: cannot remake tab {}: {err}", self.tab.0),
                }
                self.mirror.write(bytes);
            }
            Feed::Output(bytes) => self.mirror.write(bytes),
        }
        cx.notify();
    }

    /// Asks `gisd` for the tab's screen again, after the reader dropped
    /// output the UI was too slow for.
    pub fn attach_again(&mut self) {
        if let Some((cols, rows)) = self.sent {
            self.send(ClientMessage::Attach {
                tab: self.tab.0,
                cols,
                rows,
            });
        }
    }

    pub(crate) fn font(&self) -> &Font {
        &self.font
    }

    pub(crate) fn font_size(&self) -> Pixels {
        px(self.config.font_size)
    }

    pub(crate) fn is_sized(&self) -> bool {
        self.sent.is_some()
    }

    pub(crate) fn paint_buffers(&mut self) -> &mut PaintBuffers {
        &mut self.paint
    }

    /// Called by the element once laid out: `cols` by `rows` cells fit.
    /// The first size is sent as `attach`, a changed one as `resize`; no
    /// room sends nothing. Then the grid reads the mirror.
    pub(crate) fn fit(&mut self, cols: u16, rows: u16) {
        if cols > 0 && rows > 0 {
            let size = (cols.min(MAX_CELLS), rows.min(MAX_CELLS));
            if self.sent != Some(size) {
                let (cols, rows) = size;
                let tab = self.tab.0;
                self.send(match self.sent {
                    None => ClientMessage::Attach { tab, cols, rows },
                    Some(_) => ClientMessage::Resize { tab, cols, rows },
                });
                if let Err(err) = self.mirror.resize(cols, rows) {
                    eprintln!("ghostinshell: cannot resize tab {tab}: {err}");
                }
                self.sent = Some(size);
            }
        }
        if self.sent.is_some()
            && let Err(err) = self.grid.update(&self.mirror, &self.config.theme)
        {
            eprintln!("ghostinshell: cannot read tab {}: {err}", self.tab.0);
        }
    }

    pub(crate) fn focus_handle(&self) -> Option<&FocusHandle> {
        self.focus.as_ref()
    }

    pub(crate) fn marked(&self) -> &SharedString {
        &self.marked
    }

    /// The mirror's cursor cell, column then row.
    pub(crate) fn cursor(&self) -> (u16, u16) {
        self.mirror.cursor().unwrap_or((0, 0))
    }

    /// Encodes a key down in the mirror's modes and sends it, then stops it.
    /// It leaves alone: every key while text is marked, which the input
    /// method owns; `cmd` and `fn` keys, which are the app's; option with a
    /// character key, which types what the layout gives it through the input
    /// method, unless with `ctrl`; and a key that encodes to nothing, whose text, if any, the
    /// input method then commits.
    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let mods = keystroke.modifiers;
        if keystroke.is_modifier_key() {
            // A modifier alone types nothing, whatever text it carries.
            cx.stop_propagation();
            return;
        }
        if !self.marked.is_empty()
            || mods.platform
            || mods.function
            || (mods.alt && !mods.control && keystroke.key.chars().nth(1).is_none())
        {
            return;
        }
        let press = KeyPress {
            key: &keystroke.key,
            text: keystroke.key_char.as_deref(),
            ctrl: mods.control,
            alt: mods.alt,
            shift: mods.shift,
            cmd: false,
            repeat: event.is_held,
        };
        self.input.bytes.clear();
        if let Err(err) = self
            .encoder
            .encode(&self.mirror, &press, &mut self.input.bytes)
        {
            eprintln!("ghostinshell: cannot encode {press:?}: {err}");
            return;
        }
        if !self.input.bytes.is_empty() {
            self.send_input();
            cx.stop_propagation();
        }
    }

    /// Sends `text` as one input frame.
    fn commit(&mut self, text: &str) {
        if !text.is_empty() {
            self.input.bytes.clear();
            self.input.bytes.extend_from_slice(text.as_bytes());
            self.send_input();
        }
    }

    fn send(&self, message: ClientMessage) {
        self.written(self.client.send(&message));
    }

    fn send_input(&self) {
        self.written(self.client.send_frame(&self.input));
    }

    /// A write that failed may have sent part of a frame, so the connection
    /// ends: the reader sees it end and the window says so, and every later
    /// write fails at once, its key dropped.
    fn written(&self, result: io::Result<()>) {
        let Err(err) = result else {
            return;
        };
        if err.kind() == io::ErrorKind::WouldBlock {
            eprintln!(
                "ghostinshell: gisd took no input for {} s; closing the connection",
                WRITE_TIMEOUT.as_secs()
            );
        }
        let _ = self.client.shutdown();
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focus = match &self.focus {
            Some(focus) => focus.clone(),
            None => {
                let focus = cx.focus_handle();
                if window.focused(cx).is_none() {
                    window.focus(&focus, cx);
                }
                self.focus.insert(focus).clone()
            }
        };
        div()
            .size_full()
            .track_focus(&focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(TerminalElement::new(cx.entity()))
    }
}

/// The view's text, for the input method, is the marked text alone, its
/// selection a caret at its end. Ranges count UTF-16 code units.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let units: Vec<u16> = self.marked.encode_utf16().collect();
        let range = range.start.min(units.len())..range.end.min(units.len());
        *adjusted = Some(range.clone());
        Some(String::from_utf16_lossy(units.get(range)?))
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.marked.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.marked.is_empty()).then(|| 0..self.marked.encode_utf16().count())
    }

    /// The input method accepts what it composed: it is sent as committed.
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let marked = std::mem::take(&mut self.marked);
        self.commit(&marked);
        cx.notify();
    }

    /// Committed text replaces the marked text and goes to the shell whole.
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = SharedString::default();
        self.commit(text);
        cx.notify();
    }

    /// New marked text replaces the old; empty text ends the composition and
    /// sends nothing.
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = SharedString::from(text.to_owned());
        cx.notify();
    }

    /// The cursor's cell, where the marked text is drawn and the input
    /// method puts its window.
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let cell = cell_size(window.text_system(), &self.font, self.font_size());
        let (col, row) = self.cursor();
        Some(Bounds::new(
            element_bounds.origin
                + point(cell.width * f32::from(col), cell.height * f32::from(row)),
            cell,
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use gis_config::Config;
    use gis_core::tree::TabId;
    use gis_proto::{
        Client, ClientMessage, DaemonMessage, Frame, PROTOCOL_VERSION, read_incoming, write_message,
    };
    use gpui_kit::test::{TestInput, TestWindowExt};
    use gpui_kit::{
        AnyWindowHandle, AppContext, Bounds, ElementInputHandler, EntityInputHandler, Pixels, Size,
        TestAppContext, WindowHandle, font, point, px, size,
    };
    use serde_json::json;

    use super::{Feed, TerminalView, WRITE_TIMEOUT};
    use crate::fake_daemon::{DEADLINE, FakeDaemon, Received, empty_tree};
    use crate::reader::{WAITING_LIMIT, read_daemon};
    use crate::root_view::RootView;
    use crate::terminal_element::cell_size;

    /// A window `cols` by `rows` cells of the default font, with half a cell
    /// to spare each way.
    pub(crate) fn window_size(cols: u16, rows: u16, cx: &TestAppContext) -> Size<Pixels> {
        let config = Config::default();
        let cell = cell_size(
            cx.text_system(),
            &font(config.font_family),
            px(config.font_size),
        );
        size(
            cell.width * (f32::from(cols) + 0.5),
            cell.height * (f32::from(rows) + 0.5),
        )
    }

    pub(crate) fn draw(window: impl Into<AnyWindowHandle>, cx: &mut TestAppContext) {
        cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
    }

    /// Runs the UI and draws until `done`, for a reader on a thread of its own.
    pub(crate) fn run_until(
        window: impl Into<AnyWindowHandle> + Copy,
        cx: &mut TestAppContext,
        what: &str,
        mut done: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        let deadline = Instant::now() + DEADLINE;
        loop {
            cx.run_until_parked();
            draw(window, cx);
            if done(cx) {
                return;
            }
            assert!(Instant::now() < deadline, "no {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn sizes(received: &[Received]) -> Vec<ClientMessage> {
        received
            .iter()
            .filter_map(|received| match received {
                Received::Message(
                    message @ (ClientMessage::Attach { .. } | ClientMessage::Resize { .. }),
                ) => Some(message.clone()),
                _ => None,
            })
            .collect()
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

    /// Everything `daemon` received once a `subscribe` written after it on
    /// the same connection arrived.
    fn received_by_now(daemon: &FakeDaemon, client: &Client) -> Vec<Received> {
        client.send(&ClientMessage::Subscribe).unwrap();
        daemon.wait_for("subscribe", |received| {
            received.contains(&Received::Message(ClientMessage::Subscribe))
        })
    }

    /// A bare `TerminalView` on tab 3 of `daemon`, 80 by 24 cells, drawn
    /// once with nothing focused, and the connection it writes to.
    fn bare_view(
        daemon: &FakeDaemon,
        cx: &mut TestAppContext,
    ) -> (WindowHandle<TerminalView>, Rc<Client>) {
        let client = Rc::new(daemon.connect());
        let view_client = Rc::clone(&client);
        let window = cx.open_window(window_size(80, 24, cx), |_, _| {
            TerminalView::new(TabId(3), view_client, Config::default()).unwrap()
        });
        draw(window, cx);
        (window, client)
    }

    fn feed_screen(window: WindowHandle<TerminalView>, bytes: &[u8], cx: &mut TestAppContext) {
        window
            .update(cx, |view, _, cx| view.feed(Feed::Screen(bytes), cx))
            .unwrap();
        draw(window, cx);
    }

    /// Runs `input` on a GPUI Kit `TestInput` for the view, as the input
    /// method does, and returns the underlines of the frame it drew next.
    fn with_input_method(
        window: WindowHandle<TerminalView>,
        cx: &mut TestAppContext,
        input: impl FnOnce(&mut TestInput, &mut gpui_kit::App),
    ) -> Vec<gpui_kit::Underline> {
        cx.update_window(window.into(), |root, window, cx| {
            let view = root.downcast::<TerminalView>().unwrap();
            let bounds = Bounds::new(point(px(0.), px(0.)), window.viewport_size());
            input(
                &mut TestInput::new(ElementInputHandler::new(bounds, view), window),
                cx,
            );
            window.painted_underlines()
        })
        .unwrap()
    }

    fn cell(cx: &TestAppContext) -> Size<Pixels> {
        let config = Config::default();
        cell_size(
            cx.text_system(),
            &font(config.font_family),
            px(config.font_size),
        )
    }

    fn attaches(received: &[Received]) -> usize {
        received
            .iter()
            .filter(|received| matches!(received, Received::Message(ClientMessage::Attach { .. })))
            .count()
    }

    #[gpui_kit::test]
    fn a_screen_of_200_lines_shows_the_last_and_keeps_no_scrollback(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-screen", empty_tree(), json!({}));
        let client = Rc::new(daemon.connect());
        let window = cx.open_window(window_size(80, 24, cx), |_, _| {
            TerminalView::new(TabId(3), client, Config::default()).unwrap()
        });
        draw(window, cx);
        let lines: Vec<String> = (1..=200).map(|n| n.to_string()).collect();
        let screen = lines.join("\r\n");
        window
            .update(cx, |view, _, cx| {
                view.feed(Feed::Screen(screen.as_bytes()), cx)
            })
            .unwrap();
        draw(window, cx);
        window
            .read_with(cx, |view, _| {
                let grid = view.grid();
                assert_eq!((grid.cols(), grid.rows()), (80, 24));
                assert_eq!(grid.row_text(22).trim_end(), "199");
                assert_eq!(grid.row_text(23).trim_end(), "200");
                assert_eq!(view.history_len().unwrap(), 0);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn sizes_go_out_after_layout_and_once_each(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-sizes", empty_tree(), json!({}));
        let client = Rc::new(daemon.connect());
        let view_client = Rc::clone(&client);
        let window = cx.open_window(size(px(0.), px(0.)), |_, _| {
            TerminalView::new(TabId(3), view_client, Config::default()).unwrap()
        });
        draw(window, cx);
        for (cols, rows) in [(80, 24), (100, 30), (100, 30)] {
            cx.simulate_window_resize(window.into(), window_size(cols, rows, cx));
            draw(window, cx);
        }
        client.send(&ClientMessage::Subscribe).unwrap();
        let received = daemon.wait_for("subscribe after the sizes", |received| {
            received.contains(&Received::Message(ClientMessage::Subscribe))
        });
        assert_eq!(
            sizes(&received),
            [
                ClientMessage::Attach {
                    tab: 3,
                    cols: 80,
                    rows: 24
                },
                ClientMessage::Resize {
                    tab: 3,
                    cols: 100,
                    rows: 30
                },
            ]
        );
        window
            .read_with(cx, |view, _| {
                assert_eq!((view.grid().cols(), view.grid().rows()), (100, 30));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn a_ui_that_falls_behind_drops_output_past_4mb_and_attaches_again(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let daemon = FakeDaemon::start("view-lag", empty_tree(), json!({}));
        let client = daemon.connect();
        let writer = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let watch = inbox.watch();
        let window = cx.open_window(window_size(80, 24, cx), |_, cx| {
            RootView::new(Config::default(), writer, TabId(3), inbox, cx)
        });
        let row_0 = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |root, cx| {
                    let terminal = root.terminal().unwrap().read(cx);
                    terminal.grid().row_text(0).trim_end().to_owned()
                })
                .unwrap()
        };

        draw(window, cx);
        daemon.wait_for("attach", |received| attaches(received) == 1);
        daemon.send_screen(3, b"start");
        run_until(window, cx, "start on row 0", |cx| row_0(cx) == "start");

        let line = format!("{}\r\n", "x".repeat(78));
        let output = Frame {
            tab: 3,
            bytes: line.repeat(65_536 / line.len()).into_bytes(),
        };
        let mut written = 0;
        while written < 100 * 1024 * 1024 {
            daemon.send_frame(&output);
            written += output.bytes.len();
        }
        assert!(
            watch.most_waiting() <= WAITING_LIMIT,
            "{} bytes waited for the UI",
            watch.most_waiting()
        );
        assert_eq!(attaches(&daemon.received()), 1);

        run_until(window, cx, "a second attach", |_| {
            attaches(&daemon.received()) == 2
        });
        daemon.send_screen(3, b"fresh");
        run_until(window, cx, "fresh on row 0", |cx| row_0(cx) == "fresh");
    }

    #[gpui_kit::test]
    fn criterion_4_typed_keys_and_input_reach_gisd_once_each(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-keys", empty_tree(), json!({}));
        let (window, client) = bare_view(&daemon, cx);
        cx.simulate_keystrokes(window.into(), "e c h o space h i enter ctrl-c");
        cx.simulate_input(window.into(), "é");
        let inputs = inputs(&received_by_now(&daemon, &client));
        assert_eq!(inputs.concat(), "echo hi\r\x03é".as_bytes());
        assert_eq!(inputs.len(), 10, "one frame a key: {inputs:?}");
    }

    #[gpui_kit::test]
    fn keys_typed_before_attach_go_out_in_a_fresh_terminals_modes(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-early-keys", empty_tree(), json!({}));
        let client = Rc::new(daemon.connect());
        let view_client = Rc::clone(&client);
        let window = cx.open_window(size(px(0.), px(0.)), |_, _| {
            TerminalView::new(TabId(3), view_client, Config::default()).unwrap()
        });
        draw(window, cx);
        cx.simulate_keystrokes(window.into(), "a up");
        let received = received_by_now(&daemon, &client);
        assert_eq!(attaches(&received), 0);
        let expected: [&[u8]; 2] = [b"a", b"\x1b[A"];
        assert_eq!(inputs(&received), expected);
    }

    #[gpui_kit::test]
    fn keys_the_view_leaves_to_the_app_and_keys_it_encodes(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-other-keys", empty_tree(), json!({}));
        let (window, client) = bare_view(&daemon, cx);
        cx.simulate_keystrokes(
            window.into(),
            "cmd-c cmd-v fn-a alt-e shift alt control f5 shift-up alt-left ctrl-alt-x shift-a",
        );
        let inputs = inputs(&received_by_now(&daemon, &client));
        let expected: [&[u8]; 5] = [b"\x1b[15~", b"\x1b[1;2A", b"\x1b[1;3D", b"\x1b\x18", b"A"];
        assert_eq!(inputs, expected);
    }

    #[gpui_kit::test]
    fn ctrl_keys_gpui_gives_no_text_reach_gisd_once_each(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-ctrl-keys", empty_tree(), json!({}));
        let (window, client) = bare_view(&daemon, cx);
        cx.simulate_keystrokes(window.into(), "ctrl-[ ctrl-shift-a ctrl-_");
        let inputs = inputs(&received_by_now(&daemon, &client));
        let expected: [&[u8]; 3] = [b"\x1b[91;5u", b"\x1b[97;6u", b"\x1f"];
        assert_eq!(inputs, expected);
    }

    #[gpui_kit::test]
    fn criterion_5_escape_is_encoded_in_the_modes_gisd_sent(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let daemon = FakeDaemon::start("view-kitty", empty_tree(), json!({}));
        let client = daemon.connect();
        let writer = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let window = cx.open_window(window_size(80, 24, cx), |_, cx| {
            RootView::new(Config::default(), writer, TabId(3), inbox, cx)
        });
        draw(window, cx);
        daemon.wait_for("attach", |received| attaches(received) == 1);
        daemon.send_screen(3, b"$ ");
        daemon.send_frame(&Frame {
            tab: 3,
            bytes: b"\x1b[>1uready".to_vec(),
        });
        run_until(window, cx, "ready on row 0", |cx| {
            window
                .read_with(cx, |root, cx| {
                    let terminal = root.terminal().unwrap().read(cx);
                    terminal.grid().row_text(0).trim_end() == "$ ready"
                })
                .unwrap()
        });
        cx.simulate_keystrokes(window.into(), "escape");
        let received = daemon.wait_for("an input frame", |received| !inputs(received).is_empty());
        let expected: [&[u8]; 1] = [b"\x1b[27u"];
        assert_eq!(inputs(&received), expected);
    }

    #[gpui_kit::test]
    fn criterion_6_marked_text_is_drawn_at_the_cursor_and_sent_once_committed(
        cx: &mut TestAppContext,
    ) {
        let daemon = FakeDaemon::start("view-compose", empty_tree(), json!({}));
        let (window, client) = bare_view(&daemon, cx);
        feed_screen(window, b"ab", cx);
        let cell = cell(cx);
        let scale = cx
            .update_window(window.into(), |_, window, _| window.scale_factor())
            .unwrap();

        let composing = with_input_method(window, cx, |input, cx| {
            input.compose_text(None, "に", None, cx)
        });
        assert_eq!(composing.len(), 1, "{composing:?}");
        let under = composing[0].bounds;
        let column_2 = (cell.width * 2.).scale(scale).0;
        assert!(
            (under.origin.x.0 - column_2).abs() <= 1.,
            "the underline starts at {under:?}, column 2 at {column_2}"
        );
        assert!(
            under.origin.y.0 > 0. && under.origin.y.0 <= cell.height.scale(scale).0,
            "the underline is not under row 0: {under:?}"
        );

        let committed = with_input_method(window, cx, |input, cx| input.commit_text("日本", cx));
        assert!(committed.is_empty(), "{committed:?}");
        let expected: [&[u8]; 1] = ["日本".as_bytes()];
        assert_eq!(inputs(&received_by_now(&daemon, &client)), expected);
    }

    #[gpui_kit::test]
    fn marked_text_cancelled_replaced_committed_empty_or_unmarked(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-compose-edges", empty_tree(), json!({}));
        let (window, client) = bare_view(&daemon, cx);
        let cancelled = with_input_method(window, cx, |input, cx| {
            input.compose_text(None, "に", None, cx);
            input.compose_text(None, "", None, cx);
            assert_eq!(input.marked_text_range(cx), None);
        });
        assert!(cancelled.is_empty(), "{cancelled:?}");
        with_input_method(window, cx, |input, cx| {
            input.compose_text(None, "に", None, cx);
            input.commit_text("", cx);
            input.compose_text(None, "n", None, cx);
            input.compose_text(None, "にほ", None, cx);
            assert_eq!(input.marked_text_range(cx), Some(0..2));
            input.unmark_text(cx);
            assert_eq!(input.marked_text_range(cx), None);
        });
        let expected: [&[u8]; 1] = ["にほ".as_bytes()];
        assert_eq!(inputs(&received_by_now(&daemon, &client)), expected);
    }

    #[gpui_kit::test]
    fn criterion_7_bounds_for_marked_text_are_the_cursor_cell(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-bounds", empty_tree(), json!({}));
        let (window, _client) = bare_view(&daemon, cx);
        let cell = cell(cx);
        let element = Bounds::new(point(px(10.), px(20.)), size(px(800.), px(600.)));
        let bounds_at = |cx: &mut TestAppContext| {
            window
                .update(cx, |view, window, cx| {
                    view.replace_and_mark_text_in_range(None, "に", None, window, cx);
                    view.bounds_for_range(0..1, element, window, cx).unwrap()
                })
                .unwrap()
        };

        feed_screen(window, b"ab\r\ncd", cx);
        assert_eq!(
            bounds_at(cx),
            Bounds::new(
                element.origin + point(cell.width * 2., cell.height * 1.),
                cell
            )
        );

        cx.simulate_window_resize(window.into(), window_size(100, 30, cx));
        draw(window, cx);
        feed_screen(window, b"\x1b[28;90H", cx);
        assert_eq!(
            bounds_at(cx),
            Bounds::new(
                element.origin + point(cell.width * 89., cell.height * 27.),
                cell
            )
        );
    }

    #[gpui_kit::test]
    fn keys_after_gisd_closed_the_connection_are_dropped_at_once(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-closed", empty_tree(), json!({}));
        let (window, _client) = bare_view(&daemon, cx);
        daemon.close();
        let started = Instant::now();
        cx.simulate_keystrokes(window.into(), &["a"; 1000].join(" "));
        with_input_method(window, cx, |input, cx| input.commit_text("日本", cx));
        assert!(started.elapsed() < WRITE_TIMEOUT, "{:?}", started.elapsed());
    }

    /// A `gisd` that answers `hello` and then reads nothing more until the
    /// test ends, on a socket of its own.
    fn deaf_daemon(name: &str) -> (Client, mpsc::Sender<()>, thread::JoinHandle<()>) {
        let dir = std::env::temp_dir().join(format!("gis-ui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("d.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (stop, stopped) = mpsc::channel::<()>();
        let daemon = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            read_incoming::<ClientMessage>(&mut BufReader::new(&stream)).unwrap();
            let hello = DaemonMessage::Hello {
                protocol: PROTOCOL_VERSION,
                version: "0.0.0-deaf".into(),
                pid: std::process::id(),
            };
            write_message(&mut &stream, &hello).unwrap();
            let _ = stopped.recv_timeout(DEADLINE);
        });
        let client = Client::connect(&socket, "test").unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        (client, stop, daemon)
    }

    #[gpui_kit::test]
    fn a_gisd_that_reads_nothing_blocks_the_ui_once_then_keys_are_dropped(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (client, stop, daemon) = deaf_daemon("view-deaf");
        let writer = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let watch = inbox.watch();
        let window = cx.open_window(window_size(80, 24, cx), |_, cx| {
            RootView::new(Config::default(), writer, TabId(3), inbox, cx)
        });
        draw(window, cx);
        assert!(!watch.ended());

        let keys = ["a"; 2000].join(" ");
        let started = Instant::now();
        cx.simulate_keystrokes(window.into(), &keys);
        let blocked = started.elapsed();
        assert!(
            blocked >= WRITE_TIMEOUT && blocked < WRITE_TIMEOUT * 2,
            "the UI waited {blocked:?}"
        );
        run_until(window, cx, "the reader's end", |_| watch.ended());

        let started = Instant::now();
        cx.simulate_keystrokes(window.into(), &keys);
        assert!(started.elapsed() < WRITE_TIMEOUT, "{:?}", started.elapsed());
        stop.send(()).unwrap();
        daemon.join().unwrap();
    }
}

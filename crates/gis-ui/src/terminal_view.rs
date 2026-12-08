use std::rc::Rc;

use gis_config::Config;
use gis_core::tree::TabId;
use gis_proto::{Client, ClientMessage};
use gis_term::Terminal;
use gpui_kit::{Context, Font, IntoElement, Pixels, Render, Window, font, px};

use crate::terminal_element::{PaintBuffers, TerminalElement};
use crate::terminal_grid::TerminalGrid;

/// The most cells the view asks `gisd` for, each way. *First value.*
pub const MAX_CELLS: u16 = 1000;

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
/// it knows its size and `resize` when the size changes, and writes nothing
/// else.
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
}

impl TerminalView {
    /// `client` is the connection the view writes to; it reads nothing from it.
    pub fn new(
        tab: TabId,
        client: Rc<Client>,
        config: Config,
    ) -> Result<TerminalView, gis_term::Error> {
        Ok(TerminalView {
            tab,
            client,
            font: font(config.font_family.clone()),
            mirror: Terminal::new(UNSIZED.0, UNSIZED.1, 0)?,
            grid: TerminalGrid::new()?,
            config,
            sent: None,
            paint: PaintBuffers::default(),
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

    fn send(&self, message: ClientMessage) {
        // A connection that is gone is reported by the reader, which sees it end.
        let _ = self.client.send(&message);
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        TerminalElement::new(cx.entity())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::rc::Rc;
    use std::thread;
    use std::time::{Duration, Instant};

    use gis_config::Config;
    use gis_core::tree::TabId;
    use gis_proto::{ClientMessage, Frame};
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AnyWindowHandle, AppContext, Pixels, Size, TestAppContext, font, px, size};
    use serde_json::json;

    use super::{Feed, TerminalView};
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
}

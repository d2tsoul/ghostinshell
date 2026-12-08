use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;

use gis_config::Config;
use gis_core::tree::TabId;
use gis_proto::Client;
use gpui_kit::{
    Context, Entity, IntoElement, Render, SharedString, StyledText, Task, TextLayout, Window, div,
    prelude::*,
};

use crate::reader::{DaemonInbox, FromDaemon};
use crate::terminal_view::{Feed, TerminalView};

/// The window's root: the tab it was started on, or why there is none.
pub struct RootView {
    config: Config,
    connection: Option<Connection>,
    /// Why there is no terminal, or why the connection ended.
    message: Option<SharedString>,
    drawn: TextLayout,
}

struct Connection {
    client: Rc<Client>,
    tab: TabId,
    terminal: Entity<TerminalView>,
    _reading: Task<()>,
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
                _reading: reading,
            }),
            message: None,
            drawn: TextLayout::default(),
        }
    }

    /// Shows `error`: why the app has no connection to `gisd`.
    pub fn failed(config: Config, error: String) -> RootView {
        RootView {
            config,
            connection: None,
            message: Some(error.into()),
            drawn: TextLayout::default(),
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Takes one thing the reader handed over.
    pub fn receive(&mut self, item: FromDaemon, cx: &mut Context<Self>) {
        let Some(connection) = &self.connection else {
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
            FromDaemon::Lagged { tab } if tab == shown => {
                connection
                    .terminal
                    .update(cx, |view, _| view.attach_again());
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

impl Drop for RootView {
    /// Ends the connection, which ends the reader blocked reading it.
    fn drop(&mut self) {
        if let Some(connection) = &self.connection {
            let _ = connection.client.shutdown();
        }
    }
}

impl Render for RootView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        match (&self.message, &self.connection) {
            (None, Some(connection)) => div().size_full().child(connection.terminal.clone()),
            (message, _) => {
                let text = StyledText::new(message.clone().unwrap_or_default());
                self.drawn = text.layout().clone();
                div().size_full().p_4().child(text)
            }
        }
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
    use gis_core::tree::TabId;
    use gis_proto::ClientMessage;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AppContext, TestAppContext, WindowHandle};
    use serde_json::json;

    use super::RootView;
    use crate::fake_daemon::{DEADLINE, FakeDaemon, Received, empty_tree};
    use crate::reader::{ReaderWatch, read_daemon};
    use crate::terminal_view::tests::{draw, run_until, window_size};

    /// A `RootView` with `config` on tab 3 of `daemon`, in a window sized for
    /// 80 by 24 cells of the default font, attached, its reader blocked
    /// reading.
    fn attached(
        daemon: &FakeDaemon,
        config: Config,
        cx: &mut TestAppContext,
    ) -> (WindowHandle<RootView>, ReaderWatch) {
        cx.executor().allow_parking();
        let client = daemon.connect();
        let writer = client.try_clone().unwrap();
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
        (window, watch)
    }

    #[gpui_kit::test]
    fn closing_the_window_ends_the_connection_and_the_reader(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("root-close", empty_tree(), json!({}));
        let (window, watch) = attached(&daemon, Config::default(), cx);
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
        let (window, _) = attached(&daemon, Config::default(), cx);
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
            let (window, _) = attached(&daemon, config, cx);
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

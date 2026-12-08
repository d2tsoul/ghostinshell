mod daemon;

use gis_ui::RootView;
use gpui_kit::{AppContext, WindowOptions};

fn main() {
    let config = gis_ui::startup_config();
    // After start-up nothing waits for an answer: the reader takes the
    // original `Client`, and the window writes through its clone. On an
    // error the window shows it and the `Client` is dropped, so a late
    // answer is never read as the next message.
    let connected = daemon::start_daemon(&gis_proto::socket_path()).and_then(|mut client| {
        let tab = gis_ui::terminal_tab(&mut client).map_err(|err| err.to_string())?;
        let writer = client
            .try_clone()
            .map_err(|err| format!("gisd connection failed: {err}"))?;
        let inbox = gis_ui::read_daemon(client)
            .map_err(|err| format!("cannot start reading gisd: {err}"))?;
        Ok((writer, tab, inbox))
    });
    if let Err(error) = &connected {
        eprintln!("ghostinshell: {error}");
    }

    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        let window = gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
            cx.new(|cx| match connected {
                Ok((writer, tab, inbox)) => RootView::new(config, writer, tab, inbox, cx),
                Err(error) => RootView::failed(config, error),
            })
        });
        cx.spawn(async move |cx| {
            if let Err(err) = window.await {
                eprintln!("ghostinshell: cannot open a window: {err}");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });
}

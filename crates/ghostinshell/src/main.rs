mod daemon;

use gis_ui::RootView;
use gpui_kit::{AppContext, WindowOptions};

fn main() {
    let daemon = daemon::start_daemon(&gis_proto::socket_path());
    let shown = match &daemon {
        Ok(client) => Ok(client.hello().version.clone()),
        Err(error) => {
            eprintln!("ghostinshell: {error}");
            Err(error.clone())
        }
    };
    let _client = daemon.ok();

    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        let window = gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
            cx.new(|_| RootView::new(shown))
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

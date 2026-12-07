use gpui_kit::{
    Context, IntoElement, Render, SharedString, StyledText, TextLayout, Window, div, prelude::*,
};

/// The window's root: the version of the `gisd` the app is connected to, or why it is not.
pub struct RootView {
    text: SharedString,
    drawn: TextLayout,
}

impl RootView {
    /// `daemon` is the connected `gisd`'s version, or the error that left the app without one.
    pub fn new(daemon: Result<String, String>) -> RootView {
        let text = match daemon {
            Ok(version) => format!("gisd {version}"),
            Err(error) => error,
        };
        RootView {
            text: text.into(),
            drawn: TextLayout::default(),
        }
    }
}

impl Render for RootView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let text = StyledText::new(self.text.clone());
        self.drawn = text.layout().clone();
        div().size_full().p_4().child(text)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AppContext, TestAppContext};

    use super::RootView;

    fn drawn_text(daemon: Result<String, String>, cx: &mut TestAppContext) -> String {
        let window = cx.add_window(|_, _| RootView::new(daemon));
        cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
        window.read_with(cx, |view, _| view.drawn.text()).unwrap()
    }

    #[gpui_kit::test]
    fn draws_the_daemon_version(cx: &mut TestAppContext) {
        let text = drawn_text(Ok("0.1.0".into()), cx);
        assert!(text.contains("gisd 0.1.0"), "drew {text:?}");
    }

    #[gpui_kit::test]
    fn draws_the_error(cx: &mut TestAppContext) {
        let text = drawn_text(Err("no gisd at /nowhere/gisd".into()), cx);
        assert!(text.contains("/nowhere/gisd"), "drew {text:?}");
    }
}

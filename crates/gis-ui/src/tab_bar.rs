use gis_config::Theme;
use gis_core::tree::{Pane, TabId};
use gpui_kit::{
    Context, Div, EventEmitter, MouseButton, MouseDownEvent, SharedString, div, prelude::*, px,
};

use crate::action::RunAction;
use crate::chrome::ChromeColors;
use crate::terminal_element::hsla;

/// The height of a pane's tab bar.
pub(crate) const TAB_BAR_HEIGHT: f32 = 24.;

/// A pane's tabs, one entry each in the tree's order, on the strip of
/// `ChromeColors`, the active one in its `active_tab`. Made once per tree: drawing it clones each title, a
/// reference count.
pub struct TabBar {
    entries: Vec<(TabId, SharedString)>,
    active: TabId,
}

impl TabBar {
    pub fn new(pane: &Pane) -> TabBar {
        TabBar {
            entries: pane
                .tabs
                .iter()
                .map(|tab| (tab.id, SharedString::from(tab.title.clone())))
                .collect(),
            active: pane.active_tab,
        }
    }

    #[cfg(test)]
    pub(crate) fn titles(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|(_, title)| title.as_ref())
            .collect()
    }

    /// The strip, drawn by view `V`: a mouse down on an entry emits
    /// `tab.select` for its tab.
    pub fn render<V: EventEmitter<RunAction>>(&self, theme: &Theme, cx: &mut Context<V>) -> Div {
        let colours = *cx.global::<ChromeColors>();
        div()
            .flex()
            .flex_none()
            .h(px(TAB_BAR_HEIGHT))
            .overflow_hidden()
            .bg(colours.strip)
            .text_color(hsla(theme.tab_text))
            .children(self.entries.iter().map(|(id, title)| {
                let id = *id;
                div()
                    .debug_selector(|| format!("tab-{}", id.0))
                    .flex()
                    .items_center()
                    .px_2()
                    .when(id == self.active, |entry| entry.bg(colours.active_tab))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                            cx.emit(RunAction::with_id("tab.select", "tab", id.0));
                        }),
                    )
                    .child(title.clone())
            }))
    }
}

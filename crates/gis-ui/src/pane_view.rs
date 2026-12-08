use gis_config::Theme;
use gis_core::tree::{Pane, PaneId};
use gpui_kit::{Context, Div, Entity, EventEmitter, MouseDownEvent, div, prelude::*};

use crate::action::RunAction;
use crate::chrome::ChromeColors;
use crate::tab_bar::TabBar;
use crate::terminal_element::hsla;
use crate::terminal_view::TerminalView;

/// One pane on screen: its tab bar over the view of its active tab, in a
/// border of `pane_border_focused` when the tree focuses it, else
/// `pane_border`. A pane with no tabs, or whose active tab has no view,
/// shows its bar over nothing. Below opacity 1 the area under the bar is
/// filled with `ChromeColors::floor`, opaque, whatever paints on it.
pub struct PaneView {
    id: PaneId,
    focused: bool,
    tab_bar: TabBar,
    terminal: Option<Entity<TerminalView>>,
}

impl PaneView {
    pub fn new(pane: &Pane, focused: bool, terminal: Option<Entity<TerminalView>>) -> PaneView {
        PaneView {
            id: pane.id,
            focused,
            tab_bar: TabBar::new(pane),
            terminal,
        }
    }

    pub fn id(&self) -> PaneId {
        self.id
    }

    #[cfg(test)]
    pub(crate) fn tab_bar(&self) -> &TabBar {
        &self.tab_bar
    }

    /// The pane, drawn by view `V`. A mouse down below the bar emits
    /// `pane.focus` for a pane the tree does not focus, and goes on to the
    /// terminal: it is not stopped. Focus moves when the tree comes back.
    pub fn render<V: EventEmitter<RunAction>>(&self, theme: &Theme, cx: &mut Context<V>) -> Div {
        let border = match self.focused {
            true => theme.pane_border_focused,
            false => theme.pane_border,
        };
        let id = self.id;
        let below = div()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .when_some(cx.global::<ChromeColors>().floor, Div::bg)
            .when(!self.focused, |below| {
                below.on_any_mouse_down(cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                    cx.emit(RunAction::with_id("pane.focus", "pane", id.0));
                }))
            })
            .children(self.terminal.clone());
        div()
            .debug_selector(|| format!("pane-{}", id.0))
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .border_1()
            .border_color(hsla(border))
            .child(self.tab_bar.render(theme, cx))
            .child(below)
    }
}

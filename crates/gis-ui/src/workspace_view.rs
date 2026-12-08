use gis_config::Theme;
use gis_core::tree::{Axis, Pane, PaneId, SplitTree, Workspace};
use gpui_kit::{
    AnyElement, Context, EventEmitter, IntoElement, Render, Window, div, prelude::*, relative,
};

use crate::action::RunAction;
use crate::pane_view::PaneView;

/// A workspace's panes laid out by its `SplitTree`: each split gives its
/// first child `ratio` of its width (`Axis::Right`) or height
/// (`Axis::Down`) and its second the rest; or, with a zoomed pane, that
/// pane alone. It paints nothing of its own: no fill, no gap.
pub struct WorkspaceView {
    theme: Theme,
    root: SplitTree,
    zoomed: Option<PaneId>,
    panes: Vec<PaneView>,
}

impl EventEmitter<RunAction> for WorkspaceView {}

impl WorkspaceView {
    pub fn new(theme: Theme) -> WorkspaceView {
        WorkspaceView {
            theme,
            root: SplitTree::Leaf(PaneId(0)),
            zoomed: None,
            panes: Vec::new(),
        }
    }

    /// Shows `workspace`'s layout with `panes`, the views of the panes
    /// `panes_on_screen` gives for it; with none, nothing.
    pub fn show(
        &mut self,
        workspace: Option<&Workspace>,
        panes: Vec<PaneView>,
        cx: &mut Context<Self>,
    ) {
        self.root = workspace.map_or(SplitTree::Leaf(PaneId(0)), |w| w.root.clone());
        self.zoomed = workspace.and_then(|w| w.zoomed_pane);
        self.panes = panes;
        cx.notify();
    }

    /// Shows `pane` alone, its layout one leaf.
    pub fn show_pane(&mut self, pane: PaneView, cx: &mut Context<Self>) {
        self.root = SplitTree::Leaf(pane.id());
        self.zoomed = None;
        self.panes = vec![pane];
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn panes(&self) -> &[PaneView] {
        &self.panes
    }

    fn layout(&self, node: &SplitTree, cx: &mut Context<Self>) -> AnyElement {
        match node {
            SplitTree::Leaf(id) => match self.panes.iter().find(|pane| pane.id() == *id) {
                Some(pane) => pane.render(&self.theme, cx).into_any_element(),
                None => div().size_full().into_any_element(),
            },
            SplitTree::Split {
                axis,
                ratio,
                children,
            } => {
                let [first, second] = children.as_ref();
                let first = div()
                    .flex_none()
                    .overflow_hidden()
                    .child(self.layout(first, cx));
                let second = div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(self.layout(second, cx));
                let split = div().flex().size_full();
                match axis {
                    Axis::Right => split
                        .flex_row()
                        .child(first.w(relative(*ratio)).h_full())
                        .child(second.h_full()),
                    Axis::Down => split
                        .flex_col()
                        .child(first.h(relative(*ratio)).w_full())
                        .child(second.w_full()),
                }
                .into_any_element()
            }
        }
    }
}

/// The panes of `workspace` on screen: the zoomed one alone, or every
/// leaf of its layout, in the layout's order.
pub fn panes_on_screen(workspace: &Workspace) -> Vec<&Pane> {
    let find = |id: PaneId| workspace.panes.iter().find(|pane| pane.id == id);
    if let Some(zoomed) = workspace.zoomed_pane.and_then(find) {
        return vec![zoomed];
    }
    workspace
        .root
        .panes()
        .into_iter()
        .filter_map(find)
        .collect()
}

impl Render for WorkspaceView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = match self
            .zoomed
            .and_then(|id| self.panes.iter().find(|p| p.id() == id))
        {
            Some(zoomed) => zoomed.render(&self.theme, cx).into_any_element(),
            None => self.layout(&self.root, cx),
        };
        div().size_full().child(shown)
    }
}

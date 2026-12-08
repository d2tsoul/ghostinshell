use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};

use gis_config::Theme;
use gis_core::tree::{Tree, WorkspaceId};
use gpui_kit::{
    Context, Div, EventEmitter, Hsla, IntoElement, MouseButton, MouseDownEvent, Render,
    ScrollStrategy, SharedString, StyledText, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};

use crate::action::RunAction;
use crate::chrome::ChromeColors;
use crate::root_view::selected;
use crate::terminal_element::hsla;

/// The sidebar's width. *First value.*
pub(crate) const SIDEBAR_WIDTH: f32 = 200.;
/// A row's height: three lines. *First value.*
const ROW_HEIGHT: f32 = 60.;
const LINE_HEIGHT: f32 = 18.;
const TEXT_SIZE: f32 = 13.;

/// One workspace as the sidebar shows it, its text ready to draw: made
/// once per tree, and a draw clones each string, a reference count.
#[derive(Debug, Clone, PartialEq)]
pub struct SidebarRow {
    pub workspace: WorkspaceId,
    pub title: SharedString,
    /// The directory, the home folder written `~`.
    pub directory: Option<SharedString>,
    pub branch: Option<SharedString>,
    /// Whether it is the workspace the window shows.
    pub selected: bool,
}

/// One row per workspace of `tree`, in its order, the one the window shows
/// marked selected; directories under `home` start with `~`.
pub fn sidebar_rows(tree: &Tree, home: Option<&Path>) -> Vec<SidebarRow> {
    let shown = selected(tree).map(|workspace| workspace.id);
    tree.window
        .workspaces
        .iter()
        .map(|workspace| SidebarRow {
            workspace: workspace.id,
            title: plain(&workspace.title),
            directory: workspace
                .directory
                .as_deref()
                .map(|directory| plain(&from_home(directory, home))),
            branch: workspace.branch.as_deref().map(plain),
            selected: Some(workspace.id) == shown,
        })
        .collect()
}

/// The home folder `HOME` names; none when it is unset or empty.
pub(crate) fn home_folder(home: Option<OsString>) -> Option<PathBuf> {
    home.filter(|home| !home.is_empty()).map(PathBuf::from)
}

/// `directory` with `home`, compared folder by folder, written `~`.
fn from_home(directory: &str, home: Option<&Path>) -> String {
    match home.and_then(|home| Path::new(directory).strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => directory.to_owned(),
    }
}

/// `text` with each control, line-breaking and bidi formatting character
/// drawn as U+FFFD, so that a title is one line of text in its order.
fn plain(text: &str) -> SharedString {
    let unsafe_char = |c: char| {
        c.is_control()
            || matches!(
                c,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
    };
    text.chars()
        .map(|c| if unsafe_char(c) { '\u{FFFD}' } else { c })
        .collect::<String>()
        .into()
}

/// The window's left column: a row per workspace in a list that lays out
/// only the rows on screen. A mouse down on a row emits `workspace.select`
/// for it and changes nothing here; the next tree does. Rows take no focus.
/// The column and the selected row take `ChromeColors`, the tint laid over
/// the column, under the rows.
pub struct Sidebar {
    theme: Theme,
    rows: Vec<SidebarRow>,
    /// The selected workspace, scrolled into view when it changes.
    selected: Option<WorkspaceId>,
    scroll: UniformListScrollHandle,
    /// The text each row on screen laid out at the last draw.
    #[cfg(test)]
    drawn: Vec<(WorkspaceId, Vec<gpui_kit::TextLayout>)>,
}

impl EventEmitter<RunAction> for Sidebar {}

impl Sidebar {
    pub fn new(theme: Theme) -> Sidebar {
        Sidebar {
            theme,
            rows: Vec::new(),
            selected: None,
            scroll: UniformListScrollHandle::new(),
            #[cfg(test)]
            drawn: Vec::new(),
        }
    }

    /// Shows `rows`. Rows equal to the shown ones change nothing; a newly
    /// selected workspace is scrolled into view.
    pub fn show(&mut self, rows: Vec<SidebarRow>, cx: &mut Context<Self>) {
        if rows == self.rows {
            return;
        }
        let at = rows.iter().position(|row| row.selected);
        let selected = at.map(|at| rows[at].workspace);
        if selected != self.selected {
            self.selected = selected;
            if let Some(at) = at {
                self.scroll.scroll_to_item(at, ScrollStrategy::Nearest);
            }
        }
        self.rows = rows;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn rows(&self) -> &[SidebarRow] {
        &self.rows
    }

    /// The lines each row on screen laid out at the last draw, by
    /// workspace id, top to bottom.
    #[cfg(test)]
    pub(crate) fn drawn(&self) -> Vec<(u64, Vec<String>)> {
        let mut drawn: Vec<(u64, Vec<String>)> = self
            .drawn
            .iter()
            .map(|(id, lines)| (id.0, lines.iter().map(|line| line.text()).collect()))
            .collect();
        let at = |id: u64| self.rows.iter().position(|row| row.workspace.0 == id);
        drawn.sort_by_key(|(id, _)| at(*id));
        drawn
    }

    fn row(&mut self, at: usize, selected_row: Hsla, cx: &mut Context<Self>) -> Div {
        let row = &self.rows[at];
        let id = row.workspace;
        #[cfg(test)]
        let mut layouts = Vec::new();
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut line = |text: &SharedString| {
            let text = StyledText::new(text.clone());
            #[cfg(test)]
            layouts.push(text.layout().clone());
            div()
                .w_full()
                .overflow_hidden()
                .whitespace_nowrap()
                .child(text)
        };
        let element = div()
            .debug_selector(|| format!("workspace-{}", id.0))
            .flex()
            .flex_col()
            .justify_center()
            .h(px(ROW_HEIGHT))
            .w_full()
            .px_2()
            .overflow_hidden()
            .when(row.selected, |row| row.bg(selected_row))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                    cx.emit(RunAction::with_id("workspace.select", "workspace", id.0));
                }),
            )
            .child(line(&row.title).text_ellipsis())
            .children(
                row.directory
                    .as_ref()
                    .map(|directory| line(directory).text_ellipsis_start()),
            )
            .children(
                row.branch
                    .as_ref()
                    .map(|branch| line(branch).text_ellipsis()),
            );
        #[cfg(test)]
        {
            self.drawn.retain(|(drawn, _)| *drawn != id);
            self.drawn.push((id, layouts));
        }
        element
    }
}

impl Render for Sidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.drawn.clear();
        let colours = *cx.global::<ChromeColors>();
        let rows = cx.processor(move |sidebar: &mut Sidebar, range: Range<usize>, _, cx| {
            range
                .map(|at| sidebar.row(at, colours.selected_row, cx))
                .collect::<Vec<_>>()
        });
        div()
            .debug_selector(|| "sidebar".to_owned())
            .flex_none()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .overflow_hidden()
            .bg(colours.sidebar)
            .text_color(hsla(self.theme.sidebar_text))
            .text_size(px(TEXT_SIZE))
            .line_height(px(LINE_HEIGHT))
            .child(
                div().size_full().when_some(colours.tint, Div::bg).child(
                    uniform_list("sidebar-rows", self.rows.len(), rows)
                        .track_scroll(&self.scroll)
                        .size_full(),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;

    use gis_core::tree::{Pane, PaneId, SplitTree, Tree, Workspace, WorkspaceId};

    use super::{SidebarRow, home_folder, sidebar_rows};

    fn workspace(id: u64, title: &str, directory: Option<&str>, branch: Option<&str>) -> Workspace {
        Workspace {
            id: WorkspaceId(id),
            title: title.into(),
            directory: directory.map(str::to_owned),
            branch: branch.map(str::to_owned),
            root: SplitTree::Leaf(PaneId(id * 10)),
            panes: vec![Pane {
                id: PaneId(id * 10),
                tabs: Vec::new(),
                active_tab: gis_core::tree::TabId(id * 10 + 1),
            }],
            focused_pane: PaneId(id * 10),
            zoomed_pane: None,
        }
    }

    fn tree(workspaces: Vec<Workspace>, selected: Option<u64>) -> Tree {
        let mut tree = Tree::new();
        tree.window.workspaces = workspaces;
        tree.window.selected_workspace = selected.map(WorkspaceId);
        tree
    }

    fn home() -> Option<&'static Path> {
        Some(Path::new("/Users/me"))
    }

    #[test]
    fn criterion_1_one_row_a_workspace_in_order_the_shown_one_selected() {
        let tree = tree(
            vec![
                workspace(1, "api", Some("/Users/me/code/api"), Some("main")),
                workspace(2, "Workspace 2", None, None),
            ],
            Some(2),
        );
        assert_eq!(
            sidebar_rows(&tree, home()),
            [
                SidebarRow {
                    workspace: WorkspaceId(1),
                    title: "api".into(),
                    directory: Some("~/code/api".into()),
                    branch: Some("main".into()),
                    selected: false,
                },
                SidebarRow {
                    workspace: WorkspaceId(2),
                    title: "Workspace 2".into(),
                    directory: None,
                    branch: None,
                    selected: true,
                },
            ]
        );
        assert_eq!(sidebar_rows(&Tree::new(), home()), []);
    }

    /// With none selected, or a selected id the tree does not hold, the
    /// window shows the first, and so the first row is marked.
    #[test]
    fn with_no_selected_workspace_the_first_row_is_marked() {
        for selected in [None, Some(9)] {
            let tree = tree(
                vec![workspace(1, "a", None, None), workspace(2, "b", None, None)],
                selected,
            );
            let marks: Vec<bool> = sidebar_rows(&tree, home())
                .iter()
                .map(|row| row.selected)
                .collect();
            assert_eq!(marks, [true, false], "selected {selected:?}");
        }
    }

    fn directories(directories: &[&str], home: Option<&Path>) -> Vec<String> {
        let workspaces = directories
            .iter()
            .enumerate()
            .map(|(at, directory)| workspace(at as u64 + 1, "w", Some(directory), None))
            .collect();
        sidebar_rows(&tree(workspaces, Some(1)), home)
            .into_iter()
            .map(|row| row.directory.unwrap().to_string())
            .collect()
    }

    #[test]
    fn criterion_2_home_is_written_as_a_tilde_and_only_home() {
        assert_eq!(
            directories(&["/Users/me", "/Users/meg/x", "/tmp"], home()),
            ["~", "/Users/meg/x", "/tmp"]
        );
    }

    #[test]
    fn a_missing_or_empty_home_leaves_directories_as_they_are() {
        assert_eq!(home_folder(None), None);
        assert_eq!(home_folder(Some(OsString::new())), None);
        assert_eq!(
            home_folder(Some("/Users/me/".into())).as_deref(),
            Some(Path::new("/Users/me"))
        );
        assert_eq!(
            directories(&["/Users/me", "/Users/me/x"], None),
            ["/Users/me", "/Users/me/x"]
        );
        let trailing = home_folder(Some("/Users/me/".into()));
        assert_eq!(
            directories(
                &["/Users/me", "/Users/me/x/", "/Users/meg"],
                trailing.as_deref()
            ),
            ["~", "~/x", "/Users/meg"]
        );
    }

    #[test]
    fn control_and_bidi_characters_are_drawn_as_replacement_characters() {
        let title = "a\nb\r\u{202E}c\u{1b}[31m\u{2066}d\u{2028}e";
        let marked = tree(
            vec![workspace(
                1,
                title,
                Some("/tmp/\u{7}x"),
                Some("feat\u{200F}"),
            )],
            Some(1),
        );
        let row = &sidebar_rows(&marked, None)[0];
        assert_eq!(
            row.title,
            "a\u{FFFD}b\u{FFFD}\u{FFFD}c\u{FFFD}[31m\u{FFFD}d\u{FFFD}e"
        );
        assert_eq!(row.directory.as_deref(), Some("/tmp/\u{FFFD}x"));
        assert_eq!(row.branch.as_deref(), Some("feat\u{FFFD}"));
        let plain = "Ünïcödé 日本 🙂 שלום";
        let unmarked = tree(vec![workspace(1, plain, None, None)], None);
        assert_eq!(sidebar_rows(&unmarked, None)[0].title, plain);
    }
}

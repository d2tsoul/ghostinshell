use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WindowId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkspaceId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PaneId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TabId(pub u64);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tree {
    pub window: Window,
    last_id: u64,
    workspaces_made: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub id: WindowId,
    pub workspaces: Vec<Workspace>,
    pub selected_workspace: Option<WorkspaceId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub title: String,
    pub directory: Option<String>,
    pub branch: Option<String>,
    pub root: SplitTree,
    pub panes: Vec<Pane>,
    pub focused_pane: PaneId,
    pub zoomed_pane: Option<PaneId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitTree {
    Leaf(PaneId),
    Split {
        axis: Axis,
        ratio: f32,
        children: Box<[SplitTree; 2]>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    Right,
    Down,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pane {
    pub id: PaneId,
    pub tabs: Vec<Tab>,
    pub active_tab: TabId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    pub id: TabId,
    pub title: String,
    pub kind: TabKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabKind {
    Terminal { pid: Option<u32> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeError {
    NoWorkspace,
    Workspace(WorkspaceId),
    Pane(PaneId),
    Tab(TabId),
}

impl std::fmt::Display for TreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TreeError::NoWorkspace => write!(f, "no workspace is selected"),
            TreeError::Workspace(id) => write!(f, "no workspace {}", id.0),
            TreeError::Pane(id) => write!(f, "no pane {}", id.0),
            TreeError::Tab(id) => write!(f, "no tab {}", id.0),
        }
    }
}

impl std::error::Error for TreeError {}

impl Default for Tree {
    fn default() -> Self {
        Self::new()
    }
}

impl Tree {
    pub fn new() -> Self {
        Tree {
            window: Window {
                id: WindowId(1),
                workspaces: Vec::new(),
                selected_workspace: None,
            },
            last_id: 1,
            workspaces_made: 0,
        }
    }

    pub fn workspace(&self, id: WorkspaceId) -> Option<&Workspace> {
        self.window.workspaces.iter().find(|w| w.id == id)
    }

    pub fn workspace_new(&mut self) -> (WorkspaceId, PaneId, TabId) {
        let id = WorkspaceId(self.next_id());
        let pane = self.new_pane();
        let made = (id, pane.id, pane.active_tab);
        self.workspaces_made += 1;
        self.window.workspaces.push(Workspace {
            id,
            title: format!("Workspace {}", self.workspaces_made),
            directory: None,
            branch: None,
            root: SplitTree::Leaf(pane.id),
            focused_pane: pane.id,
            zoomed_pane: None,
            panes: vec![pane],
        });
        self.window.selected_workspace = Some(id);
        made
    }

    pub fn workspace_close(
        &mut self,
        workspace: Option<WorkspaceId>,
    ) -> Result<Vec<TabId>, TreeError> {
        let index = match workspace {
            Some(id) => self.workspace_index(id)?,
            None => self.selected_index()?,
        };
        Ok(self.remove_workspace(index))
    }

    pub fn workspace_rename(&mut self, title: &str) -> Result<(), TreeError> {
        self.selected_mut()?.title = title.to_owned();
        Ok(())
    }

    pub fn workspace_select(&mut self, workspace: WorkspaceId) -> Result<(), TreeError> {
        self.workspace_index(workspace)?;
        self.window.selected_workspace = Some(workspace);
        Ok(())
    }

    pub fn workspace_next(&mut self) -> Result<(), TreeError> {
        self.step_workspace(Direction::Next)
    }

    pub fn workspace_previous(&mut self) -> Result<(), TreeError> {
        self.step_workspace(Direction::Previous)
    }

    pub fn pane_split_right(&mut self) -> Result<(PaneId, TabId), TreeError> {
        self.split(Axis::Right)
    }

    pub fn pane_split_down(&mut self) -> Result<(PaneId, TabId), TreeError> {
        self.split(Axis::Down)
    }

    pub fn pane_focus(&mut self, pane: PaneId) -> Result<(), TreeError> {
        let (w, _) = self.find_pane(pane)?;
        self.select_index(w).focus(pane);
        Ok(())
    }

    pub fn pane_focus_next(&mut self) -> Result<(), TreeError> {
        self.selected_mut()?.step_focus(Direction::Next);
        Ok(())
    }

    pub fn pane_focus_previous(&mut self) -> Result<(), TreeError> {
        self.selected_mut()?.step_focus(Direction::Previous);
        Ok(())
    }

    pub fn pane_zoom(&mut self) -> Result<(), TreeError> {
        let workspace = self.selected_mut()?;
        workspace.zoomed_pane = match workspace.zoomed_pane {
            Some(_) => None,
            None => Some(workspace.focused_pane),
        };
        Ok(())
    }

    pub fn pane_equalize(&mut self) -> Result<(), TreeError> {
        self.selected_mut()?.root.equalize();
        Ok(())
    }

    pub fn tab_new_terminal(&mut self) -> Result<TabId, TreeError> {
        let w = self.selected_index()?;
        let tab = self.new_tab();
        let id = tab.id;
        let pane = self.window.workspaces[w].focused_mut()?;
        pane.tabs.push(tab);
        pane.active_tab = id;
        Ok(id)
    }

    pub fn tab_close(&mut self, tab: Option<TabId>) -> Result<Vec<TabId>, TreeError> {
        let id = match tab {
            Some(id) => id,
            None => self.selected_mut()?.focused_mut()?.active_tab,
        };
        let (w, p, t) = self.find_tab(id)?;
        let workspace = &mut self.window.workspaces[w];
        let pane = &mut workspace.panes[p];
        pane.tabs.remove(t);
        if let Some(next) = pane.tabs.get(t).or(pane.tabs.last()).map(|t| t.id) {
            if pane.active_tab == id {
                pane.active_tab = next;
            }
            return Ok(vec![id]);
        }

        let closed = workspace.panes.remove(p).id;
        let order = workspace.root.panes();
        match order
            .iter()
            .position(|&pane| pane == closed)
            .and_then(|i| neighbour(&order, i))
        {
            Some(next) => {
                let root = std::mem::replace(&mut workspace.root, SplitTree::Leaf(next));
                workspace.root = root.without(closed).unwrap_or(SplitTree::Leaf(next));
                if workspace.focused_pane == closed {
                    workspace.focused_pane = next;
                }
                if workspace.zoomed_pane == Some(closed) {
                    workspace.zoomed_pane = None;
                }
            }
            None => {
                self.remove_workspace(w);
            }
        }
        Ok(vec![id])
    }

    pub fn tab_select(&mut self, tab: TabId) -> Result<(), TreeError> {
        let (w, p, _) = self.find_tab(tab)?;
        let workspace = self.select_index(w);
        let pane = &mut workspace.panes[p];
        pane.active_tab = tab;
        let pane = pane.id;
        workspace.focus(pane);
        Ok(())
    }

    pub fn tab_next(&mut self) -> Result<(), TreeError> {
        self.selected_mut()?
            .focused_mut()?
            .step_tab(Direction::Next);
        Ok(())
    }

    pub fn tab_previous(&mut self) -> Result<(), TreeError> {
        self.selected_mut()?
            .focused_mut()?
            .step_tab(Direction::Previous);
        Ok(())
    }

    pub fn set_pid(&mut self, tab: TabId, pid: u32) -> Result<(), TreeError> {
        let (w, p, t) = self.find_tab(tab)?;
        match &mut self.window.workspaces[w].panes[p].tabs[t].kind {
            TabKind::Terminal { pid: slot } => *slot = Some(pid),
        }
        Ok(())
    }

    /// Sets a tab's title; true when that changed it.
    pub fn set_tab_title(&mut self, tab: TabId, title: &str) -> Result<bool, TreeError> {
        let (w, p, t) = self.find_tab(tab)?;
        let slot = &mut self.window.workspaces[w].panes[p].tabs[t].title;
        let changed = slot != title;
        if changed {
            title.clone_into(slot);
        }
        Ok(changed)
    }

    /// Sets a workspace's directory and branch; true when that changed them.
    pub fn set_directory(
        &mut self,
        workspace: WorkspaceId,
        directory: Option<String>,
        branch: Option<String>,
    ) -> Result<bool, TreeError> {
        let w = self.workspace_index(workspace)?;
        let workspace = &mut self.window.workspaces[w];
        let changed = (&workspace.directory, &workspace.branch) != (&directory, &branch);
        workspace.directory = directory;
        workspace.branch = branch;
        Ok(changed)
    }

    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    fn new_tab(&mut self) -> Tab {
        Tab {
            id: TabId(self.next_id()),
            title: "Terminal".to_owned(),
            kind: TabKind::Terminal { pid: None },
        }
    }

    fn new_pane(&mut self) -> Pane {
        let id = PaneId(self.next_id());
        let tab = self.new_tab();
        Pane {
            id,
            active_tab: tab.id,
            tabs: vec![tab],
        }
    }

    fn split(&mut self, axis: Axis) -> Result<(PaneId, TabId), TreeError> {
        let w = self.selected_index()?;
        let pane = self.new_pane();
        let made = (pane.id, pane.active_tab);
        let workspace = &mut self.window.workspaces[w];
        workspace.root.split(workspace.focused_pane, axis, pane.id);
        workspace.panes.push(pane);
        workspace.focus(made.0);
        Ok(made)
    }

    fn step_workspace(&mut self, direction: Direction) -> Result<(), TreeError> {
        let w = self.selected_index()?;
        let next = direction.step(w, self.window.workspaces.len());
        self.select_index(next);
        Ok(())
    }

    fn remove_workspace(&mut self, index: usize) -> Vec<TabId> {
        let workspaces = &mut self.window.workspaces;
        let removed = workspaces.remove(index);
        if self.window.selected_workspace == Some(removed.id) {
            self.window.selected_workspace = workspaces
                .get(index)
                .or(index.checked_sub(1).and_then(|i| workspaces.get(i)))
                .map(|w| w.id);
        }
        removed
            .panes
            .iter()
            .flat_map(|p| &p.tabs)
            .map(|t| t.id)
            .collect()
    }

    fn workspace_index(&self, id: WorkspaceId) -> Result<usize, TreeError> {
        self.window
            .workspaces
            .iter()
            .position(|w| w.id == id)
            .ok_or(TreeError::Workspace(id))
    }

    fn selected_index(&self) -> Result<usize, TreeError> {
        self.window
            .selected_workspace
            .and_then(|id| self.workspace_index(id).ok())
            .ok_or(TreeError::NoWorkspace)
    }

    fn selected_mut(&mut self) -> Result<&mut Workspace, TreeError> {
        let w = self.selected_index()?;
        Ok(&mut self.window.workspaces[w])
    }

    fn select_index(&mut self, index: usize) -> &mut Workspace {
        let workspace = &mut self.window.workspaces[index];
        self.window.selected_workspace = Some(workspace.id);
        workspace
    }

    fn find_pane(&self, pane: PaneId) -> Result<(usize, usize), TreeError> {
        self.window
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(w, workspace)| {
                let p = workspace.panes.iter().position(|p| p.id == pane)?;
                Some((w, p))
            })
            .ok_or(TreeError::Pane(pane))
    }

    fn find_tab(&self, tab: TabId) -> Result<(usize, usize, usize), TreeError> {
        self.window
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(w, workspace)| {
                workspace.panes.iter().enumerate().find_map(|(p, pane)| {
                    let t = pane.tabs.iter().position(|t| t.id == tab)?;
                    Some((w, p, t))
                })
            })
            .ok_or(TreeError::Tab(tab))
    }
}

impl Workspace {
    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.iter().find(|p| p.id == id)
    }

    fn focused_mut(&mut self) -> Result<&mut Pane, TreeError> {
        let id = self.focused_pane;
        self.panes
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or(TreeError::Pane(id))
    }

    fn focus(&mut self, pane: PaneId) {
        if self.focused_pane != pane {
            self.focused_pane = pane;
            self.zoomed_pane = None;
        }
    }

    fn step_focus(&mut self, direction: Direction) {
        let order = self.root.panes();
        let i = order
            .iter()
            .position(|&p| p == self.focused_pane)
            .unwrap_or(0);
        self.focus(order[direction.step(i, order.len())]);
    }
}

impl Pane {
    fn step_tab(&mut self, direction: Direction) {
        let i = self
            .tabs
            .iter()
            .position(|t| t.id == self.active_tab)
            .unwrap_or(0);
        self.active_tab = self.tabs[direction.step(i, self.tabs.len())].id;
    }
}

impl SplitTree {
    pub fn panes(&self) -> Vec<PaneId> {
        match self {
            SplitTree::Leaf(pane) => vec![*pane],
            SplitTree::Split { children, .. } => children.iter().flat_map(|c| c.panes()).collect(),
        }
    }

    fn split(&mut self, target: PaneId, axis: Axis, new: PaneId) {
        match self {
            SplitTree::Leaf(pane) if *pane == target => {
                *self = SplitTree::Split {
                    axis,
                    ratio: 0.5,
                    children: Box::new([SplitTree::Leaf(target), SplitTree::Leaf(new)]),
                };
            }
            SplitTree::Leaf(_) => {}
            SplitTree::Split { children, .. } => {
                for child in children.iter_mut() {
                    child.split(target, axis, new);
                }
            }
        }
    }

    fn without(self, pane: PaneId) -> Option<SplitTree> {
        match self {
            SplitTree::Leaf(id) => (id != pane).then_some(self),
            SplitTree::Split {
                axis,
                ratio,
                children,
            } => {
                let [a, b] = *children;
                match (a.without(pane), b.without(pane)) {
                    (Some(a), Some(b)) => Some(SplitTree::Split {
                        axis,
                        ratio,
                        children: Box::new([a, b]),
                    }),
                    (rest, None) | (None, rest) => rest,
                }
            }
        }
    }

    fn equalize(&mut self) {
        if let SplitTree::Split {
            ratio, children, ..
        } = self
        {
            *ratio = 0.5;
            children.iter_mut().for_each(SplitTree::equalize);
        }
    }
}

#[derive(Clone, Copy)]
enum Direction {
    Next,
    Previous,
}

impl Direction {
    fn step(self, index: usize, len: usize) -> usize {
        match self {
            Direction::Next => (index + 1) % len,
            Direction::Previous => (index + len - 1) % len,
        }
    }
}

fn neighbour(order: &[PaneId], index: usize) -> Option<PaneId> {
    order
        .get(index + 1)
        .or(index.checked_sub(1).and_then(|i| order.get(i)))
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(axis: Axis, ratio: f32, a: SplitTree, b: SplitTree) -> SplitTree {
        SplitTree::Split {
            axis,
            ratio,
            children: Box::new([a, b]),
        }
    }

    fn selected(tree: &Tree) -> &Workspace {
        tree.workspace(tree.window.selected_workspace.unwrap())
            .unwrap()
    }

    fn tab(tree: &Tree, id: TabId) -> &Tab {
        tree.window
            .workspaces
            .iter()
            .flat_map(|w| &w.panes)
            .flat_map(|p| &p.tabs)
            .find(|t| t.id == id)
            .unwrap()
    }

    struct Three {
        tree: Tree,
        workspace: WorkspaceId,
        a: PaneId,
        b: PaneId,
        c: PaneId,
        tabs: [TabId; 3],
    }

    fn three_panes() -> Three {
        let mut tree = Tree::new();
        let (workspace, a, ta) = tree.workspace_new();
        let (b, tb) = tree.pane_split_right().unwrap();
        let (c, tc) = tree.pane_split_down().unwrap();
        Three {
            tree,
            workspace,
            a,
            b,
            c,
            tabs: [ta, tb, tc],
        }
    }

    #[test]
    fn criterion_1_new_workspaces_and_rename() {
        let mut tree = Tree::new();
        let made = [tree.workspace_new(), tree.workspace_new()];

        let titles: Vec<_> = tree
            .window
            .workspaces
            .iter()
            .map(|w| w.title.as_str())
            .collect();
        assert_eq!(titles, ["Workspace 1", "Workspace 2"]);
        assert_eq!(tree.window.selected_workspace, Some(made[1].0));

        for (w, p, t) in made {
            let workspace = tree.workspace(w).unwrap();
            assert_eq!(workspace.root, SplitTree::Leaf(p));
            assert_eq!(workspace.focused_pane, p);
            assert_eq!(workspace.directory, None);
            assert_eq!(workspace.branch, None);
            let pane = workspace.pane(p).unwrap();
            assert_eq!(pane.active_tab, t);
            assert_eq!(pane.tabs.len(), 1);
            assert_eq!(pane.tabs[0].id, t);
            assert_eq!(pane.tabs[0].kind, TabKind::Terminal { pid: None });
        }

        tree.set_pid(made[0].2, 4242).unwrap();
        assert_eq!(
            tab(&tree, made[0].2).kind,
            TabKind::Terminal { pid: Some(4242) }
        );
        assert_eq!(tab(&tree, made[1].2).kind, TabKind::Terminal { pid: None });

        tree.workspace_rename("Build").unwrap();
        assert_eq!(tree.workspace(made[1].0).unwrap().title, "Build");
        assert_eq!(tree.workspace(made[0].0).unwrap().title, "Workspace 1");
    }

    #[test]
    fn criterion_2_splits() {
        let Three {
            tree,
            workspace,
            a,
            b,
            c,
            tabs: [ta, tb, tc],
        } = three_panes();
        let workspace = tree.workspace(workspace).unwrap();

        assert_eq!(
            workspace.root,
            split(
                Axis::Right,
                0.5,
                SplitTree::Leaf(a),
                split(Axis::Down, 0.5, SplitTree::Leaf(b), SplitTree::Leaf(c)),
            )
        );
        assert_eq!(workspace.pane(b).unwrap().tabs[0].id, tb);
        assert_eq!(workspace.pane(c).unwrap().tabs[0].id, tc);
        for (pane, tab) in [(b, tb), (c, tc)] {
            let pane = workspace.pane(pane).unwrap();
            assert_eq!(pane.tabs.len(), 1);
            assert_eq!(pane.active_tab, tab);
        }
        assert_eq!(workspace.focused_pane, c);

        let mut ids = vec![
            tree.window.id.0,
            workspace.id.0,
            a.0,
            b.0,
            c.0,
            ta.0,
            tb.0,
            tc.0,
        ];
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 8);
    }

    #[test]
    fn criterion_3_closing_tabs() {
        let mut tree = Tree::new();
        let (w, a, t1) = tree.workspace_new();
        let t2 = tree.tab_new_terminal().unwrap();
        let (b, tb) = tree.pane_split_right().unwrap();
        tree.pane_focus(a).unwrap();
        assert_eq!(tree.workspace(w).unwrap().pane(a).unwrap().active_tab, t2);

        assert_eq!(tree.tab_close(Some(t2)).unwrap(), [t2]);
        let workspace = tree.workspace(w).unwrap();
        assert_eq!(workspace.pane(a).unwrap().active_tab, t1);
        assert_eq!(workspace.pane(a).unwrap().tabs.len(), 1);

        assert_eq!(tree.tab_close(Some(t1)).unwrap(), [t1]);
        let workspace = tree.workspace(w).unwrap();
        assert_eq!(workspace.pane(a), None);
        assert_eq!(workspace.root, SplitTree::Leaf(b));
        assert_eq!(workspace.focused_pane, b);

        assert_eq!(tree.tab_close(None).unwrap(), [tb]);
        assert!(tree.window.workspaces.is_empty());
        assert_eq!(tree.window.selected_workspace, None);
    }

    #[test]
    fn criterion_3_closing_the_middle_tab_activates_its_right_neighbour() {
        let mut tree = Tree::new();
        let (w, a, _) = tree.workspace_new();
        let t2 = tree.tab_new_terminal().unwrap();
        let t3 = tree.tab_new_terminal().unwrap();
        tree.tab_select(t2).unwrap();
        tree.tab_close(None).unwrap();
        assert_eq!(tree.workspace(w).unwrap().pane(a).unwrap().active_tab, t3);
    }

    #[test]
    fn criterion_4_closing_workspaces() {
        let mut tree = Tree::new();
        let (w1, _, t1) = tree.workspace_new();
        let (w2, _, t2) = tree.workspace_new();
        let (w3, _, t3) = tree.workspace_new();
        tree.workspace_select(w2).unwrap();
        let (_, t2b) = tree.pane_split_right().unwrap();
        let t2c = tree.tab_new_terminal().unwrap();

        let mut closed = tree.workspace_close(None).unwrap();
        closed.sort();
        assert_eq!(closed, [t2, t2b, t2c]);
        assert_eq!(tree.window.selected_workspace, Some(w3));

        assert_eq!(tree.workspace_close(Some(w3)).unwrap(), [t3]);
        assert_eq!(tree.window.selected_workspace, Some(w1));
        assert_eq!(tree.workspace_close(Some(w1)).unwrap(), [t1]);
        assert_eq!(tree.window.selected_workspace, None);
        assert!(tree.window.workspaces.is_empty());

        let (w4, p4, t4) = tree.workspace_new();
        let used = [w1.0, w2.0, w3.0, t1.0, t2.0, t2b.0, t2c.0, t3.0];
        for id in [w4.0, p4.0, t4.0] {
            assert!(!used.contains(&id), "id {id} was used before");
        }
        assert_eq!(tree.window.selected_workspace, Some(w4));
        assert_eq!(selected(&tree).title, "Workspace 4");
    }

    #[test]
    fn criterion_5_next_and_previous_wrap() {
        let Three {
            mut tree,
            workspace: w1,
            a,
            b,
            c,
            tabs: [ta, ..],
        } = three_panes();
        let (w2, _, tw2) = tree.workspace_new();

        tree.pane_focus(a).unwrap();
        assert_eq!(tree.window.selected_workspace, Some(w1));
        assert_eq!(selected(&tree).focused_pane, a);
        for expected in [b, c, a] {
            tree.pane_focus_next().unwrap();
            assert_eq!(selected(&tree).focused_pane, expected);
        }
        for expected in [c, b, a] {
            tree.pane_focus_previous().unwrap();
            assert_eq!(selected(&tree).focused_pane, expected);
        }

        let t2 = tree.tab_new_terminal().unwrap();
        let t3 = tree.tab_new_terminal().unwrap();
        let active = |tree: &Tree| selected(tree).pane(a).unwrap().active_tab;
        assert_eq!(active(&tree), t3);
        tree.tab_next().unwrap();
        assert_eq!(active(&tree), ta);
        tree.tab_previous().unwrap();
        assert_eq!(active(&tree), t3);
        tree.tab_previous().unwrap();
        assert_eq!(active(&tree), t2);

        tree.workspace_next().unwrap();
        assert_eq!(tree.window.selected_workspace, Some(w2));
        tree.workspace_next().unwrap();
        assert_eq!(tree.window.selected_workspace, Some(w1));
        tree.workspace_previous().unwrap();
        assert_eq!(tree.window.selected_workspace, Some(w2));
        tree.workspace_previous().unwrap();
        assert_eq!(tree.window.selected_workspace, Some(w1));

        tree.tab_select(tw2).unwrap();
        assert_eq!(tree.window.selected_workspace, Some(w2));
        tree.tab_select(ta).unwrap();
        assert_eq!(tree.window.selected_workspace, Some(w1));
        assert_eq!(active(&tree), ta);
    }

    #[test]
    fn criterion_6_zoom_and_equalize() {
        let Three {
            mut tree,
            a,
            b,
            c,
            tabs: [_, tb, _],
            ..
        } = three_panes();
        tree.pane_focus(b).unwrap();
        tree.window.workspaces[0].root = split(
            Axis::Right,
            0.3,
            SplitTree::Leaf(a),
            split(Axis::Down, 0.3, SplitTree::Leaf(b), SplitTree::Leaf(c)),
        );
        let zoomed = |tree: &Tree| selected(tree).zoomed_pane;

        tree.pane_zoom().unwrap();
        assert_eq!(zoomed(&tree), Some(b));
        let tb2 = tree.tab_new_terminal().unwrap();
        tree.tab_next().unwrap();
        tree.tab_select(tb2).unwrap();
        tree.tab_close(Some(tb2)).unwrap();
        tree.pane_equalize().unwrap();
        assert_eq!(zoomed(&tree), Some(b));
        assert_eq!(
            selected(&tree).root,
            split(
                Axis::Right,
                0.5,
                SplitTree::Leaf(a),
                split(Axis::Down, 0.5, SplitTree::Leaf(b), SplitTree::Leaf(c)),
            )
        );

        tree.pane_zoom().unwrap();
        assert_eq!(zoomed(&tree), None);

        for change in ["focus", "focus_next", "focus_previous", "split_down"] {
            tree.pane_focus(b).unwrap();
            tree.pane_zoom().unwrap();
            assert_eq!(zoomed(&tree), Some(b));
            match change {
                "focus" => tree.pane_focus(c).unwrap(),
                "focus_next" => tree.pane_focus_next().unwrap(),
                "focus_previous" => tree.pane_focus_previous().unwrap(),
                _ => {
                    tree.pane_split_down().unwrap();
                }
            }
            assert_eq!(zoomed(&tree), None, "pane_{change} keeps the zoom");
        }

        tree.pane_focus(b).unwrap();
        tree.pane_zoom().unwrap();
        tree.pane_focus(b).unwrap();
        assert_eq!(zoomed(&tree), Some(b));
        tree.tab_close(Some(tb)).unwrap();
        assert_eq!(selected(&tree).pane(b), None);
        assert_eq!(zoomed(&tree), None);
    }

    #[test]
    fn criterion_7_unknown_ids_change_nothing() {
        let Three { mut tree, .. } = three_panes();
        let before = tree.clone();

        assert_eq!(
            tree.pane_focus(PaneId(999)),
            Err(TreeError::Pane(PaneId(999)))
        );
        assert_eq!(tree.tab_select(TabId(999)), Err(TreeError::Tab(TabId(999))));
        assert_eq!(
            tree.tab_close(Some(TabId(999))),
            Err(TreeError::Tab(TabId(999)))
        );
        assert_eq!(
            tree.workspace_select(WorkspaceId(999)),
            Err(TreeError::Workspace(WorkspaceId(999)))
        );
        assert_eq!(tree.set_pid(TabId(999), 1), Err(TreeError::Tab(TabId(999))));
        assert_eq!(TreeError::Pane(PaneId(999)).to_string(), "no pane 999");
        assert_eq!(tree, before);
    }

    #[test]
    fn criterion_7_json_round_trip() {
        let Three {
            mut tree,
            c,
            tabs: [ta, ..],
            ..
        } = three_panes();
        tree.set_pid(ta, 4242).unwrap();

        let json = serde_json::to_string(&tree).unwrap();
        assert!(json.contains(r#""pid":4242"#), "{json}");
        assert!(
            json.contains(&format!(r#""focused_pane":{}"#, c.0)),
            "{json}"
        );
        assert!(json.contains(r#""directory":null"#), "{json}");
        assert!(json.contains(r#""branch":null"#), "{json}");
        assert_eq!(serde_json::from_str::<Tree>(&json).unwrap(), tree);
    }

    #[test]
    fn criterion_3_setting_a_value_reports_whether_it_changed() {
        let mut tree = Tree::new();
        let (workspace, _, tab) = tree.workspace_new();
        let usr = || Some("/usr".to_owned());

        assert_eq!(tree.set_directory(workspace, usr(), None), Ok(true));
        assert_eq!(tree.set_directory(workspace, usr(), None), Ok(false));
        let set = tree.workspace(workspace).unwrap();
        assert_eq!(
            (set.directory.as_deref(), set.branch.as_deref()),
            (Some("/usr"), None)
        );
        assert_eq!(
            tree.set_directory(workspace, usr(), Some("main".to_owned())),
            Ok(true)
        );

        assert_eq!(tree.set_tab_title(tab, "vim"), Ok(true));
        assert_eq!(tree.set_tab_title(tab, "vim"), Ok(false));
        assert_eq!(tree.window.workspaces[0].panes[0].tabs[0].title, "vim");

        let before = tree.clone();
        let unknown = tree.set_tab_title(TabId(999), "x").unwrap_err();
        assert_eq!(unknown, TreeError::Tab(TabId(999)));
        assert_eq!(unknown.to_string(), "no tab 999");
        let unknown = tree
            .set_directory(WorkspaceId(999), None, None)
            .unwrap_err();
        assert_eq!(unknown.to_string(), "no workspace 999");
        assert_eq!(tree, before);
    }

    #[test]
    fn actions_on_an_empty_tree_name_no_workspace() {
        let mut tree = Tree::new();
        assert_eq!(tree.pane_split_right(), Err(TreeError::NoWorkspace));
        assert_eq!(tree.tab_close(None), Err(TreeError::NoWorkspace));
        assert_eq!(tree.workspace_next(), Err(TreeError::NoWorkspace));
        assert_eq!(tree, Tree::new());
    }
}

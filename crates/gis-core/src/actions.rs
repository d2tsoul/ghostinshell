#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunsIn {
    Daemon,
    App,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgKind {
    Id,
    Text,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ArgSpec {
    pub name: &'static str,
    pub kind: ArgKind,
    pub required: bool,
    pub help: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ActionSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub args: &'static [ArgSpec],
    pub key: Option<&'static str>,
    pub help: &'static str,
    pub runs_in: RunsIn,
}

const fn daemon(
    name: &'static str,
    title: &'static str,
    key: Option<&'static str>,
    args: &'static [ArgSpec],
    help: &'static str,
) -> ActionSpec {
    ActionSpec {
        name,
        title,
        args,
        key,
        help,
        runs_in: RunsIn::Daemon,
    }
}

const fn app(
    name: &'static str,
    title: &'static str,
    key: &'static str,
    help: &'static str,
) -> ActionSpec {
    ActionSpec {
        name,
        title,
        args: &[],
        key: Some(key),
        help,
        runs_in: RunsIn::App,
    }
}

const fn id(name: &'static str, required: bool, help: &'static str) -> ArgSpec {
    ArgSpec {
        name,
        kind: ArgKind::Id,
        required,
        help,
    }
}

pub static CATALOG: &[ActionSpec] = &[
    daemon(
        "workspace.new",
        "New workspace",
        Some("cmd+n"),
        &[],
        "Opens a workspace with one pane holding one terminal tab, and selects it.",
    ),
    daemon(
        "workspace.close",
        "Close workspace",
        None,
        &[id(
            "workspace",
            false,
            "The workspace to close. Default: the selected one.",
        )],
        "Closes a workspace with its panes and tabs.",
    ),
    daemon(
        "workspace.rename",
        "Rename workspace",
        None,
        &[ArgSpec {
            name: "title",
            kind: ArgKind::Text,
            required: true,
            help: "The new title.",
        }],
        "Renames the selected workspace.",
    ),
    daemon(
        "workspace.select",
        "Select workspace",
        None,
        &[id("workspace", true, "The workspace to select.")],
        "Selects a workspace.",
    ),
    daemon(
        "workspace.next",
        "Next workspace",
        Some("cmd+alt+down"),
        &[],
        "Selects the workspace below the selected one, wrapping to the first.",
    ),
    daemon(
        "workspace.previous",
        "Previous workspace",
        Some("cmd+alt+up"),
        &[],
        "Selects the workspace above the selected one, wrapping to the last.",
    ),
    daemon(
        "pane.split-right",
        "Split right",
        Some("cmd+d"),
        &[],
        "Splits the focused pane; the new pane, on the right, holds a new terminal tab.",
    ),
    daemon(
        "pane.split-down",
        "Split down",
        Some("cmd+shift+d"),
        &[],
        "Splits the focused pane; the new pane, below, holds a new terminal tab.",
    ),
    daemon(
        "pane.focus",
        "Focus pane",
        None,
        &[id("pane", true, "The pane to focus.")],
        "Focuses a pane and selects its workspace.",
    ),
    daemon(
        "pane.focus-next",
        "Focus next pane",
        Some("cmd+]"),
        &[],
        "Focuses the next pane of the workspace, wrapping to the first.",
    ),
    daemon(
        "pane.focus-previous",
        "Focus previous pane",
        Some("cmd+["),
        &[],
        "Focuses the previous pane of the workspace, wrapping to the last.",
    ),
    daemon(
        "pane.zoom",
        "Zoom pane",
        Some("cmd+k z"),
        &[],
        "Shows the focused pane alone in its workspace, or ends the zoom.",
    ),
    daemon(
        "pane.equalize",
        "Equalize panes",
        Some("cmd+k ="),
        &[],
        "Gives every split of the workspace equal parts.",
    ),
    daemon(
        "tab.new-terminal",
        "New terminal tab",
        Some("cmd+t"),
        &[],
        "Opens a terminal tab in the focused pane, in the focused terminal's directory.",
    ),
    daemon(
        "tab.close",
        "Close tab",
        Some("cmd+w"),
        &[id(
            "tab",
            false,
            "The tab to close. Default: the focused one.",
        )],
        "Closes a tab. The last tab closes its pane, and the last pane its workspace.",
    ),
    daemon(
        "tab.select",
        "Select tab",
        None,
        &[id("tab", true, "The tab to select.")],
        "Selects a tab, focuses its pane and selects its workspace.",
    ),
    daemon(
        "tab.next",
        "Next tab",
        Some("cmd+shift+]"),
        &[],
        "Selects the next tab of the focused pane, wrapping to the first.",
    ),
    daemon(
        "tab.previous",
        "Previous tab",
        Some("cmd+shift+["),
        &[],
        "Selects the previous tab of the focused pane, wrapping to the last.",
    ),
    app(
        "palette.open",
        "Open command palette",
        "cmd+shift+p",
        "Opens the command palette.",
    ),
    app(
        "terminal.copy",
        "Copy",
        "cmd+c",
        "Copies the focused terminal's selection.",
    ),
    app(
        "terminal.paste",
        "Paste",
        "cmd+v",
        "Pastes the clipboard into the focused terminal.",
    ),
    app(
        "app.quit",
        "Quit",
        "cmd+q",
        "Quits the app and leaves gisd running.",
    ),
];

pub fn find(name: &str) -> Option<&'static ActionSpec> {
    CATALOG.iter().find(|action| action.name == name)
}

pub fn render_markdown() -> String {
    let mut out = String::from(
        "# Actions\n\nGenerated from `gis_core::actions::CATALOG`. \
         Rewrite it with `UPDATE_ACTIONS_MD=1 cargo test -p gis-core`.\n",
    );
    for action in CATALOG {
        let key = action.key.map_or("none".into(), |key| format!("`{key}`"));
        let runs_in = match action.runs_in {
            RunsIn::Daemon => "gisd",
            RunsIn::App => "app",
        };
        out += &format!(
            "\n## {}\n\n`{}`\n\n- Key: {key}\n- Runs in: {runs_in}\n",
            action.title, action.name
        );
        if action.args.is_empty() {
            out += "- Arguments: none\n";
        } else {
            out += "- Arguments:\n";
            for arg in action.args {
                let kind = match arg.kind {
                    ArgKind::Id => "id",
                    ArgKind::Text => "text",
                };
                let required = if arg.required { "required" } else { "optional" };
                out += &format!("  - `{}` ({kind}, {required}): {}\n", arg.name, arg.help);
            }
        }
        out += &format!("\n{}\n", action.help);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;

    const MILESTONE_NAMES: [&str; 22] = [
        "workspace.new",
        "workspace.close",
        "workspace.rename",
        "workspace.select",
        "workspace.next",
        "workspace.previous",
        "pane.split-right",
        "pane.split-down",
        "pane.focus",
        "pane.focus-next",
        "pane.focus-previous",
        "pane.zoom",
        "pane.equalize",
        "tab.new-terminal",
        "tab.close",
        "tab.select",
        "tab.next",
        "tab.previous",
        "palette.open",
        "terminal.copy",
        "terminal.paste",
        "app.quit",
    ];

    const MILESTONE_KEYS: [(&str, &str); 17] = [
        ("workspace.new", "cmd+n"),
        ("workspace.next", "cmd+alt+down"),
        ("workspace.previous", "cmd+alt+up"),
        ("pane.split-right", "cmd+d"),
        ("pane.split-down", "cmd+shift+d"),
        ("pane.focus-next", "cmd+]"),
        ("pane.focus-previous", "cmd+["),
        ("pane.zoom", "cmd+k z"),
        ("pane.equalize", "cmd+k ="),
        ("tab.new-terminal", "cmd+t"),
        ("tab.close", "cmd+w"),
        ("tab.next", "cmd+shift+]"),
        ("tab.previous", "cmd+shift+["),
        ("palette.open", "cmd+shift+p"),
        ("terminal.copy", "cmd+c"),
        ("terminal.paste", "cmd+v"),
        ("app.quit", "cmd+q"),
    ];

    fn is_name_part(part: &str) -> bool {
        !part.is_empty()
            && !part.starts_with('-')
            && !part.ends_with('-')
            && part.chars().all(|c| c.is_ascii_lowercase() || c == '-')
    }

    #[test]
    fn names_are_the_milestone_22() {
        let names: Vec<&str> = CATALOG.iter().map(|action| action.name).collect();
        assert_eq!(names, MILESTONE_NAMES);
        for name in names {
            let (group, verb) = name.split_once('.').expect(name);
            assert!(is_name_part(group) && is_name_part(verb), "{name}");
        }
        let mut keys = HashSet::new();
        for key in CATALOG.iter().filter_map(|action| action.key) {
            assert!(keys.insert(key), "two actions share {key}");
        }
    }

    #[test]
    fn find_returns_zoom_and_quit() {
        let zoom = find("pane.zoom").unwrap();
        assert_eq!(zoom.key, Some("cmd+k z"));
        assert_eq!(zoom.runs_in, RunsIn::Daemon);
        assert!(zoom.args.is_empty());
        let quit = find("app.quit").unwrap();
        assert_eq!(quit.key, Some("cmd+q"));
        assert_eq!(quit.runs_in, RunsIn::App);
        assert_eq!(find("pane.nope"), None);
    }

    #[test]
    fn args_have_kinds() {
        let close = find("tab.close").unwrap().args;
        assert_eq!(close.len(), 1);
        assert_eq!((close[0].name, close[0].required), ("tab", false));
        let rename = find("workspace.rename").unwrap().args;
        assert_eq!(rename.len(), 1);
        assert_eq!(
            (rename[0].name, rename[0].required, rename[0].kind),
            ("title", true, ArgKind::Text)
        );
        for arg in CATALOG.iter().flat_map(|action| action.args) {
            if matches!(arg.name, "workspace" | "pane" | "tab") {
                assert_eq!(arg.kind, ArgKind::Id, "{}", arg.name);
            }
        }
    }

    #[test]
    fn keys_match_milestone() {
        assert_eq!(find("workspace.rename").unwrap().key, None);
        let keyed: Vec<(&str, &str)> = CATALOG
            .iter()
            .filter_map(|action| action.key.map(|key| (action.name, key)))
            .collect();
        assert_eq!(keyed, MILESTONE_KEYS);
        assert_eq!(find("tab.next").unwrap().key, Some("cmd+shift+]"));
    }

    #[test]
    fn markdown_shows_each_action() {
        let markdown = render_markdown();
        let mut from = 0;
        for action in CATALOG {
            let heading = format!("## {}\n", action.title);
            let at = from + markdown[from..].find(&heading).expect(action.name);
            let end = markdown[at + heading.len()..]
                .find("\n## ")
                .map_or(markdown.len(), |i| at + heading.len() + i);
            let entry = &markdown[at..end];
            assert!(entry.contains(&format!("`{}`", action.name)), "{entry}");
            let key = action
                .key
                .map_or("Key: none".into(), |key| format!("Key: `{key}`"));
            assert!(entry.contains(&key), "{entry}");
            let runs_in = match action.runs_in {
                RunsIn::Daemon => "Runs in: gisd",
                RunsIn::App => "Runs in: app",
            };
            assert!(entry.contains(runs_in), "{entry}");
            for arg in action.args {
                let kind = match arg.kind {
                    ArgKind::Id => "id",
                    ArgKind::Text => "text",
                };
                assert!(
                    entry.contains(&format!("`{}` ({kind}", arg.name)),
                    "{entry}"
                );
            }
            assert!(entry.contains(action.help), "{entry}");
            from = end;
        }
    }

    #[test]
    fn actions_md_is_current() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/actions.md");
        let rendered = render_markdown();
        if std::env::var_os("UPDATE_ACTIONS_MD").is_some() {
            std::fs::write(&path, &rendered).unwrap();
        }
        let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            on_disk == rendered,
            "docs/actions.md is stale; run `UPDATE_ACTIONS_MD=1 cargo test -p gis-core`"
        );
    }
}

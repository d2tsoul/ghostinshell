use gis_config::{Config, config_dir, load_config};
use gis_core::tree::{TabId, Tree};
use gis_proto::{Client, ClientError};
use serde_json::{Map, Value};

/// The config the app runs on: the file read once at start, or on an error
/// written to stderr, `Config::default()`.
pub fn startup_config() -> Config {
    load_config(&config_dir()).unwrap_or_else(|err| {
        eprintln!("ghostinshell: {err}");
        Config::default()
    })
}

/// The tab the window shows at start: the active tab of the selected
/// workspace's focused pane. A daemon holding no workspace is asked for one
/// with `workspace.new`, and its new tab is shown.
pub fn terminal_tab(client: &mut Client) -> Result<TabId, ClientError> {
    let tree: Tree = serde_json::from_value(client.get_tree()?).map_err(|err| {
        ClientError::Protocol(format!("gisd sent a tree this app cannot read: {err}"))
    })?;
    let window = &tree.window;
    let workspace = window
        .selected_workspace
        .and_then(|id| tree.workspace(id))
        .or(window.workspaces.first());
    let Some(workspace) = workspace else {
        let made = client.request("workspace.new", Map::new())?;
        return made
            .get("tab")
            .and_then(Value::as_u64)
            .map(TabId)
            .ok_or_else(|| {
                ClientError::Protocol(format!("gisd answered workspace.new with {made}"))
            });
    };
    workspace
        .pane(workspace.focused_pane)
        .map(|pane| pane.active_tab)
        .ok_or_else(|| {
            ClientError::Protocol(format!(
                "gisd's workspace {} has no focused pane {}",
                workspace.id.0, workspace.focused_pane.0
            ))
        })
}

#[cfg(test)]
mod tests {
    use gis_core::tree::TabId;
    use gis_proto::ClientMessage;
    use serde_json::json;

    use super::terminal_tab;
    use crate::fake_daemon::{FakeDaemon, Received, empty_tree};

    fn requests(daemon: &FakeDaemon) -> Vec<String> {
        daemon
            .received()
            .into_iter()
            .filter_map(|received| match received {
                Received::Message(ClientMessage::Request { action, .. }) => Some(action),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_daemon_with_no_workspace_is_asked_for_one() {
        let daemon = FakeDaemon::start(
            "startup-empty",
            empty_tree(),
            json!({"workspace": 1, "pane": 2, "tab": 3}),
        );
        let mut client = daemon.connect();
        assert_eq!(terminal_tab(&mut client).unwrap(), TabId(3));
        assert_eq!(requests(&daemon), ["workspace.new"]);
    }

    #[test]
    fn the_focused_panes_active_tab_is_shown_and_nothing_is_asked() {
        let tab = |id: u64| json!({"id": id, "title": "zsh", "kind": {"terminal": {"pid": null}}});
        let tree = json!({
            "window": {
                "id": 1,
                "workspaces": [{
                    "id": 5,
                    "title": "Workspace 1",
                    "directory": null,
                    "branch": null,
                    "root": {"leaf": 6},
                    "panes": [{"id": 6, "tabs": [tab(7), tab(8)], "active_tab": 8}],
                    "focused_pane": 6,
                    "zoomed_pane": null
                }],
                "selected_workspace": 5
            },
            "last_id": 8,
            "workspaces_made": 1
        });
        let daemon = FakeDaemon::start("startup-tabs", tree, json!({}));
        let mut client = daemon.connect();
        assert_eq!(terminal_tab(&mut client).unwrap(), TabId(8));
        assert_eq!(requests(&daemon), Vec::<String>::new());
    }
}

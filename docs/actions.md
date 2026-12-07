# Actions

Generated from `gis_core::actions::CATALOG`. Rewrite it with `UPDATE_ACTIONS_MD=1 cargo test -p gis-core`.

## New workspace

`workspace.new`

- Key: `cmd+n`
- Runs in: gisd
- Arguments: none

Opens a workspace with one pane holding one terminal tab, and selects it.

## Close workspace

`workspace.close`

- Key: none
- Runs in: gisd
- Arguments:
  - `workspace` (id, optional): The workspace to close. Default: the selected one.

Closes a workspace with its panes and tabs.

## Rename workspace

`workspace.rename`

- Key: none
- Runs in: gisd
- Arguments:
  - `title` (text, required): The new title.

Renames the selected workspace.

## Select workspace

`workspace.select`

- Key: none
- Runs in: gisd
- Arguments:
  - `workspace` (id, required): The workspace to select.

Selects a workspace.

## Next workspace

`workspace.next`

- Key: `cmd+alt+down`
- Runs in: gisd
- Arguments: none

Selects the workspace below the selected one, wrapping to the first.

## Previous workspace

`workspace.previous`

- Key: `cmd+alt+up`
- Runs in: gisd
- Arguments: none

Selects the workspace above the selected one, wrapping to the last.

## Split right

`pane.split-right`

- Key: `cmd+d`
- Runs in: gisd
- Arguments: none

Splits the focused pane; the new pane, on the right, holds a new terminal tab.

## Split down

`pane.split-down`

- Key: `cmd+shift+d`
- Runs in: gisd
- Arguments: none

Splits the focused pane; the new pane, below, holds a new terminal tab.

## Focus pane

`pane.focus`

- Key: none
- Runs in: gisd
- Arguments:
  - `pane` (id, required): The pane to focus.

Focuses a pane and selects its workspace.

## Focus next pane

`pane.focus-next`

- Key: `cmd+]`
- Runs in: gisd
- Arguments: none

Focuses the next pane of the workspace, wrapping to the first.

## Focus previous pane

`pane.focus-previous`

- Key: `cmd+[`
- Runs in: gisd
- Arguments: none

Focuses the previous pane of the workspace, wrapping to the last.

## Zoom pane

`pane.zoom`

- Key: `cmd+k z`
- Runs in: gisd
- Arguments: none

Shows the focused pane alone in its workspace, or ends the zoom.

## Equalize panes

`pane.equalize`

- Key: `cmd+k =`
- Runs in: gisd
- Arguments: none

Gives every split of the workspace equal parts.

## New terminal tab

`tab.new-terminal`

- Key: `cmd+t`
- Runs in: gisd
- Arguments: none

Opens a terminal tab in the focused pane, in the focused terminal's directory.

## Close tab

`tab.close`

- Key: `cmd+w`
- Runs in: gisd
- Arguments:
  - `tab` (id, optional): The tab to close. Default: the focused one.

Closes a tab. The last tab closes its pane, and the last pane its workspace.

## Select tab

`tab.select`

- Key: none
- Runs in: gisd
- Arguments:
  - `tab` (id, required): The tab to select.

Selects a tab, focuses its pane and selects its workspace.

## Next tab

`tab.next`

- Key: `cmd+shift+]`
- Runs in: gisd
- Arguments: none

Selects the next tab of the focused pane, wrapping to the first.

## Previous tab

`tab.previous`

- Key: `cmd+shift+[`
- Runs in: gisd
- Arguments: none

Selects the previous tab of the focused pane, wrapping to the last.

## Open command palette

`palette.open`

- Key: `cmd+shift+p`
- Runs in: app
- Arguments: none

Opens the command palette.

## Copy

`terminal.copy`

- Key: `cmd+c`
- Runs in: app
- Arguments: none

Copies the focused terminal's selection.

## Paste

`terminal.paste`

- Key: `cmd+v`
- Runs in: app
- Arguments: none

Pastes the clipboard into the focused terminal.

## Quit

`app.quit`

- Key: `cmd+q`
- Runs in: app
- Arguments: none

Quits the app and leaves gisd running.

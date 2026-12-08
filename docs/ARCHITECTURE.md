# Ghostinshell architecture

For agents. The same content for people, with the comparison against cmux, is `docs/architecture.html`, published at https://claude.ai/artifact/MJjbcfwM4sApWyCUQjazR1. A pull request that changes one changes the other.

Version 6, 7 Dec 2026. Facts about libraries and about cmux were checked that day. Facts about cmux come from its public docs at https://cmux.com/docs, never from its source. A number or a name marked *first value* is a starting point the owner has not set.

## What it is

A native terminal workspace under the MIT licence, for macOS now and Linux later, in one Rust codebase. Three programs:

- `ghostinshell`: the app. It draws windows and holds the web views.
- `gisd`: the daemon. It keeps the tree and owns every shell and every agent, so they survive the app quitting or crashing.
- `gis`: the command line. It runs any action, serves them as MCP tools, and shows usage.

One window holds:

```
+------------+-----------------------------------------------+-----------+
| workspaces | pane                  | pane                  | file tree |
| (left tabs)| [zsh] [zsh] [+]       | [zsh] [claude] [+]    |           |
|            |                       +-----------------------+           |
| > api      |  terminal             | pane                  |           |
|   web      +-----------------------+ [localhost] [README]  |           |
|   notes    | pane                  |                       |           |
|            | [main.rs] [diff] [+]  |  browser              |           |
+------------+-----------------------+-----------------------+-----------+
```

- **Window**: one OS window with its own list of workspaces.
- **Workspace**: one entry in the left sidebar, a left tab. It holds one split tree. It is a session, and it is not a folder: its row shows a title, and the working directory and git branch of its focused terminal.
- **Pane**: one region of the split tree. A node splits left/right or top/bottom at a ratio; a leaf is a pane. Each pane has its own tab bar.
- **Tab**: one tab inside a pane, a horizontal tab. Its kind is one of the seven below.
- **File tree**: the right sidebar. It shows the working directory of the focused terminal. Opening a file there previews it in a tab of the focused pane: text and code, images, PDF and Markdown.

Use these words and no others for these things. cmux calls a tab a surface and its content a panel.

## Tab kinds

| Kind | Shows | Built from | Lives in |
|---|---|---|---|
| `terminal` | A shell, zsh by default | `gis-term` and `TerminalElement` | `gisd`; the app mirrors the screen |
| `browser` | A web page with an address bar, profiles, extensions and DevTools | `gis-browser`: Chromium through CEF, or WebKit by config | the app |
| `markdown` | A Markdown file, rendered, redrawn when the file changes | GPUI Kit's Markdown renderer | the app |
| `file` | Text and code in an editor with save, syntax colours and line numbers; an image; a PDF | GPUI Kit's code view; GPUI's image element; a PDF opens in a WebKit view | the app |
| `diff` | The working tree's changes, or one file's, against git, with jumps by file and by hunk | `gis-git` (the `git` command) and `similar` | the app |
| `chat` | A coding agent's conversation: messages, tool calls, diffs, permission prompts | `gis-agent`: a client of the Agent Client Protocol | `gisd`; the app shows the transcript |
| `simulator` | The screen of a booted iOS Simulator, with touch and keys | `gis-sim`: a helper process streams frames and takes input. Needs Xcode | the app |

One action, `file.open <path>`, picks the kind from the file: `.md` opens `markdown`; an image or a PDF opens `file` as a preview; any other text opens `file` as an editor. The file tree (double-click or Return), a Cmd-click on a path in a terminal and a drop on a pane all dispatch it.

## Decisions

| Question | Choice | Reason |
|---|---|---|
| Language | Rust, one Cargo workspace | Linux can be added later without a rewrite. |
| UI | GPUI through `gpui-kit` | It draws on the GPU, and the kit brings a dock layout with nested splits, draggable tabs, a tree, virtual lists, a code view, a Markdown renderer and themes. |
| Terminal core | libghostty-vt 1.0.2 through the `libghostty-vt` crate | MIT, stable C ABI, the same core on every system. |
| Drawing the terminal | A GPUI element that paints cells from the library's render state, using GPUI's text system and glyph atlas | libghostty-vt draws nothing, and GPUI already owns the GPU. No renderer of our own. |
| Who owns shells and agents | A Rust daemon, `gisd`, that the app and the command line reach over one socket | Shells, scrollback and agents survive the app quitting, updating and crashing. The owner's order of 7 Dec 2026. |
| Actions | One catalog. The menu, hotkeys, command palette, the `gis` commands, the MCP tools and `docs/actions.md` are generated from it | A feature is reachable everywhere the day it exists. |
| Browser engine | Chromium through CEF by default, with profiles, extensions and DevTools. WebKit (`wry`) by config, and for PDF previews | The owner's order. WebKit stays because it costs no memory until used. |
| Browser automation | `browser.*` actions over the DevTools protocol, and cookie import from other browsers | Agents drive a page through the same `gis` commands and MCP tools as everything else. |
| Agent chat | The Agent Client Protocol, with the agent as a child of `gisd` | One client serves every agent that speaks it; Claude Code and Codex do through adapters. |
| iOS simulator | A helper process beside the app | The Simulator has no public interface for live touch, so the fragile part stays outside the app. |
| Seeing usage | A task manager in the app and `gis top`: CPU and memory by window, workspace, pane and process | The owner's order. |
| Config | One TOML file and theme files, applied on save | Themes and hotkeys change without a restart. |
| Platforms | macOS 14 or later now (*first value*). Linux later. | The owner's order of 7 Dec 2026. |
| Licence | MIT. Dependencies are MIT, BSD, Apache-2.0, ISC, zlib or CC0. Chromium arrives through CEF (BSD) with its own third-party notices. | The goal is a codebase anyone may reuse. |

## Crates

Under `crates/`. A crate depends only on the crates listed for it. A new dependency between crates changes this table in the same pull request.

| Crate | Holds | May depend on |
|---|---|---|
| `gis-core` | The tree as plain data: `Window`, `Workspace`, `SplitTree`, `Pane`, `Tab` and its kind. The action catalog: name, title, arguments, default key, help text. Layout save and load | nothing of ours |
| `gis-proto` | The socket protocol: actions in, events out, terminal bytes both ways; the client connection | `gis-core` |
| `gis-term` | `Terminal` (one libghostty-vt terminal), `Pty`, `Session` (one PTY, one `Terminal`, one reader thread), key and mouse encoding | nothing of ours |
| `gis-config` | `Config`, `Theme`, `Keymap`, the TOML loader, the file watcher | nothing of ours |
| `gis-files` | `FileNode` (children load when a folder opens), the folder watcher, `FileDocument`, the kind of a file | nothing of ours |
| `gis-git` | The branch of a directory, the list of changed files, a diff as files and hunks | nothing of ours |
| `gis-agent` | `AgentSession`: starts an agent, speaks the Agent Client Protocol, keeps the transcript on disk, ends an idle agent and resumes it | nothing of ours |
| `gis-usage` | CPU and memory of a process tree | nothing of ours |
| `gis-browser` | `BrowserTab` on Chromium or WebKit, profiles, extensions, DevTools, the automation commands, cookie import, freeze and unload | nothing of ours |
| `gis-sim` | The list of simulators, the helper process, frames in, touches and keys out | nothing of ours |
| `gisd` (binary) | The daemon: the live tree, sessions, agents, the socket, who may connect | `gis-core`, `gis-proto`, `gis-term`, `gis-config`, `gis-git`, `gis-agent`, `gis-usage` |
| `gis-ui` | GPUI views: the workspace sidebar, panes and tab bars, one view per tab kind, the file tree, the command palette, the task manager, drag and drop | `gis-core`, `gis-proto`, `gis-term`, `gis-config`, `gis-files`, `gis-git`, `gis-browser`, `gis-sim`, `gis-usage` |
| `ghostinshell` (binary) | The app: `main`, the menu, wiring, starting `gisd` when it is not running | `gis-ui`, `gis-proto` |
| `gis` (binary) | The command line: one command per action, `gis mcp`, `gis top`, `gis docs` | `gis-core`, `gis-proto` |

Every crate but `gis-ui`, `gis-browser` and `ghostinshell` runs its tests without a window.

## The daemon and the socket

- `gisd` listens on a Unix socket at `~/Library/Application Support/ghostinshell/gisd.sock`, readable by its owner only. Messages are JSON, one per line; terminal bytes travel as binary frames on the same connection.
- A client sends an action from the catalog and gets a result. A client that subscribes gets every event: the tree changed, a tab has output, an agent wrote a message.
- The app is one client. `gis` is another. Any number attach at once.
- **Who may connect** is the config key `socket.access`: `panes` (the default: only a process started inside a pane), `user` (any process of the same user) or `off`. The daemon checks the peer's process, because a client can read every terminal and drive a signed-in browser.
- Each shell and agent starts with `GIS_SOCKET`, `GIS_WORKSPACE_ID`, `GIS_PANE_ID` and `GIS_TAB_ID`, so `gis` inside a pane targets that pane by default.
- A browser action reaches the app through the daemon, because the web views live in the app. With no app attached it fails with a message that says so.

## How bytes move

```
keyboard -> TerminalElement -> key encoder (libghostty-vt) -> socket -> gisd -> PTY -> zsh
zsh -> PTY -> gisd reader thread: locks the Session, writes bytes into Terminal, sends them to attached clients
app, socket thread: writes the same bytes into its mirror Terminal, marks the tab dirty
frame (UI thread) -> for each visible dirty terminal: updates its RenderState from the mirror -> TerminalElement paints
attach -> gisd sends the visible screen as bytes, then live output
scroll back -> the app asks gisd for rows
```

- The `Terminal` in `gisd` holds the screen and all scrollback. It is the only copy of the scrollback.
- The mirror `Terminal` in the app holds the visible screen and no scrollback. It also gives the key encoder the terminal's modes.
- A `RenderState` belongs to the UI, holds the visible rows only, and is reused.
- The UI changes the tree only by sending an action, and learns of changes only from events.

## Actions, the command line and MCP

Every command the user or an agent can give is declared once in the action catalog in `gis-core`: a stable name, a title, its arguments, a default key and help text. A feature without an action is unfinished. From the catalog come:

| Surface | Form of `pane.split-right` |
|---|---|
| Menu, hotkeys, command palette, drag and drop | The action, in the app |
| Command line | `gis pane split-right` |
| MCP tool, served by `gis mcp` over stdio | `pane_split_right` |
| `docs/actions.md`, written by `gis docs` | One entry with its arguments and help text. `make check` fails when the file is stale |

Examples of actions: `pane.split-right`, `tab.new-terminal`, `tab.new-browser`, `tab.new-chat`, `tab.new-simulator`, `file.open`, `diff.open`, `workspace.new`, `filetree.toggle`, `usage.open`, `browser.goto`, `browser.click`, `browser.type`, `browser.read`, `browser.screenshot`, `browser.import-cookies`, `browser.devtools`.

## Config

Config lives in `~/.config/ghostinshell/config.toml`; themes in `~/.config/ghostinshell/themes/<name>.toml`. A change to either file applies on save. A bad value keeps the last good config and shows the line and the reason. A key binding is one stroke or a two-step chord.

```toml
theme = "twilight"
font-family = "JetBrains Mono"
font-size = 13
shell = "/bin/zsh"
scrollback-limit = "10MB"
background-image = "~/Pictures/wall.jpg"
background-image-opacity = 1.0
background-opacity = 0.7
background-blur = 50

[sidebar]
workspaces = "left"
filetree = "right"
show = ["title", "directory", "git-branch"]
tint = "#000000"
tint-opacity = 0.7

[browser]
engine = "chromium"
profile = "default"

[socket]
access = "panes"

[memory]
hidden-pages-budget = "512MB"
hibernate-after = "30m"
free-idle-agents-after = "15m"

[agents.claude]
command = "claude-agent-acp"

[agents.codex]
command = "codex-acp"

[keys]
"cmd+n" = "workspace.new"
"cmd+t" = "tab.new-terminal"
"cmd+d" = "pane.split-right"
"cmd+shift+d" = "pane.split-down"
"cmd+shift+l" = "tab.new-browser"
"cmd+alt+b" = "filetree.toggle"
"ctrl+cmd+shift+d" = "diff.open"
"ctrl+b c" = "tab.new-terminal"
```

### Appearance

- **Theme.** The one built-in theme is `twilight`, with the colours of the Twilight theme in iTerm2-Color-Schemes (MIT). Theme files and a second built-in theme come with milestone 2.
- **Background image.** `background-image` names a picture by path; the repository ships none. It is drawn in the terminal area, scaled to cover and centred, over the theme's background at `background-image-opacity`. Memory rule 10 holds: it is decoded once, at the size it is shown.
- **See-through chrome.** The left sidebar, the tab bars and the right sidebar are drawn at `background-opacity`, with what lies behind the window blurred by `background-blur`.
- **Sidebar tint.** `[sidebar] tint` is laid over both sidebars at `tint-opacity`.

These key names are *first values*. The example's values are the owner's look in cmux on 7 Dec 2026.

## Browser

- **Engine.** A browser tab runs Chromium through CEF unless `browser.engine` is `webkit`. Chromium starts with the first Chromium tab and stops after the last one closes.
- **Profiles.** A profile is one directory of cookies, sign-ins, history and extensions. A tab opens in `browser.profile` unless the action names another.
- **Extensions.** Installed per profile, from the Chrome Web Store or from a folder.
- **DevTools.** `browser.devtools` opens them for the focused tab.
- **Automation.** The `browser.*` actions drive a tab over the DevTools protocol: go to an address, click, type, read the page as text and as a tree of elements, take a screenshot, run a script, wait for an element. They work on Chromium tabs.
- **Cookie import.** `browser.import-cookies` copies cookies from another browser's profile into one of ours. macOS asks the user before it gives up the key Chrome encrypts its cookies with.

## Drag and drop

| Drag | Drop on | Result |
|---|---|---|
| A workspace | The left sidebar | Reorders |
| A tab | Its own tab bar or another pane's | Reorders, or moves the tab to that pane |
| A tab | An edge of a pane | Splits that pane and moves the tab there |
| A file from the file tree or Finder | A terminal or a chat | Types the shell-escaped path |
| A file from the file tree or Finder | A tab bar or an edge of a pane | Dispatches `file.open` there |
| A URL | A tab bar or an edge of a pane | Opens a browser tab |

## Memory under long sessions

Rules a pull request is reviewed against:

1. **Scrollback has a limit per terminal**, set from `scrollback-limit`, and lives in `gisd` only. The app's mirror holds the visible screen.
2. **No allocation per frame.** A `RenderState` and the paint buffers are reused and sized to the visible grid.
3. **Glyphs live in GPUI's one atlas.** The terminal element adds no cache of its own.
4. **A hidden terminal paints nothing** and the app drops its mirror and its `RenderState`. The daemon still feeds its terminal.
5. **A hidden Chromium tab is frozen**: it stops running until shown. When hidden web views together hold more than `hidden-pages-budget` (512 MB, *first value*), the ones hidden longest are unloaded; the address, history and scroll position are kept and the page loads again when shown. PDF previews count in the same budget.
6. **A workspace not opened for `hibernate-after` (30 minutes, *first value*) hibernates**: its browser, markdown, file and diff tabs unload and its simulator tabs stop their stream. Its terminals keep running.
7. **An idle agent is ended and resumed.** An agent whose chat is hidden and whose last turn ended `free-idle-agents-after` ago (15 minutes, *first value*) is ended, and under memory pressure sooner. Its session id is kept, and showing the chat starts the agent and resumes that session. An agent that cannot resume is left running.
8. **A chat keeps its transcript on disk**, in `gisd`, and the app holds only the messages near the ones on screen.
9. **A hidden simulator tab stops its frame stream**, and a visible one holds one frame.
10. **An image is decoded at the size it is shown.** A text file over 5 MB (*first value*) opens read-only from a memory map.
11. **The file tree loads children when a folder opens** and watches only open folders.
12. **Closing a tab frees everything it held**: the terminal, both PTY file descriptors, the child process, the reader thread, the web view, the agent process, the helper process. A test counts them.
13. **A test reads the bytes one terminal holds** from libghostty-vt's own figure (`memory_usage`, resident bytes), and checks that dropping the terminal unmaps its pages, read from the system in a test process of its own. libghostty-vt maps its pages itself, never through the allocator it is given.

The task manager shows where memory goes while the app runs: `usage.open` in the app and `gis top` list CPU and memory by window, workspace, pane and process, with the process tree under each shell and agent, Chromium's processes, the app and the daemon.

Budgets (*first values*), checked by `make soak`:

| Measure | Budget |
|---|---|
| Resident memory of the app, one window, one idle terminal, no browser tab | 150 MB |
| Resident memory of `gisd` with one idle terminal | 30 MB |
| Each further terminal with full scrollback, app and daemon together | `scrollback-limit` + 8 MB |
| Growth after scrollback first fills, while 2 GB more output passes through the terminal | 5 MB |
| Growth after 1,000 tabs of every kind but browser and simulator are opened and closed | 5 MB |

## Build order

Four milestones. The product owner turns each into issues. A milestone is built in the order of its list, and it ends when its "Done when" is true in the running app.

### 1. Working prototype

Terminals in workspaces, panes and tabs, owned by the daemon.

- **Skeleton.** The Cargo workspace, libghostty-vt linked, `make check`, `make app`, a GitHub Actions check on macOS, `gisd` answering on its socket, an empty window that connects to it.
- **One terminal.** The check in open question 4, then `gisd` owns the PTY and the terminal; the app attaches and paints. Keyboard, mouse, input method, resize, selection, copy and paste, scrollback. `make soak` starts here with the terminal budgets.
- **Workspaces, panes and tabs.** The tree in the daemon; the left sidebar with title, directory and git branch; split panes both ways; a tab bar per pane holding terminal tabs; zoom and equalize.
- **Actions.** The action catalog, hotkeys and chords at the catalog's default keys, the command palette.
- **Config and look.** The config file read once when the app and `gisd` start; the built-in theme `twilight`; the background image; see-through blurred sidebars and tab bars with the sidebar tint.
- **Socket access.** `socket.access` with its default `panes`; a proof runs a daemon of its own with `access = "user"`.

Done when: a person opens workspaces, splits panes and opens terminal tabs with hotkeys, runs ordinary shell commands and programs in them (`bash`, `cd`, `rm -rf`, `claude`, any other), quits the app and opens it again, and every shell is still running with its scrollback; with the owner's config the window shows the Twilight theme, the background image, and see-through blurred sidebars.

### 2. Config, command line and files

- **Config and themes.** The rest of the TOML file, theme files, the keymap, apply on save.
- **Command line, MCP and docs.** `gis` with one command per action, `gis mcp`, `gis docs`.
- **File tree and file tabs.** The right sidebar, see-through and tinted like the left one; `file.open`; the editor with save; the Markdown viewer; image and PDF previews; drag and drop.
- **Diff tabs.** `gis-git`, the diff view, jumps by file and hunk.

Done when: saving the config file changes the theme and a key in the running app; an agent in a pane splits it through `gis mcp`; a file from the tree opens as text, as Markdown, as an image and as a PDF; the diff of the working tree opens in a tab.

### 3. Browser

- **Hosting Chromium.** The investigation in open question 1.
- **Browser tabs.** Chromium, the address bar, profiles, extensions, DevTools, the WebKit option, freezing and unloading hidden pages.
- **Browser automation.** The `browser.*` actions and cookie import.

Done when: a browser tab shows a signed-in site in a profile, with an extension and DevTools; an agent in a pane goes to a page, clicks, types, reads and takes a screenshot through `gis`; hidden pages stay inside `hidden-pages-budget`.

### 4. Agents, simulator and long sessions

- **Agent chat.** Whether the two agents resume (open question 7), then agents in the daemon, the chat view, permission prompts, ending and resuming idle agents.
- **iOS simulator.** The investigation in open question 6, then `gis-sim` and the simulator view.
- **Task manager.** `gis-usage`, the view in the app, `gis top`.
- **Long sessions.** Every budget above holds; after the machine restarts, the layout, working directories, browser addresses and chat transcripts come back.

Done when: a chat tab runs Claude Code, and the idle agent is ended and then resumed when its chat is shown; a simulator tab shows a booted simulator and takes a tap; `gis top` lists usage by pane; `make soak` passes every budget; after the machine restarts the layout comes back.

Later, outside these milestones: Linux; notification rings and the unread list; workspace groups and pinning; remote workspaces over ssh; agent forks and teams; video previews; more sidebar details (pull request, ports); automatic updates.

## Proofs an agent may run

- `make check` on the pull request and on `main`: `cargo fmt --check`, `cargo clippy`, `cargo test`, and `docs/actions.md` is current.
- `make soak` on the pull request and on `main`.
- `make app`, then a GPUI test that opens a window without a display and reads what it drew.
- `gis` against a running `gisd`: run an action and read the tree back.

## Libraries

| Library | Use | Licence | Link |
|---|---|---|---|
| libghostty-vt 1.0.2 | Terminal parser, screen state, scrollback, render state, key and mouse encoding | MIT | https://libghostty.tip.ghostty.org/ |
| `libghostty-vt` (crate) | Safe Rust API over it, from a pinned commit of branch `master`, which pins `vt-1.0.2`. The build needs Zig 0.17 | MIT or Apache-2.0 | https://github.com/uzaaft/libghostty-rs |
| `gpui-kit` 0.13 | GPUI and its components: dock layout, tabs, tree, virtual list, code view, Markdown renderer, themes, headless UI tests | Apache-2.0 | https://github.com/longbridge/gpui-kit |
| GPUI | The UI framework under the kit | Apache-2.0 | https://github.com/zed-industries/gpui |
| `portable-pty` 0.9 | Starts the shell on a PTY | MIT | https://crates.io/crates/portable-pty |
| `cef` 158 | Rust bindings to the Chromium Embedded Framework, the engine of browser tabs | MIT or Apache-2.0; CEF is BSD; Chromium carries its own notices | https://github.com/tauri-apps/cef-rs |
| `wry` 0.58 | The WebKit engine of browser tabs and PDF previews | MIT or Apache-2.0 | https://github.com/tauri-apps/wry |
| `agent-client-protocol` 5.6 | The protocol types and client for agent chat | Apache-2.0 | https://github.com/agentclientprotocol/rust-sdk |
| `rmcp` 3.12 | The MCP server behind `gis mcp` | Apache-2.0 | https://github.com/modelcontextprotocol/rust-sdk |
| `clap` 4.6 | The `gis` command line | MIT or Apache-2.0 | https://crates.io/crates/clap |
| `serde` 1.0 | Derives the encoding of protocol messages and the config | MIT or Apache-2.0 | https://crates.io/crates/serde |
| `serde_json` 1.0 | JSON on the socket between `gisd` and its clients | MIT or Apache-2.0 | https://crates.io/crates/serde_json |
| `libc` 0.2 | Calls to the system the standard library lacks | MIT or Apache-2.0 | https://crates.io/crates/libc |
| `sysinfo` 0.40 | CPU and memory of processes for the task manager | MIT | https://crates.io/crates/sysinfo |
| `similar` 3.2 | Diff of two texts | Apache-2.0 | https://crates.io/crates/similar |
| `toml` 1.2 | Reads the config file | MIT or Apache-2.0 | https://crates.io/crates/toml |
| `image` 0.25 | Decodes the background image, JPEG and PNG, at the size it is shown | MIT or Apache-2.0 | https://crates.io/crates/image |
| `notify` 9 | Watches the config, open folders and open files | CC0-1.0 | https://crates.io/crates/notify |
| `tree-sitter` 0.27 | Syntax colours in the editor and the diff | MIT | https://crates.io/crates/tree-sitter |

Reading:

- The libghostty 1.0 announcement: https://mitchellh.com/writing/libghostty-1-0
- Ghostling in Rust, a small terminal on the same crate: https://github.com/uzaaft/libghostty-rs/tree/main/example/ghostling_rs
- GPUI Kit docs: https://gpui-kit.com/
- CEF's architecture and what Chrome style supports: https://chromiumembedded.github.io/cef/architecture.html
- The Agent Client Protocol and resuming a session: https://agentclientprotocol.com/ and https://agentclientprotocol.com/protocol/session-setup
- `wry` platform notes: https://docs.rs/wry/latest/wry/
- How others stream a simulator: https://github.com/expo/serve-sim and https://fbidb.io/idb/fbsimulatorcontrol/
- What cmux does, from its public docs: https://cmux.com/docs/concepts and https://cmux.com/docs/nightly/next/architecture

## Clean room

The app has the features and the layout of cmux and none of its code. Two sources are GPL and stay closed to every agent, and a hook in `.claude/settings.json` refuses the call:

- the cmux repository, with its pull requests and issues;
- the Zed editor's repository, whose terminal, workspace and component crates are GPL-3.0-or-later. GPUI itself is Apache-2.0 and lives in its own repository, linked above.

A feature is described from the public docs above, from this file, or by the owner.

## Open questions

1. **Chromium inside a GPUI window.** CEF and GPUI each expect to own the macOS application object and its event loop, and CEF needs helper apps inside the bundle. CEF's docs say extensions are supported only in Chrome style, which draws into a view of its own; off-screen drawing may lose them. Milestone 3 opens with an investigator's issue: host CEF in the app's process, or in a process of its own whose view the app places in the pane.
2. **Chromium's weight.** CEF adds a framework of some hundreds of megabytes to the app and Chromium's own third-party notices, some of them LGPL, to what ships. Our code stays MIT. The owner confirms.
3. **Cookie import.** The one crate found for it, `rookie`, carries a non-standard licence, so we write the readers ourselves: which browsers first is the owner's call.
4. **Scrollback across the socket.** The plan in "How bytes move" needs libghostty-vt to write a screen out as bytes for a client that attaches, and to hand rows of scrollback to a client that scrolls. Confirm both in the crate before the terminal issues of milestone 1 are written.
5. **Updating the daemon.** A new app can meet an older `gisd`. The protocol carries a version; how a new daemon takes the shells from an old one without ending them is an investigation before the first release.
6. **The iOS simulator's touch.** `simctl` records video and takes screenshots but sends no live touch. Tools that embed a simulator send touches through SimulatorKit, a private Apple interface that can break with an Xcode update. The simulator part of milestone 4 opens with an issue that chooses between a helper of our own and an existing one such as `serve-sim`.
7. **Agents and their adapters.** An agent in a `terminal` tab is the program itself (`claude`, `codex`) and needs nothing from us. A `chat` tab draws the conversation itself, so it needs structured messages: Claude Code and Codex speak the Agent Client Protocol through adapter programs the user installs: `claude-agent-acp` and `codex-acp`, npm packages under `@agentclientprotocol`, Apache-2.0. An agent can be resumed only when it says so when it starts (`session/resume` or `session/load`); whether these two do is the first issue of the agent chat part of milestone 4.
8. **The crate release.** `libghostty-vt` 0.2.2 on crates.io is from September 2026, before libghostty-vt 1.0. The repository's `main` pins `vt-1.0.2`. Depend on a pinned commit until a release carries 1.0.
9. **Zig.** The crate builds libghostty-vt with Zig 0.17, so every build machine and the CI runner need it.
10. **GPUI's version.** `gpui-kit` pins its own GPUI snapshot, and GPUI promises breaking changes between versions. Pin `gpui-kit` exactly and upgrade in an issue of its own.
11. **The unit of the scrollback option** (bytes or lines), and whether 1.0.2 exposes clipboard requests (OSC 52).
12. **The names** `gisd` and `gis` are first values.
13. **When Linux comes.** `wry` embeds a child web view on Linux only under X11, and the socket path and the peer check differ. Code that would differ on Linux sits behind one function per difference from the start.
14. **The window's blur.** GPUI on macOS offers a transparent and a blurred window background. Whether a blur radius can be set to `background-blur`, and what a test without a display can prove of it, is unconfirmed; the issue for the see-through chrome waits for it.

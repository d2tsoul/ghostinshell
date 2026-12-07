# Ghostinshell

A terminal workspace under the MIT licence, for macOS now and Linux later: workspaces as left tabs, split panes with a tab bar each, a file tree on the right that previews files, and a config file for themes and hotkeys. A tab holds a terminal, a Chromium browser, a Markdown file, a file, a diff, an agent chat or an iOS simulator. Rust with GPUI on libghostty-vt, as three programs: the app `ghostinshell`, the daemon `gisd` that owns every shell and agent, and the command line `gis`.

Read `docs/ARCHITECTURE.md` before you change code. It names every crate, what each may depend on, the memory rules, the libraries and the open questions.

## Commands

The first milestone adds these to the `Makefile`. Until it merges, an issue that needs one names what it runs instead.

- `make check`: `cargo fmt --check`, `cargo clippy`, `cargo test`, and `docs/actions.md` matches the action catalog. Every pull request is green on it.
- `make soak`: the long-session memory test. Run it when you change a session, the view of any kind of tab, or the file tree.
- `make app`: builds the app with the daemon and the command line inside it.

Building needs Rust and Zig 0.17.

## Work

- Work comes from Linear: team `ghostinshell` (key `GHO`), project Ghostinshell. One issue, one branch `gho-<number>-<short-name>`, one pull request.
- Change only the files the issue's Scope names. A file the work needs outside Scope ends the work with a report.
- Code that would differ on Linux sits behind one function, in the crate that needs it, so Linux adds an implementation and changes no caller.
- A command the user or an agent can give is an action in the catalog in `gis-core`. The menu, hotkeys, `gis` commands, MCP tools and `docs/actions.md` come from it; write none of them by hand.
- The roles are skills in `.claude/skills/`: `orchestrator`, `product-owner`, `issue-writer`, `lead-engineer`, `investigator`, `issue-analyzer`.

## Licence

- A new dependency carries one of these licences: MIT, BSD, Apache-2.0, ISC, zlib, CC0. Chromium, which arrives through CEF, is the one exception. Add it to the Libraries table in `docs/ARCHITECTURE.md` in the same pull request.
- GPUI, GPUI Kit, Ghostty and Ghostling are open to read. Code copied from them keeps their copyright notice in the file.
- The name, the icon and every image are Ghostinshell's own.

//! GPUI views of the app.

mod action;
mod background_image;
mod chrome;
mod command_palette;
#[cfg(test)]
mod fake_daemon;
mod hotkeys;
mod pane_view;
mod reader;
mod root_view;
mod sidebar;
mod startup;
mod tab_bar;
mod terminal_element;
mod terminal_grid;
mod terminal_view;
mod workspace_view;

pub use action::RunAction;
pub use chrome::{ChromeColors, window_background};
pub use command_palette::{CommandPalette, PaletteEvent, TEXT_LIMIT};
pub use pane_view::PaneView;
pub use reader::{DaemonInbox, FromDaemon, WAITING_LIMIT, read_daemon};
pub use root_view::{Link, RootView};
pub use sidebar::{Sidebar, SidebarRow, sidebar_rows};
pub use startup::{open_app_window, startup_config, terminal_tab};
pub use tab_bar::TabBar;
pub use terminal_element::TerminalElement;
pub use terminal_grid::{GridCell, GridCursor, TerminalGrid};
pub use terminal_view::{Feed, MAX_CELLS, TerminalView};
pub use workspace_view::{WorkspaceView, panes_on_screen};

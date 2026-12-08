//! GPUI views of the app.

mod command_palette;
#[cfg(test)]
mod fake_daemon;
mod hotkeys;
mod reader;
mod root_view;
mod startup;
mod terminal_element;
mod terminal_grid;
mod terminal_view;

pub use command_palette::{CommandPalette, PaletteEvent, TEXT_LIMIT};
pub use reader::{DaemonInbox, FromDaemon, WAITING_LIMIT, read_daemon};
pub use root_view::RootView;
pub use startup::{open_app_window, startup_config, terminal_tab};
pub use terminal_element::TerminalElement;
pub use terminal_grid::{GridCell, GridCursor, TerminalGrid};
pub use terminal_view::{Feed, MAX_CELLS, TerminalView};

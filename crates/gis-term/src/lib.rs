mod key;
mod mouse;
mod process_cwd;
mod pty;
mod session;
mod terminal;

pub use key::{KeyEncoder, KeyPress};
pub use mouse::{MouseAction, MouseButton, MouseEncoder, MouseEvent};
pub use pty::Pty;
pub use session::{Session, SessionEvent};
pub use terminal::Terminal;

pub use libghostty_vt::{Error, RenderState};
pub use libghostty_vt::{alloc, color, render, screen, style};

#[cfg(test)]
mod tests {
    use libghostty_vt::Terminal;
    use libghostty_vt::fmt::{Format, Formatter};

    #[test]
    fn screen_reads_back_as_plain_text() {
        let mut terminal = Terminal::new(80, 24).unwrap();
        terminal.vt_write(b"hello\r\nworld");
        let mut formatter = Formatter::new(&terminal).unwrap();
        formatter.set_format(Format::Plain).unwrap();
        let bytes = formatter.format_alloc(None).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        let lines: Vec<&str> = text.lines().take(2).collect();
        assert_eq!(lines, ["hello", "world"]);
    }
}

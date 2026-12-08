use std::io::Write;

use libghostty_vt::effect::OnPtyWrite;
use libghostty_vt::error::Error;
use libghostty_vt::fmt::{Extras, Format, Formatter};
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::selection::Selection;

/// One libghostty-vt terminal with a scrollback limit in bytes.
pub struct Terminal {
    inner: libghostty_vt::Terminal<'static>,
}

// SAFETY: a libghostty-vt terminal has no thread affinity: the library starts
// no threads and runs every callback on the calling thread (libghostty-rs book,
// "Threads"). The only effect handler it ever holds is the `PtyWriter` that
// `set_pty_writer` registers, and that signature requires the writer inside to
// be `Send`, so the boxed handler moves with the terminal soundly. Its default
// allocator may be called from any thread. `Terminal` stays `!Sync`, so it
// moves between threads but is never shared.
unsafe impl Send for Terminal {}

/// Where the terminal writes its answers to queries, such as the cursor
/// position report.
struct PtyWriter<W>(W);

impl<W: Write + Send + 'static> OnPtyWrite for PtyWriter<W> {
    fn on_pty_write<'t>(&mut self, _terminal: &'t libghostty_vt::Terminal<'_>, data: &'t [u8]) {
        // The shell is gone when this fails, and the session reports that.
        let _ = self.0.write_all(data);
    }
}

impl Terminal {
    pub fn new(cols: u16, rows: u16, scrollback_limit: usize) -> Result<Self, Error> {
        let mut inner = libghostty_vt::Terminal::new(cols, rows)?;
        inner.set_scrollback_max_bytes(Some(scrollback_limit))?;
        Ok(Self { inner })
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.inner.vt_write(bytes);
    }

    /// Sends the terminal's answers to queries to `writer`, the PTY's input.
    pub fn set_pty_writer(&mut self, writer: impl Write + Send + 'static) -> Result<(), Error> {
        self.inner
            .register_effects(PtyWriter(writer))?
            .with_on_pty_write()?;
        Ok(())
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), Error> {
        self.inner.resize(cols, rows, 0, 0)
    }

    /// The active screen, the alternate one when it is in use, as VT bytes that
    /// bring a fresh terminal of the same size to the same rows, cursor and modes.
    /// The palette is left out, so a mirror keeps the colours of its own theme.
    pub fn screen_bytes(&self) -> Result<Vec<u8>, Error> {
        let rows = u32::from(self.inner.rows()?);
        self.format(
            Point::Active(Coordinate { x: 0, y: 0 }),
            Point::Active(Coordinate {
                x: self.inner.cols()? - 1,
                y: rows - 1,
            }),
            Extras::ALL.difference(Extras::PALETTE),
        )
    }

    /// Bytes of physical memory the terminal's pages hold, both screens
    /// together: libghostty-vt's own resident figure.
    pub fn memory_bytes(&self) -> Result<u64, Error> {
        let usage = self.inner.memory_usage()?;
        Ok(usage.primary.resident_bytes + usage.alternate.resident_bytes)
    }

    pub fn history_len(&self) -> Result<usize, Error> {
        self.inner.scrollback_rows()
    }

    /// Rows `from..from + count` of scrollback, row 0 the oldest, as VT bytes;
    /// the range stops at the newest scrollback row.
    pub fn history_rows(&self, from: usize, count: usize) -> Result<Vec<u8>, Error> {
        let end = from.saturating_add(count).min(self.history_len()?);
        if from >= end {
            return Ok(Vec::new());
        }
        let row = |y: usize| u32::try_from(y).map_err(|_| Error::InvalidValue);
        self.format(
            Point::History(Coordinate {
                x: 0,
                y: row(from)?,
            }),
            Point::History(Coordinate {
                x: self.inner.cols()? - 1,
                y: row(end - 1)?,
            }),
            Extras::NONE,
        )
    }

    fn format(&self, start: Point, end: Point, extras: Extras) -> Result<Vec<u8>, Error> {
        let selection = Selection::new(
            &self.inner,
            self.inner.grid_ref(start)?,
            self.inner.grid_ref(end)?,
            false,
        );
        let mut formatter = Formatter::new(&self.inner)?;
        formatter
            .set_format(Format::Vt)?
            .set_extras(extras)?
            .set_selection(Some(selection))?;
        Ok(formatter.format_alloc(None)?.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::Terminal;
    use libghostty_vt::color::PaletteIndex;
    use libghostty_vt::fmt::{Format, Formatter};
    use libghostty_vt::mode::Mode;
    use libghostty_vt::point::{Coordinate, Point};
    use libghostty_vt::screen::Screen;
    use libghostty_vt::selection::Selection;
    use libghostty_vt::style::StyleColor;

    const LIMIT: usize = 10_485_760;

    fn numbered_lines(count: usize) -> Terminal {
        let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
        for n in 1..=count {
            terminal.write(format!("n{n}\r\n").as_bytes());
        }
        terminal
    }

    fn replay(bytes: &[u8], cols: u16, rows: u16) -> Terminal {
        let mut terminal = Terminal::new(cols, rows, LIMIT).unwrap();
        terminal.write(bytes);
        terminal
    }

    fn visible_lines(terminal: &Terminal) -> Vec<String> {
        let inner = &terminal.inner;
        let cols = inner.cols().unwrap();
        let rows = inner.rows().unwrap();
        let start = inner
            .grid_ref(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap();
        let end = inner
            .grid_ref(Point::Active(Coordinate {
                x: cols - 1,
                y: u32::from(rows - 1),
            }))
            .unwrap();
        let mut formatter = Formatter::new(inner).unwrap();
        formatter
            .set_format(Format::Plain)
            .unwrap()
            .set_trim(true)
            .unwrap()
            .set_selection(Some(Selection::new(inner, start, end, false)))
            .unwrap();
        let text = String::from_utf8(formatter.format_alloc(None).unwrap().to_vec()).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        lines.resize(usize::from(rows), String::new());
        lines
    }

    fn cursor(terminal: &Terminal) -> (u16, u16) {
        (
            terminal.inner.cursor_y().unwrap(),
            terminal.inner.cursor_x().unwrap(),
        )
    }

    #[test]
    fn history_rows_replay_the_oldest_lines() {
        let terminal = numbered_lines(100);
        assert_eq!(terminal.history_len().unwrap(), 77);

        let rows = replay(&terminal.history_rows(0, 3).unwrap(), 80, 24);
        assert_eq!(visible_lines(&rows)[..4], ["n1", "n2", "n3", ""]);
    }

    #[test]
    fn history_rows_stop_at_the_newest_history_row() {
        let terminal = numbered_lines(100);
        let text = String::from_utf8(terminal.history_rows(75, 10).unwrap()).unwrap();
        let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
        assert_eq!(lines, ["n76", "n77"]);
    }

    #[test]
    fn screen_bytes_replay_the_visible_rows_before_and_after_resize() {
        let mut terminal = numbered_lines(100);
        let replayed = replay(&terminal.screen_bytes().unwrap(), 80, 24);
        let expected: Vec<String> = (78..=100)
            .map(|n| format!("n{n}"))
            .chain([String::new()])
            .collect();
        assert_eq!(visible_lines(&terminal), expected);
        assert_eq!(visible_lines(&replayed), expected);
        assert_eq!(replayed.history_len().unwrap(), 0);

        terminal.resize(100, 30).unwrap();
        let bytes = terminal.screen_bytes().unwrap();
        let replayed = replay(&bytes, 100, 30);
        assert_eq!(replayed.screen_bytes().unwrap(), bytes);
    }

    #[test]
    fn screen_bytes_replay_style_cursor_and_modes() {
        let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
        terminal.write(b"\x1b[31mred\x1b[0m\x1b[?2004h\x1b[5;10H");
        let bytes = terminal.screen_bytes().unwrap();
        let replayed = replay(&bytes, 80, 24);
        assert_eq!(visible_lines(&replayed)[0], "red");
        let first_cell = replayed
            .inner
            .grid_ref(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap()
            .style()
            .unwrap();
        assert_eq!(
            first_cell.fg_color,
            StyleColor::Palette(PaletteIndex(1)),
            "replayed text is red"
        );
        assert_eq!(replayed.screen_bytes().unwrap(), bytes);
        assert_eq!(cursor(&terminal), (4, 9));
        assert_eq!(cursor(&replayed), (4, 9));
        assert!(replayed.inner.mode(Mode::BRACKETED_PASTE).unwrap());
    }

    #[test]
    fn screen_bytes_replay_the_alternate_screen() {
        let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
        terminal.write(b"main\r\n\x1b[?1049halt");
        let bytes = terminal.screen_bytes().unwrap();
        let replayed = replay(&bytes, 80, 24);
        assert_eq!(replayed.inner.active_screen().unwrap(), Screen::Alternate);
        assert_eq!(visible_lines(&replayed)[..2], ["", "alt"]);
        assert_eq!(replayed.screen_bytes().unwrap(), bytes);
        assert_eq!(cursor(&replayed), cursor(&terminal));
    }

    #[test]
    fn terminal_moves_to_another_thread_and_back() {
        let terminal = Terminal::new(80, 24, LIMIT).unwrap();
        let terminal = std::thread::spawn(move || {
            let mut terminal = terminal;
            terminal.write(b"hello");
            terminal
        })
        .join()
        .unwrap();
        let bytes = terminal.screen_bytes().unwrap();
        assert!(bytes.windows(5).any(|w| w == b"hello"));
    }
}

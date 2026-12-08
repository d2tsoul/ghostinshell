use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

use libghostty_vt::effect::OnPtyWrite;
use libghostty_vt::error::Error;
use libghostty_vt::fmt::{Extras, Format, Formatter};
use libghostty_vt::mode::Mode;
use libghostty_vt::paste;
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::render::{RenderState, Snapshot};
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

    /// The cursor's cell, column then row, counted from 0 at the top left.
    pub fn cursor(&self) -> Result<(u16, u16), Error> {
        Ok((self.inner.cursor_x()?, self.inner.cursor_y()?))
    }

    /// The libghostty-vt terminal, for the key encoder to read its modes.
    pub(crate) fn vt(&self) -> &libghostty_vt::Terminal<'static> {
        &self.inner
    }

    /// Fills `state` with the visible rows and cursor, in place, and returns
    /// what it now holds.
    pub fn update_render_state<'alloc, 's>(
        &self,
        state: &'s mut RenderState<'alloc>,
    ) -> Result<Snapshot<'alloc, 's>, Error> {
        state.update(&self.inner)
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

    /// The working directory the shell last reported with OSC 7, none when
    /// it has reported none, cleared it, or sent something that names no
    /// absolute path.
    pub fn pwd(&self) -> Option<PathBuf> {
        path_of(self.inner.pwd().ok()?)
    }

    /// The title last set with OSC 0 or 2, none when unset or cleared. It
    /// keeps whole UTF-8 characters and no control character: libghostty-vt
    /// cuts a title at 1,024 bytes, even inside a character, and keeps DEL
    /// and C1 controls.
    pub fn title(&self) -> Option<String> {
        let title: String = self
            .inner
            .title()
            .ok()?
            .utf8_chunks()
            .flat_map(|chunk| chunk.valid().chars())
            .filter(|c| !c.is_control())
            .collect();
        (!title.is_empty()).then_some(title)
    }

    /// Whether the program turned on mouse tracking, in any mode.
    pub fn mouse_tracking(&self) -> bool {
        self.inner.is_mouse_tracking().unwrap_or(false)
    }

    /// Selects the visible cells from `from` to `to`, each column then row
    /// and either first, both included, wrapping as text runs; none clears
    /// the selection. The terminal keeps it: output that moves its rows
    /// moves it along, and the render state marks the cells.
    pub fn select(&mut self, cells: Option<((u16, u16), (u16, u16))>) -> Result<(), Error> {
        let Some((from, to)) = cells else {
            self.inner.set_selection(None)?;
            return Ok(());
        };
        let at = |(col, row): (u16, u16)| {
            self.inner.grid_ref(Point::Active(Coordinate {
                x: col,
                y: u32::from(row),
            }))
        };
        let selection = Selection::new(&self.inner, at(from)?, at(to)?, false);
        self.inner.set_selection(Some(selection))?;
        Ok(())
    }

    pub fn has_selection(&self) -> bool {
        matches!(self.inner.selection(), Ok(Some(_)))
    }

    /// The selected text as Ghostty copies it: plain, lines that wrapped
    /// joined, blanks at the end of each line trimmed, and a wide character
    /// whole when either half is selected. Empty with no selection.
    pub fn selection_text(&self) -> Result<String, Error> {
        let Some(selection) = self.inner.selection()? else {
            return Ok(String::new());
        };
        let mut formatter = Formatter::new(&self.inner)?;
        formatter
            .set_format(Format::Plain)?
            .set_unwrap(true)?
            .set_trim(true)?
            .set_selection(Some(selection))?;
        let bytes = formatter.format_alloc(None)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// `text` as a paste sends it, by libghostty-vt's rule, which it
    /// applies to `text` in place: bracketed with `ESC[200~` and `ESC[201~`
    /// when the program turned on mode 2004, an end marker inside made
    /// harmless; otherwise each LF a CR. NUL, BS, ENQ, EOT, ESC, DEL and
    /// ctrl C, O, Q, R, S, U, V, W, Z and backslash become spaces either way.
    pub fn encode_paste(&self, text: &mut [u8]) -> Result<Vec<u8>, Error> {
        let bracketed = self.inner.mode(Mode::BRACKETED_PASTE)?;
        let mut out = vec![0; text.len() + 12];
        let len = paste::encode(text, bracketed, &mut out)?;
        out.truncate(len);
        Ok(out)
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

/// The path a reported working directory names: a `file://` URL's path with
/// its host dropped and its escapes decoded, or an absolute path as it is, as
/// OSC 9;9 and OSC 1337 send it. A path is bytes, so it need not be UTF-8.
fn path_of(reported: &[u8]) -> Option<PathBuf> {
    let path = match reported.split_at_checked(7) {
        Some((scheme, url)) if scheme.eq_ignore_ascii_case(b"file://") => {
            let host_end = url.iter().position(|&b| b == b'/')?;
            percent_decode(&url[host_end..])
        }
        _ => reported.to_vec(),
    };
    (path.starts_with(b"/") && !path.contains(&0)).then(|| PathBuf::from(OsString::from_vec(path)))
}

/// Decodes each `%` and two hex digits; a `%` without them stays as it is.
fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    let hex = |b: u8| char::from(b).to_digit(16);
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some((&byte, after)) = rest.split_first() {
        if let [b'%', high, low, ..] = *rest
            && let (Some(high), Some(low)) = (hex(high), hex(low))
        {
            decoded.push((high * 16 + low) as u8);
            rest = &rest[3..];
        } else {
            decoded.push(byte);
            rest = after;
        }
    }
    decoded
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
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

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
    fn pwd_is_the_path_of_the_last_osc_7() {
        let cases: &[(&[u8], Option<&[u8]>)] = &[
            (b"file://localhost/tmp/gis%20osc", Some(b"/tmp/gis osc")),
            (b"file:///tmp/no-host", Some(b"/tmp/no-host")),
            (b"FILE://Host/tmp/upper", Some(b"/tmp/upper")),
            (b"file://h/a%2fb%2F", Some(b"/a/b/")),
            (b"file://h/tmp/100%", Some(b"/tmp/100%")),
            (b"file://h/tmp/%4", Some(b"/tmp/%4")),
            (b"file://h/tmp/%zz%+f", Some(b"/tmp/%zz%+f")),
            (b"file://h/tmp/a#b?c", Some(b"/tmp/a#b?c")),
            (b"file://h/tmp/caf%FF", Some(b"/tmp/caf\xff")),
            (b"file://h/tmp/caf\xc3\xa9", Some(b"/tmp/caf\xc3\xa9")),
            (b"/bare/path%20kept", Some(b"/bare/path%20kept")),
            (b"file://h/tmp/nul%00", None),
            (b"file://localhost", None),
            (b"file:/tmp", None),
            (b"kitty-shell-cwd://h/tmp", None),
            (b"http://h/tmp", None),
            (b"relative/path", None),
        ];
        for &(reported, expected) in cases {
            let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
            terminal.write(&[b"\x1b]7;", reported, b"\x07"].concat());
            let expected = expected.map(|path| PathBuf::from(OsStr::from_bytes(path)));
            assert_eq!(
                terminal.pwd(),
                expected,
                "{:?}",
                String::from_utf8_lossy(reported)
            );
        }
    }

    #[test]
    fn pwd_is_none_until_reported_and_after_an_empty_osc_7() {
        let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
        assert_eq!(terminal.pwd(), None);
        terminal.write(b"\x1b]7;file://h/tmp\x1b\\");
        assert_eq!(terminal.pwd().as_deref(), Some(Path::new("/tmp")));
        terminal.write(b"\x1b]7;\x07");
        assert_eq!(terminal.pwd(), None);
    }

    fn title_after(terminal: &mut Terminal, title: &str) -> Option<String> {
        terminal.write(format!("\x1b]2;{title}\x07").as_bytes());
        terminal.title()
    }

    #[test]
    fn criterion_2_title_is_the_last_osc_0_or_2_in_whole_characters_without_controls() {
        let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
        assert_eq!(terminal.title(), None);
        terminal.write(b"\x1b]2;build logs\x07");
        assert_eq!(terminal.title().as_deref(), Some("build logs"));
        terminal.write(b"\x1b]0;vim\x07");
        assert_eq!(terminal.title().as_deref(), Some("vim"));
        assert_eq!(
            title_after(&mut terminal, "a\u{7f}b\u{85}c").as_deref(),
            Some("abc")
        );

        let euros = title_after(&mut terminal, &"€".repeat(500));
        assert_eq!(euros, Some("€".repeat(341)));
        let huge = "x".repeat(1 << 20);
        assert_eq!(title_after(&mut terminal, &huge), euros);
    }

    #[test]
    fn title_of_only_controls_or_cleared_is_none() {
        let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
        assert_eq!(title_after(&mut terminal, "\u{7f}\u{85}\u{9b}"), None);
        assert_eq!(title_after(&mut terminal, "vim").as_deref(), Some("vim"));
        assert_eq!(title_after(&mut terminal, ""), None);
    }

    fn selected(terminal: &mut Terminal, from: (u16, u16), to: (u16, u16)) -> String {
        terminal.select(Some((from, to))).unwrap();
        terminal.selection_text().unwrap()
    }

    #[test]
    fn criterion_2_selection_text_is_plain_unwrapped_and_trimmed() {
        let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
        terminal.write(b"hello world\r\nsecond");
        assert_eq!(selected(&mut terminal, (0, 0), (4, 0)), "hello");
        assert!(terminal.has_selection());
        assert_eq!(selected(&mut terminal, (6, 0), (5, 1)), "world\nsecond");
        assert_eq!(selected(&mut terminal, (5, 1), (6, 0)), "world\nsecond");
        assert_eq!(selected(&mut terminal, (6, 0), (40, 0)), "world");
        terminal.select(None).unwrap();
        assert!(!terminal.has_selection());
        assert_eq!(terminal.selection_text().unwrap(), "");

        let mut wrapped = Terminal::new(80, 24, LIMIT).unwrap();
        wrapped.write(&[b'x'; 85]);
        assert_eq!(selected(&mut wrapped, (70, 0), (4, 1)), "x".repeat(15));
    }

    #[test]
    fn half_of_a_wide_character_selects_all_of_it() {
        let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
        terminal.write("a日本b".as_bytes());
        assert_eq!(selected(&mut terminal, (1, 0), (2, 0)), "日");
        assert_eq!(selected(&mut terminal, (2, 0), (3, 0)), "日本");
    }

    fn pasted(terminal: &Terminal, text: &[u8]) -> Vec<u8> {
        terminal.encode_paste(&mut text.to_vec()).unwrap()
    }

    #[test]
    fn criterion_3_a_paste_is_bracketed_when_asked_and_cannot_end_the_bracket() {
        let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
        assert_eq!(pasted(&terminal, b"ls\n"), b"ls\r");
        terminal.write(b"\x1b[?2004h");
        assert_eq!(pasted(&terminal, b"ls\n"), b"\x1b[200~ls\n\x1b[201~");
        assert_eq!(
            pasted(&terminal, b"x\x1b[201~y\x03"),
            b"\x1b[200~x [201~y \x1b[201~"
        );
        assert_eq!(pasted(&terminal, b""), b"\x1b[200~\x1b[201~");
    }

    /// The C0 bytes and DEL a paste turns into spaces, bracketed or not;
    /// every other C0 byte passes.
    const UNSAFE: &[u8] = b"\x00\x08\x05\x04\x1b\x7f\x03\x1c\x15\x1a\x11\x13\x17\x16\x12\x0f";

    #[test]
    fn a_paste_turns_keys_the_user_did_not_type_into_spaces() {
        let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
        for bracketed in [false, true] {
            for byte in (0..0x20).chain([0x7f]) {
                let sent = pasted(&terminal, &[b'a', byte, b'b']);
                let body = if bracketed {
                    &sent[6..sent.len() - 6]
                } else {
                    &sent[..]
                };
                let expected = match byte {
                    _ if UNSAFE.contains(&byte) => b' ',
                    b'\n' if !bracketed => b'\r',
                    _ => byte,
                };
                assert_eq!(body, [b'a', expected, b'b'], "{byte:#04x}, {bracketed}");
            }
            terminal.write(b"\x1b[?2004h");
        }
        let c1 = "a\u{9b}b".as_bytes();
        assert_eq!(pasted(&terminal, c1)[6..10], *c1, "C1 inside UTF-8 passes");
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

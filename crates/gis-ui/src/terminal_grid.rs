use gis_config::{Rgb, Theme};
use gis_term::alloc::Allocator;
use gis_term::color::{PaletteIndex, Rgb as VtRgb};
use gis_term::render::{CellIterator, Dirty, RowIterator};
use gis_term::screen::{CellContentTag, CellWide};
use gis_term::style::{StyleColor, Underline};
use gis_term::{RenderState, Terminal};

/// How one cell is drawn: its colours after inverse, and its attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridCell {
    pub fg: Rgb,
    pub bg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub faint: bool,
    /// The cell's text as a byte range of its row's text. Empty for the
    /// second half of a wide character, which draws nothing of its own.
    start: u32,
    len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridCursor {
    pub row: u16,
    pub col: u16,
    pub color: Rgb,
}

/// The visible cells of a terminal as the view paints them. Every buffer,
/// the render state's included, is kept and reused from one update to the
/// next; only a change of size, or a row first holding styled cells or
/// long graphemes, makes them grow. The render state and its iterators
/// allocate through Rust's global allocator, so a test can count them.
pub struct TerminalGrid {
    state: RenderState<'static>,
    row_iter: RowIterator<'static>,
    cell_iter: CellIterator<'static>,
    cols: u16,
    rows: u16,
    cells: Vec<GridCell>,
    text: Vec<String>,
    grapheme: String,
    /// Each row's selected columns, first and last; none where nothing on
    /// the row is selected.
    selected: Vec<Option<(u16, u16)>>,
    cursor: Option<GridCursor>,
    redraw_all: bool,
}

impl TerminalGrid {
    pub fn new() -> Result<TerminalGrid, gis_term::Error> {
        Ok(TerminalGrid {
            state: RenderState::new_in(&Allocator::GLOBAL)?,
            row_iter: RowIterator::new_in(&Allocator::GLOBAL)?,
            cell_iter: CellIterator::new_in(&Allocator::GLOBAL)?,
            cols: 0,
            rows: 0,
            cells: Vec::new(),
            text: Vec::new(),
            grapheme: String::new(),
            selected: Vec::new(),
            cursor: None,
            redraw_all: true,
        })
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn cursor(&self) -> Option<GridCursor> {
        self.cursor
    }

    /// The cell at `row`, `col`, counted from 0 at the top left.
    pub fn cell(&self, row: u16, col: u16) -> &GridCell {
        &self.cells[usize::from(row) * usize::from(self.cols) + usize::from(col)]
    }

    /// The text of the cell at `row`, `col`: a space for a blank cell.
    pub fn text(&self, row: u16, col: u16) -> &str {
        let cell = self.cell(row, col);
        &self.text[usize::from(row)][cell.start as usize..(cell.start + cell.len) as usize]
    }

    /// The text of the cells `from..to` of `row`, which lie together.
    pub fn span(&self, row: u16, from: u16, to: u16) -> &str {
        let first = self.cell(row, from);
        let last = self.cell(row, to - 1);
        &self.text[usize::from(row)][first.start as usize..(last.start + last.len) as usize]
    }

    /// Whether the cell at `row`, `col` is in the terminal's selection.
    pub fn is_selected(&self, row: u16, col: u16) -> bool {
        self.selected[usize::from(row)].is_some_and(|(first, last)| (first..=last).contains(&col))
    }

    /// A whole row as text, blank cells as spaces.
    pub fn row_text(&self, row: u16) -> &str {
        &self.text[usize::from(row)]
    }

    /// Makes the next update read every row: the terminal was replaced.
    pub fn redraw_all(&mut self) {
        self.redraw_all = true;
    }

    /// Reads the rows that changed and the cursor from `terminal`.
    pub fn update(&mut self, terminal: &Terminal, theme: &Theme) -> Result<(), gis_term::Error> {
        let snapshot = terminal.update_render_state(&mut self.state)?;
        let (cols, rows) = (snapshot.cols()?, snapshot.rows()?);
        if (cols, rows) != (self.cols, self.rows) {
            self.cols = cols;
            self.rows = rows;
            let blank = GridCell::blank(theme);
            self.cells.clear();
            self.cells
                .resize(usize::from(cols) * usize::from(rows), blank);
            self.text.resize_with(usize::from(rows), String::new);
            self.selected.resize(usize::from(rows), None);
            for text in &mut self.text {
                text.clear();
                text.reserve(usize::from(cols) * 4);
            }
            self.redraw_all = true;
        }
        let all = self.redraw_all || snapshot.dirty()? == Dirty::Full;
        let palette = snapshot.colors()?.palette;
        let colour = |colour: StyleColor, default: Rgb| match colour {
            StyleColor::None => default,
            StyleColor::Palette(index) => palette_colour(theme, &palette, index),
            StyleColor::Rgb(rgb) => rgb_of(rgb),
        };

        let mut row_iteration = self.row_iter.update(&snapshot)?;
        let mut y = 0;
        while let Some(row) = row_iteration.next() {
            if y >= rows {
                break;
            }
            // A selection changes no row's dirty mark, so every row's is read.
            self.selected[usize::from(y)] = row
                .selection()?
                .map(|selection| (selection.start_x, selection.end_x));
            if all || row.dirty()? {
                let text = &mut self.text[usize::from(y)];
                text.clear();
                let line =
                    &mut self.cells[usize::from(y) * usize::from(cols)..][..usize::from(cols)];
                let mut cell_iteration = self.cell_iter.update(row)?;
                let mut x: usize = 0;
                while let Some(cell) = cell_iteration.next() {
                    let Some(slot) = line.get_mut(x) else {
                        break;
                    };
                    let style = cell.style()?;
                    let raw = cell.raw_cell()?;
                    let start = text.len();
                    if raw.wide()? != CellWide::SpacerTail {
                        if style.invisible || cell.graphemes_len()? == 0 {
                            text.push(' ');
                        } else {
                            cell.graphemes_utf8(&mut self.grapheme)?;
                            text.push_str(&self.grapheme);
                        }
                    }
                    let fg = colour(style.fg_color, theme.foreground);
                    let bg = match style.bg_color {
                        StyleColor::None => match raw.content_tag()? {
                            CellContentTag::BgColorPalette => {
                                palette_colour(theme, &palette, raw.bg_color_palette()?)
                            }
                            CellContentTag::BgColorRgb => rgb_of(raw.bg_color_rgb()?),
                            _ => theme.background,
                        },
                        set => colour(set, theme.background),
                    };
                    let (fg, bg) = if style.inverse { (bg, fg) } else { (fg, bg) };
                    *slot = GridCell {
                        fg,
                        bg,
                        bold: style.bold,
                        italic: style.italic,
                        underline: style.underline != Underline::None,
                        strikethrough: style.strikethrough,
                        faint: style.faint,
                        start: start as u32,
                        len: (text.len() - start) as u32,
                    };
                    x += 1;
                }
                let end = text.len() as u32;
                for slot in line.iter_mut().skip(x) {
                    *slot = GridCell {
                        start: end,
                        ..GridCell::blank(theme)
                    };
                }
                row.set_dirty(false)?;
            }
            y += 1;
        }

        let cursor = snapshot.cursor()?;
        let cursor_colour = snapshot.cursor_color()?.map(rgb_of);
        self.cursor = cursor
            .viewport
            .filter(|at| cursor.visible && at.y < rows && at.x < cols)
            .map(|at| GridCursor {
                row: at.y,
                col: at.x,
                color: cursor_colour.unwrap_or(theme.cursor),
            });
        snapshot.clean()?;
        self.redraw_all = false;
        Ok(())
    }
}

impl GridCell {
    fn blank(theme: &Theme) -> GridCell {
        GridCell {
            fg: theme.foreground,
            bg: theme.background,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            faint: false,
            start: 0,
            len: 0,
        }
    }

    /// Whether two cells can be drawn as one run of text.
    pub fn same_look(&self, other: &GridCell) -> bool {
        (
            self.fg,
            self.bold,
            self.italic,
            self.underline,
            self.strikethrough,
            self.faint,
        ) == (
            other.fg,
            other.bold,
            other.italic,
            other.underline,
            other.strikethrough,
            other.faint,
        )
    }

    /// Whether the cell has text to draw: false only for the second half of
    /// a wide character.
    pub fn has_text(&self) -> bool {
        self.len > 0
    }
}

/// The theme's colour for the 16 named colours, the terminal's own palette
/// for the 240 above them.
fn palette_colour(theme: &Theme, palette: &[VtRgb; 256], index: PaletteIndex) -> Rgb {
    let index = usize::from(index.0);
    theme
        .ansi
        .get(index)
        .copied()
        .unwrap_or_else(|| rgb_of(palette[index]))
}

fn rgb_of(rgb: VtRgb) -> Rgb {
    Rgb(rgb.r, rgb.g, rgb.b)
}

#[cfg(test)]
mod tests {
    use gis_config::Theme;
    use gis_term::Terminal;

    use super::TerminalGrid;

    #[test]
    fn colours_styles_and_cursor_come_from_the_theme() {
        let theme = Theme::twilight();
        let mut mirror = Terminal::new(80, 24, 0).unwrap();
        mirror.write(b"\x1b[31mR\x1b[0;1;4mB\x1b[0;7mI\x1b[5;10H");
        let mut grid = TerminalGrid::new().unwrap();
        grid.update(&mirror, &theme).unwrap();

        assert_eq!((grid.cols(), grid.rows()), (80, 24));
        assert_eq!(grid.text(0, 0), "R");
        assert_eq!(grid.cell(0, 0).fg, theme.ansi[1]);

        let b = grid.cell(0, 1);
        assert_eq!(grid.text(0, 1), "B");
        assert!(b.bold && b.underline, "{b:?}");

        let i = grid.cell(0, 2);
        assert_eq!(grid.text(0, 2), "I");
        assert_eq!((i.fg, i.bg), (theme.background, theme.foreground));

        let blank = grid.cell(10, 40);
        assert_eq!(grid.text(10, 40), " ");
        assert_eq!(blank.bg, theme.background);

        let cursor = grid.cursor().expect("a visible cursor");
        assert_eq!((cursor.row, cursor.col, cursor.color), (4, 9, theme.cursor));

        mirror.write(b"\x1b[?25l");
        grid.update(&mirror, &theme).unwrap();
        assert_eq!(grid.cursor(), None);
    }

    #[test]
    fn the_selection_is_read_on_every_update_whatever_is_dirty() {
        let theme = Theme::twilight();
        let mut mirror = Terminal::new(80, 24, 0).unwrap();
        mirror.write(b"hello world\r\nsecond");
        let mut grid = TerminalGrid::new().unwrap();
        grid.update(&mirror, &theme).unwrap();
        assert!(!grid.is_selected(0, 0));

        mirror.select(Some(((6, 0), (2, 1)))).unwrap();
        grid.update(&mirror, &theme).unwrap();
        let row = |row| {
            (0..80)
                .filter(|&col| grid.is_selected(row, col))
                .collect::<Vec<u16>>()
        };
        assert_eq!(row(0), (6..80).collect::<Vec<u16>>());
        assert_eq!(row(1), [0, 1, 2]);
        assert_eq!(row(2), [] as [u16; 0]);

        mirror.select(None).unwrap();
        grid.update(&mirror, &theme).unwrap();
        assert!((0..24).all(|row| row_clear(&grid, row)));
    }

    fn row_clear(grid: &TerminalGrid, row: u16) -> bool {
        (0..grid.cols()).all(|col| !grid.is_selected(row, col))
    }
}

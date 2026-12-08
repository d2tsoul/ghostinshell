use std::mem;

use gis_config::Rgb;
use gpui_kit::{
    App, Bounds, DispatchPhase, Element, ElementId, ElementInputHandler, Entity, Font, FontStyle,
    FontWeight, GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Rgba, ShapedLine, SharedString,
    Size, StrikethroughStyle, Style, TextAlign, TextRun, TextSystem, UnderlineStyle, Window, fill,
    point, px, relative, size,
};

use crate::background_image::BackgroundImage;
use crate::terminal_grid::GridCell;
use crate::terminal_view::TerminalView;

/// Paints the rows a `TerminalView` shows into all the space it is given,
/// with GPUI's text system and glyph atlas: its share of the background
/// picture, or with none the theme's background, then cell backgrounds, selected cells on the theme's `selection`, the cursor, the
/// text, then the input method's marked text at the cursor, underlined.
/// Scrolled back, the rows fetched from the scrollback come first and the
/// live grid's follow, the cursor with its row. It tells the view where it
/// is and how many cells fit before it reads the grid, and registers the
/// view as the window's input handler. A mouse button pressed over it goes
/// to the view; every move and release in the window does too, so the
/// view follows a drag that began in it wherever the pointer goes.
pub struct TerminalElement {
    view: Entity<TerminalView>,
}

/// What one frame paints, built in prepaint. The view keeps the buffers
/// between frames so they are reused.
#[derive(Default)]
pub struct PaintBuffers {
    background: Hsla,
    cell_height: Pixels,
    quads: Vec<(Bounds<Pixels>, Hsla)>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    /// The marked text's background, painted over the grid's text, and
    /// the marked text on it.
    marked: Option<(Bounds<Pixels>, ShapedLine)>,
}

impl TerminalElement {
    pub fn new(view: Entity<TerminalView>) -> TerminalElement {
        TerminalElement { view }
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = (PaintBuffers, Hitbox);

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> (PaintBuffers, Hitbox) {
        let (font, font_size) = {
            let view = self.view.read(cx);
            (view.font().clone(), view.font_size())
        };
        let cell = cell_size(cx.text_system(), &font, font_size);
        let cols = cells_in(bounds.size.width, cell.width);
        let rows = cells_in(bounds.size.height, cell.height);
        let mut buffers = self.view.update(cx, |view, _| {
            view.fit(bounds.origin, cell, cols, rows);
            mem::take(view.paint_buffers())
        });
        buffers.quads.clear();
        buffers.lines.clear();
        let view = self.view.read(cx);
        let theme = &view.config().theme;
        buffers.background = hsla(theme.background);
        buffers.cell_height = cell.height;
        if view.is_sized() {
            let shown = view.shown();
            let cursor = shown.cursor();
            let at = |row: u16, col: u16| {
                bounds.origin + point(cell.width * f32::from(col), cell.height * f32::from(row))
            };
            let cols = shown.cols();
            for row in 0..shown.rows() {
                let (grid, from) = shown.row(row);
                let bg_at = |col: u16| {
                    if grid.is_selected(from, col) {
                        theme.selection
                    } else {
                        grid.cell(from, col).bg
                    }
                };
                let mut col = 0;
                while col < cols {
                    let bg = bg_at(col);
                    let start = col;
                    while col < cols && bg_at(col) == bg {
                        col += 1;
                    }
                    if bg != theme.background {
                        let width = cell.width * f32::from(col - start);
                        buffers.quads.push((
                            Bounds::new(at(row, start), size(width, cell.height)),
                            hsla(bg),
                        ));
                    }
                }
            }
            if let Some(cursor) = cursor {
                buffers.quads.push((
                    Bounds::new(at(cursor.row, cursor.col), cell),
                    hsla(cursor.color),
                ));
            }
            let look = |row: u16, col: u16| {
                let (grid, from) = shown.row(row);
                let mut cell = *grid.cell(from, col);
                if grid.is_selected(from, col) {
                    cell.fg = theme.selection_foreground;
                }
                if cursor.is_some_and(|c| (c.row, c.col) == (row, col)) {
                    cell.fg = theme.cursor_text;
                }
                cell
            };
            let text_system = window.text_system();
            for row in 0..shown.rows() {
                let (grid, from) = shown.row(row);
                let mut col = 0;
                while col < cols {
                    let first = look(row, col);
                    let start = col;
                    col += 1;
                    if !first.has_text() {
                        continue;
                    }
                    while col < cols && {
                        let next = look(row, col);
                        next.has_text() && next.same_look(&first)
                    } {
                        col += 1;
                    }
                    let text = grid.span(from, start, col);
                    if text.trim_start().is_empty() && !first.underline && !first.strikethrough {
                        continue;
                    }
                    let run = text_run(&first, &font, text.len());
                    let line = text_system.shape_line(
                        SharedString::from(text.to_owned()),
                        font_size,
                        &[run],
                        None,
                    );
                    buffers.lines.push((at(row, start), line));
                }
            }
        }
        buffers.marked = (!view.marked().is_empty()).then(|| {
            let (col, row) = view.cursor();
            let origin =
                bounds.origin + point(cell.width * f32::from(col), cell.height * f32::from(row));
            let color = hsla(theme.foreground);
            let run = TextRun {
                len: view.marked().len(),
                font: font.clone(),
                color,
                background_color: None,
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(color),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let line =
                window
                    .text_system()
                    .shape_line(view.marked().clone(), font_size, &[run], None);
            (Bounds::new(origin, size(line.width, cell.height)), line)
        });
        (
            buffers,
            window.insert_hitbox(bounds, HitboxBehavior::Normal),
        )
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        (buffers, hitbox): &mut (PaintBuffers, Hitbox),
        window: &mut Window,
        cx: &mut App,
    ) {
        // The listeners hold the view weakly: one dropped since this frame
        // gets nothing.
        let (view, over) = (self.view.downgrade(), hitbox.clone());
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && over.is_hovered(window) {
                let _ = view.update(cx, |view, cx| view.mouse_down(event, cx));
            }
        });
        let (view, over) = (self.view.downgrade(), hitbox.clone());
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                let hovered = over.is_hovered(window);
                let _ = view.update(cx, |view, cx| view.mouse_moved(event, hovered, cx));
            }
        });
        let view = self.view.downgrade();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble {
                let _ = view.update(cx, |view, cx| view.mouse_up(event, cx));
            }
        });
        if let Some(focus) = self.view.read(cx).focus_handle() {
            window.handle_input(
                focus,
                ElementInputHandler::new(bounds, self.view.clone()),
                cx,
            );
        }
        if !BackgroundImage::paint_share(bounds, window, cx) {
            window.paint_quad(fill(bounds, buffers.background));
        }
        for (quad, colour) in &buffers.quads {
            window.paint_quad(fill(*quad, *colour));
        }
        for (origin, line) in &buffers.lines {
            // A glyph that cannot be drawn is left out; the rest of the line still is.
            let _ = line.paint(
                *origin,
                buffers.cell_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
        if let Some((under, line)) = &buffers.marked {
            window.paint_quad(fill(*under, buffers.background));
            let _ = line.paint(
                under.origin,
                buffers.cell_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
        let buffers = mem::take(buffers);
        self.view
            .update(cx, |view, _| *view.paint_buffers() = buffers);
    }
}

/// The size of one cell in `font`: the advance of `m` by the font's ascent
/// and descent, rounded up to whole pixels.
pub(crate) fn cell_size(text_system: &TextSystem, font: &Font, font_size: Pixels) -> Size<Pixels> {
    let id = text_system.resolve_font(font);
    let width = text_system
        .advance(id, font_size, 'm')
        .map(|advance| advance.width)
        .unwrap_or(font_size * 0.6);
    let height = (text_system.ascent(id, font_size) - text_system.descent(id, font_size)).ceil();
    size(width, height)
}

/// How many whole cells of `cell` fit in `length`; 0 for no room.
fn cells_in(length: Pixels, cell: Pixels) -> u16 {
    let fit = (length / cell).floor();
    if fit >= 1.0 { fit as u16 } else { 0 }
}

fn text_run(cell: &GridCell, font: &Font, len: usize) -> TextRun {
    let color = if cell.faint {
        hsla(cell.fg).opacity(0.5)
    } else {
        hsla(cell.fg)
    };
    TextRun {
        len,
        font: Font {
            weight: if cell.bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            },
            style: if cell.italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
            ..font.clone()
        },
        color,
        background_color: None,
        underline: cell.underline.then_some(UnderlineStyle {
            thickness: px(1.),
            color: Some(color),
            wavy: false,
        }),
        strikethrough: cell.strikethrough.then_some(StrikethroughStyle {
            thickness: px(1.),
            color: Some(color),
        }),
    }
}

pub(crate) fn hsla(rgb: Rgb) -> Hsla {
    Rgba {
        r: f32::from(rgb.0) / 255.,
        g: f32::from(rgb.1) / 255.,
        b: f32::from(rgb.2) / 255.,
        a: 1.,
    }
    .into()
}

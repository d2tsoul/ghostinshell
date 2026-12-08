use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gis_config::Config;
use gis_core::tree::TabId;
use gis_proto::{ClientMessage, Frame};
use gis_term::{
    KeyEncoder, KeyPress, MouseAction, MouseButton, MouseEncoder, MouseEvent, Terminal,
};
use gpui_kit::{
    App, Bounds, ClipboardItem, Context, EntityInputHandler, FocusHandle, Font, IntoElement,
    KeyDownEvent, Modifiers, MouseDownEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection,
    Pixels, Point, Render, ScrollEvent, SharedString, Size, UTF16Selection, Window, div, font,
    point, prelude::*, px,
};

use crate::root_view::{Asked, Link};
use crate::terminal_element::{PaintBuffers, TerminalElement, cell_size};
use crate::terminal_grid::{GridCursor, TerminalGrid};

/// The most cells the view asks `gisd` for, each way. *First value.*
pub const MAX_CELLS: u16 = 1000;

/// The most bytes of text one paste sends; a larger clipboard sends
/// nothing. `gisd` holds at most 4 MiB of typed input waiting for a shell,
/// and drops what comes past that. *First value.*
pub const PASTE_LIMIT: usize = 1 << 20;

/// How long a write to `gisd` may wait on the UI thread before the view
/// gives up on the connection. *First value.*
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// The view's key context, where the app's window gives the terminal the
/// keys gpui-base's `Root` binds.
pub(crate) const KEY_CONTEXT: &str = "Terminal";

/// The mirror's size until the view is laid out; nothing is sent at it.
const UNSIZED: (u16, u16) = (80, 24);

/// Bytes for the mirror, from the reader.
pub enum Feed<'a> {
    /// The tab's whole visible screen: the mirror starts afresh from it.
    Screen(&'a [u8]),
    Output(&'a [u8]),
    /// The answer to the view's `rows` request `id`: `count` rows of
    /// scrollback from row `from`, of the `history` the tab held.
    Rows {
        id: u64,
        from: u64,
        count: u64,
        history: u64,
        bytes: &'a [u8],
    },
}

/// One terminal tab of `gisd`, mirrored: the visible screen and no
/// scrollback, at the size the view was laid out at. It sends `attach` once
/// it knows its size, `resize` when the size changes, and each key and each
/// text the input method commits as one input frame, encoded in the
/// mirror's modes. The wheel scrolls it back through the scrollback only
/// `gisd` holds, fetched with `rows` as it moves; a key it sends returns it
/// to the live screen. While the program tracks the mouse, buttons, motion
/// and the wheel go to it as reports instead, and with shift held a drag
/// selects; otherwise a left drag on the live screen selects. Dropped, it
/// sends `detach` if it attached.
pub struct TerminalView {
    tab: TabId,
    link: Rc<Link>,
    config: Config,
    font: Font,
    mirror: Terminal,
    grid: TerminalGrid,
    /// The size last sent to `gisd`; none before the first layout.
    sent: Option<(u16, u16)>,
    paint: PaintBuffers,
    focus: FocusHandle,
    /// Whether the view was drawn: its first draw takes focus when nothing
    /// has it.
    drawn: bool,
    encoder: KeyEncoder,
    /// The input frame, reused for every key and commit.
    input: Frame,
    /// What the input method is composing, drawn at the cursor and sent
    /// only once committed; empty when it composes nothing.
    marked: SharedString,
    scroll: Scroll,
    /// Wheel movement not yet a whole row, in pixels; up is positive.
    wheel: Pixels,
    /// The id of the one `rows` request in flight, if any; none while live.
    asked: Option<u64>,
    /// `gisd` answered that the tab holds no scrollback, and no output has
    /// come since: the wheel asks nothing.
    no_scrollback: bool,
    mouse: MouseEncoder,
    /// The element's top left corner in the window and the size of a cell,
    /// from the last layout; none before it.
    placed: Option<(Point<Pixels>, Size<Pixels>)>,
    /// What the button pressed over the view does until it is released.
    drag: Option<Drag>,
}

/// A drag that began in the view. It goes on wherever the pointer goes,
/// until the button is released.
#[derive(Clone, Copy)]
enum Drag {
    /// Selecting, from the cell the left button was pressed on.
    Select { from: (u16, u16) },
    /// Reporting to the program, with the button held.
    Report(MouseButton),
}

/// Where the view is in its tab's scrollback.
enum Scroll {
    /// The mirror's screen, read on every draw.
    Live,
    /// Scrolled back: from the first answer on, the live rows shown stay as
    /// they were then, while output goes on into the mirror.
    Back(Back),
}

struct Back {
    /// The rows of scrollback the first answer of this time back gave, or
    /// the latest that brought fewer rows than asked; rows are counted from
    /// the oldest, so this anchors every request. None until the first
    /// answer, while the live rows are still read.
    history: Option<u64>,
    /// How many rows above the live screen's top row the top row shown is.
    offset: u64,
    /// The rows the latest answer brought; none before it.
    fetched: Option<Fetched>,
}

/// The rows of one `rows` answer, written into a terminal the view's size,
/// the first at its top: at most as many rows as the view shows.
struct Fetched {
    offset: u64,
    terminal: Terminal,
    grid: TerminalGrid,
}

/// The rows the view shows, top to bottom: `above` fetched rows, then the
/// live grid's rows from its top.
pub(crate) struct Shown<'a> {
    live: &'a TerminalGrid,
    fetched: Option<&'a TerminalGrid>,
    above: u16,
}

impl TerminalView {
    /// `link` is the connection the view writes to; it reads nothing from it.
    pub fn new(
        tab: TabId,
        link: Rc<Link>,
        config: Config,
        cx: &mut App,
    ) -> Result<TerminalView, gis_term::Error> {
        Ok(TerminalView {
            tab,
            link,
            font: font(config.font_family.clone()),
            mirror: Terminal::new(UNSIZED.0, UNSIZED.1, 0)?,
            grid: TerminalGrid::new()?,
            config,
            sent: None,
            paint: PaintBuffers::default(),
            focus: cx.focus_handle(),
            drawn: false,
            encoder: KeyEncoder::new()?,
            input: Frame {
                tab: tab.0,
                bytes: Vec::new(),
            },
            marked: SharedString::default(),
            scroll: Scroll::Live,
            wheel: px(0.),
            asked: None,
            no_scrollback: false,
            mouse: MouseEncoder::new()?,
            placed: None,
            drag: None,
        })
    }

    pub fn tab(&self) -> TabId {
        self.tab
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn grid(&self) -> &TerminalGrid {
        &self.grid
    }

    /// Rows of scrollback the mirror holds: always 0.
    pub fn history_len(&self) -> Result<usize, gis_term::Error> {
        self.mirror.history_len()
    }

    pub fn feed(&mut self, feed: Feed<'_>, cx: &mut Context<Self>) {
        if let Feed::Screen(_) | Feed::Output(_) = feed {
            self.no_scrollback = false;
        }
        match feed {
            Feed::Screen(bytes) => {
                self.go_live();
                let (cols, rows) = self.sent.unwrap_or(UNSIZED);
                match Terminal::new(cols, rows, 0) {
                    Ok(mirror) => {
                        self.mirror = mirror;
                        self.grid.redraw_all();
                    }
                    Err(err) => eprintln!("ghostinshell: cannot remake tab {}: {err}", self.tab.0),
                }
                self.mirror.write(bytes);
            }
            Feed::Output(bytes) => {
                self.clear_selection();
                self.mirror.write(bytes);
            }
            Feed::Rows {
                id,
                from,
                count,
                history,
                bytes,
            } => self.answered(id, from, count, history, bytes),
        }
        cx.notify();
    }

    /// The rows the view shows.
    pub(crate) fn shown(&self) -> Shown<'_> {
        let fetched = match &self.scroll {
            Scroll::Back(Back {
                fetched: Some(fetched),
                ..
            }) => Some(fetched),
            _ => None,
        };
        Shown {
            live: &self.grid,
            fetched: fetched.map(|fetched| &fetched.grid),
            above: fetched.map_or(0, |fetched| {
                u16::try_from(fetched.offset)
                    .unwrap_or(u16::MAX)
                    .min(self.grid.rows())
            }),
        }
    }

    /// Moves the view by the wheel: whole rows of the pixels it has moved
    /// so far, up into the scrollback for a positive `y`.
    fn scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let cell = cell_size(window.text_system(), &self.font, self.font_size()).height;
        self.wheel += event.delta.pixel_delta(cell).y;
        let rows = (self.wheel / cell).trunc();
        self.wheel -= cell * rows;
        if rows != 0. && self.mirror.mouse_tracking() {
            self.report_wheel(rows, event.position, event.modifiers, cx);
        } else if rows != 0. {
            // `as` saturates, and a move that large is clamped all the same.
            self.scroll_rows(rows as i64, cx);
        }
    }

    /// Sends one wheel report a row, up for a positive count, at most a
    /// screen of them, together in one frame.
    fn report_wheel(
        &mut self,
        rows: f32,
        position: Point<Pixels>,
        mods: Modifiers,
        cx: &mut Context<Self>,
    ) {
        let Some(at) = self.cells_at(position) else {
            return;
        };
        let button = if rows > 0. {
            MouseButton::Four
        } else {
            MouseButton::Five
        };
        let steps = (rows.abs() as u16).min(self.grid.rows().max(1));
        self.input.bytes.clear();
        for _ in 0..steps {
            self.encode_mouse(MouseAction::Press, Some(button), at, mods);
        }
        if !self.input.bytes.is_empty() {
            self.send_input(cx);
        }
    }

    /// Where `position` in the window is, in cells from the view's top left
    /// corner; none before the first layout.
    fn cells_at(&self, position: Point<Pixels>) -> Option<(f32, f32)> {
        let (origin, cell) = self.placed?;
        Some((
            (position.x - origin.x) / cell.width,
            (position.y - origin.y) / cell.height,
        ))
    }

    /// The cell under `at`, or the nearest one when outside the view.
    fn cell_of(&self, (x, y): (f32, f32)) -> (u16, u16) {
        let held = |at: f32, cells: u16| (at.max(0.) as u16).min(cells.saturating_sub(1));
        (held(x, self.grid.cols()), held(y, self.grid.rows()))
    }

    /// Appends to the input frame what the mouse event reports.
    fn encode_mouse(
        &mut self,
        action: MouseAction,
        button: Option<MouseButton>,
        at: (f32, f32),
        mods: Modifiers,
    ) {
        let Some((_, cell)) = self.placed else {
            return;
        };
        let whole = |pixels: Pixels| (f32::from(pixels).ceil() as u32).max(1);
        let event = MouseEvent {
            action,
            button,
            at,
            shift: mods.shift,
            alt: mods.alt,
            ctrl: mods.control,
        };
        if let Err(err) = self.mouse.encode(
            &self.mirror,
            (whole(cell.width), whole(cell.height)),
            &event,
            &mut self.input.bytes,
        ) {
            eprintln!("ghostinshell: cannot encode {event:?}: {err}");
        }
    }

    /// Sends one mouse report, if the event makes one.
    fn report(
        &mut self,
        action: MouseAction,
        button: Option<MouseButton>,
        at: (f32, f32),
        mods: Modifiers,
        cx: &mut Context<Self>,
    ) {
        self.input.bytes.clear();
        self.encode_mouse(action, button, at, mods);
        if !self.input.bytes.is_empty() {
            self.send_input(cx);
        }
    }

    /// A button pressed over the view. A left press clears the selection.
    /// While the program tracks the mouse and shift is not held, the press
    /// goes to it and so do the moves and the release of the drag it begins;
    /// otherwise a left press on the live screen begins a selection.
    pub(crate) fn mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(at) = self.cells_at(event.position) else {
            return;
        };
        if event.button == gpui_kit::MouseButton::Left && self.clear_selection() {
            cx.notify();
        }
        if self.mirror.mouse_tracking() && !event.modifiers.shift {
            if let Some(button) = button_of(event.button) {
                self.drag = Some(Drag::Report(button));
                self.report(MouseAction::Press, Some(button), at, event.modifiers, cx);
            }
        } else if event.button == gpui_kit::MouseButton::Left {
            self.drag = matches!(self.scroll, Scroll::Live).then(|| Drag::Select {
                from: self.cell_of(at),
            });
        }
    }

    /// The pointer moved anywhere in the window. A drag that began in the
    /// view selects up to the cell under it, or reports the move; with no
    /// button held a move over the view, `hovered`, is reported to a
    /// program that asked for every motion. A move with a button held that
    /// the view did not see pressed belongs to another view.
    pub(crate) fn mouse_moved(
        &mut self,
        event: &MouseMoveEvent,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(at) = self.cells_at(event.position) else {
            return;
        };
        if event.pressed_button.is_none() {
            self.drag = None;
        }
        match self.drag {
            Some(Drag::Select { from }) => {
                let to = self.cell_of(at);
                if matches!(self.scroll, Scroll::Live)
                    && (to != from || self.mirror.has_selection())
                {
                    if let Err(err) = self.mirror.select(Some((from, to))) {
                        eprintln!("ghostinshell: cannot select in tab {}: {err}", self.tab.0);
                    }
                    cx.notify();
                }
            }
            Some(Drag::Report(button)) => {
                self.report(MouseAction::Motion, Some(button), at, event.modifiers, cx);
            }
            None if hovered && event.pressed_button.is_none() => {
                self.report(MouseAction::Motion, None, at, event.modifiers, cx);
            }
            None => {}
        }
    }

    /// A button released anywhere in the window ends the view's drag; a
    /// drag reporting to the program reports the release, at the nearest
    /// cell when outside the view.
    pub(crate) fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        if let Some(Drag::Report(_)) = self.drag.take()
            && let (Some(at), Some(button)) =
                (self.cells_at(event.position), button_of(event.button))
        {
            self.report(MouseAction::Release, Some(button), at, event.modifiers, cx);
        }
    }

    /// Clears the selection; whether there was one.
    fn clear_selection(&mut self) -> bool {
        if !self.mirror.has_selection() {
            return false;
        }
        if let Err(err) = self.mirror.select(None) {
            eprintln!(
                "ghostinshell: cannot clear the selection of tab {}: {err}",
                self.tab.0
            );
        }
        true
    }

    /// Puts the selected text on the clipboard; with nothing selected it
    /// does nothing. The selection stays.
    pub(crate) fn copy(&self, cx: &mut Context<Self>) {
        match self.mirror.selection_text() {
            Ok(text) if !text.is_empty() => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            Ok(_) => {}
            Err(err) => eprintln!("ghostinshell: cannot copy from tab {}: {err}", self.tab.0),
        }
    }

    /// Sends the clipboard's text as one input frame, encoded as a paste in
    /// the mirror's modes. An empty clipboard, one with no text, or text
    /// over `PASTE_LIMIT` sends nothing.
    pub(crate) fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        if text.len() > PASTE_LIMIT {
            eprintln!(
                "ghostinshell: the clipboard holds {} bytes, over the paste limit of {PASTE_LIMIT}; nothing was pasted",
                text.len()
            );
            return;
        }
        match self.mirror.encode_paste(&mut text.into_bytes()) {
            Ok(bytes) => {
                let frame = Frame {
                    tab: self.tab.0,
                    bytes,
                };
                self.before_input(cx);
                self.link.send_large_frame(&frame);
            }
            Err(err) => eprintln!("ghostinshell: cannot paste into tab {}: {err}", self.tab.0),
        }
    }

    /// Moves the view `rows` up into the scrollback, down for a negative
    /// count, held to the scrollback there is and the live screen below it.
    /// The view must be sized: before that there is nothing to scroll.
    fn scroll_rows(&mut self, rows: i64, cx: &mut Context<Self>) {
        if self.sent.is_none() {
            return;
        }
        match &mut self.scroll {
            Scroll::Live if rows > 0 && !self.no_scrollback => {
                self.clear_selection();
                self.scroll = Scroll::Back(Back {
                    history: None,
                    offset: rows.unsigned_abs(),
                    fetched: None,
                });
            }
            Scroll::Live => self.wheel = px(0.),
            Scroll::Back(back) => {
                back.offset = back
                    .offset
                    .saturating_add_signed(rows)
                    .min(back.history.unwrap_or(u64::MAX));
                if back.offset == 0 {
                    self.go_live();
                }
            }
        }
        self.ask();
        cx.notify();
    }

    /// Sends the `rows` request the view needs next, unless one is in
    /// flight: `count` 0 to learn how much scrollback there is, then the
    /// rows from the top row shown down, no more than the view shows.
    fn ask(&mut self) {
        let (Scroll::Back(back), None, Some((_, rows))) = (&self.scroll, self.asked, self.sent)
        else {
            return;
        };
        let (from, count) = match back.history {
            None => (0, 0),
            Some(_) if back.fetched.as_ref().map(|fetched| fetched.offset) == Some(back.offset) => {
                return;
            }
            Some(history) => (history - back.offset, back.offset.min(u64::from(rows))),
        };
        let id = self.link.next_id(Asked::Rows(self.tab));
        self.asked = Some(id);
        self.send(ClientMessage::Rows {
            id,
            tab: self.tab.0,
            from,
            count,
        });
    }

    /// Takes the answer to request `id`. Only the answer to the request in
    /// flight is kept; any other is dropped. The first answer of a time back
    /// freezes the live rows as they stand at its `history`; a later one's
    /// rows replace the rows fetched before.
    fn answered(&mut self, id: u64, from: u64, count: u64, history: u64, bytes: &[u8]) {
        if self.asked != Some(id) {
            return;
        }
        self.asked = None;
        let (Scroll::Back(back), Some((cols, rows))) = (&mut self.scroll, self.sent) else {
            return;
        };
        if let Some(anchor) = back.history {
            let offset = anchor.saturating_sub(from);
            if count != offset.min(u64::from(rows)) {
                // Fewer rows than asked: the scrollback shrank since the
                // anchor (`ESC[3J`), so the view anchors on what it holds
                // now, or goes live if that explains nothing.
                back.history = Some(if history < anchor { history } else { 0 });
                back.fetched = None;
            } else {
                let fetched = match back.fetched.take() {
                    Some(fetched) => Ok(fetched),
                    None => Fetched::new(cols, rows),
                };
                match fetched {
                    Ok(mut fetched) => {
                        fetched.offset = offset;
                        fetched.terminal.write(b"\x1bc");
                        fetched.terminal.write(bytes);
                        match fetched.grid.update(&fetched.terminal, &self.config.theme) {
                            Ok(()) => back.fetched = Some(fetched),
                            Err(err) => eprintln!(
                                "ghostinshell: cannot read rows of tab {}: {err}",
                                self.tab.0
                            ),
                        }
                    }
                    Err(err) => eprintln!(
                        "ghostinshell: cannot hold rows of tab {}: {err}",
                        self.tab.0
                    ),
                }
            }
        } else {
            back.history = Some(history);
            if let Err(err) = self.grid.update(&self.mirror, &self.config.theme) {
                eprintln!("ghostinshell: cannot read tab {}: {err}", self.tab.0);
            }
        }
        let held = back.history.unwrap_or(0);
        back.offset = back.offset.min(held);
        if held == 0 {
            self.no_scrollback = history == 0;
            self.go_live();
        } else {
            self.ask();
        }
    }

    #[cfg(test)]
    pub(crate) fn asked(&self) -> Option<u64> {
        self.asked
    }

    #[cfg(test)]
    pub(crate) fn mirror(&self) -> &Terminal {
        &self.mirror
    }

    /// The middle of cell `col`, `row` in the window, as last laid out.
    #[cfg(test)]
    pub(crate) fn cell_centre(&self, col: u16, row: u16) -> Point<Pixels> {
        let (origin, cell) = self.placed.expect("a laid out view");
        origin
            + point(
                cell.width * (f32::from(col) + 0.5),
                cell.height * (f32::from(row) + 0.5),
            )
    }

    /// Takes `gisd`'s refusal of `rows` request `id`: the view goes live if
    /// it was the request in flight.
    pub(crate) fn rows_refused(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.asked == Some(id) {
            self.go_live();
            cx.notify();
        }
    }

    /// Shows the live screen again and lets go of every fetched row and of
    /// the request in flight, whose answer is then dropped.
    fn go_live(&mut self) {
        if let Scroll::Back(_) = self.scroll {
            self.scroll = Scroll::Live;
            self.grid.redraw_all();
        }
        self.asked = None;
        self.wheel = px(0.);
    }

    /// Asks `gisd` for the tab's screen again, after the reader dropped
    /// output the UI was too slow for.
    pub fn attach_again(&mut self) {
        if let Some((cols, rows)) = self.sent {
            self.send(ClientMessage::Attach {
                tab: self.tab.0,
                cols,
                rows,
            });
        }
    }

    pub(crate) fn font(&self) -> &Font {
        &self.font
    }

    pub(crate) fn font_size(&self) -> Pixels {
        px(self.config.font_size)
    }

    pub(crate) fn is_sized(&self) -> bool {
        self.sent.is_some()
    }

    pub(crate) fn paint_buffers(&mut self) -> &mut PaintBuffers {
        &mut self.paint
    }

    /// Called by the element once laid out at `origin` in the window, with
    /// cells of `cell`: `cols` by `rows` cells fit. The first size is sent
    /// as `attach`, a changed one as `resize`, which clears the selection;
    /// no room sends nothing. Then the grid reads the mirror.
    pub(crate) fn fit(&mut self, origin: Point<Pixels>, cell: Size<Pixels>, cols: u16, rows: u16) {
        self.placed = Some((origin, cell));
        if cols > 0 && rows > 0 {
            let size = (cols.min(MAX_CELLS), rows.min(MAX_CELLS));
            if self.sent != Some(size) {
                self.go_live();
                self.clear_selection();
                self.no_scrollback = false;
                let (cols, rows) = size;
                let tab = self.tab.0;
                self.send(match self.sent {
                    None => ClientMessage::Attach { tab, cols, rows },
                    Some(_) => ClientMessage::Resize { tab, cols, rows },
                });
                if let Err(err) = self.mirror.resize(cols, rows) {
                    eprintln!("ghostinshell: cannot resize tab {tab}: {err}");
                }
                self.sent = Some(size);
            }
        }
        if self.sent.is_some()
            && let Scroll::Live | Scroll::Back(Back { history: None, .. }) = self.scroll
            && let Err(err) = self.grid.update(&self.mirror, &self.config.theme)
        {
            eprintln!("ghostinshell: cannot read tab {}: {err}", self.tab.0);
        }
    }

    /// Always some; `TerminalElement` takes it as an option.
    pub(crate) fn focus_handle(&self) -> Option<&FocusHandle> {
        Some(&self.focus)
    }

    pub(crate) fn marked(&self) -> &SharedString {
        &self.marked
    }

    /// The mirror's cursor cell, column then row.
    pub(crate) fn cursor(&self) -> (u16, u16) {
        self.mirror.cursor().unwrap_or((0, 0))
    }

    /// Encodes a key down in the mirror's modes and sends it, then stops it.
    /// It leaves alone: every key while text is marked, which the input
    /// method owns; `cmd` and `fn` keys, which are the app's; option with a
    /// character key, which types what the layout gives it through the input
    /// method, unless with `ctrl`; and a key that encodes to nothing, whose text, if any, the
    /// input method then commits.
    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let mods = keystroke.modifiers;
        if keystroke.is_modifier_key() {
            // A modifier alone types nothing, whatever text it carries.
            cx.stop_propagation();
            return;
        }
        if !self.marked.is_empty()
            || mods.platform
            || mods.function
            || (mods.alt && !mods.control && keystroke.key.chars().nth(1).is_none())
        {
            return;
        }
        let press = KeyPress {
            key: &keystroke.key,
            text: keystroke.key_char.as_deref(),
            ctrl: mods.control,
            alt: mods.alt,
            shift: mods.shift,
            cmd: false,
            repeat: event.is_held,
        };
        self.input.bytes.clear();
        if let Err(err) = self
            .encoder
            .encode(&self.mirror, &press, &mut self.input.bytes)
        {
            eprintln!("ghostinshell: cannot encode {press:?}: {err}");
            return;
        }
        if !self.input.bytes.is_empty() {
            self.send_input(cx);
            cx.stop_propagation();
        }
    }

    /// Sends `text` as one input frame.
    fn commit(&mut self, text: &str, cx: &mut Context<Self>) {
        if !text.is_empty() {
            self.input.bytes.clear();
            self.input.bytes.extend_from_slice(text.as_bytes());
            self.send_input(cx);
        }
    }

    fn send(&self, message: ClientMessage) {
        self.link.send(&message);
    }

    /// Sends the input frame, after `before_input`.
    fn send_input(&mut self, cx: &mut Context<Self>) {
        self.before_input(cx);
        self.link.send_frame(&self.input);
    }

    /// What any input does first: the view returns to live and the
    /// selection is cleared.
    fn before_input(&mut self, cx: &mut Context<Self>) {
        self.go_live();
        if self.clear_selection() {
            cx.notify();
        }
    }
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        if self.sent.is_some() {
            self.send(ClientMessage::Detach { tab: self.tab.0 });
        }
    }
}

impl Render for TerminalView {
    /// The input method asks nothing of a view without focus, so marked
    /// text there would stay drawn: a view drawn without focus drops it.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.drawn {
            self.drawn = true;
            if window.focused(cx).is_none() {
                window.focus(&self.focus, cx);
            }
        }
        if !self.marked.is_empty() && !self.focus.is_focused(window) {
            self.marked = SharedString::default();
        }
        div()
            .size_full()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_scroll(cx.listener(Self::scroll))
            .child(TerminalElement::new(cx.entity()))
    }
}

/// The program's name for a GPUI button; none for one it has no code for.
fn button_of(button: gpui_kit::MouseButton) -> Option<MouseButton> {
    Some(match button {
        gpui_kit::MouseButton::Left => MouseButton::Left,
        gpui_kit::MouseButton::Right => MouseButton::Right,
        gpui_kit::MouseButton::Middle => MouseButton::Middle,
        gpui_kit::MouseButton::Navigate(NavigationDirection::Back) => MouseButton::Eight,
        gpui_kit::MouseButton::Navigate(NavigationDirection::Forward) => MouseButton::Nine,
    })
}

impl Fetched {
    fn new(cols: u16, rows: u16) -> Result<Fetched, gis_term::Error> {
        Ok(Fetched {
            offset: 0,
            terminal: Terminal::new(cols, rows, 0)?,
            grid: TerminalGrid::new()?,
        })
    }
}

impl<'a> Shown<'a> {
    pub(crate) fn rows(&self) -> u16 {
        self.live.rows()
    }

    pub(crate) fn cols(&self) -> u16 {
        self.live.cols()
    }

    /// The grid that holds shown row `row`, and the row there.
    pub(crate) fn row(&self, row: u16) -> (&'a TerminalGrid, u16) {
        match self.fetched {
            Some(fetched) if row < self.above => (fetched, row),
            _ => (self.live, row - self.above),
        }
    }

    /// The live cursor, moved down with its row; none once off the view.
    pub(crate) fn cursor(&self) -> Option<GridCursor> {
        let cursor = self.live.cursor()?;
        let row = cursor.row.checked_add(self.above)?;
        (row < self.rows()).then_some(GridCursor { row, ..cursor })
    }

    #[cfg(test)]
    pub(crate) fn row_text(&self, row: u16) -> &'a str {
        let (grid, row) = self.row(row);
        grid.row_text(row)
    }
}

/// The view's text, for the input method, is the marked text alone, its
/// selection a caret at its end. Ranges count UTF-16 code units.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let units: Vec<u16> = self.marked.encode_utf16().collect();
        let range = range.start.min(units.len())..range.end.min(units.len());
        *adjusted = Some(range.clone());
        Some(String::from_utf16_lossy(units.get(range)?))
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.marked.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.marked.is_empty()).then(|| 0..self.marked.encode_utf16().count())
    }

    /// The input method accepts what it composed: it is sent as committed.
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let marked = std::mem::take(&mut self.marked);
        self.commit(&marked, cx);
        cx.notify();
    }

    /// Committed text replaces the marked text and goes to the shell whole.
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = SharedString::default();
        self.commit(text, cx);
        cx.notify();
    }

    /// New marked text replaces the old; empty text ends the composition and
    /// sends nothing. Text composed is on its way to the shell, so the view
    /// goes live to show it at the live cursor.
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !text.is_empty() {
            self.go_live();
        }
        self.marked = SharedString::from(text.to_owned());
        cx.notify();
    }

    /// The cursor's cell, where the marked text is drawn and the input
    /// method puts its window.
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let cell = cell_size(window.text_system(), &self.font, self.font_size());
        let (col, row) = self.cursor();
        Some(Bounds::new(
            element_bounds.origin
                + point(cell.width * f32::from(col), cell.height * f32::from(row)),
            cell,
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashSet;
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use gis_config::Config;
    use gis_core::tree::TabId;
    use gis_proto::{
        Client, ClientMessage, DaemonMessage, Frame, PROTOCOL_VERSION, read_incoming, write_message,
    };
    use gis_term::Terminal;
    use gpui_kit::test::{TestInput, TestWindowExt};
    use gpui_kit::{
        AnyWindowHandle, AppContext, Bounds, ClipboardItem, ElementInputHandler,
        EntityInputHandler, Modifiers, MouseButton, Pixels, Point, ScrollDelta, ScrollEvent, Size,
        TestAppContext, VisualTestContext, WindowHandle, font, point, px, size,
    };
    use serde_json::json;

    use super::{Back, Feed, PASTE_LIMIT, Scroll, TerminalView, WRITE_TIMEOUT};
    use crate::fake_daemon::{DEADLINE, FakeDaemon, Received, empty_tree, tree_on};
    use crate::reader::{WAITING_LIMIT, read_daemon};
    use crate::root_view::{Link, RootView};
    use crate::sidebar::SIDEBAR_WIDTH;
    use crate::startup::open_app_window;
    use crate::startup::tests::app_window;
    use crate::tab_bar::TAB_BAR_HEIGHT;
    use crate::terminal_element::cell_size;

    /// A window `cols` by `rows` cells of the default font, with half a cell
    /// to spare each way.
    pub(crate) fn window_size(cols: u16, rows: u16, cx: &TestAppContext) -> Size<Pixels> {
        let config = Config::default();
        let cell = cell_size(
            cx.text_system(),
            &font(config.font_family),
            px(config.font_size),
        );
        size(
            cell.width * (f32::from(cols) + 0.5),
            cell.height * (f32::from(rows) + 0.5),
        )
    }

    /// A window whose one pane, right of the sidebar, holds `cols` by
    /// `rows` cells below its tab bar and inside its 1 px border.
    pub(crate) fn pane_window_size(cols: u16, rows: u16, cx: &TestAppContext) -> Size<Pixels> {
        let cells = window_size(cols, rows, cx);
        size(
            cells.width + px(SIDEBAR_WIDTH + 2.),
            cells.height + px(2. + TAB_BAR_HEIGHT),
        )
    }

    pub(crate) fn draw(window: impl Into<AnyWindowHandle>, cx: &mut TestAppContext) {
        cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
    }

    /// Runs the UI and draws until `done`, for a reader on a thread of its own.
    pub(crate) fn run_until(
        window: impl Into<AnyWindowHandle> + Copy,
        cx: &mut TestAppContext,
        what: &str,
        mut done: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        let deadline = Instant::now() + DEADLINE;
        loop {
            cx.run_until_parked();
            draw(window, cx);
            if done(cx) {
                return;
            }
            assert!(Instant::now() < deadline, "no {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn sizes(received: &[Received]) -> Vec<ClientMessage> {
        received
            .iter()
            .filter_map(|received| match received {
                Received::Message(
                    message @ (ClientMessage::Attach { .. } | ClientMessage::Resize { .. }),
                ) => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    /// The bytes of each input frame for tab 3, in the order they arrived.
    fn inputs(received: &[Received]) -> Vec<Vec<u8>> {
        received
            .iter()
            .filter_map(|received| match received {
                Received::Frame(frame) if frame.tab == 3 => Some(frame.bytes.clone()),
                _ => None,
            })
            .collect()
    }

    /// Everything `daemon` received once a `subscribe` written after it on
    /// the same connection arrived.
    fn received_by_now(daemon: &FakeDaemon, link: &Link) -> Vec<Received> {
        link.client().send(&ClientMessage::Subscribe).unwrap();
        daemon.wait_for("subscribe", |received| {
            received.contains(&Received::Message(ClientMessage::Subscribe))
        })
    }

    /// A bare `TerminalView` on tab 3 of `daemon`, 80 by 24 cells, drawn
    /// once with nothing focused, and the connection it writes to.
    fn bare_view(
        daemon: &FakeDaemon,
        cx: &mut TestAppContext,
    ) -> (WindowHandle<TerminalView>, Rc<Link>) {
        let client = Rc::new(Link::new(daemon.connect()));
        let view_client = Rc::clone(&client);
        let window = cx.open_window(window_size(80, 24, cx), |_, cx| {
            TerminalView::new(TabId(3), view_client, Config::default(), cx).unwrap()
        });
        draw(window, cx);
        (window, client)
    }

    fn feed_screen(window: WindowHandle<TerminalView>, bytes: &[u8], cx: &mut TestAppContext) {
        window
            .update(cx, |view, _, cx| view.feed(Feed::Screen(bytes), cx))
            .unwrap();
        draw(window, cx);
    }

    /// Runs `input` on a GPUI Kit `TestInput` for the view, as the input
    /// method does, and returns the underlines of the frame it drew next.
    fn with_input_method(
        window: impl Into<AnyWindowHandle>,
        cx: &mut TestAppContext,
        input: impl FnOnce(&mut TestInput, &mut gpui_kit::App),
    ) -> Vec<gpui_kit::Underline> {
        cx.update_window(window.into(), |root, window, cx| {
            let view = match root.downcast::<TerminalView>() {
                Ok(view) => view,
                Err(root) => {
                    let root = root.downcast::<RootView>().unwrap();
                    root.read(cx).terminal().unwrap().clone()
                }
            };
            let bounds = Bounds::new(point(px(0.), px(0.)), window.viewport_size());
            input(
                &mut TestInput::new(ElementInputHandler::new(bounds, view), window),
                cx,
            );
            window.painted_underlines()
        })
        .unwrap()
    }

    fn cell(cx: &TestAppContext) -> Size<Pixels> {
        let config = Config::default();
        cell_size(
            cx.text_system(),
            &font(config.font_family),
            px(config.font_size),
        )
    }

    fn attaches(received: &[Received]) -> usize {
        received
            .iter()
            .filter(|received| matches!(received, Received::Message(ClientMessage::Attach { .. })))
            .count()
    }

    #[gpui_kit::test]
    fn a_screen_of_200_lines_shows_the_last_and_keeps_no_scrollback(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-screen", empty_tree(), json!({}));
        let client = Rc::new(Link::new(daemon.connect()));
        let window = cx.open_window(window_size(80, 24, cx), |_, cx| {
            TerminalView::new(TabId(3), client, Config::default(), cx).unwrap()
        });
        draw(window, cx);
        let lines: Vec<String> = (1..=200).map(|n| n.to_string()).collect();
        let screen = lines.join("\r\n");
        window
            .update(cx, |view, _, cx| {
                view.feed(Feed::Screen(screen.as_bytes()), cx)
            })
            .unwrap();
        draw(window, cx);
        window
            .read_with(cx, |view, _| {
                let grid = view.grid();
                assert_eq!((grid.cols(), grid.rows()), (80, 24));
                assert_eq!(grid.row_text(22).trim_end(), "199");
                assert_eq!(grid.row_text(23).trim_end(), "200");
                assert_eq!(view.history_len().unwrap(), 0);
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn sizes_go_out_after_layout_and_once_each(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-sizes", empty_tree(), json!({}));
        let client = Rc::new(Link::new(daemon.connect()));
        let view_client = Rc::clone(&client);
        let window = cx.open_window(size(px(0.), px(0.)), |_, cx| {
            TerminalView::new(TabId(3), view_client, Config::default(), cx).unwrap()
        });
        draw(window, cx);
        for (cols, rows) in [(80, 24), (100, 30), (100, 30)] {
            cx.simulate_window_resize(window.into(), window_size(cols, rows, cx));
            draw(window, cx);
        }
        client.client().send(&ClientMessage::Subscribe).unwrap();
        let received = daemon.wait_for("subscribe after the sizes", |received| {
            received.contains(&Received::Message(ClientMessage::Subscribe))
        });
        assert_eq!(
            sizes(&received),
            [
                ClientMessage::Attach {
                    tab: 3,
                    cols: 80,
                    rows: 24
                },
                ClientMessage::Resize {
                    tab: 3,
                    cols: 100,
                    rows: 30
                },
            ]
        );
        window
            .read_with(cx, |view, _| {
                assert_eq!((view.grid().cols(), view.grid().rows()), (100, 30));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn a_ui_that_falls_behind_drops_output_past_4mb_and_attaches_again(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let daemon = FakeDaemon::start("view-lag", tree_on(3), json!({}));
        let client = daemon.connect();
        let writer = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let watch = inbox.watch();
        let window = cx.open_window(pane_window_size(80, 24, cx), |_, cx| {
            RootView::new(Config::default(), writer, TabId(3), inbox, cx)
        });
        let row_0 = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |root, cx| {
                    let terminal = root.terminal().unwrap().read(cx);
                    terminal.grid().row_text(0).trim_end().to_owned()
                })
                .unwrap()
        };

        draw(window, cx);
        daemon.wait_for("attach", |received| attaches(received) == 1);
        daemon.send_screen(3, b"start");
        run_until(window, cx, "start on row 0", |cx| row_0(cx) == "start");

        let line = format!("{}\r\n", "x".repeat(78));
        let output = Frame {
            tab: 3,
            bytes: line.repeat(65_536 / line.len()).into_bytes(),
        };
        let mut written = 0;
        while written < 100 * 1024 * 1024 {
            daemon.send_frame(&output);
            written += output.bytes.len();
        }
        assert!(
            watch.most_waiting() <= WAITING_LIMIT,
            "{} bytes waited for the UI",
            watch.most_waiting()
        );
        assert_eq!(attaches(&daemon.received()), 1);

        run_until(window, cx, "a second attach", |_| {
            attaches(&daemon.received()) == 2
        });
        daemon.send_screen(3, b"fresh");
        run_until(window, cx, "fresh on row 0", |cx| row_0(cx) == "fresh");
    }

    #[gpui_kit::test]
    fn criterion_4_typed_keys_and_input_reach_gisd_once_each(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-keys", empty_tree(), json!({}));
        let (window, client) = bare_view(&daemon, cx);
        cx.simulate_keystrokes(window.into(), "e c h o space h i enter ctrl-c");
        cx.simulate_input(window.into(), "é");
        let inputs = inputs(&received_by_now(&daemon, &client));
        assert_eq!(inputs.concat(), "echo hi\r\x03é".as_bytes());
        assert_eq!(inputs.len(), 10, "one frame a key: {inputs:?}");
    }

    #[gpui_kit::test]
    fn keys_typed_before_attach_go_out_in_a_fresh_terminals_modes(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-early-keys", empty_tree(), json!({}));
        let client = Rc::new(Link::new(daemon.connect()));
        let view_client = Rc::clone(&client);
        let window = cx.open_window(size(px(0.), px(0.)), |_, cx| {
            TerminalView::new(TabId(3), view_client, Config::default(), cx).unwrap()
        });
        draw(window, cx);
        cx.simulate_keystrokes(window.into(), "a up");
        let received = received_by_now(&daemon, &client);
        assert_eq!(attaches(&received), 0);
        let expected: [&[u8]; 2] = [b"a", b"\x1b[A"];
        assert_eq!(inputs(&received), expected);
    }

    #[gpui_kit::test]
    fn keys_the_view_leaves_to_the_app_and_keys_it_encodes(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-other-keys", empty_tree(), json!({}));
        let (window, client) = bare_view(&daemon, cx);
        cx.simulate_keystrokes(
            window.into(),
            "cmd-c cmd-v fn-a alt-e shift alt control f5 shift-up alt-left ctrl-alt-x shift-a",
        );
        let inputs = inputs(&received_by_now(&daemon, &client));
        let expected: [&[u8]; 5] = [b"\x1b[15~", b"\x1b[1;2A", b"\x1b[1;3D", b"\x1b\x18", b"A"];
        assert_eq!(inputs, expected);
    }

    #[gpui_kit::test]
    fn ctrl_keys_gpui_gives_no_text_reach_gisd_once_each(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-ctrl-keys", empty_tree(), json!({}));
        let (window, client) = bare_view(&daemon, cx);
        cx.simulate_keystrokes(window.into(), "ctrl-[ ctrl-shift-a ctrl-_");
        let inputs = inputs(&received_by_now(&daemon, &client));
        let expected: [&[u8]; 3] = [b"\x1b[91;5u", b"\x1b[97;6u", b"\x1f"];
        assert_eq!(inputs, expected);
    }

    #[gpui_kit::test]
    fn criterion_5_escape_is_encoded_in_the_modes_gisd_sent(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let daemon = FakeDaemon::start("view-kitty", tree_on(3), json!({}));
        let client = daemon.connect();
        let writer = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let window = cx.open_window(pane_window_size(80, 24, cx), |_, cx| {
            RootView::new(Config::default(), writer, TabId(3), inbox, cx)
        });
        draw(window, cx);
        daemon.wait_for("attach", |received| attaches(received) == 1);
        daemon.send_screen(3, b"$ ");
        daemon.send_frame(&Frame {
            tab: 3,
            bytes: b"\x1b[>1uready".to_vec(),
        });
        run_until(window, cx, "ready on row 0", |cx| {
            window
                .read_with(cx, |root, cx| {
                    let terminal = root.terminal().unwrap().read(cx);
                    terminal.grid().row_text(0).trim_end() == "$ ready"
                })
                .unwrap()
        });
        cx.simulate_keystrokes(window.into(), "escape");
        let received = daemon.wait_for("an input frame", |received| !inputs(received).is_empty());
        let expected: [&[u8]; 1] = [b"\x1b[27u"];
        assert_eq!(inputs(&received), expected);
    }

    #[gpui_kit::test]
    fn criterion_6_marked_text_is_drawn_at_the_cursor_and_sent_once_committed(
        cx: &mut TestAppContext,
    ) {
        let daemon = FakeDaemon::start("view-compose", empty_tree(), json!({}));
        let (window, client) = bare_view(&daemon, cx);
        feed_screen(window, b"ab", cx);
        let cell = cell(cx);
        let scale = cx
            .update_window(window.into(), |_, window, _| window.scale_factor())
            .unwrap();

        let composing = with_input_method(window, cx, |input, cx| {
            input.compose_text(None, "に", None, cx)
        });
        assert_eq!(composing.len(), 1, "{composing:?}");
        let under = composing[0].bounds;
        let column_2 = (cell.width * 2.).scale(scale).0;
        assert!(
            (under.origin.x.0 - column_2).abs() <= 1.,
            "the underline starts at {under:?}, column 2 at {column_2}"
        );
        assert!(
            under.origin.y.0 > 0. && under.origin.y.0 <= cell.height.scale(scale).0,
            "the underline is not under row 0: {under:?}"
        );

        let committed = with_input_method(window, cx, |input, cx| input.commit_text("日本", cx));
        assert!(committed.is_empty(), "{committed:?}");
        let expected: [&[u8]; 1] = ["日本".as_bytes()];
        assert_eq!(inputs(&received_by_now(&daemon, &client)), expected);
    }

    #[gpui_kit::test]
    fn marked_text_cancelled_replaced_committed_empty_or_unmarked(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-compose-edges", empty_tree(), json!({}));
        let (window, client) = bare_view(&daemon, cx);
        let cancelled = with_input_method(window, cx, |input, cx| {
            input.compose_text(None, "に", None, cx);
            input.compose_text(None, "", None, cx);
            assert_eq!(input.marked_text_range(cx), None);
        });
        assert!(cancelled.is_empty(), "{cancelled:?}");
        with_input_method(window, cx, |input, cx| {
            input.compose_text(None, "に", None, cx);
            input.commit_text("", cx);
            input.compose_text(None, "n", None, cx);
            input.compose_text(None, "にほ", None, cx);
            assert_eq!(input.marked_text_range(cx), Some(0..2));
            input.unmark_text(cx);
            assert_eq!(input.marked_text_range(cx), None);
        });
        let expected: [&[u8]; 1] = ["にほ".as_bytes()];
        assert_eq!(inputs(&received_by_now(&daemon, &client)), expected);
    }

    #[gpui_kit::test]
    fn criterion_7_bounds_for_marked_text_are_the_cursor_cell(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-bounds", empty_tree(), json!({}));
        let (window, _client) = bare_view(&daemon, cx);
        let cell = cell(cx);
        let element = Bounds::new(point(px(10.), px(20.)), size(px(800.), px(600.)));
        let bounds_at = |cx: &mut TestAppContext| {
            window
                .update(cx, |view, window, cx| {
                    view.replace_and_mark_text_in_range(None, "に", None, window, cx);
                    view.bounds_for_range(0..1, element, window, cx).unwrap()
                })
                .unwrap()
        };

        feed_screen(window, b"ab\r\ncd", cx);
        assert_eq!(
            bounds_at(cx),
            Bounds::new(
                element.origin + point(cell.width * 2., cell.height * 1.),
                cell
            )
        );

        cx.simulate_window_resize(window.into(), window_size(100, 30, cx));
        draw(window, cx);
        feed_screen(window, b"\x1b[28;90H", cx);
        assert_eq!(
            bounds_at(cx),
            Bounds::new(
                element.origin + point(cell.width * 89., cell.height * 27.),
                cell
            )
        );
    }

    #[gpui_kit::test]
    fn keys_after_gisd_closed_the_connection_are_dropped_at_once(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("view-closed", empty_tree(), json!({}));
        let (window, _client) = bare_view(&daemon, cx);
        daemon.close();
        let started = Instant::now();
        cx.simulate_keystrokes(window.into(), &["a"; 1000].join(" "));
        with_input_method(window, cx, |input, cx| input.commit_text("日本", cx));
        assert!(started.elapsed() < WRITE_TIMEOUT, "{:?}", started.elapsed());
    }

    /// A `gisd` that answers `hello` and then reads nothing more until the
    /// test ends, on a socket of its own.
    fn deaf_daemon(name: &str) -> (Client, mpsc::Sender<()>, thread::JoinHandle<()>) {
        let dir = std::env::temp_dir().join(format!("gis-ui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("d.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (stop, stopped) = mpsc::channel::<()>();
        let daemon = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            read_incoming::<ClientMessage>(&mut BufReader::new(&stream)).unwrap();
            let hello = DaemonMessage::Hello {
                protocol: PROTOCOL_VERSION,
                version: "0.0.0-deaf".into(),
                pid: std::process::id(),
            };
            write_message(&mut &stream, &hello).unwrap();
            let _ = stopped.recv_timeout(DEADLINE);
        });
        let client = Client::connect(&socket, "test").unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        (client, stop, daemon)
    }

    #[gpui_kit::test]
    fn a_gisd_that_reads_nothing_blocks_the_ui_once_then_keys_are_dropped(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (client, stop, daemon) = deaf_daemon("view-deaf");
        let writer = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let watch = inbox.watch();
        let window = cx.open_window(window_size(80, 24, cx), |_, cx| {
            RootView::new(Config::default(), writer, TabId(3), inbox, cx)
        });
        draw(window, cx);
        assert!(!watch.ended());

        let keys = ["a"; 2000].join(" ");
        let started = Instant::now();
        cx.simulate_keystrokes(window.into(), &keys);
        let blocked = started.elapsed();
        assert!(
            blocked >= WRITE_TIMEOUT && blocked < WRITE_TIMEOUT * 2,
            "the UI waited {blocked:?}"
        );
        run_until(window, cx, "the reader's end", |_| watch.ended());

        let started = Instant::now();
        cx.simulate_keystrokes(window.into(), &keys);
        assert!(started.elapsed() < WRITE_TIMEOUT, "{:?}", started.elapsed());
        stop.send(()).unwrap();
        daemon.join().unwrap();
    }

    /// `n1` to `n100`, each line ended, in an 80 by 24 terminal: `n78` to
    /// `n100` on screen and 77 rows of scrollback.
    fn hundred_lines() -> Terminal {
        let mut terminal = Terminal::new(80, 24, 1 << 20).unwrap();
        for n in 1..=100 {
            terminal.write(format!("n{n}\r\n").as_bytes());
        }
        terminal
    }

    /// An 80 by 24 `RootView` on tab 3 of `daemon`, its reader on a thread
    /// of its own, showing `screen`; and a clone of its connection for the
    /// test to write markers on.
    fn root_showing(
        daemon: &FakeDaemon,
        screen: &[u8],
        cx: &mut TestAppContext,
    ) -> (WindowHandle<RootView>, Client) {
        cx.executor().allow_parking();
        let client = daemon.connect();
        let writer = client.try_clone().unwrap();
        let marker = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let window = cx.open_window(pane_window_size(80, 24, cx), |_, cx| {
            RootView::new(Config::default(), writer, TabId(3), inbox, cx)
        });
        draw(window, cx);
        daemon.wait_for("attach", |received| attaches(received) == 1);
        daemon.send_screen(3, screen);
        (window, marker)
    }

    /// The view of criterion 3: `FakeDaemon` serving `hundred_lines`.
    fn scrolling_view(
        name: &str,
        cx: &mut TestAppContext,
    ) -> (FakeDaemon, WindowHandle<RootView>, Client) {
        let daemon = FakeDaemon::start(name, tree_on(3), json!({}));
        let terminal = hundred_lines();
        let screen = terminal.screen_bytes().unwrap();
        daemon.serve_rows(terminal);
        let (window, marker) = root_showing(&daemon, &screen, cx);
        run_until(window, cx, "n100 on row 22", |cx| {
            shown(window, cx)[22] == "n100"
        });
        (daemon, window, marker)
    }

    fn with_view<R>(
        window: WindowHandle<RootView>,
        cx: &mut TestAppContext,
        read: impl FnOnce(&TerminalView) -> R,
    ) -> R {
        window
            .read_with(cx, |root, cx| read(root.terminal().unwrap().read(cx)))
            .unwrap()
    }

    /// The text of each row the view shows, top to bottom.
    fn shown(window: WindowHandle<RootView>, cx: &mut TestAppContext) -> Vec<String> {
        with_view(window, cx, |view| {
            let shown = view.shown();
            (0..shown.rows())
                .map(|row| shown.row_text(row).trim_end().to_owned())
                .collect()
        })
    }

    /// Fetched rows the view holds.
    fn held(window: WindowHandle<RootView>, cx: &mut TestAppContext) -> usize {
        with_view(window, cx, |view| match &view.scroll {
            Scroll::Back(Back {
                fetched: Some(fetched),
                ..
            }) => {
                assert_eq!(fetched.grid.rows(), view.grid.rows());
                usize::from(view.shown().above)
            }
            _ => 0,
        })
    }

    fn is_live(window: WindowHandle<RootView>, cx: &mut TestAppContext) -> bool {
        with_view(window, cx, |view| matches!(view.scroll, Scroll::Live))
    }

    fn wheel(window: WindowHandle<RootView>, delta: ScrollDelta, cx: &mut TestAppContext) {
        VisualTestContext::from_window(window.into(), cx).simulate_event(ScrollEvent {
            position: point(px(SIDEBAR_WIDTH + 40.), px(40.)),
            delta,
            ..Default::default()
        });
    }

    fn lines(y: f32) -> ScrollDelta {
        ScrollDelta::Lines(point(0., y))
    }

    /// Moves the wheel `y` lines and runs until the view has no request in
    /// flight and its top row reads `top`.
    fn scroll_to(window: WindowHandle<RootView>, y: f32, top: &str, cx: &mut TestAppContext) {
        wheel(window, lines(y), cx);
        run_until(window, cx, &format!("{top} on top"), |cx| {
            with_view(window, cx, |view| view.asked.is_none()) && shown(window, cx)[0] == top
        });
    }

    /// Everything `daemon` received once a `detach` for `marker`, a tab the
    /// view does not show, written after it on `client` arrived.
    fn received_by(daemon: &FakeDaemon, client: &Client, marker: u64) -> Vec<Received> {
        let detach = Received::Message(ClientMessage::Detach { tab: marker });
        client.send(&ClientMessage::Detach { tab: marker }).unwrap();
        daemon.wait_for("the marker", |received| received.contains(&detach))
    }

    /// The `from` and `count` of each `rows` request.
    fn rows_asked(received: &[Received]) -> Vec<(u64, u64, u64)> {
        received
            .iter()
            .filter_map(|received| match received {
                Received::Message(ClientMessage::Rows {
                    id, from, count, ..
                }) => Some((*id, *from, *count)),
                _ => None,
            })
            .collect()
    }

    fn holding(rows: &[String], n: u32) -> bool {
        rows.iter().any(|row| row == &format!("n{n}"))
    }

    #[gpui_kit::test]
    fn criterion_3_the_wheel_shows_scrollback_fetched_from_gisd(cx: &mut TestAppContext) {
        let (_daemon, window, _) = scrolling_view("scroll-lines", cx);
        scroll_to(window, 10., "n68", cx);
        let rows = shown(window, cx);
        assert!(holding(&rows, 91) && !holding(&rows, 92), "{rows:?}");
        assert_eq!(held(window, cx), 10);
        let cursor = with_view(window, cx, |view| view.shown().cursor());
        assert_eq!(cursor, None, "the cursor's row, 23, is below the view");
    }

    #[gpui_kit::test]
    fn criterion_4_trackpad_pixels_add_up_to_rows(cx: &mut TestAppContext) {
        let (_daemon, window, _) = scrolling_view("scroll-pixels", cx);
        let step = ScrollDelta::Pixels(point(px(0.), cell(cx).height * 2.5));
        for _ in 0..4 {
            wheel(window, step, cx);
        }
        run_until(window, cx, "n68 on top", |cx| {
            with_view(window, cx, |view| view.asked.is_none()) && shown(window, cx)[0] == "n68"
        });
        let rows = shown(window, cx);
        assert!(holding(&rows, 91) && !holding(&rows, 92), "{rows:?}");
    }

    #[gpui_kit::test]
    fn criterion_5_pages_to_the_top_and_back_to_live(cx: &mut TestAppContext) {
        let (daemon, window, marker) = scrolling_view("scroll-pages", cx);
        for top in ["n54", "n30", "n6", "n1"] {
            scroll_to(window, 24., top, cx);
            assert!(held(window, cx) <= 24, "{} rows held", held(window, cx));
        }
        assert_eq!(shown(window, cx)[23], "n24");

        wheel(window, lines(-500.), cx);
        run_until(window, cx, "live with n100", |cx| {
            is_live(window, cx) && shown(window, cx)[22] == "n100"
        });
        assert_eq!(held(window, cx), 0);
        let asked = rows_asked(&received_by(&daemon, &marker, 1001));
        assert!(
            asked.iter().all(|&(_, _, count)| count <= 24),
            "rows asked: {asked:?}"
        );
    }

    #[gpui_kit::test]
    fn criterion_6_output_while_scrolled_back_leaves_the_rows_shown(cx: &mut TestAppContext) {
        let (daemon, window, _) = scrolling_view("scroll-output", cx);
        scroll_to(window, 10., "n68", cx);
        let before = shown(window, cx);

        let more: String = (101..=105).map(|n| format!("n{n}\r\n")).collect();
        daemon.send_frame(&Frame {
            tab: 3,
            bytes: more.clone().into_bytes(),
        });
        run_until(window, cx, "n105 in the mirror", |cx| {
            with_view(window, cx, |view| {
                let mirror = view.mirror.screen_bytes().unwrap();
                String::from_utf8_lossy(&mirror).contains("n105")
            })
        });
        assert_eq!(shown(window, cx), before);

        let mut terminal = hundred_lines();
        terminal.write(more.as_bytes());
        daemon.send_screen(3, &terminal.screen_bytes().unwrap());
        run_until(window, cx, "live with n105", |cx| {
            is_live(window, cx) && shown(window, cx)[22] == "n105"
        });
        assert_eq!(held(window, cx), 0);
    }

    #[gpui_kit::test]
    fn criterion_7_a_key_returns_the_view_to_live(cx: &mut TestAppContext) {
        let (daemon, window, marker) = scrolling_view("scroll-key", cx);
        scroll_to(window, 10., "n68", cx);
        cx.simulate_keystrokes(window.into(), "a");
        run_until(window, cx, "live with n100", |cx| {
            is_live(window, cx) && shown(window, cx)[22] == "n100"
        });
        assert_eq!(held(window, cx), 0);
        let expected: [&[u8]; 1] = [b"a"];
        assert_eq!(inputs(&received_by(&daemon, &marker, 1001)), expected);
    }

    #[gpui_kit::test]
    fn a_gisd_that_never_answers_rows_leaves_keys_and_the_next_scroll_working(
        cx: &mut TestAppContext,
    ) {
        let daemon = FakeDaemon::start("scroll-unanswered", tree_on(3), json!({}));
        let screen = hundred_lines().screen_bytes().unwrap();
        let (window, marker) = root_showing(&daemon, &screen, cx);
        run_until(window, cx, "n100 on row 22", |cx| {
            shown(window, cx)[22] == "n100"
        });
        let before = shown(window, cx);
        wheel(window, lines(10.), cx);
        wheel(window, lines(10.), cx);
        let asked = rows_asked(&received_by(&daemon, &marker, 1001));
        assert_eq!(asked, [(1, 0, 0)]);
        assert_eq!(shown(window, cx), before);

        cx.simulate_keystrokes(window.into(), "a");
        let received = received_by(&daemon, &marker, 1002);
        let expected: [&[u8]; 1] = [b"a"];
        assert_eq!(inputs(&received), expected);
        assert!(is_live(window, cx));

        daemon.serve_rows(hundred_lines());
        scroll_to(window, 10., "n68", cx);
        assert_eq!(
            rows_asked(&received_by(&daemon, &marker, 1003)),
            [(1, 0, 0), (2, 0, 0), (3, 67, 10)]
        );
    }

    /// How long a test watches for `rows` requests that must not come.
    const QUIET: Duration = Duration::from_millis(500);

    fn stay_quiet(window: WindowHandle<RootView>, cx: &mut TestAppContext) {
        let until = Instant::now() + QUIET;
        run_until(window, cx, "the end of the quiet", |_| {
            Instant::now() >= until
        });
    }

    #[gpui_kit::test]
    fn scrollback_cleared_while_scrolled_back_re_anchors_or_returns_to_live(
        cx: &mut TestAppContext,
    ) {
        let (daemon, window, marker) = scrolling_view("scroll-cleared", cx);
        scroll_to(window, 10., "n68", cx);

        let mut cut = hundred_lines();
        cut.write(b"\x1b[3J");
        for n in 1..=30 {
            cut.write(format!("m{n}\r\n").as_bytes());
        }
        assert_eq!(cut.history_len().unwrap(), 30);
        daemon.serve_rows(cut);
        scroll_to(window, 10., "n88", cx);
        stay_quiet(window, cx);
        assert_eq!(
            rows_asked(&received_by(&daemon, &marker, 1001)),
            [(1, 0, 0), (2, 67, 10), (3, 57, 20), (4, 10, 20)]
        );

        let mut cleared = hundred_lines();
        cleared.write(b"\x1b[3J");
        assert_eq!(cleared.history_len().unwrap(), 0);
        daemon.serve_rows(cleared);
        wheel(window, lines(1.), cx);
        run_until(window, cx, "live with n100", |cx| {
            is_live(window, cx) && shown(window, cx)[22] == "n100"
        });
        stay_quiet(window, cx);
        assert_eq!(held(window, cx), 0);
        assert_eq!(
            rows_asked(&received_by(&daemon, &marker, 1002)),
            [(1, 0, 0), (2, 67, 10), (3, 57, 20), (4, 10, 20), (5, 9, 21)]
        );
    }

    #[gpui_kit::test]
    fn composing_while_scrolled_back_goes_live_and_marks_the_live_cursor(cx: &mut TestAppContext) {
        let (daemon, window, marker) = scrolling_view("scroll-compose", cx);
        scroll_to(window, 10., "n68", cx);
        let cell = cell(cx);
        let scale = cx
            .update_window(window.into(), |_, window, _| window.scale_factor())
            .unwrap();

        let composing = with_input_method(window, cx, |input, cx| {
            input.compose_text(None, "に", None, cx)
        });
        assert!(is_live(window, cx));
        assert_eq!(held(window, cx), 0);
        assert_eq!(composing.len(), 1, "{composing:?}");
        let under = composing[0].bounds;
        let top = px(1. + TAB_BAR_HEIGHT);
        let (left, row_23, row_24) = (
            px(SIDEBAR_WIDTH + 1.).scale(scale).0,
            (top + cell.height * 23.).scale(scale).0,
            (top + cell.height * 24.).scale(scale).0,
        );
        assert!(
            (under.origin.x.0 - left).abs() <= 1.
                && under.origin.y.0 > row_23
                && under.origin.y.0 <= row_24,
            "the underline is at {under:?}, not under the live cursor at column 0 of row 23"
        );

        with_input_method(window, cx, |input, cx| input.commit_text("日本", cx));
        let expected: [&[u8]; 1] = ["日本".as_bytes()];
        assert_eq!(inputs(&received_by(&daemon, &marker, 1001)), expected);
    }

    #[gpui_kit::test]
    fn output_before_the_first_answer_shows_no_row_twice(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("scroll-early-output", tree_on(3), json!({}));
        let mut terminal = hundred_lines();
        let (window, _) = root_showing(&daemon, &terminal.screen_bytes().unwrap(), cx);
        run_until(window, cx, "n100 on row 22", |cx| {
            shown(window, cx)[22] == "n100"
        });
        wheel(window, lines(10.), cx);
        daemon.wait_for("the first rows", |received| rows_asked(received).len() == 1);

        let more: String = (101..=105).map(|n| format!("n{n}\r\n")).collect();
        terminal.write(more.as_bytes());
        daemon.send_frame(&Frame {
            tab: 3,
            bytes: more.into_bytes(),
        });
        let history = terminal.history_len().unwrap() as u64;
        daemon.serve_rows(terminal);
        daemon.send(&DaemonMessage::Rows {
            id: 1,
            tab: 3,
            from: 0,
            count: 0,
            history,
        });
        daemon.send_frame(&Frame {
            tab: 3,
            bytes: Vec::new(),
        });
        run_until(window, cx, "n73 on top", |cx| {
            with_view(window, cx, |view| view.asked.is_none()) && shown(window, cx)[0] == "n73"
        });
        let rows = shown(window, cx);
        let mut seen = HashSet::new();
        assert!(
            rows.iter()
                .filter(|row| !row.is_empty())
                .all(|row| seen.insert(row)),
            "{rows:?}"
        );
        assert_eq!(rows[10], "n83");
    }

    #[gpui_kit::test]
    fn answers_not_to_the_request_in_flight_are_dropped(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("scroll-stale", tree_on(3), json!({}));
        let terminal = hundred_lines();
        let (window, marker) = root_showing(&daemon, &terminal.screen_bytes().unwrap(), cx);
        run_until(window, cx, "n100 on row 22", |cx| {
            shown(window, cx)[22] == "n100"
        });
        let answer = |id: u64, tab: u64, from: u64, count: u64| {
            daemon.send(&DaemonMessage::Rows {
                id,
                tab,
                from,
                count,
                history: 77,
            });
            daemon.send_frame(&Frame {
                tab,
                bytes: terminal
                    .history_rows(from as usize, count as usize)
                    .unwrap(),
            });
        };
        let asked_now = |cx: &mut TestAppContext| with_view(window, cx, |view| view.asked);

        wheel(window, lines(10.), cx);
        answer(1, 4, 67, 10);
        answer(9, 3, 67, 10);
        answer(1, 3, 0, 0);
        run_until(window, cx, "request 2 asked", |cx| asked_now(cx) == Some(2));
        assert_eq!(held(window, cx), 0, "an answer for tab 4 or id 9 was kept");
        assert_eq!(
            rows_asked(&received_by(&daemon, &marker, 1001)),
            [(1, 0, 0), (2, 67, 10)]
        );

        cx.simulate_keystrokes(window.into(), "a");
        wheel(window, lines(10.), cx);
        answer(2, 3, 67, 10);
        run_until(window, cx, "request 3 asked", |cx| asked_now(cx) == Some(3));
        assert_eq!(
            held(window, cx),
            0,
            "an answer from before the key was kept"
        );
        assert_eq!(shown(window, cx)[0], "n78");

        cx.simulate_window_resize(window.into(), window_size(100, 30, cx));
        draw(window, cx);
        assert!(is_live(window, cx));
        answer(3, 3, 67, 10);
        run_until(window, cx, "request 3 answered", |cx| {
            asked_now(cx).is_none()
        });
        assert!(is_live(window, cx));
        assert_eq!(held(window, cx), 0);
    }

    #[gpui_kit::test]
    fn no_scrollback_or_no_size_moves_nothing(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("scroll-alternate", tree_on(3), json!({}));
        let mut terminal = hundred_lines();
        terminal.write(b"\x1b[?1049h\x1b[Hfull screen");
        assert_eq!(terminal.history_len().unwrap(), 0);
        let screen = terminal.screen_bytes().unwrap();
        let (window, marker) = root_showing(&daemon, &screen, cx);
        run_until(window, cx, "the alternate screen", |cx| {
            shown(window, cx)[0] == "full screen"
        });
        wheel(window, lines(-5.), cx);
        wheel(window, lines(10.), cx);
        daemon.wait_for("the probe", |received| rows_asked(received).len() == 1);
        let output = |text: &[u8]| {
            daemon.send_frame(&Frame {
                tab: 3,
                bytes: text.to_vec(),
            })
        };
        output(b"\x1b[2Hstill live");
        run_until(window, cx, "output while the probe is out", |cx| {
            shown(window, cx)[1] == "still live"
        });
        daemon.serve_rows(terminal);
        daemon.send(&DaemonMessage::Rows {
            id: 1,
            tab: 3,
            from: 0,
            count: 0,
            history: 0,
        });
        daemon.send_frame(&Frame {
            tab: 3,
            bytes: Vec::new(),
        });
        run_until(window, cx, "the answer", |cx| {
            with_view(window, cx, |view| view.asked.is_none()) && is_live(window, cx)
        });
        for _ in 0..5 {
            wheel(window, lines(10.), cx);
        }
        assert_eq!(
            rows_asked(&received_by(&daemon, &marker, 1001)),
            [(1, 0, 0)],
            "no probe until output comes"
        );

        output(b"\x1b[3Hmore");
        run_until(window, cx, "more on row 2", |cx| {
            shown(window, cx)[2] == "more"
        });
        for _ in 0..5 {
            wheel(window, lines(10.), cx);
        }
        run_until(window, cx, "the second answer", |cx| {
            with_view(window, cx, |view| view.asked.is_none()) && is_live(window, cx)
        });
        assert_eq!(shown(window, cx)[0], "full screen");
        assert_eq!(
            rows_asked(&received_by(&daemon, &marker, 1002)),
            [(1, 0, 0), (2, 0, 0)],
            "one probe for output and a gesture"
        );

        let bare = FakeDaemon::start("scroll-unsized", empty_tree(), json!({}));
        let client = Rc::new(Link::new(bare.connect()));
        let view_client = Rc::clone(&client);
        let no_size = cx.open_window(size(px(0.), px(0.)), |_, cx| {
            TerminalView::new(TabId(3), view_client, Config::default(), cx).unwrap()
        });
        draw(no_size, cx);
        no_size
            .update(cx, |view, _, cx| view.scroll_rows(10, cx))
            .unwrap();
        assert_eq!(rows_asked(&received_by_now(&bare, &client)), []);
    }

    /// The app's way to a window: `open_app_window` with the size `main.rs`
    /// passes, which wraps `RootView` in gpui-base's `Root`. Sized to 80 by
    /// 24 cells afterwards.
    #[gpui_kit::test]
    async fn the_wheel_and_a_key_work_in_a_window_opened_as_the_app_does(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let daemon = FakeDaemon::start("scroll-app-window", tree_on(3), json!({}));
        let terminal = hundred_lines();
        let screen = terminal.screen_bytes().unwrap();
        daemon.serve_rows(terminal);
        let client = daemon.connect();
        let writer = client.try_clone().unwrap();
        let marker = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let opening = cx.update(|cx| {
            open_app_window(None, &Config::default(), cx, move |_, cx| {
                cx.new(|cx| RootView::new(Config::default(), writer, TabId(3), inbox, cx))
            })
        });
        let (window, root) = opening.await.unwrap();
        cx.simulate_window_resize(window, pane_window_size(80, 24, cx));
        draw(window, cx);
        daemon.wait_for("attach", |received| attaches(received) == 1);
        daemon.send_screen(3, &screen);
        let rows = |cx: &mut TestAppContext| {
            root.read_with(cx, |root, cx| {
                let view = root.terminal().unwrap().read(cx);
                let shown = view.shown();
                let rows: Vec<String> = (0..shown.rows())
                    .map(|row| shown.row_text(row).trim_end().to_owned())
                    .collect();
                (rows, matches!(view.scroll, Scroll::Live), view.asked)
            })
        };
        run_until(window, cx, "n100 on row 22", |cx| {
            rows(cx).0.get(22).is_some_and(|row| row == "n100")
        });

        VisualTestContext::from_window(window, cx).simulate_event(ScrollEvent {
            position: point(px(SIDEBAR_WIDTH + 40.), px(40.)),
            delta: lines(10.),
            ..Default::default()
        });
        run_until(window, cx, "n68 on top", |cx| {
            let (shown, _, asked) = rows(cx);
            asked.is_none() && shown[0] == "n68"
        });
        let (shown, _, _) = rows(cx);
        assert!(holding(&shown, 91) && !holding(&shown, 92), "{shown:?}");

        cx.simulate_keystrokes(window, "a");
        run_until(window, cx, "live with n100", |cx| {
            let (shown, live, _) = rows(cx);
            live && shown[22] == "n100"
        });
        let expected: [&[u8]; 1] = [b"a"];
        assert_eq!(inputs(&received_by(&daemon, &marker, 1001)), expected);
    }

    fn centre(
        window: WindowHandle<RootView>,
        col: u16,
        row: u16,
        cx: &mut TestAppContext,
    ) -> Point<Pixels> {
        with_view(window, cx, |view| view.cell_centre(col, row))
    }

    fn selection(window: WindowHandle<RootView>, cx: &mut TestAppContext) -> Option<String> {
        with_view(window, cx, |view| {
            view.mirror
                .has_selection()
                .then(|| view.mirror.selection_text().unwrap())
        })
    }

    fn mouse(window: WindowHandle<RootView>, cx: &mut TestAppContext) -> VisualTestContext {
        VisualTestContext::from_window(window.into(), cx)
    }

    fn left_drag(
        window: WindowHandle<RootView>,
        from: Point<Pixels>,
        to: Point<Pixels>,
        cx: &mut TestAppContext,
    ) {
        let mut mouse = mouse(window, cx);
        mouse.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
    }

    /// A `RootView` on `daemon` showing `hello world`, its terminal given
    /// `modes` as output after it.
    fn hello(
        daemon: &FakeDaemon,
        modes: &[u8],
        cx: &mut TestAppContext,
    ) -> (WindowHandle<RootView>, Client) {
        let (window, marker) = root_showing(daemon, b"hello world", cx);
        daemon.send_frame(&Frame {
            tab: 3,
            bytes: [modes, b"\r\nready"].concat(),
        });
        run_until(window, cx, "ready on row 1", |cx| {
            shown(window, cx)[1] == "ready"
        });
        (window, marker)
    }

    #[gpui_kit::test]
    fn a_screen_a_resize_scrolling_back_and_a_left_press_clear_the_selection(
        cx: &mut TestAppContext,
    ) {
        let (daemon, window, _) = scrolling_view("select-clear", cx);
        let select = |cx: &mut TestAppContext| {
            let (from, to) = (centre(window, 0, 22, cx), centre(window, 2, 22, cx));
            left_drag(window, from, to, cx);
            assert_eq!(selection(window, cx).as_deref(), Some("n10"));
        };

        select(cx);
        let right = centre(window, 5, 5, cx);
        mouse(window, cx).simulate_click(right, Modifiers::none());
        assert_eq!(selection(window, cx), None, "a left press");

        select(cx);
        mouse(window, cx).simulate_mouse_down(right, MouseButton::Right, Modifiers::none());
        mouse(window, cx).simulate_mouse_up(right, MouseButton::Right, Modifiers::none());
        assert!(selection(window, cx).is_some(), "a right press leaves it");

        scroll_to(window, 10., "n68", cx);
        assert_eq!(selection(window, cx), None, "scrolling back");
        let (from, to) = (centre(window, 0, 0, cx), centre(window, 2, 0, cx));
        left_drag(window, from, to, cx);
        assert_eq!(selection(window, cx), None, "a drag while scrolled back");
        cx.simulate_keystrokes(window.into(), "a");
        run_until(window, cx, "live", |cx| is_live(window, cx));

        select(cx);
        cx.simulate_window_resize(window.into(), pane_window_size(100, 30, cx));
        draw(window, cx);
        assert_eq!(selection(window, cx), None, "a resize");
        cx.simulate_window_resize(window.into(), pane_window_size(80, 24, cx));
        draw(window, cx);

        daemon.send_screen(3, &hundred_lines().screen_bytes().unwrap());
        run_until(window, cx, "n100 on row 22", |cx| {
            shown(window, cx)[22] == "n100"
        });
        select(cx);
        daemon.send_screen(3, b"fresh");
        run_until(window, cx, "fresh", |cx| shown(window, cx)[0] == "fresh");
        assert_eq!(selection(window, cx), None, "a screen");
    }

    #[gpui_kit::test]
    fn a_drag_out_of_the_view_holds_to_its_edge_and_ends_released_outside(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("select-outside", tree_on(3), json!({}));
        let (window, _) = hello(&daemon, b"", cx);
        let from = centre(window, 6, 0, cx);
        let far = point(px(-50.), px(5000.));
        let mut mouse = mouse(window, cx);
        mouse.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_move(far, MouseButton::Left, Modifiers::none());
        assert_eq!(
            selection(window, cx).as_deref(),
            Some("world\nready"),
            "held to column 0 of the last row"
        );
        let back = centre(window, 10, 0, cx);
        let mut mouse = self::mouse(window, cx);
        mouse.simulate_mouse_move(back, MouseButton::Left, Modifiers::none());
        assert_eq!(selection(window, cx).as_deref(), Some("world"));
        mouse.simulate_mouse_up(far, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_move(centre(window, 0, 1, cx), None, Modifiers::none());
        assert_eq!(
            selection(window, cx).as_deref(),
            Some("world"),
            "the drag ended"
        );
    }

    #[gpui_kit::test]
    fn a_report_drag_out_of_the_view_reports_its_edge_and_the_release_there(
        cx: &mut TestAppContext,
    ) {
        let daemon = FakeDaemon::start("report-outside", tree_on(3), json!({}));
        let (window, marker) = hello(&daemon, b"\x1b[?1002h\x1b[?1006h", cx);
        let from = centre(window, 6, 0, cx);
        let far = point(px(-50.), px(5000.));
        let mut mouse = mouse(window, cx);
        mouse.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_move(far, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_move(
            far + point(px(3.), px(0.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        mouse.simulate_mouse_up(far, MouseButton::Left, Modifiers::none());
        let expected: [&[u8]; 3] = [b"\x1b[<0;7;1M", b"\x1b[<32;1;24M", b"\x1b[<0;1;24m"];
        assert_eq!(inputs(&received_by(&daemon, &marker, 1001)), expected);
        assert_eq!(selection(window, cx), None);
    }

    #[gpui_kit::test]
    fn motion_sends_one_report_per_cell_crossed(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("report-motion", tree_on(3), json!({}));
        let (window, marker) = hello(&daemon, b"\x1b[?1003h\x1b[?1006h", cx);
        let (first, second) = (centre(window, 4, 2, cx), centre(window, 5, 2, cx));
        let mut mouse = mouse(window, cx);
        for step in 0..200 {
            let at = if step < 100 { first } else { second };
            mouse.simulate_mouse_move(
                at + point(px(step as f32 % 3.), px(0.)),
                None,
                Modifiers::none(),
            );
        }
        let expected: [&[u8]; 2] = [b"\x1b[<35;5;3M", b"\x1b[<35;6;3M"];
        assert_eq!(inputs(&received_by(&daemon, &marker, 1001)), expected);
    }

    #[gpui_kit::test]
    fn tracking_turned_off_mid_drag_reports_nothing_more_and_selects_nothing(
        cx: &mut TestAppContext,
    ) {
        let daemon = FakeDaemon::start("report-off", tree_on(3), json!({}));
        let (window, marker) = hello(&daemon, b"\x1b[?1002h\x1b[?1006h", cx);
        let from = centre(window, 0, 0, cx);
        mouse(window, cx).simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        daemon.send_frame(&Frame {
            tab: 3,
            bytes: b"\x1b[?1002l\r\noff".to_vec(),
        });
        run_until(window, cx, "off on row 2", |cx| {
            shown(window, cx)[2] == "off"
        });
        let to = centre(window, 4, 0, cx);
        let mut mouse = mouse(window, cx);
        mouse.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        let expected: [&[u8]; 1] = [b"\x1b[<0;1;1M"];
        assert_eq!(inputs(&received_by(&daemon, &marker, 1001)), expected);
        assert_eq!(selection(window, cx), None);
    }

    #[gpui_kit::test]
    fn the_wheel_with_tracking_on_sends_at_most_a_screen_of_steps(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("report-wheel", tree_on(3), json!({}));
        let (window, marker) = hello(&daemon, b"\x1b[?1000h\x1b[?1006h", cx);
        mouse(window, cx).simulate_event(ScrollEvent {
            position: centre(window, 1, 1, cx),
            delta: lines(-1e9),
            ..Default::default()
        });
        let received = received_by(&daemon, &marker, 1001);
        assert_eq!(inputs(&received), [b"\x1b[<65;2;2M".repeat(24)]);
        assert_eq!(rows_asked(&received), []);
    }

    #[gpui_kit::test]
    fn a_view_dropped_mid_drag_reports_nothing_more(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("report-dropped", tree_on(3), json!({}));
        let (window, marker) = hello(&daemon, b"\x1b[?1002h\x1b[?1006h", cx);
        let (from, to) = (centre(window, 0, 0, cx), centre(window, 4, 0, cx));
        mouse(window, cx).simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        daemon.send(&DaemonMessage::Tree {
            tree: serde_json::from_value(empty_tree()).unwrap(),
        });
        let detach = Received::Message(ClientMessage::Detach { tab: 3 });
        let mut gone = false;
        run_until(window, cx, "the detach", |_| {
            gone = gone || daemon.received().contains(&detach);
            gone
        });
        let mut mouse = mouse(window, cx);
        mouse.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        let expected: [&[u8]; 1] = [b"\x1b[<0;1;1M"];
        assert_eq!(inputs(&received_by(&daemon, &marker, 1001)), expected);
    }

    #[gpui_kit::test]
    fn a_paste_to_a_gisd_that_reads_nothing_blocks_the_ui_once_then_is_dropped(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (client, stop, daemon) = deaf_daemon("paste-deaf");
        let writer = client.try_clone().unwrap();
        let inbox = read_daemon(client).unwrap();
        let watch = inbox.watch();
        let window = cx.open_window(window_size(80, 24, cx), |_, cx| {
            RootView::new(Config::default(), writer, TabId(3), inbox, cx)
        });
        draw(window, cx);
        cx.write_to_clipboard(ClipboardItem::new_string("x".repeat(PASTE_LIMIT)));
        let paste = |cx: &mut TestAppContext| {
            let started = Instant::now();
            cx.simulate_keystrokes(window.into(), "cmd-v");
            started.elapsed()
        };
        let blocked = paste(cx);
        assert!(
            blocked >= WRITE_TIMEOUT && blocked < WRITE_TIMEOUT * 2,
            "the UI waited {blocked:?}"
        );
        run_until(window, cx, "the reader's end", |_| watch.ended());
        assert!(paste(cx) < WRITE_TIMEOUT);
        stop.send(()).unwrap();
        daemon.join().unwrap();
    }

    #[gpui_kit::test]
    fn input_the_apps_window_registers_reaches_the_shell_as_one_frame(cx: &mut TestAppContext) {
        let daemon = FakeDaemon::start("app-window-input", tree_on(3), json!({}));
        let (window, _, marker) = app_window(&daemon, Config::default(), cx);
        cx.simulate_input(window, "é");
        let expected: [&[u8]; 1] = ["é".as_bytes()];
        assert_eq!(inputs(&received_by(&daemon, &marker, 1001)), expected);
    }
}

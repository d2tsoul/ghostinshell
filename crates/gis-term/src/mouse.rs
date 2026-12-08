use libghostty_vt::Error;
use libghostty_vt::key::Mods;
use libghostty_vt::mouse::{Encoder, EncoderSize, Event, Position};

pub use libghostty_vt::mouse::{Action as MouseAction, Button as MouseButton};

use crate::Terminal;

/// One mouse event over a terminal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MouseEvent {
    pub action: MouseAction,
    /// The button pressed or released, or held during a motion; none for a
    /// motion with no button held. A wheel step up is a press of
    /// `MouseButton::Four`, down of `MouseButton::Five`.
    pub button: Option<MouseButton>,
    /// Where the pointer is, in cells from the terminal's top left corner:
    /// `(4.5, 2.5)` is the middle of column 4, row 2. Negative, or past the
    /// last cell, when the pointer is outside the terminal.
    pub at: (f32, f32),
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

/// Turns mouse events into the reports a program that turned mouse tracking
/// on reads, in the terminal's tracking mode and format: nothing while
/// tracking is off. A motion in the cell of the last report writes nothing,
/// so a drag writes at most one report per cell it crosses; mode 1016
/// reports pixels and writes every motion. It keeps one libghostty-vt
/// encoder and one event and reuses them.
pub struct MouseEncoder {
    encoder: Encoder<'static>,
    event: Event<'static>,
}

impl MouseEncoder {
    pub fn new() -> Result<MouseEncoder, Error> {
        let mut encoder = Encoder::new()?;
        encoder.set_track_last_cell(true);
        Ok(MouseEncoder {
            encoder,
            event: Event::new()?,
        })
    }

    /// Appends to `out` what `event` reports in `terminal`'s current modes.
    /// `cell` is the size of a cell in whole pixels, the grid that mode 1016
    /// reports pixels of. Outside the terminal, a motion with a button held
    /// and a release report the nearest edge cell; anything else there
    /// reports nothing.
    pub fn encode(
        &mut self,
        terminal: &Terminal,
        cell: (u32, u32),
        event: &MouseEvent,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let vt = terminal.vt();
        let (cols, rows) = (u32::from(vt.cols()?), u32::from(vt.rows()?));
        self.encoder
            .set_options_from_terminal(vt)
            .set_any_button_pressed(event.action != MouseAction::Release && event.button.is_some())
            .set_size(EncoderSize {
                screen_width: cols * cell.0,
                screen_height: rows * cell.1,
                cell_width: cell.0,
                cell_height: cell.1,
                ..EncoderSize::default()
            })?;
        let mut mods = Mods::empty();
        mods.set(Mods::SHIFT, event.shift);
        mods.set(Mods::ALT, event.alt);
        mods.set(Mods::CTRL, event.ctrl);
        self.event
            .set_action(event.action)
            .set_button(event.button)
            .set_mods(mods)
            .set_position(Position {
                x: event.at.0 * cell.0 as f32,
                y: event.at.1 * cell.1 as f32,
            });
        self.encoder.encode_to_vec(&self.event, out)
    }
}

#[cfg(test)]
mod tests {
    use super::{MouseAction, MouseButton, MouseEncoder, MouseEvent};
    use crate::Terminal;

    const CELL: (u32, u32) = (8, 17);

    fn terminal(modes: &[u8]) -> Terminal {
        let mut terminal = Terminal::new(80, 24, 0).unwrap();
        terminal.write(modes);
        terminal
    }

    fn event(action: MouseAction, button: Option<MouseButton>, at: (f32, f32)) -> MouseEvent {
        MouseEvent {
            action,
            button,
            at,
            shift: false,
            alt: false,
            ctrl: false,
        }
    }

    fn press(col: u16, row: u16) -> MouseEvent {
        event(
            MouseAction::Press,
            Some(MouseButton::Left),
            centre(col, row),
        )
    }

    fn release(col: u16, row: u16) -> MouseEvent {
        event(
            MouseAction::Release,
            Some(MouseButton::Left),
            centre(col, row),
        )
    }

    fn centre(col: u16, row: u16) -> (f32, f32) {
        (f32::from(col) + 0.5, f32::from(row) + 0.5)
    }

    /// Each event's report, one per event.
    fn reports(terminal: &Terminal, events: &[MouseEvent]) -> Vec<Vec<u8>> {
        let mut encoder = MouseEncoder::new().unwrap();
        events
            .iter()
            .map(|event| {
                let mut out = Vec::new();
                encoder.encode(terminal, CELL, event, &mut out).unwrap();
                out
            })
            .collect()
    }

    /// The reports that are not empty, as text.
    fn written(terminal: &Terminal, events: &[MouseEvent]) -> Vec<String> {
        reports(terminal, events)
            .into_iter()
            .filter(|report| !report.is_empty())
            .map(|report| String::from_utf8_lossy(&report).into_owned())
            .collect()
    }

    fn criterion_1_events() -> Vec<MouseEvent> {
        let drag = |at| event(MouseAction::Motion, Some(MouseButton::Left), at);
        let mut events = vec![press(4, 2)];
        events.extend((0..100).map(|n| drag((4.0 + n as f32 / 100., 2.5))));
        events.push(drag(centre(5, 2)));
        events.push(release(5, 2));
        events.push(event(
            MouseAction::Press,
            Some(MouseButton::Four),
            centre(0, 0),
        ));
        events
    }

    #[test]
    fn criterion_1_a_drag_reports_once_per_cell_and_a_fresh_terminal_nothing() {
        let tracking = terminal(b"\x1b[?1002h\x1b[?1006h");
        assert!(tracking.mouse_tracking());
        assert_eq!(
            written(&tracking, &criterion_1_events()),
            [
                "\x1b[<0;5;3M",
                "\x1b[<32;6;3M",
                "\x1b[<0;6;3m",
                "\x1b[<64;1;1M"
            ]
        );
        let fresh = terminal(b"");
        assert!(!fresh.mouse_tracking());
        assert_eq!(written(&fresh, &criterion_1_events()), [] as [&str; 0]);
    }

    #[test]
    fn each_format_and_mode_reports_as_the_library_encodes_it() {
        let click = [press(4, 2), release(4, 2)];
        let cases: [(&[u8], [&[u8]; 2]); 5] = [
            (b"\x1b[?1000h", [b"\x1b[M %#", b"\x1b[M#%#"]),
            (b"\x1b[?1000h\x1b[?1005h", [b"\x1b[M %#", b"\x1b[M#%#"]),
            (
                b"\x1b[?1000h\x1b[?1015h",
                [b"\x1b[32;5;3M", b"\x1b[35;5;3M"],
            ),
            (
                b"\x1b[?1000h\x1b[?1006h",
                [b"\x1b[<0;5;3M", b"\x1b[<0;5;3m"],
            ),
            (
                b"\x1b[?1000h\x1b[?1016h",
                [b"\x1b[<0;36;43M", b"\x1b[<0;36;43m"],
            ),
        ];
        for (modes, expected) in cases {
            assert_eq!(
                reports(&terminal(modes), &click),
                expected,
                "{}",
                modes.escape_ascii()
            );
        }
        let x10 = terminal(b"\x1b[?9h");
        assert_eq!(reports(&x10, &click), [b"\x1b[M %#".to_vec(), Vec::new()]);
        let mut far = Terminal::new(250, 24, 0).unwrap();
        far.write(b"\x1b[?1000h\x1b[?1005h");
        assert_eq!(
            reports(&far, &[press(200, 2)]),
            ["\x1b[M \u{e9}#".as_bytes()],
            "1005 writes a column past 95 as UTF-8"
        );
    }

    #[test]
    fn motion_without_a_button_only_in_mode_1003_and_only_over_the_terminal() {
        let hover = |at| event(MouseAction::Motion, None, at);
        let moves = [hover(centre(1, 1)), hover(centre(2, 1)), hover((-3., 1.5))];
        assert_eq!(
            written(&terminal(b"\x1b[?1002h\x1b[?1006h"), &moves),
            [] as [&str; 0]
        );
        assert_eq!(
            written(&terminal(b"\x1b[?1003h\x1b[?1006h"), &moves),
            ["\x1b[<35;2;2M", "\x1b[<35;3;2M"]
        );
    }

    #[test]
    fn a_drag_outside_reports_the_edge_cell_and_the_release_there() {
        let tracking = terminal(b"\x1b[?1002h\x1b[?1006h");
        let drag = |at| event(MouseAction::Motion, Some(MouseButton::Left), at);
        let outside = (-5., 30.);
        assert_eq!(
            written(
                &tracking,
                &[
                    press(4, 2),
                    drag(outside),
                    drag((95., -2.)),
                    event(MouseAction::Release, Some(MouseButton::Left), (95., -2.)),
                ]
            ),
            [
                "\x1b[<0;5;3M",
                "\x1b[<32;1;24M",
                "\x1b[<32;80;1M",
                "\x1b[<0;80;1m"
            ]
        );
    }

    #[test]
    fn modifiers_and_buttons_change_the_code() {
        let tracking = terminal(b"\x1b[?1000h\x1b[?1006h");
        let mut right = event(MouseAction::Press, Some(MouseButton::Right), centre(0, 0));
        right.ctrl = true;
        right.alt = true;
        let wheel_down = event(MouseAction::Press, Some(MouseButton::Five), centre(0, 0));
        assert_eq!(
            written(&tracking, &[right, wheel_down]),
            ["\x1b[<26;1;1M", "\x1b[<65;1;1M"]
        );
    }

    #[test]
    fn pixels_in_mode_1016_report_every_motion() {
        let pixels = terminal(b"\x1b[?1002h\x1b[?1016h");
        let drag = |x| event(MouseAction::Motion, Some(MouseButton::Left), (x, 2.5));
        assert_eq!(
            written(&pixels, &[press(4, 2), drag(4.5), drag(4.75)]),
            ["\x1b[<0;36;43M", "\x1b[<32;36;43M", "\x1b[<32;38;43M"]
        );
    }
}

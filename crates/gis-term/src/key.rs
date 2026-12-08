use libghostty_vt::Error;
use libghostty_vt::key::{Action, Encoder, Event, Key, Mods};

use crate::Terminal;

/// One key pressed, as GPUI reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyPress<'a> {
    /// GPUI's name for the key: `a`, `enter`, `up`, `f5`, `space`.
    pub key: &'a str,
    /// The text the key types in the current layout, such as `a` or `A`.
    pub text: Option<&'a str>,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub cmd: bool,
    /// The key is held and the system repeats it.
    pub repeat: bool,
}

/// Turns key presses into the bytes a shell reads, in a terminal's modes.
/// It keeps one libghostty-vt encoder and one event and reuses them: a key
/// allocates only the event's copy of its text.
pub struct KeyEncoder {
    encoder: Encoder<'static>,
    event: Event<'static>,
}

impl KeyEncoder {
    pub fn new() -> Result<KeyEncoder, Error> {
        Ok(KeyEncoder {
            encoder: Encoder::new()?,
            event: Event::new()?,
        })
    }

    /// Appends to `out` what `press` sends in `terminal`'s current modes,
    /// Kitty keyboard protocol included; nothing for a key that sends nothing,
    /// such as a modifier alone or an unknown key without text.
    pub fn encode(
        &mut self,
        terminal: &Terminal,
        press: &KeyPress<'_>,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        self.encoder.set_options_from_terminal(terminal.vt());
        let named = key_of(press.key);
        // GPUI names a shifted character such as `@` and drops shift; the
        // key was still pressed with shift.
        let shift = press.shift || named.shift_in_name;
        let mut mods = Mods::empty();
        mods.set(Mods::CTRL, press.ctrl);
        mods.set(Mods::ALT, press.alt);
        mods.set(Mods::SHIFT, shift);
        mods.set(Mods::SUPER, press.cmd);
        // The encoder wants the text a layout types, never a control
        // character or a macOS function key's private-use character, and a
        // modifier types none.
        let is_modifier = matches!(
            named.key,
            Key::ShiftLeft | Key::ControlLeft | Key::AltLeft | Key::MetaLeft | Key::Fn
        );
        let mut typed = [0; 4];
        let text = press
            .text
            .filter(|text| {
                !is_modifier && !text.chars().any(|c| c.is_control() || is_private_use(c))
            })
            .or_else(|| {
                // With ctrl held GPUI gives no text, and the encoder needs the
                // text the key types without ctrl to choose its bytes.
                let c = if shift {
                    named.shifted
                } else {
                    named.unshifted
                };
                c.filter(|_| press.ctrl)
                    .map(|c| &*c.encode_utf8(&mut typed))
            });
        let consumed = if shift && text.is_some() {
            Mods::SHIFT
        } else {
            Mods::empty()
        };
        self.event
            .set_action(if press.repeat {
                Action::Repeat
            } else {
                Action::Press
            })
            .set_key(named.key)
            .set_mods(mods)
            .set_consumed_mods(consumed)
            .set_unshifted_codepoint(named.unshifted.unwrap_or('\0'))
            .set_utf8(text);
        self.encoder.encode_to_vec(&self.event, out)
    }
}

fn is_private_use(c: char) -> bool {
    ('\u{E000}'..='\u{F8FF}').contains(&c)
}

/// A key as GPUI names it, read on a US layout (*first value*): other
/// layouts give GPUI's text whenever ctrl is not held.
#[derive(Clone, Copy)]
struct Named {
    key: Key,
    /// The character the key types without shift.
    unshifted: Option<char>,
    /// The character the key types with shift.
    shifted: Option<char>,
    /// The name is the shifted character, such as `@` for the `2` key.
    shift_in_name: bool,
}

impl Named {
    fn plain(key: Key) -> Named {
        Named {
            key,
            unshifted: None,
            shifted: None,
            shift_in_name: false,
        }
    }
}

/// The characters each US punctuation and digit key types, without and with
/// shift.
const US_SHIFTED: [(char, char, Key); 21] = [
    ('`', '~', Key::Backquote),
    ('1', '!', Key::Digit1),
    ('2', '@', Key::Digit2),
    ('3', '#', Key::Digit3),
    ('4', '$', Key::Digit4),
    ('5', '%', Key::Digit5),
    ('6', '^', Key::Digit6),
    ('7', '&', Key::Digit7),
    ('8', '*', Key::Digit8),
    ('9', '(', Key::Digit9),
    ('0', ')', Key::Digit0),
    ('-', '_', Key::Minus),
    ('=', '+', Key::Equal),
    ('[', '{', Key::BracketLeft),
    (']', '}', Key::BracketRight),
    ('\\', '|', Key::Backslash),
    (';', ':', Key::Semicolon),
    ('\'', '"', Key::Quote),
    (',', '<', Key::Comma),
    ('.', '>', Key::Period),
    ('/', '?', Key::Slash),
];

const LETTERS: [Key; 26] = [
    Key::A,
    Key::B,
    Key::C,
    Key::D,
    Key::E,
    Key::F,
    Key::G,
    Key::H,
    Key::I,
    Key::J,
    Key::K,
    Key::L,
    Key::M,
    Key::N,
    Key::O,
    Key::P,
    Key::Q,
    Key::R,
    Key::S,
    Key::T,
    Key::U,
    Key::V,
    Key::W,
    Key::X,
    Key::Y,
    Key::Z,
];

fn key_of(name: &str) -> Named {
    let key = match name {
        "enter" => Key::Enter,
        "escape" => Key::Escape,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "delete" => Key::Delete,
        "insert" => Key::Insert,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "up" => Key::ArrowUp,
        "down" => Key::ArrowDown,
        "left" => Key::ArrowLeft,
        "right" => Key::ArrowRight,
        "space" => {
            return Named {
                key: Key::Space,
                unshifted: Some(' '),
                shifted: Some(' '),
                shift_in_name: false,
            };
        }
        "shift" => Key::ShiftLeft,
        "control" => Key::ControlLeft,
        "alt" => Key::AltLeft,
        "platform" => Key::MetaLeft,
        "function" => Key::Fn,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        "f13" => Key::F13,
        "f14" => Key::F14,
        "f15" => Key::F15,
        "f16" => Key::F16,
        "f17" => Key::F17,
        "f18" => Key::F18,
        "f19" => Key::F19,
        "f20" => Key::F20,
        "f21" => Key::F21,
        "f22" => Key::F22,
        "f23" => Key::F23,
        "f24" => Key::F24,
        _ => {
            let mut chars = name.chars();
            return match (chars.next(), chars.next()) {
                (Some(c), None) => key_of_char(c),
                _ => Named::plain(Key::Unidentified),
            };
        }
    };
    Named::plain(key)
}

fn key_of_char(c: char) -> Named {
    if c.is_ascii_lowercase() {
        return Named {
            key: LETTERS[usize::from(c as u8 - b'a')],
            unshifted: Some(c),
            shifted: Some(c.to_ascii_uppercase()),
            shift_in_name: false,
        };
    }
    for (unshifted, shifted, key) in US_SHIFTED {
        if c == unshifted || c == shifted {
            return Named {
                key,
                unshifted: Some(unshifted),
                shifted: Some(shifted),
                shift_in_name: c == shifted,
            };
        }
    }
    Named {
        key: Key::Unidentified,
        unshifted: Some(c),
        shifted: Some(c),
        shift_in_name: false,
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyEncoder, KeyPress, key_of};
    use crate::Terminal;

    fn press(key: &str) -> KeyPress<'_> {
        KeyPress {
            key,
            ..KeyPress::default()
        }
    }

    fn typed<'a>(key: &'a str, text: &'a str) -> KeyPress<'a> {
        KeyPress {
            text: Some(text),
            ..press(key)
        }
    }

    fn encode(encoder: &mut KeyEncoder, terminal: &Terminal, press: KeyPress<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        encoder.encode(terminal, &press, &mut out).unwrap();
        out
    }

    fn fresh() -> (KeyEncoder, Terminal) {
        (
            KeyEncoder::new().unwrap(),
            Terminal::new(80, 24, 0).unwrap(),
        )
    }

    #[test]
    fn criterion_1_letters_enter_ctrl_c_and_up() {
        let (mut encoder, terminal) = fresh();
        let ctrl_c = KeyPress {
            ctrl: true,
            ..press("c")
        };
        let bytes: Vec<Vec<u8>> = [typed("a", "a"), press("enter"), ctrl_c, press("up")]
            .into_iter()
            .map(|press| encode(&mut encoder, &terminal, press))
            .collect();
        assert_eq!(bytes, [&b"a"[..], b"\r", b"\x03", b"\x1b[A"]);
    }

    #[test]
    fn criterion_2_up_follows_cursor_key_application_mode() {
        let (mut encoder, mut terminal) = fresh();
        terminal.write(b"\x1b[?1h");
        assert_eq!(encode(&mut encoder, &terminal, press("up")), b"\x1bOA");
        terminal.write(b"\x1b[?1l");
        assert_eq!(encode(&mut encoder, &terminal, press("up")), b"\x1b[A");
    }

    #[test]
    fn criterion_3_escape_follows_the_kitty_keyboard_protocol() {
        let (mut encoder, mut terminal) = fresh();
        terminal.write(b"\x1b[>1u");
        assert_eq!(
            encode(&mut encoder, &terminal, press("escape")),
            b"\x1b[27u"
        );
        terminal.write(b"\x1b[<u");
        assert_eq!(encode(&mut encoder, &terminal, press("escape")), b"\x1b");
    }

    #[test]
    fn encode_appends_to_what_out_holds() {
        let (mut encoder, terminal) = fresh();
        let mut out = b"x".to_vec();
        encoder
            .encode(&terminal, &typed("a", "a"), &mut out)
            .unwrap();
        encoder.encode(&terminal, &press("up"), &mut out).unwrap();
        assert_eq!(out, b"xa\x1b[A");
    }

    #[test]
    fn shift_alt_and_ctrl_combinations() {
        let (mut encoder, terminal) = fresh();
        let shift_a = KeyPress {
            shift: true,
            ..typed("a", "A")
        };
        let shift_up = KeyPress {
            shift: true,
            ..press("up")
        };
        let alt_left = KeyPress {
            alt: true,
            ..press("left")
        };
        let ctrl_enter = KeyPress {
            ctrl: true,
            ..press("enter")
        };
        let shift_tab = KeyPress {
            shift: true,
            ..press("tab")
        };
        let ctrl_alt_x = KeyPress {
            ctrl: true,
            alt: true,
            ..press("x")
        };
        let cases: [(KeyPress, &[u8]); 6] = [
            (ctrl_alt_x, b"\x1b\x18"),
            (shift_a, b"A"),
            (shift_up, b"\x1b[1;2A"),
            (alt_left, b"\x1b[1;3D"),
            (ctrl_enter, b"\x1b[27;5;13~"),
            (shift_tab, b"\x1b[Z"),
        ];
        for (press, expected) in cases {
            assert_eq!(
                encode(&mut encoder, &terminal, press),
                expected,
                "{press:?}"
            );
        }
    }

    #[test]
    fn function_keys_and_editing_keys() {
        let (mut encoder, terminal) = fresh();
        let cases: [(&str, &[u8]); 8] = [
            ("f1", b"\x1bOP"),
            ("f5", b"\x1b[15~"),
            ("f12", b"\x1b[24~"),
            ("backspace", b"\x7f"),
            ("delete", b"\x1b[3~"),
            ("home", b"\x1b[H"),
            ("pagedown", b"\x1b[6~"),
            ("tab", b"\t"),
        ];
        for (key, expected) in cases {
            assert_eq!(
                encode(&mut encoder, &terminal, press(key)),
                expected,
                "{key}"
            );
        }
    }

    #[test]
    fn keys_that_send_nothing() {
        let (mut encoder, terminal) = fresh();
        for key in [
            "a", "shift", "control", "alt", "platform", "function", "f35", "",
        ] {
            assert_eq!(encode(&mut encoder, &terminal, press(key)), b"", "{key:?}");
        }
    }

    #[test]
    fn a_modifier_alone_sends_nothing_even_with_text() {
        let (mut encoder, terminal) = fresh();
        for key in ["shift", "control", "alt", "platform", "function"] {
            assert_eq!(
                encode(&mut encoder, &terminal, typed(key, key)),
                b"",
                "{key}"
            );
        }
    }

    #[test]
    fn text_goes_out_whole_whatever_the_key() {
        let (mut encoder, terminal) = fresh();
        let cases = [
            typed("é", "é"),
            typed("1", "!"),
            typed("", "👍"),
            typed("unknown-key", "日本"),
            typed("a", "a\u{301}"),
        ];
        for press in cases {
            let text = press.text.unwrap();
            assert_eq!(
                encode(&mut encoder, &terminal, press),
                text.as_bytes(),
                "{press:?}"
            );
        }
    }

    #[test]
    fn control_text_is_left_to_the_key() {
        let (mut encoder, terminal) = fresh();
        assert_eq!(encode(&mut encoder, &terminal, typed("enter", "\n")), b"\r");
        assert_eq!(
            encode(&mut encoder, &terminal, typed("up", "\u{F700}")),
            b"\x1b[A"
        );
    }

    fn ctrl(key: &str) -> KeyPress<'_> {
        KeyPress {
            ctrl: true,
            ..press(key)
        }
    }

    fn ctrl_shift(key: &str) -> KeyPress<'_> {
        KeyPress {
            shift: true,
            ..ctrl(key)
        }
    }

    /// GPUI gives no text while ctrl is held, and names a shifted
    /// punctuation key by its shifted character with shift cleared: `@`, not
    /// `shift-2`. The bytes are libghostty-vt's, as Ghostty sends them.
    #[test]
    fn ctrl_keys_without_text_send_ghosttys_bytes() {
        let (mut encoder, terminal) = fresh();
        let cases: [(KeyPress, &[u8]); 21] = [
            (ctrl("@"), b"\x1b[64;5u"),
            (ctrl_shift("2"), b"\x1b[64;5u"),
            (ctrl("space"), b"\x00"),
            (ctrl("2"), b"\x00"),
            (ctrl("a"), b"\x01"),
            (ctrl("z"), b"\x1a"),
            (ctrl_shift("a"), b"\x1b[97;6u"),
            (ctrl_shift("z"), b"\x1b[122;6u"),
            (ctrl("["), b"\x1b[91;5u"),
            (ctrl("\\"), b"\x1c"),
            (ctrl("]"), b"\x1d"),
            (ctrl("^"), b"\x1e"),
            (ctrl("6"), b"\x1e"),
            (ctrl("_"), b"\x1f"),
            (ctrl_shift("-"), b"\x1f"),
            (ctrl("-"), b"\x1b[45;5u"),
            (ctrl("/"), b"\x1f"),
            (ctrl("?"), b"\x7f"),
            (ctrl("8"), b"\x7f"),
            (ctrl("i"), b"\x1b[105;5u"),
            (ctrl("m"), b"\x1b[109;5u"),
        ];
        for (press, expected) in cases {
            assert_eq!(
                encode(&mut encoder, &terminal, press),
                expected,
                "{press:?}"
            );
        }
    }

    #[test]
    fn ctrl_letters_a_to_z_send_c0_bytes_but_i_and_m() {
        let (mut encoder, terminal) = fresh();
        for (i, letter) in ('a'..='z').enumerate() {
            let name = letter.to_string();
            let bytes = encode(&mut encoder, &terminal, ctrl(&name));
            let expected = match letter {
                'i' | 'm' => format!("\x1b[{};5u", u32::from(letter)).into_bytes(),
                _ => vec![i as u8 + 1],
            };
            assert_eq!(bytes, expected, "ctrl+{letter}");
        }
    }

    /// Every key name GPUI delivers for a US keyboard, crossed with the
    /// modifiers, sends something in a fresh terminal, but for the keys
    /// `deliberately_silent` names. The text is what GPUI's simulated input
    /// method gives: the key's character without ctrl or alt, none with them.
    #[test]
    fn every_us_key_with_every_modifier_sends_something() {
        // Option with a character key and no ctrl types what the layout
        // gives it through the input method, and libghostty-vt, like Ghostty
        // on macOS, does not read option as alt for it. The view never
        // encodes such a key.
        let deliberately_silent =
            |press: &KeyPress| press.alt && !press.ctrl && key_of(press.key).unshifted.is_some();
        const NAMED: [&str; 27] = [
            "space",
            "enter",
            "tab",
            "backspace",
            "delete",
            "escape",
            "up",
            "down",
            "left",
            "right",
            "home",
            "end",
            "pageup",
            "pagedown",
            "f1",
            "f2",
            "f3",
            "f4",
            "f5",
            "f6",
            "f7",
            "f8",
            "f9",
            "f10",
            "f11",
            "f12",
            "insert",
        ];
        const CHARACTERS: &str =
            "abcdefghijklmnopqrstuvwxyz0123456789`-=[]\\;',./~!@#$%^&*()_+{}|:\"<>?";
        let characters: Vec<String> = CHARACTERS.chars().map(String::from).collect();
        let names = NAMED
            .iter()
            .copied()
            .chain(characters.iter().map(String::as_str));
        // (ctrl, shift, alt)
        let modifiers = [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, false),
            (false, false, true),
            (true, false, true),
        ];
        let (mut encoder, terminal) = fresh();
        let mut wrong = Vec::new();
        let mut count = 0;
        for name in names {
            for (ctrl, shift, alt) in modifiers {
                let typed = match name {
                    _ if ctrl || alt => None,
                    "space" => Some(" ".to_owned()),
                    "tab" => Some("\t".to_owned()),
                    "enter" => Some("\n".to_owned()),
                    _ if name.chars().count() != 1 => None,
                    _ if shift => Some(name.to_uppercase()),
                    _ => Some(name.to_owned()),
                };
                let press = KeyPress {
                    key: name,
                    text: typed.as_deref(),
                    ctrl,
                    shift,
                    alt,
                    ..KeyPress::default()
                };
                count += 1;
                let sent = !encode(&mut encoder, &terminal, press).is_empty();
                if sent == deliberately_silent(&press) {
                    wrong.push(format!("{press:?} sent: {sent}"));
                }
            }
        }
        assert_eq!(count, 95 * 6);
        assert_eq!(wrong, Vec::<String>::new());
    }

    #[test]
    fn a_repeat_sends_again_and_kitty_reports_it_as_a_repeat() {
        let (mut encoder, mut terminal) = fresh();
        let held = KeyPress {
            repeat: true,
            ..typed("a", "a")
        };
        assert_eq!(encode(&mut encoder, &terminal, held), b"a");
        terminal.write(b"\x1b[>11u");
        assert_eq!(encode(&mut encoder, &terminal, held), b"\x1b[97;1:2u");
        let pressed = KeyPress {
            repeat: false,
            ..held
        };
        assert_eq!(encode(&mut encoder, &terminal, pressed), b"\x1b[97u");
    }
}

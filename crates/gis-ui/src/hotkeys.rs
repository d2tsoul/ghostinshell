//! Keys at the catalog's default keys, and where each key goes.

use gis_config::{KeyMatch, Keymap};
use gis_core::actions::{ActionSpec, CATALOG, RunsIn, find};
use gpui_kit::Keystroke;

/// Where one key goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// It finished a binding of an action `gisd` runs.
    Daemon(&'static ActionSpec),
    /// It finished a binding of an action the app runs.
    App(&'static ActionSpec),
    /// It began or cancelled a chord: it runs nothing and types nothing.
    Held,
    /// No binding has it: the terminal gets it.
    Terminal,
}

/// Every `CATALOG` action that has a key, at that key.
pub fn catalog_keymap() -> Keymap {
    Keymap::from_pairs(
        CATALOG
            .iter()
            .filter_map(|action| action.key.map(|key| (key, action.name))),
    )
    .expect("every CATALOG key is a binding")
}

/// Writes `keystroke` into `text` as a binding writes it: the modifiers as
/// `cmd`, `ctrl`, `alt`, `shift`, `fn` in that order, then the key as GPUI
/// names it (`down`, `enter`, `f5`, which the catalog uses too). A shifted
/// character GPUI gives as the key is written as the key under it with
/// `shift`: `}` as `shift+]`, `D` as `shift+d`.
///
/// On a non-US layout GPUI gives what macOS reports with `cmd` held, and
/// these are *first values*: a shifted letter of any script is written in
/// lowercase with `shift` (`Ö` as `shift+ö`); a shifted punctuation
/// character is undone by the US layout's table, so it names the US key
/// under that character, which on such a layout may not be the key pressed.
pub fn stroke_text(keystroke: &Keystroke, text: &mut String) {
    text.clear();
    let mods = keystroke.modifiers;
    let mut chars = keystroke.key.chars();
    let under = match (chars.next(), chars.next()) {
        (Some(key), None) => unshifted(key),
        _ => None,
    };
    for (held, name) in [
        (mods.platform, "cmd"),
        (mods.control, "ctrl"),
        (mods.alt, "alt"),
        (mods.shift || under.is_some(), "shift"),
        (mods.function, "fn"),
    ] {
        if held {
            text.push_str(name);
            text.push('+');
        }
    }
    match under {
        Some(key) => text.push(key),
        None => text.push_str(&keystroke.key),
    }
}

/// The key a US layout types `key` with when shift is held, or `None` for
/// a key not typed with shift.
fn unshifted(key: char) -> Option<char> {
    const SHIFTED: [(char, char); 21] = [
        ('~', '`'),
        ('!', '1'),
        ('@', '2'),
        ('#', '3'),
        ('$', '4'),
        ('%', '5'),
        ('^', '6'),
        ('&', '7'),
        ('*', '8'),
        ('(', '9'),
        (')', '0'),
        ('_', '-'),
        ('+', '='),
        ('{', '['),
        ('}', ']'),
        ('|', '\\'),
        (':', ';'),
        ('"', '\''),
        ('<', ','),
        ('>', '.'),
        ('?', '/'),
    ];
    if key.is_uppercase() {
        return key.to_lowercase().next();
    }
    SHIFTED
        .iter()
        .find(|(shifted, _)| *shifted == key)
        .map(|(_, under)| *under)
}

/// Presses `stroke`, written as `stroke_text` writes it, on `keymap`.
pub fn route(keymap: &mut Keymap, stroke: &str) -> Route {
    match keymap.press(stroke) {
        KeyMatch::Action(name) => match find(name) {
            Some(action) if action.runs_in == RunsIn::Daemon => Route::Daemon(action),
            Some(action) => Route::App(action),
            None => Route::Held,
        },
        KeyMatch::Pending | KeyMatch::Cancelled => Route::Held,
        KeyMatch::Unbound => Route::Terminal,
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Keystroke, Modifiers};

    use super::*;

    fn keystroke(modifiers: Modifiers, key: &str) -> Keystroke {
        Keystroke {
            modifiers,
            key: key.into(),
            key_char: None,
        }
    }

    fn text(keystroke: &Keystroke) -> String {
        let mut text = String::new();
        stroke_text(keystroke, &mut text);
        text
    }

    /// `stroke`, a stroke as the catalog writes it, as GPUI reports it.
    fn as_gpui(stroke: &str) -> Keystroke {
        let (mods, key) = stroke.rsplit_once('+').unwrap_or(("", stroke));
        let held = |name| mods.split('+').any(|held| held == name);
        let modifiers = Modifiers {
            platform: held("cmd"),
            control: held("ctrl"),
            alt: held("alt"),
            shift: held("shift"),
            function: held("fn"),
        };
        keystroke(modifiers, key)
    }

    #[test]
    fn criterion_4_each_catalog_key_reaches_its_action_and_routes() {
        let mut keymap = catalog_keymap();
        let mut keyed = 0;
        for action in CATALOG {
            let Some(key) = action.key else { continue };
            keyed += 1;
            let strokes: Vec<&str> = key.split(' ').collect();
            let (last, first) = strokes.split_last().unwrap();
            for stroke in first {
                assert_eq!(keymap.press(stroke), KeyMatch::Pending, "{key}");
            }
            assert_eq!(keymap.press(last), KeyMatch::Action(action.name), "{key}");
        }
        assert_eq!(keyed, 17);

        let daemon = find("tab.new-terminal").unwrap();
        assert_eq!(route(&mut keymap, "cmd+t"), Route::Daemon(daemon));
        let quit = find("app.quit").unwrap();
        assert_eq!(route(&mut keymap, "cmd+q"), Route::App(quit));
        assert_eq!(route(&mut keymap, "a"), Route::Terminal);
        assert_eq!(route(&mut keymap, "ctrl+c"), Route::Terminal);
    }

    #[test]
    fn each_catalog_key_as_gpui_reports_it_reaches_its_action() {
        let mut keymap = catalog_keymap();
        let mut stroke = String::new();
        for action in CATALOG {
            let Some(key) = action.key else { continue };
            let mut last = Route::Terminal;
            for part in key.split(' ') {
                stroke_text(&as_gpui(part), &mut stroke);
                last = route(&mut keymap, &stroke);
            }
            let expected = match action.runs_in {
                RunsIn::Daemon => Route::Daemon(action),
                RunsIn::App => Route::App(action),
            };
            assert_eq!(last, expected, "{key}");
        }
    }

    #[test]
    fn a_chord_routes_held_until_it_ends() {
        let mut keymap = catalog_keymap();
        assert_eq!(route(&mut keymap, "cmd+k"), Route::Held);
        assert_eq!(route(&mut keymap, "x"), Route::Held);
        assert_eq!(route(&mut keymap, "x"), Route::Terminal);
        assert_eq!(route(&mut keymap, "cmd+k"), Route::Held);
        let zoom = find("pane.zoom").unwrap();
        assert_eq!(route(&mut keymap, "z"), Route::Daemon(zoom));
    }

    #[test]
    fn criterion_5_shifted_punctuation_and_named_keys() {
        let cmd_shift = Modifiers {
            platform: true,
            shift: true,
            ..Modifiers::default()
        };
        assert_eq!(text(&keystroke(cmd_shift, "]")), "cmd+shift+]");
        assert_eq!(text(&keystroke(cmd_shift, "}")), "cmd+shift+]");
        let cmd_alt = Modifiers {
            platform: true,
            alt: true,
            ..Modifiers::default()
        };
        assert_eq!(text(&keystroke(cmd_alt, "down")), "cmd+alt+down");
    }

    #[test]
    fn shifted_keys_gpui_gives_without_shift() {
        let cmd = Modifiers::command();
        assert_eq!(text(&keystroke(cmd, "}")), "cmd+shift+]");
        assert_eq!(text(&keystroke(cmd, "{")), "cmd+shift+[");
        assert_eq!(text(&keystroke(cmd, "D")), "cmd+shift+d");
        assert_eq!(text(&keystroke(cmd, "Ö")), "cmd+shift+ö");
        assert_eq!(text(&keystroke(Modifiers::none(), "+")), "shift+=");
        let all = Modifiers {
            control: true,
            alt: true,
            shift: true,
            platform: true,
            function: true,
        };
        assert_eq!(text(&keystroke(all, "f5")), "cmd+ctrl+alt+shift+fn+f5");
        assert_eq!(text(&keystroke(Modifiers::none(), "space")), "space");
    }
}

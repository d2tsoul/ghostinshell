use std::fmt;

const CTRL: u8 = 1;
const ALT: u8 = 2;
const SHIFT: u8 = 4;
const CMD: u8 = 8;
const FN: u8 = 16;

/// Key bindings, each one stroke or a two-step chord, and the chord the
/// last press began. A stroke is written as modifiers and a key joined by
/// `+`, the modifiers `cmd`, `ctrl`, `alt`, `shift` and `fn` in any order:
/// `cmd+shift+]`. A chord is two strokes apart by a space: `cmd+k z`.
#[derive(Clone, Debug)]
pub struct Keymap {
    bindings: Vec<Binding>,
    /// The binding whose first stroke the last press was; any binding
    /// starting with the same stroke may finish it.
    pending: Option<usize>,
}

#[derive(Clone, Debug)]
struct Binding {
    first: Stroke,
    second: Option<Stroke>,
    action: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stroke {
    mods: u8,
    key: String,
}

/// What one press did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyMatch<'a> {
    /// It finished a binding of this action.
    Action(&'a str),
    /// It began a chord; the next press finishes or cancels it.
    Pending,
    /// It came during a chord and finishes none: the chord ends, and the
    /// press with it.
    Cancelled,
    /// No binding has it.
    Unbound,
}

/// Why a key text is not a binding; the message holds the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeymapError {
    pub message: String,
}

impl fmt::Display for KeymapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for KeymapError {}

impl Keymap {
    /// Binds each key text to its action name. A later pair on the same
    /// key replaces the earlier one.
    pub fn from_pairs<'a>(
        pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Keymap, KeymapError> {
        let mut bindings: Vec<Binding> = Vec::new();
        for (text, action) in pairs {
            let binding = binding(text, action)?;
            match bindings
                .iter_mut()
                .find(|bound| bound.first == binding.first && bound.second == binding.second)
            {
                Some(bound) => bound.action = binding.action,
                None => bindings.push(binding),
            }
        }
        for whole in bindings.iter().filter(|bound| bound.second.is_none()) {
            if let Some(chord) = bindings
                .iter()
                .find(|bound| bound.second.is_some() && bound.first == whole.first)
            {
                return Err(KeymapError {
                    message: format!(
                        "`{}` is a key of its own and begins the chord `{}`",
                        whole.first,
                        chord.text()
                    ),
                });
            }
        }
        Ok(Keymap {
            bindings,
            pending: None,
        })
    }

    /// Takes one stroke, written as in a binding, and says what it did.
    /// A stroke during a chord always ends the chord.
    pub fn press(&mut self, stroke: &str) -> KeyMatch<'_> {
        let Some((mods, key)) = parse_stroke(stroke) else {
            return match self.pending.take() {
                Some(_) => KeyMatch::Cancelled,
                None => KeyMatch::Unbound,
            };
        };
        if let Some(pending) = self.pending.take() {
            let first = &self.bindings[pending].first;
            return self
                .bindings
                .iter()
                .find(|bound| {
                    bound.first == *first
                        && bound
                            .second
                            .as_ref()
                            .is_some_and(|second| second.is(mods, key))
                })
                .map_or(KeyMatch::Cancelled, |bound| KeyMatch::Action(&bound.action));
        }
        let mut chord = None;
        for (at, bound) in self.bindings.iter().enumerate() {
            if bound.first.is(mods, key) {
                if bound.second.is_none() {
                    return KeyMatch::Action(&self.bindings[at].action);
                }
                chord = Some(at);
            }
        }
        self.pending = chord;
        if chord.is_some() {
            KeyMatch::Pending
        } else {
            KeyMatch::Unbound
        }
    }

    /// Ends a chord begun and not finished.
    pub fn cancel(&mut self) {
        self.pending = None;
    }
}

impl Binding {
    fn text(&self) -> String {
        match &self.second {
            Some(second) => format!("{} {second}", self.first),
            None => self.first.to_string(),
        }
    }
}

impl Stroke {
    fn is(&self, mods: u8, key: &str) -> bool {
        self.mods == mods && self.key == key
    }
}

impl fmt::Display for Stroke {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, bit) in MODIFIERS {
            if self.mods & bit != 0 {
                write!(f, "{name}+")?;
            }
        }
        f.write_str(&self.key)
    }
}

const MODIFIERS: [(&str, u8); 5] = [
    ("cmd", CMD),
    ("ctrl", CTRL),
    ("alt", ALT),
    ("shift", SHIFT),
    ("fn", FN),
];

/// Keys a US layout types with shift; a binding names the key under them,
/// with `shift`, as a GPUI keystroke turned into text does.
const SHIFTED: &str = "~!@#$%^&*()_+{}|:\"<>?";

fn binding(text: &str, action: &str) -> Result<Binding, KeymapError> {
    let error = |why: String| KeymapError {
        message: format!("key `{text}`: {why}"),
    };
    let mut strokes = text.split_whitespace().map(|stroke| {
        let Some((mods, key)) = parse_stroke(stroke) else {
            return Err(error(format!(
                "`{stroke}` is not modifiers among cmd, ctrl, alt, shift and fn, and a key"
            )));
        };
        if key.chars().any(char::is_uppercase) || (key.len() == 1 && SHIFTED.contains(key)) {
            return Err(error(format!(
                "`{key}`: a key is written in lowercase, and a shifted one as the key under it with shift"
            )));
        }
        Ok(Stroke {
            mods,
            key: key.to_owned(),
        })
    });
    let first = strokes
        .next()
        .ok_or_else(|| error("it is empty".to_owned()))??;
    let second = strokes.next().transpose()?;
    if strokes.next().is_some() {
        return Err(error("a key is one stroke or a two-step chord".to_owned()));
    }
    Ok(Binding {
        first,
        second,
        action: action.to_owned(),
    })
}

fn parse_stroke(stroke: &str) -> Option<(u8, &str)> {
    let (mods_text, key) = match stroke.rsplit_once('+') {
        Some((mods_text, key)) => (Some(mods_text), key),
        None => (None, stroke),
    };
    if key.is_empty() {
        return None;
    }
    let mut mods = 0;
    for name in mods_text.into_iter().flat_map(|text| text.split('+')) {
        let (_, bit) = MODIFIERS.iter().find(|(known, _)| *known == name)?;
        mods |= bit;
    }
    Some((mods, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zoom_keymap() -> Keymap {
        Keymap::from_pairs([("cmd+t", "tab.new-terminal"), ("cmd+k z", "pane.zoom")]).unwrap()
    }

    #[test]
    fn criterion_1_a_stroke_and_a_chord_reach_their_actions() {
        let mut keymap = zoom_keymap();
        assert_eq!(keymap.press("cmd+t"), KeyMatch::Action("tab.new-terminal"));
        assert_eq!(keymap.press("cmd+k"), KeyMatch::Pending);
        assert_eq!(keymap.press("z"), KeyMatch::Action("pane.zoom"));
    }

    #[test]
    fn criterion_2_another_key_cancels_a_chord_and_nothing_sticks() {
        let mut keymap = zoom_keymap();
        assert_eq!(keymap.press("cmd+k"), KeyMatch::Pending);
        assert_eq!(keymap.press("x"), KeyMatch::Cancelled);
        assert_eq!(keymap.press("z"), KeyMatch::Unbound);
        assert_eq!(keymap.press("cmd+t"), KeyMatch::Action("tab.new-terminal"));
    }

    #[test]
    fn criterion_3_modifier_order_does_not_matter_and_bad_keys_are_named() {
        let mut keymap = Keymap::from_pairs([("cmd+shift+]", "tab.next")]).unwrap();
        assert_eq!(keymap.press("shift+cmd+]"), KeyMatch::Action("tab.next"));
        for text in ["cmd+k z q", "hyper+x"] {
            let err = Keymap::from_pairs([(text, "pane.zoom")]).unwrap_err();
            assert!(err.message.contains(text), "{err}");
        }
    }

    #[test]
    fn a_later_pair_replaces_an_earlier_on_one_key() {
        let mut keymap = Keymap::from_pairs([
            ("cmd+t", "tab.new-terminal"),
            ("shift+cmd+t", "pane.zoom"),
            ("cmd+t", "workspace.new"),
        ])
        .unwrap();
        assert_eq!(keymap.press("cmd+t"), KeyMatch::Action("workspace.new"));
        assert_eq!(keymap.press("cmd+shift+t"), KeyMatch::Action("pane.zoom"));
    }

    #[test]
    fn a_key_that_also_begins_a_chord_is_refused() {
        for pairs in [
            [("cmd+k", "pane.zoom"), ("cmd+k z", "pane.zoom")],
            [("cmd+k z", "pane.zoom"), ("cmd+k", "pane.zoom")],
        ] {
            let err = Keymap::from_pairs(pairs).unwrap_err();
            assert!(err.message.contains("`cmd+k z`"), "{err}");
        }
    }

    #[test]
    fn empty_and_shifted_keys_are_refused() {
        for text in [
            "",
            "  ",
            "cmd+",
            "cmd+k +ctrl",
            "cmd++",
            "cmd+T",
            "cmd+}",
            "Up",
        ] {
            let err = Keymap::from_pairs([(text, "a.b")]).unwrap_err();
            assert!(err.message.contains(&format!("`{text}`")), "{err}");
        }
    }

    #[test]
    fn a_stroke_that_is_not_one_ends_a_chord() {
        let mut keymap = zoom_keymap();
        assert_eq!(keymap.press("hyper+z"), KeyMatch::Unbound);
        assert_eq!(keymap.press("cmd+k"), KeyMatch::Pending);
        assert_eq!(keymap.press("hyper+z"), KeyMatch::Cancelled);
        assert_eq!(keymap.press("z"), KeyMatch::Unbound);
    }

    #[test]
    fn cancel_ends_a_chord() {
        let mut keymap = zoom_keymap();
        assert_eq!(keymap.press("cmd+k"), KeyMatch::Pending);
        keymap.cancel();
        assert_eq!(keymap.press("z"), KeyMatch::Unbound);
    }

    #[test]
    fn two_chords_share_a_first_stroke() {
        let mut keymap =
            Keymap::from_pairs([("cmd+k z", "pane.zoom"), ("cmd+k =", "pane.equalize")]).unwrap();
        assert_eq!(keymap.press("cmd+k"), KeyMatch::Pending);
        assert_eq!(keymap.press("="), KeyMatch::Action("pane.equalize"));
        assert_eq!(keymap.press("cmd+k"), KeyMatch::Pending);
        assert_eq!(keymap.press("z"), KeyMatch::Action("pane.zoom"));
    }
}

// The terminal colours of `Theme::twilight()` are the Twilight theme of
// iTerm2-Color-Schemes, https://github.com/mbadolato/iTerm2-Color-Schemes
// (file `ghostty/Twilight`), under this notice:
//
// The MIT License (MIT)
//
// Copyright (c) 2011 to Present Mark Badolato
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
// THE SOFTWARE.
//
// The sidebar, pane border and tab bar colours are Ghostinshell's own.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub const fn hex(rgb: u32) -> Self {
        Self((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    pub name: String,
    pub ansi: [Rgb; 16],
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    pub cursor_text: Rgb,
    pub selection: Rgb,
    pub selection_foreground: Rgb,
    pub sidebar_background: Rgb,
    pub sidebar_text: Rgb,
    pub sidebar_selected: Rgb,
    pub pane_border: Rgb,
    pub pane_border_focused: Rgb,
    pub tab_bar_background: Rgb,
    pub tab_active: Rgb,
    pub tab_text: Rgb,
}

impl Theme {
    pub fn twilight() -> Self {
        Self {
            name: "twilight".to_owned(),
            ansi: [
                0x141414, 0xc06d44, 0xafb97a, 0xc2a86c, 0x44474a, 0xb4be7c, 0x778385, 0xffffd4,
                0x404040, 0xde7c4c, 0xccd88c, 0xe2c47e, 0x5a5e62, 0xd0dc8e, 0x8a989b, 0xffffd4,
            ]
            .map(Rgb::hex),
            foreground: Rgb::hex(0xffffd4),
            background: Rgb::hex(0x141414),
            cursor: Rgb::hex(0xffffff),
            cursor_text: Rgb::hex(0x000000),
            selection: Rgb::hex(0x313131),
            selection_foreground: Rgb::hex(0xffffd4),
            sidebar_background: Rgb::hex(0x1c1c1c),
            sidebar_text: Rgb::hex(0xd8d8c0),
            sidebar_selected: Rgb::hex(0x313131),
            pane_border: Rgb::hex(0x2a2a2a),
            pane_border_focused: Rgb::hex(0xc2a86c),
            tab_bar_background: Rgb::hex(0x1a1a1a),
            tab_active: Rgb::hex(0x313131),
            tab_text: Rgb::hex(0xc8c8b0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relative_luminance(colour: Rgb) -> f64 {
        let channel = |value: u8| {
            let c = f64::from(value) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(colour.0) + 0.7152 * channel(colour.1) + 0.0722 * channel(colour.2)
    }

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let (la, lb) = (relative_luminance(a), relative_luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn twilight_has_its_name_and_ansi_palette() {
        let theme = Theme::twilight();
        assert_eq!(theme.name, "twilight");
        let expected = [
            0x141414, 0xc06d44, 0xafb97a, 0xc2a86c, 0x44474a, 0xb4be7c, 0x778385, 0xffffd4,
            0x404040, 0xde7c4c, 0xccd88c, 0xe2c47e, 0x5a5e62, 0xd0dc8e, 0x8a989b, 0xffffd4,
        ]
        .map(Rgb::hex);
        assert_eq!(theme.ansi, expected);
    }

    #[test]
    fn twilight_text_is_readable() {
        let theme = Theme::twilight();
        assert!(contrast(theme.foreground, theme.background) >= 7.0);
        assert!(contrast(theme.sidebar_text, theme.sidebar_background) >= 4.5);
        assert!(contrast(theme.tab_text, theme.tab_bar_background) >= 4.5);
    }

    #[test]
    fn twilight_marks_selection_focus_and_active_tab() {
        let theme = Theme::twilight();
        assert_ne!(theme.sidebar_selected, theme.sidebar_background);
        assert_ne!(theme.pane_border_focused, theme.pane_border);
        assert_ne!(theme.tab_active, theme.tab_bar_background);
    }

    #[test]
    fn twilight_has_its_terminal_colours() {
        let theme = Theme::twilight();
        assert_eq!(theme.background, Rgb::hex(0x141414));
        assert_eq!(theme.foreground, Rgb::hex(0xffffd4));
        assert_eq!(theme.cursor, Rgb::hex(0xffffff));
        assert_eq!(theme.cursor_text, Rgb::hex(0x000000));
        assert_eq!(theme.selection, Rgb::hex(0x313131));
        assert_eq!(theme.selection_foreground, Rgb::hex(0xffffd4));
        assert_ne!(theme.cursor, theme.background);
        assert_ne!(theme.selection, theme.background);
        assert_ne!(theme.cursor_text, theme.cursor);
    }
}

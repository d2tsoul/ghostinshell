use gis_config::{Config, Rgb, Theme};
use gpui_kit::{Global, Hsla, WindowBackgroundAppearance};

use crate::terminal_element::hsla;

/// The alpha of the chrome when `config` makes it see-through: its
/// `background_opacity`, below 1. None at 1 or above.
fn see_through(config: &Config) -> Option<f32> {
    (config.background_opacity < 1.).then_some(config.background_opacity)
}

/// What the window shows behind what the app paints: nothing at opacity 1;
/// below it, the desktop, blurred by the system when `background_blur` is
/// above 0.
pub fn window_background(config: &Config) -> WindowBackgroundAppearance {
    match see_through(config) {
        None => WindowBackgroundAppearance::Opaque,
        Some(_) if config.background_blur > 0. => WindowBackgroundAppearance::Blurred,
        Some(_) => WindowBackgroundAppearance::Transparent,
    }
}

/// The colours of the left sidebar and the tab bars, made once by
/// `RootView::new` and read at each draw. Below opacity 1 the chrome lets
/// the desktop through, and `floor` is what stays opaque under text and
/// panes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeColors {
    pub sidebar: Hsla,
    pub selected_row: Hsla,
    pub strip: Hsla,
    pub active_tab: Hsla,
    /// Laid over the sidebar's column, under its rows.
    pub tint: Option<Hsla>,
    /// The theme's `background`, opaque, below opacity 1; none at 1.
    pub floor: Option<Hsla>,
}

impl Global for ChromeColors {}

impl ChromeColors {
    /// `theme`'s chrome at `config`'s `background_opacity`, held to 0 to 1,
    /// and its tint at `tint_opacity`.
    pub fn new(theme: &Theme, config: &Config) -> ChromeColors {
        let alpha = see_through(config).unwrap_or(1.);
        let fill = |colour: Rgb| hsla(colour).opacity(alpha);
        ChromeColors {
            sidebar: fill(theme.sidebar_background),
            selected_row: fill(theme.sidebar_selected),
            strip: fill(theme.tab_bar_background),
            active_tab: fill(theme.tab_active),
            tint: config
                .sidebar
                .tint
                .map(|tint| hsla(tint).opacity(config.sidebar.tint_opacity)),
            floor: see_through(config).map(|_| hsla(theme.background)),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use gis_config::{Config, Rgb, Theme};
    use gpui_kit::{Hsla, WindowBackgroundAppearance};

    use super::{ChromeColors, window_background};
    use crate::terminal_element::hsla;

    fn config(opacity: f32, blur: f32) -> Config {
        Config {
            background_opacity: opacity,
            background_blur: blur,
            ..Config::default()
        }
    }

    /// The owner's look: opacity 0.7, blur 50, a black tint at 0.7.
    pub(crate) fn owners_config() -> Config {
        let mut config = config(0.7, 50.);
        config.sidebar.tint = Some(Rgb::hex(0x000000));
        config.sidebar.tint_opacity = 0.7;
        config
    }

    fn at(colour: Rgb, alpha: f32) -> Hsla {
        Hsla {
            a: alpha,
            ..hsla(colour)
        }
    }

    #[test]
    fn criterion_1_the_window_background_follows_opacity_and_blur() {
        use WindowBackgroundAppearance::{Blurred, Opaque, Transparent};
        assert_eq!(window_background(&Config::default()), Opaque);
        assert_eq!(window_background(&config(0.7, 50.)), Blurred);
        assert_eq!(window_background(&config(0.7, 0.)), Transparent);
        assert_eq!(window_background(&config(1., 50.)), Opaque);
    }

    /// `Config` is plain data, so a value the loader refuses can still be
    /// made: above 1 is opaque, below 0 and 0 let all the desktop through,
    /// and an opacity that is not a number is taken as opaque.
    #[test]
    fn opacities_outside_0_to_1_are_held_to_it() {
        use WindowBackgroundAppearance::{Blurred, Opaque};
        let theme = Theme::twilight();
        for (opacity, background, alpha) in [
            (1.5, Opaque, 1.),
            (f32::NAN, Opaque, 1.),
            (0., Blurred, 0.),
            (-0.5, Blurred, 0.),
        ] {
            let config = config(opacity, 50.);
            assert_eq!(window_background(&config), background, "{opacity}");
            let colours = ChromeColors::new(&theme, &config);
            assert_eq!(colours.sidebar, at(theme.sidebar_background, alpha));
            assert_eq!(colours.floor.is_some(), background != Opaque, "{opacity}");
        }
        let mut config = owners_config();
        config.sidebar.tint_opacity = 2.;
        let tint = ChromeColors::new(&theme, &config).tint;
        assert_eq!(tint, Some(at(Rgb::hex(0x000000), 1.)));
    }

    #[test]
    fn criterion_2_the_chrome_takes_background_opacity_and_the_tint_its_own() {
        let theme = Theme::twilight();
        let colours = ChromeColors::new(&theme, &owners_config());
        assert_eq!(
            colours,
            ChromeColors {
                sidebar: at(theme.sidebar_background, 0.7),
                selected_row: at(theme.sidebar_selected, 0.7),
                strip: at(theme.tab_bar_background, 0.7),
                active_tab: at(theme.tab_active, 0.7),
                tint: Some(at(Rgb::hex(0x000000), 0.7)),
                floor: Some(at(theme.background, 1.)),
            }
        );
        let colours = ChromeColors::new(&theme, &Config::default());
        assert_eq!(
            colours,
            ChromeColors {
                sidebar: at(theme.sidebar_background, 1.),
                selected_row: at(theme.sidebar_selected, 1.),
                strip: at(theme.tab_bar_background, 1.),
                active_tab: at(theme.tab_active, 1.),
                tint: None,
                floor: None,
            }
        );
    }

    /// At opacity 1 a configured tint still lies over the sidebar.
    #[test]
    fn a_tint_is_laid_at_opacity_1_too() {
        let mut config = owners_config();
        config.background_opacity = 1.;
        let colours = ChromeColors::new(&Theme::twilight(), &config);
        assert_eq!(colours.tint, Some(at(Rgb::hex(0x000000), 0.7)));
        assert_eq!(colours.sidebar.a, 1.);
    }
}

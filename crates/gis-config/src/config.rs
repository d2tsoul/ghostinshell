use crate::Theme;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub theme: Theme,
    pub font_family: String,
    pub font_size: f32,
    pub shell: String,
    pub shell_args: Vec<String>,
    pub scrollback_limit: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: Theme::twilight(),
            font_family: "Menlo".to_owned(),
            font_size: 13.0,
            shell: "/bin/zsh".to_owned(),
            shell_args: vec!["-l".to_owned()],
            scrollback_limit: 10_485_760,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_holds_the_milestone_settings() {
        let config = Config::default();
        assert_eq!(config.font_family, "Menlo");
        assert_eq!(config.font_size, 13.0);
        assert_eq!(config.shell, "/bin/zsh");
        assert_eq!(config.shell_args, ["-l"]);
        assert_eq!(config.scrollback_limit, 10_485_760usize);
        assert_eq!(config.theme, Theme::twilight());
    }
}

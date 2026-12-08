use std::fmt;
use std::path::PathBuf;

use crate::{Rgb, Theme};

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub theme: Theme,
    pub font_family: String,
    pub font_size: f32,
    pub shell: String,
    pub shell_args: Vec<String>,
    pub scrollback_limit: usize,
    /// With `~` expanded to `HOME`.
    pub background_image: Option<PathBuf>,
    pub background_image_opacity: f32,
    pub background_opacity: f32,
    pub background_blur: f32,
    pub sidebar: SidebarConfig,
    pub socket: SocketConfig,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SidebarConfig {
    pub tint: Option<Rgb>,
    pub tint_opacity: f32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SocketConfig {
    pub access: SocketAccess,
}

/// Who may connect to `gisd`'s socket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SocketAccess {
    #[default]
    Panes,
    User,
    Off,
}

impl SocketAccess {
    pub const ALL: [SocketAccess; 3] = [SocketAccess::Panes, SocketAccess::User, SocketAccess::Off];

    /// The value's name in the config file.
    pub fn name(self) -> &'static str {
        match self {
            SocketAccess::Panes => "panes",
            SocketAccess::User => "user",
            SocketAccess::Off => "off",
        }
    }

    pub fn from_name(name: &str) -> Option<SocketAccess> {
        Self::ALL.into_iter().find(|access| access.name() == name)
    }
}

impl fmt::Display for SocketAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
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
            background_image: None,
            background_image_opacity: 1.0,
            background_opacity: 1.0,
            background_blur: 0.0,
            sidebar: SidebarConfig::default(),
            socket: SocketConfig::default(),
        }
    }
}

impl Default for SidebarConfig {
    fn default() -> Self {
        Self {
            tint: None,
            tint_opacity: 1.0,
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
        assert_eq!(config.background_image, None);
        assert_eq!(config.background_image_opacity, 1.0);
        assert_eq!(config.background_opacity, 1.0);
        assert_eq!(config.background_blur, 0.0);
        assert_eq!(config.sidebar.tint, None);
        assert_eq!(config.socket.access, SocketAccess::Panes);
    }

    #[test]
    fn each_socket_access_reads_back_from_its_name() {
        for access in SocketAccess::ALL {
            assert_eq!(SocketAccess::from_name(&access.to_string()), Some(access));
        }
        assert_eq!(SocketAccess::from_name("everyone"), None);
    }
}

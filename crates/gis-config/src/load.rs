use std::ffi::OsString;
use std::fmt;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::IgnoredAny;
use toml::Spanned;

use crate::{Config, Rgb, SocketAccess};

/// Why a config file was not read: the file, the line counted from 1, and
/// what is wrong there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub path: PathBuf,
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.path.display(), self.line, self.message)
    }
}

impl std::error::Error for ConfigError {}

/// `~/.config/ghostinshell`.
pub fn config_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config/ghostinshell")
}

/// Reads the file `GIS_CONFIG` names, else `config.toml` in `dir`.
pub fn load_config(dir: &Path) -> Result<Config, ConfigError> {
    let named = std::env::var_os("GIS_CONFIG")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    load_config_from(named.as_deref(), dir)
}

/// Reads `named`, else `config.toml` in `dir`. A missing `config.toml` gives
/// `Config::default()`; a missing `named` file is an error, since something
/// asked for it.
pub fn load_config_from(named: Option<&Path>, dir: &Path) -> Result<Config, ConfigError> {
    let path = named.map_or_else(|| dir.join("config.toml"), Path::to_path_buf);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound && named.is_none() => {
            return Ok(Config::default());
        }
        Err(err) => return Err(error(path, 1, format!("cannot read it: {err}"))),
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(err) => {
            let line = line_at(&bytes, err.valid_up_to());
            return Err(error(path, line, "is not UTF-8".to_owned()));
        }
    };
    let file: File = match toml::from_str(text) {
        Ok(file) => file,
        Err(err) => {
            let line = err.span().map_or(1, |span| line_at(&bytes, span.start));
            return Err(error(path, line, err.message().trim_end().to_owned()));
        }
    };
    let folder = path.parent().unwrap_or(Path::new(""));
    file.into_config(std::env::var_os("HOME"), folder)
        .map_err(|invalid| error(path, line_at(&bytes, invalid.span.start), invalid.message))
}

fn error(path: PathBuf, line: usize, message: String) -> ConfigError {
    ConfigError {
        path,
        line,
        message,
    }
}

fn line_at(bytes: &[u8], offset: usize) -> usize {
    1 + bytes[..offset.min(bytes.len())]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
}

/// The file as written. Each field with a leading `_` is a key of the
/// architecture's example that milestone 1 passes over, whatever it holds;
/// any key not named here is an error.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct File {
    theme: Option<Spanned<String>>,
    background_image: Option<Spanned<String>>,
    background_image_opacity: Option<Spanned<f64>>,
    background_opacity: Option<Spanned<f64>>,
    background_blur: Option<Spanned<f64>>,
    #[serde(default)]
    sidebar: SidebarFile,
    #[serde(default)]
    socket: SocketFile,
    #[serde(default, rename = "font-family")]
    _font_family: IgnoredAny,
    #[serde(default, rename = "font-size")]
    _font_size: IgnoredAny,
    #[serde(default, rename = "shell")]
    _shell: IgnoredAny,
    #[serde(default, rename = "scrollback-limit")]
    _scrollback_limit: IgnoredAny,
    #[serde(default, rename = "browser")]
    _browser: IgnoredAny,
    #[serde(default, rename = "memory")]
    _memory: IgnoredAny,
    #[serde(default, rename = "agents")]
    _agents: IgnoredAny,
    #[serde(default, rename = "keys")]
    _keys: IgnoredAny,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct SidebarFile {
    tint: Option<Spanned<String>>,
    tint_opacity: Option<Spanned<f64>>,
    #[serde(default, rename = "workspaces")]
    _workspaces: IgnoredAny,
    #[serde(default, rename = "filetree")]
    _filetree: IgnoredAny,
    #[serde(default, rename = "show")]
    _show: IgnoredAny,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SocketFile {
    access: Option<Spanned<String>>,
}

/// A value TOML reads but `Config` cannot hold.
struct Invalid {
    span: Range<usize>,
    message: String,
}

impl Invalid {
    fn at<T>(value: &Spanned<T>, message: String) -> Invalid {
        Invalid {
            span: value.span(),
            message,
        }
    }
}

impl File {
    /// `folder` holds the file read: a relative `background-image` is in it.
    fn into_config(self, home: Option<OsString>, folder: &Path) -> Result<Config, Invalid> {
        let mut config = Config::default();
        if let Some(theme) = self.theme
            && theme.get_ref() != "twilight"
        {
            let message = format!(
                "theme {:?} is not a theme; the one theme is \"twilight\"",
                theme.get_ref()
            );
            return Err(Invalid::at(&theme, message));
        }
        if let Some(image) = self.background_image {
            config.background_image = Some(folder.join(expand_home(image, home)?));
        }
        if let Some(opacity) = self.background_image_opacity {
            config.background_image_opacity = fraction("background-image-opacity", opacity)?;
        }
        if let Some(opacity) = self.background_opacity {
            config.background_opacity = fraction("background-opacity", opacity)?;
        }
        if let Some(blur) = self.background_blur {
            let value = *blur.get_ref();
            if !(0.0..=f64::from(f32::MAX)).contains(&value) {
                let message = format!("background-blur is {value}; it takes a number from 0 up");
                return Err(Invalid::at(&blur, message));
            }
            config.background_blur = value as f32;
        }
        if let Some(tint) = self.sidebar.tint {
            config.sidebar.tint = Some(rgb(tint)?);
        }
        if let Some(opacity) = self.sidebar.tint_opacity {
            config.sidebar.tint_opacity = fraction("tint-opacity", opacity)?;
        }
        if let Some(access) = self.socket.access {
            config.socket.access = SocketAccess::from_name(access.get_ref()).ok_or_else(|| {
                let names: Vec<_> = SocketAccess::ALL
                    .iter()
                    .map(|access| access.name())
                    .collect();
                let message = format!(
                    "access {:?} is not one of {}",
                    access.get_ref(),
                    names.join(", ")
                );
                Invalid::at(&access, message)
            })?;
        }
        Ok(config)
    }
}

/// Checked before it narrows to `f32`, which would round 1.00000001 to 1.
fn fraction(key: &str, value: Spanned<f64>) -> Result<f32, Invalid> {
    let number = *value.get_ref();
    if (0.0..=1.0).contains(&number) {
        Ok(number as f32)
    } else {
        let message = format!("{key} is {number}; it takes a number from 0 to 1");
        Err(Invalid::at(&value, message))
    }
}

/// `#RRGGBB`, either case.
fn rgb(value: Spanned<String>) -> Result<Rgb, Invalid> {
    let digits = value.get_ref().strip_prefix('#').unwrap_or_default();
    if digits.len() == 6
        && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
        && let Ok(rgb) = u32::from_str_radix(digits, 16)
    {
        return Ok(Rgb::hex(rgb));
    }
    let message = format!(
        "tint {:?} is not a colour like \"#000000\"",
        value.get_ref()
    );
    Err(Invalid::at(&value, message))
}

/// `~` and `~/...` start at `home`; `~user` is not expanded.
fn expand_home(value: Spanned<String>, home: Option<OsString>) -> Result<PathBuf, Invalid> {
    let path = value.get_ref().as_str();
    let invalid = |message: String| Err(Invalid::at(&value, message));
    let rest = match path {
        "" => return invalid("background-image is empty; leave the key out for no image".into()),
        "~" => "",
        _ => match path.strip_prefix("~/") {
            Some(rest) => rest,
            None if path.starts_with('~') => {
                return invalid(format!(
                    "background-image {path:?}: only ~ and ~/ are expanded"
                ));
            }
            None => return Ok(PathBuf::from(path)),
        },
    };
    match home.filter(|home| !home.is_empty()) {
        Some(home) => Ok(PathBuf::from(home).join(rest)),
        None => invalid(format!(
            "background-image {path:?} starts with ~ and HOME is not set"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{ConfigError, load_config_from};
    use crate::{Config, Rgb, SocketAccess};

    /// A new empty folder under the temporary folder, removed on drop.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let dir =
                std::env::temp_dir().join(format!("gis-config-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }

        fn with(name: &str, contents: impl AsRef<[u8]>) -> Folder {
            let folder = Folder::new(name);
            fs::write(folder.file(), contents).unwrap();
            folder
        }

        fn file(&self) -> PathBuf {
            self.0.join("config.toml")
        }

        fn load(&self) -> Result<Config, ConfigError> {
            load_config_from(None, &self.0)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn home() -> PathBuf {
        PathBuf::from(std::env::var_os("HOME").unwrap())
    }

    fn loaded(name: &str, contents: &str) -> Config {
        Folder::with(name, contents).load().unwrap()
    }

    #[track_caller]
    fn refused(name: &str, contents: impl AsRef<[u8]>) -> ConfigError {
        let folder = Folder::with(name, contents);
        let error = folder.load().unwrap_err();
        assert_eq!(error.path, folder.file());
        error
    }

    #[track_caller]
    fn refused_at(name: &str, contents: &str, line: usize, names: &str) {
        let error = refused(name, contents);
        assert_eq!(error.line, line, "{error}");
        assert!(error.message.contains(names), "{error} names {names}");
    }

    #[test]
    fn criterion_1_no_file_gives_the_defaults_and_socket_access_alone_is_read() {
        let empty = Folder::new("c1-none");
        assert_eq!(empty.load().unwrap(), Config::default());

        let config = loaded("c1-user", "[socket]\naccess = \"user\"\n");
        let mut expected = Config::default();
        expected.socket.access = SocketAccess::User;
        assert_eq!(config, expected);
    }

    #[test]
    fn criterion_2_each_appearance_key_fills_its_field() {
        let config = loaded(
            "c2",
            "theme = \"twilight\"\n\
             background-image = \"~/pics/wall.jpg\"\n\
             background-image-opacity = 1.0\n\
             background-opacity = 0.7\n\
             background-blur = 50\n\
             [sidebar]\n\
             tint = \"#000000\"\n\
             tint-opacity = 0.7\n",
        );
        assert_eq!(config.background_image, Some(home().join("pics/wall.jpg")));
        assert_eq!(config.background_image_opacity, 1.0);
        assert_eq!(config.background_opacity, 0.7);
        assert_eq!(config.background_blur, 50.0);
        assert_eq!(config.sidebar.tint, Some(Rgb(0, 0, 0)));
        assert_eq!(config.sidebar.tint_opacity, 0.7);
        assert_eq!(config.theme, Config::default().theme);
    }

    #[test]
    fn criterion_3_the_architectures_whole_example_loads() {
        let architecture = include_str!("../../../docs/ARCHITECTURE.md");
        let section = &architecture[architecture.find("\n## Config\n").unwrap()..];
        let start = section.find("```toml\n").unwrap() + "```toml\n".len();
        let example = &section[start..start + section[start..].find("```").unwrap()];
        assert!(example.contains("[agents.claude]"), "{example}");

        let config = loaded("c3", example);
        assert_eq!(config.background_opacity, 0.7);
        assert_eq!(config.socket.access, SocketAccess::Panes);
        assert_eq!(config.font_family, "Menlo");
    }

    #[test]
    fn criterion_4_an_unknown_key_or_bad_toml_is_named_on_its_line() {
        refused_at(
            "c4-key",
            "theme = \"twilight\"\n\ncolour = 1\n",
            3,
            "colour",
        );
        refused_at("c4-sidebar", "\n[sidebar]\nwidth = 3\n", 3, "width");
        let error = refused("c4-toml", "theme = \"twilight\"\n\nbackground-opacity =\n");
        assert_eq!(error.line, 3, "{error}");
    }

    #[test]
    fn criterion_5_a_bad_value_is_named_on_its_line() {
        let cases = [
            (
                "c5-opacity",
                "\n\nbackground-opacity = 1.5\n",
                "background-opacity",
            ),
            (
                "c5-tint-opacity",
                "\n[sidebar]\ntint-opacity = -1\n",
                "tint-opacity",
            ),
            ("c5-tint", "\n[sidebar]\ntint = \"black\"\n", "tint"),
            ("c5-access", "\n[socket]\naccess = \"everyone\"\n", "access"),
            ("c5-theme", "\n\ntheme = \"ghost-dark\"\n", "theme"),
        ];
        for (name, contents, key) in cases {
            refused_at(name, contents, 3, key);
        }
    }

    #[test]
    fn an_empty_file_gives_the_defaults() {
        assert_eq!(loaded("empty", ""), Config::default());
    }

    #[test]
    fn a_file_that_is_not_utf8_is_named_on_the_line_of_the_first_bad_byte() {
        let error = refused("utf8", b"theme = \"twilight\"\n# caf\xe9\n");
        assert_eq!(error.line, 2, "{error}");
        assert!(error.message.contains("UTF-8"), "{error}");
    }

    #[test]
    fn a_named_file_that_is_missing_or_a_folder_is_an_error() {
        let folder = Folder::new("named");
        let missing = folder.0.join("missing.toml");
        let error = load_config_from(Some(&missing), &folder.0).unwrap_err();
        assert_eq!((error.path, error.line), (missing, 1));

        let error = load_config_from(Some(&folder.0), Path::new("/nowhere")).unwrap_err();
        assert_eq!((error.path, error.line), (folder.0.clone(), 1));

        fs::create_dir(folder.file()).unwrap();
        let error = folder.load().unwrap_err();
        assert_eq!((error.path, error.line), (folder.file(), 1));
    }

    #[test]
    fn a_named_file_is_read_in_place_of_the_folders() {
        let folder = Folder::with("named-read", "background-opacity = 0.2\n");
        let named = folder.0.join("other.toml");
        fs::write(&named, "background-opacity = 0.5\n").unwrap();
        let config = load_config_from(Some(&named), &folder.0).unwrap();
        assert_eq!(config.background_opacity, 0.5);
    }

    #[test]
    fn a_key_given_twice_or_a_value_of_the_wrong_type_is_named_on_its_line() {
        refused_at(
            "twice",
            "background-opacity = 0.5\n\nbackground-opacity = 0.6\n",
            3,
            "duplicate key",
        );
        refused_at(
            "type",
            "\n\nbackground-opacity = \"high\"\n",
            3,
            "invalid type",
        );
        refused_at(
            "nan",
            "\n\nbackground-opacity = nan\n",
            3,
            "background-opacity",
        );
        refused_at("inf", "\n\nbackground-blur = inf\n", 3, "background-blur");
        refused_at(
            "huge",
            "\n\nbackground-blur = 1e39\n",
            3,
            "1000000000000000000000000000000000000000",
        );
        refused_at(
            "over",
            "\n\nbackground-opacity = 1.00000001\n",
            3,
            "1.00000001",
        );
    }

    #[test]
    fn the_boundary_values_load_and_a_negative_blur_does_not() {
        let config = loaded(
            "bounds",
            "background-opacity = 0.0\nbackground-image-opacity = 1\nbackground-blur = 0\n\
             [sidebar]\ntint-opacity = 1.0\n",
        );
        assert_eq!(config.background_opacity, 0.0);
        assert_eq!(config.background_image_opacity, 1.0);
        assert_eq!(config.background_blur, 0.0);
        assert_eq!(config.sidebar.tint_opacity, 1.0);
        refused_at("blur", "\n\nbackground-blur = -0.5\n", 3, "background-blur");
    }

    #[test]
    fn only_tilde_and_tilde_slash_are_expanded() {
        let image = |name, path: &str| {
            loaded(name, &format!("background-image = {path:?}\n")).background_image
        };
        assert_eq!(image("tilde", "~"), Some(home()));
        assert_eq!(
            image("absolute", "/pics/a.jpg"),
            Some(PathBuf::from("/pics/a.jpg"))
        );
        refused_at(
            "tilde-user",
            "\n\nbackground-image = \"~user/x\"\n",
            3,
            "background-image",
        );
        refused_at(
            "image-empty",
            "\n\nbackground-image = \"\"\n",
            3,
            "background-image",
        );
    }

    #[test]
    fn criterion_7_a_relative_image_is_in_the_folder_of_the_file_read() {
        let line = "background-image = \"pics/wall.png\"\n";
        let folder = Folder::with("c7-relative", line);
        let config = folder.load().unwrap();
        assert_eq!(
            config.background_image,
            Some(folder.0.join("pics/wall.png"))
        );

        let elsewhere = Folder::new("c7-named");
        let named = elsewhere.0.join("other.toml");
        fs::write(&named, line).unwrap();
        let config = load_config_from(Some(&named), &folder.0).unwrap();
        assert_eq!(
            config.background_image,
            Some(elsewhere.0.join("pics/wall.png"))
        );

        let image = |name, path: &str| {
            loaded(name, &format!("background-image = {path:?}\n")).background_image
        };
        assert_eq!(
            image("c7-absolute", "/w.png"),
            Some(PathBuf::from("/w.png"))
        );
        assert_eq!(image("c7-home", "~/w.png"), Some(home().join("w.png")));
    }

    #[test]
    fn a_tint_is_six_hex_digits_of_either_case() {
        let tint = loaded("upper", "[sidebar]\ntint = \"#A0b1FF\"\n")
            .sidebar
            .tint;
        assert_eq!(tint, Some(Rgb(0xa0, 0xb1, 0xff)));
        refused_at("short", "\n[sidebar]\ntint = \"#FFF\"\n", 3, "tint");
        refused_at("sign", "\n[sidebar]\ntint = \"#+FFFFF\"\n", 3, "tint");
    }

    #[test]
    fn a_socket_table_takes_only_access() {
        refused_at(
            "socket-key",
            "[socket]\naccess = \"off\"\nwho = 1\n",
            3,
            "who",
        );
        let off = loaded("socket-off", "[socket]\naccess = \"off\"\n");
        assert_eq!(off.socket.access, SocketAccess::Off);
    }

    #[test]
    fn the_passed_over_tables_may_hold_anything() {
        let config = loaded(
            "passed-over",
            "keys = 5\n\
             [agents.claude]\ncommand = [1, { a = 2 }]\nanything = true\n\
             [agents.new]\n\
             [browser]\nengine = 7\n\
             [memory.deep.er]\nx = 1\n\
             [sidebar]\nshow = { not = \"a list\" }\nworkspaces = 3\n",
        );
        assert_eq!(config, Config::default());
    }
}

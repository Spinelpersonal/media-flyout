use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use toml_edit::{DocumentMut, Item};

use crate::hotkey::Shortcut;

const EXAMPLE: &str = include_str!("../../config.example.toml");
const MAX_CONFIG_BYTES: u64 = 64 * 1024;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Position {
    #[default]
    TopCenter,
    TopLeft,
    TopRight,
    BottomCenter,
    BottomLeft,
    BottomRight,
}

impl Position {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "top-center" => Some(Self::TopCenter),
            "top-left" => Some(Self::TopLeft),
            "top-right" => Some(Self::TopRight),
            "bottom-center" => Some(Self::BottomCenter),
            "bottom-left" => Some(Self::BottomLeft),
            "bottom-right" => Some(Self::BottomRight),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Monitor {
    #[default]
    Active,
    Cursor,
    Primary,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    Dark,
    Light,
    System,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ControlColorMode {
    Default,
    #[default]
    Artwork,
    Custom,
}

/// Opt-in live acrylic backdrop for the main flyout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GlassMode {
    #[default]
    Off,
    Acrylic,
}

impl GlassMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            // "frosted" was the earlier snapshot-based mode; keep existing
            // configs working by upgrading them to live acrylic.
            "acrylic" | "frosted" => Some(Self::Acrylic),
            _ => None,
        }
    }

    pub fn is_on(self) -> bool {
        self != Self::Off
    }
}

/// Text size of the on-screen lyrics overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverlaySize {
    Small,
    #[default]
    Medium,
    Large,
}

impl OverlaySize {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "small" => Some(Self::Small),
            "medium" => Some(Self::Medium),
            "large" => Some(Self::Large),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }
}

pub const DEFAULT_ACRYLIC_TRANSPARENCY: u8 = 40;
/// Most see-through the acrylic can be while text is sure to stay readable.
/// The accent-policy blur has no luminosity layer, so beyond about half
/// transparency a white or black window behind the flyout can pull the tint
/// below 3:1 contrast with the text. Higher values are allowed; the settings
/// dialog warns about them.
pub const READABLE_ACRYLIC_TRANSPARENCY: u8 = 50;

/// Alpha of the theme tint laid over the acrylic blur for a transparency
/// percentage: 0% is a solid tint and 100% leaves only the blur.
pub fn acrylic_tint_alpha(transparency: u8) -> u8 {
    let opacity = 100 - u32::from(transparency.min(100));
    ((opacity * 255 + 50) / 100) as u8
}

pub const DEFAULT_CONTROL_COLOR: [u8; 3] = [153, 160, 165];

pub(crate) fn parse_hex_color(text: &str) -> Result<[u8; 3], &'static str> {
    let text = text.trim();
    let digits = text.strip_prefix('#').unwrap_or(text);
    let error = "Enter a six-digit hex colour, such as #2A9D8F.";
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error);
    }
    let [_, r, g, b] = u32::from_str_radix(digits, 16)
        .map_err(|_| error)?
        .to_be_bytes();
    Ok([r, g, b])
}

pub(crate) fn format_hex_color([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub shortcut: String,
    pub position: Position,
    pub monitor: Monitor,
    pub margin: u16,
    pub preferred_app: Option<String>,
    pub remember_preferred_app: bool,
    pub theme: Theme,
    pub glass: GlassMode,
    /// How much of the live acrylic blur shows through the theme tint, 0–100%.
    pub acrylic_transparency: u8,
    pub control_color_mode: ControlColorMode,
    pub custom_control_color: [u8; 3],
    pub autostart: bool,
    pub animations: bool,
    pub show_progress: bool,
    pub show_visualizer: bool,
    pub listening_history: bool,
    pub notifications_enabled: bool,
    pub notification_seconds: u16,
    pub notification_position: Position,
    pub notification_hide_fullscreen: bool,
    pub dismiss_after_seconds: u16,
    pub dismiss_on_outside_click: bool,
    /// Open the flyout when the pointer rests at the top centre of a screen.
    pub open_on_hover: bool,
    /// Publish the playing track as a Discord Rich Presence.
    pub discord_presence: bool,
    /// Leave Spotify and Spotify clients such as Spotifast to Discord's own
    /// Spotify integration.
    pub discord_skip_spotify: bool,
    /// Look up public album cover URLs for the presence.
    pub discord_covers: bool,
    /// Show the current line of synced lyrics on screen while a track plays.
    pub lyrics_overlay: bool,
    pub lyrics_overlay_position: Position,
    pub lyrics_overlay_size: OverlaySize,
    /// Show the upcoming line, smaller, under the current one.
    pub lyrics_overlay_next_line: bool,
    pub lyrics_overlay_hide_fullscreen: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            shortcut: "Ctrl+Space".into(),
            position: Position::TopCenter,
            monitor: Monitor::Active,
            margin: 20,
            preferred_app: None,
            remember_preferred_app: false,
            theme: Theme::Dark,
            glass: GlassMode::Off,
            acrylic_transparency: DEFAULT_ACRYLIC_TRANSPARENCY,
            control_color_mode: ControlColorMode::Artwork,
            custom_control_color: DEFAULT_CONTROL_COLOR,
            autostart: false,
            animations: true,
            show_progress: true,
            show_visualizer: false,
            listening_history: false,
            notifications_enabled: false,
            notification_seconds: 4,
            notification_position: Position::BottomRight,
            notification_hide_fullscreen: true,
            dismiss_after_seconds: 10,
            dismiss_on_outside_click: true,
            open_on_hover: false,
            discord_presence: false,
            discord_skip_spotify: true,
            discord_covers: true,
            lyrics_overlay: false,
            lyrics_overlay_position: Position::BottomCenter,
            lyrics_overlay_size: OverlaySize::Medium,
            lyrics_overlay_next_line: true,
            lyrics_overlay_hide_fullscreen: true,
        }
    }
}

pub struct ConfigStore {
    pub path: PathBuf,
    pub settings: Settings,
    pub warnings: Vec<String>,
}

impl ConfigStore {
    pub fn load(path: Option<PathBuf>) -> io::Result<Self> {
        let path = match path {
            Some(path) => path,
            None => default_path()?,
        };
        let path = std::path::absolute(path)?;
        let mut store = Self {
            path,
            settings: Settings::default(),
            warnings: Vec::new(),
        };
        if !store.path.exists()
            && let Err(error) = store.create()
        {
            store
                .warnings
                .push(format!("Cannot create settings: {error}"));
        }
        if let Err(error) = store.reload() {
            store
                .warnings
                .push(format!("Cannot read settings; using defaults: {error}"));
        }
        Ok(store)
    }

    fn create(&self) -> io::Result<()> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)
        {
            Ok(mut file) => {
                file.write_all(EXAMPLE.as_bytes())?;
                file.sync_all()
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn reload(&mut self) -> io::Result<()> {
        let document = read_document(&self.path)?;
        let (settings, warnings) = parse(&document);
        self.settings = settings;
        self.warnings = warnings;
        Ok(())
    }

    /// Re-read before editing so unrelated manual edits and comments survive.
    /// Malformed files are never replaced with defaults.
    pub fn set(&mut self, key: &str, value: impl Into<toml_edit::Value>) -> io::Result<()> {
        self.set_many([(key, value.into())])
    }

    pub fn set_many<'a>(
        &mut self,
        edits: impl IntoIterator<Item = (&'a str, toml_edit::Value)>,
    ) -> io::Result<()> {
        let mut document = read_document(&self.path)?;
        for (key, value) in edits {
            let decor = document
                .get(key)
                .and_then(Item::as_value)
                .map(|value| value.decor().clone());
            document[key] = toml_edit::value(value);
            if let (Some(decor), Some(value)) = (decor, document[key].as_value_mut()) {
                *value.decor_mut() = decor;
            }
        }
        atomic_write(&self.path, document.to_string().as_bytes())?;
        let (settings, warnings) = parse(&document);
        self.settings = settings;
        self.warnings = warnings;
        Ok(())
    }
}

pub fn default_path() -> io::Result<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|value| !value.is_empty())
        .map(|path| PathBuf::from(path).join("MediaFlyout").join("config.toml"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "APPDATA is unavailable; provide --config <path>",
            )
        })
}

fn read_document(path: &Path) -> io::Result<DocumentMut> {
    let mut text = String::new();
    fs::File::open(path)?
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Settings file exceeds 64 KiB",
        ));
    }
    text.trim_start_matches('\u{feff}')
        .parse()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn atomic_write(path: &Path, contents: &[u8]) -> io::Result<()> {
    let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_extension(format!("toml.{}.{sequence}.tmp", std::process::id()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn parse(document: &DocumentMut) -> (Settings, Vec<String>) {
    let mut settings = Settings::default();
    let mut warnings = Vec::new();
    for (key, value) in document.iter() {
        let valid = match key {
            "shortcut" => value
                .as_str()
                .filter(|s| s.parse::<Shortcut>().is_ok())
                .map(|s| settings.shortcut = s.into())
                .is_some(),
            "position" => value
                .as_str()
                .and_then(Position::parse)
                .map(|p| settings.position = p)
                .is_some(),
            "notification_position" => value
                .as_str()
                .and_then(Position::parse)
                .map(|p| settings.notification_position = p)
                .is_some(),
            "notifications_enabled" => value
                .as_bool()
                .map(|b| settings.notifications_enabled = b)
                .is_some(),
            "notification_seconds" => value
                .as_integer()
                .filter(|n| (1..=60).contains(n))
                .map(|n| settings.notification_seconds = n as u16)
                .is_some(),
            "notification_hide_fullscreen" => value
                .as_bool()
                .map(|b| settings.notification_hide_fullscreen = b)
                .is_some(),
            "monitor" => value
                .as_str()
                .and_then(|s| {
                    Some(match s {
                        "active" => Monitor::Active,
                        "cursor" => Monitor::Cursor,
                        "primary" => Monitor::Primary,
                        _ => return None,
                    })
                })
                .map(|m| settings.monitor = m)
                .is_some(),
            "theme" => value
                .as_str()
                .and_then(|s| {
                    Some(match s {
                        "dark" => Theme::Dark,
                        "light" => Theme::Light,
                        "system" => Theme::System,
                        _ => return None,
                    })
                })
                .map(|t| settings.theme = t)
                .is_some(),
            "glass" => value
                .as_str()
                .and_then(GlassMode::parse)
                .map(|mode| settings.glass = mode)
                .is_some(),
            "acrylic_transparency" => value
                .as_integer()
                .filter(|n| (0..=100).contains(n))
                .map(|n| settings.acrylic_transparency = n as u8)
                .is_some(),
            "control_color_mode" => value
                .as_str()
                .and_then(|s| match s {
                    "default" => Some(ControlColorMode::Default),
                    "artwork" => Some(ControlColorMode::Artwork),
                    "custom" => Some(ControlColorMode::Custom),
                    _ => None,
                })
                .map(|mode| settings.control_color_mode = mode)
                .is_some(),
            "custom_control_color" => value
                .as_str()
                .and_then(|s| parse_hex_color(s).ok())
                .map(|rgb| settings.custom_control_color = rgb)
                .is_some(),
            "preferred_app" => value
                .as_str()
                .filter(|s| s.len() <= 512 && !s.chars().any(char::is_control))
                .map(|s| {
                    settings.preferred_app = (!s.trim().is_empty()).then(|| s.trim().to_owned())
                })
                .is_some(),
            "margin" => value
                .as_integer()
                .filter(|&n| (0..=256).contains(&n))
                .map(|n| settings.margin = n as u16)
                .is_some(),
            "dismiss_after_seconds" => value
                .as_integer()
                .filter(|&n| (0..=600).contains(&n))
                .map(|n| settings.dismiss_after_seconds = n as u16)
                .is_some(),
            "remember_preferred_app" => value
                .as_bool()
                .map(|b| settings.remember_preferred_app = b)
                .is_some(),
            "autostart" => value.as_bool().map(|b| settings.autostart = b).is_some(),
            "listening_history" => value
                .as_bool()
                .map(|b| settings.listening_history = b)
                .is_some(),
            "animations" => value.as_bool().map(|b| settings.animations = b).is_some(),
            "show_progress" => value
                .as_bool()
                .map(|b| settings.show_progress = b)
                .is_some(),
            "show_visualizer" => value
                .as_bool()
                .map(|b| settings.show_visualizer = b)
                .is_some(),
            "dismiss_on_outside_click" => value
                .as_bool()
                .map(|b| settings.dismiss_on_outside_click = b)
                .is_some(),
            "open_on_hover" => value
                .as_bool()
                .map(|b| settings.open_on_hover = b)
                .is_some(),
            "discord_presence" => value
                .as_bool()
                .map(|b| settings.discord_presence = b)
                .is_some(),
            "discord_skip_spotify" => value
                .as_bool()
                .map(|b| settings.discord_skip_spotify = b)
                .is_some(),
            "discord_covers" => value
                .as_bool()
                .map(|b| settings.discord_covers = b)
                .is_some(),
            "lyrics_overlay" => value
                .as_bool()
                .map(|b| settings.lyrics_overlay = b)
                .is_some(),
            "lyrics_overlay_position" => value
                .as_str()
                .and_then(Position::parse)
                .map(|p| settings.lyrics_overlay_position = p)
                .is_some(),
            "lyrics_overlay_size" => value
                .as_str()
                .and_then(OverlaySize::parse)
                .map(|size| settings.lyrics_overlay_size = size)
                .is_some(),
            "lyrics_overlay_next_line" => value
                .as_bool()
                .map(|b| settings.lyrics_overlay_next_line = b)
                .is_some(),
            "lyrics_overlay_hide_fullscreen" => value
                .as_bool()
                .map(|b| settings.lyrics_overlay_hide_fullscreen = b)
                .is_some(),
            _ => {
                warnings.push(format!("Unknown setting: {key}"));
                continue;
            }
        };
        if !valid {
            warnings.push(format!("Invalid {key}; using its default"));
        }
    }
    (settings, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn example_matches_defaults_and_autostart_is_opt_in() {
        let (settings, warnings) = parse(&EXAMPLE.parse().expect("example TOML"));
        assert_eq!(settings, Settings::default());
        assert!(warnings.is_empty());
        assert!(!settings.autostart);
        assert!(!settings.listening_history);
        assert!(!settings.notifications_enabled);
        let (enabled, warnings) = parse(&"listening_history = true".parse().unwrap());
        assert!(warnings.is_empty() && enabled.listening_history);
        assert!(!settings.show_visualizer);
        let (enabled, warnings) = parse(&"show_visualizer = true".parse().unwrap());
        assert!(warnings.is_empty() && enabled.show_visualizer);
        assert!(!settings.open_on_hover);
        let (enabled, warnings) = parse(&"open_on_hover = true".parse().unwrap());
        assert!(warnings.is_empty() && enabled.open_on_hover);
        assert!(!settings.discord_presence);
        assert!(settings.discord_skip_spotify && settings.discord_covers);
        let (enabled, warnings) = parse(
            &"discord_presence = true
discord_skip_spotify = false
discord_covers = false"
                .parse()
                .unwrap(),
        );
        assert!(warnings.is_empty() && enabled.discord_presence);
        assert!(!enabled.discord_skip_spotify && !enabled.discord_covers);
    }

    #[test]
    fn lyrics_overlay_is_opt_in_and_parses_per_field() {
        let defaults = Settings::default();
        assert!(!defaults.lyrics_overlay);
        assert_eq!(defaults.lyrics_overlay_position, Position::BottomCenter);
        assert_eq!(defaults.lyrics_overlay_size, OverlaySize::Medium);
        assert!(defaults.lyrics_overlay_next_line && defaults.lyrics_overlay_hide_fullscreen);
        let (settings, warnings) = parse(
            &r#"
            lyrics_overlay = true
            lyrics_overlay_position = "top-center"
            lyrics_overlay_size = "large"
            lyrics_overlay_next_line = false
            lyrics_overlay_hide_fullscreen = false
        "#
            .parse()
            .unwrap(),
        );
        assert!(warnings.is_empty());
        assert!(settings.lyrics_overlay);
        assert_eq!(settings.lyrics_overlay_position, Position::TopCenter);
        assert_eq!(settings.lyrics_overlay_size, OverlaySize::Large);
        assert!(!settings.lyrics_overlay_next_line);
        assert!(!settings.lyrics_overlay_hide_fullscreen);
        for size in [OverlaySize::Small, OverlaySize::Medium, OverlaySize::Large] {
            assert_eq!(OverlaySize::parse(size.name()), Some(size));
        }
        let (settings, warnings) = parse(
            &"lyrics_overlay_size = 'huge'\nlyrics_overlay_position = 'middle'\nlyrics_overlay = true"
                .parse()
                .unwrap(),
        );
        assert_eq!(warnings.len(), 2);
        assert_eq!(settings.lyrics_overlay_size, OverlaySize::Medium);
        assert_eq!(settings.lyrics_overlay_position, Position::BottomCenter);
        assert!(settings.lyrics_overlay);
    }

    #[test]
    fn notification_settings_parse_independently_from_main_flyout() {
        let (settings, warnings) = parse(
            &r#"
            notifications_enabled = true
            notification_seconds = 1
            notification_position = "top-left"
            notification_hide_fullscreen = false
        "#
            .parse()
            .unwrap(),
        );
        assert!(warnings.is_empty());
        assert!(settings.notifications_enabled);
        assert_eq!(settings.notification_seconds, 1);
        assert_eq!(settings.notification_position, Position::TopLeft);
        assert_eq!(settings.position, Position::TopCenter);
        assert!(!settings.notification_hide_fullscreen);
        for duration in [0, 61] {
            let (settings, warnings) = parse(
                &format!("notification_seconds = {duration}")
                    .parse()
                    .unwrap(),
            );
            assert_eq!(settings.notification_seconds, 4);
            assert_eq!(warnings.len(), 1);
        }
    }
    #[test]
    fn invalid_fields_do_not_discard_valid_preferences() {
        let document = "shortcut = 'F12'\nmargin = -1\ndismiss_after_seconds = 99999\ntheme = 'light'\npreferred_app = 'Spotify.exe'\nautostart = 'yes'\nunrecognized = true".parse().expect("TOML");
        let (settings, warnings) = parse(&document);
        assert_eq!(settings.shortcut, "Ctrl+Space");
        assert_eq!(settings.theme, Theme::Light);
        assert_eq!(settings.preferred_app.as_deref(), Some("Spotify.exe"));
        assert!(!settings.autostart);
        assert_eq!(warnings.len(), 5);
    }
    #[test]
    fn colour_settings_accept_rgb_and_fall_back_per_field() {
        let (legacy, warnings) = parse(&DocumentMut::new());
        assert!(warnings.is_empty());
        assert_eq!(legacy.control_color_mode, ControlColorMode::Artwork);
        for (name, mode) in [
            ("default", ControlColorMode::Default),
            ("artwork", ControlColorMode::Artwork),
            ("custom", ControlColorMode::Custom),
        ] {
            let doc = format!("control_color_mode = '{name}'\ncustom_control_color = '#aB019e'")
                .parse()
                .unwrap();
            let (settings, warnings) = parse(&doc);
            assert!(warnings.is_empty());
            assert_eq!(settings.control_color_mode, mode);
            assert_eq!(settings.custom_control_color, [0xAB, 0x01, 0x9E]);
        }
        let (settings, warnings) = parse(
            &"control_color_mode = 'missing'\ncustom_control_color = '#12345G'\ntheme = 'light'"
                .parse()
                .unwrap(),
        );
        assert_eq!(warnings.len(), 2);
        assert_eq!(settings.control_color_mode, ControlColorMode::Artwork);
        assert_eq!(settings.custom_control_color, DEFAULT_CONTROL_COLOR);
        assert_eq!(settings.theme, Theme::Light);
        for invalid in ["", "#123", "+12345", "#12345678", "é1234"] {
            assert!(parse_hex_color(invalid).is_err());
        }
    }
    #[test]
    fn acrylic_transparency_maps_to_tint_alpha() {
        assert_eq!(acrylic_tint_alpha(0), 255);
        assert_eq!(acrylic_tint_alpha(40), 153);
        assert_eq!(acrylic_tint_alpha(50), 128);
        assert_eq!(acrylic_tint_alpha(100), 0);
        assert_eq!(acrylic_tint_alpha(200), 0);
    }

    #[test]
    fn glass_modes_parse_and_fall_back_per_field() {
        let (default, warnings) = parse(&DocumentMut::new());
        assert!(warnings.is_empty());
        assert_eq!(default.glass, GlassMode::Off);
        for (name, expected) in [
            ("off", GlassMode::Off),
            ("acrylic", GlassMode::Acrylic),
            ("frosted", GlassMode::Acrylic),
        ] {
            let (settings, warnings) = parse(&format!("glass = '{name}'").parse().unwrap());
            assert!(warnings.is_empty());
            assert_eq!(settings.glass, expected);
        }
        let (settings, warnings) = parse(
            &"glass = 'mirror'\ntheme = 'light'\nshow_progress = false"
                .parse()
                .unwrap(),
        );
        assert_eq!(warnings.len(), 1);
        assert_eq!(settings.glass, GlassMode::Off);
        assert_eq!(settings.theme, Theme::Light);
        assert!(!settings.show_progress);
        assert_eq!(default.acrylic_transparency, DEFAULT_ACRYLIC_TRANSPARENCY);
        let (settings, warnings) = parse(&"acrylic_transparency = 25".parse().unwrap());
        assert!(warnings.is_empty());
        assert_eq!(settings.acrylic_transparency, 25);
        let (settings, warnings) = parse(&"acrylic_transparency = 75".parse().unwrap());
        assert!(warnings.is_empty());
        assert_eq!(settings.acrylic_transparency, 75);
        for invalid in ["-1", "101", "'high'", "0.5"] {
            let (settings, warnings) =
                parse(&format!("acrylic_transparency = {invalid}").parse().unwrap());
            assert_eq!(warnings.len(), 1, "{invalid}");
            assert_eq!(settings.acrylic_transparency, DEFAULT_ACRYLIC_TRANSPARENCY);
        }
        let (settings, warnings) = parse(&"glass = 'liquid'".parse().unwrap());
        assert_eq!(warnings.len(), 1);
        assert_eq!(settings.glass, GlassMode::Off);
        let (settings, warnings) = parse(&"glass = true".parse().unwrap());
        assert_eq!(warnings.len(), 1);
        assert_eq!(settings.glass, GlassMode::Off);
    }

    #[test]
    fn edits_preserve_comments_and_reject_malformed_files() {
        let path = std::env::temp_dir().join(format!(
            "media-flyout-config-test-{}.toml",
            std::process::id()
        ));
        fs::write(
            &path,
            "# My settings\npreferred_app = '' # keep this\ntheme = 'light'\n",
        )
        .expect("test file");
        let mut store = ConfigStore::load(Some(path.clone())).expect("load");
        store.set("preferred_app", "Spotify.exe").expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("# keep this"));
        assert!(text.contains("# My settings"));
        assert_eq!(store.settings.theme, Theme::Light);
        fs::write(&path, "theme = [").expect("malformed fixture");
        assert!(store.set("autostart", true).is_err());
        assert_eq!(fs::read_to_string(&path).expect("read"), "theme = [");
        fs::remove_file(path).expect("remove fixture");
    }
}

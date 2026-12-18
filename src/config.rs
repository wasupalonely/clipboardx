//! User configuration loaded from a TOML file.
//!
//! The user chooses the values, but the program enforces hard limits:
//! out-of-range numbers are clamped (with a warning) so a typo such as
//! `max_entries = 1000000` can never make clipboardx unusable.

use std::fmt;
use std::fs;
use std::io;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

#[cfg(test)]
use crate::appearance::Rgb;
use crate::appearance::{Appearance, Palette, Theme, parse_color};
use crate::keys::{
    InvalidSetting, KeyBinding, PickerCommand, PickerKeys, check_global_binding, parse_binding,
};
use crate::privacy::CapturePolicy;

/// Commented config written on first run; also the source of truth for defaults.
pub(crate) const DEFAULT_CONFIG_TEMPLATE: &str = include_str!("../assets/config.default.toml");

pub(crate) const MAX_ENTRIES_RANGE: RangeInclusive<u64> = 1..=10_000;
pub(crate) const MAX_ENTRY_SIZE_KB_RANGE: RangeInclusive<u64> = 1..=10_240;
pub(crate) const MAX_IMAGE_SIZE_KB_RANGE: RangeInclusive<u64> = 1..=51_200;
pub(crate) const WATCH_INTERVAL_MS_RANGE: RangeInclusive<u64> = 50..=2_000;
pub(crate) const SECRET_TTL_SECONDS_RANGE: RangeInclusive<u64> = 5..=600;
pub(crate) const FONT_SIZE_RANGE: RangeInclusive<u64> = 8..=40;
pub(crate) const WINDOW_WIDTH_RANGE: RangeInclusive<u64> = 320..=3_000;
pub(crate) const WINDOW_HEIGHT_RANGE: RangeInclusive<u64> = 200..=2_000;

const DEFAULT_MAX_ENTRIES: u64 = 100;
const DEFAULT_MAX_ENTRY_SIZE_KB: u64 = 1_024;
// Screenshots routinely exceed the 1 MB text default, so images get their own limit.
const DEFAULT_MAX_IMAGE_SIZE_KB: u64 = 5_120;
const DEFAULT_WATCH_INTERVAL_MS: u64 = 100;
const DEFAULT_SECRET_TTL_SECONDS: u64 = 30;

/// Validated settings, always inside their allowed ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Config {
    /// What each key does inside the picker (terminal and window alike).
    pub picker_keys: PickerKeys,
    /// The global hotkey the daemon registers to open the picker window; `None` when
    /// the user turned it off.
    pub open_picker: Option<KeyBinding>,
    /// The look of the picker window.
    pub appearance: Appearance,
    /// What the daemon keeps out of the history.
    pub privacy: CapturePolicy,
    pub max_entries: usize,
    pub max_entry_bytes: usize,
    pub max_image_bytes: usize,
    pub watch_interval_ms: u64,
    /// How long a detected secret stays in the history before it is forgotten.
    pub secret_ttl: Duration,
}

impl Default for Config {
    fn default() -> Self {
        parse("").expect("an empty config is valid").config
    }
}

/// Settings for a picker: the user's file, or the defaults together with why the file
/// could not be used. A picker still opens with a broken config; it shows the reason.
pub(crate) fn load_for_picker() -> (Config, Option<String>) {
    let Some(path) = crate::paths::config_file() else {
        return (Config::default(), None);
    };
    match load_or_create(&path) {
        Ok(loaded) => (loaded.config, None),
        Err(load_error) => (
            Config::default(),
            Some(format!("{load_error} (using default settings)")),
        ),
    }
}

/// A setting the user asked for that had to be adjusted to fit its limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigWarning {
    pub setting: &'static str,
    pub requested: u64,
    pub applied: u64,
}

impl fmt::Display for ConfigWarning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let direction = if self.requested > self.applied {
            "above the maximum"
        } else {
            "below the minimum"
        };
        write!(
            formatter,
            "{} = {} is {direction}; using {}",
            self.setting, self.requested, self.applied
        )
    }
}

/// Result of loading: the usable config plus anything the user should know about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoadedConfig {
    pub config: Config,
    pub warnings: Vec<ConfigWarning>,
}

#[derive(Debug)]
pub(crate) enum ConfigError {
    Read { path: PathBuf, source: io::Error },
    Create { path: PathBuf, source: io::Error },
    Parse { path: PathBuf, source: ParseError },
}

/// Why config text was refused: it is not valid TOML for our settings, or a value
/// cannot be used.
#[derive(Debug)]
pub(crate) enum ParseError {
    Toml(toml::de::Error),
    Invalid(InvalidSetting),
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Toml(toml_error) => write!(formatter, "{toml_error}"),
            Self::Invalid(invalid) => write!(formatter, "{}: {}", invalid.setting, invalid.message),
        }
    }
}

impl std::error::Error for ParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Toml(toml_error) => Some(toml_error),
            Self::Invalid(_) => None,
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => {
                write!(formatter, "cannot read config {}: {source}", path.display())
            }
            Self::Create { path, source } => {
                write!(
                    formatter,
                    "cannot create config {}: {source}",
                    path.display()
                )
            }
            Self::Parse { path, source } => {
                write!(formatter, "invalid config {}:\n{source}", path.display())
            }
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } | Self::Create { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
        }
    }
}

/// Raw file shape. Unknown keys are rejected so a misspelled setting fails loudly
/// instead of being silently ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawConfig {
    keys: RawKeys,
    history: RawHistory,
    daemon: RawDaemon,
    secrets: RawSecrets,
    appearance: RawAppearance,
}

/// Each picker command takes one binding or a list; a missing one keeps its default.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawKeys {
    open_picker: Option<String>,
    paste: Option<OneOrMany>,
    copy_only: Option<OneOrMany>,
    up: Option<OneOrMany>,
    down: Option<OneOrMany>,
    clear_search: Option<OneOrMany>,
    close: Option<OneOrMany>,
    pin: Option<OneOrMany>,
    actions: Option<OneOrMany>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(single) => vec![single],
            Self::Many(list) => list,
        }
    }
}

const DEFAULT_OPEN_PICKER: &str = "Super+Shift+V";

impl RawKeys {
    /// Missing means the default hotkey; an empty string turns it off.
    fn open_picker(&self) -> Result<Option<KeyBinding>, InvalidSetting> {
        let text = self.open_picker.as_deref().unwrap_or(DEFAULT_OPEN_PICKER);
        if text.trim().is_empty() {
            return Ok(None);
        }
        let invalid = |message| InvalidSetting {
            setting: "keys.open_picker".into(),
            message,
        };
        let binding = parse_binding(text).map_err(invalid)?;
        check_global_binding(&binding).map_err(invalid)?;
        Ok(Some(binding))
    }

    fn picker_keys(self) -> Result<PickerKeys, InvalidSetting> {
        let configured = [
            (PickerCommand::Paste, self.paste),
            (PickerCommand::CopyOnly, self.copy_only),
            (PickerCommand::Up, self.up),
            (PickerCommand::Down, self.down),
            (PickerCommand::ClearSearch, self.clear_search),
            (PickerCommand::Close, self.close),
            (PickerCommand::Pin, self.pin),
            (PickerCommand::Actions, self.actions),
        ];
        let texts: Vec<(PickerCommand, Vec<String>)> = configured
            .into_iter()
            .filter_map(|(command, bindings)| Some((command, bindings?.into_vec())))
            .collect();
        PickerKeys::from_texts(&texts)
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawHistory {
    max_entries: u64,
    max_entry_size_kb: u64,
    max_image_size_kb: u64,
    ignore_apps: Vec<String>,
    ignore_patterns: Vec<String>,
    store_images: bool,
}

impl Default for RawHistory {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_entry_size_kb: DEFAULT_MAX_ENTRY_SIZE_KB,
            max_image_size_kb: DEFAULT_MAX_IMAGE_SIZE_KB,
            ignore_apps: Vec::new(),
            ignore_patterns: Vec::new(),
            store_images: true,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawDaemon {
    watch_interval_ms: u64,
}

impl Default for RawDaemon {
    fn default() -> Self {
        Self {
            watch_interval_ms: DEFAULT_WATCH_INTERVAL_MS,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawSecrets {
    ttl_seconds: u64,
}

impl Default for RawSecrets {
    fn default() -> Self {
        Self {
            ttl_seconds: DEFAULT_SECRET_TTL_SECONDS,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawAppearance {
    theme: String,
    /// A font family name or a font file; empty uses the built-in fonts.
    font: String,
    font_size: u64,
    /// Missing means what the theme says.
    monospace: Option<bool>,
    width: u64,
    height: u64,
    colors: RawColors,
}

impl Default for RawAppearance {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            font: String::new(),
            font_size: 14,
            monospace: None,
            width: 640,
            height: 420,
            colors: RawColors::default(),
        }
    }
}

/// Each color replaces the theme's own; missing ones keep it.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawColors {
    background: Option<String>,
    text: Option<String>,
    muted: Option<String>,
    accent: Option<String>,
    selection: Option<String>,
    border: Option<String>,
}

impl RawColors {
    fn over(&self, mut palette: Palette) -> Result<Palette, InvalidSetting> {
        let overrides = [
            ("background", &self.background, &mut palette.background),
            ("text", &self.text, &mut palette.text),
            ("muted", &self.muted, &mut palette.muted),
            ("accent", &self.accent, &mut palette.accent),
            ("selection", &self.selection, &mut palette.selection),
            ("border", &self.border, &mut palette.border),
        ];
        for (name, requested, color) in overrides {
            if let Some(text) = requested {
                *color = parse_color(text).map_err(|message| InvalidSetting {
                    setting: format!("appearance.colors.{name}"),
                    message,
                })?;
            }
        }
        Ok(palette)
    }
}

impl RawAppearance {
    fn resolve(self, warnings: &mut Vec<ConfigWarning>) -> Result<Appearance, InvalidSetting> {
        let theme = Theme::parse(&self.theme).ok_or_else(|| InvalidSetting {
            setting: "appearance.theme".into(),
            message: format!("unknown theme `{}`; use {}", self.theme, Theme::NAMES),
        })?;
        let font = Some(self.font.trim().to_owned()).filter(|font| !font.is_empty());
        Ok(Appearance {
            theme,
            palette: self.colors.over(theme.palette())?,
            font,
            font_size: clamp_setting(
                "appearance.font_size",
                self.font_size,
                FONT_SIZE_RANGE,
                warnings,
            ),
            monospace: self.monospace.unwrap_or(theme.monospace()),
            width: clamp_setting("appearance.width", self.width, WINDOW_WIDTH_RANGE, warnings),
            height: clamp_setting(
                "appearance.height",
                self.height,
                WINDOW_HEIGHT_RANGE,
                warnings,
            ),
        })
    }
}

/// Parses config text, applying defaults for missing keys and clamping out-of-range values.
pub(crate) fn parse(toml_text: &str) -> Result<LoadedConfig, ParseError> {
    let raw: RawConfig = toml::from_str(toml_text).map_err(ParseError::Toml)?;
    let mut warnings = Vec::new();
    let open_picker = raw.keys.open_picker().map_err(ParseError::Invalid)?;
    let picker_keys = raw.keys.picker_keys().map_err(ParseError::Invalid)?;
    let privacy = CapturePolicy::new(
        &raw.history.ignore_apps,
        &raw.history.ignore_patterns,
        raw.history.store_images,
    )
    .map_err(ParseError::Invalid)?;
    let appearance = raw
        .appearance
        .resolve(&mut warnings)
        .map_err(ParseError::Invalid)?;

    let max_entries = clamp_setting(
        "history.max_entries",
        raw.history.max_entries,
        MAX_ENTRIES_RANGE,
        &mut warnings,
    );
    let max_entry_size_kb = clamp_setting(
        "history.max_entry_size_kb",
        raw.history.max_entry_size_kb,
        MAX_ENTRY_SIZE_KB_RANGE,
        &mut warnings,
    );
    let max_image_size_kb = clamp_setting(
        "history.max_image_size_kb",
        raw.history.max_image_size_kb,
        MAX_IMAGE_SIZE_KB_RANGE,
        &mut warnings,
    );
    let watch_interval_ms = clamp_setting(
        "daemon.watch_interval_ms",
        raw.daemon.watch_interval_ms,
        WATCH_INTERVAL_MS_RANGE,
        &mut warnings,
    );

    let secret_ttl_seconds = clamp_setting(
        "secrets.ttl_seconds",
        raw.secrets.ttl_seconds,
        SECRET_TTL_SECONDS_RANGE,
        &mut warnings,
    );

    let config = Config {
        picker_keys,
        open_picker,
        appearance,
        privacy,
        max_entries: to_usize(max_entries),
        max_entry_bytes: to_usize(max_entry_size_kb * 1_024),
        max_image_bytes: to_usize(max_image_size_kb * 1_024),
        watch_interval_ms,
        secret_ttl: Duration::from_secs(secret_ttl_seconds),
    };
    Ok(LoadedConfig { config, warnings })
}

fn clamp_setting(
    setting: &'static str,
    requested: u64,
    allowed: RangeInclusive<u64>,
    warnings: &mut Vec<ConfigWarning>,
) -> u64 {
    let applied = requested.clamp(*allowed.start(), *allowed.end());
    if applied != requested {
        warnings.push(ConfigWarning {
            setting,
            requested,
            applied,
        });
    }
    applied
}

/// Clamped values are at most ~10 million, which fits `usize` on every supported platform.
fn to_usize(clamped_value: u64) -> usize {
    usize::try_from(clamped_value).unwrap_or(usize::MAX)
}

/// Reads the config at `path`, creating it from the default template if it does not exist.
pub(crate) fn load_or_create(path: &Path) -> Result<LoadedConfig, ConfigError> {
    let toml_text = match fs::read_to_string(path) {
        Ok(existing_text) => existing_text,
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => {
            write_default_template(path)?;
            DEFAULT_CONFIG_TEMPLATE.to_owned()
        }
        Err(read_error) => {
            return Err(ConfigError::Read {
                path: path.to_path_buf(),
                source: read_error,
            });
        }
    };

    parse(&toml_text).map_err(|parse_error| ConfigError::Parse {
        path: path.to_path_buf(),
        source: parse_error,
    })
}

fn write_default_template(path: &Path) -> Result<(), ConfigError> {
    let to_create_error = |source| ConfigError::Create {
        path: path.to_path_buf(),
        source,
    };

    if let Some(parent_dir) = path.parent() {
        fs::create_dir_all(parent_dir).map_err(to_create_error)?;
    }

    // `create_new` never overwrites: if another process created the file meanwhile, keep theirs.
    let mut config_file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(config_file) => config_file,
        Err(open_error) if open_error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(open_error) => return Err(to_create_error(open_error)),
    };
    io::Write::write_all(&mut config_file, DEFAULT_CONFIG_TEMPLATE.as_bytes())
        .map_err(to_create_error)
}

#[cfg(test)]
fn resolve_path(xdg_config_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    let config_base = crate::paths::resolve_base_dir(xdg_config_home, home, ".config")?;
    Some(config_base.join("clipboardx").join("config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::keys::{PickerCommand, parse_binding};

    fn default_appearance() -> Appearance {
        Appearance {
            theme: Theme::Dark,
            palette: Theme::Dark.palette(),
            font: None,
            font_size: 14,
            monospace: false,
            width: 640,
            height: 420,
        }
    }

    fn defaults() -> Config {
        Config {
            picker_keys: PickerKeys::default(),
            open_picker: parse_binding("Super+Shift+V").ok(),
            appearance: default_appearance(),
            privacy: CapturePolicy::default(),
            max_entries: 100,
            max_entry_bytes: 1_024 * 1_024,
            max_image_bytes: 5_120 * 1_024,
            watch_interval_ms: 100,
            secret_ttl: Duration::from_secs(30),
        }
    }

    #[test]
    fn max_image_size_inside_range_is_used_as_given() {
        let loaded = parse("[history]\nmax_image_size_kb = 2048\n").unwrap();

        assert_eq!(loaded.config.max_image_bytes, 2_048 * 1_024);
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn max_image_size_outside_range_is_clamped_with_warning() {
        let too_big = parse("[history]\nmax_image_size_kb = 1000000\n").unwrap();
        let too_small = parse("[history]\nmax_image_size_kb = 0\n").unwrap();

        assert_eq!(too_big.config.max_image_bytes, 51_200 * 1_024);
        assert_eq!(
            too_big.warnings[0].to_string(),
            "history.max_image_size_kb = 1000000 is above the maximum; using 51200"
        );
        assert_eq!(too_small.config.max_image_bytes, 1_024);
        assert_eq!(too_small.warnings.len(), 1);
    }

    #[test]
    fn secret_ttl_inside_range_is_used_as_given() {
        let loaded = parse("[secrets]\nttl_seconds = 90\n").unwrap();

        assert_eq!(loaded.config.secret_ttl, Duration::from_secs(90));
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn secret_ttl_outside_range_is_clamped_with_warning() {
        let too_long = parse("[secrets]\nttl_seconds = 3600\n").unwrap();
        let too_short = parse("[secrets]\nttl_seconds = 1\n").unwrap();

        assert_eq!(too_long.config.secret_ttl, Duration::from_secs(600));
        assert_eq!(
            too_long.warnings[0].to_string(),
            "secrets.ttl_seconds = 3600 is above the maximum; using 600"
        );
        assert_eq!(too_short.config.secret_ttl, Duration::from_secs(5));
        assert_eq!(
            too_short.warnings[0].to_string(),
            "secrets.ttl_seconds = 1 is below the minimum; using 5"
        );
    }

    #[test]
    fn default_template_parses_to_defaults_without_warnings() {
        let loaded = parse(DEFAULT_CONFIG_TEMPLATE).unwrap();

        assert_eq!(loaded.config, defaults());
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn empty_file_uses_defaults() {
        let loaded = parse("").unwrap();

        assert_eq!(loaded.config, defaults());
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn values_inside_range_are_used_as_given() {
        let loaded = parse(
            "[history]\nmax_entries = 500\nmax_entry_size_kb = 64\n[daemon]\nwatch_interval_ms = 250\n",
        )
        .unwrap();

        assert_eq!(
            loaded.config,
            Config {
                picker_keys: PickerKeys::default(),
                open_picker: parse_binding("Super+Shift+V").ok(),
                appearance: default_appearance(),
                privacy: CapturePolicy::default(),
                max_entries: 500,
                max_entry_bytes: 64 * 1_024,
                max_image_bytes: 5_120 * 1_024,
                watch_interval_ms: 250,
                secret_ttl: Duration::from_secs(30),
            }
        );
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn missing_keys_keep_their_defaults() {
        let loaded = parse("[history]\nmax_entries = 20\n").unwrap();

        assert_eq!(loaded.config.max_entries, 20);
        assert_eq!(loaded.config.max_entry_bytes, defaults().max_entry_bytes);
        assert_eq!(
            loaded.config.watch_interval_ms,
            defaults().watch_interval_ms
        );
    }

    #[test]
    fn max_entries_above_limit_is_clamped_with_warning() {
        let loaded = parse("[history]\nmax_entries = 1000000\n").unwrap();

        assert_eq!(loaded.config.max_entries, 10_000);
        assert_eq!(
            loaded.warnings,
            vec![ConfigWarning {
                setting: "history.max_entries",
                requested: 1_000_000,
                applied: 10_000,
            }]
        );
        assert_eq!(
            loaded.warnings[0].to_string(),
            "history.max_entries = 1000000 is above the maximum; using 10000"
        );
    }

    #[test]
    fn values_below_minimum_are_clamped_with_warnings() {
        let loaded = parse(
            "[history]\nmax_entries = 0\nmax_entry_size_kb = 0\n[daemon]\nwatch_interval_ms = 1\n",
        )
        .unwrap();

        assert_eq!(loaded.config.max_entries, 1);
        assert_eq!(loaded.config.max_entry_bytes, 1_024);
        assert_eq!(loaded.config.watch_interval_ms, 50);
        assert_eq!(loaded.warnings.len(), 3);
        assert_eq!(
            loaded.warnings[2].to_string(),
            "daemon.watch_interval_ms = 1 is below the minimum; using 50"
        );
    }

    #[test]
    fn size_and_interval_above_limit_are_clamped() {
        let loaded =
            parse("[history]\nmax_entry_size_kb = 999999\n[daemon]\nwatch_interval_ms = 60000\n")
                .unwrap();

        assert_eq!(loaded.config.max_entry_bytes, 10_240 * 1_024);
        assert_eq!(loaded.config.watch_interval_ms, 2_000);
        assert_eq!(loaded.warnings.len(), 2);
    }

    #[test]
    fn picker_keys_accept_one_binding_or_a_list() {
        let loaded = parse("[keys]\npaste = \"Tab\"\nup = [\"Up\", \"Ctrl+K\"]\n").unwrap();
        let keys = &loaded.config.picker_keys;
        let command = |text: &str| keys.command_for(&parse_binding(text).unwrap());

        assert_eq!(command("Tab"), Some(PickerCommand::Paste));
        assert_eq!(command("Enter"), None);
        assert_eq!(command("Ctrl+K"), Some(PickerCommand::Up));
        assert_eq!(command("Ctrl+P"), None);
        assert_eq!(command("Ctrl+U"), Some(PickerCommand::ClearSearch));
    }

    #[test]
    fn invalid_picker_keys_name_the_setting() {
        let parse_error = parse("[keys]\nclose = \"Ctrl+U\"\n").unwrap_err();

        assert_eq!(
            parse_error.to_string(),
            "keys.close: `Ctrl+U` is already bound to keys.clear_search"
        );
    }

    #[test]
    fn open_picker_hotkey_defaults_to_super_shift_v() {
        let config = parse("").unwrap().config;

        assert_eq!(
            config.open_picker.map(|binding| binding.to_string()),
            Some("Super+Shift+V".to_owned())
        );
    }

    #[test]
    fn open_picker_hotkey_can_be_changed_or_disabled() {
        let custom = parse("[keys]\nopen_picker = \"ctrl+alt+h\"\n")
            .unwrap()
            .config;
        let disabled = parse("[keys]\nopen_picker = \"\"\n").unwrap().config;

        assert_eq!(
            custom.open_picker.map(|binding| binding.to_string()),
            Some("Ctrl+Alt+H".to_owned())
        );
        assert_eq!(disabled.open_picker, None);
    }

    #[test]
    fn invalid_open_picker_hotkey_names_the_setting() {
        let unparsable = parse("[keys]\nopen_picker = \"Super+\"\n").unwrap_err();
        let typing = parse("[keys]\nopen_picker = \"Shift+V\"\n").unwrap_err();

        assert_eq!(
            unparsable.to_string(),
            "keys.open_picker: missing key after `Super+`"
        );
        assert_eq!(
            typing.to_string(),
            "keys.open_picker: `Shift+V` would be taken from every program; add Ctrl, Alt or Super"
        );
    }

    #[test]
    fn appearance_defaults_to_the_dark_theme_and_built_in_font() {
        let appearance = parse("").unwrap().config.appearance;

        assert_eq!(appearance.theme, Theme::Dark);
        assert_eq!(appearance.palette, Theme::Dark.palette());
        assert_eq!(appearance.font, None);
        assert_eq!(appearance.font_size, 14);
        assert!(!appearance.monospace);
        assert_eq!((appearance.width, appearance.height), (640, 420));
    }

    #[test]
    fn appearance_theme_colors_and_font_can_be_changed() {
        let loaded = parse(
            "[appearance]\ntheme = \"Terminal\"\nfont = \"JetBrains Mono\"\nfont_size = 16\nwidth = 800\n\n[appearance.colors]\naccent = \"#ff8800\"\n",
        )
        .unwrap();
        let appearance = loaded.config.appearance;

        assert_eq!(appearance.theme, Theme::Terminal);
        assert!(appearance.monospace, "the terminal theme is monospaced");
        assert_eq!(appearance.palette.accent, Rgb(0xff, 0x88, 0x00));
        assert_eq!(
            appearance.palette.background,
            Theme::Terminal.palette().background
        );
        assert_eq!(appearance.font.as_deref(), Some("JetBrains Mono"));
        assert_eq!((appearance.font_size, appearance.width), (16, 800));
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn monospace_setting_overrides_the_theme() {
        let appearance = parse("[appearance]\ntheme = \"terminal\"\nmonospace = false\n")
            .unwrap()
            .config
            .appearance;

        assert!(!appearance.monospace);
    }

    #[test]
    fn appearance_sizes_out_of_range_are_clamped_with_a_warning() {
        let loaded = parse("[appearance]\nfont_size = 200\nheight = 10\n").unwrap();

        assert_eq!(loaded.config.appearance.font_size, 40);
        assert_eq!(loaded.config.appearance.height, 200);
        assert_eq!(loaded.warnings.len(), 2);
    }

    #[test]
    fn invalid_appearance_values_name_the_setting() {
        let theme = parse("[appearance]\ntheme = \"solarized\"\n").unwrap_err();
        let color = parse("[appearance.colors]\nselection = \"blue\"\n").unwrap_err();
        let unknown_color = parse("[appearance.colors]\nforeground = \"#fff\"\n").unwrap_err();

        assert_eq!(
            theme.to_string(),
            "appearance.theme: unknown theme `solarized`; use dark, light or terminal"
        );
        assert_eq!(
            color.to_string(),
            "appearance.colors.selection: `blue` is not a color; use #rrggbb or #rgb"
        );
        assert!(
            unknown_color
                .to_string()
                .contains("unknown field `foreground`"),
            "{unknown_color}"
        );
    }

    #[test]
    fn pin_key_can_be_changed() {
        let keys = parse("[keys]\npin = \"Ctrl+Y\"\n")
            .unwrap()
            .config
            .picker_keys;

        assert_eq!(
            keys.first_binding(PickerCommand::Pin)
                .map(|binding| binding.to_string()),
            Some("Ctrl+Y".to_owned())
        );
    }

    #[test]
    fn privacy_settings_default_to_recording_everything() {
        let privacy = parse("").unwrap().config.privacy;

        assert_eq!(privacy, CapturePolicy::default());
        assert!(privacy.store_images);
        assert!(!privacy.watches_apps());
    }

    #[test]
    fn privacy_settings_are_read_from_history() {
        let privacy = parse(
            "[history]\nignore_apps = [\"KeePassXC\"]\nignore_patterns = ['^\\d{16}$']\nstore_images = false\n",
        )
        .unwrap()
        .config
        .privacy;

        assert!(!privacy.store_images);
        assert!(privacy.app_skip_reason(b"keepassxc\0KeePassXC\0").is_some());
        assert!(privacy.text_skip_reason("4111111111111111").is_some());
    }

    #[test]
    fn invalid_ignore_pattern_names_the_setting() {
        let error = parse("[history]\nignore_patterns = [\"[a-\"]\n").unwrap_err();

        assert!(
            error
                .to_string()
                .starts_with("history.ignore_patterns: invalid pattern `[a-`: "),
            "{error}"
        );
    }

    #[test]
    fn misspelled_key_is_rejected() {
        let parse_error = parse("[history]\nmax_entires = 50\n").unwrap_err();

        assert!(parse_error.to_string().contains("max_entires"));
    }

    #[test]
    fn unknown_section_is_rejected() {
        assert!(parse("[histroy]\nmax_entries = 50\n").is_err());
    }

    #[test]
    fn negative_or_non_numeric_values_are_rejected() {
        assert!(parse("[history]\nmax_entries = -5\n").is_err());
        assert!(parse("[history]\nmax_entries = \"many\"\n").is_err());
    }

    #[test]
    fn load_or_create_writes_template_when_file_is_missing() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("nested/dir/config.toml");

        let loaded = load_or_create(&path).unwrap();

        assert_eq!(loaded.config, defaults());
        assert_eq!(fs::read_to_string(&path).unwrap(), DEFAULT_CONFIG_TEMPLATE);
    }

    #[test]
    fn load_or_create_reads_existing_file_without_overwriting_it() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("config.toml");
        let user_text = "[history]\nmax_entries = 42\n";
        fs::write(&path, user_text).unwrap();

        let loaded = load_or_create(&path).unwrap();

        assert_eq!(loaded.config.max_entries, 42);
        assert_eq!(fs::read_to_string(&path).unwrap(), user_text);
    }

    #[test]
    fn load_or_create_reports_path_on_invalid_file() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("config.toml");
        fs::write(&path, "[history]\nmax_entires = 50\n").unwrap();

        let load_error = load_or_create(&path).unwrap_err();

        assert!(matches!(load_error, ConfigError::Parse { .. }));
        assert!(load_error.to_string().contains(&path.display().to_string()));
    }

    #[test]
    fn resolve_path_prefers_xdg_config_home() {
        assert_eq!(
            resolve_path(Some("/custom/config"), Some("/home/user")),
            Some(PathBuf::from("/custom/config/clipboardx/config.toml"))
        );
    }

    #[test]
    fn resolve_path_falls_back_to_home_when_xdg_is_empty_or_relative() {
        let expected = Some(PathBuf::from("/home/user/.config/clipboardx/config.toml"));

        assert_eq!(resolve_path(None, Some("/home/user")), expected);
        assert_eq!(resolve_path(Some(""), Some("/home/user")), expected);
        // The XDG spec says relative paths must be ignored.
        assert_eq!(
            resolve_path(Some("relative/dir"), Some("/home/user")),
            expected
        );
    }

    #[test]
    fn resolve_path_is_none_without_any_base_directory() {
        assert_eq!(resolve_path(None, None), None);
        assert_eq!(resolve_path(None, Some("")), None);
    }
}

//! The look of the picker window (`[appearance]`): a built-in theme, color overrides,
//! the font and the window size. Nothing here reads any terminal's configuration.

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rgb(pub u8, pub u8, pub u8);

/// Parses `#rrggbb` or `#rgb`.
pub(crate) fn parse_color(text: &str) -> Result<Rgb, String> {
    let malformed = || format!("`{text}` is not a color; use #rrggbb or #rgb");
    let digits = text.trim().strip_prefix('#').ok_or_else(malformed)?;
    if !digits.chars().all(|digit| digit.is_ascii_hexdigit()) {
        return Err(malformed());
    }
    let channel = |hex: &str| u8::from_str_radix(hex, 16).map_err(|_| malformed());
    match digits.len() {
        6 => Ok(Rgb(
            channel(&digits[0..2])?,
            channel(&digits[2..4])?,
            channel(&digits[4..6])?,
        )),
        // #0f8 is #00ff88: each digit is doubled.
        3 => {
            let doubled = |index: usize| channel(&digits[index..=index].repeat(2));
            Ok(Rgb(doubled(0)?, doubled(1)?, doubled(2)?))
        }
        _ => Err(malformed()),
    }
}

/// The colors the window uses; every one can be overridden in `[appearance.colors]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Palette {
    pub background: Rgb,
    pub text: Rgb,
    /// Secondary text: ages, counts, the help line.
    pub muted: Rgb,
    /// The search text and its cursor.
    pub accent: Rgb,
    /// The highlighted row.
    pub selection: Rgb,
    pub border: Rgb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Theme {
    Dark,
    Light,
    /// Dark, high contrast, monospaced text everywhere.
    Terminal,
}

impl Theme {
    pub const NAMES: &'static str = "dark, light or terminal";

    pub fn parse(name: &str) -> Option<Theme> {
        match name.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Theme::Dark),
            "light" => Some(Theme::Light),
            "terminal" => Some(Theme::Terminal),
            _ => None,
        }
    }

    pub fn palette(self) -> Palette {
        match self {
            Theme::Dark => Palette {
                background: Rgb(0x1e, 0x1f, 0x22),
                text: Rgb(0xdc, 0xdc, 0xdc),
                muted: Rgb(0x8c, 0x8c, 0x8c),
                accent: Rgb(0x7a, 0xa2, 0xf7),
                selection: Rgb(0x2f, 0x3b, 0x54),
                border: Rgb(0x3a, 0x3c, 0x42),
            },
            Theme::Light => Palette {
                background: Rgb(0xfa, 0xfa, 0xfa),
                text: Rgb(0x1f, 0x23, 0x28),
                muted: Rgb(0x6e, 0x77, 0x81),
                accent: Rgb(0x09, 0x69, 0xda),
                selection: Rgb(0xdb, 0xe7, 0xfb),
                border: Rgb(0xd0, 0xd7, 0xde),
            },
            Theme::Terminal => Palette {
                background: Rgb(0x0c, 0x0c, 0x0c),
                text: Rgb(0xd0, 0xd0, 0xd0),
                muted: Rgb(0x80, 0x80, 0x80),
                accent: Rgb(0x5f, 0xd7, 0x5f),
                selection: Rgb(0x1f, 0x3a, 0x1f),
                border: Rgb(0x30, 0x30, 0x30),
            },
        }
    }

    pub fn is_dark(self) -> bool {
        self != Theme::Light
    }

    /// Whether every text is monospaced unless `appearance.monospace` says otherwise.
    pub fn monospace(self) -> bool {
        self == Theme::Terminal
    }
}

/// The resolved `[appearance]` settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Appearance {
    pub theme: Theme,
    pub palette: Palette,
    /// A font family name or a font file; `None` uses the built-in fonts.
    pub font: Option<String>,
    pub font_size: u64,
    pub monospace: bool,
    pub width: u64,
    pub height: u64,
}

/// Where a font setting points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FontSource {
    File(PathBuf),
    Family(String),
}

/// A value with a slash or a font extension is a file; anything else is a family name.
pub(crate) fn font_source(setting: &str) -> FontSource {
    let lowercase = setting.to_ascii_lowercase();
    let font_file = [".ttf", ".otf", ".ttc"]
        .iter()
        .any(|extension| lowercase.ends_with(extension));
    if setting.contains('/') || font_file {
        FontSource::File(PathBuf::from(setting))
    } else {
        FontSource::Family(setting.to_owned())
    }
}

/// Reads the answer of `fc-match --format='%{file}\n%{family}' <family>`. fontconfig
/// always answers with *some* font, so the answer is accepted only when one of its
/// family names is the requested one (ignoring case and spaces).
pub(crate) fn fontconfig_match(requested: &str, fc_output: &str) -> Result<PathBuf, String> {
    let normalized = |name: &str| {
        name.chars()
            .filter(|character| !character.is_whitespace())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let mut lines = fc_output.lines();
    let file = lines.next().unwrap_or("").trim();
    let families: Vec<&str> = lines
        .next()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|family| !family.is_empty())
        .collect();
    let wanted = normalized(requested);
    if !file.is_empty() && families.iter().any(|family| normalized(family) == wanted) {
        return Ok(PathBuf::from(file));
    }
    match families.first() {
        Some(fallback) => Err(format!(
            "font `{requested}` is not installed (fontconfig would use {fallback})"
        )),
        None => Err(format!("font `{requested}` is not installed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_parse_in_long_and_short_hex() {
        assert_eq!(parse_color("#1e90ff"), Ok(Rgb(0x1e, 0x90, 0xff)));
        assert_eq!(parse_color("#ABCDEF"), Ok(Rgb(0xab, 0xcd, 0xef)));
        assert_eq!(parse_color("#0f8"), Ok(Rgb(0x00, 0xff, 0x88)));
        assert_eq!(parse_color(" #000000 "), Ok(Rgb(0, 0, 0)));
    }

    #[test]
    fn malformed_colors_explain_the_format() {
        for text in ["1e90ff", "#12", "#1e90fg", "#1e90ff00", "red", ""] {
            assert_eq!(
                parse_color(text),
                Err(format!("`{text}` is not a color; use #rrggbb or #rgb")),
                "{text}"
            );
        }
    }

    #[test]
    fn themes_parse_by_name_case_insensitively() {
        assert_eq!(Theme::parse("dark"), Some(Theme::Dark));
        assert_eq!(Theme::parse("Light"), Some(Theme::Light));
        assert_eq!(Theme::parse("TERMINAL"), Some(Theme::Terminal));
        assert_eq!(Theme::parse("solarized"), None);
    }

    #[test]
    fn every_theme_has_readable_text_on_its_background() {
        // Rough luminance gap: text must stand clearly apart from the background.
        let luminance = |Rgb(red, green, blue): Rgb| {
            (u32::from(red) * 299 + u32::from(green) * 587 + u32::from(blue) * 114) / 1000
        };
        for theme in [Theme::Dark, Theme::Light, Theme::Terminal] {
            let palette = theme.palette();
            let gap = luminance(palette.text).abs_diff(luminance(palette.background));
            assert!(gap > 120, "{theme:?}: gap {gap}");
        }
    }

    #[test]
    fn only_the_terminal_theme_is_monospaced_and_only_light_is_light() {
        assert!(Theme::Terminal.monospace());
        assert!(!Theme::Dark.monospace());
        assert!(!Theme::Light.is_dark());
        assert!(Theme::Terminal.is_dark());
    }

    #[test]
    fn font_settings_are_files_or_family_names() {
        assert_eq!(
            font_source("~/fonts/Iosevka.ttf"),
            FontSource::File(PathBuf::from("~/fonts/Iosevka.ttf"))
        );
        assert_eq!(
            font_source("/usr/share/fonts/mono"),
            FontSource::File(PathBuf::from("/usr/share/fonts/mono"))
        );
        assert_eq!(
            font_source("Fira.OTF"),
            FontSource::File(PathBuf::from("Fira.OTF"))
        );
        assert_eq!(
            font_source("JetBrains Mono"),
            FontSource::Family("JetBrains Mono".into())
        );
    }

    #[test]
    fn fontconfig_answer_is_used_when_it_names_the_requested_family() {
        let answer =
            "/usr/share/fonts/jb/JetBrainsMono-Regular.ttf\nJetBrains Mono,JetBrains Mono NL";

        assert_eq!(
            fontconfig_match("jetbrainsmono", answer),
            Ok(PathBuf::from(
                "/usr/share/fonts/jb/JetBrainsMono-Regular.ttf"
            ))
        );
    }

    #[test]
    fn fontconfig_fallback_to_another_family_is_refused() {
        let answer = "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf\nNoto Sans";

        assert_eq!(
            fontconfig_match("JetBrains Mono", answer),
            Err("font `JetBrains Mono` is not installed (fontconfig would use Noto Sans)".into())
        );
    }

    #[test]
    fn empty_fontconfig_answer_is_an_error() {
        assert_eq!(
            fontconfig_match("Iosevka", ""),
            Err("font `Iosevka` is not installed".into())
        );
    }
}

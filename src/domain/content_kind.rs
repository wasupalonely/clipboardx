//! Guesses what a copied text is, so the picker can show an icon for it.
//!
//! The rules are deliberately conservative: when in doubt the answer is `Text`,
//! because a wrong icon is more confusing than no special icon.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContentKind {
    Text,
    Json,
    Url,
    Color,
    Path,
    Code,
    /// Never returned by `classify`: images are known from how they were captured.
    Image,
    /// Never returned by `classify`: secrets are decided by the recorder, and their
    /// text never leaves the daemon.
    Secret,
}

impl ContentKind {
    /// Every icon is a double-width emoji so list columns stay aligned.
    pub fn icon(self) -> &'static str {
        match self {
            Self::Text => "📝",
            Self::Json => "📦",
            Self::Url => "🔗",
            Self::Color => "🎨",
            Self::Path => "📁",
            Self::Code => "💻",
            // U+1F4F7 is double width on its own; emoji that need U+FE0F to become
            // wide render as one column in many terminals and break the alignment.
            Self::Image => "📷",
            // U+1F511 is double width without a variation selector, like the camera.
            Self::Secret => "🔑",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "JSON",
            Self::Url => "URL",
            Self::Color => "color",
            Self::Path => "path",
            Self::Code => "code",
            Self::Image => "image",
            Self::Secret => "secret",
        }
    }
}

/// Paths longer than this are almost certainly not a single path.
const MAX_PATH_CHARS: usize = 4_096;

/// Classifies `content`, trying the most specific kinds first.
pub(crate) fn classify(content: &str) -> ContentKind {
    let trimmed = content.trim();

    if trimmed.is_empty() {
        ContentKind::Text
    } else if parse_hex_color(trimmed).is_some() {
        ContentKind::Color
    } else if is_url(trimmed) {
        ContentKind::Url
    } else if is_json(trimmed) {
        ContentKind::Json
    } else if is_path(trimmed) {
        ContentKind::Path
    } else if looks_like_code(trimmed) {
        ContentKind::Code
    } else {
        ContentKind::Text
    }
}

const URL_SCHEMES: [&str; 7] = ["http", "https", "ftp", "ftps", "file", "ssh", "git"];

fn is_url(text: &str) -> bool {
    if text.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(address) = text.strip_prefix("mailto:") {
        return address.contains('@');
    }
    text.split_once("://")
        .is_some_and(|(scheme, rest)| URL_SCHEMES.contains(&scheme) && !rest.is_empty())
}

/// Only objects and arrays count: a bare number or string is better shown as text.
fn is_json(text: &str) -> bool {
    (text.starts_with('{') || text.starts_with('['))
        && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

fn is_path(text: &str) -> bool {
    if text.contains('\n') || text.chars().count() > MAX_PATH_CHARS {
        return false;
    }
    ["/", "~/", "./", "../"]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
        // "/ is the root" is a sentence, not a path.
        .is_some_and(|rest| !rest.starts_with(char::is_whitespace))
}

const CODE_LINE_STARTS: [&str; 24] = [
    "fn ",
    "pub ",
    "def ",
    "class ",
    "import ",
    "from ",
    "const ",
    "let ",
    "var ",
    "function ",
    "return ",
    "if ",
    "for ",
    "while ",
    "#include",
    "package ",
    "use ",
    "async ",
    "export ",
    "SELECT ",
    "INSERT ",
    "UPDATE ",
    "DELETE ",
    "CREATE ",
];

/// Multi-line text showing at least two independent signs of source code.
fn looks_like_code(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() < 2 {
        return false;
    }

    let ends_like_code = lines
        .iter()
        .any(|line| line.trim_end().ends_with([';', '{', '}', ':']));
    let starts_like_code = lines.iter().any(|line| {
        let code_start = line.trim_start();
        CODE_LINE_STARTS
            .iter()
            .any(|keyword| code_start.starts_with(keyword))
    });
    let indented = lines
        .iter()
        .any(|line| line.starts_with("  ") || line.starts_with('\t'));
    let has_operators = ["()", "=>", "->", "=="]
        .iter()
        .any(|operator| text.contains(operator));

    [ends_like_code, starts_like_code, indented, has_operators]
        .iter()
        .filter(|&&sign| sign)
        .count()
        >= 2
}

/// Parses `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa` into an RGB triple (alpha ignored).
pub(crate) fn parse_hex_color(text: &str) -> Option<(u8, u8, u8)> {
    let digits = text.trim().strip_prefix('#')?;
    if !digits.chars().all(|digit| digit.is_ascii_hexdigit()) {
        return None;
    }

    let channel = |hex: &str| u8::from_str_radix(hex, 16).ok();
    match digits.len() {
        // Short form: each digit is doubled, so "a" means "aa".
        3 | 4 => {
            let short = |index: usize| channel(&digits[index..=index].repeat(2));
            Some((short(0)?, short(1)?, short(2)?))
        }
        6 | 8 => Some((
            channel(&digits[0..2])?,
            channel(&digits[2..4])?,
            channel(&digits[4..6])?,
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_colors_in_all_lengths_are_colors() {
        for color in ["#fff", "#FFFA", "#1e90ff", "#1E90FF80", "  #abc  "] {
            assert_eq!(classify(color), ContentKind::Color, "{color}");
        }
    }

    #[test]
    fn hash_strings_that_are_not_colors_stay_text() {
        for text in ["#12345", "#ggg", "#hashtag", "#"] {
            assert_eq!(classify(text), ContentKind::Text, "{text}");
        }
    }

    #[test]
    fn hex_color_parses_short_and_long_forms() {
        assert_eq!(parse_hex_color("#1e90ff"), Some((0x1e, 0x90, 0xff)));
        assert_eq!(parse_hex_color("#fa0"), Some((0xff, 0xaa, 0x00)));
        assert_eq!(parse_hex_color("#1e90ff80"), Some((0x1e, 0x90, 0xff)));
        assert_eq!(parse_hex_color("1e90ff"), None);
    }

    #[test]
    fn single_link_is_url() {
        for url in [
            "https://example.com/path?q=1",
            "http://localhost:8080",
            "ftp://files.example.org/a.zip",
            "mailto:someone@example.com",
        ] {
            assert_eq!(classify(url), ContentKind::Url, "{url}");
        }
    }

    #[test]
    fn text_mentioning_a_link_is_not_url() {
        assert_eq!(
            classify("see https://example.com for details"),
            ContentKind::Text
        );
        assert_eq!(classify("https://"), ContentKind::Text);
    }

    #[test]
    fn objects_and_arrays_that_parse_are_json() {
        assert_eq!(classify(r#"{"json": "format"}"#), ContentKind::Json);
        assert_eq!(classify("[1, 2, 3]"), ContentKind::Json);
        assert_eq!(
            classify("{\n  \"nested\": {\"a\": [true, null]}\n}"),
            ContentKind::Json
        );
    }

    #[test]
    fn invalid_or_scalar_json_is_not_json() {
        assert_ne!(classify("{not json}"), ContentKind::Json);
        assert_eq!(classify("42"), ContentKind::Text);
        assert_eq!(classify("\"just a string\""), ContentKind::Text);
    }

    #[test]
    fn unix_paths_are_paths() {
        for path in [
            "/etc/hosts",
            "~/dev/personal/clipboardx",
            "./src/main.rs",
            "../README.md",
            "/home/user/My Documents/file.txt",
        ] {
            assert_eq!(classify(path), ContentKind::Path, "{path}");
        }
    }

    #[test]
    fn multiline_or_sentence_starting_with_slash_is_not_path() {
        assert_ne!(classify("/etc/hosts\n/etc/passwd"), ContentKind::Path);
        assert_eq!(classify("/ is the root"), ContentKind::Text);
    }

    #[test]
    fn multiline_source_code_is_code() {
        let rust = "fn main() {\n    println!(\"hi\");\n}";
        let python = "def greet(name):\n    return f\"hi {name}\"";
        let sql = "SELECT id, name\nFROM users\nWHERE active = 1;";

        assert_eq!(classify(rust), ContentKind::Code);
        assert_eq!(classify(python), ContentKind::Code);
        assert_eq!(classify(sql), ContentKind::Code);
    }

    #[test]
    fn ordinary_prose_is_text() {
        assert_eq!(
            classify("Remember to buy milk.\nAnd call mom tomorrow."),
            ContentKind::Text
        );
        assert_eq!(classify("hello world"), ContentKind::Text);
    }

    #[test]
    fn every_kind_has_a_double_width_icon_and_label() {
        for kind in [
            ContentKind::Text,
            ContentKind::Json,
            ContentKind::Url,
            ContentKind::Color,
            ContentKind::Path,
            ContentKind::Code,
            ContentKind::Image,
            ContentKind::Secret,
        ] {
            assert!(!kind.icon().is_empty());
            assert!(!kind.label().is_empty());
        }
    }

    #[test]
    fn image_kind_has_camera_icon_without_variation_selector() {
        assert_eq!(ContentKind::Image.icon(), "📷");
        assert!(!ContentKind::Image.icon().contains('\u{FE0F}'));
        assert_eq!(ContentKind::Image.label(), "image");
    }

    #[test]
    fn secret_kind_has_key_icon_without_variation_selector() {
        assert_eq!(ContentKind::Secret.icon(), "\u{1F511}");
        assert!(!ContentKind::Secret.icon().contains('\u{FE0F}'));
        assert_eq!(ContentKind::Secret.label(), "secret");
    }
}

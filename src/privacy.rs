//! What the daemon must not record (`history.ignore_apps`, `history.ignore_patterns`,
//! `history.store_images`).

use regex::{Regex, RegexBuilder};

use crate::keys::InvalidSetting;

/// Compiled patterns may use at most this much memory; a pattern that needs more is
/// rejected instead of slowing down every copy.
const PATTERN_SIZE_LIMIT: usize = 1 << 20;

#[derive(Debug, Clone)]
pub(crate) struct CapturePolicy {
    /// Lowercased WM_CLASS names.
    ignore_apps: Vec<String>,
    ignore_patterns: Vec<Regex>,
    pub store_images: bool,
}

impl Default for CapturePolicy {
    fn default() -> Self {
        Self {
            ignore_apps: Vec::new(),
            ignore_patterns: Vec::new(),
            store_images: true,
        }
    }
}

impl Eq for CapturePolicy {}

/// Patterns compare by their text: compiled regexes have no equality of their own.
impl PartialEq for CapturePolicy {
    fn eq(&self, other: &Self) -> bool {
        let sources = |policy: &Self| -> Vec<String> {
            policy
                .ignore_patterns
                .iter()
                .map(|pattern| pattern.as_str().to_owned())
                .collect()
        };
        self.ignore_apps == other.ignore_apps
            && self.store_images == other.store_images
            && sources(self) == sources(other)
    }
}

impl CapturePolicy {
    pub fn new(
        ignore_apps: &[String],
        ignore_patterns: &[String],
        store_images: bool,
    ) -> Result<Self, InvalidSetting> {
        let ignore_apps = ignore_apps
            .iter()
            .map(|app| app.trim().to_lowercase())
            .filter(|app| !app.is_empty())
            .collect();
        let ignore_patterns = ignore_patterns
            .iter()
            .map(|pattern| compile(pattern))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            ignore_apps,
            ignore_patterns,
            store_images,
        })
    }

    /// Whether the focused window has to be looked up on every copy.
    pub fn watches_apps(&self) -> bool {
        !self.ignore_apps.is_empty()
    }

    /// Why a copy made while a window with this raw WM_CLASS (`instance\0class\0`) is
    /// focused must not be recorded; `None` when it may be.
    pub fn app_skip_reason(&self, wm_class: &[u8]) -> Option<String> {
        let ignored = String::from_utf8_lossy(wm_class)
            .split('\0')
            .map(str::to_lowercase)
            .find(|name| !name.is_empty() && self.ignore_apps.contains(name))?;
        Some(format!(
            "copied in an ignored app ({ignored}, history.ignore_apps)"
        ))
    }

    /// Why a copied image must not be recorded; `None` when it may be.
    pub fn image_skip_reason(&self) -> Option<String> {
        (!self.store_images).then(|| "image not stored (history.store_images = false)".into())
    }

    /// Why `text` must not be recorded; `None` when it may be. The text itself is never
    /// part of the reason: it may be what the user wants kept out of sight.
    pub fn text_skip_reason(&self, text: &str) -> Option<String> {
        let pattern = self
            .ignore_patterns
            .iter()
            .find(|pattern| pattern.is_match(text))?;
        Some(format!(
            "text matches history.ignore_patterns `{}`",
            pattern.as_str()
        ))
    }
}

fn compile(pattern: &str) -> Result<Regex, InvalidSetting> {
    RegexBuilder::new(pattern)
        .size_limit(PATTERN_SIZE_LIMIT)
        .build()
        .map_err(|pattern_error| InvalidSetting {
            setting: "history.ignore_patterns".into(),
            message: format!("invalid pattern `{pattern}`: {pattern_error}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(apps: &[&str], patterns: &[&str]) -> CapturePolicy {
        let owned = |items: &[&str]| {
            items
                .iter()
                .map(|item| (*item).to_owned())
                .collect::<Vec<_>>()
        };
        CapturePolicy::new(&owned(apps), &owned(patterns), true).unwrap()
    }

    #[test]
    fn apps_match_either_wm_class_name_ignoring_case() {
        let policy = policy(&["KeePassXC", "firefox"], &[]);

        assert_eq!(
            policy.app_skip_reason(b"keepassxc\0KeePassXC\0"),
            Some("copied in an ignored app (keepassxc, history.ignore_apps)".into())
        );
        assert_eq!(
            policy.app_skip_reason(b"Navigator\0firefox\0"),
            Some("copied in an ignored app (firefox, history.ignore_apps)".into())
        );
        assert_eq!(policy.app_skip_reason(b"kitty\0kitty\0"), None);
    }

    #[test]
    fn windows_without_wm_class_are_never_ignored() {
        assert_eq!(policy(&["firefox"], &[]).app_skip_reason(b""), None);
    }

    #[test]
    fn blank_app_names_are_dropped() {
        let policy = policy(&["  ", ""], &[]);

        assert!(!policy.watches_apps());
        assert_eq!(policy.app_skip_reason(b"\0\0"), None);
    }

    #[test]
    fn texts_matching_any_pattern_are_skipped_without_showing_them() {
        let policy = policy(&[], &[r"^\d{16}$", "internal\\.example"]);

        assert_eq!(
            policy.text_skip_reason("4111111111111111"),
            Some("text matches history.ignore_patterns `^\\d{16}$`".into())
        );
        assert_eq!(
            policy.text_skip_reason("see https://internal.example/x"),
            Some("text matches history.ignore_patterns `internal\\.example`".into())
        );
        assert_eq!(policy.text_skip_reason("4111 1111"), None);
    }

    #[test]
    fn invalid_patterns_name_the_setting_and_the_pattern() {
        let error = CapturePolicy::new(&[], &["(unclosed".into()], true).unwrap_err();

        assert_eq!(error.setting, "history.ignore_patterns");
        assert!(
            error.message.starts_with("invalid pattern `(unclosed`: "),
            "{}",
            error.message
        );
    }

    #[test]
    fn patterns_too_large_to_compile_are_rejected() {
        let huge = "a{1000}{1000}".to_owned();

        let error = CapturePolicy::new(&[], &[huge], true).unwrap_err();

        assert!(
            error
                .message
                .starts_with("invalid pattern `a{1000}{1000}`: ")
        );
    }

    #[test]
    fn images_are_skipped_only_when_store_images_is_off() {
        let without_images = CapturePolicy::new(&[], &[], false).unwrap();

        assert_eq!(
            without_images.image_skip_reason(),
            Some("image not stored (history.store_images = false)".into())
        );
        assert_eq!(CapturePolicy::default().image_skip_reason(), None);
    }

    #[test]
    fn policies_compare_by_pattern_text() {
        assert_eq!(policy(&["a"], &["x+"]), policy(&["A"], &["x+"]));
        assert_ne!(policy(&[], &["x+"]), policy(&[], &["y+"]));
    }
}

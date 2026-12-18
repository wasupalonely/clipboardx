//! File locations following the XDG Base Directory spec.

use std::path::{Path, PathBuf};

const APP_DIR: &str = "clipboardx";

/// `$XDG_DATA_HOME/clipboardx/history.db`, falling back to `~/.local/share/clipboardx/history.db`.
pub fn history_db() -> Option<PathBuf> {
    app_file("XDG_DATA_HOME", ".local/share", "history.db")
}

/// `$XDG_CONFIG_HOME/clipboardx/config.toml`, falling back to `~/.config/clipboardx/config.toml`.
pub fn config_file() -> Option<PathBuf> {
    app_file("XDG_CONFIG_HOME", ".config", "config.toml")
}

fn app_file(xdg_variable: &str, home_fallback: &str, file_name: &str) -> Option<PathBuf> {
    let xdg_value = std::env::var(xdg_variable).ok();
    let home = std::env::var("HOME").ok();
    let base_dir = resolve_base_dir(xdg_value.as_deref(), home.as_deref(), home_fallback)?;
    Some(base_dir.join(APP_DIR).join(file_name))
}

/// Picks the XDG directory if it is an absolute path, otherwise `$HOME/<home_fallback>`.
/// The spec says relative XDG values must be ignored.
pub(crate) fn resolve_base_dir(
    xdg_value: Option<&str>,
    home: Option<&str>,
    home_fallback: &str,
) -> Option<PathBuf> {
    xdg_value
        .map(PathBuf::from)
        .filter(|xdg_dir| xdg_dir.is_absolute())
        .or_else(|| {
            home.filter(|home_dir| !home_dir.is_empty())
                .map(|home_dir| Path::new(home_dir).join(home_fallback))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_xdg_value_wins() {
        assert_eq!(
            resolve_base_dir(Some("/data"), Some("/home/user"), ".local/share"),
            Some(PathBuf::from("/data"))
        );
    }

    #[test]
    fn missing_empty_or_relative_xdg_value_falls_back_to_home() {
        let expected = Some(PathBuf::from("/home/user/.local/share"));

        assert_eq!(
            resolve_base_dir(None, Some("/home/user"), ".local/share"),
            expected
        );
        assert_eq!(
            resolve_base_dir(Some(""), Some("/home/user"), ".local/share"),
            expected
        );
        assert_eq!(
            resolve_base_dir(Some("rel"), Some("/home/user"), ".local/share"),
            expected
        );
    }

    #[test]
    fn no_base_directory_without_xdg_or_home() {
        assert_eq!(resolve_base_dir(None, None, ".config"), None);
        assert_eq!(resolve_base_dir(None, Some(""), ".config"), None);
    }
}

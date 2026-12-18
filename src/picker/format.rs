//! Text shown for an entry by both pickers (terminal and window): age, size and the
//! preview title. Kept free of any drawing library so both can share it.

use crate::domain::content_kind::ContentKind;
use crate::ipc::protocol::WireEntry;
use crate::keys::{PickerCommand, PickerKeys};

/// Title of the preview pane: the entry's kind plus its size, how much of it the
/// preview shows, or a secret's seconds left.
pub(crate) fn preview_title(entry: &WireEntry, secret_seconds_left: Option<u64>) -> String {
    let label = entry.kind.label();
    if let Some(seconds) = secret_seconds_left {
        // The size would hint at the secret's length for no benefit; the time left matters.
        return format!(" {label} · expires in {seconds} s ");
    }
    // An image preview is a summary, not a prefix of the content, so nothing is "truncated".
    if entry.kind != ContentKind::Image && entry.size_bytes > entry.preview.len() {
        format!(
            " {label} · first {} of {} ",
            format_size(entry.preview.len()),
            format_size(entry.size_bytes)
        )
    } else {
        format!(" {label} · {} ", format_size(entry.size_bytes))
    }
}

/// Short relative age such as "now", "42s", "5m", "3h" or "12d".
pub(crate) fn format_age(now_ms: i64, then_ms: i64) -> String {
    let seconds = now_ms.saturating_sub(then_ms).max(0) / 1_000;
    match seconds {
        0..=4 => "now".to_owned(),
        5..=59 => format!("{seconds}s"),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// Human-readable size such as "512 B" or "3.4 KB".
pub(crate) fn format_size(bytes: usize) -> String {
    if bytes < 1_024 {
        format!("{bytes} B")
    } else if bytes < 1_024 * 1_024 {
        format!("{:.1} KB", bytes as f64 / 1_024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1_024.0 * 1_024.0))
    }
}

/// One line listing what the configured keys do, such as
/// "Enter paste · Alt+Enter copy only · Up/Down move · Ctrl+U clear · Esc close".
/// Commands without a key are left out.
pub(crate) fn help_line(keys: &PickerKeys) -> String {
    let key_of = |command| {
        keys.first_binding(command)
            .map(|binding| binding.to_string())
    };
    let movement = match (key_of(PickerCommand::Up), key_of(PickerCommand::Down)) {
        (Some(up), Some(down)) => Some(format!("{up}/{down}")),
        (single, None) | (None, single) => single,
    };
    let parts = [
        (key_of(PickerCommand::Paste), "paste"),
        (key_of(PickerCommand::CopyOnly), "copy only"),
        (movement, "move"),
        (key_of(PickerCommand::ClearSearch), "clear"),
        (key_of(PickerCommand::Pin), "pin"),
        (key_of(PickerCommand::Actions), "actions"),
        (key_of(PickerCommand::Close), "close"),
    ];
    join_parts(&parts)
}

/// The keys that work while the actions menu is open.
pub(crate) fn menu_help_line(keys: &PickerKeys) -> String {
    let key_of = |command| {
        keys.first_binding(command)
            .map(|binding| binding.to_string())
    };
    let movement = match (key_of(PickerCommand::Up), key_of(PickerCommand::Down)) {
        (Some(up), Some(down)) => Some(format!("{up}/{down}")),
        (single, None) | (None, single) => single,
    };
    join_parts(&[
        (key_of(PickerCommand::Paste), "paste"),
        (key_of(PickerCommand::CopyOnly), "copy only"),
        (movement, "move"),
        (key_of(PickerCommand::Close), "back"),
    ])
}

fn join_parts(parts: &[(Option<String>, &str)]) -> String {
    parts
        .iter()
        .filter_map(|(key, what)| Some(format!("{} {what}", key.as_ref()?)))
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_line_lists_the_default_keys() {
        assert_eq!(
            help_line(&PickerKeys::default()),
            "Enter paste · Alt+Enter copy only · Up/Down move · Ctrl+U clear · Ctrl+T pin · Tab actions · Esc close"
        );
    }

    #[test]
    fn help_line_follows_configured_keys_and_skips_unbound_commands() {
        let keys = PickerKeys::from_texts(&[
            (PickerCommand::Paste, vec!["Tab".into()]),
            (PickerCommand::CopyOnly, vec![]),
            (PickerCommand::Down, vec![]),
        ])
        .unwrap();

        assert_eq!(
            help_line(&keys),
            "Tab paste · Up move · Ctrl+U clear · Ctrl+T pin · Esc close"
        );
    }

    #[test]
    fn age_uses_the_largest_whole_unit() {
        let now = 1_000_000_000;

        assert_eq!(format_age(now, now), "now");
        assert_eq!(format_age(now, now - 42_000), "42s");
        assert_eq!(format_age(now, now - 5 * 60_000), "5m");
        assert_eq!(format_age(now, now - 3 * 3_600_000), "3h");
        assert_eq!(format_age(now, now - 12 * 86_400_000), "12d");
    }

    #[test]
    fn age_from_the_future_is_now() {
        assert_eq!(format_age(0, 60_000), "now");
    }

    #[test]
    fn size_picks_a_readable_unit() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(3_482), "3.4 KB");
        assert_eq!(format_size(5 * 1_024 * 1_024), "5.0 MB");
    }

    #[test]
    fn preview_title_mentions_truncation() {
        let entry = WireEntry {
            id: String::new(),
            preview: "x".repeat(1_024),
            size_bytes: 4_096,
            copied_at_ms: 0,
            kind: ContentKind::Text,
            image_id: None,
            expires_in_ms: None,
            pinned: false,
        };

        assert_eq!(
            preview_title(&entry, None),
            " text · first 1.0 KB of 4.0 KB "
        );
    }

    #[test]
    fn preview_title_names_the_detected_kind() {
        let entry = WireEntry {
            id: String::new(),
            preview: "[1, 2]".into(),
            size_bytes: 6,
            copied_at_ms: 0,
            kind: ContentKind::Json,
            image_id: None,
            expires_in_ms: None,
            pinned: false,
        };

        assert_eq!(preview_title(&entry, None), " JSON · 6 B ");
    }
}

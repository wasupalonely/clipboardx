//! Wire format shared by the daemon and its clients: messages, entry ids and framing.

use std::io::{self, BufRead, Write};
use std::time::{Duration, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};

use crate::domain::content_kind::{ContentKind, classify};
use crate::domain::history::{ClipboardEntry, EntryContent, content_hash, to_unix_millis};
use crate::domain::secrets::SECRET_MASK;
use crate::domain::transform::TextAction;

/// Requests are tiny (`{"type":"copy","id":"<64 hex>"}`); anything bigger is refused early.
pub(crate) const MAX_REQUEST_BYTES: u64 = 64 * 1024;

/// Worst case list: 10,000 previews of 1 KB, where JSON escaping of control
/// characters (`\u00XX`) can grow each one up to 6x.
pub(crate) const MAX_RESPONSE_BYTES: u64 = 80 * 1024 * 1024;

/// Bytes of content sent per entry in a list; enough to recognize and fuzzy-search it.
pub(crate) const PREVIEW_BYTES: usize = 1_024;

pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Request {
    /// Most recent entries first, at most `limit` of them.
    List { limit: usize },
    /// Put the history entry with this `id` back on the system clipboard and, with
    /// `paste`, also paste it into the window that had the focus before the picker.
    /// Optional on the wire so older pickers still parse as copy-only.
    Copy {
        id: String,
        #[serde(default)]
        paste: bool,
    },
    /// The decrypted thumbnail of the image entry with this `id`; the picker never
    /// reads the (encrypted) image files itself.
    Thumbnail { id: String },
    /// Pin the entry with this `id`, or unpin it if it is pinned.
    TogglePin { id: String },
    /// Put the entry with this `id`, transformed by `action`, on the clipboard and,
    /// with `paste`, paste it as `Copy` does. Answered with `Copied`.
    Transform {
        id: String,
        action: TextAction,
        #[serde(default)]
        paste: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Response {
    Entries {
        entries: Vec<WireEntry>,
    },
    Copied,
    /// A thumbnail PNG, base64-encoded so it fits the JSON line protocol.
    Thumbnail {
        png: String,
    },
    /// The entry's pin after `TogglePin`.
    Pinned {
        pinned: bool,
    },
    Error {
        message: String,
    },
}

/// Encodes PNG bytes for `Response::Thumbnail`.
pub(crate) fn encode_png(png: &[u8]) -> String {
    BASE64.encode(png)
}

/// Decodes the PNG bytes of a `Response::Thumbnail`.
pub(crate) fn decode_png(encoded: &str) -> Result<Vec<u8>, String> {
    BASE64
        .decode(encoded)
        .map_err(|decode_error| format!("thumbnail is not valid base64: {decode_error}"))
}

/// A history entry as sent over the socket: an identifier plus a bounded preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WireEntry {
    /// Hex content hash; send it back in `Request::Copy`.
    pub id: String,
    /// The first `PREVIEW_BYTES` of the content, cut at a character boundary.
    pub preview: String,
    pub size_bytes: usize,
    pub copied_at_ms: i64,
    /// Detected from the full content, not the preview.
    pub kind: ContentKind,
    /// Pixel hash naming the image files on disk, so the picker can show the thumbnail.
    /// Absent for text; optional on the wire so older peers still parse each other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<String>,
    /// Milliseconds left before a secret is removed, counted from when the list was sent.
    /// Absent for regular entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_ms: Option<u64>,
    /// Pinned entries come first in a list. Absent when false, so older peers agree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
}

/// Hex identifier of a copied text.
pub(crate) fn entry_id(content: &str) -> String {
    to_hex(&content_hash(content))
}

/// Hex identifier of any history value; equals `entry_id` for text.
pub(crate) fn content_id(content: &EntryContent) -> String {
    to_hex(&content.hash())
}

fn to_hex(hash: &[u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Converts a history entry into its wire form; `now` measures a secret's time left.
pub(crate) fn wire_entry(entry: &ClipboardEntry, now: SystemTime) -> WireEntry {
    let copied_at_ms = to_unix_millis(entry.copied_at);
    match &entry.content {
        // Only the mask and the size leave the daemon; `Copy` by id still works because
        // the id is a one-way hash of the text.
        EntryContent::Text(text) if entry.is_secret() => WireEntry {
            id: entry_id(text),
            preview: SECRET_MASK.to_owned(),
            size_bytes: text.len(),
            copied_at_ms,
            kind: ContentKind::Secret,
            image_id: None,
            expires_in_ms: entry
                .expires_at
                .map(|expires_at| millis_until(expires_at, now)),
            pinned: false,
        },
        EntryContent::Text(text) => WireEntry {
            id: entry_id(text),
            preview: truncate_at_char_boundary(text, PREVIEW_BYTES).to_owned(),
            size_bytes: text.len(),
            copied_at_ms,
            kind: classify(text),
            image_id: None,
            expires_in_ms: None,
            pinned: entry.pinned,
        },
        // The summary doubles as the searchable text, so "image" finds every picture.
        EntryContent::Image(image) => WireEntry {
            id: content_id(&entry.content),
            preview: image.summary(),
            size_bytes: image.png_bytes,
            copied_at_ms,
            kind: ContentKind::Image,
            image_id: Some(image.id.clone()),
            expires_in_ms: None,
            pinned: entry.pinned,
        },
    }
}

/// Whole milliseconds from `now` until `deadline`; zero once it has passed.
fn millis_until(deadline: SystemTime, now: SystemTime) -> u64 {
    deadline
        .duration_since(now)
        .map(|left| u64::try_from(left.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn truncate_at_char_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    // Walk back to the start of the character that straddles the limit.
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    &text[..cut]
}

pub(crate) fn write_message(writer: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, message).map_err(io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// Reads one newline-terminated message, refusing anything over `max_bytes`.
/// Returns `Ok(None)` when the peer closed the connection without sending anything.
pub(crate) fn read_message(reader: impl BufRead, max_bytes: u64) -> Result<Option<String>, String> {
    let mut limited = reader.take(max_bytes + 1);
    let mut buffer = Vec::new();
    limited
        .read_until(b'\n', &mut buffer)
        .map_err(|read_error| format!("cannot read message: {read_error}"))?;

    if buffer.is_empty() {
        return Ok(None);
    }
    if buffer.len() as u64 > max_bytes {
        return Err(format!("message too large (limit {max_bytes} bytes)"));
    }
    String::from_utf8(buffer)
        .map(Some)
        .map_err(|_| "message is not valid UTF-8".to_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::BufReader;
    use std::time::Duration;

    pub(crate) fn wire(content: &str, copied_at_ms: i64) -> WireEntry {
        WireEntry {
            id: entry_id(content),
            preview: content.to_owned(),
            size_bytes: content.len(),
            copied_at_ms,
            kind: classify(content),
            image_id: None,
            expires_in_ms: None,
            pinned: false,
        }
    }

    #[test]
    fn pinned_flag_travels_only_when_set() {
        let mut entry = history_entry("keep");
        entry.pinned = true;
        let pinned = wire_entry(&entry, SystemTime::now());

        assert!(pinned.pinned);
        assert!(
            serde_json::to_string(&pinned)
                .unwrap()
                .contains("\"pinned\":true")
        );
        let plain = serde_json::to_string(&wire("x", 1)).unwrap();
        assert!(!plain.contains("pinned"), "{plain}");
        let older_daemon: WireEntry = serde_json::from_str(&plain).unwrap();
        assert!(!older_daemon.pinned);
    }

    #[test]
    fn transform_request_names_the_action() {
        let request = Request::Transform {
            id: "abc".into(),
            action: TextAction::JsonPretty,
            paste: true,
        };

        let json = serde_json::to_string(&request).unwrap();

        assert_eq!(
            json,
            "{\"type\":\"transform\",\"id\":\"abc\",\"action\":\"json_pretty\",\"paste\":true}"
        );
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);
    }

    #[test]
    fn toggle_pin_request_and_answer_round_trip() {
        let request = Request::TogglePin { id: "abc".into() };
        let answer = Response::Pinned { pinned: true };

        for (json, expected) in [
            (
                serde_json::to_string(&request).unwrap(),
                "{\"type\":\"toggle_pin\",\"id\":\"abc\"}",
            ),
            (
                serde_json::to_string(&answer).unwrap(),
                "{\"type\":\"pinned\",\"pinned\":true}",
            ),
        ] {
            assert_eq!(json, expected);
        }
    }

    fn history_entry(content: &str) -> ClipboardEntry {
        ClipboardEntry {
            content: content.into(),
            copied_at: std::time::UNIX_EPOCH + Duration::from_millis(42),
            expires_at: None,
            pinned: false,
        }
    }

    #[test]
    fn wire_entry_sends_image_kind_and_file_id_for_image_entries() {
        let image = crate::domain::history::ImageInfo {
            id: "ab".repeat(32),
            width: 1920,
            height: 1080,
            png_bytes: 123_456,
        };
        let content = EntryContent::Image(image.clone());
        let entry = ClipboardEntry {
            content: content.clone(),
            copied_at: std::time::UNIX_EPOCH + Duration::from_millis(42),
            expires_at: None,
            pinned: false,
        };

        let wired = wire_entry(&entry, SystemTime::UNIX_EPOCH);

        assert_eq!(
            wired,
            WireEntry {
                id: content_id(&content),
                preview: "image 1920×1080".into(),
                size_bytes: 123_456,
                copied_at_ms: 42,
                kind: ContentKind::Image,
                image_id: Some(image.id.clone()),
                expires_in_ms: None,
                pinned: false,
            }
        );
        assert_ne!(wired.id, entry_id(&image.id));
    }

    #[test]
    fn thumbnail_messages_are_tagged_json_with_base64_png() {
        let png = vec![0x89, b'P', b'N', b'G', 0, 255];

        let response = Response::Thumbnail {
            png: encode_png(&png),
        };

        assert_eq!(
            serde_json::to_string(&Request::Thumbnail { id: "ab".into() }).unwrap(),
            r#"{"type":"thumbnail","id":"ab"}"#
        );
        assert_eq!(
            serde_json::to_string(&response).unwrap(),
            r#"{"type":"thumbnail","png":"iVBORwD/"}"#
        );
        let Response::Thumbnail { png: encoded } = response else {
            unreachable!();
        };
        assert_eq!(decode_png(&encoded).unwrap(), png);
        assert!(decode_png("not base64!").is_err());
    }

    #[test]
    fn content_id_of_text_matches_entry_id() {
        assert_eq!(content_id(&"hello".into()), entry_id("hello"));
    }

    #[test]
    fn wire_entry_keeps_short_content_whole() {
        let wired = wire_entry(&history_entry("hello"), SystemTime::UNIX_EPOCH);

        assert_eq!(wired, wire("hello", 42));
    }

    #[test]
    fn wire_entry_truncates_preview_at_character_boundary() {
        // 'ñ' is 2 bytes, so PREVIEW_BYTES / 2 + 1 of them overflow the preview by one byte.
        let content = "ñ".repeat(PREVIEW_BYTES / 2 + 1);

        let wired = wire_entry(&history_entry(&content), SystemTime::UNIX_EPOCH);

        assert_eq!(wired.preview, "ñ".repeat(PREVIEW_BYTES / 2));
        assert_eq!(wired.size_bytes, content.len());
        assert_eq!(wired.id, entry_id(&content));
    }

    #[test]
    fn kind_is_detected_from_full_content_not_truncated_preview() {
        let long_json = format!(r#"{{"data": "{}"}}"#, "x".repeat(PREVIEW_BYTES * 2));

        let wired = wire_entry(&history_entry(&long_json), SystemTime::UNIX_EPOCH);

        assert!(wired.preview.len() < long_json.len());
        assert_eq!(wired.kind, ContentKind::Json);
    }

    #[test]
    fn entry_id_is_stable_hex_and_distinguishes_content() {
        assert_eq!(entry_id("a"), entry_id("a"));
        assert_ne!(entry_id("a"), entry_id("b"));
        assert_eq!(entry_id("a").len(), 64);
        assert!(entry_id("a").chars().all(|digit| digit.is_ascii_hexdigit()));
    }

    #[test]
    fn text_entries_omit_image_id_on_the_wire_and_parse_without_it() {
        let text_entry = wire("hello", 7);
        let json = serde_json::to_string(&text_entry).unwrap();

        assert!(!json.contains("image_id"));
        assert_eq!(
            serde_json::from_str::<WireEntry>(&json).unwrap(),
            text_entry
        );
    }

    #[test]
    fn wire_format_is_tagged_json() {
        assert_eq!(
            serde_json::to_string(&Request::List { limit: 5 }).unwrap(),
            r#"{"type":"list","limit":5}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::Copied).unwrap(),
            r#"{"type":"copied"}"#
        );
    }

    #[test]
    fn copy_request_carries_the_paste_flag_and_defaults_it_to_false() {
        let request = Request::Copy {
            id: "ab".into(),
            paste: true,
        };

        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"type":"copy","id":"ab","paste":true}"#
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"type":"copy","id":"ab"}"#).unwrap(),
            Request::Copy {
                id: "ab".into(),
                paste: false
            }
        );
    }

    #[test]
    fn oversized_message_is_rejected_without_reading_it_all() {
        // An endless stream with no newline: reading it fully would never finish.
        let endless = io::repeat(b'x');

        let message = read_message(BufReader::new(endless), MAX_REQUEST_BYTES).unwrap_err();

        assert!(message.contains("too large"), "got: {message}");
    }

    #[test]
    fn secret_entries_go_over_the_wire_masked_with_their_time_left() {
        let secret = "hunter2-correct-horse";
        let copied_at = std::time::UNIX_EPOCH + Duration::from_secs(100);
        let entry = ClipboardEntry {
            content: secret.into(),
            copied_at,
            expires_at: Some(copied_at + Duration::from_secs(30)),
            pinned: false,
        };

        let wired = wire_entry(&entry, copied_at + Duration::from_millis(12_500));

        assert_eq!(
            wired,
            WireEntry {
                id: entry_id(secret),
                preview: SECRET_MASK.into(),
                size_bytes: secret.len(),
                copied_at_ms: 100_000,
                kind: ContentKind::Secret,
                image_id: None,
                expires_in_ms: Some(17_500),
                pinned: false,
            }
        );
        assert!(!serde_json::to_string(&wired).unwrap().contains("hunter2"));
    }

    #[test]
    fn secret_past_its_expiry_reports_zero_time_left() {
        let entry = ClipboardEntry {
            content: "hunter2".into(),
            copied_at: std::time::UNIX_EPOCH,
            expires_at: Some(std::time::UNIX_EPOCH + Duration::from_secs(1)),
            pinned: false,
        };

        let wired = wire_entry(&entry, std::time::UNIX_EPOCH + Duration::from_secs(5));

        assert_eq!(wired.expires_in_ms, Some(0));
    }
}

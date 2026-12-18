//! Local transformations of a text entry, offered in the picker's actions menu.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};

use super::content_kind::ContentKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TextAction {
    CurlGet,
    CurlPost,
    JsonPretty,
    JsonMinify,
    Base64Encode,
    Base64Decode,
    Uppercase,
    Lowercase,
    Trim,
}

/// Offered for every text, after the actions specific to its kind.
const ANY_TEXT: [TextAction; 5] = [
    TextAction::Trim,
    TextAction::Uppercase,
    TextAction::Lowercase,
    TextAction::Base64Encode,
    TextAction::Base64Decode,
];

impl TextAction {
    /// The name shown in the menu.
    pub fn label(self) -> &'static str {
        match self {
            TextAction::CurlGet => "cURL GET",
            TextAction::CurlPost => "cURL POST (JSON body)",
            TextAction::JsonPretty => "format JSON",
            TextAction::JsonMinify => "minify JSON",
            TextAction::Base64Encode => "base64 encode",
            TextAction::Base64Decode => "base64 decode",
            TextAction::Uppercase => "UPPERCASE",
            TextAction::Lowercase => "lowercase",
            TextAction::Trim => "trim spaces",
        }
    }

    /// The actions that make sense for an entry of `kind`; none for images and secrets.
    pub fn offered_for(kind: ContentKind) -> Vec<TextAction> {
        let specific: &[TextAction] = match kind {
            ContentKind::Image | ContentKind::Secret => return Vec::new(),
            ContentKind::Url => &[TextAction::CurlGet, TextAction::CurlPost],
            ContentKind::Json => &[TextAction::JsonPretty, TextAction::JsonMinify],
            ContentKind::Text | ContentKind::Code | ContentKind::Path | ContentKind::Color => &[],
        };
        specific.iter().chain(ANY_TEXT.iter()).copied().collect()
    }

    /// The transformed text, or why `text` cannot be transformed this way.
    pub fn apply(self, text: &str) -> Result<String, String> {
        match self {
            TextAction::CurlGet => Ok(format!("curl {}", shell_quote(single_url(text)?))),
            TextAction::CurlPost => Ok(format!(
                "curl -X POST {} \\\n  -H 'Content-Type: application/json' \\\n  -d '{{}}'",
                shell_quote(single_url(text)?)
            )),
            TextAction::JsonPretty => reformat_json(text, true),
            TextAction::JsonMinify => reformat_json(text, false),
            TextAction::Base64Encode => Ok(BASE64.encode(text)),
            TextAction::Base64Decode => {
                let bytes = BASE64
                    .decode(text.trim())
                    .map_err(|_| "not valid base64".to_owned())?;
                String::from_utf8(bytes).map_err(|_| "the decoded bytes are not text".to_owned())
            }
            TextAction::Uppercase => Ok(text.to_uppercase()),
            TextAction::Lowercase => Ok(text.to_lowercase()),
            TextAction::Trim => Ok(text
                .lines()
                .map(str::trim_end)
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_owned()),
        }
    }
}

fn single_url(text: &str) -> Result<&str, String> {
    let url = text.trim();
    if url.is_empty() || url.chars().any(char::is_whitespace) {
        return Err("not a URL: it has spaces or several lines".into());
    }
    Ok(url)
}

/// Single quotes keep every character literal in a POSIX shell; a quote inside is
/// closed, escaped and reopened.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Re-indents (or minifies) valid JSON without parsing it into a map, so keys keep
/// their order and numbers their exact spelling.
fn reformat_json(text: &str, pretty: bool) -> Result<String, String> {
    serde_json::from_str::<serde::de::IgnoredAny>(text)
        .map_err(|json_error| format!("not valid JSON: {json_error}"))?;
    let characters: Vec<char> = text.trim().chars().collect();
    let mut output = String::with_capacity(text.len());
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let new_line = |output: &mut String, depth: usize| {
        if pretty {
            output.push('\n');
            output.push_str(&"  ".repeat(depth));
        }
    };
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        index += 1;
        if in_string {
            output.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        match character {
            '"' => {
                in_string = true;
                output.push(character);
            }
            '{' | '[' => {
                let closing = if character == '{' { '}' } else { ']' };
                let next = characters[index..]
                    .iter()
                    .position(|next| !next.is_whitespace())
                    .map(|offset| index + offset);
                output.push(character);
                // An empty object or array stays on one line: `{}`, `[]`.
                if let Some(next) = next.filter(|&next| characters[next] == closing) {
                    output.push(closing);
                    index = next + 1;
                } else {
                    depth += 1;
                    new_line(&mut output, depth);
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                new_line(&mut output, depth);
                output.push(character);
            }
            ',' => {
                output.push(',');
                new_line(&mut output, depth);
            }
            ':' => {
                output.push(':');
                if pretty {
                    output.push(' ');
                }
            }
            whitespace if whitespace.is_whitespace() => {}
            other => output.push(other),
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_offer_curl_first_then_the_text_actions() {
        let offered = TextAction::offered_for(ContentKind::Url);

        assert_eq!(&offered[..2], [TextAction::CurlGet, TextAction::CurlPost]);
        assert_eq!(&offered[2..], ANY_TEXT);
    }

    #[test]
    fn json_offers_pretty_and_minify_first() {
        let offered = TextAction::offered_for(ContentKind::Json);

        assert_eq!(
            &offered[..2],
            [TextAction::JsonPretty, TextAction::JsonMinify]
        );
        assert_eq!(&offered[2..], ANY_TEXT);
    }

    #[test]
    fn plain_kinds_offer_the_text_actions_and_images_or_secrets_nothing() {
        for kind in [
            ContentKind::Text,
            ContentKind::Code,
            ContentKind::Path,
            ContentKind::Color,
        ] {
            assert_eq!(TextAction::offered_for(kind), ANY_TEXT, "{kind:?}");
        }
        assert!(TextAction::offered_for(ContentKind::Image).is_empty());
        assert!(TextAction::offered_for(ContentKind::Secret).is_empty());
    }

    #[test]
    fn every_action_has_a_label() {
        assert_eq!(TextAction::CurlPost.label(), "cURL POST (JSON body)");
        assert_eq!(TextAction::Base64Decode.label(), "base64 decode");
        assert_eq!(TextAction::Trim.label(), "trim spaces");
    }

    #[test]
    fn curl_quotes_the_url_for_the_shell() {
        assert_eq!(
            TextAction::CurlGet.apply("  https://api.example.com/x?a=1&b=2\n"),
            Ok("curl 'https://api.example.com/x?a=1&b=2'".into())
        );
        assert_eq!(
            TextAction::CurlPost.apply("https://example.com/it's"),
            Ok("curl -X POST 'https://example.com/it'\\''s' \\\n  -H 'Content-Type: application/json' \\\n  -d '{}'".into())
        );
    }

    #[test]
    fn curl_refuses_text_that_is_not_a_single_url() {
        assert_eq!(
            TextAction::CurlGet.apply("two words"),
            Err("not a URL: it has spaces or several lines".into())
        );
    }

    #[test]
    fn json_is_pretty_printed_keeping_key_order_and_numbers() {
        let json = r#"{"z":1.50,"a":[true,null,{"k":"v, \"q\" {}"}],"e":{}}"#;

        assert_eq!(
            TextAction::JsonPretty.apply(json),
            Ok("{\n  \"z\": 1.50,\n  \"a\": [\n    true,\n    null,\n    {\n      \"k\": \"v, \\\"q\\\" {}\"\n    }\n  ],\n  \"e\": {}\n}".into())
        );
    }

    #[test]
    fn json_is_minified_keeping_spaces_inside_strings() {
        let json = "{\n  \"name\": \"a b\",\n  \"list\": [ 1, 2 ]\n}\n";

        assert_eq!(
            TextAction::JsonMinify.apply(json),
            Ok(r#"{"name":"a b","list":[1,2]}"#.into())
        );
    }

    #[test]
    fn invalid_json_is_reported() {
        let error = TextAction::JsonPretty.apply("{\"a\":").unwrap_err();

        assert!(error.starts_with("not valid JSON: "), "{error}");
    }

    #[test]
    fn base64_round_trips_text() {
        let encoded = TextAction::Base64Encode.apply("ñandú 🦤").unwrap();

        assert_eq!(encoded, "w7FhbmTDuiDwn6ak");
        assert_eq!(
            TextAction::Base64Decode.apply(&encoded),
            Ok("ñandú 🦤".into())
        );
        assert_eq!(
            TextAction::Base64Decode.apply("  w7FhbmTDuiDwn6ak\n"),
            Ok("ñandú 🦤".into())
        );
    }

    #[test]
    fn base64_decode_errors_are_explained() {
        assert_eq!(
            TextAction::Base64Decode.apply("not base64!"),
            Err("not valid base64".into())
        );
        assert_eq!(
            TextAction::Base64Decode.apply("/w=="),
            Err("the decoded bytes are not text".into())
        );
    }

    #[test]
    fn case_and_trim() {
        assert_eq!(TextAction::Uppercase.apply("ñandú"), Ok("ÑANDÚ".into()));
        assert_eq!(TextAction::Lowercase.apply("ÑANDÚ"), Ok("ñandú".into()));
        assert_eq!(
            TextAction::Trim.apply("  first  \n\tsecond\t\n\n"),
            Ok("first\n\tsecond".into())
        );
    }
}

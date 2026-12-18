//! Recognizes copied text that is almost certainly a credential.
//!
//! Only well-known token shapes are detected (cloud keys, private keys, JWTs, service
//! tokens): a false positive costs the user a history entry, so every rule demands a
//! distinctive prefix plus enough random-looking characters after it. Plain passwords
//! have no shape; they are caught through the password manager hint instead.

/// Text shown instead of a secret everywhere outside the daemon's memory.
pub(crate) const SECRET_MASK: &str = "•••••••• secret";

const GITHUB_PREFIXES: [&str; 5] = ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"];
const SLACK_PREFIXES: [&str; 5] = ["xoxa-", "xoxb-", "xoxp-", "xoxr-", "xoxs-"];
const AWS_KEY_ID_PREFIXES: [&str; 2] = ["AKIA", "ASIA"];

/// Real GitHub tokens carry 36 characters after the prefix; shorter runs are not tokens.
const MIN_GITHUB_TOKEN_CHARS: usize = 30;
const MIN_GITHUB_PAT_CHARS: usize = 22;
const MIN_SLACK_TOKEN_CHARS: usize = 10;
const MIN_SK_KEY_CHARS: usize = 20;
const AWS_KEY_ID_BODY_CHARS: usize = 16;
/// A JWT header alone (`{"alg":"HS256"}`) already encodes to more than this.
const MIN_JWT_SEGMENT_CHARS: usize = 10;

/// Whether `text` contains, anywhere, a token shaped like a known credential.
pub(crate) fn looks_like_secret(text: &str) -> bool {
    has_private_key(text)
        || has_aws_key_id(text)
        || has_github_token(text)
        || has_slack_token(text)
        || has_sk_api_key(text)
        || has_jwt(text)
}

/// Characters that continue a token; a prefix preceded by one of them is mid-word.
fn is_token_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_' || character == '-'
}

/// For every occurrence of `prefix` that starts a token, yields the text right after it.
fn token_bodies<'text>(text: &'text str, prefix: &'text str) -> impl Iterator<Item = &'text str> {
    text.match_indices(prefix).filter_map(move |(start, _)| {
        let starts_token = text[..start]
            .chars()
            .next_back()
            .is_none_or(|before| !is_token_char(before));
        starts_token.then(|| &text[start + prefix.len()..])
    })
}

/// Leading characters of `body` accepted by `allowed`.
fn leading_run(body: &str, allowed: impl Fn(char) -> bool) -> &str {
    let end = body
        .char_indices()
        .find(|&(_, character)| !allowed(character))
        .map_or(body.len(), |(index, _)| index);
    &body[..end]
}

fn has_private_key(text: &str) -> bool {
    text.match_indices("-----BEGIN ").any(|(start, _)| {
        let header = text[start..].lines().next().unwrap_or_default();
        header.contains("PRIVATE KEY-----")
    })
}

fn has_aws_key_id(text: &str) -> bool {
    AWS_KEY_ID_PREFIXES.iter().any(|prefix| {
        token_bodies(text, prefix).any(|body| {
            let run = leading_run(body, |character| character.is_ascii_alphanumeric());
            run.len() == AWS_KEY_ID_BODY_CHARS
                && run
                    .chars()
                    .all(|character| character.is_ascii_uppercase() || character.is_ascii_digit())
        })
    })
}

fn has_github_token(text: &str) -> bool {
    let classic = GITHUB_PREFIXES.iter().any(|prefix| {
        token_bodies(text, prefix).any(|body| {
            leading_run(body, |character| character.is_ascii_alphanumeric()).len()
                >= MIN_GITHUB_TOKEN_CHARS
        })
    });
    classic
        || token_bodies(text, "github_pat_").any(|body| {
            leading_run(body, |character| {
                character.is_ascii_alphanumeric() || character == '_'
            })
            .len()
                >= MIN_GITHUB_PAT_CHARS
        })
}

fn has_slack_token(text: &str) -> bool {
    SLACK_PREFIXES.iter().any(|prefix| {
        token_bodies(text, prefix).any(|body| {
            leading_run(body, |character| {
                character.is_ascii_alphanumeric() || character == '-'
            })
            .len()
                >= MIN_SLACK_TOKEN_CHARS
        })
    })
}

/// `sk-` keys (OpenAI, Anthropic, Stripe, ...). Requiring both letters and digits keeps
/// long kebab-case words such as `sk-this-is-a-feature-flag` from matching.
fn has_sk_api_key(text: &str) -> bool {
    token_bodies(text, "sk-").any(|body| {
        let run = leading_run(body, is_token_char);
        run.len() >= MIN_SK_KEY_CHARS
            && run.chars().any(|character| character.is_ascii_digit())
            && run.chars().any(|character| character.is_ascii_alphabetic())
    })
}

fn is_base64url_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_' || character == '-'
}

/// `header.payload.signature`, where header and payload are base64url JSON objects
/// (`{"` encodes to `eyJ`). The signature may be empty for unsigned tokens.
fn has_jwt(text: &str) -> bool {
    text.split(|character: char| !is_base64url_char(character) && character != '.')
        .any(is_jwt)
}

fn is_jwt(token: &str) -> bool {
    let segments: Vec<&str> = token.split('.').collect();
    // A fourth, empty segment is the full stop of a sentence ending with the token.
    let (header, payload) = match segments.as_slice() {
        [header, payload, _signature] | [header, payload, _signature, ""] => (header, payload),
        _ => return false,
    };
    [header, payload]
        .iter()
        .all(|segment| segment.starts_with("eyJ") && segment.len() >= MIN_JWT_SEGMENT_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every token below is a made-up dummy with the right shape, not a real credential.
    const AWS_KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
    const JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";

    #[test]
    fn aws_access_key_ids_are_secrets() {
        assert!(looks_like_secret(AWS_KEY_ID));
        assert!(looks_like_secret("ASIAY34FZKBOKMUTVV7A"));
        assert!(looks_like_secret(&format!(
            "aws_access_key_id = {AWS_KEY_ID}\n"
        )));
    }

    #[test]
    fn aws_lookalikes_are_not_secrets() {
        // Too short, lowercase, or glued to a longer word.
        assert!(!looks_like_secret("AKIA1234"));
        assert!(!looks_like_secret("AKIAiosfodnn7example"));
        assert!(!looks_like_secret("XAKIAIOSFODNN7EXAMPLE"));
        assert!(!looks_like_secret("AKIAIOSFODNN7EXAMPLEXYZ"));
    }

    #[test]
    fn pem_private_keys_are_secrets() {
        for header in [
            "-----BEGIN PRIVATE KEY-----",
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "-----BEGIN ENCRYPTED PRIVATE KEY-----",
        ] {
            let pem = format!("{header}\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END-----");
            assert!(looks_like_secret(&pem), "{header}");
        }
    }

    #[test]
    fn public_keys_and_certificates_are_not_secrets() {
        assert!(!looks_like_secret(
            "-----BEGIN PUBLIC KEY-----\nMIIBIjANBg\n-----END PUBLIC KEY-----"
        ));
        assert!(!looks_like_secret(
            "-----BEGIN CERTIFICATE-----\nMIIBIjANBg\n-----END CERTIFICATE-----"
        ));
    }

    #[test]
    fn jwts_are_secrets_even_inside_other_text() {
        assert!(looks_like_secret(JWT));
        assert!(looks_like_secret(&format!("Authorization: Bearer {JWT}")));
        assert!(looks_like_secret(&format!("{JWT}.")));
    }

    #[test]
    fn dotted_text_that_is_not_a_jwt_is_not_a_secret() {
        assert!(!looks_like_secret("eyJ.eyJ.x"));
        assert!(!looks_like_secret("www.example.com"));
        assert!(!looks_like_secret("version 1.2.3 released"));
    }

    #[test]
    fn github_tokens_are_secrets() {
        let body = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8";
        for prefix in GITHUB_PREFIXES {
            assert!(looks_like_secret(&format!("{prefix}{body}")), "{prefix}");
        }
        assert!(looks_like_secret(
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz0123456789"
        ));
    }

    #[test]
    fn short_github_like_words_are_not_secrets() {
        assert!(!looks_like_secret("ghp_short"));
        assert!(!looks_like_secret("github_pat_"));
    }

    #[test]
    fn slack_tokens_are_secrets() {
        for kind in ['a', 'b', 'p', 'r', 's'] {
            let token = format!("xox{kind}-1234567890-0987654321-AbCdEfGhIjKl");
            assert!(looks_like_secret(&token), "{token}");
        }
        assert!(!looks_like_secret("xoxz-1234567890-0987654321"));
        assert!(!looks_like_secret("xoxb-short"));
    }

    #[test]
    fn sk_api_keys_are_secrets() {
        assert!(looks_like_secret("sk-proj-Ab12Cd34Ef56Gh78Ij90Kl12"));
        assert!(looks_like_secret(
            "OPENAI_API_KEY=sk-1234567890abcdefghijKLMN"
        ));
    }

    #[test]
    fn sk_lookalikes_are_not_secrets() {
        assert!(!looks_like_secret("sk-learn"));
        assert!(!looks_like_secret("sk-this-is-a-long-feature-flag"));
        assert!(!looks_like_secret("task-1234567890abcdefghijklmn"));
        assert!(!looks_like_secret("risk-assessment-2024-quarterly-review"));
    }

    #[test]
    fn ordinary_text_urls_and_code_are_not_secrets() {
        for text in [
            "hello world",
            "Remember to buy milk.\nAnd call mom tomorrow.",
            "https://github.com/rust-lang/rust/pull/12345",
            "fn main() {\n    let token = std::env::var(\"TOKEN\")?;\n}",
            "#1e90ff",
            "/home/user/.ssh/id_ed25519",
            "SELECT id FROM users WHERE name = 'AKIA';",
        ] {
            assert!(!looks_like_secret(text), "{text}");
        }
    }
}

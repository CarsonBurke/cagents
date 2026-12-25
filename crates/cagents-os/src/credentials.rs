//! What a surface may show of what Git, `gh` or a provider printed: no
//! credential.

/// The fewest characters of a key or bearer token, so that `sk-learn` and
/// "Bearer authentication" stay readable.
const LEAST: usize = 16;
/// How far into one a digit is looked for, which words joined by hyphens
/// don't have.
const DIGIT_WITHIN: usize = 64;

/// `line` with each prefixed GitHub, GitLab or npm token, AWS access key,
/// provider key (`sk-…`), bearer token, `Authorization` value and address's
/// user information replaced by `[redacted]`.
pub fn without_credentials(line: &str) -> String {
    const TOKENS: [&str; 7] = [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
    ];
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    // Whatever an `Authorization` header says runs to the line's end.
    let header = rest.to_ascii_lowercase().find("authorization:");
    let hidden = header.map(|at| at + "authorization:".len());
    if let Some(end) = hidden {
        rest = &rest[..end];
    }
    while let Some(c) = rest.chars().next() {
        if let Some(address) = rest.strip_prefix("://") {
            out.push_str("://");
            rest = address;
            if let Some(hidden) = sign_in(address) {
                out.push_str("[redacted]");
                rest = &address[hidden..];
            }
        } else if !out.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && TOKENS.iter().any(|token| rest.starts_with(token))
        {
            out.push_str("[redacted]");
            rest =
                rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || "_-.".contains(c));
        } else if let Some((said, hidden)) = (!out.ends_with(|c: char| c.is_ascii_alphanumeric()))
            .then(|| unnamed_secret(rest))
            .flatten()
        {
            out.push_str(&rest[..said]);
            out.push_str("[redacted]");
            rest = &rest[said + hidden..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    if hidden.is_some() {
        out.push_str(" [redacted]");
    }
    out
}

/// `line` with each address's user information replaced by `[redacted]`, or
/// `None` when no address has any.
pub fn without_sign_ins(line: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = line;
    while let Some((before, address)) = rest.split_once("://") {
        out.push_str(before);
        out.push_str("://");
        rest = address;
        if let Some(hidden) = sign_in(address) {
            out.push_str("[redacted]");
            rest = &address[hidden..];
        }
    }
    out.push_str(rest);
    (out != line).then_some(out)
}

/// How many bytes of `address`, which follows a `://`, are user information.
fn sign_in(address: &str) -> Option<usize> {
    let authority = address
        .find(|c: char| c == '/' || c.is_whitespace() || c == '"')
        .map_or(address, |end| &address[..end]);
    authority.rfind('@').or_else(|| {
        // The bound may have cut this before its `@`.
        authority.strip_suffix('\u{2026}').map(str::len)
    })
}

/// `text` of any number of lines, each as [`without_credentials`] gives it.
pub fn lines_without_credentials(text: &str) -> String {
    let lines: Vec<_> = text.split('\n').map(without_credentials).collect();
    lines.join("\n")
}

/// Where `text` starts with a provider key, an npm token, an AWS access key
/// or a bearer token: how many bytes before the secret may be shown, and how
/// many the secret takes.
fn unnamed_secret(text: &str) -> Option<(usize, usize)> {
    const BEARER: &str = "bearer ";
    // Followed by one long word, unlike the variables npm sets, such as
    // `npm_config_registry`.
    const BEFORE_WORD: [&str; 2] = ["npm_", "AKIA"];
    if let Some(prefix) = BEFORE_WORD.iter().find(|prefix| text.starts_with(**prefix)) {
        let word = text[prefix.len()..].bytes();
        let length = word.take_while(u8::is_ascii_alphanumeric).count();
        return (length >= LEAST).then_some((0, prefix.len() + length));
    }
    // A key has no `/` or `.`, which the path `sk-SK/messages-v2.json` does.
    let (said, marks) = if text.starts_with("sk-") {
        (0, "_-")
    } else if text
        .get(..BEARER.len())
        .is_some_and(|word| word.eq_ignore_ascii_case(BEARER))
    {
        (BEARER.len(), "_-.~+/=")
    } else {
        return None;
    };
    let secret = &text[said..];
    let part = |byte: &u8| byte.is_ascii_alphanumeric() || marks.as_bytes().contains(byte);
    // Looked for first, so that a long run of `sk-` is read only once.
    let mut start = secret.bytes().take(DIGIT_WITHIN).take_while(part);
    if !start.any(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let length = secret.bytes().take_while(part).count();
    // The full stop of a sentence that ends in the token isn't part of it.
    let length = secret[..length].trim_end_matches('.').len();
    (length >= LEAST).then_some((said, length))
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn a_reported_reason_quotes_no_credential() {
        for (line, shown) in [
            ("gh: HTTP 502 (https://api.github.com/graphql)", None),
            ("owner@host: highs_and_lows café", None),
            (
                "fatal: https://user:secr\u{2026}",
                Some("fatal: https://[redacted]\u{2026}"),
            ),
            ("ghs_11.eyJ-x_y failed", Some("[redacted] failed")),
            (
                "bad token gho_abcDEF123, retry",
                Some("bad token [redacted], retry"),
            ),
            (
                "github_pat_11AB_cd is expired",
                Some("[redacted] is expired"),
            ),
            (
                "fatal: https://user:secret@github.com/a/b.git refused",
                Some("fatal: https://[redacted]@github.com/a/b.git refused"),
            ),
            (
                "> Authorization: Bearer opaque",
                Some("> Authorization: [redacted]"),
            ),
            (
                "invalid key sk-proj-a1B2c3D4_e5F6g7H8, check it",
                Some("invalid key [redacted], check it"),
            ),
            (
                "sent \"bearer eyJhbGciOi.J9abc-d_e=\" to the server",
                Some("sent \"bearer [redacted]\" to the server"),
            ),
            (
                "refused Bearer abcdef0123456789.",
                Some("refused Bearer [redacted]."),
            ),
            ("locales/sk-SK/messages-v2.json is missing", None),
            ("pip install sk-learn; use Bearer authentication", None),
            ("task-1234567890abcdef1234 failed", None),
            (
                "remote: glpat-aBcD_efGh-1234 expired",
                Some("remote: [redacted] expired"),
            ),
            (
                "+ export AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE",
                Some("+ export AWS_ACCESS_KEY_ID=[redacted]"),
            ),
            (
                "npm_abcdefghijklmnopqrstuvwxyz0123456789, refused",
                Some("[redacted], refused"),
            ),
            ("npm_config_registry is set; an AKIA key is needed", None),
        ] {
            assert_eq!(without_credentials(line), shown.unwrap_or(line));
        }
    }

    #[test]
    fn every_line_of_a_text_is_kept() {
        assert_eq!(
            lines_without_credentials(
                "> Authorization: Bearer opaque\r\n\n  fatal: https://user:secret@a.invalid/b\n"
            ),
            "> Authorization: [redacted]\n\n  fatal: https://[redacted]@a.invalid/b\n"
        );
        assert_eq!(lines_without_credentials(""), "");
    }
}

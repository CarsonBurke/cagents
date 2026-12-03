//! What a surface may show of a failed GitHub read: no credential `gh` quoted.

/// `line` with each prefixed GitHub token, `Authorization` value and address's
/// user information replaced by `[redacted]`.
pub(crate) fn without_credentials(line: &str) -> String {
    const TOKENS: [&str; 6] = ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"];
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
            let authority = address
                .find(|c: char| c == '/' || c.is_whitespace() || c == '"')
                .map_or(address, |end| &address[..end]);
            if let Some(at) = authority.rfind('@') {
                out.push_str("[redacted]");
                rest = &address[at..];
            } else if authority.ends_with('\u{2026}') {
                // The bound may have cut this before its `@`.
                out.push_str("[redacted]\u{2026}");
                rest = &address[authority.len()..];
            }
        } else if !out.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && TOKENS.iter().any(|token| rest.starts_with(token))
        {
            out.push_str("[redacted]");
            rest =
                rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || "_-.".contains(c));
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
        ] {
            assert_eq!(without_credentials(line), shown.unwrap_or(line));
        }
    }
}

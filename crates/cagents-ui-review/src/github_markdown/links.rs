//! What GitHub links without being asked, and how it shortens its own links.

use crate::github::GitHubRepoKey;
use regex::Regex;
use std::{ops::Range, sync::LazyLock};

static LINKS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)
          (?P<address> https?://[^\s<>]+ )
        | (?P<repository> [A-Za-z0-9][A-Za-z0-9-]*/[A-Za-z0-9_.-]+ )?
          \# (?P<number> [1-9][0-9]{0,9} ) \b
        ",
    )
    .expect("a valid pattern")
});

/// A stretch of plain text GitHub makes a link of.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Found {
    pub range: Range<usize>,
    pub url: String,
}

/// The addresses and the `#12` and `octo-org/app#12` references in `text`,
/// which was written about `repository`.
pub(super) fn find(text: &str, repository: Option<&GitHubRepoKey>) -> Vec<Found> {
    LINKS
        .captures_iter(text)
        .filter_map(|captures| {
            let whole = captures.get(0)?;
            // One inside a word, such as an anchor or a color, is not one.
            let before = text[..whole.start()].chars().next_back();
            if before.is_some_and(|character| {
                character.is_alphanumeric() || matches!(character, '_' | '/' | '&' | '#' | '-')
            }) {
                return None;
            }
            if let Some(address) = captures.name("address") {
                let address = without_punctuation(address.as_str());
                return url::Url::parse(address).ok().map(|_| Found {
                    range: whole.start()..whole.start() + address.len(),
                    url: address.to_owned(),
                });
            }
            let about = repository?;
            let name = captures.name("repository").map_or_else(
                || format!("{}/{}", about.owner, about.name),
                |name| name.as_str().to_owned(),
            );
            Some(Found {
                range: whole.range(),
                url: format!(
                    "https://{}/{name}/issues/{}",
                    about.authority(),
                    &captures["number"]
                ),
            })
        })
        .collect()
}

/// Whether a browser can follow `url` from here. One relative to the page it
/// was written for can't be.
pub(super) fn is_followed(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https" | "mailto"))
}

/// `address` without what ends the sentence around it.
fn without_punctuation(mut address: &str) -> &str {
    loop {
        let shorter = address.trim_end_matches(['.', ',', ':', ';', '!', '?', '\'', '"', '*', '_']);
        let unopened = |open: char, close: char| {
            shorter.ends_with(close)
                && shorter.matches(close).count() > shorter.matches(open).count()
        };
        let shorter = if unopened('(', ')') || unopened('[', ']') {
            &shorter[..shorter.len() - 1]
        } else {
            shorter
        };
        if shorter.len() == address.len() {
            return address;
        }
        address = shorter;
    }
}

/// The short form GitHub shows a bare link to `url` in, such as `#12`, when
/// it is to an issue, a pull request or a commit.
pub(super) fn label(url: &str, repository: Option<&GitHubRepoKey>) -> Option<String> {
    let repository = repository?;
    let path = url
        .strip_prefix("https://")?
        .strip_prefix(repository.authority().as_str())?
        .strip_prefix('/')?;
    let (path, fragment) = path.split_once('#').unwrap_or((path, ""));
    let [owner, name, kind, id] = path.split('/').collect::<Vec<_>>()[..] else {
        return None;
    };
    let here = owner.eq_ignore_ascii_case(&repository.owner)
        && name.eq_ignore_ascii_case(&repository.name);
    let place = if here {
        String::new()
    } else {
        format!("{owner}/{name}")
    };
    match kind {
        "issues" | "pull" | "discussions"
            if !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            let part = match fragment {
                "" => "",
                fragment if fragment.starts_with("pullrequestreview-") => " (review)",
                _ => " (comment)",
            };
            Some(format!("{place}#{id}{part}"))
        }
        "commit"
            if fragment.is_empty()
                && id.len() == 40
                && id.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            let at = if here { "" } else { "@" };
            Some(format!("{place}{at}{}", &id[..7]))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository() -> GitHubRepoKey {
        GitHubRepoKey::new("github.com", None, "octo-org", "app").unwrap()
    }

    fn found(text: &str) -> Vec<(&str, String)> {
        find(text, Some(&repository()))
            .into_iter()
            .map(|found| (&text[found.range], found.url))
            .collect()
    }

    #[test]
    fn references_and_addresses_become_links() {
        assert_eq!(
            found("Fixes #12, unlike octo-cat/other.rs#7 (see https://example.com/a_(b)?c=1)."),
            [
                ("#12", "https://github.com/octo-org/app/issues/12"),
                (
                    "octo-cat/other.rs#7",
                    "https://github.com/octo-cat/other.rs/issues/7"
                ),
                (
                    "https://example.com/a_(b)?c=1",
                    "https://example.com/a_(b)?c=1"
                ),
            ]
            .map(|(text, url)| (text, url.to_owned()))
        );
    }

    #[test]
    fn what_only_looks_like_a_reference_stays_text() {
        for text in [
            "color #0 and #12ab34",
            "issue#12",
            "a/b/c#12x",
            "&#39;",
            "##12",
            "#",
            "#99999999999",
        ] {
            assert!(found(text).is_empty(), "{text}");
        }
        assert!(find("#12", None).is_empty(), "whose #12 is not known");
    }

    #[test]
    fn a_bare_link_to_github_is_shown_as_what_it_links_to() {
        let commit = "commit/0123456789abcdef0123456789abcdef01234567";
        let here = format!("https://github.com/octo-org/app/{commit}");
        let there = format!("https://github.com/octo-cat/other/{commit}");
        for (url, shown) in [
            ("https://github.com/octo-org/app/pull/12", Some("#12")),
            ("https://github.com/Octo-Org/App/issues/12", Some("#12")),
            (
                "https://github.com/octo-org/app/pull/12#issuecomment-1",
                Some("#12 (comment)"),
            ),
            (
                "https://github.com/octo-org/app/pull/12#pullrequestreview-1",
                Some("#12 (review)"),
            ),
            (
                "https://github.com/octo-cat/other/issues/3",
                Some("octo-cat/other#3"),
            ),
            (here.as_str(), Some("0123456")),
            (there.as_str(), Some("octo-cat/other@0123456")),
            ("https://github.com/octo-org/app/pull/12/files", None),
            ("https://github.com/octo-org/app/pull/new", None),
            ("https://github.com/octo-org/app", None),
            ("https://github.com.example/octo-org/app/pull/12", None),
            ("https://example.com/octo-org/app/pull/12", None),
        ] {
            assert_eq!(label(url, Some(&repository())).as_deref(), shown, "{url}");
        }
    }
}

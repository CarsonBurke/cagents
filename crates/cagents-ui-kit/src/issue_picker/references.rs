//! Reads the issues out of a list somebody copied: numbers, `#812`,
//! `owner/name#812` and addresses, however they were set out.

/// The most issues read from one paste.
const LIMIT: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Reference {
    pub(super) number: u64,
    /// `owner/name`, when it says.
    pub(super) repository: Option<String>,
}

/// Whether `text` lists issues, rather than being words to search for: two of
/// them at least, or one that says which repository's it is.
pub(super) fn lists_issues(text: &str) -> bool {
    let found = references(text);
    found.len() > 1 || found.iter().any(|found| found.repository.is_some())
}

/// The issues `text` names, each once and in its order.
///
/// A number alone is one only where nothing but issues is listed, or at the
/// head of every line, as `gh issue list` prints them. Among other words, an
/// issue is what is written as one.
pub(super) fn references(text: &str) -> Vec<Reference> {
    let lines: Vec<Vec<&str>> = text
        .lines()
        .map(|line| tokens(unmarked(line)).collect())
        .filter(|line: &Vec<_>| !line.is_empty())
        .collect();
    let every: Option<Vec<_>> = lines.iter().flatten().map(|token| bare(token)).collect();
    let found = every
        .or_else(|| {
            (lines.len() > 1)
                .then(|| lines.iter().map(|line| bare(line[0])).collect())
                .flatten()
        })
        .unwrap_or_else(|| {
            lines
                .iter()
                .flatten()
                .filter_map(|token| written(token))
                .collect()
        });
    let mut once: Vec<Reference> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for reference in found {
        let repository = reference.repository.as_deref().map(str::to_ascii_lowercase);
        if once.len() < LIMIT && seen.insert((reference.number, repository)) {
            once.push(reference);
        }
    }
    once
}

/// `line` without what makes it an entry of a list: `-`, `3.` or `[x]`.
fn unmarked(line: &str) -> &str {
    let mut line = line.trim();
    for bullet in ["- ", "* ", "+ ", "• "] {
        if let Some(rest) = line.strip_prefix(bullet) {
            line = rest.trim_start();
            break;
        }
    }
    let counted = line.trim_start_matches(|c: char| c.is_ascii_digit());
    if counted.len() < line.len()
        && let Some(rest) = counted
            .strip_prefix(". ")
            .or_else(|| counted.strip_prefix(") "))
    {
        line = rest.trim_start();
    }
    for tick in ["[ ] ", "[x] ", "[X] "] {
        if let Some(rest) = line.strip_prefix(tick) {
            line = rest.trim_start();
            break;
        }
    }
    line
}

fn tokens(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';'))
        .map(|token| {
            token.trim_matches(|c: char| {
                matches!(
                    c,
                    '(' | ')' | '[' | ']' | '<' | '>' | '.' | ':' | '"' | '\'' | '`'
                )
            })
        })
        .filter(|token| !token.is_empty())
}

fn number(digits: &str) -> Option<u64> {
    digits
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| digits.parse().ok())
        .flatten()
        .filter(|number| *number > 0)
}

fn bare(token: &str) -> Option<Reference> {
    number(token)
        .map(|number| Reference {
            number,
            repository: None,
        })
        .or_else(|| written(token))
}

/// An issue as people write one: `#812`, `owner/name#812` or its address.
fn written(token: &str) -> Option<Reference> {
    if let Some((before, after)) = token.split_once("/issues/") {
        let digits = after
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or_default();
        let mut path = before.rsplit('/');
        let (name, owner) = (path.next()?, path.next()?);
        return Some(Reference {
            number: number(digits)?,
            repository: Some(repository(owner, name)?),
        });
    }
    let (place, digits) = token.split_once('#')?;
    let repository = match place.split_once('/') {
        Some((owner, name)) => Some(repository(owner, name)?),
        None if place.is_empty() => None,
        None => return None,
    };
    Some(Reference {
        number: number(digits)?,
        repository,
    })
}

fn repository(owner: &str, name: &str) -> Option<String> {
    let part = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    (part(owner) && part(name)).then(|| format!("{owner}/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(text: &str) -> Vec<u64> {
        references(text).iter().map(|found| found.number).collect()
    }

    #[test]
    fn issues_are_read_however_they_were_listed() {
        for list in [
            "812\n840\n7",
            "812, 840, 7",
            "#812 #840 #7",
            "- #812\n- #840\n* 7",
            "1. #812\n2. #840\n3. #7",
            "1) 812\n2) 840\n3) 7",
            "- [ ] #812\n- [x] #840\n- [ ] #7\n",
            "812\tOPEN\tSearch is slow\tbug\n840\tOPEN\tFix #812 too\t\n7\tOPEN\t9 lives\t",
            "#812 Search is slow\r\n#840 Rows\r\n#7 Old",
            "Please fix #812, #840 and (#7).",
            "https://github.com/octo-org/atlas/issues/812\nocto-org/atlas#840 #7",
            "See 3 of them: https://github.com/octo-org/atlas/issues/812#issuecomment-5, #840; #7",
        ] {
            assert_eq!(numbers(list), [812, 840, 7], "{list}");
            assert!(lists_issues(list), "{list}");
        }
    }

    #[test]
    fn an_issue_says_whose_it_is() {
        for text in [
            "octo-org/atlas#812",
            "<https://github.com/octo-org/atlas/issues/812>",
        ] {
            let found = references(text);
            assert_eq!(found[0].repository.as_deref(), Some("octo-org/atlas"));
            assert!(lists_issues(text), "{text}");
        }
    }

    #[test]
    fn words_to_search_for_are_not_a_list() {
        for text in [
            "",
            "812",
            "#812",
            "search is slow",
            "error 404",
            "Fix #812",
            "a/b/c#d",
            "#0 #00",
            "and/or",
            "99999999999999999999999 #812",
        ] {
            assert!(!lists_issues(text), "{text}");
        }
    }

    #[test]
    fn a_paste_is_read_only_so_far() {
        let many: String = (1..5000).map(|number| format!("{number}\n")).collect();
        assert_eq!(references(&many).len(), LIMIT);
    }
}

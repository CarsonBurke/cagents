//! Copying the pull requests a conversation worked on, to report or hand
//! off the work: one row's, the folded merged ones', or the whole Work
//! list's, as numbers, links, Markdown links, titles with links or branch
//! names.

use crate::{github::PullRequestKey, settings::PullRequestCopyFormat};

/// How a copy writes each pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyAs {
    /// `#41`, or `owner/name#41` when the copy spans repositories.
    Number,
    /// Its address on the forge.
    Link,
    /// `[#41](address)`.
    Markdown,
    /// `Title (#41): address`.
    TitleAndLink,
    /// Its head branch.
    Branch,
}

impl CopyAs {
    /// Every way, in the order the menus offer them.
    pub const ALL: [Self; 5] = [
        Self::Number,
        Self::Link,
        Self::Markdown,
        Self::TitleAndLink,
        Self::Branch,
    ];

    /// A menu entry copying one pull request this way.
    pub const fn one(self) -> &'static str {
        match self {
            Self::Number => "Number",
            Self::Link => "Link",
            Self::Markdown => "Markdown link",
            Self::TitleAndLink => "Title and link",
            Self::Branch => "Branch name",
        }
    }

    /// A menu entry copying several pull requests this way.
    pub const fn many(self) -> &'static str {
        match self {
            Self::Number => "Copy numbers",
            Self::Link => "Copy links",
            Self::Markdown => "Copy Markdown links",
            Self::TitleAndLink => "Copy titles and links",
            Self::Branch => "Copy branch names",
        }
    }

    /// What a copy of several says it copied them as.
    const fn plural(self) -> &'static str {
        match self {
            Self::Number => "numbers",
            Self::Link => "links",
            Self::Markdown => "Markdown links",
            Self::TitleAndLink => "titles and links",
            Self::Branch => "branch names",
        }
    }
}

impl From<PullRequestCopyFormat> for CopyAs {
    fn from(format: PullRequestCopyFormat) -> Self {
        match format {
            PullRequestCopyFormat::Number => Self::Number,
            PullRequestCopyFormat::Link => Self::Link,
            PullRequestCopyFormat::Markdown => Self::Markdown,
        }
    }
}

/// Which of a pane's pull requests a copy takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Copying {
    /// Every pull request the Work list holds, folded or not, or those its
    /// search finds while it has one.
    Work,
    /// The merged pull requests the Work list folds into one row.
    Merged,
    /// One row's.
    One(PullRequestKey),
}

/// One pull request as a copy writes it.
#[derive(Debug, Clone)]
pub struct Copied<'a> {
    pub repository: &'a crate::github::GitHubRepoKey,
    pub number: u64,
    pub url: String,
    pub title: Option<&'a str>,
    pub branch: Option<&'a str>,
}

/// What copying `rows` `as_` puts on the clipboard, and the notice saying
/// so; `None` when none of them has what it asks for, as a branch GitHub
/// has not named. Numbers go on one line, the rest one per line.
pub fn clip(rows: &[Copied<'_>], as_: CopyAs) -> Option<(String, String)> {
    let spans_repositories = rows.split_first().is_some_and(|(first, rest)| {
        rest.iter()
            .any(|row| !row.repository.same_repository(first.repository))
    });
    let number = |row: &Copied<'_>| {
        if spans_repositories {
            format!(
                "{}/{}#{}",
                row.repository.owner, row.repository.name, row.number
            )
        } else {
            format!("#{}", row.number)
        }
    };
    let written: Vec<String> = rows
        .iter()
        .filter_map(|row| match as_ {
            CopyAs::Number => Some(number(row)),
            CopyAs::Link => Some(row.url.clone()),
            CopyAs::Markdown => Some(format!("[{}]({})", number(row), row.url)),
            CopyAs::TitleAndLink => Some(match row.title {
                Some(title) => format!("{title} ({}): {}", number(row), row.url),
                None => format!("{}: {}", number(row), row.url),
            }),
            CopyAs::Branch => row.branch.map(str::to_owned),
        })
        .collect();
    let text = match as_ {
        CopyAs::Number => written.join(" "),
        _ => written.join("\n"),
    };
    let notice = match (written.len(), rows) {
        (0, _) => return None,
        (1, [row]) => match as_ {
            CopyAs::Number => format!("Copied {text}"),
            CopyAs::Link => format!("Copied the link to {}", number(row)),
            CopyAs::Markdown => format!("Copied a Markdown link to {}", number(row)),
            CopyAs::TitleAndLink => format!("Copied the title and link of {}", number(row)),
            CopyAs::Branch => format!("Copied branch {text}"),
        },
        (count, _) if count == rows.len() => {
            format!("Copied {count} pull requests as {}", as_.plural())
        }
        // Some had no branch to copy.
        (count, _) => format!("Copied {count} of {} {}", rows.len(), as_.plural()),
    };
    Some((text, notice))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::GitHubRepoKey;

    fn repository(name: &str) -> GitHubRepoKey {
        GitHubRepoKey::new("github.com", None, "me", name).unwrap()
    }

    fn copied<'a>(
        repository: &'a GitHubRepoKey,
        number: u64,
        url: &str,
        branch: Option<&'a str>,
    ) -> Copied<'a> {
        Copied {
            repository,
            number,
            url: url.to_owned(),
            title: Some("Key the cache by locale"),
            branch,
        }
    }

    /// Each way writes every pull request, numbers on one line and the rest
    /// one per line, and says what it copied.
    #[test]
    fn a_copy_writes_each_pull_request_as_asked() {
        let repo = repository("repo");
        let rows = [
            copied(
                &repo,
                41,
                "https://github.com/me/repo/pull/41",
                Some("fix/cache"),
            ),
            copied(&repo, 38, "https://github.com/me/repo/pull/38", None),
        ];
        let clip = |as_| clip(&rows, as_).unwrap();
        assert_eq!(
            clip(CopyAs::Number),
            ("#41 #38".into(), "Copied 2 pull requests as numbers".into())
        );
        assert_eq!(
            clip(CopyAs::Link).0,
            "https://github.com/me/repo/pull/41\nhttps://github.com/me/repo/pull/38"
        );
        assert_eq!(
            clip(CopyAs::Markdown).0,
            "[#41](https://github.com/me/repo/pull/41)\n[#38](https://github.com/me/repo/pull/38)"
        );
        assert_eq!(
            clip(CopyAs::TitleAndLink).0.lines().next(),
            Some("Key the cache by locale (#41): https://github.com/me/repo/pull/41")
        );
        // Only one has a branch GitHub named.
        assert_eq!(
            clip(CopyAs::Branch),
            ("fix/cache".into(), "Copied 1 of 2 branch names".into())
        );
    }

    /// One pull request's notice names it.
    #[test]
    fn copying_one_names_it() {
        let repo = repository("repo");
        let one = [copied(
            &repo,
            41,
            "https://github.com/me/repo/pull/41",
            None,
        )];
        let notice = |as_| clip(&one, as_).map(|(_, notice)| notice);
        assert_eq!(notice(CopyAs::Number).as_deref(), Some("Copied #41"));
        assert_eq!(
            notice(CopyAs::Link).as_deref(),
            Some("Copied the link to #41")
        );
        assert_eq!(notice(CopyAs::Branch), None, "no branch, nothing copied");
    }

    /// Numbers from more than one repository say which.
    #[test]
    fn numbers_across_repositories_name_their_repository() {
        let (repo, other) = (repository("repo"), repository("site"));
        let rows = [
            copied(&repo, 41, "https://github.com/me/repo/pull/41", None),
            copied(&other, 7, "https://github.com/me/site/pull/7", None),
        ];
        assert_eq!(
            clip(&rows, CopyAs::Number).unwrap().0,
            "me/repo#41 me/site#7"
        );
    }

    #[test]
    fn the_setting_chooses_a_way() {
        assert_eq!(
            CopyAs::from(PullRequestCopyFormat::default()),
            CopyAs::Number
        );
        for format in PullRequestCopyFormat::ALL {
            assert_eq!(PullRequestCopyFormat::from_key(format.key()), Some(format));
        }
    }
}

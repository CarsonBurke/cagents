use crate::github_identity::{PullRequestKey, issue_urls, pull_request_urls};

/// An issue or pull request as a person or another command gives it: by its
/// number, or by its link, which names its repository too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Numbered {
    Number(u64),
    Link(PullRequestKey),
}

impl std::str::FromStr for Numbered {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        if value.contains("://") {
            return pull_request_urls(value)
                .into_iter()
                .chain(issue_urls(value))
                .next()
                .map(Self::Link)
                .ok_or_else(|| {
                    "use a link such as https://github.com/OWNER/REPOSITORY/pull/NUMBER".into()
                });
        }
        value
            .strip_prefix('#')
            .unwrap_or(value)
            .parse::<i32>()
            .ok()
            .and_then(|number| u64::try_from(number).ok())
            .filter(|number| *number > 0)
            .map(Self::Number)
            .ok_or_else(|| "use a number or a link".into())
    }
}

#[derive(Debug, clap::Subcommand)]
#[command(defer = true)]
pub enum GhCommand {
    /// Read a pull request's status through the shared cache.
    #[command(after_help = "Makes at most one network read per PR every two minutes.")]
    PrStatus {
        /// The pull request's number or link.
        #[arg(value_name = "NUMBER|URL")]
        number: Numbered,
        /// Repository owner/name. Required with a number, so a cached read needs no discovery request.
        #[arg(short = 'R', long = "repo")]
        repository: Option<String>,
        /// GitHub host of -R; a link names its own. Enterprise hosts are supported.
        #[arg(long, default_value = "github.com")]
        hostname: String,
    },
    /// Read whether issues are finished, and by what, through the shared cache.
    #[command(
        after_help = "Finished means closed by a merged pull request or by a commit on the default branch; \
        a pull request is finished once merged, into whatever branch. For any other closed issue, GitHub \
        names no merged change, though the work may have landed. Asks GitHub about each number at most once every two \
        minutes, 50 to a request.\n\n\
        Exits 0 when GitHub answered for every number, finished or not, and 4 when any is unknown."
    )]
    IssueStatus {
        /// Issue or pull request numbers, or links, all of one repository.
        #[arg(required = true, value_name = "NUMBER|URL")]
        numbers: Vec<Numbered>,
        /// Repository owner/name. Required unless a link names it.
        #[arg(short = 'R', long = "repo")]
        repository: Option<String>,
        /// GitHub host of -R; a link names its own. Enterprise hosts are supported.
        #[arg(long, default_value = "github.com")]
        hostname: String,
    },
}

#[derive(Debug, clap::Subcommand)]
#[command(defer = true)]
pub enum GhCommand {
    /// Read a pull request's status through the shared cache.
    #[command(after_help = "Makes at most one network read per PR every two minutes.")]
    PrStatus {
        /// Positive pull request number.
        #[arg(value_parser = clap::value_parser!(u64).range(1..=i32::MAX as u64))]
        number: u64,
        /// Repository owner/name. Required so a cached read needs no discovery request.
        #[arg(short = 'R', long = "repo")]
        repository: String,
        /// GitHub host (defaults to github.com); enterprise hosts are supported.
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
        /// Issue or pull request numbers.
        #[arg(required = true, value_name = "NUMBER",
            value_parser = clap::value_parser!(u64).range(1..=i32::MAX as u64))]
        numbers: Vec<u64>,
        /// Repository owner/name.
        #[arg(short = 'R', long = "repo")]
        repository: String,
        /// GitHub host (defaults to github.com); enterprise hosts are supported.
        #[arg(long, default_value = "github.com")]
        hostname: String,
    },
}

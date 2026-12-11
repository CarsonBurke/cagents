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
}

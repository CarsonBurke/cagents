#[derive(Debug, clap::Args)]
pub struct CompactArgs {
    /// Open agents' names, or session, lineage or agent IDs, or at least four
    /// characters of each.
    #[arg(required = true, value_name = "SESSION")]
    pub sessions: Vec<String>,
    /// Wait for each provider to confirm its compaction.
    #[arg(long)]
    pub wait: bool,
    /// Seconds to wait for all queued and submitted requests.
    #[arg(long, requires = "wait", value_parser = clap::value_parser!(u64).range(1..=300))]
    pub timeout: Option<u64>,
}

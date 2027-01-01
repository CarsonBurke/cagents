#[derive(Debug, clap::Subcommand)]
#[command(defer = true)]
pub enum ImageAssetCommand {
    /// List private image receipts and the space they use.
    #[command(
        alias = "ls",
        after_help = "Never prints image bytes or source paths. Lists the newest first."
    )]
    List {
        #[arg(long, value_name = "N", help = crate::control::grammar::LIMIT_HELP)]
        limit: Option<usize>,
    },
    /// Remove one exact image receipt.
    #[command(
        alias = "rm",
        after_help = "Drafts and saved history may lose that image."
    )]
    Remove {
        /// Exact image receipt UUID from image-assets list.
        id: uuid::Uuid,
        /// Exact lowercase SHA-256 from image-assets list; refuses a stale or mismatched receipt.
        #[arg(long)]
        sha256: String,
        /// Explicitly acknowledge that drafts and saved history may lose this image.
        #[arg(long)]
        acknowledge_history_loss: bool,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum ImageAssetCommand {
    /// List private image receipts and quota usage.
    #[command(after_help = "Never prints image bytes or source paths.")]
    List,
    /// Remove one exact image receipt.
    #[command(after_help = "Drafts and saved history may lose that image.")]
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

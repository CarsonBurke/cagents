use super::TerminalId;
mod image_assets;
pub use image_assets::ImageAssetCommand;

#[derive(Debug, clap::Subcommand)]
#[command(defer = true)]
pub enum ChatCommand {
    /// Inspect or explicitly remove images stored on this physical device.
    #[command(after_help = "Needs no background service.")]
    ImageAssets {
        #[command(subcommand)]
        command: ImageAssetCommand,
    },
    /// Show resident and spawning counts, or persist a new admission limit.
    Capacity {
        #[command(subcommand)]
        command: Option<CapacityCommand>,
    },
    /// Inspect or release one eligible resident.
    #[command(after_help = "Being idle or finished alone does not make a resident eligible.")]
    Release {
        /// Full resident native chat ID, as shown by chat capacity.
        id: TerminalId,
        /// Inspect current eligibility without releasing anything.
        #[arg(long, conflicts_with = "yes", required_unless_present = "yes")]
        dry_run: bool,
        /// Explicitly authorize releasing this inspected handle.
        #[arg(long, conflicts_with = "dry_run")]
        yes: bool,
    },
}

#[derive(Debug, clap::Subcommand)]
#[command(defer = true)]
pub enum CapacityCommand {
    /// Persist a limit from 1 to 4096; existing residents are never evicted.
    Set {
        /// Maximum distinct native resident and spawning slots (1..=4096).
        limit: u32,
    },
}

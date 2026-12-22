#[derive(Debug, clap::Subcommand)]
#[command(defer = true)]
pub enum DeviceCommand {
    /// List saved devices, which are linked, and what agents and automations here may do there.
    List,
    /// Link a saved device to this computer.
    #[command(
        after_help = "Run it in a system terminal outside cagents. Linking alone lets no agent use the device; add --allow-agents, or run `cagents device allow-agents NAME` later."
    )]
    Link {
        /// A device name from devices.json.
        name: String,
        /// Also let sessions on this computer start and drive agents there.
        #[arg(long)]
        allow_agents: bool,
    },
    /// Let sessions on this computer start and drive agents on a linked device.
    #[command(after_help = "Run it in a system terminal outside cagents.")]
    AllowAgents {
        /// A linked device's name.
        name: String,
    },
    /// Stop sessions on this computer from using a device.
    #[command(
        after_help = "Their agents there keep running; a person on that device can still reach them."
    )]
    DenyAgents {
        /// A linked device's name.
        name: String,
    },
    /// Let automations on this computer answer the permission prompts waiting on a linked device.
    #[command(
        after_help = "Run it in a system terminal outside cagents. It covers what an automation that answers prompts in every project would answer here, once no automation on the device does."
    )]
    AllowPrompts {
        /// A linked device's name.
        name: String,
    },
    /// Stop automations on this computer from answering a device's prompts.
    #[command(after_help = "Run it in a system terminal outside cagents.")]
    DenyPrompts {
        /// A linked device's name.
        name: String,
    },
    /// Forget a device's link on this computer and on the device.
    Unlink {
        /// A linked device's name.
        name: String,
    },
    /// Archive one retired device-window layout and its claim on detached offline storage.
    #[command(
        after_help = "See the offline device-window retirement procedure in docs/persistence.md before applying."
    )]
    RetireWindow {
        /// Exact, already-scoped slot.
        slot: String,
        /// The original data directory at its isolated maintenance path.
        #[arg(long, value_name = "DIRECTORY")]
        offline_data_dir: std::path::PathBuf,
        /// Apply after all clients have stopped and lost access to the data.
        #[arg(long)]
        apply_offline: bool,
        /// Confirm a legacy hashed slot is known to have been created as a fresh window.
        #[arg(long)]
        legacy_fresh: bool,
    },
    /// Bring a device to this computer's cagents build so it can connect.
    #[command(
        after_help = "Stages this computer's build on Linux or uses the matching signed release on Apple Silicon. The device reviews the handover so work can continue. Use --check to see whether the Mac needs the installer first."
    )]
    Update {
        /// A device name from devices.json.
        name: String,
        /// Accept the device's update review without a prompt: terminals
        /// continue, active turns are interrupted and resume after the
        /// update, and anything else that would stop blocks the update.
        #[arg(long)]
        yes: bool,
        /// Wait for active native turns on the device to finish instead of
        /// interrupting them.
        #[arg(long)]
        wait_for_idle: bool,
        /// Interrupt active native turns on the device; the turns resume
        /// after the update. This is the default.
        #[arg(long, hide = true, conflicts_with = "wait_for_idle")]
        interrupt: bool,
        /// Only report what an update would do, changing nothing.
        #[arg(long, conflicts_with_all = ["yes", "interrupt", "wait_for_idle"])]
        check: bool,
    },
}

impl DeviceCommand {
    /// Whether the command changes which devices sessions can use.
    pub fn changes_access(&self) -> bool {
        !matches!(self, Self::List | Self::RetireWindow { .. })
    }
}
